//! Cited reports (`03 §8b`, `§8c`, `§8e`): the durable daily and range report and the weekly
//! synthesis. Per window the model writes notes; from the notes it writes the activity
//! bullets, in parts; code checks every citation and quote and writes everything else
//! ([`crate::report_notes`]). There is no reduce step: notes are never summarized again, so a
//! frame id written in the first pass is the one the saved report shows.

use std::collections::{HashMap, HashSet};

use anyhow::Result;
use traits::{
    ChunkLabel, ReportFrame, ReportMode, ReportOutput, RetrievedChunk, Store,
    PROMPT_BYTES_PER_TOKEN,
};

use super::{
    batch_count, emit, normalize, report_citations, selected_texts, split_chunks_into_batches,
    BlankFinalPass, PassBudget, PassRunner, PassStage, ReportProgress, ShownFrame, ShownFrames,
    MAX_REPORT_PASSES, MIN_FRAMES_PER_PERIOD,
};
use crate::report_facts::{merge_smallest, select_frames, WindowGroup};
use crate::report_notes::{
    activity_bullets, assemble, candidate_list, dedupe_items, item_bullets, parse_activity,
    parse_notes, select_items, CitedLine, Item, ACTIVITY_SYSTEM_PROMPT, NOTES_SYSTEM_PROMPT,
    SELECT_SYSTEM_PROMPT,
};

/// Note lines one activity pass reads. Beyond this a small model merges away whole windows,
/// so a long window is written in parts instead (`03 §8c`).
const NOTE_LINES_PER_PART: usize = 40;
/// Activity lines the notes prompt asks for, at most, per pass.
const NOTE_LINES_PER_PASS: usize = 5;
/// Note lines kept from one pass, for a reply that ignores that limit.
const MAX_NOTE_LINES: usize = 12;
/// Note lines used as they are when an activity pass gives nothing usable.
const FALLBACK_LINES: usize = 12;
/// Item candidates one selection pass reads.
const MAX_CANDIDATES: usize = 40;

/// One active period before selection: its window groups and its frame quota.
#[derive(Clone)]
pub(super) struct CitedPeriod {
    pub groups: Vec<WindowGroup>,
    pub quota: usize,
}

/// One notes pass: a window's heading and the labelled frames it reads.
struct NotesJob {
    heading: String,
    chunks: Vec<RetrievedChunk>,
}

/// What a cited run needs beyond its periods.
pub(super) struct CitedFraming<'a> {
    /// The code-written section that opens the report.
    pub time_section: String,
    /// The activity instruction: window bounds and any insights block.
    pub instruction: String,
    /// Activity written by code, with its time: weekly days whose captures are gone.
    pub ready_bullets: Vec<(i64, String)>,
    /// The frames those days recorded: gone, but still their provenance (`03 §8e`).
    pub ready_frame_ids: Vec<i64>,
    /// Extra reference per frame, written behind it: the daily run of a weekly line.
    pub sources: HashMap<i64, String>,
    /// Whether a finished line may be saved; a line that may not is removed and counted.
    pub keep: &'a (dyn Fn(&str) -> bool + Send + Sync),
    /// Renders a capture time.
    pub clock: &'a (dyn Fn(i64) -> String + Send + Sync),
}

pub(super) struct CitedRun {
    markdown: String,
    /// Frames of every notes pass that returned text, in reading order.
    read: Vec<i64>,
    ready_frame_ids: Vec<i64>,
    /// Capture time of each frame in `read`.
    pub read_at: HashMap<i64, i64>,
    sampled: usize,
    notes_passes: usize,
    items_removed: u32,
    activity: usize,
}

impl CitedRun {
    pub fn into_output(
        self,
        runner: &PassRunner<'_>,
        periods_total: u32,
        periods_covered: u32,
        evidence_unreadable: bool,
    ) -> ReportOutput {
        let unsummarized = self.sampled.saturating_sub(self.read.len()) as u32;
        let mut read = self.read;
        read.extend(self.ready_frame_ids);
        let (cited_frame_ids, frame_ids) = report_citations(read);
        let summarized = frame_ids.len() as u32;
        ReportOutput {
            markdown: self.markdown,
            cited_frame_ids,
            frame_ids,
            mode: if self.notes_passes > 1 {
                ReportMode::MapReduce
            } else {
                ReportMode::SinglePass
            },
            periods_total,
            periods_covered,
            frames_sampled: self.sampled as u32,
            frames_summarized: summarized,
            passes: runner.passes,
            truncated: evidence_unreadable
                || runner.ceiling
                || runner.blank > 0
                || unsummarized > 0,
            pass_ceiling_reached: runner.ceiling,
            blank_passes: runner.blank,
            pass_retries: runner.retries,
            frames_unsummarized: unsummarized,
            evidence_unreadable,
            no_cited_line: summarized > 0 && self.activity == 0,
            items_removed: self.items_removed,
        }
    }
}

fn notes_instruction(heading: &str) -> String {
    format!("Take notes on this window: {heading}.")
}

/// The prompt cost of a frame before its text is read: what [`RetrievedChunk::prompt_cost`]
/// will charge, computed from the stored text length.
pub(super) fn frame_cost(frame: &ReportFrame) -> usize {
    frame_chunk(frame, String::new()).prompt_cost()
        + (frame.text_len as usize).div_ceil(PROMPT_BYTES_PER_TOKEN)
}

pub(super) fn frame_chunk(frame: &ReportFrame, text: String) -> RetrievedChunk {
    RetrievedChunk {
        frame_id: frame.frame_id,
        text,
        score: 0.0,
        captured_at: frame.captured_at,
        session: None,
        label: frame.chunk_label(),
    }
}

/// Notes passes one group needs, counted as [`split_chunks_into_batches`] will split it.
fn group_passes(group: &WindowGroup, budget: PassBudget) -> usize {
    batch_count(
        group.frames.iter().map(frame_cost),
        budget.content_budget(NOTES_SYSTEM_PROMPT, &notes_instruction(&group.heading())),
    )
}

/// Planned passes for a selection: its notes passes, the activity parts they can fill and the
/// item selection. One notes pass alone is already the activity.
fn planned_passes(periods: &[Vec<WindowGroup>], budget: PassBudget) -> usize {
    let notes: usize = periods
        .iter()
        .flatten()
        .map(|group| group_passes(group, budget))
        .sum();
    let parts = if notes <= 1 {
        0
    } else {
        (notes * NOTE_LINES_PER_PASS).div_ceil(NOTE_LINES_PER_PART)
    };
    notes + parts + 1
}

/// Selects the frames to read (`03 §8b` Selection by window): each period's quota is shared by
/// time on screen, and the selection shrinks until `planned` passes fit the pass budget.
/// Sampling, never truncation. `merge_first`: passes follow the number of groups, so the
/// smallest groups merge before any quota is lowered; otherwise passes follow the amount of
/// text, and groups only merge when a quota no longer gives each one a frame.
pub(super) fn select_periods(
    periods: &[CitedPeriod],
    merge_first: bool,
    planned: impl Fn(&[Vec<WindowGroup>]) -> usize,
) -> Vec<Vec<WindowGroup>> {
    let floor = MIN_FRAMES_PER_PERIOD as usize;
    let mut max_groups = periods.iter().map(|p| p.groups.len()).max().unwrap_or(0);
    let mut cap = periods.iter().map(|p| p.quota).max().unwrap_or(0);
    loop {
        let selected: Vec<Vec<WindowGroup>> = periods
            .iter()
            .map(|period| {
                let groups = merge_smallest(period.groups.clone(), max_groups.max(1));
                select_frames(groups, period.quota.min(cap))
            })
            .collect();
        if planned(&selected) <= MAX_REPORT_PASSES as usize {
            return selected;
        }
        if merge_first && max_groups > 1 {
            max_groups -= 1;
        } else if cap > floor {
            cap = (cap * 3 / 4).max(floor);
            max_groups = max_groups.min(cap);
        } else {
            return selected;
        }
    }
}

/// One notes pass per window, or several when its text does not fit one.
fn plan_jobs(
    periods: &[Vec<WindowGroup>],
    texts: &HashMap<i64, String>,
    budget: PassBudget,
) -> Vec<NotesJob> {
    let mut jobs = Vec::new();
    for group in periods.iter().flatten() {
        let heading = group.heading();
        let chunks = group
            .frames
            .iter()
            .filter_map(|frame| Some(frame_chunk(frame, texts.get(&frame.frame_id)?.clone())))
            .collect();
        let per_batch = budget.content_budget(NOTES_SYSTEM_PROMPT, &notes_instruction(&heading));
        for chunks in split_chunks_into_batches(chunks, per_batch) {
            jobs.push(NotesJob {
                heading: heading.clone(),
                chunks,
            });
        }
    }
    jobs
}

/// The notes of one pass as a later pass reads them.
struct NoteBlock {
    heading: String,
    lines: Vec<CitedLine>,
}

impl NoteBlock {
    fn as_chunk(&self, index: usize) -> RetrievedChunk {
        let mut text = self.heading.clone();
        for line in &self.lines {
            text.push_str("\n-");
            for id in &line.frame_ids {
                text.push_str(&format!(" [frame {id}]"));
            }
            text.push(' ');
            text.push_str(&line.text);
        }
        RetrievedChunk {
            frame_id: index as i64,
            text,
            score: 0.0,
            captured_at: 0,
            session: None,
            label: ChunkLabel::Notes,
        }
    }
}

/// Consecutive blocks for one activity pass each, bounded by lines and by prompt cost.
fn split_parts(blocks: Vec<NoteBlock>, content_budget: usize) -> Vec<Vec<NoteBlock>> {
    let mut parts: Vec<Vec<NoteBlock>> = Vec::new();
    let (mut lines, mut spent) = (0, 0);
    for block in blocks {
        let cost = block.as_chunk(0).prompt_cost();
        let full = lines + block.lines.len() > NOTE_LINES_PER_PART || spent + cost > content_budget;
        if parts.is_empty() || full {
            parts.push(Vec::new());
            (lines, spent) = (0, 0);
        }
        lines += block.lines.len();
        spent += cost;
        parts
            .last_mut()
            .expect("a part was just ensured")
            .push(block);
    }
    parts
}

/// `keep` of `lines`, evenly spread and in order.
fn spread(lines: Vec<CitedLine>, keep: usize) -> Vec<CitedLine> {
    let total = lines.len();
    if total <= keep {
        return lines;
    }
    let wanted: HashSet<usize> = (0..keep).map(|index| index * total / keep).collect();
    lines
        .into_iter()
        .enumerate()
        .filter(|(index, _)| wanted.contains(index))
        .map(|(_, line)| line)
        .collect()
}

/// Selects, reads and writes a cited report. `None` when no notes pass returned text and no
/// line was written by code.
///
/// Losses keep the engine's accounting ([`PassRunner`]): a blank pass and the pass ceiling
/// make the report PARTIAL. A failed activity pass falls back to the notes it was given,
/// which are already checked, so the material is still in the report; a failed selection only
/// leaves the items in the notes' own order and is not a loss.
pub(super) async fn run_cited(
    store: &dyn Store,
    runner: &mut PassRunner<'_>,
    periods: &[CitedPeriod],
    mut framing: CitedFraming<'_>,
    budget: PassBudget,
    progress: Option<&ReportProgress<'_>>,
) -> Result<Option<CitedRun>> {
    let selected = select_periods(periods, true, |selected| planned_passes(selected, budget));
    let texts = selected_texts(store, &selected).await?;
    let shown: ShownFrames = selected
        .iter()
        .flatten()
        .flat_map(|group| &group.frames)
        .filter_map(|frame| {
            let shown = ShownFrame {
                captured_at: frame.captured_at,
                text: normalize(texts.get(&frame.frame_id)?),
                source: framing.sources.remove(&frame.frame_id),
            };
            Some((frame.frame_id, shown))
        })
        .collect();
    let shown = &shown;
    let jobs = plan_jobs(&selected, &texts, budget);
    let notes_passes = jobs.len();
    let total = jobs.len() as u32;
    let mut read: Vec<i64> = Vec::new();
    let mut blocks: Vec<NoteBlock> = Vec::new();
    let mut candidates: Vec<Item> = Vec::new();
    let mut items_removed = 0;
    for (index, job) in jobs.into_iter().enumerate() {
        if runner.passes >= MAX_REPORT_PASSES {
            runner.ceiling = true;
            break;
        }
        let done = index as u32 + 1;
        emit(
            progress,
            &format!("Reading window {done} of {total}"),
            done,
            total,
        );
        let instruction = notes_instruction(&job.heading);
        let Some((reply, packed)) = runner
            .run(
                PassStage::Map,
                NOTES_SYSTEM_PROMPT,
                &instruction,
                &job.chunks,
            )
            .await?
        else {
            continue;
        };
        let notes = parse_notes(&reply, &packed, shown);
        read.extend(packed);
        items_removed += notes.removed;
        candidates.extend(notes.items);
        if !notes.lines.is_empty() {
            blocks.push(NoteBlock {
                heading: job.heading,
                lines: spread(notes.lines, MAX_NOTE_LINES),
            });
        }
    }
    if read.is_empty() && framing.ready_bullets.is_empty() {
        return Ok(None);
    }

    emit(progress, "Writing report", total, total);
    let mut lines: Vec<CitedLine> = Vec::new();
    if blocks.len() > 1 {
        let content = budget.content_budget(ACTIVITY_SYSTEM_PROMPT, &framing.instruction);
        let parts = split_parts(blocks, content);
        let (count, mut blank) = (parts.len(), 0);
        for part in parts {
            let reply = if runner.passes >= MAX_REPORT_PASSES {
                runner.ceiling = true;
                None
            } else {
                let chunks: Vec<RetrievedChunk> = part
                    .iter()
                    .enumerate()
                    .map(|(index, block)| block.as_chunk(index))
                    .collect();
                let reply = runner
                    .run(
                        PassStage::Final,
                        ACTIVITY_SYSTEM_PROMPT,
                        &framing.instruction,
                        &chunks,
                    )
                    .await?;
                blank += usize::from(reply.is_none());
                reply
            };
            let (written, removed) =
                reply.map_or((Vec::new(), 0), |(text, _)| parse_activity(&text, shown));
            items_removed += removed;
            if written.is_empty() {
                let notes = part.into_iter().flat_map(|block| block.lines).collect();
                lines.extend(spread(notes, FALLBACK_LINES));
            } else {
                lines.extend(written);
            }
        }
        if blank == count {
            return Err(BlankFinalPass.into());
        }
    } else {
        lines.extend(blocks.into_iter().flat_map(|block| block.lines));
    }

    let items = choose_items(runner, candidates, shown, budget).await?;
    let mut activity = framing.ready_bullets;
    activity.extend(activity_bullets(lines, shown, framing.clock));
    activity.sort_by_key(|(at, _)| *at);
    let mut keep = |line: &String| {
        let kept = (framing.keep)(line);
        items_removed += u32::from(!kept);
        kept
    };
    let mut activity: Vec<String> = activity.into_iter().map(|(_, line)| line).collect();
    activity.retain(&mut keep);
    let mut items = item_bullets(items, shown, framing.clock);
    items.retain(&mut keep);
    let read_at = read
        .iter()
        .filter_map(|id| Some((*id, shown.get(id)?.captured_at)))
        .collect();
    Ok(Some(CitedRun {
        markdown: assemble(&framing.time_section, &activity, &items, items_removed),
        read,
        ready_frame_ids: framing.ready_frame_ids,
        read_at,
        sampled: shown.len(),
        notes_passes,
        items_removed,
        activity: activity.len(),
    }))
}

/// The item list: checked candidates, one selection pass, the cap.
async fn choose_items(
    runner: &mut PassRunner<'_>,
    candidates: Vec<Item>,
    shown: &ShownFrames,
    budget: PassBudget,
) -> Result<Vec<Item>> {
    const INSTRUCTION: &str = "Classify every number.";
    let mut items = dedupe_items(candidates);
    if items.is_empty() {
        return Ok(items);
    }
    items.sort_by_key(|item| item.kind);
    items.truncate(MAX_CANDIDATES);
    let content = budget.content_budget(SELECT_SYSTEM_PROMPT, INSTRUCTION);
    let list = |items: &[Item]| RetrievedChunk {
        frame_id: 0,
        text: candidate_list(items),
        score: 0.0,
        captured_at: 0,
        session: None,
        label: ChunkLabel::Notes,
    };
    while items.len() > 1 && list(&items).prompt_cost() > content {
        items.pop();
    }
    items.sort_by_key(|item| shown.get(&item.frame_id).map(|frame| frame.captured_at));
    if runner.passes >= MAX_REPORT_PASSES {
        return Ok(select_items(items, None));
    }
    let blank = runner.blank;
    let reply = runner
        .run(
            PassStage::Reduce,
            SELECT_SYSTEM_PROMPT,
            INSTRUCTION,
            &[list(&items)],
        )
        .await?;
    // The candidates are kept either way, so a blank selection loses nothing.
    runner.blank = blank;
    Ok(select_items(
        items,
        reply.as_ref().map(|(text, _)| text.as_str()),
    ))
}

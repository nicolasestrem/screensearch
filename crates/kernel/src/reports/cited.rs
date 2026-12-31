//! Cited reports (`03 §8b`, `§8c`, `§8e`): the durable daily and range report and the weekly
//! synthesis. Per window the model writes notes; from the notes it writes the activity
//! bullets, in parts; code checks every citation and quote and writes everything else
//! ([`crate::report_notes`]). There is no reduce step: notes are never summarized again, so a
//! frame id written in the first pass is the one the saved report shows.

use std::collections::{HashMap, HashSet};

use anyhow::Result;
use traits::{
    estimate_prompt_tokens, ChunkLabel, ReportFrame, ReportMode, ReportOutput, RetrievedChunk,
    Store, PROMPT_BYTES_PER_TOKEN,
};

use super::{
    batch_count, emit, normalize, report_citations, selected_texts, split_chunks_into_batches,
    BlankFinalPass, ContextTooSmall, PassBudget, PassRunner, PassStage, ReportProgress, ShownFrame,
    ShownFrames, MAX_REPORT_PASSES, MIN_FRAMES_PER_PERIOD,
};
use crate::report_facts::{
    merge_smallest, select_frames, WindowGroup, WindowKey, OTHER_SCREEN_FRAMES,
};
use crate::report_notes::{
    activity_bullets, assemble, candidate_list, dedupe_items, item_bullets, parse_activity,
    parse_notes, select_items, spread, CitedLine, Item, ACTIVITY_SYSTEM_PROMPT,
    NOTES_SYSTEM_PROMPT, SELECT_SYSTEM_PROMPT,
};

/// Note lines one activity pass reads. Beyond this a small model merges away whole windows,
/// so a long window is written in parts instead (`03 §8c`).
const NOTE_LINES_PER_PART: usize = 40;
/// Note lines per pass the plan allows for. The prompt asks for 5 at most; some replies run over.
const NOTE_LINES_PER_PASS: usize = 8;
/// Passes the plan leaves free for retries, so that a complete report does not end at the limit.
const SPARE_PASSES: usize = 2;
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
    /// Position among the active periods.
    period: usize,
    key: WindowKey,
    heading: String,
    chunks: Vec<RetrievedChunk>,
}

impl NotesJob {
    /// Whether the pass can show the model at least the start of its first capture.
    fn has_room(&self, budget: PassBudget) -> bool {
        let content = budget.content_budget(NOTES_SYSTEM_PROMPT, &notes_instruction(&self.heading));
        self.chunks.first().is_some_and(|chunk| {
            let header = chunk.prompt_cost() - estimate_prompt_tokens(chunk.text.trim());
            content > header
        })
    }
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
    /// Activity bullets written from this run's captures, without those written by code.
    traced_activity: usize,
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
        let no_cited_line = !self.read.is_empty() && self.traced_activity == 0;
        let mut read = self.read;
        read.extend(self.ready_frame_ids);
        let (cited_frame_ids, frame_ids) = report_citations(read);
        // The count always equals the full frame-id list (`03 §8c`), so a week also counts the
        // frames its pruned days recorded.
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
            no_cited_line,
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
    notes + parts + 1 + SPARE_PASSES
}

/// How many groups `quota` can give a frame each, after the few frames of another screen.
fn groups_within(groups: &[WindowGroup], quota: usize) -> usize {
    let other = groups
        .iter()
        .find(|group| group.key == WindowKey::OtherScreen)
        .map_or(0, |group| group.frames.len().min(OTHER_SCREEN_FRAMES));
    (quota + usize::from(other > 0))
        .saturating_sub(other)
        .max(1)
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
    let select = |max_groups: usize, cap: usize| -> Vec<Vec<WindowGroup>> {
        let of = |period: &CitedPeriod| {
            let quota = period.quota.min(cap);
            let room = max_groups.min(groups_within(&period.groups, quota));
            select_frames(merge_smallest(period.groups.clone(), room), quota)
        };
        periods.iter().map(of).collect()
    };
    let fits = |selected: &[Vec<WindowGroup>]| planned(selected) <= MAX_REPORT_PASSES as usize;
    let floor = MIN_FRAMES_PER_PERIOD as usize;
    let mut max_groups = periods.iter().map(|p| p.groups.len()).max().unwrap_or(0);
    let mut cap = periods.iter().map(|p| p.quota).max().unwrap_or(0);
    let mut selected = select(max_groups, cap);
    if merge_first && !fits(&selected) {
        // The most groups that fit, by halving: a month can hold hundreds of groups a day.
        let (mut low, mut high) = (1, max_groups);
        selected = select(low, cap);
        while high - low > 1 {
            let middle = low + (high - low) / 2;
            let candidate = select(middle, cap);
            if fits(&candidate) {
                (low, selected) = (middle, candidate);
            } else {
                high = middle;
            }
        }
        max_groups = low;
    }
    while !fits(&selected) && cap > floor {
        cap = (cap * 3 / 4).max(floor);
        max_groups = max_groups.min(cap);
        selected = select(max_groups, cap);
    }
    selected
}

/// One notes pass per window, or several when its text does not fit one.
fn plan_jobs(
    periods: &[Vec<WindowGroup>],
    texts: &HashMap<i64, String>,
    budget: PassBudget,
) -> Vec<NotesJob> {
    let mut jobs = Vec::new();
    let groups = periods
        .iter()
        .enumerate()
        .flat_map(|(period, groups)| groups.iter().map(move |group| (period, group)));
    for (period, group) in groups {
        let heading = group.heading();
        let chunks = group
            .frames
            .iter()
            .filter_map(|frame| Some(frame_chunk(frame, texts.get(&frame.frame_id)?.clone())))
            .collect();
        let per_batch = budget.content_budget(NOTES_SYSTEM_PROMPT, &notes_instruction(&heading));
        for chunks in split_chunks_into_batches(chunks, per_batch) {
            jobs.push(NotesJob {
                period,
                key: group.key.clone(),
                heading: heading.clone(),
                chunks,
            });
        }
    }
    jobs
}

/// The notes of one pass as a later pass reads them.
#[derive(Clone)]
struct NoteBlock {
    period: usize,
    /// The group the notes are on. The heading cannot stand in for it: it is display text with
    /// a cut title, and two windows of a period can share it.
    key: WindowKey,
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

/// `block` halved until each piece fits one activity pass, so that no note is ever cut.
fn split_block(mut block: NoteBlock, content_budget: usize) -> Vec<NoteBlock> {
    let fits = block.lines.len() <= NOTE_LINES_PER_PART
        && block.as_chunk(0).prompt_cost() <= content_budget;
    if fits || block.lines.len() < 2 {
        return vec![block];
    }
    let tail = NoteBlock {
        lines: block.lines.split_off(block.lines.len() / 2),
        ..block.clone()
    };
    let mut pieces = split_block(block, content_budget);
    pieces.extend(split_block(tail, content_budget));
    pieces
}

/// Consecutive blocks for one activity pass each, bounded by lines and by prompt cost.
fn split_parts(blocks: Vec<NoteBlock>, content_budget: usize) -> Vec<Vec<NoteBlock>> {
    let mut parts: Vec<Vec<NoteBlock>> = Vec::new();
    let (mut lines, mut spent) = (0, 0);
    let blocks = blocks
        .into_iter()
        .flat_map(|block| split_block(block, content_budget));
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

/// The first note of everything that no written line cites, by `key` (`None`: not looked at).
/// Used twice: for the windows that stand alone, because a small model drops whole windows when
/// it merges notes; and for the active periods, because in a long range the groups of a day are
/// merged and a day could vanish while it counts as covered (`03 §8c`).
fn left_out<'a>(
    blocks: &'a [NoteBlock],
    written: &[CitedLine],
    key: impl Fn(&'a NoteBlock) -> Option<(usize, Option<&'a WindowKey>)>,
) -> Vec<CitedLine> {
    let cited: HashSet<i64> = written
        .iter()
        .flat_map(|line| line.frame_ids.iter().copied())
        .collect();
    let mut told: HashSet<_> = blocks
        .iter()
        .filter(|block| {
            let mut frames = block.lines.iter().flat_map(|line| &line.frame_ids);
            frames.any(|id| cited.contains(id))
        })
        .filter_map(&key)
        .collect();
    blocks
        .iter()
        .filter(|block| key(block).is_some_and(|key| told.insert(key)))
        .filter_map(|block| block.lines.first().cloned())
        .collect()
}

/// Selects, reads and writes a cited report. `None` when no notes pass returned text and no
/// line was written by code.
///
/// Losses keep the engine's accounting ([`PassRunner`]): a blank pass, and windows left unread
/// at the pass ceiling, make the report PARTIAL. A failed activity pass falls back to the notes
/// it was given, which are already checked, so the material is still in the report; a failed selection only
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
    // A capture whose text is gone by now was selected and not read, which is a loss.
    let sampled = selected.iter().flatten().map(|g| g.frames.len()).sum();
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
    if framing.ready_bullets.is_empty()
        && !jobs.is_empty()
        && !jobs.iter().any(|job| job.has_room(budget))
    {
        return Err(ContextTooSmall.into());
    }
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
        if notes.lines.is_empty() || total == 1 {
            // Nothing else in the report speaks for this window, or its notes are the Activity
            // section: untraceable lines count like any other removed line (`03 §8c`).
            items_removed += notes.uncited;
        }
        if notes.lines.is_empty() {
            tracing::warn!(
                window = done,
                windows = total,
                uncited_lines = notes.uncited,
                "a report window gave no note that cites one of its captures"
            );
        } else {
            blocks.push(NoteBlock {
                period: job.period,
                key: job.key,
                heading: job.heading,
                lines: notes.lines,
            });
        }
    }
    if read.is_empty() && framing.ready_bullets.is_empty() {
        return Ok(None);
    }

    emit(progress, "Writing report", total, total);
    let mut lines: Vec<CitedLine> = Vec::new();
    let all_blocks = blocks.clone();
    if blocks.len() > 1 {
        let content = budget.content_budget(ACTIVITY_SYSTEM_PROMPT, &framing.instruction);
        let parts = split_parts(blocks, content);
        let (count, mut blank) = (parts.len(), 0);
        for part in parts {
            // The last pass is the item selection. When none is left for a part, its notes stand
            // as they are: everything read is still in the report, so nothing is lost.
            let reply = if runner.passes + 1 >= MAX_REPORT_PASSES {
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
            let given: HashSet<i64> = part
                .iter()
                .flat_map(|block| &block.lines)
                .flat_map(|line| line.frame_ids.iter().copied())
                .collect();
            let (written, removed) = reply.map_or((Vec::new(), 0), |(text, _)| {
                parse_activity(&text, &given, shown)
            });
            items_removed += removed;
            if written.is_empty() {
                tracing::info!(
                    "no activity pass wrote a traceable line for this part; its notes are kept"
                );
                lines.extend(part.into_iter().flat_map(|block| block.lines));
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
    lines.extend(left_out(&all_blocks, &lines, |block| {
        // A window that was on screen long enough to stand alone, not a shared group.
        matches!(block.key, WindowKey::Window { .. }).then_some((block.period, Some(&block.key)))
    }));
    lines.extend(left_out(&all_blocks, &lines, |block| {
        Some((block.period, None))
    }));

    let items = choose_items(runner, candidates, shown, budget).await?;
    let mut keep = |line: &String| {
        let kept = (framing.keep)(line);
        items_removed += u32::from(!kept);
        kept
    };
    let mut traced = activity_bullets(lines, shown, framing.clock);
    traced.retain(|(_, line)| keep(line));
    let traced_activity = traced.len();
    let mut activity = framing.ready_bullets;
    activity.retain(|(_, line)| keep(line));
    activity.extend(traced);
    activity.sort_by_key(|(at, _)| *at);
    let activity: Vec<String> = activity.into_iter().map(|(_, line)| line).collect();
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
        sampled,
        notes_passes,
        items_removed,
        traced_activity,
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
    // Too many candidates are thinned evenly over time: the kind a note claims is a guess, and
    // the first ones only would leave out the end of the window.
    let found = items.len();
    items.sort_by_key(|item| shown.get(&item.frame_id).map(|frame| frame.captured_at));
    items = spread(items, MAX_CANDIDATES);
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
        let keep = items.len() - 1;
        items = spread(items, keep);
    }
    tracing::debug!(found, read = items.len(), "report item candidates");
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

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicBool;
    use std::sync::Mutex;

    use async_trait::async_trait;
    use store::SqliteStore;
    use traits::{
        AnswerDelta, AnswerOpts, AnswerProvider, NewFrame, OcrResult, ReportConfig, ReportPassOpts,
        ReportRange, TextRole, TextSource, TextSpan, REPORT_ITEMS_HEADING,
    };

    use super::super::{generate_report, is_blank_final_pass};
    use super::*;

    /// Replies to each pass through `reply(system, context)` and keeps every prompt it saw.
    struct Model<F> {
        reply: F,
        seen: Mutex<Vec<(String, String)>>,
    }

    impl<F> Model<F> {
        fn new(reply: F) -> Self {
            Self {
                reply,
                seen: Mutex::new(Vec::new()),
            }
        }
        fn prompts(&self, system: &str) -> Vec<String> {
            let seen = self.seen.lock().unwrap();
            let of = seen.iter().filter(|(stage, _)| stage == system);
            of.map(|(_, prompt)| prompt.clone()).collect()
        }
    }

    #[async_trait]
    impl<F: Fn(&str, &[RetrievedChunk]) -> String + Send + Sync> AnswerProvider for Model<F> {
        async fn answer(
            &self,
            _query: &str,
            _context: &[RetrievedChunk],
            _opts: AnswerOpts,
            _tx: tokio::sync::mpsc::Sender<AnswerDelta>,
        ) -> Result<()> {
            Ok(())
        }
        async fn summarize(
            &self,
            _system: &str,
            _instruction: &str,
            _context: &[RetrievedChunk],
            _opts: AnswerOpts,
        ) -> Result<(String, Vec<i64>)> {
            panic!("report passes must use summarize_report_pass");
        }
        async fn summarize_report_pass(
            &self,
            system: &str,
            instruction: &str,
            context: &[RetrievedChunk],
            _pass: ReportPassOpts,
        ) -> Result<(String, Vec<i64>)> {
            let material: Vec<String> = context
                .iter()
                .map(|chunk| format!("{}{}", chunk.prompt_header(), chunk.text))
                .collect();
            let prompt = format!("{instruction}\n{}", material.join("\n"));
            self.seen.lock().unwrap().push((system.into(), prompt));
            let ids = context.iter().map(|chunk| chunk.frame_id).collect();
            Ok(((self.reply)(system, context), ids))
        }
    }

    /// One note per frame; activity passes repeat the notes they were given.
    fn obedient(system: &str, context: &[RetrievedChunk]) -> String {
        let lines: Vec<String> = match system {
            NOTES_SYSTEM_PROMPT => context
                .iter()
                .map(|c| format!("- [frame {}] note", c.frame_id))
                .collect(),
            ACTIVITY_SYSTEM_PROMPT => context
                .iter()
                .flat_map(|c| c.text.lines().skip(1).map(str::to_string))
                .collect(),
            _ => Vec::new(),
        };
        lines.join("\n")
    }

    fn cfg() -> ReportConfig {
        ReportConfig {
            daily_top_k: 60,
            weekly_top_k: 200,
            map_reduce_min_frames: 20,
            reply_budget: 512,
            first_token_timeout_secs: 120,
            dwell_cap_secs: 120,
            group_min_secs: 120,
            windows_per_app: 3,
        }
    }

    async fn frame(store: &SqliteStore, minute: i64, monitor: u32, app: &str, text: &str) -> i64 {
        frame_with(store, minute, monitor, app, text, None).await
    }

    async fn frame_with(
        store: &SqliteStore,
        minute: i64,
        monitor: u32,
        app: &str,
        text: &str,
        role: Option<TextRole>,
    ) -> i64 {
        let title = format!("{app} window");
        frame_titled(store, minute, monitor, (app, &title), text, role).await
    }

    async fn frame_titled(
        store: &SqliteStore,
        minute: i64,
        monitor: u32,
        (app, title): (&str, &str),
        text: &str,
        role: Option<TextRole>,
    ) -> i64 {
        let id = store
            .insert_frame(NewFrame {
                captured_at: minute * 60_000,
                monitor_index: monitor,
                width: 1920,
                height: 1080,
                image_path: format!("frames/{minute}-{monitor}.jpg"),
                content_hash: format!("h{minute}-{monitor}"),
                app_hint: Some(app.into()),
                window_title: Some(title.into()),
                browser_url: None,
                capture_trigger: None,
            })
            .await
            .unwrap();
        let spans = role.into_iter().map(|role| TextSpan {
            text: text.into(),
            normalized_text: text.into(),
            source: TextSource::Ocr,
            role,
            x: 0.1,
            y: 0.1,
            w: 0.5,
            h: 0.1,
            line_index: 0,
            is_searchable: true,
            suppress_reason: None,
        });
        let ocr = OcrResult {
            text: text.into(),
            mean_confidence: -1.0,
            engine: "test".into(),
            spans: spans.collect(),
        };
        store.insert_ocr(id, ocr).await.unwrap();
        id
    }

    async fn memory(
        store: &SqliteStore,
        answer: &dyn AnswerProvider,
        minutes: i64,
    ) -> Result<ReportOutput> {
        generate_report(
            store,
            answer,
            ReportRange::MemoryDaily,
            0,
            minutes * 60_000,
            None,
            Some("Etc/UTC"),
            cfg(),
            None,
            &AtomicBool::new(false),
        )
        .await
    }

    #[tokio::test]
    async fn no_cited_activity_is_named_without_claiming_loss() {
        let store = SqliteStore::open_in_memory().unwrap();
        for minute in 0..5 {
            frame(&store, minute, 0, "Code", "editing the parser").await;
        }
        let model = Model::new(|_: &str, _: &[RetrievedChunk]| {
            "There was no meaningful activity in this window.".to_string()
        });
        let output = memory(&store, &model, 60).await.unwrap();
        assert!(output.no_cited_line);
        assert!(!output.truncated);
        assert_eq!(output.frames_unsummarized, 0);
        assert!(output.markdown.starts_with("## Estimated time on screen"));
        assert!(output.markdown.contains("| Code |"));
        assert!(!output.markdown.contains("no meaningful activity"));
    }

    #[tokio::test]
    async fn an_item_without_its_quote_on_screen_is_removed_and_counted() {
        let store = SqliteStore::open_in_memory().unwrap();
        let id = frame(&store, 5, 0, "Code", "We will ship the release on Friday").await;
        let model = Model::new(move |system: &str, _: &[RetrievedChunk]| {
            if system == NOTES_SYSTEM_PROMPT {
                format!(
                    "- [frame {id}] planned the release\n\
                     DECISION [frame {id}] Ship it | \"ship the release on Friday\"\n\
                     DECISION [frame {id}] Cancel it | \"cancel the release on Friday\""
                )
            } else {
                "1 DECISION".to_string()
            }
        });
        let output = memory(&store, &model, 60).await.unwrap();
        assert_eq!(output.items_removed, 1);
        let (_, items) = output.markdown.split_once(REPORT_ITEMS_HEADING).unwrap();
        assert_eq!(
            items.trim(),
            format!(
                "- 00:05: Ship it (\"ship the release on Friday\") [frame {id}]\n\n\
                 1 line was removed because its source could not be checked."
            )
        );
        assert!(output
            .markdown
            .contains(&format!("- 00:05: planned the release [frame {id}]")));
    }

    #[tokio::test]
    async fn another_screen_never_carries_the_focused_window() {
        let store = SqliteStore::open_in_memory().unwrap();
        for minute in 0..5 {
            let here = Some(TextRole::Content);
            frame_with(&store, minute, 0, "Code", "focused text", here).await;
            let elsewhere = Some(TextRole::Unknown);
            frame_with(&store, minute, 1, "Code", "side text", elsewhere).await;
        }
        let model = Model::new(obedient);
        memory(&store, &model, 60).await.unwrap();
        let notes = model.prompts(NOTES_SYSTEM_PROMPT);
        let side: Vec<&String> = notes.iter().filter(|p| p.contains("side text")).collect();
        assert_eq!(side.len(), 1);
        assert!(side[0].contains("another screen]"));
        assert!(!side[0].contains("Code"));
        assert!(!side[0].contains("focused text"));
    }

    #[tokio::test]
    async fn long_windows_are_written_in_parts_and_a_blank_part_keeps_its_notes() {
        let store = SqliteStore::open_in_memory().unwrap();
        // Fourteen windows, four notes each: more than one activity pass reads.
        for app in 0..14 {
            for minute in 0..4 {
                let name = format!("app{app}");
                frame(&store, app * 10 + minute, 0, &name, "some work").await;
            }
        }
        let whole = Model::new(obedient);
        let output = memory(&store, &whole, 180).await.unwrap();
        assert_eq!(whole.prompts(ACTIVITY_SYSTEM_PROMPT).len(), 2);
        assert_eq!(output.markdown.matches(": note [frame").count(), 56);
        assert!(!output.truncated);

        let half = Model::new(|system: &str, context: &[RetrievedChunk]| {
            if system == ACTIVITY_SYSTEM_PROMPT && context.len() < 5 {
                String::new()
            } else {
                obedient(system, context)
            }
        });
        let output = memory(&store, &half, 180).await.unwrap();
        assert_eq!(output.blank_passes, 1);
        assert!(output.truncated, "a blank part is a named loss");
        assert_eq!(
            output.markdown.matches(": note [frame").count(),
            56,
            "its notes are kept"
        );

        let none = Model::new(|system: &str, context: &[RetrievedChunk]| {
            if system == ACTIVITY_SYSTEM_PROMPT {
                String::new()
            } else {
                obedient(system, context)
            }
        });
        let error = memory(&store, &none, 180).await.unwrap_err();
        assert!(is_blank_final_pass(&error));
    }

    #[tokio::test]
    async fn a_window_the_activity_pass_leaves_out_keeps_its_first_note() {
        let store = SqliteStore::open_in_memory().unwrap();
        let mut first_frames = Vec::new();
        for app in 0..3 {
            for minute in 0..4 {
                let name = format!("app{app}");
                let id = frame(&store, app * 10 + minute, 0, &name, "some work").await;
                if minute == 0 {
                    first_frames.push(id);
                }
            }
        }
        // The activity pass writes about the last window only.
        let last = first_frames[2];
        let model = Model::new(move |system: &str, context: &[RetrievedChunk]| {
            if system == ACTIVITY_SYSTEM_PROMPT {
                format!("- all about one thing [frame {last}]")
            } else {
                obedient(system, context)
            }
        });
        let output = memory(&store, &model, 60).await.unwrap();
        let lines: Vec<&str> = output
            .markdown
            .lines()
            .filter(|line| line.starts_with("- "))
            .collect();
        assert_eq!(
            lines,
            [
                format!("- 00:00: note [frame {}]", first_frames[0]),
                format!("- 00:10: note [frame {}]", first_frames[1]),
                format!("- 00:20: all about one thing [frame {last}]"),
            ]
        );
    }

    /// Two windows whose shown titles are cut to the same text are still two windows.
    #[tokio::test]
    async fn a_left_out_window_is_not_mistaken_for_one_with_the_same_heading() {
        let store = SqliteStore::open_in_memory().unwrap();
        let prefix = "long shared title ".repeat(6);
        let mut first_frames = Vec::new();
        for (window, name) in ["alpha", "beta", "gamma"].into_iter().enumerate() {
            let title = format!("{prefix}{name}");
            for minute in 0..4 {
                let at = window as i64 * 10 + minute;
                let id = frame_titled(&store, at, 0, ("Code", &title), "some work", None).await;
                if minute == 0 {
                    first_frames.push(id);
                }
            }
        }
        let cited = first_frames[0];
        let model = Model::new(move |system: &str, context: &[RetrievedChunk]| {
            if system == ACTIVITY_SYSTEM_PROMPT {
                format!("- all about one thing [frame {cited}]")
            } else {
                obedient(system, context)
            }
        });
        let output = memory(&store, &model, 60).await.unwrap();
        let notes = model.prompts(NOTES_SYSTEM_PROMPT);
        let headings: Vec<_> = notes.iter().map(|p| p.lines().next()).collect();
        assert_eq!(headings.len(), 3);
        assert_eq!(headings[0], headings[1], "the headings must collide");
        let lines: Vec<&str> = output
            .markdown
            .lines()
            .filter(|line| line.starts_with("- "))
            .collect();
        assert_eq!(
            lines,
            [
                format!("- 00:00: all about one thing [frame {cited}]"),
                format!("- 00:10: note [frame {}]", first_frames[1]),
                format!("- 00:20: note [frame {}]", first_frames[2]),
            ]
        );
    }

    /// A line shows a limited number of references, so it only speaks for the windows behind those.
    #[tokio::test]
    async fn a_window_whose_reference_a_long_line_cannot_show_keeps_its_first_note() {
        let store = SqliteStore::open_in_memory().unwrap();
        let mut first_frames = Vec::new();
        for app in 0..6 {
            for minute in 0..4 {
                let name = format!("app{app}");
                let id = frame(&store, app * 10 + minute, 0, &name, "some work").await;
                if minute == 0 {
                    first_frames.push(id);
                }
            }
        }
        let all: Vec<String> = first_frames.iter().map(i64::to_string).collect();
        let bullet = format!("- all of it [frames {}]", all.join(", "));
        let model = Model::new(move |system: &str, context: &[RetrievedChunk]| {
            if system == ACTIVITY_SYSTEM_PROMPT {
                bullet.clone()
            } else {
                obedient(system, context)
            }
        });
        let output = memory(&store, &model, 60).await.unwrap();
        for id in first_frames {
            let reference = format!("[frame {id}]");
            assert_eq!(
                output.markdown.matches(&reference).count(),
                1,
                "{}",
                output.markdown
            );
        }
    }

    #[tokio::test]
    async fn a_busy_range_fits_the_pass_budget_without_truncation() {
        let store = SqliteStore::open_in_memory().unwrap();
        for day in 0..12 {
            for app in 0..9 {
                for minute in 0..4 {
                    let at = day * 1_440 + app * 10 + minute;
                    frame(&store, at, 0, &format!("app{app}"), "some work").await;
                }
            }
        }
        let output = memory(&store, &Model::new(obedient), 12 * 1_440)
            .await
            .unwrap();
        assert!(output.passes <= MAX_REPORT_PASSES, "{}", output.passes);
        assert_eq!(output.periods_covered, 12);
        assert!(!output.truncated);
        assert!(output.markdown.contains("- 1970-01-12 "), "dated lines");
    }

    #[tokio::test]
    async fn a_window_without_a_traceable_note_is_counted_as_removed() {
        let store = SqliteStore::open_in_memory().unwrap();
        for app in 0..3 {
            for minute in 0..4 {
                let name = format!("app{app}");
                frame(&store, app * 10 + minute, 0, &name, "some work").await;
            }
        }
        let model = Model::new(|system: &str, context: &[RetrievedChunk]| {
            let header = context.first().map(|c| c.prompt_header());
            if system == NOTES_SYSTEM_PROMPT && header.is_some_and(|h| h.contains("app1")) {
                "- reviewed the contract\n- paid the invoice".to_string()
            } else {
                obedient(system, context)
            }
        });
        let output = memory(&store, &model, 60).await.unwrap();
        assert_eq!(output.items_removed, 2);
        assert!(output.markdown.contains("2 lines were removed"));
        assert!(!output.no_cited_line);
    }

    #[tokio::test]
    async fn every_day_of_a_merged_range_keeps_a_line() {
        let store = SqliteStore::open_in_memory().unwrap();
        for day in 0..31 {
            for app in 0..3 {
                for minute in 0..4 {
                    let at = day * 1_440 + app * 10 + minute;
                    frame(&store, at, 0, &format!("app{app}"), "some work").await;
                }
            }
        }
        // One bullet per activity pass, about the first note it reads.
        let model = Model::new(|system: &str, context: &[RetrievedChunk]| {
            let reply = obedient(system, context);
            if system == ACTIVITY_SYSTEM_PROMPT {
                reply.lines().next().unwrap_or_default().to_string()
            } else {
                reply
            }
        });
        let output = memory(&store, &model, 31 * 1_440).await.unwrap();
        assert!(!output.truncated);
        for day in 1..=31 {
            let line = format!("- 1970-01-{day:02} ");
            assert!(output.markdown.contains(&line), "day {day} has no line");
        }
    }

    #[tokio::test]
    async fn a_talkative_notes_pass_loses_no_line() {
        let store = SqliteStore::open_in_memory().unwrap();
        for app in 0..2 {
            for minute in 0..4 {
                let name = format!("app{app}");
                frame(&store, app * 10 + minute, 0, &name, "some work").await;
            }
        }
        let model = Model::new(|system: &str, context: &[RetrievedChunk]| {
            if system == NOTES_SYSTEM_PROMPT {
                let id = context[0].frame_id;
                let lines: Vec<String> = (0..60)
                    .map(|n| format!("- [frame {id}] note number {n}"))
                    .collect();
                lines.join("\n")
            } else {
                obedient(system, context)
            }
        });
        let output = memory(&store, &model, 60).await.unwrap();
        assert_eq!(output.markdown.matches("note number").count(), 120);
        assert!(!output.truncated);
        for prompt in model.prompts(ACTIVITY_SYSTEM_PROMPT) {
            assert!(prompt.matches("note number").count() <= NOTE_LINES_PER_PART);
        }
    }

    /// The daily memory report of the first hour, through the service that decides its outcome.
    async fn service<F, Fut>(
        store: &SqliteStore,
        config: ReportConfig,
        resolve: F,
    ) -> std::result::Result<crate::report_service::ReportExecution, traits::ReportError>
    where
        F: FnOnce() -> Fut,
        Fut: std::future::Future<
            Output = std::result::Result<std::sync::Arc<dyn AnswerProvider>, traits::ReportError>,
        >,
    {
        let request = crate::report_service::ReportExecutionRequest {
            range: ReportRange::MemoryDaily,
            start: 0,
            end: 3_600_000,
            prompt: None,
            timezone: Some("Etc/UTC"),
            config,
        };
        let cancel = AtomicBool::new(false);
        crate::report_service::execute(store, request, resolve, None, &cancel).await
    }

    #[tokio::test]
    async fn a_day_of_left_out_captures_has_nothing_to_report() {
        let store = SqliteStore::open_in_memory().unwrap();
        for minute in 0..3 {
            frame(&store, minute, 0, "LockApp", "09:41 Tuesday").await;
        }
        let no_model = || async { panic!("nothing to read must not resolve a model") };
        let done = service(&store, cfg(), no_model).await.unwrap();
        assert_eq!(done.output.mode, ReportMode::Empty);
        assert!(done.model.is_none());
        assert!(done.output.markdown.contains("Only the lock screen"));
    }

    /// Recall without a prompt leaves the same captures out. With one it searches all of them, so
    /// it must not be told that there is nothing.
    #[tokio::test]
    async fn recall_leaves_captures_out_only_without_a_prompt() {
        let store = SqliteStore::open_in_memory().unwrap();
        frame(&store, 1, 0, "LockApp", "09:41 Tuesday").await;
        for (range, prompt, asks_model) in [
            (ReportRange::Daily, None, false),
            (ReportRange::Weekly, None, false),
            (ReportRange::Custom, None, false),
            (ReportRange::Custom, Some("  "), false),
            (ReportRange::Custom, Some("Tuesday"), true),
        ] {
            let request = crate::report_service::ReportExecutionRequest {
                range,
                start: 0,
                end: 3_600_000,
                prompt,
                timezone: None,
                config: cfg(),
            };
            let resolve = || async {
                Err(traits::ReportError {
                    code: "ASKED".into(),
                    message: String::new(),
                })
            };
            let cancel = AtomicBool::new(false);
            let done =
                crate::report_service::execute(&store, request, resolve, None, &cancel).await;
            assert_eq!(done.is_err(), asks_model, "{range:?} {prompt:?}");
            match done {
                Ok(done) => assert_eq!(done.output.mode, ReportMode::Empty),
                Err(error) => assert_eq!(error.code, "ASKED"),
            }
        }
    }

    /// `Index.md` cuts a topic at 100 characters.
    #[test]
    fn the_empty_report_fits_in_the_index() {
        let text = format!("Nothing to report. {}", crate::reports::ONLY_LEFT_OUT);
        assert!(text.chars().count() <= 100, "{text}");
    }

    /// One capture of another screen or of an app is something to read.
    #[tokio::test]
    async fn one_readable_capture_among_left_out_ones_is_reported() {
        for (app, role) in [
            ("Code", None),
            ("LockApp", Some(TextRole::Unknown)),
            ("SearchHost", Some(TextRole::Unknown)),
        ] {
            let store = SqliteStore::open_in_memory().unwrap();
            frame(&store, 1, 0, "LockApp", "09:41 Tuesday").await;
            frame_with(&store, 50, 1, app, "some work", role).await;
            let model = std::sync::Arc::new(Model::new(obedient));
            let done = service(&store, cfg(), || async {
                Ok(model as std::sync::Arc<dyn AnswerProvider>)
            })
            .await
            .unwrap();
            // The lock screen is left out on every monitor.
            let expected = if app == "LockApp" {
                ReportMode::Empty
            } else {
                ReportMode::SinglePass
            };
            assert_eq!(done.output.mode, expected, "{app}");
        }
    }

    /// Answers only what its context window can hold, like the real packer.
    struct SmallContext {
        ctx: u32,
        calls: std::sync::atomic::AtomicUsize,
    }

    #[async_trait]
    impl AnswerProvider for SmallContext {
        async fn answer(
            &self,
            _query: &str,
            _context: &[RetrievedChunk],
            _opts: AnswerOpts,
            _tx: tokio::sync::mpsc::Sender<AnswerDelta>,
        ) -> Result<()> {
            Ok(())
        }
        async fn summarize(
            &self,
            _system: &str,
            _instruction: &str,
            _context: &[RetrievedChunk],
            _opts: AnswerOpts,
        ) -> Result<(String, Vec<i64>)> {
            panic!("report passes must use summarize_report_pass");
        }
        async fn summarize_report_pass(
            &self,
            system: &str,
            instruction: &str,
            context: &[RetrievedChunk],
            pass: ReportPassOpts,
        ) -> Result<(String, Vec<i64>)> {
            self.calls
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let reply = traits::effective_reply_budget(pass.max_tokens, self.ctx);
            let reserve = traits::report_pass_reserve(system, instruction, reply);
            if self.ctx as usize <= reserve {
                return Ok(("There is nothing to note.".into(), Vec::new()));
            }
            let ids = context.iter().map(|chunk| chunk.frame_id).collect();
            Ok((obedient(system, context), ids))
        }
        fn answer_context_budget(&self) -> Option<u32> {
            Some(self.ctx)
        }
    }

    /// Codex on #200: both values are allowed, and together they leave no room for a capture.
    #[tokio::test]
    async fn a_context_without_room_for_a_capture_names_the_setting() {
        let store = SqliteStore::open_in_memory().unwrap();
        frame(&store, 1, 0, "Code", "editing the parser").await;
        for (ctx, reply_budget, fits) in
            [(1_024, 384, false), (512, 256, false), (8_192, 2_048, true)]
        {
            let small = std::sync::Arc::new(SmallContext {
                ctx,
                calls: Default::default(),
            });
            let provider = small.clone();
            let config = ReportConfig {
                reply_budget,
                ..cfg()
            };
            let done = service(&store, config, || async {
                Ok(provider as std::sync::Arc<dyn AnswerProvider>)
            })
            .await;
            assert_eq!(done.is_ok(), fits, "{ctx}");
            if let Err(error) = done {
                assert_eq!(error.code, "INVALID_CONFIG", "a retry cannot help");
                assert!(
                    error.message.contains("sidecar.ctx_size"),
                    "{}",
                    error.message
                );
                assert_eq!(small.calls.load(std::sync::atomic::Ordering::Relaxed), 0);
            }
        }
    }

    /// A week fails the same way, unless code already has a line for one of its days: then it is
    /// written, and the captures nobody read make it PARTIAL.
    #[tokio::test]
    async fn a_week_without_room_is_written_only_with_a_line_from_code() {
        use crate::reports::tests::{seed_window, week, week_bounds, week_dates, weekly_run};
        for locked_day in [None, Some(2)] {
            let store = SqliteStore::open_in_memory().unwrap();
            let (start, end) = week_bounds();
            for (day, date) in week_dates().iter().enumerate() {
                let from = start + day as i64 * 86_400_000;
                let locked = locked_day == Some(day);
                let app = if locked { "LockApp" } else { "Code" };
                let frames = seed_window(&store, from + 1_000, 2, app).await;
                let (ids, outcome) = if locked {
                    (Vec::new(), traits::ReportOutcome::NoData)
                } else {
                    (frames, traits::ReportOutcome::Ok)
                };
                let id = format!("daily-{date}");
                let run = weekly_run(&id, from, from + 86_400_000, date, ids, false, outcome);
                store.create_report_run(run).await.unwrap();
            }
            let small = std::sync::Arc::new(SmallContext {
                ctx: 512,
                calls: Default::default(),
            });
            let done = week(&store, small.clone(), start, end).await;
            if locked_day.is_some() {
                let done = done.unwrap();
                assert!(done.output.truncated, "the unread days are a loss");
                assert!(done.output.markdown.contains("(daily run daily-"));
            } else {
                assert_eq!(done.err().unwrap().code, "INVALID_CONFIG");
                assert_eq!(small.calls.load(std::sync::atomic::Ordering::Relaxed), 0);
            }
        }
    }

    #[tokio::test]
    async fn another_screen_never_pushes_out_a_days_own_work() {
        let store = SqliteStore::open_in_memory().unwrap();
        let long = "text of the second monitor ".repeat(20);
        for day in 0..30 {
            for app in 0..3 {
                for minute in 0..4 {
                    let at = day * 1_440 + app * 10 + minute;
                    let name = format!("app{app}");
                    let here = Some(TextRole::Content);
                    frame_with(&store, at, 0, &name, "own work", here).await;
                    let elsewhere = Some(TextRole::Unknown);
                    frame_with(&store, at, 1, &name, &long, elsewhere).await;
                }
            }
        }
        let model = Model::new(obedient);
        let output = memory(&store, &model, 30 * 1_440).await.unwrap();
        assert_eq!(output.periods_covered, 30);
        assert!(!output.truncated);
        let own = model.prompts(NOTES_SYSTEM_PROMPT);
        assert_eq!(own.iter().filter(|p| p.contains("own work")).count(), 30);
    }

    #[tokio::test]
    async fn many_windows_do_not_exceed_the_quota() {
        let store = SqliteStore::open_in_memory().unwrap();
        for app in 0..40 {
            for minute in 0..4 {
                let name = format!("app{app}");
                frame(&store, app * 10 + minute, 0, &name, "some work").await;
            }
        }
        let few = ReportConfig {
            daily_top_k: 12,
            ..cfg()
        };
        let output = generate_report(
            &store,
            &Model::new(obedient),
            ReportRange::MemoryDaily,
            0,
            600 * 60_000,
            None,
            Some("Etc/UTC"),
            few,
            None,
            &AtomicBool::new(false),
        )
        .await
        .unwrap();
        assert_eq!(output.frames_sampled, 12);
    }

    /// Replies a little longer than asked must not turn a complete report into a partial one.
    #[tokio::test]
    async fn long_replies_still_fit_the_planned_passes() {
        let store = SqliteStore::open_in_memory().unwrap();
        for day in 0..14 {
            for app in 0..9 {
                for minute in 0..4 {
                    let at = day * 1_440 + app * 10 + minute;
                    frame(&store, at, 0, &format!("app{app}"), "some work").await;
                }
            }
        }
        let model = Model::new(|system: &str, context: &[RetrievedChunk]| {
            if system == NOTES_SYSTEM_PROMPT {
                let line = format!("- [frame {}] note", context[0].frame_id);
                vec![line; 8].join("\n")
            } else {
                obedient(system, context)
            }
        });
        let output = memory(&store, &model, 14 * 1_440).await.unwrap();
        assert!(!output.truncated, "{} passes", output.passes);
    }

    #[tokio::test]
    async fn a_window_read_in_several_passes_is_written_once() {
        let store = SqliteStore::open_in_memory().unwrap();
        for minute in 0..12 {
            let text = format!("page {minute} {}", "long text ".repeat(600));
            frame(&store, minute, 0, "Code", &text).await;
        }
        let model = Model::new(|system: &str, context: &[RetrievedChunk]| {
            if system == ACTIVITY_SYSTEM_PROMPT {
                "- all of it [frame 1]".to_string()
            } else {
                obedient(system, context)
            }
        });
        let output = memory(&store, &model, 60).await.unwrap();
        assert!(model.prompts(NOTES_SYSTEM_PROMPT).len() > 1);
        assert_eq!(output.markdown.matches("\n- ").count(), 1);
    }

    /// However much the model writes, a report that read everything is not marked partial.
    #[tokio::test]
    async fn running_out_of_activity_passes_keeps_the_notes_and_is_no_loss() {
        let store = SqliteStore::open_in_memory().unwrap();
        for day in 0..11 {
            for app in 0..9 {
                for minute in 0..4 {
                    let at = day * 1_440 + app * 10 + minute;
                    frame(&store, at, 0, &format!("app{app}"), "some work").await;
                }
            }
        }
        let model = Model::new(|system: &str, context: &[RetrievedChunk]| {
            if system == NOTES_SYSTEM_PROMPT {
                let line = format!("- [frame {}] note", context[0].frame_id);
                vec![line; 30].join("\n")
            } else {
                obedient(system, context)
            }
        });
        let output = memory(&store, &model, 11 * 1_440).await.unwrap();
        let read = model.prompts(NOTES_SYSTEM_PROMPT).len();
        assert!(!output.truncated);
        assert!(output.passes <= MAX_REPORT_PASSES);
        assert_eq!(output.markdown.matches(": note [frame").count(), read * 30);
    }

    #[test]
    fn a_month_with_hundreds_of_windows_a_day_is_planned_in_few_steps() {
        let group = |app: usize| WindowGroup {
            key: WindowKey::OtherWindows {
                app: format!("app{app}"),
            },
            est_ms: 1_000 * app as i64,
            video: false,
            frames: vec![ReportFrame {
                frame_id: app as i64,
                captured_at: app as i64,
                monitor_index: 0,
                app_hint: Some(format!("app{app}")),
                window_title: None,
                text_len: 10,
                focus: traits::FrameFocus::Here,
            }],
        };
        let period = CitedPeriod {
            groups: (0..400).map(group).collect(),
            quota: 400,
        };
        let steps = std::cell::Cell::new(0);
        let selected = select_periods(&vec![period; 31], true, |selected| {
            steps.set(steps.get() + 1);
            selected.iter().map(Vec::len).sum()
        });
        assert!(steps.get() < 20, "{} steps", steps.get());
        assert!(
            selected.iter().all(|groups| groups.len() == 2),
            "2 * 31 fit"
        );
    }

    async fn recall(
        store: &SqliteStore,
        answer: &dyn AnswerProvider,
        prompt: Option<&str>,
        minutes: i64,
        cfg: ReportConfig,
    ) -> ReportOutput {
        generate_report(
            store,
            answer,
            ReportRange::Custom,
            0,
            minutes * 60_000,
            prompt,
            None,
            cfg,
            None,
            &AtomicBool::new(false),
        )
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn recall_uncited_follows_the_shown_frames() {
        let store = SqliteStore::open_in_memory().unwrap();
        let mut id = 0;
        for minute in 0..3 {
            id = frame(&store, minute, 0, "Code", "editing the parser").await;
        }
        for (reply, uncited) in [
            (format!("Worked on it [frame {id}]."), false),
            (format!("Worked on it [frame {id} | Code: x]."), false),
            ("Worked on it [frame 999].".to_string(), true),
            ("No activity.".to_string(), true),
        ] {
            for min_frames in [20, 0] {
                let r = reply.clone();
                let model = Model::new(move |_: &str, _: &[RetrievedChunk]| r.clone());
                let out = recall(
                    &store,
                    &model,
                    None,
                    60,
                    ReportConfig {
                        map_reduce_min_frames: min_frames,
                        ..cfg()
                    },
                )
                .await;
                assert_eq!(out.no_cited_line, uncited, "{reply}");
                assert!(!out.truncated);
                assert!(out.markdown.ends_with(&reply));
            }
        }
    }

    #[tokio::test]
    async fn focus_prompt_labels() {
        let store = SqliteStore::open_in_memory().unwrap();
        let here = frame_with(
            &store,
            1,
            0,
            "Code",
            "quarterly planning sheet",
            Some(TextRole::Content),
        )
        .await;
        let side = frame_with(
            &store,
            1,
            1,
            "Code",
            "quarterly planning notes",
            Some(TextRole::Unknown),
        )
        .await;
        let model = Model::new(|_: &str, _: &[RetrievedChunk]| "x".to_string());
        recall(&store, &model, Some("quarterly planning"), 60, cfg()).await;
        let seen = model
            .seen
            .lock()
            .unwrap()
            .iter()
            .map(|(_, p)| p.clone())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            seen.contains(&format!("[frame {here} | Code: Code window]")),
            "{seen}"
        );
        assert!(
            seen.contains(&format!("[frame {side} | another screen]")),
            "{seen}"
        );
    }

    #[tokio::test]
    async fn later_passes_read_notes_never_numbered_as_frames() {
        let store = SqliteStore::open_in_memory().unwrap();
        for day in 0..3 {
            for minute in 0..4 {
                frame(&store, day * 1_440 + minute, 0, "Code", "some work").await;
            }
        }
        for app in 0..3 {
            for minute in 0..4 {
                frame(
                    &store,
                    100 + app * 10 + minute,
                    0,
                    &format!("app{app}"),
                    "some work",
                )
                .await;
            }
        }
        let model = Model::new(obedient);
        memory(&store, &model, 3 * 1_440).await.unwrap();
        let passes = model.prompts(ACTIVITY_SYSTEM_PROMPT);
        assert!(!passes.is_empty());
        for p in &passes {
            assert!(p.contains("Notes:"));
            assert!(!p.contains("[frame 0]"), "{p}");
            assert!(p.contains("[frame 1]"));
        }
        let model =
            Model::new(|_: &str, c: &[RetrievedChunk]| format!("did it [frame {}]", c[0].frame_id));
        recall(
            &store,
            &model,
            None,
            3 * 1_440,
            ReportConfig {
                map_reduce_min_frames: 0,
                ..cfg()
            },
        )
        .await;
        let seen = model.seen.lock().unwrap();
        assert!(seen.len() > 3);
        let last = &seen.last().unwrap().1;
        assert!(last.contains("Notes:"), "{last}");
        assert!(!last.contains("[frame 0]"), "{last}");
    }

    #[tokio::test]
    async fn times_use_the_saved_zone() {
        let store = SqliteStore::open_in_memory().unwrap();
        for minute in 0..5 {
            frame(&store, minute, 0, "Code", "editing the parser").await;
        }
        let model = Model::new(obedient);
        // Kolkata is UTC+05:30: neither UTC nor a likely zone of the machine that runs the test.
        let out = generate_report(
            &store,
            &model,
            ReportRange::MemoryDaily,
            0,
            3_600_000,
            None,
            Some("Asia/Kolkata"),
            cfg(),
            None,
            &AtomicBool::new(false),
        )
        .await
        .unwrap();
        assert!(
            out.markdown.contains("| 05:30 | 05:34 |"),
            "{}",
            out.markdown
        );
        assert!(
            out.markdown.contains("- 05:30: note [frame 1]"),
            "{}",
            out.markdown
        );
        let notes = Model::new(obedient);
        for app in 0..2 {
            for minute in 0..4 {
                frame(
                    &store,
                    10 + app * 10 + minute,
                    0,
                    &format!("app{app}"),
                    "some work",
                )
                .await;
            }
        }
        generate_report(
            &store,
            &notes,
            ReportRange::MemoryDaily,
            0,
            3_600_000,
            None,
            Some("Asia/Kolkata"),
            cfg(),
            None,
            &AtomicBool::new(false),
        )
        .await
        .unwrap();
        assert!(notes.prompts(ACTIVITY_SYSTEM_PROMPT)[0]
            .contains("1970-01-01 05:30 to 1970-01-01 06:30 local time"));
    }

    #[tokio::test]
    async fn lowercase_kind_leaks_quote_into_activity() {
        let store = SqliteStore::open_in_memory().unwrap();
        let id = frame(&store, 5, 0, "Code", "We will ship the release on Friday").await;
        let model = Model::new(move |system: &str, _: &[RetrievedChunk]| {
            if system == NOTES_SYSTEM_PROMPT {
                format!("Decision [frame {id}] Ship it | \"ship the release on Friday\"")
            } else {
                "1 DECISION".into()
            }
        });
        let output = memory(&store, &model, 60).await.unwrap();
        let (activity, _) = output.markdown.split_once(REPORT_ITEMS_HEADING).unwrap();
        assert!(
            !activity.contains("ship the release on Friday"),
            "{activity}"
        );
    }

    #[tokio::test]
    async fn items_without_activity_are_partial_and_a_blank_selection_is_not_a_loss() {
        let store = SqliteStore::open_in_memory().unwrap();
        for minute in 0..5 {
            frame(
                &store,
                minute,
                0,
                "Code",
                "we will ship the release on Friday",
            )
            .await;
        }
        let item = |context: &[RetrievedChunk]| {
            format!(
                "DECISION [frame {}] Ship it | \"ship the release on Friday\"",
                context[0].frame_id
            )
        };
        let only_item = Model::new(move |system: &str, context: &[RetrievedChunk]| {
            if system == NOTES_SYSTEM_PROMPT {
                item(context)
            } else {
                String::new()
            }
        });
        let output = memory(&store, &only_item, 60).await.unwrap();
        assert!(
            output
                .markdown
                .contains("Ship it (\"ship the release on Friday\") [frame "),
            "{}",
            output.markdown
        );
        assert!(output.no_cited_line, "an item is not activity");
        assert!(
            !output.truncated && output.blank_passes == 0,
            "the blank selection pass lost nothing"
        );
    }

    #[tokio::test]
    async fn removed_activity_bullets_reach_the_saved_count() {
        let store = SqliteStore::open_in_memory().unwrap();
        for app in 0..2 {
            for minute in 0..4 {
                frame(
                    &store,
                    app * 10 + minute,
                    0,
                    &format!("app{app}"),
                    "some work",
                )
                .await;
            }
        }
        let model = Model::new(|system: &str, context: &[RetrievedChunk]| {
            let reply = obedient(system, context);
            if system == ACTIVITY_SYSTEM_PROMPT {
                format!("{reply}\n- invented")
            } else {
                reply
            }
        });
        let output = memory(&store, &model, 60).await.unwrap();
        assert_eq!(output.items_removed, 1);
        assert!(output
            .markdown
            .ends_with("1 line was removed because its source could not be checked."));
    }
}

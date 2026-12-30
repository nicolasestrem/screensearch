//! Recall report generation — Calendar-Grid Coverage Map-Reduce (`03 §8b`,
//! `docs/0.2.0.md` PR6).
//!
//! A weekly report must cover the *whole* week, not just its most-recent or
//! most-relevant frames. So the orchestrator does **not** grow the model context
//! window (that scales KV-cache VRAM and forces a sidecar relaunch); instead the
//! model window stays pinned flat and the **number of bounded passes scales with the
//! range**: the range is split into a per-period grid (one calendar period each),
//! every active period gets its own frame budget — so a dense Monday cannot starve a
//! quiet Saturday — and is summarized by **one or more** MAP passes (a period holding
//! more content than a single window is split into pass-sized sub-batches, so a dense day
//! is never truncated to one window). The per-period summaries are then combined by a
//! bounded hierarchical REDUCE. Coverage is structural in both axes: every period with
//! frames is summarized (the per-period floor guarantees each contributes), and within a
//! period every sampled frame is read across the split passes.
//!
//! Two retrieval paths feed the same map→reduce machinery (`docs/0.2.0.md` PR6):
//! - **coverage** (Daily / Weekly / Custom *without* a prompt): one group per active
//!   period, each evenly sampled across its own time window
//!   ([`Store::sample_frames_in_range`]);
//! - **relevance** (Custom *with* a prompt): the most relevant frames in the range via
//!   [`Store::hybrid_search`], grouped into token-budget batches.
//!
//! Grounding is always `content_text` (via [`Store::ocr_texts`], never raw text); the
//! report cites the frames the model actually read; empty ranges produce honest
//! no-evidence output with **no** sidecar call.
//!
//! Reports are an additive consumer of the insight engine (`03 §8b`, `§8e`, 0.4.5 D12): a
//! window report (daily, weekly, durable memory, custom range) appends an "insights in
//! window" context block rendered purely from the window's typed insight payloads — no
//! model call and no judgement language (`03 §7j.4`) — and appends nothing at all when the
//! window holds no renderable insight, so the framing is byte-identical to what this seam
//! predates. A failed insight read degrades to "no block", never to a failed report;
//! citations, the saved-report shape and the markdown/frontmatter stay untouched: every
//! insight line names the frame/session ids the model may cite.

use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::{anyhow, Result};
use traits::{
    effective_reply_budget, is_first_data_timeout, report_pass_reserve, AnswerProvider, Insight,
    InsightFilter, InsightPayload, OpenLoopSource, ReportConfig, ReportMode, ReportOutcome,
    ReportOutput, ReportPassOpts, ReportRange, ReportRun, RetrievedChunk, SearchHit, SearchQuery,
    SegmenterFrame, Store, TimeRange, TimelineBucket,
};

const DAY_MS: i64 = 86_400_000;

/// Coverage floor: every active period contributes at least this many frames, even
/// when the global cap (`reports.weekly_top_k`) would round its quota below it. Keeps
/// long ranges from collapsing coverage. A structural constant (not a user setting) —
/// bounded above by [`MAX_PERIODS`] so the floor can't blow past the global cap.
const MIN_FRAMES_PER_PERIOD: u32 = 3;
/// Children combined per parent at each hierarchical reduce level.
const REDUCE_FANOUT: usize = 6;
/// Cap on the period grid for long Custom ranges — beyond this the period widens to
/// multi-day buckets so the pass count stays bounded on weak hardware.
const MAX_PERIODS: u32 = 31;
/// Hard ceiling on total sidecar passes (map + reduce + final). If a pathological
/// density would exceed it, the report stops coarsening rather than adding calls and
/// is flagged `truncated` (honest framing).
const MAX_REPORT_PASSES: u32 = 64;
/// Cap on cited frame ids returned (the UI renders a subset anyway); the honest
/// `frames_summarized` count still reflects the full union.
const MAX_REPORT_CITATIONS: usize = 200;

/// Bound on the insights read that feeds a report's context block (`03 §8b`/`§8e`, P8
/// reports seam): the block is an additive context hint, not a dump of the insight table,
/// so the read is capped exactly like `GET /v1/insights`' own default.
const INSIGHTS_CONTEXT_LIMIT: u32 = 1000;

/// Token ceiling for the rendered insights block (a `est_tokens` estimate, the same
/// conservative unit the fit gate uses).
///
/// The read is capped at [`INSIGHTS_CONTEXT_LIMIT`] rows, but a row is not one token: a
/// `thread_activity` line carries its thread plus a reference per session, so a thousand rows can
/// dwarf the whole context window. The instruction is not a fixed cost any more, so it must be
/// bounded: past this budget the block stops listing rows and says how many it left out, which
/// keeps the highest-ranked insights and keeps the report's grounding intact.
const INSIGHTS_CONTEXT_TOKEN_BUDGET: usize = 1_200;

/// Fallback answer context window used only when the provider doesn't report its own
/// (e.g. a test fake) — matches the answer lane's `sidecar.ctx_size` default. The live
/// budget comes from [`AnswerProvider::answer_context_budget`] so a user-lowered
/// `ctx_size` is respected. A heuristic for the reduce-fits gate and batch splitting
/// only — the inference crate's `build_summary_messages` is the hard bound that actually
/// prevents an overflowing prompt.
const REPORT_CTX_TOKENS: usize = 8192;

/// MAP step: summarize one slice (period / batch) into a terse paragraph.
const MAP_SYSTEM_PROMPT: &str = "You summarize one slice of the user's screen activity \
from the provided content snippets, each tagged with its source frame id. Write a \
short, factual paragraph of what the user worked on and saw in this slice. Use ONLY \
the snippets — do not invent activity. Be terse; this will be combined with other \
slices.";

/// REDUCE step: combine several slice summaries into one, preserving time order.
const REDUCE_SYSTEM_PROMPT: &str = "You combine several section summaries of the user's \
screen activity into a single coherent, factual summary. Merge overlapping themes, \
keep the chronological order, and use ONLY the provided summaries — do not invent \
activity.";

/// FINAL step: write the user-facing report from snippets and/or section summaries.
const FINAL_SYSTEM_PROMPT: &str = "You write the user's recall report from the provided \
material (content snippets and/or dated section summaries) about their screen activity \
over a time range. Produce clear, well-structured markdown: a short overview, then the \
key activities and topics grouped sensibly and in time order. Use ONLY the provided \
material and be specific. If it shows little or no evidence, say so plainly rather \
than inventing activity.";

/// A callback the orchestrator invokes before each pass so the command can emit a
/// `report_progress` event. Kept impl-agnostic (the kernel never depends on Tauri):
/// `(stage_label, done, total)`.
pub type ReportProgress<'a> = dyn Fn(&str, u32, u32) + Send + Sync + 'a;

/// One slice of work fed to the MAP step: a human label plus its content chunks.
#[derive(Clone)]
struct Group {
    label: String,
    chunks: Vec<RetrievedChunk>,
}

enum CoverageScope {
    TimeRange,
    Session(Vec<SegmenterFrame>),
}

#[derive(Clone, Copy)]
struct EvidenceFrame {
    frame_id: i64,
    captured_at: i64,
}

/// Generates a recall report over `[start, end)` (`03 §8b`). `range`/`prompt` select
/// the retrieval path and framing; `timezone` is the saved IANA zone for durable
/// memory reports (local calendar-day coverage grid, `03 §8c`) and `None` keeps the
/// legacy exact-UTC behavior; `cfg` carries the settings-derived knobs. Emits
/// progress via `progress` and cooperatively cancels (between passes) when `cancel`
/// is set. Returns the assembled [`ReportOutput`] (markdown + citations + auditable
/// coverage/cost metadata). Errors (a sidecar failure, or cancellation) propagate as
/// `Err`; the command maps them.
#[allow(clippy::too_many_arguments)]
pub async fn generate_report(
    store: &dyn Store,
    answer: &dyn AnswerProvider,
    range: ReportRange,
    start: i64,
    end: i64,
    prompt: Option<&str>,
    timezone: Option<&str>,
    cfg: ReportConfig,
    progress: Option<&ReportProgress<'_>>,
    cancel: &AtomicBool,
) -> Result<ReportOutput> {
    generate_report_scoped(
        store,
        answer,
        range,
        start,
        end,
        prompt,
        timezone,
        cfg,
        progress,
        cancel,
        CoverageScope::TimeRange,
    )
    .await
}

/// Runs the existing coverage-first report pipeline over exactly one persisted
/// session's owned frames. Different session tracks may overlap in time, so the
/// source is `frames.session_id`, never a time-range fallback.
pub async fn generate_session_recap(
    store: &dyn Store,
    answer: &dyn AnswerProvider,
    session_id: i64,
    cfg: ReportConfig,
    progress: Option<&ReportProgress<'_>>,
    cancel: &AtomicBool,
) -> Result<ReportOutput> {
    let session = store
        .get_session(session_id)
        .await?
        .ok_or_else(|| anyhow!("session {session_id} not found"))?;
    let frames = store.session_frames_meta(session_id).await?;
    let start = frames
        .first()
        .map_or(session.started_at, |frame| frame.captured_at);
    let end = frames
        .last()
        .map(|frame| frame.captured_at.saturating_add(1))
        .or_else(|| session.ended_at.map(|ended| ended.saturating_add(1)))
        .unwrap_or_else(|| session.started_at.saturating_add(1))
        .max(start.saturating_add(1));
    generate_report_scoped(
        store,
        answer,
        ReportRange::Custom,
        start,
        end,
        None,
        None,
        cfg,
        progress,
        cancel,
        CoverageScope::Session(frames),
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn generate_report_scoped(
    store: &dyn Store,
    answer: &dyn AnswerProvider,
    range: ReportRange,
    start: i64,
    end: i64,
    prompt: Option<&str>,
    timezone: Option<&str>,
    cfg: ReportConfig,
    progress: Option<&ReportProgress<'_>>,
    cancel: &AtomicBool,
    scope: CoverageScope,
) -> Result<ReportOutput> {
    let prompt = if range == ReportRange::MemoryDaily {
        None
    } else {
        prompt
    };
    let prompt = prompt.map(str::trim).filter(|p| !p.is_empty());
    // Budget the batch/reduce planning against the provider's *actual* answer-lane context
    // window — the user can lower `sidecar.ctx_size`, and assuming a larger window would let
    // the planner pack summaries the sidecar then silently truncates. Falls back to the
    // pinned default for providers that don't report one (e.g. the test fake).
    let ctx_tokens = answer
        .answer_context_budget()
        .map(|c| c as usize)
        .unwrap_or(REPORT_CTX_TOKENS);
    let budget = PassBudget::new(&cfg, ctx_tokens);

    // --- Insights in window (P8 reports seam, `03 §8b`/`§8e`, 0.4.5 D12) ---
    // Additive context for a window report: typed, evidenced statements already derived for
    // `[start, end)`, rendered without a model call. A session recap keeps its own scope (the
    // named session's frames) and gets no window block; a failed read, zero insights or an
    // unrenderable payload leave the framing byte-for-byte unchanged. Rendered before
    // planning because the final pass reserves its cost (`03 §8b`).
    let insights_block = if matches!(scope, CoverageScope::TimeRange) {
        insights_context_for_window(store, start, end).await
    } else {
        String::new()
    };
    let final_prompt = instruction_with_insights(
        final_instruction(range, prompt, start, end),
        &insights_block,
    );

    // --- Grouping: relevance batches (prompt) vs coverage grid (time) ---
    // `search_cap_hit` is the relevance path's only truncation signal (`03 §8c` Coverage
    // outcome): more relevant frames likely existed beyond the search cap.
    let (periods, periods_total, search_cap_hit, coverage) = if let Some(p) = prompt {
        let hits = store
            .hybrid_search(&SearchQuery {
                text: p.to_string(),
                limit: cfg.weekly_top_k,
                time_range: Some(TimeRange { start, end }),
                include_chrome: false,
            })
            .await?;
        let retrieved = hits.len() as u64;
        let chunks = hydrate_hits(store, hits).await?;
        let per_batch = budget.map_content_budget(&map_instruction("part 9999", "range"));
        let batches = split_chunks_into_batches(chunks, per_batch);
        let groups: Vec<Group> = batches
            .into_iter()
            .enumerate()
            .map(|(i, chunks)| Group {
                label: format!("part {}", i + 1),
                chunks,
            })
            .collect();
        let periods_total = groups.len() as u32;
        (
            groups,
            periods_total,
            retrieved >= u64::from(cfg.weekly_top_k),
            false,
        )
    } else {
        // Coverage grid: legacy Daily/Weekly/Custom (and any window without a saved
        // zone) keep the uniform UTC grid. A durable memory report that carries its
        // saved IANA zone uses local calendar-day periods instead (`03 §8c`) so a
        // DST-transition day counts once (25 h day → one period) and N local days →
        // N periods; long spans group whole local days to stay under `MAX_PERIODS`.
        let (buckets, periods_total, local_days) = match (range, timezone, &scope) {
            (ReportRange::MemoryDaily, Some(zone), CoverageScope::TimeRange) => {
                let periods =
                    crate::memory_schedule::local_day_grid(zone, start, end, MAX_PERIODS)?;
                let mut buckets = Vec::with_capacity(periods.len());
                for (bucket_start, bucket_end) in periods {
                    // One count query per local-day period (`bucket_count = 1`
                    // returns the whole period as a single sparse bucket), mirroring
                    // the existing per-period sampling query below.
                    let count = store
                        .timeline_buckets(bucket_start, bucket_end, 1)
                        .await?
                        .first()
                        .map_or(0, |bucket| bucket.count);
                    buckets.push(TimelineBucket {
                        start: bucket_start,
                        end: bucket_end,
                        count,
                    });
                }
                let total = buckets.len() as u32;
                (buckets, total, true)
            }
            _ => {
                let grid = grid_size(start, end, MAX_PERIODS);
                let buckets = match &scope {
                    CoverageScope::TimeRange => store.timeline_buckets(start, end, grid).await?,
                    CoverageScope::Session(frames) => session_buckets(frames, start, end, grid),
                };
                (buckets, grid, false)
            }
        };
        let counts: Vec<u32> = buckets.iter().map(|b| b.count).collect();
        let quotas = plan_depth(&counts, cfg.daily_top_k, cfg.weekly_top_k);
        // Sample each active period's frames (one windowed query per period — inherent to
        // per-period coverage), then hydrate **all** of them with a single bulk `ocr_texts`
        // read rather than one query per period (avoids an N+1 over the grid).
        let mut periods_frames: Vec<Vec<EvidenceFrame>> = Vec::with_capacity(buckets.len());
        for (b, quota) in buckets.iter().zip(quotas) {
            let frames = match &scope {
                CoverageScope::TimeRange => store
                    .sample_frames_in_range(b.start, b.end, quota)
                    .await?
                    .into_iter()
                    .map(|frame| EvidenceFrame {
                        frame_id: frame.frame_id,
                        captured_at: frame.captured_at,
                    })
                    .collect(),
                CoverageScope::Session(frames) => {
                    sample_session_bucket(frames, b.start, b.end, quota)
                }
            };
            periods_frames.push(frames);
        }
        let all_ids: Vec<i64> = periods_frames
            .iter()
            .flatten()
            .map(|f| f.frame_id)
            .collect();
        let texts = store.ocr_texts(&all_ids).await?;
        let mut groups = Vec::new();
        for (index, (b, frames)) in buckets.iter().zip(periods_frames).enumerate() {
            let day = if local_days {
                // Local calendar periods are consecutive; the index is the local day
                // ordinal (25 h/23 h days still count once).
                index as i64 + 1
            } else {
                ((b.start - start) / DAY_MS + 1).max(1)
            };
            let chunks: Vec<RetrievedChunk> = frames
                .into_iter()
                .filter_map(|f| {
                    texts
                        .get(&f.frame_id)
                        .filter(|t| !t.trim().is_empty())
                        .map(|t| RetrievedChunk {
                            frame_id: f.frame_id,
                            text: t.clone(),
                            score: 0.0,
                            captured_at: f.captured_at,
                            session: None,
                            label: traits::ChunkLabel::Frame,
                        })
                })
                .collect();
            if !chunks.is_empty() {
                groups.push(Group {
                    label: format!("day {day}"),
                    chunks,
                });
            }
        }
        (groups, periods_total, false, true)
    };

    // --- Thinning to the pass budget (`03 §8b` Sampling depth) ---
    // After hydration and before any model call: a coverage sample whose planned map +
    // reduce + final passes exceed `MAX_REPORT_PASSES` is thinned evenly per period (never
    // below `MIN_FRAMES_PER_PERIOD`). The thinned sample is the sample — sampling, never
    // truncation.
    let periods = if coverage {
        let min_frames = cfg.map_reduce_min_frames as usize;
        thin_to_pass_budget(periods, |candidate| {
            let groups = split_groups_to_fit(candidate.to_vec(), budget, "range");
            let frames: usize = candidate.iter().map(|g| g.chunks.len()).sum();
            let collapse = collapses(&groups, frames, min_frames, budget, &final_prompt);
            planned_passes(groups.len(), 0, collapse)
        })
    } else {
        periods
    };

    let frames_sampled: usize = periods.iter().map(|g| g.chunks.len()).sum();
    if frames_sampled == 0 {
        return Ok(empty_output(periods_total));
    }

    // Bound every group to a single map pass. The map step summarizes each group in exactly
    // one pass, and a dense period — or a whole single-period Daily range, which is one
    // group — can hold far more content than one 8192 window. Without this it would be
    // summarized in one truncated pass, silently dropping frames despite the per-period
    // coverage guarantee (the daily-report "more was captured than summarized" bug). Splitting
    // an over-large group into pass-sized sub-batches lets the map fan out *within* the period
    // and the reduce fold the parts back, so coverage is complete, not merely per-period.
    // Preserve period membership before splitting; count only periods with actually read frames.
    let period_frames: Vec<std::collections::HashSet<i64>> = periods
        .iter()
        .map(|group| group.chunks.iter().map(|chunk| chunk.frame_id).collect())
        .collect();
    let covered_periods = |ids: &[i64]| {
        period_frames
            .iter()
            .filter(|period| ids.iter().any(|id| period.contains(id)))
            .count() as u32
    };
    let groups = if coverage {
        split_groups_to_fit(periods, budget, "range")
    } else {
        periods
    };

    let mut runner = PassRunner::new(answer, cfg.pass_opts(), cancel);

    // --- Single-pass fast path (small ranges that fit one window) ---
    // Collapse to a single final pass only when the whole report genuinely fits the final
    // pass's own budget (its system prompt and the instruction with any insights block): a
    // lone fitted group or a small report (<= `map_reduce_min_frames` frames) collapses
    // *iff* its combined content fits, so the planner and the packer reserve the same cost
    // and no planned frame is dropped at packing time.
    let collapse = collapses(
        &groups,
        frames_sampled,
        cfg.map_reduce_min_frames as usize,
        budget,
        &final_prompt,
    );
    let (markdown, read, mode) = if collapse {
        emit(progress, "Writing report", 1, 1);
        let mut all: Vec<RetrievedChunk> = groups.into_iter().flat_map(|g| g.chunks).collect();
        if prompt.is_none() {
            all.sort_by_key(|c| c.captured_at); // coverage report narrates a timeline
        }
        let Some((markdown, cited)) = runner
            .run(PassStage::Final, FINAL_SYSTEM_PROMPT, &final_prompt, &all)
            .await?
        else {
            return Err(BlankFinalPass.into());
        };
        (markdown, cited, ReportMode::SinglePass)
    } else {
        let materials = groups.into_iter().map(Material::Group).collect();
        let Some(done) = run_map_reduce(
            &mut runner,
            materials,
            "range",
            &final_prompt,
            budget,
            progress,
        )
        .await?
        else {
            return Ok(empty_output(periods_total));
        };
        (done.markdown, done.frame_ids, ReportMode::MapReduce)
    };

    let (cited, frame_ids) = report_citations(read);
    let summarized = frame_ids.len() as u32;
    let unsummarized = (frames_sampled as u32).saturating_sub(summarized);
    let periods_covered = covered_periods(&frame_ids);
    Ok(ReportOutput {
        markdown,
        cited_frame_ids: cited,
        frame_ids,
        mode,
        periods_total,
        periods_covered,
        frames_sampled: frames_sampled as u32,
        frames_summarized: summarized,
        passes: runner.passes,
        truncated: search_cap_hit || runner.ceiling || runner.blank > 0 || unsummarized > 0,
        pass_ceiling_reached: runner.ceiling,
        blank_passes: runner.blank,
        pass_retries: runner.retries,
        frames_unsummarized: unsummarized,
        evidence_unreadable: false,
        no_cited_line: false,
        items_removed: 0,
    })
}

/// Weekly synthesis (`03 §8e`): one report over a week's saved daily reports, running
/// through the same map → reduce → final machinery and the same prompts as every other
/// report — no second engine, no second model path. Inputs are exactly the saved dailies
/// that own a local day of the week in this run's saved zone (via
/// `Store::saved_daily_runs` and [`weekly_consumed_with_dates`]: a multi-day or explicit
/// range run and a daily saved under another zone are never consumed, so a date is never
/// credited by a run that does not own it): their recorded evidence IDs are re-read in one
/// bulk hydration (`Store::ocr_texts`) — never a fresh sample of the raw window — and a
/// day whose recorded evidence is gone (retention) contributes its saved prose as a
/// pre-computed section node, so a pruned frame can never silently drop a day. Each day is
/// labelled with its own persisted local date, its daily run ID and its recorded session
/// IDs, and the consumed manifest rides the collapse/final framing, so every item the
/// model writes can cite the daily run, frame and session IDs the framing requires — on
/// the single-pass collapse too, where day labels never reach the model as nodes. A window
/// whose saved dailies yield no material at all returns the honest empty output; the
/// service layer decides that a positive probe with no material is a generation failure.
#[allow(clippy::too_many_arguments)]
pub async fn generate_weekly_synthesis(
    store: &dyn Store,
    answer: &dyn AnswerProvider,
    dailies: &[ReportRun],
    start: i64,
    end: i64,
    timezone: &str,
    cfg: ReportConfig,
    progress: Option<&ReportProgress<'_>>,
    cancel: &AtomicBool,
) -> Result<ReportOutput> {
    let ctx_tokens = answer
        .answer_context_budget()
        .map(|c| c as usize)
        .unwrap_or(REPORT_CTX_TOKENS);
    let budget = PassBudget::new(&cfg, ctx_tokens);
    let days = weekly_day_periods(timezone, start, end)?;
    let periods_total = days.len() as u32;
    let week_label = crate::memory_schedule::week_label(timezone, start)?;

    // --- Weekly inputs (`03 §8e`): the saved dailies that own a local day of this week in
    // this run's own zone, paired with the date they own and kept in persisted (day) order.
    let consumed = weekly_consumed_with_dates(dailies, start, end, timezone)?;

    // One bulk hydration of every consumed daily's recorded evidence IDs (deduplicated,
    // first occurrence wins). This is the only evidence read — the weekly never re-samples
    // the raw window.
    let mut evidence_ids: Vec<i64> = Vec::new();
    let mut seen_ids = std::collections::HashSet::new();
    for (run, _) in &consumed {
        if let Some(result) = &run.result {
            for id in &result.frame_ids {
                if seen_ids.insert(*id) {
                    evidence_ids.push(*id);
                }
            }
        }
    }
    let texts = store.ocr_texts(&evidence_ids).await?;

    // Day materials in persisted order (the store returns runs oldest first); every day is
    // labelled by its own persisted provenance, and the same labels form the consumed
    // manifest the collapse/final framing carries. A day whose recorded evidence is no
    // longer readable contributes its saved prose as a pre-computed section node, carrying
    // the evidence IDs that daily still records, so retention never erases its provenance.
    let mut materials: Vec<Material> = Vec::new();
    let mut manifest: Vec<String> = Vec::new();
    let mut frame_dates: std::collections::BTreeMap<i64, String> =
        std::collections::BTreeMap::new();
    for (run, date) in &consumed {
        let Some(result) = &run.result else { continue };
        let label = weekly_day_label(date, &run.run_id, &result.session_ids);
        manifest.push(label.clone());
        let chunks: Vec<RetrievedChunk> = result
            .frame_ids
            .iter()
            .filter_map(|id| {
                texts
                    .get(id)
                    .filter(|text| !text.trim().is_empty())
                    .map(|text| RetrievedChunk {
                        frame_id: *id,
                        text: text.clone(),
                        score: 0.0,
                        captured_at: run.window_start,
                        session: None,
                        label: traits::ChunkLabel::Frame,
                    })
            })
            .collect();
        if chunks.is_empty() {
            let prose = result.markdown.trim();
            if !prose.is_empty() {
                materials.push(Material::Node(Node {
                    text: format!("{label}: {prose}"),
                    frame_ids: result.frame_ids.clone(),
                    saved_dates: vec![date.clone()],
                }));
            }
        } else {
            for chunk in &chunks {
                frame_dates.insert(chunk.frame_id, date.clone());
            }
            materials.push(Material::Group(Group { label, chunks }));
        }
    }
    if materials.is_empty() {
        return Ok(empty_output(periods_total));
    }
    // Recorded evidence that could not be read back (retention) or carried no text is lost
    // retained evidence, not sampling — the one weekly truncation cause that predates the
    // engine. Measured over distinct frame IDs before any thinning.
    let readable: std::collections::BTreeSet<i64> = materials
        .iter()
        .filter_map(|material| match material {
            Material::Group(group) => Some(group.chunks.iter().map(|chunk| chunk.frame_id)),
            Material::Node(_) => None,
        })
        .flatten()
        .collect();
    let evidence_unreadable = readable.len() < evidence_ids.len();

    // The consumed manifest rides the collapse/final framing: the citation demand names the
    // daily run of every day described, and the manifest makes it satisfiable on both paths
    // (the collapse flattens day labels away; the reduce path is where the user-facing
    // prose is written).
    //
    // The week's insights (`03 §8e`, P8 reports seam) are additive context in the same
    // framing — rendered without a model call, and appended only when they render, so a week
    // with none is framed byte-for-byte as before.
    let insights_block = insights_context_for_window(store, start, end).await;
    let final_prompt = instruction_with_insights(
        format!(
            "{}\n\n{}",
            weekly_final_instruction(&week_label, start, end),
            weekly_manifest(&manifest)
        ),
        &insights_block,
    );

    // --- Thinning to the pass budget (`03 §8b` Sampling depth), before any model call ---
    // Each evidence day is a period; saved-prose days need no map pass but still feed the
    // reduce, so they count as extra nodes in the plan.
    let saved_nodes = materials
        .iter()
        .filter(|material| matches!(material, Material::Node(_)))
        .count();
    let min_frames = cfg.map_reduce_min_frames as usize;
    let mut day_groups: Vec<Group> = Vec::new();
    let mut order: Vec<Option<Node>> = Vec::new();
    for material in materials {
        match material {
            Material::Group(group) => {
                day_groups.push(group);
                order.push(None);
            }
            Material::Node(node) => order.push(Some(node)),
        }
    }
    let day_groups = thin_to_pass_budget(day_groups, |candidate| {
        let groups = split_groups_to_fit(candidate.to_vec(), budget, "week");
        let frames: usize = candidate.iter().map(|g| g.chunks.len()).sum();
        let collapse =
            saved_nodes == 0 && collapses(&groups, frames, min_frames, budget, &final_prompt);
        planned_passes(groups.len(), saved_nodes, collapse)
    });
    // Sampled evidence is measured in distinct frame IDs — the same unit as
    // `frames_summarized` — so a base daily and its regenerate revision consuming the same
    // frames neither inflates the recorded total nor fakes a sampling shortfall.
    let sampled: std::collections::BTreeSet<i64> = day_groups
        .iter()
        .flat_map(|group| group.chunks.iter().map(|chunk| chunk.frame_id))
        .collect();
    let frames_sampled = sampled.len();

    // Re-interleave the (thinned) evidence days with the saved-prose days in day order, each
    // evidence day split to fit one map pass.
    let mut day_groups = day_groups.into_iter();
    let mut materials: Vec<Material> = Vec::new();
    for slot in order {
        match slot {
            Some(node) => materials.push(Material::Node(node)),
            None => {
                let group = day_groups
                    .next()
                    .expect("one thinned group per evidence day");
                for part in split_groups_to_fit(vec![group], budget, "week") {
                    materials.push(Material::Group(part));
                }
            }
        }
    }

    let mut runner = PassRunner::new(answer, cfg.pass_opts(), cancel);

    // --- Single-pass fast path (mirrors the daily coverage path) ---
    // Collapse only when every day contributes live evidence and the evidence fits the final
    // pass's own budget. With saved-prose nodes in play the reduce/final path runs so days
    // keep their order.
    let groups_only: Vec<&Group> = materials
        .iter()
        .filter_map(|material| match material {
            Material::Group(group) => Some(group),
            Material::Node(_) => None,
        })
        .collect();
    let collapse = saved_nodes == 0
        && collapses_refs(
            &groups_only,
            frames_sampled,
            min_frames,
            budget,
            &final_prompt,
        );
    let (markdown, read, mode, consumed_saved_dates) = if collapse {
        emit(progress, "Writing report", 1, 1);
        let mut all: Vec<RetrievedChunk> = materials
            .into_iter()
            .flat_map(|material| match material {
                Material::Group(group) => group.chunks,
                Material::Node(_) => Vec::new(),
            })
            .collect();
        all.sort_by_key(|chunk| chunk.captured_at); // the week narrates in day order
        let Some((markdown, cited)) = runner
            .run(PassStage::Final, FINAL_SYSTEM_PROMPT, &final_prompt, &all)
            .await?
        else {
            return Err(BlankFinalPass.into());
        };
        (
            markdown,
            cited,
            ReportMode::SinglePass,
            std::collections::BTreeSet::new(),
        )
    } else {
        let Some(done) = run_map_reduce(
            &mut runner,
            materials,
            "week",
            &final_prompt,
            budget,
            progress,
        )
        .await?
        else {
            return Ok(empty_output(periods_total));
        };
        // `03 §8e`: a saved-prose day is represented when the final pass read the node that
        // carries its prose.
        let consumed: std::collections::BTreeSet<String> = done.saved_dates.into_iter().collect();
        (
            done.markdown,
            done.frame_ids,
            ReportMode::MapReduce,
            consumed,
        )
    };

    let (cited, frame_ids) = report_citations(read);
    let summarized = frame_ids.len() as u32;
    let read_ids: std::collections::HashSet<i64> = frame_ids.iter().copied().collect();
    let unsummarized = sampled.iter().filter(|id| !read_ids.contains(id)).count() as u32;
    let periods_covered = covered_local_days(&frame_dates, &consumed_saved_dates, &frame_ids);
    Ok(ReportOutput {
        markdown,
        cited_frame_ids: cited,
        frame_ids,
        mode,
        periods_total,
        periods_covered,
        frames_sampled: frames_sampled as u32,
        frames_summarized: summarized,
        passes: runner.passes,
        truncated: evidence_unreadable || runner.ceiling || runner.blank > 0 || unsummarized > 0,
        pass_ceiling_reached: runner.ceiling,
        blank_passes: runner.blank,
        pass_retries: runner.retries,
        frames_unsummarized: unsummarized,
        evidence_unreadable,
        no_cited_line: false,
        items_removed: 0,
    })
}

/// The week's local-day periods with their `YYYY-MM-DD` dates (`03 §8e`): the weekly
/// window is an ISO week, so the shared local-day enumeration
/// ([`crate::memory_schedule::window_local_dates`]) is exactly one period per local date
/// (a DST-transition day stays one period).
fn weekly_day_periods(timezone: &str, start: i64, end: i64) -> Result<Vec<(String, i64, i64)>> {
    crate::memory_schedule::window_local_day_periods(timezone, start, end)
}

/// Whether a saved daily owns one local date of the week (`03 §8e` weekly inputs and
/// coverage): saved in the weekly run's own zone, not an explicit range run, its
/// **persisted** `local_date` is that date, and its own window lies **entirely inside**
/// that date's local period. A manual multi-day or date-range run spans more than one
/// local day and never covers one; a daily saved under another zone is never silently
/// re-labelled into this zone — it credits nothing, so its dates stay missing/partial.
fn daily_owns_local_date(
    run: &ReportRun,
    date: &str,
    day_start: i64,
    day_end: i64,
    timezone: &str,
) -> bool {
    run.requested_range.is_none()
        && run.timezone == timezone
        && run.local_date == date
        && run.window_start >= day_start
        && run.window_end <= day_end
}

/// Every weekly-consumable saved daily paired with the local date it owns (`03 §8e`
/// inputs), in the given order. A multi-day or explicit range run, a run saved under
/// another zone, and a finished run without a saved result are not consumed — they are
/// not "the saved daily reports in the window".
fn weekly_consumed_with_dates<'a>(
    dailies: &'a [ReportRun],
    start: i64,
    end: i64,
    timezone: &str,
) -> Result<Vec<(&'a ReportRun, String)>> {
    let days = weekly_day_periods(timezone, start, end)?;
    Ok(dailies
        .iter()
        .filter(|run| run.result.is_some())
        .filter_map(|run| {
            days.iter()
                .find_map(|(date, day_start, day_end)| {
                    daily_owns_local_date(run, date, *day_start, *day_end, timezone)
                        .then(|| date.clone())
                })
                .map(|date| (run, date))
        })
        .collect())
}

/// The saved dailies a weekly synthesis may consume (`03 §8e` inputs), as owned runs:
/// exactly those that own a local date of `[start, end)` in `timezone` — see
/// [`daily_owns_local_date`]. Multi-day and explicit range runs and dailies saved under
/// another zone are excluded; their dates are never credited, so the week cannot be
/// saved as complete coverage.
pub(crate) fn weekly_consumed_dailies(
    dailies: &[ReportRun],
    start: i64,
    end: i64,
    timezone: &str,
) -> Result<Vec<ReportRun>> {
    Ok(weekly_consumed_with_dates(dailies, start, end, timezone)?
        .into_iter()
        .map(|(run, _)| run.clone())
        .collect())
}

/// The four promotable weekly headings (`03 §8e`), in report order. Promotion reads
/// top-level `- ` items under exactly these headings (`src-tauri/src/promotion.rs`),
/// so the citation check validates the same items the user can later promote.
const WEEKLY_PROMOTABLE_HEADINGS: [&str; 4] = [
    "Activity",
    "Explicitly evidenced decisions",
    "Open questions",
    "Next steps",
];

/// One consumed day's provenance tokens: the daily run IDs that own the day (a base run
/// and its revisions all own it) plus the frame and session IDs their saved reports
/// record. A saved daily whose raw evidence was pruned still contributes its recorded
/// IDs — retention must not erase provenance the source daily still carries.
#[derive(Default)]
struct WeeklyDayProvenance<'a> {
    run_ids: Vec<&'a str>,
    frame_ids: Vec<i64>,
    session_ids: Vec<i64>,
}

impl WeeklyDayProvenance<'_> {
    /// Whether `text` cites at least one of this day's provenance tokens.
    fn cited_in(&self, text: &str) -> bool {
        self.run_ids.iter().any(|id| mentions_run_id(text, id))
            || self
                .frame_ids
                .iter()
                .any(|id| mentions_numeric_id(text, *id))
            || self
                .session_ids
                .iter()
                .any(|id| mentions_numeric_id(text, *id))
    }
}

/// The consumed dailies' provenance, keyed by the local date each run owns.
fn weekly_day_provenance(
    consumed: &[ReportRun],
) -> std::collections::BTreeMap<String, WeeklyDayProvenance<'_>> {
    let mut days: std::collections::BTreeMap<String, WeeklyDayProvenance<'_>> =
        std::collections::BTreeMap::new();
    for run in consumed {
        let Some(result) = &run.result else {
            continue;
        };
        let day = days.entry(run.local_date.clone()).or_default();
        if !run.run_id.is_empty() && !day.run_ids.contains(&run.run_id.as_str()) {
            day.run_ids.push(run.run_id.as_str());
        }
        for id in &result.frame_ids {
            if !day.frame_ids.contains(id) {
                day.frame_ids.push(*id);
            }
        }
        for id in &result.session_ids {
            if !day.session_ids.contains(id) {
                day.session_ids.push(*id);
            }
        }
    }
    days
}

/// Whole-token match for an opaque ID (daily run ID, UUID): a match embedded in a
/// longer identifier (`xdaily-7`, `daily-70`) is not a citation.
fn mentions_run_id(text: &str, id: &str) -> bool {
    let is_id_char = |c: char| c.is_ascii_alphanumeric() || c == '-' || c == '_';
    text.match_indices(id).any(|(at, matched)| {
        let before = text[..at].chars().next_back();
        let after = text[at + matched.len()..].chars().next();
        !before.is_some_and(is_id_char) && !after.is_some_and(is_id_char)
    })
}

/// Whole-number match for a frame or session ID: only an adjacent digit makes it part
/// of a larger number, so `frame 101`, `[101]` and `101, 102` all cite 101.
fn mentions_numeric_id(text: &str, id: i64) -> bool {
    let id = id.to_string();
    text.match_indices(id.as_str()).any(|(at, matched)| {
        let before = text[..at].chars().next_back();
        let after = text[at + matched.len()..].chars().next();
        !before.is_some_and(|c| c.is_ascii_digit()) && !after.is_some_and(|c| c.is_ascii_digit())
    })
}

/// Whether `text` names a consumed local date as a date token — `2026-10-12` but not the
/// date part of an RFC3339 timestamp (`2026-10-12T…`) or a longer word.
fn mentions_local_date(text: &str, date: &str) -> bool {
    text.match_indices(date).any(|(at, matched)| {
        let before = text[..at].chars().next_back();
        let after = text[at + matched.len()..].chars().next();
        !before.is_some_and(|c| c.is_ascii_alphanumeric())
            && !after.is_some_and(|c| c.is_ascii_alphanumeric())
    })
}

/// ATX heading text without the closing hashes Markdown permits (`## Activity ##`),
/// matching the promotion parser (`src-tauri/src/memory_files.rs::heading_title`).
fn weekly_heading_title(line: &str) -> Option<&str> {
    let rest = line
        .strip_prefix("## ")
        .or_else(|| line.strip_prefix("##\t"))?;
    let trimmed = rest.trim_end();
    let without_hashes = trimmed.trim_end_matches('#');
    if without_hashes.len() == trimmed.len() {
        return Some(trimmed);
    }
    let head = without_hashes.trim_end();
    if head.len() == without_hashes.len() {
        // No whitespace before the hashes: they are part of the title, not a close.
        return Some(trimmed);
    }
    Some(head)
}

/// A Markdown fenced-code region, with the same delimiter rules as the promotion and UI
/// parsers: a `## heading` or `- item` inside a fence is content, never a boundary.
#[derive(Default)]
struct WeeklyFence {
    open: Option<(char, usize)>,
}

impl WeeklyFence {
    /// True for a delimiter line and for every line inside the fenced region.
    fn contains_line(&mut self, line: &str) -> bool {
        let Some((character, length, rest)) = weekly_fence_delimiter(line) else {
            return self.open.is_some();
        };
        match self.open {
            None => {
                // A backtick fence's info string cannot contain a backtick
                // (CommonMark), so such a line is an inline code span, not an opener.
                if character == '`' && rest.contains('`') {
                    return false;
                }
                self.open = Some((character, length));
                true
            }
            Some((opened, opened_length)) => {
                if character == opened && length >= opened_length && rest.trim().is_empty() {
                    self.open = None;
                }
                true
            }
        }
    }
}

/// `(fence character, run length, text after the run)` for a line that could open or
/// close a fenced block; `None` for every other line.
fn weekly_fence_delimiter(line: &str) -> Option<(char, usize, &str)> {
    let line = line.trim_end_matches(['\r', '\n']);
    let indent = line.len() - line.trim_start_matches(' ').len();
    if indent > 3 {
        return None;
    }
    let rest = &line[indent..];
    let character = rest.chars().next()?;
    if character != '`' && character != '~' {
        return None;
    }
    let length = rest.chars().take_while(|c| *c == character).count();
    if length < 3 {
        return None;
    }
    Some((character, length, &rest[length..]))
}

/// The generated markdown's non-fenced lines — the only lines a claim can live on.
fn weekly_body_lines(markdown: &str) -> Vec<&str> {
    let mut fence = WeeklyFence::default();
    markdown
        .lines()
        .filter(|line| !fence.contains_line(line))
        .collect()
}

/// Every top-level `- ` item in the generated markdown, fence-aware — the unit a weekly
/// claim is written as (and the unit promotion can carry).
fn weekly_items(markdown: &str) -> Vec<String> {
    let mut fence = WeeklyFence::default();
    markdown
        .lines()
        .filter_map(|line| {
            if fence.contains_line(line) {
                return None;
            }
            line.trim_end()
                .strip_prefix("- ")
                .filter(|text| !text.is_empty())
                .map(str::to_string)
        })
        .collect()
}

/// The top-level `- ` items under the four promotable headings, read exactly like the
/// promotion parser: headings case-insensitive with closing hashes tolerated, fenced
/// content skipped, a top-level `# ` heading ending the section.
fn weekly_promotable_items(markdown: &str) -> Vec<String> {
    let mut current = false;
    let mut fence = WeeklyFence::default();
    let mut items = Vec::new();
    for line in markdown.lines() {
        let line = line.trim_end();
        if fence.contains_line(line) {
            continue;
        }
        if let Some(title) = weekly_heading_title(line) {
            current = WEEKLY_PROMOTABLE_HEADINGS
                .iter()
                .any(|heading| title.trim().eq_ignore_ascii_case(heading));
            continue;
        }
        if line == "#" || line.starts_with("# ") {
            current = false;
            continue;
        }
        if !current {
            continue;
        }
        if let Some(text) = line.strip_prefix("- ") {
            if !text.is_empty() {
                items.push(text.to_string());
            }
        }
    }
    items
}

/// Whether one promotable item is traceable (`03 §8e`): an item that names a consumed
/// local date must cite that day's provenance; an item that names no date must cite at
/// least one consumed day's. An item naming a date that no consumed daily owns has no
/// token to demand and falls back to the general rule.
fn weekly_item_is_traceable(
    item: &str,
    days: &std::collections::BTreeMap<String, WeeklyDayProvenance<'_>>,
) -> bool {
    let mut names_day = false;
    for (date, day) in days {
        if mentions_local_date(item, date) {
            names_day = true;
            if !day.cited_in(item) {
                return false;
            }
        }
    }
    names_day || days.values().any(|day| day.cited_in(item))
}

/// `03 §8e` citation rule: a weekly report citing no daily run for a day it describes is
/// a defect. Every top-level item under the four promotable headings (`Activity`,
/// `Explicitly evidenced decisions`, `Open questions`, `Next steps`) must cite at least
/// one consumed provenance token — a daily run ID, or a frame or session ID recorded by
/// that day's saved report — and an item naming a day must cite that day's token. Any
/// top-level item naming a consumed local date is a day claim and must cite the same day.
/// The service enforces the result as `GENERATION_FAILED`, so uncited prose is never
/// persisted as a successful synthesis. Run IDs count only as whole tokens; frame and
/// session IDs only when not part of a larger number.
pub(crate) fn weekly_cites_consumed_daily(markdown: &str, consumed: &[ReportRun]) -> bool {
    let days = weekly_day_provenance(consumed);
    if days.is_empty() {
        return false;
    }
    let body = weekly_body_lines(markdown);
    // The note as a whole still cites at least one consumed daily run: frame/session
    // tokens alone must not let a synthesis with no promotable items pass.
    if !days.values().any(|day| {
        day.run_ids
            .iter()
            .any(|id| body.iter().any(|line| mentions_run_id(line, id)))
    }) {
        return false;
    }
    if weekly_promotable_items(markdown)
        .iter()
        .any(|item| !weekly_item_is_traceable(item, &days))
    {
        return false;
    }
    // Each day claim: an item that names a consumed local date must cite that day. Prose
    // (a window-bounds line, a section banner) is not an item and cannot be promoted.
    !weekly_items(markdown).iter().any(|item| {
        days.iter()
            .any(|(date, day)| mentions_local_date(item, date) && !day.cited_in(item))
    })
}

/// Every local calendar date in `[start, end)` (`03 §8e` missing-day signal) that has no
/// weekly-consumable saved daily covering it, or whose covering dailies are all marked
/// partial/truncated (run outcome `PARTIAL`, or the saved report's `truncated` flag — a
/// run without a saved result is never complete coverage). A daily covers a date only
/// when its own window lies entirely inside that date's local period and it was saved in
/// this run's zone (see [`daily_owns_local_date`]); multi-day/range runs and dailies from
/// another zone never credit a date. Oldest-first. Base runs and revisions are consumed
/// exactly as returned: no revision precedence is defined, so the date counts as covered
/// when at least one covering saved daily is complete.
pub(crate) fn weekly_missing_local_dates(
    dailies: &[ReportRun],
    start: i64,
    end: i64,
    timezone: &str,
) -> Result<Vec<String>> {
    let mut missing = Vec::new();
    for (date, period_start, period_end) in weekly_day_periods(timezone, start, end)? {
        let complete = dailies.iter().any(|run| {
            daily_owns_local_date(run, &date, period_start, period_end, timezone)
                && !daily_is_partial(run)
        });
        if !complete {
            missing.push(date);
        }
    }
    Ok(missing)
}

/// A saved daily counts as partial coverage when its run outcome is `PARTIAL`
/// (in-progress range, missing retained evidence — `03 §8c`) or its saved report is
/// flagged truncated. A saved daily without a result is never complete coverage.
fn daily_is_partial(run: &ReportRun) -> bool {
    run.outcome == Some(ReportOutcome::Partial)
        || match &run.result {
            Some(result) => result.truncated,
            None => true,
        }
}

/// `day 2026-10-14 (daily run <id>; sessions 3, 7)` — the day's persisted provenance, so
/// every item the model writes can cite the daily run, frame and session IDs.
fn weekly_day_label(date: &str, run_id: &str, session_ids: &[i64]) -> String {
    if session_ids.is_empty() {
        format!("day {date} (daily run {run_id})")
    } else {
        let sessions: Vec<String> = session_ids.iter().map(|id| id.to_string()).collect();
        format!(
            "day {date} (daily run {run_id}; sessions {})",
            sessions.join(", ")
        )
    }
}

/// The consumed saved dailies' provenance for the weekly framing — one
/// [`weekly_day_label`] per consumed run in day order — so the framing's citation demand
/// ("the daily run ID of each day it describes") is satisfiable from the material the
/// model actually has, on the single-pass collapse too, where day labels never reach the
/// model as nodes.
fn weekly_manifest(labels: &[String]) -> String {
    let mut out = String::from(
        "Consumed saved daily reports (the daily run of every day you describe must be \
         cited; these are the runs this week consumed):",
    );
    for label in labels {
        out.push_str("\n- ");
        out.push_str(label);
    }
    out
}

/// The weekly synthesis framing (`03 §8e`): fixed headings, exact ISO-week bounds, the
/// citation rule (the daily run of every day described; the frame and session IDs relied
/// on) and the no-over-claiming rule (tentative screen text is never a commitment).
fn weekly_final_instruction(label: &str, start: i64, end: i64) -> String {
    let timestamp = |value: i64| {
        chrono::DateTime::<chrono::Utc>::from_timestamp_millis(value)
            .map(|date| date.to_rfc3339())
            .unwrap_or_else(|| value.to_string())
    };
    format!(
        "Write the weekly synthesis for {label} [{} inclusive, {} exclusive) from the saved daily \
         reports and their evidence. Use the headings Activity, Explicitly evidenced decisions, \
         Open questions, and Next steps. Every item must cite the IDs it rests on — the daily run \
         ID of each day it describes, plus the frame and session IDs it relied on — and never \
         describe a day without citing that day's daily run. Include only supported facts; never \
         state tentative screen text as a commitment. If a section has no evidence, say so in a \
         plain sentence rather than a bullet item. Use the exact week bounds rather than relative \
         claims about this week.",
        timestamp(start),
        timestamp(end)
    )
}

/// Local days represented in the synthesis: days whose summarized frames the model read,
/// plus days carried by their saved prose (evidence no longer readable).
fn covered_local_days(
    frame_dates: &std::collections::BTreeMap<i64, String>,
    saved_dates: &std::collections::BTreeSet<String>,
    summarized: &[i64],
) -> u32 {
    let mut dates: std::collections::BTreeSet<&str> =
        saved_dates.iter().map(String::as_str).collect();
    for id in summarized {
        if let Some(date) = frame_dates.get(id) {
            dates.insert(date.as_str());
        }
    }
    dates.len() as u32
}

/// Hydrate relevance hits with their `content_text` in one bulk read (`Store::ocr_texts`
/// returns `content_text`, never raw), falling back to the FTS snippet when a frame's
/// text is unavailable; relevance order (best-first) is preserved.
async fn hydrate_hits(store: &dyn Store, hits: Vec<SearchHit>) -> Result<Vec<RetrievedChunk>> {
    let ids: Vec<i64> = hits.iter().map(|h| h.frame_id).collect();
    let texts = store.ocr_texts(&ids).await?;
    Ok(hits
        .into_iter()
        .filter_map(|h| {
            let text = texts.get(&h.frame_id).cloned().unwrap_or(h.snippet);
            if text.trim().is_empty() {
                None
            } else {
                Some(RetrievedChunk {
                    frame_id: h.frame_id,
                    text,
                    score: h.score,
                    captured_at: h.captured_at,
                    session: None,
                    label: traits::ChunkLabel::Frame,
                })
            }
        })
        .collect())
}

fn session_buckets(
    frames: &[SegmenterFrame],
    start: i64,
    end: i64,
    bucket_count: u32,
) -> Vec<TimelineBucket> {
    if frames.is_empty() || end <= start || bucket_count == 0 {
        return Vec::new();
    }
    let Some(span) = end.checked_sub(start) else {
        return Vec::new();
    };
    let count = i64::from(bucket_count);
    let width = (span / count + i64::from(span % count != 0)).max(1);
    let mut counts = std::collections::BTreeMap::<i64, u32>::new();
    for frame in frames {
        let bucket =
            (frame.captured_at.saturating_sub(start) / width).clamp(0, count.saturating_sub(1));
        let entry = counts.entry(bucket).or_default();
        *entry = entry.saturating_add(1);
    }
    counts
        .into_iter()
        .map(|(bucket, count)| {
            let bucket_start = start.saturating_add(bucket.saturating_mul(width));
            TimelineBucket {
                start: bucket_start,
                end: bucket_start.saturating_add(width).min(end),
                count,
            }
        })
        .collect()
}

fn sample_session_bucket(
    frames: &[SegmenterFrame],
    start: i64,
    end: i64,
    limit: u32,
) -> Vec<EvidenceFrame> {
    if limit == 0 {
        return Vec::new();
    }
    let in_bucket: Vec<_> = frames
        .iter()
        .filter(|frame| frame.captured_at >= start && frame.captured_at < end)
        .collect();
    let wanted = usize::try_from(limit)
        .unwrap_or(usize::MAX)
        .min(in_bucket.len());
    if wanted == 0 {
        return Vec::new();
    }
    if wanted == 1 {
        let frame = in_bucket[0];
        return vec![EvidenceFrame {
            frame_id: frame.id,
            captured_at: frame.captured_at,
        }];
    }
    (0..wanted)
        .map(|index| {
            let frame = in_bucket[index * (in_bucket.len() - 1) / (wanted - 1)];
            EvidenceFrame {
                frame_id: frame.id,
                captured_at: frame.captured_at,
            }
        })
        .collect()
}

/// Per-active-period frame quota (pure — the coverage guarantee lives here). Aims for
/// `daily_top_k` frames per period. With two or more periods the summed quota scales down to
/// fit the global `weekly_top_k` cap, but never below [`MIN_FRAMES_PER_PERIOD`] (the floor
/// wins so every active period is represented). A single-period window (one local day) is
/// never capped by `weekly_top_k` (`03 §8b` Sampling depth); the pass budget bounds it
/// instead ([`thin_to_pass_budget`]). Each quota is capped at the period's actual frame
/// count.
fn plan_depth(period_counts: &[u32], daily_top_k: u32, weekly_top_k: u32) -> Vec<u32> {
    let a = period_counts.len() as u32;
    if a == 0 {
        return Vec::new();
    }
    let per_period = if a == 1 || daily_top_k.saturating_mul(a) <= weekly_top_k {
        daily_top_k
    } else {
        (weekly_top_k / a).max(MIN_FRAMES_PER_PERIOD)
    };
    let target = per_period.max(MIN_FRAMES_PER_PERIOD).max(1);
    period_counts.iter().map(|&c| target.min(c)).collect()
}

/// The period-grid size: one bucket per calendar day, capped at `max_periods` (a long
/// Custom range widens each period to multi-day buckets). Pure.
fn grid_size(start: i64, end: i64, max_periods: u32) -> u32 {
    if end <= start {
        return 0;
    }
    let span = end - start;
    let n_days = ((span + DAY_MS - 1) / DAY_MS) as u32; // ceil, >= 1
    n_days.clamp(1, max_periods.max(1))
}

/// The prompt budget every report pass plans against (`03 §8b`): the provider's context
/// window and the reply reservation it will really use (`effective_reply_budget`). Content
/// budgets come from [`traits::report_pass_reserve`], the same function the inference packer
/// reserves with, so the planner and the packer agree on what fits.
#[derive(Debug, Clone, Copy)]
struct PassBudget {
    ctx_tokens: usize,
    reply_tokens: u32,
}

impl PassBudget {
    fn new(cfg: &ReportConfig, ctx_tokens: usize) -> Self {
        Self {
            ctx_tokens,
            reply_tokens: effective_reply_budget(
                cfg.reply_budget,
                u32::try_from(ctx_tokens).unwrap_or(u32::MAX),
            ),
        }
    }

    /// Content tokens one pass can pack under `system_prompt` and `instruction`.
    fn content_budget(&self, system_prompt: &str, instruction: &str) -> usize {
        self.ctx_tokens.saturating_sub(report_pass_reserve(
            system_prompt,
            instruction,
            self.reply_tokens,
        ))
    }

    /// Content budget of a map pass sending `instruction`.
    fn map_content_budget(&self, instruction: &str) -> usize {
        self.content_budget(MAP_SYSTEM_PROMPT, instruction)
    }

    /// Content budget of the final pass, which carries the full final instruction.
    fn final_content_budget(&self, final_prompt: &str) -> usize {
        self.content_budget(FINAL_SYSTEM_PROMPT, final_prompt)
    }
}

/// The map instruction for one slice; `scope` is `range` (daily/custom) or `week`.
fn map_instruction(label: &str, scope: &str) -> String {
    format!("Summarize {label} of this {scope}.")
}

/// The longest "(part k of n)" suffix [`split_groups_to_fit`] can add, reserved by the
/// planner so the instruction it budgets is never shorter than the one a split pass sends.
const WORST_PART_SUFFIX: &str = " (part 9999 of 9999)";

/// Packed prompt cost of `chunks`, exactly as the inference packer charges them
/// ([`RetrievedChunk::prompt_cost`]; blank chunks are skipped by both).
fn chunks_cost<'a>(chunks: impl Iterator<Item = &'a RetrievedChunk>) -> usize {
    chunks
        .filter(|c| !c.text.trim().is_empty())
        .map(RetrievedChunk::prompt_cost)
        .sum()
}

/// Splits chunks into batches whose packed cost fits `per_batch` content tokens, in order.
/// A chunk larger than a whole batch gets a batch of its own (the packer then grounds on its
/// head). Pure.
fn split_chunks_into_batches(
    chunks: Vec<RetrievedChunk>,
    per_batch: usize,
) -> Vec<Vec<RetrievedChunk>> {
    let per_batch = per_batch.max(1);
    let mut batches: Vec<Vec<RetrievedChunk>> = Vec::new();
    let mut cur: Vec<RetrievedChunk> = Vec::new();
    let mut spent = 0usize;
    for c in chunks {
        if c.text.trim().is_empty() {
            continue;
        }
        let cost = c.prompt_cost();
        if !cur.is_empty() && spent + cost > per_batch {
            batches.push(std::mem::take(&mut cur));
            spent = 0;
        }
        cur.push(c);
        spent += cost;
    }
    if !cur.is_empty() {
        batches.push(cur);
    }
    batches
}

/// Bounds each group to a single map pass by splitting any whose content overflows one
/// map pass into pass-sized sub-batches, preserving chunk order. A group that already fits
/// is returned unchanged (its label preserved); a split group's parts are suffixed
/// "(part k of n)" so the per-period structure stays legible. The budget reserves the
/// group's own map instruction with the longest part suffix, so every planned frame is
/// packed (`03 §8b`).
fn split_groups_to_fit(groups: Vec<Group>, budget: PassBudget, scope: &str) -> Vec<Group> {
    let mut out = Vec::with_capacity(groups.len());
    for Group { label, chunks } in groups {
        let per_batch = budget.map_content_budget(&map_instruction(
            &format!("{label}{WORST_PART_SUFFIX}"),
            scope,
        ));
        let batches = split_chunks_into_batches(chunks, per_batch);
        let n = batches.len();
        if n <= 1 {
            for chunks in batches {
                out.push(Group {
                    label: label.clone(),
                    chunks,
                });
            }
        } else {
            for (i, chunks) in batches.into_iter().enumerate() {
                out.push(Group {
                    label: format!("{label} (part {} of {n})", i + 1),
                    chunks,
                });
            }
        }
    }
    out
}

/// Whether a report collapses to one final pass: a lone fitted group or a small report
/// (at most `min_frames` frames) whose whole content fits the **final** pass's own budget
/// (its system prompt and instruction, insights block included).
fn collapses(
    groups: &[Group],
    frames: usize,
    min_frames: usize,
    budget: PassBudget,
    final_prompt: &str,
) -> bool {
    let refs: Vec<&Group> = groups.iter().collect();
    collapses_refs(&refs, frames, min_frames, budget, final_prompt)
}

fn collapses_refs(
    groups: &[&Group],
    frames: usize,
    min_frames: usize,
    budget: PassBudget,
    final_prompt: &str,
) -> bool {
    (groups.len() == 1 || frames <= min_frames)
        && chunks_cost(groups.iter().flat_map(|group| &group.chunks))
            <= budget.final_content_budget(final_prompt)
}

/// Reduce passes the hierarchical fan-in can spend on `nodes` nodes in the worst case, when
/// every level runs until one node remains (node sizes are unknown before the model runs).
fn worst_case_reduce_passes(mut nodes: usize) -> u32 {
    let mut passes = 0usize;
    while nodes > 1 {
        let full = nodes / REDUCE_FANOUT;
        let rest = nodes % REDUCE_FANOUT;
        passes += full + usize::from(rest >= 2);
        nodes = full + usize::from(rest > 0);
    }
    u32::try_from(passes).unwrap_or(u32::MAX)
}

/// Planned passes of a report (`03 §8b`): one when it collapses, otherwise one map pass per
/// group, the worst-case reduce over the map nodes plus `extra_nodes` (weekly saved-prose
/// days), and the final pass.
fn planned_passes(map_groups: usize, extra_nodes: usize, collapse: bool) -> u32 {
    if collapse {
        return 1;
    }
    let map = u32::try_from(map_groups).unwrap_or(u32::MAX);
    map.saturating_add(worst_case_reduce_passes(map_groups + extra_nodes))
        .saturating_add(1)
}

/// Keeps `keep` of `chunks`, evenly spread and in order (the first and the last always
/// kept). Sampling, not truncation.
fn thin_evenly(chunks: &[RetrievedChunk], keep: usize) -> Vec<RetrievedChunk> {
    let n = chunks.len();
    if keep >= n {
        return chunks.to_vec();
    }
    match keep {
        0 => Vec::new(),
        1 => vec![chunks[0].clone()],
        _ => (0..keep)
            .map(|index| chunks[index * (n - 1) / (keep - 1)].clone())
            .collect(),
    }
}

/// `03 §8b` Sampling depth: thins every period evenly, to one common per-period cap never
/// below [`MIN_FRAMES_PER_PERIOD`], until `planned` (the report's planned map + reduce +
/// final passes for a candidate sample) fits [`MAX_REPORT_PASSES`]. Returns the sample
/// unchanged when it already fits, the largest fitting cap otherwise, and the floor when even
/// the floor does not fit (the run then reaches the pass ceiling and says so).
fn thin_to_pass_budget(periods: Vec<Group>, planned: impl Fn(&[Group]) -> u32) -> Vec<Group> {
    if planned(&periods) <= MAX_REPORT_PASSES {
        return periods;
    }
    let thin = |cap: usize| -> Vec<Group> {
        periods
            .iter()
            .map(|group| Group {
                label: group.label.clone(),
                chunks: thin_evenly(&group.chunks, cap),
            })
            .collect()
    };
    let floor = MIN_FRAMES_PER_PERIOD as usize;
    let longest = periods.iter().map(|g| g.chunks.len()).max().unwrap_or(0);
    let floor_sample = thin(floor);
    if longest <= floor || planned(&floor_sample) > MAX_REPORT_PASSES {
        return floor_sample;
    }
    // Largest cap in [floor, longest) whose plan fits; `floor` is known to fit.
    let (mut lo, mut hi) = (floor, longest - 1);
    while lo < hi {
        let mid = lo + (hi - lo).div_ceil(2);
        if planned(&thin(mid)) <= MAX_REPORT_PASSES {
            lo = mid;
        } else {
            hi = mid - 1;
        }
    }
    thin(lo)
}

/// The final report pass returned no usable text after its retry (`03 §8b` Blank passes):
/// the run is GENERATION_FAILED with the "no usable text" message, never a saved report.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BlankFinalPass;

impl std::fmt::Display for BlankFinalPass {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the final report pass returned no text after its retry")
    }
}

impl std::error::Error for BlankFinalPass {}

/// True when `error` (or any error in its chain) is [`BlankFinalPass`].
pub fn is_blank_final_pass(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| cause.is::<BlankFinalPass>())
}

/// Retries a pass gets when it returns blank answer text or misses its first-data bound
/// (`03 §8b` Blank passes; decision B). The retry counts in `passes`.
const BLANK_PASS_RETRIES: u32 = 1;

/// One section of the map → reduce tree: its summary text, the distinct frame IDs whose
/// evidence it summarizes, and (weekly) the saved-prose days it carries.
#[derive(Debug, Clone)]
struct Node {
    text: String,
    frame_ids: Vec<i64>,
    saved_dates: Vec<String>,
}

impl Node {
    /// The parent of `children` (a reduce pass's output), carrying their provenance.
    fn merged(text: String, children: &[&Node]) -> Self {
        let mut frame_ids: Vec<i64> = Vec::new();
        let mut saved_dates: Vec<String> = Vec::new();
        for child in children {
            for id in &child.frame_ids {
                if !frame_ids.contains(id) {
                    frame_ids.push(*id);
                }
            }
            for date in &child.saved_dates {
                if !saved_dates.contains(date) {
                    saved_dates.push(date.clone());
                }
            }
        }
        Self {
            text,
            frame_ids,
            saved_dates,
        }
    }
}

/// Map-step input in report order: a slice to summarize, or a pre-computed section (a
/// weekly saved-prose day) that passes through to the reduce untouched.
enum Material {
    Group(Group),
    Node(Node),
}

/// Which pass a [`PassRunner::run`] call is, for logs.
#[derive(Debug, Clone, Copy)]
enum PassStage {
    Map,
    Reduce,
    Final,
}

impl PassStage {
    fn as_str(self) -> &'static str {
        match self {
            Self::Map => "map",
            Self::Reduce => "reduce",
            Self::Final => "final",
        }
    }
}

/// Runs report passes and keeps the run's pass accounting (`03 §8b`): every attempt counts
/// in `passes`; a blank or first-data-timeout attempt is retried once; a pass still without
/// text after its retry is counted in `blank`; `ceiling` records a stop at
/// [`MAX_REPORT_PASSES`].
struct PassRunner<'a> {
    answer: &'a dyn AnswerProvider,
    opts: ReportPassOpts,
    cancel: &'a AtomicBool,
    passes: u32,
    retries: u32,
    blank: u32,
    ceiling: bool,
}

impl<'a> PassRunner<'a> {
    fn new(answer: &'a dyn AnswerProvider, opts: ReportPassOpts, cancel: &'a AtomicBool) -> Self {
        Self {
            answer,
            opts,
            cancel,
            passes: 0,
            retries: 0,
            blank: 0,
            ceiling: false,
        }
    }

    /// One pass with its retry. `Some((text, cited))` on usable text; `None` when the pass
    /// is still blank (or without first data) after its retry. A map or reduce pass is not
    /// retried past the pass ceiling; the final pass always gets its retry. Any other error
    /// (sidecar failure, cancellation) propagates.
    async fn run(
        &mut self,
        stage: PassStage,
        system_prompt: &str,
        instruction: &str,
        chunks: &[RetrievedChunk],
    ) -> Result<Option<(String, Vec<i64>)>> {
        let mut attempt = 0u32;
        loop {
            check_cancel(self.cancel)?;
            self.passes += 1;
            let result = self
                .answer
                .summarize_report_pass(system_prompt, instruction, chunks, self.opts)
                .await;
            // Counts only (`03 §8b` native check): which stage, which attempt, how much
            // material went in and whether text came back.
            tracing::info!(
                stage = stage.as_str(),
                pass = self.passes,
                attempt = attempt + 1,
                chunks = chunks.len(),
                usable_text = matches!(&result, Ok((text, _)) if !text.trim().is_empty()),
                "report pass finished"
            );
            let reason = match result {
                Ok((text, cited)) if !text.trim().is_empty() => return Ok(Some((text, cited))),
                Ok(_) => "blank answer text",
                Err(error) if is_first_data_timeout(&error) => "no first data",
                Err(error) => return Err(error),
            };
            let ceiling_blocks_retry =
                !matches!(stage, PassStage::Final) && self.passes >= MAX_REPORT_PASSES;
            if attempt >= BLANK_PASS_RETRIES || ceiling_blocks_retry {
                tracing::warn!(
                    stage = stage.as_str(),
                    reason,
                    attempts = attempt + 1,
                    "report pass still without text after its retry"
                );
                self.blank += 1;
                return Ok(None);
            }
            attempt += 1;
            self.retries += 1;
            tracing::info!(
                stage = stage.as_str(),
                reason,
                "report pass retried once with the same input"
            );
        }
    }
}

/// The map → reduce → final outcome: the report prose, the distinct frame IDs of every node
/// the final pass read (in node order) and the saved-prose days it read.
struct MapReduceDone {
    markdown: String,
    frame_ids: Vec<i64>,
    saved_dates: Vec<String>,
}

/// Runs MAP over `materials` (one pass per group; pre-computed nodes pass through), the
/// bounded hierarchical REDUCE (time order preserved) and the FINAL pass (`03 §8b`).
/// Returns `None` when no map pass produced text and no node was carried (the service maps
/// that to `GENERATION_FAILED`); an error when the final pass is still blank after its retry.
///
/// Frames are counted as summarized only through nodes the final pass actually read: a map
/// pass still blank leaves its frames out; a reduce pass still blank carries its children
/// forward when they fit the final pass, otherwise their frames are unsummarized; children a
/// reduce pass could not pack are carried forward; and no pass ever yields an empty node.
async fn run_map_reduce(
    runner: &mut PassRunner<'_>,
    materials: Vec<Material>,
    scope: &str,
    final_prompt: &str,
    budget: PassBudget,
    progress: Option<&ReportProgress<'_>>,
) -> Result<Option<MapReduceDone>> {
    // --- MAP ---
    let group_count = materials
        .iter()
        .filter(|material| matches!(material, Material::Group(_)))
        .count() as u32;
    let mut nodes: Vec<Node> = Vec::new();
    let mut done = 0u32;
    for material in materials {
        match material {
            Material::Node(node) => nodes.push(node),
            Material::Group(group) => {
                if runner.passes >= MAX_REPORT_PASSES {
                    // The ceiling leaves this slice's frames unsummarized.
                    runner.ceiling = true;
                    continue;
                }
                done += 1;
                emit(
                    progress,
                    &format!("Summarizing {done} of {group_count}"),
                    done,
                    group_count,
                );
                let instruction = map_instruction(&group.label, scope);
                if let Some((text, cited)) = runner
                    .run(
                        PassStage::Map,
                        MAP_SYSTEM_PROMPT,
                        &instruction,
                        &group.chunks,
                    )
                    .await?
                {
                    let mut frame_ids: Vec<i64> = Vec::new();
                    for id in cited {
                        if !frame_ids.contains(&id) {
                            frame_ids.push(id);
                        }
                    }
                    nodes.push(Node {
                        text: format!("{}: {}", group.label, text.trim()),
                        frame_ids,
                        saved_dates: Vec::new(),
                    });
                }
            }
        }
    }
    if nodes.is_empty() {
        return Ok(None);
    }

    // --- REDUCE: bounded hierarchical fan-in, time order preserved ---
    let final_budget = budget.final_content_budget(final_prompt);
    let reduce_budget = budget.content_budget(REDUCE_SYSTEM_PROMPT, "");
    while nodes.len() > 1 && nodes_cost(&nodes) > final_budget {
        if runner.passes >= MAX_REPORT_PASSES {
            runner.ceiling = true;
            break;
        }
        let before = nodes.len();
        let mut next: Vec<Node> = Vec::with_capacity(before / REDUCE_FANOUT + 1);
        for children in reduce_groups(&nodes, reduce_budget) {
            let children = &nodes[children];
            // A group of one needs no combining — pass it through untouched rather than
            // spend a model call summarizing a single summary. Past the ceiling the
            // remaining groups pass through for the final pass to read what fits.
            if children.len() == 1 {
                next.push(children[0].clone());
                continue;
            }
            if runner.passes >= MAX_REPORT_PASSES {
                runner.ceiling = true;
                next.extend(children.iter().cloned());
                continue;
            }
            emit(
                progress,
                "Combining summaries",
                runner.passes,
                MAX_REPORT_PASSES,
            );
            match runner
                .run(
                    PassStage::Reduce,
                    REDUCE_SYSTEM_PROMPT,
                    "",
                    &nodes_as_chunks(children),
                )
                .await?
            {
                Some((text, cited)) => {
                    let was_read = |index: usize| cited.contains(&(index as i64));
                    let read: Vec<&Node> = children
                        .iter()
                        .enumerate()
                        .filter(|(index, _)| was_read(*index))
                        .map(|(_, node)| node)
                        .collect();
                    if read.is_empty() {
                        // Text without a single packed child cannot carry provenance; keep
                        // the children instead of inventing an empty-provenance node.
                        next.extend(children.iter().cloned());
                    } else {
                        next.push(Node::merged(text.trim().to_string(), &read));
                        // Children the packer could not fit move on unreduced.
                        next.extend(
                            children
                                .iter()
                                .enumerate()
                                .filter(|(index, _)| !was_read(*index))
                                .map(|(_, node)| node.clone()),
                        );
                    }
                }
                None => {
                    // Still blank: carry the children forward when they fit the final pass;
                    // otherwise their frames are unsummarized. Never an empty node.
                    let children_cost = nodes_cost(children);
                    if children_cost <= final_budget {
                        next.extend(children.iter().cloned());
                    }
                }
            }
        }
        let progressed = next.len() < before;
        nodes = next;
        if nodes.is_empty() {
            return Err(anyhow!(
                "every reduce pass returned no text after its retry"
            ));
        }
        if !progressed {
            // A level that combined nothing would repeat itself; the final pass reads what
            // fits and the rest is reported as unsummarized.
            break;
        }
    }

    // --- FINAL: the user-facing report ---
    emit(progress, "Writing report", group_count, group_count);
    let Some((markdown, cited)) = runner
        .run(
            PassStage::Final,
            FINAL_SYSTEM_PROMPT,
            final_prompt,
            &nodes_as_chunks(&nodes),
        )
        .await?
    else {
        return Err(BlankFinalPass.into());
    };
    let mut frame_ids: Vec<i64> = Vec::new();
    let mut saved_dates: Vec<String> = Vec::new();
    for (index, node) in nodes.iter().enumerate() {
        if !cited.contains(&(index as i64)) {
            continue;
        }
        for id in &node.frame_ids {
            if !frame_ids.contains(id) {
                frame_ids.push(*id);
            }
        }
        for date in &node.saved_dates {
            if !saved_dates.contains(date) {
                saved_dates.push(date.clone());
            }
        }
    }
    Ok(Some(MapReduceDone {
        markdown,
        frame_ids,
        saved_dates,
    }))
}

/// Consecutive reduce groups over `nodes` (time order kept): up to [`REDUCE_FANOUT`]
/// children whose packed cost fits one reduce pass, so the planner never hands a reduce
/// pass more than the packer keeps. A node larger than a whole pass forms its own group
/// (passed through unreduced).
fn reduce_groups(nodes: &[Node], reduce_budget: usize) -> Vec<std::ops::Range<usize>> {
    let mut groups = Vec::new();
    let mut start = 0usize;
    let mut spent = 0usize;
    for (index, node) in nodes.iter().enumerate() {
        let cost = nodes_cost(std::slice::from_ref(node));
        let full = index - start >= REDUCE_FANOUT;
        if index > start && (full || spent + cost > reduce_budget) {
            groups.push(start..index);
            start = index;
            spent = 0;
        }
        spent += cost;
    }
    if start < nodes.len() {
        groups.push(start..nodes.len());
    }
    groups
}

/// Packed prompt cost of `nodes` as reduce/final pseudo-chunks.
fn nodes_cost<N: std::borrow::Borrow<Node>>(nodes: &[N]) -> usize {
    nodes
        .iter()
        .map(|node| {
            RetrievedChunk {
                frame_id: 0,
                text: node.borrow().text.clone(),
                score: 0.0,
                captured_at: 0,
                session: None,
                label: traits::ChunkLabel::Frame,
            }
            .prompt_cost()
        })
        .sum()
}

/// Wraps section nodes as pseudo-chunks for a reduce/final pass. The frame tag is the
/// node's index, so the provider's returned citations name exactly the nodes it packed.
fn nodes_as_chunks<N: std::borrow::Borrow<Node>>(nodes: &[N]) -> Vec<RetrievedChunk> {
    nodes
        .iter()
        .enumerate()
        .map(|(i, node)| RetrievedChunk {
            frame_id: i as i64,
            text: node.borrow().text.clone(),
            score: 0.0,
            captured_at: i as i64,
            session: None,
            label: traits::ChunkLabel::Frame,
        })
        .collect()
}

/// Preserve full distinct provenance independently of the presentation citation cap.
fn report_citations(union: Vec<i64>) -> (Vec<i64>, Vec<i64>) {
    let mut seen = std::collections::HashSet::new();
    let full: Vec<_> = union.into_iter().filter(|id| seen.insert(*id)).collect();
    let cited = full.iter().take(MAX_REPORT_CITATIONS).copied().collect();
    (cited, full)
}

#[cfg(test)]
mod provenance_tests {
    #[test]
    fn full_provenance_survives_citation_cap_and_deduplicates() {
        let mut ids: Vec<i64> = (1..=350).collect();
        ids.push(1);
        let (cited, full) = super::report_citations(ids);
        assert_eq!(cited.len(), 200);
        assert_eq!(full.len(), 350);
        assert_eq!(full.last(), Some(&350));
    }
}

fn final_instruction(range: ReportRange, prompt: Option<&str>, start: i64, end: i64) -> String {
    let base = match range {
        // Durable memory framing (`03 §8c`): exact selected bounds and fixed headings;
        // the prompt is deliberately ignored (there is no user prompt for memory).
        ReportRange::MemoryDaily => {
            let timestamp = |value| {
                chrono::DateTime::<chrono::Utc>::from_timestamp_millis(value)
                    .map(|date| date.to_rfc3339())
                    .unwrap_or_else(|| value.to_string())
            };
            return format!("Write memory for the selected window [{} inclusive, {} exclusive]. Use the headings Activity, Explicitly evidenced decisions, Open questions, and Next steps. Include only supported facts; distinguish tentative screen text from commitments. If a section has no evidence, say so. Use the exact selected bounds rather than relative claims about today.", timestamp(start), timestamp(end));
        }
        ReportRange::Daily => "Write the recall report for today.",
        ReportRange::Weekly => "Write the recall report for the last 7 days.",
        ReportRange::Custom => "Write the recall report for the selected range.",
    };
    match prompt {
        Some(p) => format!("{base} Focus on: {p}"),
        None => base.to_string(),
    }
}

/// One RFC3339 UTC instant, or the exact unix-ms figure when the value is outside chrono's
/// representable range — never a guessed date.
fn context_timestamp(value: i64) -> String {
    chrono::DateTime::<chrono::Utc>::from_timestamp_millis(value)
        .map(|at| at.to_rfc3339())
        .unwrap_or_else(|| format!("{value} unix_ms"))
}

/// Collapses a free-text payload field (title, note, name) onto one line and escapes
/// embedded quotes, so a stored string can never restructure the prompt around it.
/// Deterministic: the same input always renders the same text.
fn context_text(text: &str) -> String {
    text.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .replace('"', "\\\"")
}

/// A payload string as it appears in the block, quoted so its extent is unambiguous.
fn quoted(text: &str) -> String {
    format!("\"{}\"", context_text(text))
}

/// An optional payload string, rendered only when the payload carries one (an absent title
/// is absent, never an empty quote pair).
fn quoted_opt(text: Option<&str>) -> Option<String> {
    text.map(quoted)
}

/// Renders one insight from its typed payload: the kind label, its window bounds and every
/// evidence entry (`kind` + `ref_id`), using the payload's own figures and nothing else —
/// no model call and no judgement (`03 §7j.4`): no score, streak, target or rating.
///
/// `None` when the row cannot be rendered honestly: the column and the payload state
/// different kinds, the row has no evidence (it must never be presented as "evidenced"), or
/// a payload omits a field its own source variant requires.
///
/// **Id convention.** The block tells the model to cite only frame and session ids, so those are
/// the only ids written plainly (`frame 9`, `session 5`). Every other id — thread, entity, mark —
/// and every evidence ref is written `kind#id` (`thread#3`, `mark#4`, `session#2`). Without that
/// distinction a model echoing `thread 3` as a scene number could produce a citation that the
/// validator accepts against an unrelated frame: technically valid, factually wrong.
fn insight_line(insight: &Insight) -> Option<String> {
    if insight.payload.kind() != insight.kind || insight.evidence.is_empty() {
        return None;
    }
    let facts = match &insight.payload {
        InsightPayload::ThreadActivity(p) => format!(
            "thread#{} {}; sessions {}; active_ms {}; first_touched {}; last_touched {}",
            p.thread_id,
            quoted(&p.title),
            p.session_count,
            p.active_ms,
            context_timestamp(p.first_touched_at),
            context_timestamp(p.last_touched_at),
        ),
        InsightPayload::OpenLoop(p) => match p.source {
            OpenLoopSource::UnresolvedMark => {
                let (mark_id, frame_id) = (p.mark_id?, p.frame_id?);
                let note = match quoted_opt(p.note.as_deref()) {
                    Some(note) => format!("; note {note}"),
                    None => String::new(),
                };
                format!(
                    "source unresolved_mark; mark#{} on frame {frame_id}{note}; \
                     opened_at {}; idle_ms {}",
                    mark_id,
                    context_timestamp(p.opened_at),
                    p.idle_ms
                )
            }
            OpenLoopSource::AbandonedThread => {
                let thread_id = p.thread_id?;
                let title = match quoted_opt(p.title.as_deref()) {
                    Some(title) => format!(" {title}"),
                    None => String::new(),
                };
                format!(
                    "source abandoned_thread; thread#{thread_id}{title}; opened_at {}; idle_ms {}",
                    context_timestamp(p.opened_at),
                    p.idle_ms
                )
            }
        },
        InsightPayload::Recurrence(p) => format!(
            "entity#{} ({}) {}; first_session {} at {}; second_session {} at {}; gap_ms {}; \
             occurrence_count {}",
            p.entity_id,
            context_text(&p.entity_kind),
            quoted(&p.entity_name),
            p.first_session_id,
            context_timestamp(p.first_seen_at),
            p.second_session_id,
            context_timestamp(p.second_seen_at),
            p.gap_ms,
            p.occurrence_count,
        ),
        InsightPayload::SemanticNeighbour(p) => {
            // The payload's own contract: at least one neighbour, ordered by similarity. A
            // neighbour list that is empty states nothing renderable.
            if p.neighbours.is_empty() {
                return None;
            }
            // `similarity` stays out of the prompt on purpose: the block carries no score of
            // any kind (`03 §7j.4`), and the citable facts a neighbour contributes are its
            // session id and its time. The ordering the payload already applies is what
            // makes the list meaningful.
            let neighbours: Vec<String> = p
                .neighbours
                .iter()
                .map(|n| match quoted_opt(n.title.as_deref()) {
                    Some(title) => format!(
                        "session {} {title} at {}",
                        n.session_id,
                        context_timestamp(n.started_at)
                    ),
                    None => format!(
                        "session {} at {}",
                        n.session_id,
                        context_timestamp(n.started_at)
                    ),
                })
                .collect();
            format!(
                "session {} at {}; neighbours: {}",
                p.session_id,
                context_timestamp(p.session_started_at),
                neighbours.join(", ")
            )
        }
        InsightPayload::Resumption(p) => {
            let last_doing = match quoted_opt(p.last_doing.as_deref()) {
                Some(last) => format!("; last_doing {last}"),
                None => String::new(),
            };
            format!(
                "thread#{} {}; previous_session {} ended {}; resumed_session {} at {}; gap_ms {}\
                 {last_doing}",
                p.thread_id,
                quoted(&p.title),
                p.previous_session_id,
                context_timestamp(p.previous_ended_at),
                p.resumed_session_id,
                context_timestamp(p.resumed_at),
                p.gap_ms,
            )
        }
    };
    let evidence: Vec<String> = insight
        .evidence
        .iter()
        .map(|entry| format!("{}#{}", entry.kind.as_str(), entry.ref_id))
        .collect();
    Some(format!(
        "- {} [{} inclusive, {} exclusive): {facts}; evidence: {}",
        insight.kind.as_str(),
        context_timestamp(insight.window_start),
        context_timestamp(insight.window_end),
        evidence.join(", ")
    ))
}

/// The report's "insights in window" context block (`03 §8b`, `§8e`, 0.4.5 D12): typed,
/// evidenced statements rendered straight from their payloads. Empty for an empty slice
/// **and** empty as soon as one payload cannot be rendered honestly — a partly-guessed block
/// would be a fabrication, so the whole block is dropped rather than invented (a report
/// without a block is exactly the report this seam predates).
///
/// A stale row is skipped, never rendered: its evidence no longer resolves, so nothing beside
/// it in the report could be checked, and `07` C10 says such a row is flagged rather than
/// served as truth. The flag is computed at read time, so this also covers a row whose target
/// vanished after generation.
fn insights_context(insights: &[Insight]) -> String {
    let mut lines: Vec<String> = Vec::with_capacity(insights.len());
    for insight in insights.iter().filter(|insight| !insight.stale) {
        match insight_line(insight) {
            Some(line) => lines.push(line),
            None => return String::new(),
        }
    }
    if lines.is_empty() {
        return String::new();
    }
    let mut block = String::from(
        "Insights recorded for this window (typed and evidenced; context only — cite only \
         their frame and session ids, never an insight id):",
    );
    let mut shown = 0usize;
    for line in &lines {
        // The first row is always shown: a block that renders nothing would silently drop the
        // whole seam, and one row is bounded by its own evidence list.
        if shown > 0 && est_tokens(&block) + est_tokens(line) > INSIGHTS_CONTEXT_TOKEN_BUDGET {
            break;
        }
        block.push('\n');
        block.push_str(line);
        shown += 1;
    }
    if shown < lines.len() {
        // Say what was left out, in the units actually known: rows read, not rows in the table
        // (the read itself is capped), so the count cannot overstate the window.
        block.push('\n');
        block.push_str(&format!(
            "- (+{} of the {} insights read for this window are omitted to fit the report budget)",
            lines.len() - shown,
            lines.len()
        ));
    }
    block
}

/// Reads the window's insights for the report's context block. A failed read degrades to
/// "no block" — an insight lookup never fails a report — and is logged at debug without any
/// id (`07:447`): counts and kinds only.
async fn insights_context_for_window(
    store: &dyn Store,
    window_start: i64,
    window_end: i64,
) -> String {
    let filter = InsightFilter {
        from_ms: Some(window_start),
        to_ms: Some(window_end),
        kind: None,
        limit: INSIGHTS_CONTEXT_LIMIT,
    };
    match store.list_insights(filter).await {
        Ok(insights) => {
            let block = insights_context(&insights);
            tracing::debug!(
                count = insights.len(),
                rendered = !block.is_empty(),
                "report insights context read"
            );
            block
        }
        Err(_) => {
            tracing::debug!("report insights context unavailable; continuing without it");
            String::new()
        }
    }
}

/// Appends the insights block to a report's instruction **only** when one rendered: with
/// zero insights, a failed read or an unrenderable payload the instruction comes back
/// byte-for-byte unchanged.
fn instruction_with_insights(base: String, insights_block: &str) -> String {
    if insights_block.is_empty() {
        base
    } else {
        format!("{base}\n\n{insights_block}")
    }
}

fn empty_output(periods_total: u32) -> ReportOutput {
    ReportOutput {
        markdown: "No screen activity was captured for this range — there is nothing to summarize."
            .to_string(),
        cited_frame_ids: Vec::new(),
        frame_ids: Vec::new(),
        mode: ReportMode::Empty,
        periods_total,
        periods_covered: 0,
        frames_sampled: 0,
        frames_summarized: 0,
        passes: 0,
        truncated: false,
        pass_ceiling_reached: false,
        blank_passes: 0,
        pass_retries: 0,
        frames_unsummarized: 0,
        evidence_unreadable: false,
        no_cited_line: false,
        items_removed: 0,
    }
}

/// Conservative bytes-per-token estimate (mirrors the inference budgeter's upper
/// bound) — only a heuristic for the reduce-fits gate; the real bound is enforced in
/// the inference crate.
fn est_tokens(text: &str) -> usize {
    text.len() / 2 + 1
}

fn emit(progress: Option<&ReportProgress<'_>>, stage: &str, done: u32, total: u32) {
    if let Some(p) = progress {
        p(stage, done, total);
    }
}

fn check_cancel(cancel: &AtomicBool) -> Result<()> {
    if cancel.load(Ordering::Relaxed) {
        Err(anyhow!("report cancelled"))
    } else {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use std::sync::atomic::AtomicUsize;
    use std::sync::Arc;
    use store::SqliteStore;
    use traits::{
        AnswerDelta, AnswerOpts, EvidenceKind, InsightEvidence, InsightGenerator, InsightKind,
        MemoryReportRange, NewFrame, NewInsight, NewSession, OcrResult, OpenLoopPayload,
        RecurrencePayload, ReportError, ReportRunKind, ReportRunPhase, ResumptionPayload,
        SavedReport, SemanticNeighbourPayload, SessionHost, SessionKind, SessionNeighbour,
        ThreadActivityPayload,
    };

    use crate::report_service::{execute_weekly, WeeklyExecutionRequest};

    // ---- Pure-function tests (no store / no sidecar) ----

    #[test]
    fn grid_size_is_one_per_day_capped_at_max() {
        assert_eq!(grid_size(0, DAY_MS, MAX_PERIODS), 1); // daily
        assert_eq!(grid_size(0, 7 * DAY_MS, MAX_PERIODS), 7); // weekly
        assert_eq!(grid_size(0, 60 * DAY_MS, MAX_PERIODS), MAX_PERIODS); // widened
        assert_eq!(grid_size(10, 10, MAX_PERIODS), 0); // degenerate
    }

    #[test]
    fn plan_depth_gives_every_active_period_its_budget() {
        // 7 days, budget fits: each active period gets daily_top_k (capped at count).
        let counts = [50u32, 4, 30, 8, 12, 20, 40];
        let q = plan_depth(&counts, 40, 200);
        for (c, quota) in counts.iter().zip(&q) {
            assert!(*quota >= MIN_FRAMES_PER_PERIOD.min(*c));
            assert!(*quota <= *c, "quota {quota} must not exceed count {c}");
        }
        // A dense day cannot consume a quiet day's allotment (independent quotas).
        assert_eq!(q[1], 4); // quiet day capped at its 4 frames
    }

    #[test]
    fn plan_depth_floor_wins_over_global_cap_on_long_ranges() {
        // Many active periods, tight global cap: floor still guarantees >= 1 each.
        let counts = vec![10u32; 90];
        let q = plan_depth(&counts, 40, 200);
        assert_eq!(q.len(), 90);
        assert!(
            q.iter().all(|&x| x >= 1),
            "every active period must get at least one frame"
        );
        // The floor (3) wins even though 90 * 3 > the 200 global cap.
        assert!(q.iter().all(|&x| x >= MIN_FRAMES_PER_PERIOD));
    }

    fn node(text: String) -> Node {
        Node {
            text,
            frame_ids: Vec::new(),
            saved_dates: Vec::new(),
        }
    }

    #[test]
    fn final_budget_detects_overflow() {
        let budget = PassBudget::new(&cfg(), REPORT_CTX_TOKENS);
        let small: Vec<Node> = (0..3).map(|_| node("short summary".into())).collect();
        assert!(nodes_cost(&small) <= budget.final_content_budget(""));
        let huge: Vec<Node> = (0..7).map(|_| node("x".repeat(8_000))).collect(); // ~28k tokens
        assert!(nodes_cost(&huge) > budget.final_content_budget(""));
        // A smaller provider context tightens the gate: summaries that fit 8192 no longer
        // fit a lowered window (mirrors a user-lowered `sidecar.ctx_size`).
        let medium: Vec<Node> = (0..4)
            .map(|_| node("lorem ipsum dolor ".repeat(60)))
            .collect();
        assert!(nodes_cost(&medium) <= budget.final_content_budget(""));
        let lowered = PassBudget::new(&cfg(), 1_024);
        assert!(nodes_cost(&medium) > lowered.final_content_budget(""));
        // The instruction is charged against the same window: summaries that fit with the
        // base framing no longer fit once a large prompt is added to them, which is what a
        // data-dependent insights block does (`03 §8b`/`§8e`).
        let window_sized_instruction = "x".repeat(REPORT_CTX_TOKENS * 2);
        assert!(
            nodes_cost(&medium) > budget.final_content_budget(&window_sized_instruction),
            "an instruction as large as the window leaves nothing for the summaries"
        );
    }

    #[test]
    fn split_chunks_batches_every_chunk_without_dropping() {
        let chunks: Vec<RetrievedChunk> = (0..50)
            .map(|i| RetrievedChunk {
                frame_id: i,
                text: "lorem ipsum ".repeat(40),
                score: 0.0,
                captured_at: i,
                session: None,
                label: traits::ChunkLabel::Frame,
            })
            .collect();
        let per_batch = PassBudget::new(&cfg(), REPORT_CTX_TOKENS)
            .map_content_budget(&map_instruction("part 9999", "range"));
        let batches = split_chunks_into_batches(chunks, per_batch);
        let total: usize = batches.iter().map(|b| b.len()).sum();
        assert_eq!(total, 50, "no chunk dropped");
        assert!(
            batches.len() > 1,
            "large input splits into multiple batches"
        );
    }

    // ---- Orchestrator tests (real in-memory store + fake answer provider) ----

    /// Records its calls and echoes a configurable-size summary, citing exactly the
    /// frames it was given — so the test can assert coverage + citation propagation
    /// without a real model. `big` forces large summaries to exercise the reduce tree.
    struct FakeAnswer {
        calls: Arc<AtomicUsize>,
        big: bool,
    }

    #[async_trait]
    impl AnswerProvider for FakeAnswer {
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
            instruction: &str,
            context: &[RetrievedChunk],
            _opts: AnswerOpts,
        ) -> Result<(String, Vec<i64>)> {
            self.calls.fetch_add(1, Ordering::Relaxed);
            let cited: Vec<i64> = context.iter().map(|c| c.frame_id).collect();
            let body = if self.big {
                "lorem ".repeat(700) // ~4.2k chars → ~2.1k tokens per node
            } else {
                format!("[{} frames]", context.len())
            };
            Ok((format!("{instruction} {body}"), cited))
        }
    }

    fn cfg() -> ReportConfig {
        ReportConfig {
            daily_top_k: 40,
            weekly_top_k: 200,
            map_reduce_min_frames: 20,
            reply_budget: 512,
            first_token_timeout_secs: 120,
            dwell_cap_secs: 120,
            group_min_secs: 120,
            windows_per_app: 3,
        }
    }

    async fn seed_day(store: &SqliteStore, day_start: i64, n: usize) -> Vec<i64> {
        let mut ids = Vec::new();
        for i in 0..n {
            let at = day_start + (i as i64) * 1000;
            let fid = store
                .insert_frame(NewFrame {
                    captured_at: at,
                    monitor_index: 0,
                    width: 1920,
                    height: 1080,
                    image_path: format!("frames/{at}.jpg"),
                    content_hash: format!("h{at}"),
                    app_hint: None,
                    window_title: None,
                    browser_url: None,
                    capture_trigger: None,
                })
                .await
                .unwrap();
            store
                .insert_ocr(
                    fid,
                    OcrResult {
                        text: format!("content for frame {fid} at {at}"),
                        mean_confidence: -1.0,
                        engine: "test".to_string(),
                        spans: Vec::new(),
                    },
                )
                .await
                .unwrap();
            ids.push(fid);
        }
        ids
    }

    /// Like [`seed_day`] but with caller-supplied (large) `content_text`, to push a single
    /// period past one map pass and exercise within-period splitting. `insert_ocr` is the
    /// passthrough populator, so the text is stored verbatim.
    async fn seed_day_text(store: &SqliteStore, day_start: i64, n: usize, text: &str) -> Vec<i64> {
        let mut ids = Vec::new();
        for i in 0..n {
            let at = day_start + (i as i64) * 1000;
            let fid = store
                .insert_frame(NewFrame {
                    captured_at: at,
                    monitor_index: 0,
                    width: 1920,
                    height: 1080,
                    image_path: format!("frames/{at}.jpg"),
                    content_hash: format!("h{at}"),
                    app_hint: None,
                    window_title: None,
                    browser_url: None,
                    capture_trigger: None,
                })
                .await
                .unwrap();
            store
                .insert_ocr(
                    fid,
                    OcrResult {
                        text: text.to_string(),
                        mean_confidence: -1.0,
                        engine: "test".to_string(),
                        spans: Vec::new(),
                    },
                )
                .await
                .unwrap();
            ids.push(fid);
        }
        ids
    }

    #[tokio::test]
    async fn empty_range_is_honest_with_no_sidecar_call() {
        let store = SqliteStore::open_in_memory().unwrap();
        let calls = Arc::new(AtomicUsize::new(0));
        let answer = FakeAnswer {
            calls: calls.clone(),
            big: false,
        };
        let cancel = AtomicBool::new(false);
        let out = generate_report(
            &store,
            &answer,
            ReportRange::Daily,
            0,
            DAY_MS,
            None,
            None,
            cfg(),
            None,
            &cancel,
        )
        .await
        .unwrap();
        assert_eq!(out.mode, ReportMode::Empty);
        assert_eq!(out.passes, 0);
        assert!(out.cited_frame_ids.is_empty());
        assert_eq!(
            calls.load(Ordering::Relaxed),
            0,
            "no model call on empty range"
        );
    }

    struct FirstFrameOnly(FakeAnswer);
    #[async_trait]
    impl AnswerProvider for FirstFrameOnly {
        async fn answer(
            &self,
            query: &str,
            context: &[RetrievedChunk],
            opts: AnswerOpts,
            tx: tokio::sync::mpsc::Sender<AnswerDelta>,
        ) -> Result<()> {
            self.0.answer(query, context, opts, tx).await
        }
        async fn summarize(
            &self,
            system: &str,
            instruction: &str,
            context: &[RetrievedChunk],
            opts: AnswerOpts,
        ) -> Result<(String, Vec<i64>)> {
            self.0
                .summarize(system, instruction, &context[..context.len().min(1)], opts)
                .await
        }
    }

    #[tokio::test]
    async fn provider_context_loss_is_partial_and_provenance_matches_read_frames() {
        let store = SqliteStore::open_in_memory().unwrap();
        let expected = seed_day(&store, 0, 5).await;
        let answer = FirstFrameOnly(FakeAnswer {
            calls: Arc::new(AtomicUsize::new(0)),
            big: false,
        });
        let output = generate_report(
            &store,
            &answer,
            ReportRange::MemoryDaily,
            0,
            DAY_MS,
            Some("framing must never turn this into a relevance query"),
            None,
            cfg(),
            None,
            &AtomicBool::new(false),
        )
        .await
        .unwrap();
        assert_eq!(output.frames_sampled, 5);
        assert_eq!(output.frame_ids, vec![expected[0]]);
        assert_eq!(output.frames_summarized, 1);
        assert_eq!(output.periods_covered, 1);
        assert!(output.truncated);
    }

    #[tokio::test]
    async fn memory_daily_preserves_coverage_and_uses_selected_window_framing() {
        let store = SqliteStore::open_in_memory().unwrap();
        let expected = seed_day(&store, DAY_MS, 5).await;
        let answer = FakeAnswer {
            calls: Arc::new(AtomicUsize::new(0)),
            big: false,
        };
        let cancel = AtomicBool::new(false);
        let manual = generate_report(
            &store,
            &answer,
            ReportRange::Custom,
            DAY_MS,
            2 * DAY_MS,
            None,
            None,
            cfg(),
            None,
            &cancel,
        )
        .await
        .unwrap();
        let memory = generate_report(
            &store,
            &answer,
            ReportRange::MemoryDaily,
            DAY_MS,
            2 * DAY_MS,
            None,
            None,
            cfg(),
            None,
            &cancel,
        )
        .await
        .unwrap();
        assert_eq!(memory.frame_ids, expected);
        assert_eq!(memory.frame_ids, manual.frame_ids);
        assert_eq!(memory.frames_sampled, manual.frames_sampled);
        assert_eq!(memory.periods_covered, manual.periods_covered);
        assert!(memory.markdown.contains("1970-01-02T00:00:00+00:00"));
        assert!(memory.markdown.contains("Explicitly evidenced decisions"));
    }

    #[tokio::test]
    async fn report_retains_full_evidence_beyond_display_cap() {
        let store = SqliteStore::open_in_memory().unwrap();
        let ids = seed_day(&store, 0, 350).await;
        let answer = FakeAnswer {
            calls: Arc::new(AtomicUsize::new(0)),
            big: false,
        };
        let mut config = cfg();
        config.daily_top_k = 350;
        config.weekly_top_k = 350;
        let output = generate_report(
            &store,
            &answer,
            ReportRange::Daily,
            0,
            DAY_MS,
            None,
            None,
            config,
            None,
            &AtomicBool::new(false),
        )
        .await
        .unwrap();
        assert_eq!(output.frame_ids, ids);
        assert_eq!(output.frames_summarized, 350);
        assert_eq!(output.cited_frame_ids.len(), MAX_REPORT_CITATIONS);
    }

    #[tokio::test]
    async fn daily_small_range_uses_single_pass() {
        let store = SqliteStore::open_in_memory().unwrap();
        seed_day(&store, 0, 5).await; // 5 frames in one day, < map_reduce_min_frames
        let calls = Arc::new(AtomicUsize::new(0));
        let answer = FakeAnswer {
            calls: calls.clone(),
            big: false,
        };
        let cancel = AtomicBool::new(false);
        let out = generate_report(
            &store,
            &answer,
            ReportRange::Daily,
            0,
            DAY_MS,
            None,
            None,
            cfg(),
            None,
            &cancel,
        )
        .await
        .unwrap();
        assert_eq!(out.mode, ReportMode::SinglePass);
        assert_eq!(out.passes, 1);
        assert_eq!(out.frames_summarized, 5);
    }

    #[tokio::test]
    async fn dense_single_period_splits_into_passes_without_truncating() {
        let store = SqliteStore::open_in_memory().unwrap();
        // One day, 40 frames each carrying large content_text → far more than one 8192 pass.
        // The single calendar period must fan out into several map passes (the daily-report
        // "more was captured than summarized" bug) instead of collapsing to one truncated pass.
        let big_text = "lorem ipsum dolor sit amet ".repeat(40); // ~1080 chars → ~540 tokens
        let ids = seed_day_text(&store, 0, 40, &big_text).await;
        let calls = Arc::new(AtomicUsize::new(0));
        let answer = FakeAnswer {
            calls: calls.clone(),
            big: false,
        };
        let cancel = AtomicBool::new(false);
        let out = generate_report(
            &store,
            &answer,
            ReportRange::Daily,
            0,
            DAY_MS,
            None,
            None,
            cfg(),
            None,
            &cancel,
        )
        .await
        .unwrap();
        assert_eq!(
            out.mode,
            ReportMode::MapReduce,
            "a dense single day must fan out, not run one truncated pass"
        );
        assert!(
            out.passes >= 3,
            ">= 2 map passes + final (within-period split): {} passes",
            out.passes
        );
        assert_eq!(out.periods_total, 1);
        assert_eq!(
            out.periods_covered, 1,
            "still one calendar period — the split is internal"
        );
        // No truncation: every sampled frame is summarized across the split passes.
        assert_eq!(out.frames_summarized, ids.len() as u32);
        assert!(!out.truncated, "splitting covers all sampled frames");
        // The day's span survives: earliest and latest frames are both cited.
        assert!(out.cited_frame_ids.contains(ids.first().unwrap()));
        assert!(out.cited_frame_ids.contains(ids.last().unwrap()));
    }

    #[tokio::test]
    async fn weekly_covers_every_active_day_and_cites_first_and_last() {
        let store = SqliteStore::open_in_memory().unwrap();
        // 7 days; a dense Monday and a quiet Saturday, each day active.
        let mut first_day = Vec::new();
        let mut last_day = Vec::new();
        for d in 0..7i64 {
            let n = if d == 0 {
                60
            } else if d == 5 {
                4
            } else {
                15
            };
            let ids = seed_day(&store, d * DAY_MS, n).await;
            match d {
                0 => first_day = ids,
                6 => last_day = ids,
                _ => {}
            }
        }
        let calls = Arc::new(AtomicUsize::new(0));
        let answer = FakeAnswer {
            calls: calls.clone(),
            big: false,
        };
        let cancel = AtomicBool::new(false);
        let out = generate_report(
            &store,
            &answer,
            ReportRange::Weekly,
            0,
            7 * DAY_MS,
            None,
            None,
            cfg(),
            None,
            &cancel,
        )
        .await
        .unwrap();
        assert_eq!(out.mode, ReportMode::MapReduce);
        assert_eq!(out.periods_total, 7);
        assert_eq!(out.periods_covered, 7, "every active day summarized");
        // Citation propagation: frames from BOTH the first and last day survive.
        assert!(
            first_day.iter().any(|id| out.cited_frame_ids.contains(id)),
            "first day must be cited"
        );
        assert!(
            last_day.iter().any(|id| out.cited_frame_ids.contains(id)),
            "last day must be cited (no trailing-day drop)"
        );
        // A dense Monday cannot starve a quiet Saturday: the dense day is sampled
        // down (capped near its share) while the quiet day keeps all 4 frames.
        assert!(out.frames_sampled <= cfg().weekly_top_k);
    }

    #[tokio::test]
    async fn reduce_overflow_preserves_all_days_via_hierarchical_reduce() {
        let store = SqliteStore::open_in_memory().unwrap();
        let mut first_day = Vec::new();
        let mut last_day = Vec::new();
        for d in 0..7i64 {
            let ids = seed_day(&store, d * DAY_MS, 15).await;
            match d {
                0 => first_day = ids,
                6 => last_day = ids,
                _ => {}
            }
        }
        let calls = Arc::new(AtomicUsize::new(0));
        // `big` summaries (7 × ~2k tokens) overflow one reduce pass → hierarchical.
        let answer = FakeAnswer {
            calls: calls.clone(),
            big: true,
        };
        let cancel = AtomicBool::new(false);
        let out = generate_report(
            &store,
            &answer,
            ReportRange::Weekly,
            0,
            7 * DAY_MS,
            None,
            None,
            cfg(),
            None,
            &cancel,
        )
        .await
        .unwrap();
        assert_eq!(out.mode, ReportMode::MapReduce);
        // 7 map + 1 reduce (the 6-node group; the trailing single node passes through with
        // no call) + 1 final = 9 passes (hierarchical reduce engaged).
        assert!(
            out.passes >= 9,
            "hierarchical reduce ran: {} passes",
            out.passes
        );
        assert!(first_day.iter().any(|id| out.cited_frame_ids.contains(id)));
        assert!(
            last_day.iter().any(|id| out.cited_frame_ids.contains(id)),
            "no day dropped through the reduce tree"
        );
    }

    #[tokio::test]
    async fn cancellation_between_passes_returns_err() {
        let store = SqliteStore::open_in_memory().unwrap();
        seed_day(&store, 0, 5).await;
        let answer = FakeAnswer {
            calls: Arc::new(AtomicUsize::new(0)),
            big: false,
        };
        let cancel = AtomicBool::new(true); // already cancelled
        let out = generate_report(
            &store,
            &answer,
            ReportRange::Daily,
            0,
            DAY_MS,
            None,
            None,
            cfg(),
            None,
            &cancel,
        )
        .await;
        assert!(out.is_err(), "a set cancel flag aborts before the pass");
    }

    #[tokio::test]
    async fn session_recap_with_overlapping_spans_cites_only_the_named_session() {
        let store = SqliteStore::open_in_memory().unwrap();
        let wanted_session = store
            .insert_session(NewSession {
                started_at: 0,
                ended_at: Some(10_000),
                kind: SessionKind::Ai,
                tool: Some("codex".to_string()),
                host: Some(SessionHost::Desktop),
                context_key: "ai:codex".to_string(),
                confidence: 0.9,
                frozen: false,
            })
            .await
            .unwrap();
        let other_session = store
            .insert_session(NewSession {
                started_at: 0,
                ended_at: Some(10_000),
                kind: SessionKind::Meeting,
                tool: None,
                host: Some(SessionHost::Desktop),
                context_key: "meeting:teams".to_string(),
                confidence: 0.9,
                frozen: false,
            })
            .await
            .unwrap();
        let wanted_ids = seed_day(&store, 0, 4).await;
        let other_ids = seed_day(&store, 500, 4).await;
        store
            .assign_frames_session(&wanted_ids, Some(wanted_session))
            .await
            .unwrap();
        store
            .assign_frames_session(&other_ids, Some(other_session))
            .await
            .unwrap();
        let answer = FakeAnswer {
            calls: Arc::new(AtomicUsize::new(0)),
            big: false,
        };
        let cancel = AtomicBool::new(false);

        let out = generate_session_recap(&store, &answer, wanted_session, cfg(), None, &cancel)
            .await
            .unwrap();

        assert!(!out.cited_frame_ids.is_empty());
        assert!(out.cited_frame_ids.iter().all(|id| wanted_ids.contains(id)));
        assert!(out.cited_frame_ids.iter().all(|id| !other_ids.contains(id)));
    }

    #[tokio::test]
    async fn session_recap_without_usable_content_makes_zero_model_calls() {
        let store = SqliteStore::open_in_memory().unwrap();
        let session_id = store
            .insert_session(NewSession {
                started_at: 0,
                ended_at: Some(1_000),
                kind: SessionKind::Focus,
                tool: None,
                host: Some(SessionHost::Ide),
                context_key: "focus:code".to_string(),
                confidence: 0.7,
                frozen: false,
            })
            .await
            .unwrap();
        let frame_id = store
            .insert_frame(NewFrame {
                captured_at: 100,
                monitor_index: 0,
                width: 1920,
                height: 1080,
                image_path: "frames/empty.webp".to_string(),
                content_hash: "empty".to_string(),
                app_hint: Some("Code".to_string()),
                window_title: Some("Code".to_string()),
                browser_url: None,
                capture_trigger: None,
            })
            .await
            .unwrap();
        store
            .assign_frames_session(&[frame_id], Some(session_id))
            .await
            .unwrap();
        let calls = Arc::new(AtomicUsize::new(0));
        let answer = FakeAnswer {
            calls: calls.clone(),
            big: false,
        };
        let cancel = AtomicBool::new(false);

        let out = generate_session_recap(&store, &answer, session_id, cfg(), None, &cancel)
            .await
            .unwrap();

        assert_eq!(out.mode, ReportMode::Empty);
        assert_eq!(out.passes, 0);
        assert_eq!(calls.load(Ordering::Relaxed), 0);
    }

    // ---- Local calendar-day memory grid (`03 §8c`) ----

    fn stamp(value: &str) -> i64 {
        chrono::DateTime::parse_from_rfc3339(value)
            .unwrap()
            .timestamp_millis()
    }

    #[tokio::test]
    async fn memory_grid_counts_a_25h_dst_day_as_one_period() {
        let store = SqliteStore::open_in_memory().unwrap();
        // Europe/Paris fall-back day 2026-10-25: local 00:00 +02:00 → next local 00:00
        // +01:00 is a 25 h span that the legacy UTC grid ceil-divides into 2 periods.
        let start = stamp("2026-10-24T22:00:00Z");
        let end = stamp("2026-10-25T23:00:00Z");
        assert_eq!(end - start, 25 * 3_600_000);
        seed_day(&store, start + 3_600_000, 2).await;
        let calls = Arc::new(AtomicUsize::new(0));
        let answer = FakeAnswer { calls, big: false };
        let cancel = AtomicBool::new(false);

        let memory = generate_report(
            &store,
            &answer,
            ReportRange::MemoryDaily,
            start,
            end,
            None,
            Some("Europe/Paris"),
            cfg(),
            None,
            &cancel,
        )
        .await
        .unwrap();
        assert_eq!(memory.periods_total, 1, "a 25 h local day is one period");
        assert_eq!(memory.periods_covered, 1);
        assert_eq!(memory.frames_sampled, 2);

        // Legacy default (no saved zone) keeps the uniform UTC grid: ceil(25 h / 24 h) = 2.
        let legacy = generate_report(
            &store,
            &answer,
            ReportRange::MemoryDaily,
            start,
            end,
            None,
            None,
            cfg(),
            None,
            &cancel,
        )
        .await
        .unwrap();
        assert_eq!(
            legacy.periods_total, 2,
            "legacy UTC grid behavior is unchanged"
        );
    }

    #[tokio::test]
    async fn memory_week_has_exactly_seven_local_day_periods_across_dst() {
        let store = SqliteStore::open_in_memory().unwrap();
        // Seven Europe/Paris local days 2026-10-21 00:00 → 2026-10-28 00:00, one of
        // them the 25 h fall-back day: 7 local periods (legacy UTC grid: ceil(169 h/24 h)=8).
        let start = stamp("2026-10-20T22:00:00Z");
        let end = stamp("2026-10-27T23:00:00Z");
        let periods =
            crate::memory_schedule::local_day_grid("Europe/Paris", start, end, 31).unwrap();
        assert_eq!(periods.len(), 7);
        for (period_start, _) in &periods {
            seed_day(&store, period_start + 3_600_000, 1).await;
        }
        let calls = Arc::new(AtomicUsize::new(0));
        let answer = FakeAnswer { calls, big: false };
        let cancel = AtomicBool::new(false);

        let memory = generate_report(
            &store,
            &answer,
            ReportRange::MemoryDaily,
            start,
            end,
            None,
            Some("Europe/Paris"),
            cfg(),
            None,
            &cancel,
        )
        .await
        .unwrap();
        assert_eq!(
            memory.periods_total, 7,
            "seven local days are seven periods"
        );
        assert_eq!(memory.periods_covered, 7);
        assert_eq!(memory.frames_sampled, 7);

        let legacy = generate_report(
            &store,
            &answer,
            ReportRange::MemoryDaily,
            start,
            end,
            None,
            None,
            cfg(),
            None,
            &cancel,
        )
        .await
        .unwrap();
        assert_eq!(
            legacy.periods_total, 8,
            "legacy UTC grid behavior is unchanged"
        );
    }

    #[tokio::test]
    async fn memory_grid_handles_spring_forward_and_a_partial_local_day() {
        let store = SqliteStore::open_in_memory().unwrap();
        let calls = Arc::new(AtomicUsize::new(0));
        let answer = FakeAnswer { calls, big: false };
        let cancel = AtomicBool::new(false);

        // 2026-03-29 (Europe/Paris) is a 23 h spring-forward day → one period.
        let short_start = stamp("2026-03-28T23:00:00Z");
        let short_end = stamp("2026-03-29T22:00:00Z");
        assert_eq!(short_end - short_start, 23 * 3_600_000);
        seed_day(&store, short_start + 3_600_000, 1).await;
        let short = generate_report(
            &store,
            &answer,
            ReportRange::MemoryDaily,
            short_start,
            short_end,
            None,
            Some("Europe/Paris"),
            cfg(),
            None,
            &cancel,
        )
        .await
        .unwrap();
        assert_eq!(short.periods_total, 1, "a 23 h local day is one period");
        assert_eq!(short.periods_covered, 1);

        // A partial local day (window frozen mid-day) is still exactly one period.
        let partial_start = stamp("2026-03-29T22:00:00Z"); // 2026-03-30 00:00 +02:00
        let partial_end = stamp("2026-03-30T08:00:00Z"); // 10 h into the local day
        seed_day(&store, partial_start + 3_600_000, 1).await;
        let partial = generate_report(
            &store,
            &answer,
            ReportRange::MemoryDaily,
            partial_start,
            partial_end,
            None,
            Some("Europe/Paris"),
            cfg(),
            None,
            &cancel,
        )
        .await
        .unwrap();
        assert_eq!(
            partial.periods_total, 1,
            "a partial local day is one period"
        );
        assert_eq!(partial.periods_covered, 1);
    }

    // ---- Weekly synthesis engine (`03 §8e`) ----

    /// A saved daily run fixture: finished, with a result whose provenance is `frame_ids`.
    #[test]
    fn weekly_citation_check_matches_whole_run_ids_only() {
        let run = |id: &str| {
            weekly_run(
                id,
                0,
                DAY_MS,
                "1970-01-01",
                vec![],
                false,
                ReportOutcome::Ok,
            )
        };
        let consumed = vec![run("daily-7")];
        assert!(weekly_cites_consumed_daily(
            "Shipped the parser (daily run daily-7).",
            &consumed
        ));
        assert!(weekly_cites_consumed_daily("daily-7", &consumed));
        assert!(!weekly_cites_consumed_daily(
            "See daily-70 and xdaily-7.",
            &consumed
        ));
        assert!(!weekly_cites_consumed_daily("daily-7_b", &consumed));
        assert!(!weekly_cites_consumed_daily("", &consumed));
        assert!(!weekly_cites_consumed_daily("anything", &[run("")]));
    }

    /// Two saved dailies with distinct run, frame and session provenance, one on each of
    /// the week's first two local dates. Expectations are derived from the fixture, never
    /// restated as literals.
    fn two_cited_days() -> (Vec<ReportRun>, Vec<String>) {
        let (start, _) = week_bounds();
        let dates = week_dates();
        let mut first = weekly_run(
            "daily-first",
            start,
            start + DAY_MS,
            &dates[0],
            vec![101, 102],
            false,
            ReportOutcome::Ok,
        );
        first.result.as_mut().unwrap().session_ids = vec![7_701, 7_702];
        let mut second = weekly_run(
            "daily-second",
            start + DAY_MS,
            start + 2 * DAY_MS,
            &dates[1],
            vec![201, 202],
            false,
            ReportOutcome::Ok,
        );
        second.result.as_mut().unwrap().session_ids = vec![7_801];
        (vec![first, second], dates)
    }

    /// `03 §8e`: every top-level item under the four promotable headings must cite a
    /// consumed provenance token — a daily run ID, or a frame or session ID from that
    /// day's saved report — and an item naming a day must cite that day.
    #[test]
    fn weekly_citation_check_accepts_each_item_carrying_day_provenance() {
        let (consumed, dates) = two_cited_days();
        let first = &consumed[0];
        let second = &consumed[1];
        let second_frames = &second.result.as_ref().unwrap().frame_ids;
        let second_sessions = &second.result.as_ref().unwrap().session_ids;
        let markdown = format!(
            "## Activity\n\n\
             - shipped the parser (daily run {})\n\
             - reviewed the queue (frame {})\n\n\
             ## Explicitly evidenced decisions\n\n\
             - {}: adopt the weekly cadence (daily run {})\n\n\
             ## Open questions\n\n\
             - {}: keep exports local (session {})\n\n\
             ## Next steps\n\n\
             - wire promotion (daily run {})\n",
            first.run_id,
            second_frames[0],
            dates[0],
            first.run_id,
            dates[1],
            second_sessions[0],
            second.run_id,
        );
        assert!(weekly_cites_consumed_daily(&markdown, &consumed));

        // A day claim citing only another day's run is still uncited: the token must
        // come from the day the item names.
        let wrong_day = format!(
            "## Activity\n\n- {}: adopt the cadence (daily run {})\n",
            dates[1], first.run_id
        );
        assert!(!weekly_cites_consumed_daily(&wrong_day, &consumed));
    }

    /// `03 §8e`: one cited item does not license the rest. A document-level match is not
    /// enough — the service must refuse the synthesis as `GENERATION_FAILED`.
    #[tokio::test]
    async fn weekly_uncited_item_is_generation_failed() {
        let store = SqliteStore::open_in_memory().unwrap();
        let (start, end) = week_bounds();
        let dates = week_dates();
        // No live evidence, so both days are carried as saved prose; the answer below is
        // the markdown the final pass produces, and only its first item is cited.
        let runs: Vec<ReportRun> = (0..2)
            .map(|offset| {
                let day_start = start + offset as i64 * DAY_MS;
                weekly_run(
                    &format!("daily-{}", dates[offset]),
                    day_start,
                    day_start + DAY_MS,
                    &dates[offset],
                    Vec::new(),
                    false,
                    ReportOutcome::Ok,
                )
            })
            .collect();
        for run in &runs {
            store.create_report_run(run.clone()).await.unwrap();
        }
        let markdown = format!(
            "## Activity\n\n- shipped the parser (daily run {})\n- reviewed the queue\n",
            runs[0].run_id
        );
        assert!(
            !weekly_cites_consumed_daily(&markdown, &runs),
            "one cited item must not satisfy the check for the whole document"
        );
        let answer = Arc::new(FixedMarkdownAnswer(markdown));
        let result = execute_weekly(
            &store,
            WeeklyExecutionRequest {
                start,
                end,
                timezone: "Etc/UTC",
                config: cfg(),
            },
            move || {
                let answer = answer.clone();
                async move { Ok(answer as Arc<dyn AnswerProvider>) }
            },
            None,
            &AtomicBool::new(false),
        )
        .await;
        let Err(err) = result else {
            panic!("an uncited promotable item must not be saved as a successful synthesis");
        };
        assert_eq!(err.code, "GENERATION_FAILED");
        assert!(err.message.contains("did not cite"));
    }

    fn weekly_run(
        run_id: &str,
        start: i64,
        end: i64,
        local_date: &str,
        frame_ids: Vec<i64>,
        truncated: bool,
        outcome: ReportOutcome,
    ) -> ReportRun {
        ReportRun {
            requested_range: None,
            run_id: run_id.to_string(),
            source_id: "test-source".to_string(),
            kind: ReportRunKind::Daily,
            schedule_id: Some("memory.daily".to_string()),
            revision_of: None,
            window_start: start,
            window_end: end,
            timezone: "Etc/UTC".to_string(),
            local_date: local_date.to_string(),
            phase: ReportRunPhase::Finished,
            outcome: Some(outcome),
            error: None,
            result: Some(SavedReport {
                markdown: format!("Daily report for {local_date}."),
                model: Some("test-model".to_string()),
                frame_ids: frame_ids.clone(),
                session_ids: Vec::new(),
                cited_frame_ids: frame_ids.clone(),
                frames_sampled: frame_ids.len() as u32,
                frames_summarized: frame_ids.len() as u32,
                periods_total: 1,
                periods_covered: 1,
                passes: 1,
                truncated,
                daily_run_ids: Vec::new(),
            }),
            config_snapshot: "{}".to_string(),
            created_at: start,
            updated_at: start,
            auto_retry: None,
        }
    }

    /// The Monday-anchored ISO week 2026-10-12 … 2026-10-19 (`Etc/UTC`, seven dates).
    fn week_bounds() -> (i64, i64) {
        (stamp("2026-10-12T00:00:00Z"), stamp("2026-10-19T00:00:00Z"))
    }

    /// The seven local calendar dates of [`week_bounds`], computed independently of the
    /// engine under test.
    fn week_dates() -> Vec<String> {
        (0..7)
            .map(|offset| {
                (chrono::NaiveDate::from_ymd_opt(2026, 10, 12).unwrap()
                    + chrono::Duration::days(offset))
                .to_string()
            })
            .collect()
    }

    /// `03 §8e` missing-day detection enumerates dates through the kernel's single
    /// `window_local_dates` computation — never a second 24 h-offset walk — so both agree
    /// for every window shape, including DST weeks where a UTC day count would not.
    #[test]
    fn weekly_missing_local_dates_uses_the_shared_window_enumeration() {
        for (timezone, start, end) in [
            ("Etc/UTC", week_bounds().0, week_bounds().1),
            (
                "Europe/Paris",
                stamp("2026-03-22T23:00:00Z"),
                stamp("2026-03-29T22:00:00Z"),
            ),
            (
                "Europe/Paris",
                stamp("2026-10-18T22:00:00Z"),
                stamp("2026-10-25T23:00:00Z"),
            ),
        ] {
            assert_eq!(
                weekly_missing_local_dates(&[], start, end, timezone).unwrap(),
                crate::memory_schedule::window_local_dates(timezone, start, end).unwrap()
            );
        }
    }

    #[tokio::test]
    async fn weekly_requires_saved_dailies() {
        let store = SqliteStore::open_in_memory().unwrap();
        let (start, end) = week_bounds();
        // No saved dailies in the week and no captured evidence: the frozen NO_DATA
        // shape — Empty, no model, every local date reported missing — and the resolver
        // must never be asked for a provider.
        let execution = execute_weekly(
            &store,
            WeeklyExecutionRequest {
                start,
                end,
                timezone: "Etc/UTC",
                config: cfg(),
            },
            || async { panic!("a week without saved dailies must not resolve a model") },
            None,
            &AtomicBool::new(false),
        )
        .await
        .unwrap();
        assert_eq!(execution.output.mode, ReportMode::Empty);
        assert!(execution.model.is_none());
        assert!(execution.daily_run_ids.is_empty());
        assert_eq!(execution.missing_local_dates, week_dates());
        assert!(execution.output.markdown.contains("No captured content"));
    }

    /// `03 §8e`: NO_DATA is a *measured* day, so a week whose consumable dailies are all
    /// NO_DATA measured nothing at all. It is an empty week — no model is resolved, no
    /// synthesis is generated, nothing is saved OK over zero frames — while the consumed
    /// runs are still recorded as the provenance of what was inspected.
    #[tokio::test]
    async fn weekly_all_no_data_dailies_is_no_data() {
        let store = SqliteStore::open_in_memory().unwrap();
        let (start, end) = week_bounds();
        // Seven NO_DATA saved dailies (capture paused the whole week). Each is a finished
        // daily with a saved result, exactly the shape the caller persists for Empty.
        let mut consumed_ids = Vec::new();
        for offset in 0..7usize {
            let day_start = start + offset as i64 * DAY_MS;
            let date = week_date_of(offset);
            let run = weekly_run(
                &format!("daily-{date}"),
                day_start,
                day_start + DAY_MS,
                &date,
                Vec::new(),
                false,
                ReportOutcome::NoData,
            );
            store.create_report_run(run).await.unwrap();
            consumed_ids.push(format!("daily-{date}"));
        }
        assert_eq!(consumed_ids.len(), 7);
        let execution = execute_weekly(
            &store,
            WeeklyExecutionRequest {
                start,
                end,
                timezone: "Etc/UTC",
                config: cfg(),
            },
            || async { panic!("a week of all-NO_DATA dailies must not resolve a model") },
            None,
            &AtomicBool::new(false),
        )
        .await
        .unwrap();
        assert_eq!(execution.output.mode, ReportMode::Empty);
        assert!(execution.model.is_none());
        assert!(execution.output.markdown.contains("No captured content"));
        // Provenance of the inspected window: the consumed daily runs, oldest-first, in
        // the same store order the generating path records.
        assert_eq!(execution.daily_run_ids, consumed_ids);
        // A NO_DATA day is covered coverage, so the empty week is not also "missing days".
        assert!(execution.missing_local_dates.is_empty());
    }

    /// The all-NO_DATA week that nonetheless holds captured evidence is refused, not
    /// mislabelled or synthesized: `03 §8e` allows NO_DATA only for a window with no
    /// usable content either, and a synthesis over days no daily measured would have no
    /// daily-run provenance to cite.
    #[tokio::test]
    async fn weekly_all_no_data_dailies_with_evidence_is_refused() {
        let store = SqliteStore::open_in_memory().unwrap();
        let (start, end) = week_bounds();
        // Frames were captured in the week, yet every daily measured nothing.
        seed_day(&store, start + 3_600_000, 2).await;
        for offset in 0..7usize {
            let day_start = start + offset as i64 * DAY_MS;
            let date = week_date_of(offset);
            let run = weekly_run(
                &format!("daily-{date}"),
                day_start,
                day_start + DAY_MS,
                &date,
                Vec::new(),
                false,
                ReportOutcome::NoData,
            );
            store.create_report_run(run).await.unwrap();
        }
        let result = execute_weekly(
            &store,
            WeeklyExecutionRequest {
                start,
                end,
                timezone: "Etc/UTC",
                config: cfg(),
            },
            || async { panic!("an all-NO_DATA week must not resolve a model") },
            None,
            &AtomicBool::new(false),
        )
        .await;
        let Err(err) = result else {
            panic!("a week of all-NO_DATA dailies over captured evidence must not be saved OK");
        };
        assert_eq!(err.code, "GENERATION_FAILED");
        assert!(err.message.contains("saved daily reports"));
    }

    /// The complement of the rule above: one NO_DATA day among six measured days is a
    /// covered day, not a missing one. The week is synthesized normally and the quiet
    /// date never appears in `missing_local_dates`.
    #[tokio::test]
    async fn weekly_no_data_day_counts_as_covered() {
        let store = SqliteStore::open_in_memory().unwrap();
        let (start, end) = week_bounds();
        // 2026-10-15, offset 3 of the Monday-anchored week, measured nothing.
        let quiet = 3usize;
        let mut consumed_ids = Vec::new();
        for offset in 0..7usize {
            let day_start = start + offset as i64 * DAY_MS;
            let date = week_date_of(offset);
            let (frames, outcome) = if offset == quiet {
                (Vec::new(), ReportOutcome::NoData)
            } else {
                (
                    seed_day(&store, day_start + 1_000, 2).await,
                    ReportOutcome::Ok,
                )
            };
            let run = weekly_run(
                &format!("daily-{date}"),
                day_start,
                day_start + DAY_MS,
                &date,
                frames,
                false,
                outcome,
            );
            store.create_report_run(run).await.unwrap();
            consumed_ids.push(format!("daily-{date}"));
        }
        let calls = Arc::new(AtomicUsize::new(0));
        let provider_calls = calls.clone();
        let execution =
            execute_weekly(
                &store,
                WeeklyExecutionRequest {
                    start,
                    end,
                    timezone: "Etc/UTC",
                    config: cfg(),
                },
                || {
                    let calls = provider_calls.clone();
                    async move {
                        Ok(Arc::new(FakeAnswer { calls, big: false }) as Arc<dyn AnswerProvider>)
                    }
                },
                None,
                &AtomicBool::new(false),
            )
            .await
            .unwrap();
        assert!(
            calls.load(Ordering::Relaxed) > 0,
            "six measured days must still reach the model"
        );
        assert_ne!(execution.output.mode, ReportMode::Empty);
        // (`model` stays `None`: the fake provider leaves its label unset — the point here
        // is that a provider was resolved and called at all.)
        assert_eq!(execution.daily_run_ids, consumed_ids);
        assert!(
            execution.missing_local_dates.is_empty(),
            "a NO_DATA day is measured coverage, not a missing day: {:?}",
            execution.missing_local_dates
        );
        assert!(!execution.missing_local_dates.contains(&week_date_of(quiet)));
    }

    /// `03 §8e`: PARTIAL whenever a day lacks its saved daily report. The all-NO_DATA
    /// empty-week path is only for a week whose every local date was measured empty; one
    /// NO_DATA daily beside six days with no saved daily is an incomplete week and must
    /// never come back as the empty (NO_DATA) shape that would label those days quiet.
    #[tokio::test]
    async fn weekly_incomplete_all_no_data_week_is_not_empty() {
        let store = SqliteStore::open_in_memory().unwrap();
        let (start, end) = week_bounds();
        let date = week_date_of(0);
        let run = weekly_run(
            &format!("daily-{date}"),
            start,
            start + DAY_MS,
            &date,
            Vec::new(),
            false,
            ReportOutcome::NoData,
        );
        store.create_report_run(run).await.unwrap();
        let resolved = Arc::new(AtomicBool::new(false));
        let resolver_flag = resolved.clone();
        let calls = Arc::new(AtomicUsize::new(0));
        let provider_calls = calls.clone();
        let result = execute_weekly(
            &store,
            WeeklyExecutionRequest {
                start,
                end,
                timezone: "Etc/UTC",
                config: cfg(),
            },
            || {
                let resolved = resolver_flag.clone();
                let calls = provider_calls.clone();
                async move {
                    resolved.store(true, Ordering::Relaxed);
                    Ok(Arc::new(FakeAnswer { calls, big: false }) as Arc<dyn AnswerProvider>)
                }
            },
            None,
            &AtomicBool::new(false),
        )
        .await;
        assert!(
            resolved.load(Ordering::Relaxed),
            "an incomplete all-NO_DATA week must not take the empty-week NO_DATA path"
        );
        let execution = result.expect("the incomplete week is synthesized like any partial week");
        // Not Empty, so the caller saves PARTIAL with the missing-days banner, never NO_DATA.
        assert_ne!(execution.output.mode, ReportMode::Empty);
        assert_eq!(execution.missing_local_dates, week_dates()[1..].to_vec());
        assert_eq!(execution.daily_run_ids, vec![format!("daily-{date}")]);
        assert!(calls.load(Ordering::Relaxed) > 0);
    }

    #[tokio::test]
    async fn weekly_evidence_without_saved_dailies_is_refused() {
        let store = SqliteStore::open_in_memory().unwrap();
        let (start, end) = week_bounds();
        // Captured frames exist in the week, but no saved daily report covers any date.
        // `03 §8e` defines neither NO_DATA (that needs no evidence too) nor a synthesis
        // for this, so the run must stop instead of guessing.
        seed_day(&store, start + 3_600_000, 2).await;
        let result = execute_weekly(
            &store,
            WeeklyExecutionRequest {
                start,
                end,
                timezone: "Etc/UTC",
                config: cfg(),
            },
            || async { panic!("no saved dailies must not resolve a model") },
            None,
            &AtomicBool::new(false),
        )
        .await;
        let Err(err) = result else {
            panic!("captured frames without saved dailies must not become Empty/NO_DATA or a synthesis");
        };
        assert_eq!(err.code, "GENERATION_FAILED");
        assert!(err.message.contains("saved daily reports"));
    }

    #[tokio::test]
    async fn partial_week_reports_missing_days() {
        let store = SqliteStore::open_in_memory().unwrap();
        let (start, end) = week_bounds();
        // Five of the seven local dates have saved dailies; 2026-10-15 and 2026-10-16 do
        // not (offsets 3 and 4 of the Monday-anchored week).
        let seeded = [0usize, 1, 2, 5, 6];
        let mut consumed_ids = Vec::new();
        for offset in seeded {
            let day_start = start + offset as i64 * DAY_MS;
            let date = week_dates()[offset].clone();
            let frames = seed_day(&store, day_start + 1_000, 2).await;
            let run = weekly_run(
                &format!("daily-{date}"),
                day_start,
                day_start + DAY_MS,
                &date,
                frames,
                false,
                ReportOutcome::Ok,
            );
            store.create_report_run(run).await.unwrap();
            consumed_ids.push(format!("daily-{date}"));
        }
        // Expected missing dates computed in the test from the fixture, not by calling the
        // engine's helper.
        let expected_missing: Vec<String> = week_dates()
            .into_iter()
            .filter(|date| {
                !seeded
                    .iter()
                    .any(|offset| week_date_of(*offset) == date.as_str())
            })
            .collect();
        assert_eq!(expected_missing, vec!["2026-10-15", "2026-10-16"]);

        let calls = Arc::new(AtomicUsize::new(0));
        let provider_calls = calls.clone();
        let execution =
            execute_weekly(
                &store,
                WeeklyExecutionRequest {
                    start,
                    end,
                    timezone: "Etc/UTC",
                    config: cfg(),
                },
                || {
                    let calls = provider_calls.clone();
                    async move {
                        Ok(Arc::new(FakeAnswer { calls, big: false }) as Arc<dyn AnswerProvider>)
                    }
                },
                None,
                &AtomicBool::new(false),
            )
            .await
            .unwrap();
        assert_eq!(execution.missing_local_dates, expected_missing);
        let mut got = execution.daily_run_ids.clone();
        got.sort();
        let mut want = consumed_ids.clone();
        want.sort();
        assert_eq!(got, want, "exactly the consumed saved dailies are recorded");
        assert_ne!(execution.output.mode, ReportMode::Empty);
        assert_eq!(execution.output.periods_total, 7);
        assert_eq!(execution.output.periods_covered, 5);
        assert_eq!(execution.output.frames_summarized, 10);
        assert!(!execution.output.truncated);
        for heading in [
            "Activity",
            "Explicitly evidenced decisions",
            "Open questions",
            "Next steps",
        ] {
            assert!(
                execution.output.markdown.contains(heading),
                "weekly framing missing heading {heading}"
            );
        }
        assert!(
            calls.load(Ordering::Relaxed) > 0,
            "the shared model path ran"
        );
    }

    #[tokio::test]
    async fn partial_or_truncated_dailies_mark_their_dates_missing() {
        let store = SqliteStore::open_in_memory().unwrap();
        let (start, end) = week_bounds();
        // Every date is saved, but 2026-10-15's saved report is flagged truncated and
        // 2026-10-17's run outcome is PARTIAL: both are partial coverage signals.
        let fixtures = [
            (0, ReportOutcome::Ok, false),
            (1, ReportOutcome::Ok, false),
            (2, ReportOutcome::Ok, false),
            (3, ReportOutcome::Ok, true),
            (4, ReportOutcome::Ok, false),
            (5, ReportOutcome::Partial, false),
            (6, ReportOutcome::Ok, false),
        ];
        for (offset, outcome, truncated) in fixtures {
            let day_start = start + offset as i64 * DAY_MS;
            let date = week_dates()[offset].clone();
            let run = weekly_run(
                &format!("daily-{date}"),
                day_start,
                day_start + DAY_MS,
                &date,
                Vec::new(),
                truncated,
                outcome,
            );
            store.create_report_run(run).await.unwrap();
        }
        let provider_calls = Arc::new(AtomicUsize::new(0));
        let execution =
            execute_weekly(
                &store,
                WeeklyExecutionRequest {
                    start,
                    end,
                    timezone: "Etc/UTC",
                    config: cfg(),
                },
                || {
                    let calls = provider_calls.clone();
                    async move {
                        Ok(Arc::new(FakeAnswer { calls, big: false }) as Arc<dyn AnswerProvider>)
                    }
                },
                None,
                &AtomicBool::new(false),
            )
            .await
            .unwrap();
        assert_eq!(
            execution.missing_local_dates,
            vec!["2026-10-15", "2026-10-17"]
        );
    }

    #[tokio::test]
    async fn weekly_no_model_is_blocked() {
        let store = SqliteStore::open_in_memory().unwrap();
        let (start, end) = week_bounds();
        let frames = seed_day(&store, start + 1_000, 2).await;
        let run = weekly_run(
            "daily-2026-10-12",
            start,
            start + DAY_MS,
            "2026-10-12",
            frames,
            false,
            ReportOutcome::Ok,
        );
        store.create_report_run(run).await.unwrap();
        // With saved dailies present the run needs a model: a resolver failure must
        // surface unchanged, with no partial success.
        let result = execute_weekly(
            &store,
            WeeklyExecutionRequest {
                start,
                end,
                timezone: "Etc/UTC",
                config: cfg(),
            },
            || async {
                Err(ReportError {
                    code: "MODEL_UNAVAILABLE".into(),
                    message: "The selected answer model is not installed.".into(),
                })
            },
            None,
            &AtomicBool::new(false),
        )
        .await;
        let Err(err) = result else {
            panic!("a resolver failure must not produce a partial success");
        };
        assert_eq!(err.code, "MODEL_UNAVAILABLE");
        assert_eq!(err.message, "The selected answer model is not installed.");
    }

    /// Returns empty prose with no citations — the blank-prose failure path.
    struct BlankAnswer;

    #[async_trait]
    impl AnswerProvider for BlankAnswer {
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
            Ok((String::new(), Vec::new()))
        }
    }

    #[tokio::test]
    async fn weekly_blank_prose_is_generation_failed() {
        let store = SqliteStore::open_in_memory().unwrap();
        let (start, end) = week_bounds();
        let frames = seed_day(&store, start + 1_000, 2).await;
        store
            .create_report_run(weekly_run(
                "daily-2026-10-12",
                start,
                start + DAY_MS,
                "2026-10-12",
                frames,
                false,
                ReportOutcome::Ok,
            ))
            .await
            .unwrap();
        // Saved dailies were found, so blank model prose is a generation failure — never
        // a successful note and never a NO_DATA claim.
        let result = execute_weekly(
            &store,
            WeeklyExecutionRequest {
                start,
                end,
                timezone: "Etc/UTC",
                config: cfg(),
            },
            || async { Ok(Arc::new(BlankAnswer) as Arc<dyn AnswerProvider>) },
            None,
            &AtomicBool::new(false),
        )
        .await;
        let Err(err) = result else {
            panic!("blank prose after a positive probe must fail");
        };
        assert_eq!(err.code, "GENERATION_FAILED");
        assert!(err.message.contains("no usable text"));
    }

    /// `03 §8e`: a consumed day whose OCR text is gone is carried by its saved prose, but
    /// the frame IDs that saved report still records must stay in the week's cited set.
    /// `frames_sampled` deliberately keeps counting only the Group frames the week read.
    #[tokio::test]
    async fn weekly_saved_prose_carries_frame_ids_without_sampling_them() {
        let store = SqliteStore::open_in_memory().unwrap();
        let (start, end) = week_bounds();
        let dates = week_dates();
        // Day one has readable evidence, so the week samples it as a Group.
        let sampled = seed_day(&store, start + 1_000, 3).await;
        store
            .create_report_run(weekly_run(
                "daily-sampled",
                start,
                start + DAY_MS,
                &dates[0],
                sampled.clone(),
                false,
                ReportOutcome::Ok,
            ))
            .await
            .unwrap();
        // Day two's frames are recorded by its saved daily, then retention removes them:
        // no OCR text survives, so only the saved prose can carry the day's provenance.
        let retained = seed_day(&store, start + DAY_MS + 1_000, 2).await;
        store
            .create_report_run(weekly_run(
                "daily-retained",
                start + DAY_MS,
                start + 2 * DAY_MS,
                &dates[1],
                retained.clone(),
                false,
                ReportOutcome::Ok,
            ))
            .await
            .unwrap();
        for id in &retained {
            store.delete_frame(*id).await.unwrap();
        }
        let answer = FakeAnswer {
            calls: Arc::new(AtomicUsize::new(0)),
            big: false,
        };
        let execution = execute_weekly(
            &store,
            WeeklyExecutionRequest {
                start,
                end,
                timezone: "Etc/UTC",
                config: cfg(),
            },
            || async { Ok(Arc::new(answer) as Arc<dyn AnswerProvider>) },
            None,
            &AtomicBool::new(false),
        )
        .await
        .unwrap();
        // Sampling counts only the day whose text was actually read.
        assert_eq!(execution.output.frames_sampled as usize, sampled.len());
        // The saved daily's recorded frames stay in the full provenance set, and the
        // frontmatter invariant still holds for the union.
        assert_eq!(
            execution.output.frames_summarized as usize,
            execution.output.frame_ids.len()
        );
        for id in &retained {
            assert!(
                execution.output.frame_ids.contains(id),
                "retention must not drop frame {id} from the weekly's frame IDs"
            );
            assert!(
                execution.output.cited_frame_ids.contains(id),
                "retention must not drop frame {id} from the weekly's cited set"
            );
        }
        for id in &sampled {
            assert!(execution.output.frame_ids.contains(id));
        }
        assert_eq!(execution.daily_run_ids.len(), 2);
    }

    /// Records every summarize call's full model input (system + instruction + context
    /// texts/ids) and answers with prose that cites the fixture daily runs it was given —
    /// a stand-in for a model that follows the weekly citation rule.
    struct WeeklyCaptureAnswer {
        seen: std::sync::Mutex<Vec<String>>,
        cite: Vec<String>,
    }

    impl WeeklyCaptureAnswer {
        /// Everything the provider received across its calls, joined.
        fn input(&self) -> String {
            self.seen.lock().unwrap().join("\n---\n")
        }
    }

    #[async_trait]
    impl AnswerProvider for WeeklyCaptureAnswer {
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
            system: &str,
            instruction: &str,
            context: &[RetrievedChunk],
            _opts: AnswerOpts,
        ) -> Result<(String, Vec<i64>)> {
            let cited: Vec<i64> = context.iter().map(|c| c.frame_id).collect();
            let rendered: Vec<String> = context
                .iter()
                .map(|c| format!("[{}] {}", c.frame_id, c.text))
                .collect();
            self.seen
                .lock()
                .unwrap()
                .push(format!("{system}\n{instruction}\n{}", rendered.join("\n")));
            Ok((
                format!("Weekly synthesis citing {}.", self.cite.join(", ")),
                cited,
            ))
        }
    }

    /// Adversarial prose: cites no consumed daily run at all.
    struct UncitedAnswer;

    /// Returns a fixed markdown body from every summarization pass, so a test can put an
    /// exact synthesis under the service-level citation check.
    struct FixedMarkdownAnswer(String);

    #[async_trait]
    impl AnswerProvider for FixedMarkdownAnswer {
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
            Ok((self.0.clone(), Vec::new()))
        }
    }

    #[async_trait]
    impl AnswerProvider for UncitedAnswer {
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
            Ok((
                "The week had activity and next steps, supported by no cited run.".to_string(),
                Vec::new(),
            ))
        }
    }

    #[tokio::test]
    async fn weekly_collapse_path_carries_daily_run_provenance() {
        let store = SqliteStore::open_in_memory().unwrap();
        let (start, end) = week_bounds();
        // A light week — two frames a day, 14 total, below `map_reduce_min_frames` — takes
        // the single-pass collapse, where per-day labels are never sent as model nodes.
        let mut run_ids = Vec::new();
        for offset in 0..7usize {
            let day_start = start + offset as i64 * DAY_MS;
            let date = week_dates()[offset].clone();
            let frames = seed_day(&store, day_start + 1_000, 2).await;
            let run_id = format!("daily-{date}");
            store
                .create_report_run(weekly_run(
                    &run_id,
                    day_start,
                    day_start + DAY_MS,
                    &date,
                    frames,
                    false,
                    ReportOutcome::Ok,
                ))
                .await
                .unwrap();
            run_ids.push(run_id);
        }
        let capture = Arc::new(WeeklyCaptureAnswer {
            seen: std::sync::Mutex::new(Vec::new()),
            cite: vec![run_ids[0].clone(), run_ids[6].clone()],
        });
        let provider = capture.clone();
        let execution = execute_weekly(
            &store,
            WeeklyExecutionRequest {
                start,
                end,
                timezone: "Etc/UTC",
                config: cfg(),
            },
            move || {
                let provider = provider.clone();
                async move { Ok(provider as Arc<dyn AnswerProvider>) }
            },
            None,
            &AtomicBool::new(false),
        )
        .await
        .unwrap();
        // The collapse path ran (one pass, no map nodes)...
        assert_eq!(execution.output.mode, ReportMode::SinglePass);
        // ...and the model input the provider received carries every consumed day's local
        // date and daily run id, so the framing's citation demand is satisfiable.
        let input = capture.input();
        for (offset, run_id) in run_ids.iter().enumerate() {
            assert!(
                input.contains(&week_dates()[offset]),
                "model input must carry consumed day {offset}"
            );
            assert!(
                input.contains(run_id.as_str()),
                "model input must carry consumed daily run id {run_id}"
            );
        }
        // A synthesis citing no consumed daily run (adversarial prose) is refused on the
        // §8c generation-failure path — never persisted as OK.
        let result = execute_weekly(
            &store,
            WeeklyExecutionRequest {
                start,
                end,
                timezone: "Etc/UTC",
                config: cfg(),
            },
            || async { Ok(Arc::new(UncitedAnswer) as Arc<dyn AnswerProvider>) },
            None,
            &AtomicBool::new(false),
        )
        .await;
        let Err(err) = result else {
            panic!("uncited weekly prose must not be saved as a successful synthesis");
        };
        assert_eq!(err.code, "GENERATION_FAILED");
        assert!(err.message.contains("did not cite"));
    }

    #[tokio::test]
    async fn weekly_multiday_range_run_does_not_cover_days() {
        let store = SqliteStore::open_in_memory().unwrap();
        let (start, end) = week_bounds();
        // Captured evidence exists (a positive probe), and one manual multi-day range run
        // is saved over the whole week — enqueued as kind Daily, but spanning every local
        // day, so it is no day's own saved daily.
        seed_day(&store, start + 3_600_000, 2).await;
        let mut range_run = weekly_run(
            "range-2026-10-12_to_2026-10-18",
            start,
            end,
            "2026-10-12",
            Vec::new(),
            false,
            ReportOutcome::Ok,
        );
        range_run.requested_range = Some(MemoryReportRange {
            start_date: "2026-10-12".to_string(),
            end_date: "2026-10-18".to_string(),
        });
        // Manual range runs are not scheduled runs (`03 §8c`).
        range_run.schedule_id = None;
        store.create_report_run(range_run.clone()).await.unwrap();

        // The range run overlaps every local date of the week — the old overlap predicate
        // would have credited all seven — yet it owns none of them (computed here from the
        // seeded window and the week bounds, independently of the engine).
        for offset in 0..7usize {
            let day_start = start + offset as i64 * DAY_MS;
            let day_end = day_start + DAY_MS;
            assert!(
                range_run.window_start < day_end && range_run.window_end > day_start,
                "fixture must overlap day {offset} to exercise the defect"
            );
        }
        // Every date is missing: none has its own single-day saved daily.
        let expected_missing = week_dates();
        assert_eq!(
            weekly_missing_local_dates(&[range_run], start, end, "Etc/UTC").unwrap(),
            expected_missing
        );
        // The week is not complete coverage: the execution refuses (after the positive
        // probe) instead of synthesizing prose about days with no consumed daily run.
        let result = execute_weekly(
            &store,
            WeeklyExecutionRequest {
                start,
                end,
                timezone: "Etc/UTC",
                config: cfg(),
            },
            || async { panic!("a week without a consumable saved daily must not resolve a model") },
            None,
            &AtomicBool::new(false),
        )
        .await;
        let Err(err) = result else {
            panic!("a range run must not let the week be saved as complete coverage");
        };
        assert_eq!(err.code, "GENERATION_FAILED");
    }

    #[tokio::test]
    async fn weekly_base_and_revision_do_not_inflate_truncation() {
        let (start, end) = week_bounds();
        let day = start; // the 2026-10-12 local day (Etc/UTC)
        for pruned in [None, Some(9_000_001i64)] {
            let store = SqliteStore::open_in_memory().unwrap();
            let frames = seed_day(&store, day + 1_000, 5).await;
            // The base daily and its Regenerate revision are both consumed (no revision
            // precedence) and their recorded evidence overlaps; the pruned variant records
            // one frame id whose evidence is gone (retention).
            let revision_ids: Vec<i64> = frames[2..].iter().copied().chain(pruned).collect();
            store
                .create_report_run(weekly_run(
                    "daily-base",
                    day,
                    day + DAY_MS,
                    "2026-10-12",
                    frames.clone(),
                    false,
                    ReportOutcome::Ok,
                ))
                .await
                .unwrap();
            let mut revision = weekly_run(
                "daily-rev",
                day,
                day + DAY_MS,
                "2026-10-12",
                revision_ids.clone(),
                false,
                ReportOutcome::Ok,
            );
            revision.revision_of = Some("daily-base".to_string());
            store.create_report_run(revision).await.unwrap();

            // Expected counts computed from the fixture: the distinct readable union of
            // both runs' recorded ids, and the distinct recorded ids including the pruned
            // one.
            let expected_readable: usize = {
                let mut ids: Vec<i64> = frames.clone();
                for id in &revision_ids {
                    if !ids.contains(id) {
                        ids.push(*id);
                    }
                }
                ids.retain(|id| frames.contains(id));
                ids.len()
            };
            let expected_recorded: usize = frames.len() + usize::from(pruned.is_some());

            let execution = execute_weekly(
                &store,
                WeeklyExecutionRequest {
                    start,
                    end,
                    timezone: "Etc/UTC",
                    config: cfg(),
                },
                || async {
                    Ok(Arc::new(FakeAnswer {
                        calls: Arc::new(AtomicUsize::new(0)),
                        big: false,
                    }) as Arc<dyn AnswerProvider>)
                },
                None,
                &AtomicBool::new(false),
            )
            .await
            .unwrap();
            // Both runs were consumed as inputs (per-run consumption stays intact).
            let mut consumed = execution.daily_run_ids.clone();
            consumed.sort();
            assert_eq!(
                consumed,
                vec!["daily-base".to_string(), "daily-rev".to_string()]
            );
            // Duplicate overlap does not inflate the recorded sampled count (it is a
            // distinct-frame count, the same unit as frames_summarized) ...
            assert_eq!(execution.output.frames_sampled, expected_readable as u32);
            assert_eq!(execution.output.frames_summarized, expected_readable as u32);
            // ... and truncation tracks recorded-but-unreadable evidence only.
            assert_eq!(
                execution.output.truncated,
                expected_readable < expected_recorded,
                "truncation must track unreadable recorded evidence, not base+revision duplicates"
            );
            if pruned.is_none() {
                assert!(
                    !execution.output.truncated,
                    "a fully read week with base+revision overlap is not truncated"
                );
            } else {
                assert!(
                    execution.output.truncated,
                    "a pruned recorded frame id must still mark the week truncated"
                );
            }
        }
    }

    #[tokio::test]
    async fn weekly_attributes_days_by_their_own_local_date() {
        let store = SqliteStore::open_in_memory().unwrap();
        let (start, end) = week_bounds();
        // One normal UTC daily owns 2026-10-14, so the week still has a consumable daily
        // and the execution completes.
        let owned = "2026-10-14";
        let frames = seed_day(&store, stamp(&format!("{owned}T01:00:00Z")), 2).await;
        store
            .create_report_run(weekly_run(
                &format!("daily-{owned}"),
                stamp(&format!("{owned}T00:00:00Z")),
                stamp("2026-10-15T00:00:00Z"),
                owned,
                frames,
                false,
                ReportOutcome::Ok,
            ))
            .await
            .unwrap();
        // A daily saved under another zone (a supported zone edit happened since) whose
        // persisted local date is 2026-10-13, while its window lies inside the UTC day
        // 2026-10-12 — re-computing from the window in the weekly zone would silently
        // relabel it to the neighbouring date.
        let mut foreign = weekly_run(
            "daily-tokyo-2026-10-13",
            stamp("2026-10-12T16:00:00Z"),
            stamp("2026-10-12T23:00:00Z"),
            "2026-10-13",
            Vec::new(),
            false,
            ReportOutcome::Ok,
        );
        foreign.timezone = "Asia/Tokyo".to_string();
        store.create_report_run(foreign.clone()).await.unwrap();
        // Fixture check, independent of the engine: the foreign window lies entirely inside
        // the weekly zone's 2026-10-12, so containment alone would credit the wrong date.
        assert!(foreign.window_start >= start && foreign.window_end <= start + DAY_MS);

        let execution = execute_weekly(
            &store,
            WeeklyExecutionRequest {
                start,
                end,
                timezone: "Etc/UTC",
                config: cfg(),
            },
            || async {
                Ok(Arc::new(FakeAnswer {
                    calls: Arc::new(AtomicUsize::new(0)),
                    big: false,
                }) as Arc<dyn AnswerProvider>)
            },
            None,
            &AtomicBool::new(false),
        )
        .await
        .unwrap();
        // Expected dates computed in the test: only the UTC daily owns its own date.
        let expected_missing: Vec<String> = week_dates()
            .into_iter()
            .filter(|date| date != owned)
            .collect();
        assert_eq!(execution.missing_local_dates, expected_missing);
        assert!(
            execution
                .missing_local_dates
                .contains(&"2026-10-12".to_string()),
            "the neighbouring date the foreign daily would be relabelled to must stay missing"
        );
        assert!(
            execution
                .missing_local_dates
                .contains(&"2026-10-13".to_string()),
            "the foreign daily's own persisted date is missing, not silently credited"
        );
        // The other-zone daily is not consumed: it is not this week's saved daily report.
        assert_eq!(execution.daily_run_ids, vec![format!("daily-{owned}")]);
    }

    /// The `Etc/UTC` local date for a day offset of [`week_bounds`] — test-side only.
    fn week_date_of(offset: usize) -> String {
        (chrono::NaiveDate::from_ymd_opt(2026, 10, 12).unwrap()
            + chrono::Duration::days(offset as i64))
        .to_string()
    }

    // ---- Insights-in-window context block (P8 reports seam, `03 §8b`/`§8e`, D12) ----

    /// Records every instruction it is handed, so a test can pin the exact framing the model
    /// received rather than the markdown a fake chose to echo.
    struct RecordingAnswer {
        instructions: Arc<std::sync::Mutex<Vec<String>>>,
    }

    #[async_trait]
    impl AnswerProvider for RecordingAnswer {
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
            instruction: &str,
            context: &[RetrievedChunk],
            _opts: AnswerOpts,
        ) -> Result<(String, Vec<i64>)> {
            self.instructions
                .lock()
                .expect("instruction log")
                .push(instruction.to_string());
            let cited: Vec<i64> = context.iter().map(|c| c.frame_id).collect();
            Ok((format!("[{} frames]", context.len()), cited))
        }
    }

    /// One `recurrence` insight in `[window_start, window_end)` inserting `entity_name` as the
    /// entity's canonical name, so a test can tell which rows a read returned.
    fn recurrence_insight_at(window_start: i64, window_end: i64, entity_name: &str) -> NewInsight {
        NewInsight {
            window_start,
            window_end,
            payload: InsightPayload::Recurrence(RecurrencePayload {
                entity_id: 3,
                entity_kind: "repo".to_string(),
                entity_name: entity_name.to_string(),
                first_session_id: 5,
                first_seen_at: window_start + 100_000,
                second_session_id: 9,
                second_seen_at: window_start + 70_000_000,
                gap_ms: 69_999_900_000,
                occurrence_count: 4,
            }),
            generator: InsightGenerator::Heuristic,
            evidence: vec![
                InsightEvidence {
                    ordinal: 0,
                    kind: EvidenceKind::Entity,
                    ref_id: 3,
                },
                InsightEvidence {
                    ordinal: 1,
                    kind: EvidenceKind::Session,
                    ref_id: 5,
                },
                InsightEvidence {
                    ordinal: 2,
                    kind: EvidenceKind::Session,
                    ref_id: 9,
                },
            ],
        }
    }

    /// [`recurrence_insight_at`] pointing at sessions that exist.
    ///
    /// The read computes staleness from surviving evidence (`03 §7j.2`), so a fixture that
    /// invents reference ids cannot render at all. The payload's entity is display-only here
    /// (the renderer prints `entity_name`, never the id), and the evidence names the two
    /// sessions the payload is actually about.
    fn recurrence_insight_citing(
        window_start: i64,
        window_end: i64,
        entity_name: &str,
        sessions: (i64, i64),
    ) -> NewInsight {
        let mut insight = recurrence_insight_at(window_start, window_end, entity_name);
        let InsightPayload::Recurrence(payload) = &mut insight.payload else {
            unreachable!("the fixture is a recurrence payload");
        };
        payload.first_session_id = sessions.0;
        payload.second_session_id = sessions.1;
        insight.evidence = vec![
            InsightEvidence {
                ordinal: 0,
                kind: EvidenceKind::Session,
                ref_id: sessions.0,
            },
            InsightEvidence {
                ordinal: 1,
                kind: EvidenceKind::Session,
                ref_id: sessions.1,
            },
        ];
        insight
    }

    /// The persisted read shape of [`recurrence_insight_at`] (store-assigned id and
    /// `generated_at`, never-stale) so the renderer can be tested without a database. Every
    /// assertion derives its expectation from this value's own fields.
    fn recurrence_insight() -> Insight {
        let stored = recurrence_insight_at(1_760_000_000_000, 1_760_086_400_000, "owner/project");
        Insight {
            id: 11,
            kind: InsightKind::Recurrence,
            window_start: stored.window_start,
            window_end: stored.window_end,
            payload: stored.payload,
            generator: stored.generator,
            generated_at: 1_760_090_000_000,
            stale: false,
            evidence: stored.evidence,
        }
    }

    #[test]
    fn insights_context_renders_every_evidence_ref() {
        let insight = recurrence_insight();
        let block = insights_context(std::slice::from_ref(&insight));

        // Kind label plus both window bounds head the line.
        assert!(
            block.contains(&format!(
                "- {} [{} inclusive",
                insight.kind.as_str(),
                context_timestamp(insight.window_start)
            )),
            "kind label and window start must be rendered: {block}"
        );
        assert!(
            block.contains(&format!(
                "{} exclusive)",
                context_timestamp(insight.window_end)
            )),
            "window end must be rendered: {block}"
        );

        // Every evidence entry, as its own kind token plus its ref id.
        for entry in &insight.evidence {
            assert!(
                block.contains(&format!("{}#{}", entry.kind.as_str(), entry.ref_id)),
                "evidence {entry:?} must be rendered: {block}"
            );
        }

        // The payload's own typed figures.
        let InsightPayload::Recurrence(payload) = &insight.payload else {
            panic!("fixture is a recurrence payload");
        };
        let figures = [
            format!(
                "entity#{} ({}) {}",
                payload.entity_id,
                context_text(&payload.entity_kind),
                quoted(&payload.entity_name)
            ),
            format!(
                "first_session {} at {}",
                payload.first_session_id,
                context_timestamp(payload.first_seen_at)
            ),
            format!(
                "second_session {} at {}",
                payload.second_session_id,
                context_timestamp(payload.second_seen_at)
            ),
            format!("gap_ms {}", payload.gap_ms),
            format!("occurrence_count {}", payload.occurrence_count),
        ];
        // Report how many figures are missing, never which: the message would otherwise print
        // session and entity ids (`07:447` — counts and kinds only, not identities).
        let missing = figures
            .iter()
            .filter(|figure| !block.contains(*figure))
            .count();
        assert_eq!(missing, 0, "figures missing from the rendered block");

        // One header line and exactly one line per insight — nothing else is added.
        let rendered = std::slice::from_ref(&insight);
        assert_eq!(block.lines().count(), 1 + rendered.len());

        // Deterministic: the same slice always renders the same text.
        assert_eq!(insights_context(std::slice::from_ref(&insight)), block);

        // Appended after a blank line when there is a block.
        let base = final_instruction(
            ReportRange::Daily,
            None,
            insight.window_start,
            insight.window_end,
        );
        assert_eq!(
            instruction_with_insights(base.clone(), &block),
            format!("{base}\n\n{block}")
        );
    }

    #[test]
    fn insights_context_writes_only_citable_ids_plainly() {
        // The block tells the model to cite frame and session ids, so those may appear as bare
        // numbers. Thread, entity and mark ids must not, or a model echoing `thread 3` as a
        // scene number yields a citation the validator accepts against an unrelated frame.
        let template = recurrence_insight();
        let thread_id = 7;
        let entity_id = 11;
        let mark_id = 13;

        let mut thread_activity = template.clone();
        thread_activity.kind = InsightKind::ThreadActivity;
        thread_activity.payload = InsightPayload::ThreadActivity(ThreadActivityPayload {
            thread_id,
            title: "Schema work".to_string(),
            session_count: 2,
            active_ms: 1_000,
            first_touched_at: 1_760_000_000_000,
            last_touched_at: 1_760_000_060_000,
        });

        let mut open_loop = template.clone();
        open_loop.kind = InsightKind::OpenLoop;
        open_loop.payload = InsightPayload::OpenLoop(OpenLoopPayload {
            source: OpenLoopSource::UnresolvedMark,
            mark_id: Some(mark_id),
            frame_id: Some(42),
            note: None,
            opened_at: 1_760_000_000_000,
            idle_ms: 1_000,
            thread_id: None,
            title: None,
        });

        let mut recurrence = template.clone();
        recurrence.kind = InsightKind::Recurrence;
        recurrence.payload = InsightPayload::Recurrence(RecurrencePayload {
            entity_id,
            entity_kind: "repo".to_string(),
            entity_name: "acme/widgets".to_string(),
            first_session_id: 3,
            first_seen_at: 1_760_000_000_000,
            second_session_id: 4,
            second_seen_at: 1_760_600_000_000,
            gap_ms: 600_000,
            occurrence_count: 2,
        });

        let mut neighbour = template.clone();
        neighbour.kind = InsightKind::SemanticNeighbour;
        neighbour.payload = InsightPayload::SemanticNeighbour(SemanticNeighbourPayload {
            session_id: 5,
            session_title: None,
            session_started_at: 1_760_000_000_000,
            neighbours: vec![SessionNeighbour {
                session_id: 6,
                title: None,
                started_at: 1_759_000_000_000,
                similarity: 0.9,
            }],
        });

        let mut resumption = template;
        resumption.kind = InsightKind::Resumption;
        resumption.payload = InsightPayload::Resumption(ResumptionPayload {
            thread_id,
            title: "Schema work".to_string(),
            previous_session_id: 3,
            previous_ended_at: 1_760_000_000_000,
            resumed_session_id: 4,
            resumed_at: 1_760_600_000_000,
            gap_ms: 600_000,
            last_doing: None,
        });

        let all = [
            thread_activity,
            open_loop,
            recurrence,
            neighbour,
            resumption,
        ];
        let block = insights_context(&all);
        assert!(!block.is_empty());

        // One line per kind — every variant renders.
        assert_eq!(block.lines().count(), 1 + all.len());

        for bare in ["thread ", "entity ", "mark "] {
            assert!(
                !block.contains(bare),
                "{bare:?} must never be followed by a bare id: {block}"
            );
        }
        for hashed in ["thread#", "entity#", "mark#"] {
            assert!(
                block.contains(hashed),
                "{hashed:?} must carry the ids the block mentions: {block}"
            );
        }

        // The citable ids the instruction names stay plain, and the ids that appear are the
        // payload's own.
        assert!(block.contains("frame 42"), "{block}");
        assert!(block.contains("session 5"), "{block}");
        assert!(block.contains(&format!("thread#{thread_id}")), "{block}");
        assert!(block.contains(&format!("entity#{entity_id}")), "{block}");
        assert!(block.contains(&format!("mark#{mark_id}")), "{block}");
    }

    /// A window with many insights must not hand the report an unbounded instruction: the
    /// read is capped at a thousand rows, but rows are not tokens, and `build_summary_messages`
    /// charges the instruction against the same window it packs grounding into. Past the budget
    /// the block stops listing and says how much it left out, newest first.
    #[test]
    fn insights_context_is_bounded_by_its_token_budget() {
        let many: Vec<Insight> = (0..INSIGHTS_CONTEXT_LIMIT)
            .map(|index| Insight {
                id: i64::from(index),
                ..recurrence_insight()
            })
            .collect();

        let block = insights_context(&many);
        assert!(!block.is_empty(), "a populated window renders a block");
        assert!(
            est_tokens(&block) <= INSIGHTS_CONTEXT_TOKEN_BUDGET + 200,
            "the block must stay near its budget, got {} tokens",
            est_tokens(&block)
        );
        assert!(
            block.contains("omitted to fit the report budget"),
            "truncation is stated, never silent: {block}\n"
        );
        assert!(
            block.lines().count() < many.len(),
            "the whole list must not have been rendered"
        );

        // An unpopulated list still yields nothing at all, so the budget can never invent a
        // block where the seam used to append nothing.
        assert_eq!(insights_context(&[]), "");
    }

    /// A stale row is flagged, never served as truth (`07` C10): the prompt block omits it, and
    /// a window whose only rows are stale gets no block at all — the same byte-identical prompt
    /// a window with no insights gets.
    #[test]
    fn insights_context_skips_stale_rows() {
        let live = recurrence_insight();
        let stale = Insight {
            stale: true,
            ..recurrence_insight()
        };

        let mixed = insights_context(&[stale.clone(), live.clone()]);
        assert!(
            !mixed.is_empty(),
            "a live row still renders beside a stale one"
        );
        assert_eq!(
            mixed,
            insights_context(std::slice::from_ref(&live)),
            "the stale row contributes nothing — the block is exactly the live one"
        );

        assert_eq!(
            insights_context(std::slice::from_ref(&stale)),
            "",
            "a window whose only insight is stale renders no block"
        );
    }

    #[tokio::test]
    async fn insights_context_is_empty_for_no_insights() {
        // An empty slice renders nothing at all — not even the header — and an empty block
        // never changes an instruction.
        assert_eq!(insights_context(&[]), "");
        let base = final_instruction(ReportRange::Daily, None, 0, DAY_MS);
        assert_eq!(instruction_with_insights(base.clone(), ""), base);

        // The prompt a zero-insight window assembles is byte-identical to the instruction
        // this seam predates: compared against the live assembly function, never a re-typed
        // prompt. Both the desktop `Daily` and the durable `MemoryDaily` framings cover the
        // two branches `final_instruction` has.
        let store = SqliteStore::open_in_memory().unwrap();
        seed_day(&store, 0, 5).await;
        let instructions = Arc::new(std::sync::Mutex::new(Vec::new()));
        let answer = RecordingAnswer {
            instructions: instructions.clone(),
        };
        for range in [ReportRange::Daily, ReportRange::MemoryDaily] {
            instructions.lock().expect("instruction log").clear();
            let output = generate_report(
                &store,
                &answer,
                range,
                0,
                DAY_MS,
                None,
                None,
                cfg(),
                None,
                &AtomicBool::new(false),
            )
            .await
            .unwrap();
            assert!(output.passes > 0, "the seeded window must reach the model");
            let seen = instructions.lock().expect("instruction log").clone();
            assert_eq!(seen.len(), 1, "five frames collapse to one final pass");
            assert_eq!(
                seen[0],
                final_instruction(range, None, 0, DAY_MS),
                "zero insights must leave the framing byte-identical"
            );
            // Length, not text: the instruction carries frame ids, and a panic message is a log
            // sink (`07:447`).
            assert!(
                !seen[0].contains("Insights recorded for this window"),
                "no block may be assembled with no insights (prompt is {} chars)",
                seen[0].len()
            );
        }

        // The weekly synthesis is pinned the same way: a week whose saved dailies carry no
        // renderable insight is framed exactly as the framing + consumed manifest this seam
        // predates.
        let (week_start, week_end) = week_bounds();
        let dates = week_dates();
        let week_store = SqliteStore::open_in_memory().unwrap();
        let runs: Vec<ReportRun> = (0..2)
            .map(|offset| {
                let day_start = week_start + offset as i64 * DAY_MS;
                weekly_run(
                    &format!("daily-{}", dates[offset]),
                    day_start,
                    day_start + DAY_MS,
                    &dates[offset],
                    Vec::new(),
                    false,
                    ReportOutcome::Ok,
                )
            })
            .collect();
        for run in &runs {
            week_store.create_report_run(run.clone()).await.unwrap();
        }
        instructions.lock().expect("instruction log").clear();
        let week_output = generate_weekly_synthesis(
            &week_store,
            &answer,
            &runs,
            week_start,
            week_end,
            "Etc/UTC",
            cfg(),
            None,
            &AtomicBool::new(false),
        )
        .await
        .unwrap();
        assert!(week_output.passes > 0, "the week must reach the model");
        let weekly = instructions.lock().expect("instruction log").clone();
        assert_eq!(weekly.len(), 1, "two saved-prose days need one final pass");
        let labels: Vec<String> = runs
            .iter()
            .map(|run| {
                let sessions: Vec<i64> = run
                    .result
                    .as_ref()
                    .map(|result| result.session_ids.clone())
                    .unwrap_or_default();
                weekly_day_label(&run.local_date, &run.run_id, &sessions)
            })
            .collect();
        let week_label = crate::memory_schedule::week_label("Etc/UTC", week_start).unwrap();
        assert_eq!(
            weekly[0],
            format!(
                "{}\n\n{}",
                weekly_final_instruction(&week_label, week_start, week_end),
                weekly_manifest(&labels)
            ),
            "zero insights must leave the weekly framing byte-identical"
        );
        assert!(!weekly[0].contains("Insights recorded for this window"));
    }

    #[tokio::test]
    async fn report_insights_context_appends_the_window_block() {
        let store = SqliteStore::open_in_memory().unwrap();
        seed_day(&store, 0, 5).await;
        // Two persisted insights: one overlaps the reported window, one lies wholly outside
        // it, so the read's window predicate is measurable from the prompt alone.
        // The cited sessions are real: a row whose evidence has gone reads as stale and would
        // never reach the prompt, which is a different test's subject.
        let first = store
            .insert_session(NewSession {
                started_at: 100,
                ended_at: Some(200),
                kind: SessionKind::Ai,
                tool: Some("codex".to_string()),
                host: Some(SessionHost::Desktop),
                context_key: "ai:codex".to_string(),
                confidence: 0.9,
                frozen: false,
            })
            .await
            .unwrap();
        let second = store
            .insert_session(NewSession {
                started_at: 70_000_000,
                ended_at: Some(70_000_100),
                kind: SessionKind::Ai,
                tool: Some("codex".to_string()),
                host: Some(SessionHost::Desktop),
                context_key: "ai:codex".to_string(),
                confidence: 0.9,
                frozen: false,
            })
            .await
            .unwrap();
        let inside = recurrence_insight_citing(0, DAY_MS, "inside-the-window", (first, second));
        let outside = recurrence_insight_citing(
            2 * DAY_MS,
            3 * DAY_MS,
            "outside-the-window",
            (first, second),
        );
        store.insert_insight(inside).await.unwrap();
        store.insert_insight(outside).await.unwrap();

        let instructions = Arc::new(std::sync::Mutex::new(Vec::new()));
        let answer = RecordingAnswer {
            instructions: instructions.clone(),
        };
        let output = generate_report(
            &store,
            &answer,
            ReportRange::Daily,
            0,
            DAY_MS,
            None,
            None,
            cfg(),
            None,
            &AtomicBool::new(false),
        )
        .await
        .unwrap();
        assert!(output.passes > 0, "the seeded window must reach the model");
        let seen = instructions.lock().expect("instruction log").clone();
        assert_eq!(seen.len(), 1, "five frames collapse to one final pass");

        // The pre-change framing survives verbatim as the prefix, and the block follows it
        // after a blank line — the exact text the renderer produces from what the store read
        // back for this window.
        let base = final_instruction(ReportRange::Daily, None, 0, DAY_MS);
        // Report sizes, not the prompt: it renders session ids (`07:447`).
        assert!(
            seen[0].starts_with(&base),
            "the daily framing must stay the prefix (prompt {} chars, framing {} chars)",
            seen[0].len(),
            base.len()
        );
        let read_back = store
            .list_insights(InsightFilter {
                from_ms: Some(0),
                to_ms: Some(DAY_MS),
                kind: None,
                limit: INSIGHTS_CONTEXT_LIMIT,
            })
            .await
            .unwrap();
        assert_eq!(read_back.len(), 1, "only the in-window insight is read");
        let block = insights_context(&read_back);
        assert!(!block.is_empty(), "a renderable insight yields a block");
        assert_eq!(
            seen[0],
            instruction_with_insights(base, &block),
            "the assembled prompt must be the framing plus what the store's rows render"
        );

        // The rendered block names the in-window insight's figures and evidence only.
        let InsightPayload::Recurrence(payload) = &read_back[0].payload else {
            panic!("fixture is a recurrence payload");
        };
        let needles = [
            payload.entity_name.clone(),
            format!("gap_ms {}", payload.gap_ms),
            format!("session {}", payload.first_session_id),
            format!("session {}", payload.second_session_id),
        ];
        // Count, never echo: the assertions below are about a prompt that carries session ids
        // (`07:447` — counts and kinds only).
        let absent = needles
            .iter()
            .filter(|needle| !seen[0].contains(*needle))
            .count();
        assert_eq!(
            absent, 0,
            "payload figures absent from the assembled prompt"
        );
        assert!(
            !seen[0].contains("outside-the-window"),
            "an insight outside the reported window must not be rendered"
        );
    }

    #[test]
    fn report_insights_context_drops_an_unrenderable_payload() {
        let renderable = recurrence_insight();
        assert!(!insights_context(std::slice::from_ref(&renderable)).is_empty());

        // A `semantic_neighbour` payload with no neighbours contradicts its own contract
        // (never empty): there is nothing to render, and a guessed line is a fabrication.
        let mut empty_neighbours = recurrence_insight();
        empty_neighbours.kind = InsightKind::SemanticNeighbour;
        empty_neighbours.payload = InsightPayload::SemanticNeighbour(SemanticNeighbourPayload {
            session_id: 5,
            session_title: Some("Design docs".to_string()),
            session_started_at: 1_760_000_100_000,
            neighbours: Vec::new(),
        });
        empty_neighbours.evidence = vec![InsightEvidence {
            ordinal: 0,
            kind: EvidenceKind::Session,
            ref_id: 5,
        }];

        // A row whose payload states a different kind than its own column cannot be trusted.
        let mut mismatched = renderable.clone();
        mismatched.kind = InsightKind::ThreadActivity;

        // A row without evidence must never be presented as evidenced.
        let mut unevidenced = renderable.clone();
        unevidenced.evidence.clear();

        // An `open_loop` that omits the id its own source variant requires.
        let mut missing_mark = recurrence_insight();
        missing_mark.kind = InsightKind::OpenLoop;
        missing_mark.payload = InsightPayload::OpenLoop(OpenLoopPayload {
            source: OpenLoopSource::UnresolvedMark,
            mark_id: None,
            frame_id: Some(88),
            note: Some("follow up".to_string()),
            thread_id: None,
            title: None,
            opened_at: 1_760_000_000_000,
            idle_ms: 3_600_000,
        });
        missing_mark.evidence = vec![InsightEvidence {
            ordinal: 0,
            kind: EvidenceKind::Frame,
            ref_id: 88,
        }];

        for unrenderable in [empty_neighbours, mismatched, unevidenced, missing_mark] {
            assert!(
                insight_line(&unrenderable).is_none(),
                "no line may be invented for {unrenderable:?}"
            );
            assert_eq!(
                insights_context(std::slice::from_ref(&unrenderable)),
                "",
                "an unrenderable payload drops the whole block"
            );
            // A partly-rendered block would still be a guess: one bad row drops it all.
            assert_eq!(
                insights_context(&[renderable.clone(), unrenderable]),
                "",
                "a mixed slice must not keep the renderable half"
            );
        }
    }

    // ---- A160 (`03 §8b`/`§8c`): sampling is not loss; blank passes; bounded passes ----

    /// One recorded report pass: its stage (by system prompt), instruction and packed texts.
    #[derive(Clone, Debug)]
    struct PassRecord {
        stage: &'static str,
        context: Vec<String>,
    }

    fn stage_of(system: &str) -> &'static str {
        if system == MAP_SYSTEM_PROMPT {
            "map"
        } else if system == REDUCE_SYSTEM_PROMPT {
            "reduce"
        } else {
            "final"
        }
    }

    /// Which `(call_index, stage)` passes a [`ScriptedAnswer`] answers blank.
    type BlankScript = Box<dyn Fn(usize, &str) -> bool + Send + Sync>;

    /// A scripted report provider: `blank(call_index, stage)` decides which passes return
    /// blank text; every other pass answers with `reply` (or a short tag) and cites every
    /// chunk it was given. `ctx` is the reported answer context, and every pass asserts the
    /// planned content fits the shared [`report_pass_reserve`] exactly as the packer would.
    struct ScriptedAnswer {
        log: Arc<std::sync::Mutex<Vec<PassRecord>>>,
        blank: BlankScript,
        reply: Option<String>,
        ctx: Option<u32>,
        strict: bool,
    }

    impl ScriptedAnswer {
        fn new(blank: impl Fn(usize, &str) -> bool + Send + Sync + 'static) -> Self {
            Self {
                log: Arc::new(std::sync::Mutex::new(Vec::new())),
                blank: Box::new(blank),
                reply: None,
                ctx: None,
                strict: true,
            }
        }
        fn stages(&self) -> Vec<&'static str> {
            self.log.lock().unwrap().iter().map(|r| r.stage).collect()
        }
        fn records(&self) -> Vec<PassRecord> {
            self.log.lock().unwrap().clone()
        }
    }

    #[async_trait]
    impl AnswerProvider for ScriptedAnswer {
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
            let ctx = self.ctx.unwrap_or(REPORT_CTX_TOKENS as u32);
            let reply = effective_reply_budget(pass.max_tokens, ctx);
            let budget =
                (ctx as usize).saturating_sub(report_pass_reserve(system, instruction, reply));
            // Emulate the packer: keep the prefix that fits (a lone oversized chunk is
            // still sent), and in strict mode require that nothing planned was dropped.
            let mut kept = 0usize;
            let mut spent = 0usize;
            for chunk in context {
                let cost = chunk.prompt_cost();
                if kept > 0 && spent + cost > budget {
                    break;
                }
                kept += 1;
                spent += cost;
            }
            if self.strict {
                assert_eq!(
                    kept,
                    context.len(),
                    "planned {} content tokens into a {} pass with a {budget}-token budget",
                    chunks_cost(context.iter()),
                    stage_of(system)
                );
            }
            let context = &context[..kept];
            let stage = stage_of(system);
            let index = {
                let mut log = self.log.lock().unwrap();
                log.push(PassRecord {
                    stage,
                    context: context.iter().map(|c| c.text.clone()).collect(),
                });
                log.len() - 1
            };
            if (self.blank)(index, stage) {
                return Ok(("  \n".to_string(), Vec::new()));
            }
            let cited: Vec<i64> = context.iter().map(|c| c.frame_id).collect();
            let text = self
                .reply
                .clone()
                .unwrap_or_else(|| format!("[{} items]", context.len()));
            Ok((text, cited))
        }
        fn answer_context_budget(&self) -> Option<u32> {
            self.ctx
        }
    }

    fn cfg_with(daily_top_k: u32, map_reduce_min_frames: u32) -> ReportConfig {
        ReportConfig {
            daily_top_k,
            map_reduce_min_frames,
            ..cfg()
        }
    }

    async fn daily(
        store: &SqliteStore,
        answer: &dyn AnswerProvider,
        start: i64,
        end: i64,
        config: ReportConfig,
    ) -> Result<ReportOutput> {
        generate_report(
            store,
            answer,
            ReportRange::Custom,
            start,
            end,
            None,
            None,
            config,
            None,
            &AtomicBool::new(false),
        )
        .await
    }

    #[test]
    fn plan_depth_single_period_ignores_weekly_cap() {
        // One local day with ~2,000 frames and a 398 target: the 200 weekly cap no longer
        // bounds a single-period window (decision C(a)).
        assert_eq!(plan_depth(&[2_000], 398, 200), vec![398]);
        // Still capped at the period's own frame count.
        assert_eq!(plan_depth(&[150], 398, 200), vec![150]);
    }

    #[test]
    fn multi_period_still_capped_by_weekly_top_k() {
        assert_eq!(plan_depth(&[2_000, 2_000], 398, 200), vec![100, 100]);
        let week = plan_depth(&[2_000; 7], 40, 200);
        assert_eq!(week.iter().sum::<u32>(), 7 * (200 / 7));
    }

    #[test]
    fn thinning_keeps_the_floor_and_spreads_evenly() {
        let chunks: Vec<RetrievedChunk> = (0..10)
            .map(|i| RetrievedChunk {
                frame_id: i,
                text: format!("frame {i}"),
                score: 0.0,
                captured_at: i,
                session: None,
                label: traits::ChunkLabel::Frame,
            })
            .collect();
        let kept: Vec<i64> = thin_evenly(&chunks, 4).iter().map(|c| c.frame_id).collect();
        assert_eq!(kept, vec![0, 3, 6, 9]);
        let groups = vec![Group {
            label: "day 1".into(),
            chunks: chunks.clone(),
        }];
        // A plan that never fits returns the floor sample, never fewer frames.
        let floor = thin_to_pass_budget(groups, |_| MAX_REPORT_PASSES + 1);
        assert_eq!(floor[0].chunks.len(), MIN_FRAMES_PER_PERIOD as usize);
    }

    #[tokio::test]
    async fn sample_thinned_to_pass_budget_is_not_truncated() {
        let store = SqliteStore::open_in_memory().unwrap();
        // ~2,000 tokens per frame: three frames per map pass, so 600 frames would plan ~200
        // map passes — far past the 64-pass ceiling before any model call.
        let text = "dense screen text ".repeat(220);
        seed_day_text(&store, 0, 600, &text).await;
        let answer = ScriptedAnswer::new(|_, _| false);
        let output = daily(&store, &answer, 0, DAY_MS, cfg_with(1_000, 20))
            .await
            .unwrap();
        assert!(output.frames_sampled < 600, "the sample was thinned");
        assert!(output.frames_sampled >= MIN_FRAMES_PER_PERIOD);
        assert!(
            output.passes <= MAX_REPORT_PASSES,
            "{} passes",
            output.passes
        );
        assert_eq!(output.frames_summarized, output.frames_sampled);
        assert!(!output.pass_ceiling_reached);
        assert!(!output.truncated, "thinning is sampling, not truncation");
    }

    #[tokio::test]
    async fn coverage_sampling_alone_is_ok() {
        let store = SqliteStore::open_in_memory().unwrap();
        seed_day(&store, 0, 2_000).await;
        let answer = ScriptedAnswer::new(|_, _| false);
        let output = daily(&store, &answer, 0, DAY_MS, cfg()).await.unwrap();
        assert_eq!(output.frames_sampled, cfg().daily_top_k);
        assert_eq!(output.frames_summarized, output.frames_sampled);
        assert!(
            !output.truncated,
            "a 40-of-2,000 sample fully summarized is OK, not PARTIAL"
        );
        assert_eq!(output.frames_unsummarized, 0);
    }

    #[tokio::test]
    async fn unsummarized_sampled_frames_are_partial() {
        let store = SqliteStore::open_in_memory().unwrap();
        seed_day(&store, 0, 5).await;
        let answer = FirstFrameOnly(FakeAnswer {
            calls: Arc::new(AtomicUsize::new(0)),
            big: false,
        });
        let output = daily(&store, &answer, 0, DAY_MS, cfg()).await.unwrap();
        assert_eq!(output.frames_sampled, 5);
        assert_eq!(output.frames_summarized, 1);
        assert_eq!(output.frames_unsummarized, 4);
        assert!(output.truncated);
    }

    #[tokio::test]
    async fn blank_map_pass_retried_once_then_partial() {
        let store = SqliteStore::open_in_memory().unwrap();
        let day_one = seed_day(&store, 0, 4).await;
        let day_two = seed_day(&store, DAY_MS, 4).await;
        // Day 1's map pass and its retry are blank; everything else answers.
        let answer = ScriptedAnswer::new(|index, stage| stage == "map" && index < 2);
        let output = daily(&store, &answer, 0, 2 * DAY_MS, cfg_with(40, 0))
            .await
            .unwrap();
        assert_eq!(answer.stages(), vec!["map", "map", "map", "final"]);
        assert_eq!(output.passes, 4, "the retry counts in passes");
        assert_eq!(output.pass_retries, 1);
        assert_eq!(output.blank_passes, 1);
        assert_eq!(output.frames_unsummarized, day_one.len() as u32);
        assert_eq!(output.frame_ids, day_two);
        assert!(output.truncated);
    }

    #[tokio::test]
    async fn blank_map_pass_recovered_by_its_retry_is_ok() {
        let store = SqliteStore::open_in_memory().unwrap();
        seed_day(&store, 0, 4).await;
        seed_day(&store, DAY_MS, 4).await;
        let answer = ScriptedAnswer::new(|index, _| index == 0);
        let output = daily(&store, &answer, 0, 2 * DAY_MS, cfg_with(40, 0))
            .await
            .unwrap();
        assert_eq!(output.pass_retries, 1);
        assert_eq!(output.blank_passes, 0);
        assert_eq!(output.frames_summarized, 8);
        assert!(!output.truncated);
    }

    #[tokio::test]
    async fn blank_reduce_never_yields_empty_node() {
        let store = SqliteStore::open_in_memory().unwrap();
        for day in 0..7 {
            seed_day(&store, day * DAY_MS, 3).await;
        }
        // ~2.1k-token map summaries force a reduce level; every reduce pass is blank.
        let mut answer = ScriptedAnswer::new(|_, stage| stage == "reduce");
        answer.reply = Some("lorem ".repeat(700));
        answer.strict = false;
        let output = daily(&store, &answer, 0, 7 * DAY_MS, cfg_with(40, 0))
            .await
            .unwrap();
        let records = answer.records();
        assert!(records.iter().any(|r| r.stage == "reduce"));
        for record in records.iter().filter(|r| r.stage != "map") {
            assert!(
                record.context.iter().all(|text| !text.trim().is_empty()),
                "a {} pass was handed an empty node",
                record.stage
            );
        }
        assert!(output.blank_passes >= 1);
        assert!(output.truncated);
        assert!(output.frames_unsummarized > 0);
    }

    #[tokio::test]
    async fn blank_reduce_carries_children_that_fit_forward() {
        let store = SqliteStore::open_in_memory().unwrap();
        for day in 0..7 {
            seed_day(&store, day * DAY_MS, 3).await;
        }
        // Map summaries of ~1,100 tokens: seven do not fit the final pass, but six do, so a
        // blank reduce carries its six children forward; the final reads what fits.
        let mut answer = ScriptedAnswer::new(|_, stage| stage == "reduce");
        answer.reply = Some("lorem ".repeat(370));
        answer.strict = false;
        let output = daily(&store, &answer, 0, 7 * DAY_MS, cfg_with(40, 0))
            .await
            .unwrap();
        let finals: Vec<PassRecord> = answer
            .records()
            .into_iter()
            .filter(|r| r.stage == "final")
            .collect();
        assert_eq!(finals.len(), 1);
        assert!(output.blank_passes >= 1, "the reduce stayed blank");
        assert!(
            output.frames_summarized >= 6 * 3,
            "the carried children were read by the final pass"
        );
        assert!(output.truncated, "a blank pass is a named loss");
    }

    #[tokio::test]
    async fn blank_final_after_retry_is_generation_failed() {
        let store = SqliteStore::open_in_memory().unwrap();
        seed_day(&store, 0, 5).await;
        let answer = ScriptedAnswer::new(|_, stage| stage == "final");
        let error = daily(&store, &answer, 0, DAY_MS, cfg()).await.unwrap_err();
        assert!(is_blank_final_pass(&error));
        assert_eq!(answer.stages(), vec!["final", "final"], "retried once");
        let service = crate::report_service::execute(
            &store,
            crate::report_service::ReportExecutionRequest {
                range: ReportRange::MemoryDaily,
                start: 0,
                end: DAY_MS,
                prompt: None,
                timezone: None,
                config: cfg(),
            },
            || async {
                Ok(Arc::new(ScriptedAnswer::new(|_, stage| stage == "final"))
                    as Arc<dyn AnswerProvider>)
            },
            None,
            &AtomicBool::new(false),
        )
        .await;
        let Err(error) = service else {
            panic!("a final pass still blank must fail");
        };
        assert_eq!(error.code, "GENERATION_FAILED");
        assert!(error.message.contains("no usable text"));
    }

    #[tokio::test]
    async fn pass_ceiling_is_partial() {
        let store = SqliteStore::open_in_memory().unwrap();
        // 31 periods at the 3-frame floor with one-frame-per-pass text: 93 map passes even
        // after thinning, so the run reaches the ceiling and says so.
        let text = "oversized frame text ".repeat(900);
        for day in 0..31 {
            seed_day_text(&store, day * DAY_MS, 3, &text).await;
        }
        let answer = ScriptedAnswer::new(|_, _| false);
        let output = daily(&store, &answer, 0, 31 * DAY_MS, cfg_with(3, 0))
            .await
            .unwrap();
        assert!(output.pass_ceiling_reached);
        assert!(output.truncated);
        assert!(output.frames_unsummarized > 0);
        assert!(output.passes <= MAX_REPORT_PASSES + 1, "{}", output.passes);
    }

    #[tokio::test]
    async fn planner_batches_fit_inference_packer() {
        let store = SqliteStore::open_in_memory().unwrap();
        // Uneven frame sizes and a lowered context: every batch the planner builds must fit
        // the shared reserve with its real instruction (ScriptedAnswer asserts per pass).
        for (day, words) in [(0i64, 37usize), (1, 211), (2, 90)] {
            let text = "word ".repeat(words);
            seed_day_text(&store, day * DAY_MS, 60, &text).await;
        }
        let mut answer = ScriptedAnswer::new(|_, _| false);
        answer.ctx = Some(4_096);
        let output = daily(&store, &answer, 0, 3 * DAY_MS, cfg_with(60, 0))
            .await
            .unwrap();
        assert!(
            answer.stages().iter().filter(|s| **s == "map").count() > 3,
            "dense days split into several map passes"
        );
        assert_eq!(output.frames_summarized, output.frames_sampled);
        assert!(!output.truncated);
    }

    #[tokio::test]
    async fn relevance_path_truncation_unchanged() {
        let store = SqliteStore::open_in_memory().unwrap();
        seed_day_text(&store, 0, 6, "quarterly planning spreadsheet review").await;
        let run = |weekly_top_k: u32| {
            let store = &store;
            async move {
                let answer = ScriptedAnswer::new(|_, _| false);
                generate_report(
                    store,
                    &answer,
                    ReportRange::Custom,
                    0,
                    DAY_MS,
                    Some("quarterly planning"),
                    None,
                    ReportConfig {
                        weekly_top_k,
                        ..cfg()
                    },
                    None,
                    &AtomicBool::new(false),
                )
                .await
                .unwrap()
            }
        };
        let capped = run(3).await;
        assert_eq!(capped.frames_sampled, 3);
        assert!(capped.truncated, "the search cap hit stays truncation");
        let uncapped = run(50).await;
        assert_eq!(uncapped.frames_sampled, 6);
        assert!(!uncapped.truncated);
    }

    /// Seven OK dailies (each a sample of a much denser day) under the new rule.
    async fn ok_week(store: &SqliteStore, frames_per_day: usize) -> (i64, i64) {
        let (start, end) = week_bounds();
        for (offset, date) in week_dates().iter().enumerate() {
            let day_start = start + offset as i64 * DAY_MS;
            let frames = seed_day(store, day_start + 1_000, frames_per_day).await;
            store
                .create_report_run(weekly_run(
                    &format!("daily-{date}"),
                    day_start,
                    day_start + DAY_MS,
                    date,
                    frames,
                    false,
                    ReportOutcome::Ok,
                ))
                .await
                .unwrap();
        }
        (start, end)
    }

    async fn week(
        store: &SqliteStore,
        answer: Arc<dyn AnswerProvider>,
        start: i64,
        end: i64,
    ) -> Result<crate::report_service::WeeklyExecution, ReportError> {
        execute_weekly(
            store,
            WeeklyExecutionRequest {
                start,
                end,
                timezone: "Etc/UTC",
                config: cfg_with(40, 0),
            },
            move || {
                let answer = answer.clone();
                async move { Ok(answer) }
            },
            None,
            &AtomicBool::new(false),
        )
        .await
    }

    #[tokio::test]
    async fn weekly_over_ok_sampled_dailies_is_ok() {
        let store = SqliteStore::open_in_memory().unwrap();
        let (start, end) = ok_week(&store, 4).await;
        let answer: Arc<dyn AnswerProvider> = Arc::new(FakeAnswer {
            calls: Arc::new(AtomicUsize::new(0)),
            big: false,
        });
        let execution = week(&store, answer, start, end).await.unwrap();
        assert!(execution.missing_local_dates.is_empty());
        assert!(!execution.output.truncated);
        assert_eq!(
            execution.output.frames_summarized,
            execution.output.frames_sampled
        );
    }

    #[tokio::test]
    async fn legacy_partial_daily_still_marks_day_missing() {
        let store = SqliteStore::open_in_memory().unwrap();
        let (start, end) = week_bounds();
        let date = &week_dates()[0];
        let frames = seed_day(&store, start + 1_000, 3).await;
        // A daily saved PARTIAL under the old rule (sampling counted as loss) keeps its
        // stored outcome: the week still reports the day as missing complete coverage.
        store
            .create_report_run(weekly_run(
                "legacy-partial",
                start,
                start + DAY_MS,
                date,
                frames,
                true,
                ReportOutcome::Partial,
            ))
            .await
            .unwrap();
        let answer: Arc<dyn AnswerProvider> = Arc::new(FakeAnswer {
            calls: Arc::new(AtomicUsize::new(0)),
            big: false,
        });
        let execution = week(&store, answer, start, end).await.unwrap();
        assert!(execution.missing_local_dates.contains(date));
    }

    #[tokio::test]
    async fn weekly_blank_map_pass_retried_once_then_partial() {
        let store = SqliteStore::open_in_memory().unwrap();
        let (start, end) = ok_week(&store, 3).await;
        let mut scripted = ScriptedAnswer::new(|index, stage| stage == "map" && index < 2);
        scripted.reply = Some(format!(
            "The week's work is described by daily run daily-{}.",
            week_dates()[1]
        ));
        let scripted = Arc::new(scripted);
        let execution = week(&store, scripted.clone(), start, end).await.unwrap();
        let output = execution.output;
        assert_eq!(&scripted.stages()[..3], &["map", "map", "map"]);
        assert_eq!(output.pass_retries, 1);
        assert_eq!(output.blank_passes, 1);
        assert_eq!(output.frames_unsummarized, 3);
        assert!(output.truncated);
    }

    #[tokio::test]
    async fn weekly_blank_reduce_never_yields_empty_node() {
        let store = SqliteStore::open_in_memory().unwrap();
        let (start, end) = ok_week(&store, 3).await;
        let mut scripted = ScriptedAnswer::new(|_, stage| stage == "reduce");
        scripted.reply = Some("lorem ".repeat(700));
        scripted.strict = false;
        let scripted = Arc::new(scripted);
        let execution = week(&store, scripted.clone(), start, end).await;
        for record in scripted.records().iter().filter(|r| r.stage != "map") {
            assert!(record.context.iter().all(|text| !text.trim().is_empty()));
        }
        assert!(scripted.records().iter().any(|r| r.stage == "reduce"));
        // The weekly's citation gate may still refuse the synthesized prose; when it saves,
        // the blank reduce is a named loss.
        if let Ok(execution) = execution {
            assert!(execution.output.blank_passes >= 1);
            assert!(execution.output.truncated);
        }
    }

    #[tokio::test]
    async fn weekly_blank_final_after_retry_is_generation_failed() {
        let store = SqliteStore::open_in_memory().unwrap();
        let (start, end) = ok_week(&store, 3).await;
        let scripted = Arc::new(ScriptedAnswer::new(|_, stage| stage == "final"));
        let Err(error) = week(&store, scripted.clone(), start, end).await else {
            panic!("a final weekly pass still blank must fail");
        };
        assert_eq!(error.code, "GENERATION_FAILED");
        assert!(error.message.contains("no usable text"));
        let finals = scripted.stages().iter().filter(|s| **s == "final").count();
        assert_eq!(finals, 2, "the final pass is retried once");
    }

    #[tokio::test]
    async fn weekly_sample_thinned_to_pass_budget_is_not_truncated() {
        let store = SqliteStore::open_in_memory().unwrap();
        let (start, end) = week_bounds();
        let text = "dense screen text ".repeat(220);
        let mut runs = Vec::new();
        for (offset, date) in week_dates().iter().enumerate() {
            let day_start = start + offset as i64 * DAY_MS;
            let frames = seed_day_text(&store, day_start + 1_000, 40, &text).await;
            runs.push(weekly_run(
                &format!("daily-{date}"),
                day_start,
                day_start + DAY_MS,
                date,
                frames,
                false,
                ReportOutcome::Ok,
            ));
        }
        let output = generate_weekly_synthesis(
            &store,
            &ScriptedAnswer::new(|_, _| false),
            &runs,
            start,
            end,
            "Etc/UTC",
            cfg_with(40, 0),
            None,
            &AtomicBool::new(false),
        )
        .await
        .unwrap();
        assert!(
            output.frames_sampled < 7 * 40,
            "the week's evidence was thinned"
        );
        assert!(output.passes <= MAX_REPORT_PASSES);
        assert_eq!(output.frames_unsummarized, 0);
        assert!(!output.truncated, "thinning is sampling, not truncation");
    }
}

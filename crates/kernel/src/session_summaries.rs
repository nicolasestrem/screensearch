//! Background session summaries (`03 §7e`, amended 2026-12, `06` #162): the
//! `session_summarize` job and its idle producer.
//!
//! D3 made title/summary generation lazy: a session got a summary only when its page was
//! opened. Three later contracts read summaries (graph normalization, session vectors and
//! with them Ask's session stage and `semantic_neighbour` insights), so a kernel producer now
//! fills them in for **frozen** sessions while the machine is idle. Unfrozen sessions are
//! summarized only on request, because their boundaries can still change. Session creation
//! still makes zero model calls, and the read-only API/MCP surface still never generates.
//!
//! One `llama-server` serves both the answer and the vision lane (`03 §6`), so summaries
//! never interleave with a vision drain. The producer's checks below only keep it quiet; the
//! worker pool's claim gate is the enforcement point (`worker_pool::claim_kinds`): a summary
//! is claimable only while no `vision_tag` is pending or running, a `vision_tag` is not
//! claimable while a summary runs, at most one summary runs at a time, and neither is
//! claimable during the A161 relief cooldown.
//!
//! The job carries no payload: like `session_embed` it reads its own candidates when it runs,
//! newest `ended_at` first, [`SUMMARY_BATCH`] at a time. A session that fails terminally
//! (gone, no filtered content, or the answer rejected twice) joins a kernel-local skip set for
//! the rest of the process run; no schema records it. Background summaries are silent: no
//! notification or badge, only the existing `sessions_changed` when a summary was written.

use std::collections::HashSet;
use std::sync::atomic::{AtomicI64, AtomicU8, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::sync::watch;
use tokio::task::JoinHandle;
use traits::{AnswerProvider, JobKind, NewJob, Store};

use crate::graph_scheduler::IdleSlot;
use crate::sessions_intel::{generate_session_title_summary, is_terminal_summary_failure};
use crate::worker_pool::{AnswerSlot, Outcome};

/// Sessions one `session_summarize` job summarizes (`03 §7e`): a bounded batch, so a vision
/// job that arrives while it runs waits for at most this many generations.
pub(crate) const SUMMARY_BATCH: u32 = 4;
/// Idle dwell before the producer enqueues anything (`03 §7e`). A kernel constant, not a
/// settings key (U8.d).
pub(crate) const SUMMARY_IDLE_MS: u64 = 300_000;
/// How often the producer re-checks its gates.
pub(crate) const TICK: Duration = Duration::from_secs(30);
/// Attempts a `session_summarize` job may take before the queue dead-letters it (`03 §5`).
const MAX_ATTEMPTS: i64 = 3;

/// Sessions that failed terminally in this process run; shared by the producer and the job.
pub(crate) type SkipSet = Arc<Mutex<HashSet<i64>>>;

pub(crate) fn new_skip_set() -> SkipSet {
    Arc::new(Mutex::new(HashSet::new()))
}

/// The live handles the producer reads each tick.
pub(crate) struct ProducerGates {
    pub throttle_level: Arc<AtomicU8>,
    pub idle: IdleSlot,
    pub answer: AnswerSlot,
    pub relief_cooldown_until_ms: Arc<AtomicI64>,
    pub skip: SkipSet,
}

/// Handle to the running producer loop; the `Drop` safety net ends the loop even if its owner
/// returns early, as in [`crate::session_vectors`].
pub(crate) struct SchedulerHandle {
    stop: watch::Sender<bool>,
    join: Option<JoinHandle<()>>,
}

impl SchedulerHandle {
    pub(crate) async fn stop(mut self) {
        let _ = self.stop.send(true);
        if let Some(join) = self.join.take() {
            let _ = join.await;
        }
    }
}

impl Drop for SchedulerHandle {
    fn drop(&mut self) {
        let _ = self.stop.send(true);
    }
}

/// Starts the idle producer. The kernel calls it when inference attaches, since the job needs
/// the answer provider.
pub(crate) fn spawn(store: Arc<dyn Store>, gates: ProducerGates) -> SchedulerHandle {
    let (stop_tx, stop_rx) = watch::channel(false);
    let join = tokio::spawn(async move {
        let mut stop = stop_rx;
        // Idle by construction: wait a full tick before the first check.
        loop {
            tokio::select! {
                biased;
                _ = stop.changed() => break,
                _ = tokio::time::sleep(TICK) => {}
            }
            if *stop.borrow() {
                break;
            }
            tick(store.as_ref(), &gates, crate::worker_pool::now_ms()).await;
        }
    });
    SchedulerHandle {
        stop: stop_tx,
        join: Some(join),
    }
}

/// One producer iteration. Enqueues one `session_summarize` job when every gate holds and
/// returns whether it did. Infallible by contract: a read error is logged and the next tick
/// retries.
pub(crate) async fn tick(store: &dyn Store, gates: &ProducerGates, now_ms: i64) -> bool {
    if gates.answer.read().expect("answer slot lock").is_none() {
        tracing::debug!("session summaries wait: no answer provider attached");
        return false;
    }
    let idle_ms = {
        let slot = gates.idle.read().expect("summary idle slot lock");
        slot.as_ref().and_then(|source| source())
    };
    if idle_ms.is_none_or(|ms| ms < SUMMARY_IDLE_MS) {
        return false;
    }
    let level = gates.throttle_level.load(Ordering::Relaxed);
    if level >= 1 {
        tracing::debug!(
            level,
            "session summaries are behind: enrichment throttle active"
        );
        return false;
    }
    if now_ms < gates.relief_cooldown_until_ms.load(Ordering::Relaxed) {
        tracing::debug!("session summaries wait: relief cooldown active");
        return false;
    }
    match store.pending_vision_job_count().await {
        Ok(0) => {}
        Ok(_) => {
            tracing::debug!("session summaries wait: vision work pending or running");
            return false;
        }
        Err(error) => {
            tracing::warn!(error = %error, "session summaries: vision count read failed");
            return false;
        }
    }
    match store.pending_jobs_of_kind(JobKind::SessionSummarize).await {
        Ok(0) => {}
        Ok(_) => return false,
        Err(error) => {
            tracing::warn!(error = %error, "session summaries: queued job count read failed");
            return false;
        }
    }
    match next_candidates(store, &gates.skip).await {
        Ok(candidates) if candidates.is_empty() => return false,
        Ok(_) => {}
        Err(error) => {
            tracing::warn!(error = %error, "session summaries: candidate read failed");
            return false;
        }
    }
    match store
        .enqueue_job(NewJob {
            kind: JobKind::SessionSummarize,
            frame_id: None,
            priority: crate::PRIO_BACKGROUND,
            max_attempts: MAX_ATTEMPTS,
            not_before: 0,
        })
        .await
    {
        Ok(job_id) => {
            tracing::debug!(job_id, "session summarize job enqueued");
            true
        }
        Err(error) => {
            tracing::warn!(error = %error, "session summaries: enqueue failed");
            false
        }
    }
}

/// The next [`SUMMARY_BATCH`] candidate sessions, newest `ended_at` first, without the ones
/// this run already gave up on.
async fn next_candidates(store: &dyn Store, skip: &SkipSet) -> anyhow::Result<Vec<i64>> {
    let skipped: HashSet<i64> = skip.lock().expect("summary skip set lock").clone();
    let limit = SUMMARY_BATCH.saturating_add(u32::try_from(skipped.len()).unwrap_or(u32::MAX));
    Ok(store
        .session_summary_candidates(limit)
        .await?
        .into_iter()
        .filter(|id| !skipped.contains(id))
        .take(SUMMARY_BATCH as usize)
        .collect())
}

/// Runs one `session_summarize` batch through the same generator as the in-app path (same
/// validation, single retry and `summary_model` provenance). A terminal failure skips that
/// session for the rest of the run; any other failure retries the job (the summaries already
/// written stay, and the retry reads fresh candidates).
pub(crate) async fn run_session_summarize(
    store: &Arc<dyn Store>,
    answer: Option<&Arc<dyn AnswerProvider>>,
    skip: &SkipSet,
) -> Outcome {
    let Some(answer) = answer else {
        return Outcome::Retry("answer provider not attached".to_string());
    };
    let candidates = match next_candidates(store.as_ref(), skip).await {
        Ok(candidates) => candidates,
        Err(error) => return Outcome::Retry(format!("read session summary candidates: {error}")),
    };
    let mut written = 0usize;
    let mut skipped = 0usize;
    for session_id in &candidates {
        match generate_session_title_summary(store.clone(), answer.clone(), *session_id).await {
            Ok(_) => written += 1,
            Err(error) if is_terminal_summary_failure(&error) => {
                skip.lock()
                    .expect("summary skip set lock")
                    .insert(*session_id);
                skipped += 1;
                tracing::warn!(
                    session_id,
                    "background session summary failed terminally; skipped for this run"
                );
            }
            Err(error) => {
                tracing::info!(
                    candidates = candidates.len(),
                    written,
                    skipped,
                    "session summary batch interrupted"
                );
                return Outcome::Retry(format!("summarize session {session_id}: {error:#}"));
            }
        }
    }
    tracing::info!(
        candidates = candidates.len(),
        written,
        skipped,
        "session summary batch complete"
    );
    Outcome::Complete {
        changed_data: written > 0,
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicI64, AtomicU8, AtomicUsize, Ordering};
    use std::sync::{Arc, RwLock};

    use async_trait::async_trait;
    use store::SqliteStore;
    use tokio::sync::mpsc::Sender;
    use traits::{
        AnswerDelta, AnswerOpts, AnswerProvider, JobKind, NewFrame, NewJob, NewSession, OcrResult,
        RetrievedChunk, SessionHost, SessionKind, Store,
    };

    use super::*;
    use crate::IdleSource;

    /// An answer provider that replies with `reply` from `summarize` and counts the calls.
    struct SummaryAnswer {
        reply: &'static str,
        calls: Arc<AtomicUsize>,
    }

    #[async_trait]
    impl AnswerProvider for SummaryAnswer {
        async fn answer(
            &self,
            _query: &str,
            _context: &[RetrievedChunk],
            _opts: AnswerOpts,
            _tx: Sender<AnswerDelta>,
        ) -> traits::Result<()> {
            anyhow::bail!("streaming answer is not used by session summaries")
        }

        async fn summarize(
            &self,
            _system_prompt: &str,
            _instruction: &str,
            context: &[RetrievedChunk],
            _opts: AnswerOpts,
        ) -> traits::Result<(String, Vec<i64>)> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Ok((
                self.reply.to_string(),
                context.iter().map(|chunk| chunk.frame_id).collect(),
            ))
        }

        async fn answer_model_label(&self) -> Option<String> {
            Some("answer-model.gguf".to_string())
        }
    }

    const GOOD: &str =
        "Title: Fix the scheduler\nSummary: Reconciled the session rows safely and reliably.";
    const DEGENERATE: &str = "Title: Speaker\nSummary: User";

    fn answer(reply: &'static str) -> (Arc<dyn AnswerProvider>, Arc<AtomicUsize>) {
        let calls = Arc::new(AtomicUsize::new(0));
        (
            Arc::new(SummaryAnswer {
                reply,
                calls: calls.clone(),
            }),
            calls,
        )
    }

    fn idle_for(ms: u64) -> IdleSlot {
        let source: IdleSource = Arc::new(move || Some(ms));
        Arc::new(RwLock::new(Some(source)))
    }

    fn gates(answer: Option<Arc<dyn AnswerProvider>>, idle_ms: u64) -> ProducerGates {
        ProducerGates {
            throttle_level: Arc::new(AtomicU8::new(0)),
            idle: idle_for(idle_ms),
            answer: Arc::new(RwLock::new(answer)),
            relief_cooldown_until_ms: Arc::new(AtomicI64::new(0)),
            skip: new_skip_set(),
        }
    }

    async fn insert_frame(store: &SqliteStore, at: i64, text: &str) -> i64 {
        let id = store
            .insert_frame(NewFrame {
                captured_at: at,
                monitor_index: 0,
                width: 1920,
                height: 1080,
                image_path: format!("frames/{at}.webp"),
                content_hash: format!("h{at}"),
                app_hint: Some("codex".to_string()),
                window_title: Some("Codex".to_string()),
                browser_url: None,
                capture_trigger: None,
            })
            .await
            .unwrap();
        store
            .insert_ocr(
                id,
                OcrResult {
                    text: text.to_string(),
                    mean_confidence: 0.9,
                    engine: "test".to_string(),
                    spans: Vec::new(),
                },
            )
            .await
            .unwrap();
        id
    }

    /// A session at `[start, start + 100]` with two frames of filtered content.
    async fn seed_session(store: &SqliteStore, start: i64, frozen: bool) -> i64 {
        let f1 = insert_frame(store, start, "first filtered content").await;
        let f2 = insert_frame(store, start + 100, "second filtered content").await;
        let id = store
            .insert_session(NewSession {
                started_at: start,
                ended_at: Some(start + 100),
                kind: SessionKind::Ai,
                tool: Some("codex".to_string()),
                host: Some(SessionHost::Desktop),
                context_key: format!("ai:codex-{start}"),
                confidence: 0.9,
                frozen,
            })
            .await
            .unwrap();
        store
            .assign_frames_session(&[f1, f2], Some(id))
            .await
            .unwrap();
        id
    }

    async fn queued_summaries(store: &dyn Store) -> u64 {
        store
            .pending_jobs_of_kind(JobKind::SessionSummarize)
            .await
            .unwrap()
    }

    /// A store with one frozen session missing its summary: every producer gate open.
    async fn ready_store() -> Arc<SqliteStore> {
        let store = Arc::new(SqliteStore::open_in_memory().unwrap());
        seed_session(&store, 1_000, true).await;
        store
    }

    #[tokio::test]
    async fn the_producer_enqueues_one_job_when_every_gate_is_open() {
        let store = ready_store().await;
        let (provider, calls) = answer(GOOD);
        let gates = gates(Some(provider), SUMMARY_IDLE_MS);
        assert!(tick(store.as_ref(), &gates, 0).await);
        assert_eq!(queued_summaries(store.as_ref()).await, 1);
        // One at a time: a queued job keeps the next tick quiet.
        assert!(!tick(store.as_ref(), &gates, 0).await);
        assert_eq!(queued_summaries(store.as_ref()).await, 1);
        assert_eq!(
            calls.load(Ordering::SeqCst),
            0,
            "the producer never generates"
        );
    }

    #[tokio::test]
    async fn the_producer_does_nothing_while_the_user_is_not_idle() {
        let store = ready_store().await;
        let (provider, _) = answer(GOOD);
        assert!(
            !tick(
                store.as_ref(),
                &gates(Some(provider), SUMMARY_IDLE_MS - 1),
                0
            )
            .await
        );
        assert_eq!(queued_summaries(store.as_ref()).await, 0);
        // An unattached idle source is "unknown", never "idle".
        let (provider, _) = answer(GOOD);
        let mut unknown = gates(Some(provider), SUMMARY_IDLE_MS);
        unknown.idle = Arc::new(RwLock::new(None));
        assert!(!tick(store.as_ref(), &unknown, 0).await);
        assert_eq!(queued_summaries(store.as_ref()).await, 0);
    }

    #[tokio::test]
    async fn the_producer_does_nothing_while_throttled() {
        let store = ready_store().await;
        let (provider, _) = answer(GOOD);
        let gates = gates(Some(provider), SUMMARY_IDLE_MS);
        for level in [1, 2] {
            gates.throttle_level.store(level, Ordering::Relaxed);
            assert!(!tick(store.as_ref(), &gates, 0).await);
        }
        assert_eq!(queued_summaries(store.as_ref()).await, 0);
    }

    #[tokio::test]
    async fn the_producer_does_nothing_without_an_answer_provider() {
        let store = ready_store().await;
        assert!(!tick(store.as_ref(), &gates(None, SUMMARY_IDLE_MS), 0).await);
        assert_eq!(queued_summaries(store.as_ref()).await, 0);
    }

    #[tokio::test]
    async fn the_producer_ignores_unfrozen_sessions() {
        let store = Arc::new(SqliteStore::open_in_memory().unwrap());
        seed_session(&store, 1_000, false).await;
        let (provider, _) = answer(GOOD);
        assert!(!tick(store.as_ref(), &gates(Some(provider), SUMMARY_IDLE_MS), 0).await);
        assert_eq!(queued_summaries(store.as_ref()).await, 0);
    }

    #[tokio::test]
    async fn the_producer_does_nothing_while_a_vision_job_is_pending() {
        let store = ready_store().await;
        store
            .enqueue_job(NewJob {
                kind: JobKind::VisionTag,
                frame_id: None,
                priority: crate::PRIO_BACKGROUND,
                max_attempts: 3,
                not_before: 0,
            })
            .await
            .unwrap();
        let (provider, _) = answer(GOOD);
        assert!(!tick(store.as_ref(), &gates(Some(provider), SUMMARY_IDLE_MS), 0).await);
        assert_eq!(queued_summaries(store.as_ref()).await, 0);
    }

    #[tokio::test]
    async fn the_producer_does_nothing_during_the_relief_cooldown() {
        let store = ready_store().await;
        let (provider, _) = answer(GOOD);
        let gates = gates(Some(provider), SUMMARY_IDLE_MS);
        gates
            .relief_cooldown_until_ms
            .store(10_000, Ordering::Relaxed);
        assert!(!tick(store.as_ref(), &gates, 9_999).await);
        assert_eq!(queued_summaries(store.as_ref()).await, 0);
        // Once the cooldown has passed the gate opens.
        assert!(tick(store.as_ref(), &gates, 10_000).await);
    }

    #[tokio::test]
    async fn a_frozen_session_gets_its_summary_cached_and_a_second_tick_makes_no_model_call() {
        let store = ready_store().await;
        let session_id = store.session_summary_candidates(10).await.unwrap()[0];
        let dyn_store: Arc<dyn Store> = store.clone();
        let (provider, calls) = answer(GOOD);
        let skip = new_skip_set();

        let outcome = run_session_summarize(&dyn_store, Some(&provider), &skip).await;
        assert_eq!(outcome, Outcome::Complete { changed_data: true });
        let session = store.get_session(session_id).await.unwrap().unwrap();
        assert_eq!(session.title.as_deref(), Some("Fix the scheduler"));
        assert!(session.summary.is_some());
        assert_eq!(session.summary_model.as_deref(), Some("answer-model.gguf"));
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        // Nothing is left: the producer stays quiet and a stray job makes no model call.
        let gates = ProducerGates {
            answer: Arc::new(RwLock::new(Some(provider.clone()))),
            skip: skip.clone(),
            ..gates(None, SUMMARY_IDLE_MS)
        };
        assert!(!tick(store.as_ref(), &gates, 0).await);
        assert_eq!(
            run_session_summarize(&dyn_store, Some(&provider), &skip).await,
            Outcome::Complete {
                changed_data: false
            }
        );
        assert_eq!(calls.load(Ordering::SeqCst), 1, "no second model call");
    }

    #[tokio::test]
    async fn a_degenerate_answer_twice_skips_the_session_and_nothing_is_reenqueued() {
        let store = ready_store().await;
        let session_id = store.session_summary_candidates(10).await.unwrap()[0];
        let dyn_store: Arc<dyn Store> = store.clone();
        let (provider, calls) = answer(DEGENERATE);
        let gates = ProducerGates {
            answer: Arc::new(RwLock::new(Some(provider.clone()))),
            ..gates(None, SUMMARY_IDLE_MS)
        };

        let outcome = run_session_summarize(&dyn_store, Some(&provider), &gates.skip).await;
        assert_eq!(
            outcome,
            Outcome::Complete {
                changed_data: false
            },
            "a terminal failure completes the job instead of retrying it"
        );
        assert_eq!(
            calls.load(Ordering::SeqCst),
            2,
            "one generation plus one retry"
        );
        assert!(gates.skip.lock().unwrap().contains(&session_id));
        let session = store.get_session(session_id).await.unwrap().unwrap();
        assert_eq!(session.summary, None, "the cache stays empty (D8)");

        assert!(
            !tick(store.as_ref(), &gates, 0).await,
            "nothing is re-enqueued"
        );
        assert_eq!(queued_summaries(store.as_ref()).await, 0);
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn a_batch_is_bounded_and_newest_first() {
        let store = Arc::new(SqliteStore::open_in_memory().unwrap());
        let mut ids = Vec::new();
        for i in 0..6 {
            ids.push(seed_session(&store, 1_000 * (i + 1), true).await);
        }
        let dyn_store: Arc<dyn Store> = store.clone();
        let (provider, calls) = answer(GOOD);
        let skip = new_skip_set();
        run_session_summarize(&dyn_store, Some(&provider), &skip).await;
        assert_eq!(calls.load(Ordering::SeqCst), SUMMARY_BATCH as usize);
        let remaining = store.session_summary_candidates(10).await.unwrap();
        assert_eq!(
            remaining,
            vec![ids[1], ids[0]],
            "the oldest two wait for the next job"
        );
    }

    /// Trap 18 (observation, not a redesign): an idle stretch that starts with a summary
    /// backlog. The insights producer spends its idle episode before the background summaries
    /// land; `upstream_busy` does not count summaries (nor sessions that have no text yet), so
    /// the summaries and the session-vector backlog they create never re-arm the episode. The
    /// insights stay as they were for the rest of that idle stretch; the next idle episode
    /// picks them up. Recorded for `07`.
    #[tokio::test]
    async fn summary_backlog_and_insight_rearm() {
        use crate::insights::{tick as insight_tick, TickState};

        let store = Arc::new(SqliteStore::open_in_memory().unwrap());
        seed_session(&store, 1_000, true).await;
        seed_session(&store, 2_000, true).await;
        // Graph extraction has caught up with every frame, so upstream reads quiet.
        let max_frame: i64 = 4;
        let extract = store
            .enqueue_job(NewJob {
                kind: JobKind::GraphExtract,
                frame_id: Some(max_frame),
                priority: crate::PRIO_BACKGROUND,
                max_attempts: 3,
                not_before: 0,
            })
            .await
            .unwrap();
        store
            .claim_jobs(&[JobKind::GraphExtract], 1, 0)
            .await
            .unwrap();
        store.complete_job(extract).await.unwrap();
        let dyn_store: Arc<dyn Store> = store.clone();
        let (provider, _) = answer(GOOD);
        let gates = ProducerGates {
            answer: Arc::new(RwLock::new(Some(provider.clone()))),
            ..gates(None, u64::MAX)
        };
        let mut insight_state = TickState::default();
        let insight_passes = || async {
            store
                .pending_jobs_of_kind(JobKind::InsightGenerate)
                .await
                .unwrap()
        };

        // Both producers fire on the first idle tick.
        insight_tick(
            store.as_ref(),
            &gates.throttle_level,
            &gates.idle,
            &mut insight_state,
        )
        .await;
        assert!(tick(store.as_ref(), &gates, 0).await);
        assert_eq!(insight_passes().await, 1);
        let pass = store
            .claim_jobs(&[JobKind::InsightGenerate], 1, 0)
            .await
            .unwrap();
        store.complete_job(pass[0].id).await.unwrap();

        // The summary job runs and writes both summaries, which creates a vector backlog.
        let job = store
            .claim_jobs(&[JobKind::SessionSummarize], 1, 0)
            .await
            .unwrap();
        assert_eq!(
            run_session_summarize(&dyn_store, Some(&provider), &gates.skip).await,
            Outcome::Complete { changed_data: true }
        );
        store.complete_job(job[0].id).await.unwrap();
        assert!(store
            .session_summary_candidates(10)
            .await
            .unwrap()
            .is_empty());
        assert_eq!(store.session_embed_pending().await.unwrap(), 2);

        // Observed: the rest of the idle stretch never re-arms the insights pass.
        for _ in 0..6 {
            insight_tick(
                store.as_ref(),
                &gates.throttle_level,
                &gates.idle,
                &mut insight_state,
            )
            .await;
            assert_eq!(
                insight_passes().await,
                0,
                "insights are not refreshed after the summaries land (07 trap 18)"
            );
        }

        // A new idle episode (the user came back, then left again) enqueues the next pass.
        let not_idle = idle_for(0);
        insight_tick(
            store.as_ref(),
            &gates.throttle_level,
            &not_idle,
            &mut insight_state,
        )
        .await;
        insight_tick(
            store.as_ref(),
            &gates.throttle_level,
            &gates.idle,
            &mut insight_state,
        )
        .await;
        assert_eq!(insight_passes().await, 1);
    }

    #[tokio::test]
    async fn a_sidecar_failure_retries_the_job_and_skips_nothing() {
        struct DownAnswer;
        #[async_trait]
        impl AnswerProvider for DownAnswer {
            async fn answer(
                &self,
                _query: &str,
                _context: &[RetrievedChunk],
                _opts: AnswerOpts,
                _tx: Sender<AnswerDelta>,
            ) -> traits::Result<()> {
                anyhow::bail!("sidecar unavailable")
            }
            async fn summarize(
                &self,
                _system_prompt: &str,
                _instruction: &str,
                _context: &[RetrievedChunk],
                _opts: AnswerOpts,
            ) -> traits::Result<(String, Vec<i64>)> {
                anyhow::bail!("sidecar unavailable")
            }
        }
        let store = ready_store().await;
        let dyn_store: Arc<dyn Store> = store.clone();
        let provider: Arc<dyn AnswerProvider> = Arc::new(DownAnswer);
        let skip = new_skip_set();
        let outcome = run_session_summarize(&dyn_store, Some(&provider), &skip).await;
        assert!(matches!(outcome, Outcome::Retry(_)), "{outcome:?}");
        assert!(
            skip.lock().unwrap().is_empty(),
            "a transient failure skips nothing"
        );
    }
}

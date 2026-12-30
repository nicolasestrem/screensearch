//! `kernel` — the orchestrator that owns the typed event bus and the capture
//! pipeline (`03 §1/§5`). It depends only on [`traits`] (the contracts), never on a
//! module's concrete impl; `src-tauri` wires impls in at startup via the capture
//! factory (the composition root, `03 §2`).
//!
//! P2 landed the always-on half: [`Kernel::start_capture`] spawns the capture loop
//! (CaptureSource → OcrProvider → Store → enrichment jobs → `capture_tick`). P3/P4
//! add the bounded enrichment worker pool that drains embedding and vision jobs as
//! their providers attach; P5 builds UI flows on top of these events and commands.

#![forbid(unsafe_code)]

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU8, AtomicUsize, Ordering};
use std::sync::{Arc, RwLock};

use tokio::sync::{broadcast, mpsc, oneshot, watch, Mutex};
use tokio::task::JoinHandle;
use traits::{
    AdvancedConfig, AnswerProvider, BackfillControl, CaptureConfig, CaptureNowReceiver,
    CaptureNowRequest, CaptureSource, ComponentReadiness, ComponentStatus, EmbeddingProvider,
    JobKind, ModelDownloadPhase, ModelDownloadStatus, ModelLane, NewJob, OcrProvider,
    PressureProbe, PressureRelief, Readiness, SessionSegmenter, SetupOperation, SetupPhase,
    SetupStatus, SetupStep, SidecarState, SidecarStatus, Store, ThrottleStatus, Toast, ToastLevel,
    VisionProvider, VisionTarget,
};

pub mod ask;
mod ask_plan;
mod capture_health;
mod capture_loop;
mod capture_observations;
mod capture_supervisor;
mod events;
pub mod graph_backfill;
mod graph_cluster;
mod graph_extract;
mod graph_normalize;
mod graph_rebuild;
mod graph_reconcile;
mod graph_scheduler;
pub mod insights;
pub mod memory_schedule;
mod report_facts;
mod report_notes;
pub mod report_service;
pub mod reports;
pub mod resume;
mod session_summaries;
mod session_vectors;
pub mod sessions_intel;
mod sessions_scheduler;
pub mod settings;
mod storage_guard;
mod throttle;
mod vision_scheduler;
mod worker_pool;

#[cfg(test)]
// These contract tests need private scheduler reconciliation helpers and the real store/provider
// dev dependencies; keeping them at the module seam avoids widening production visibility.
#[allow(clippy::items_after_test_module)]
mod sessions_scheduler_contract_tests {
    use traits::{
        NewSession, SegmenterFrame, Session, SessionDraft, SessionFilter, SessionHost, SessionKind,
    };

    use crate::sessions_scheduler::{
        match_drafts_to_existing, safe_backfill_cut, trim_drafts_against_frozen,
    };

    fn row(id: i64, start: i64, end: Option<i64>, key: &str, frozen: bool) -> Session {
        Session {
            id,
            started_at: start,
            ended_at: end,
            kind: if key.starts_with("ai:") {
                SessionKind::Ai
            } else {
                SessionKind::Focus
            },
            tool: key.strip_prefix("ai:").map(str::to_string),
            host: key.starts_with("ai:").then_some(SessionHost::Terminal),
            context_key: key.to_string(),
            title: None,
            summary: None,
            summary_model: None,
            confidence: 0.9,
            frozen,
            created_at: 0,
            updated_at: 0,
        }
    }

    fn draft(start: i64, end: i64, key: &str, ids: &[i64]) -> SessionDraft {
        SessionDraft {
            started_at: start,
            ended_at: end,
            kind: if key.starts_with("ai:") {
                SessionKind::Ai
            } else {
                SessionKind::Focus
            },
            tool: key.strip_prefix("ai:").map(str::to_string),
            host: None,
            context_key: key.to_string(),
            confidence: 0.8,
            frame_ids: ids.to_vec(),
            open: false,
        }
    }

    fn frame(id: i64, at: i64) -> SegmenterFrame {
        SegmenterFrame {
            id,
            captured_at: at,
            app_hint: Some("app".to_string()),
            window_title: None,
            browser_url: None,
        }
    }

    async fn seed_continuous_backfill_track(store: &dyn traits::Store) -> Vec<(i64, i64)> {
        const HOUR: i64 = 3_600_000;
        let mut inserted = Vec::new();
        let mut index = 0_i64;
        // Keep this scheduler fixture continuous under the shipped 120-second micro-gap.
        for at in (0..=6 * HOUR + 30 * 60_000).step_by(60_000) {
            let id = store
                .insert_frame(traits::NewFrame {
                    captured_at: at,
                    monitor_index: 0,
                    width: 1920,
                    height: 1080,
                    image_path: format!("frames/{at}.webp"),
                    content_hash: format!("backfill-{index}"),
                    app_hint: Some("codex".to_string()),
                    window_title: Some("Codex".to_string()),
                    browser_url: None,
                    capture_trigger: None,
                })
                .await
                .unwrap();
            inserted.push((id, at));
            index += 1;
        }
        let after_gap = 7 * HOUR + 30 * 60_000;
        let id = store
            .insert_frame(traits::NewFrame {
                captured_at: after_gap,
                monitor_index: 0,
                width: 1920,
                height: 1080,
                image_path: format!("frames/{after_gap}.webp"),
                content_hash: format!("backfill-{index}"),
                app_hint: Some("codex".to_string()),
                window_title: Some("Codex".to_string()),
                browser_url: None,
                capture_trigger: None,
            })
            .await
            .unwrap();
        inserted.push((id, after_gap));
        inserted
    }

    #[test]
    fn frozen_guard_trims_only_the_same_identity_track() {
        let drafts = vec![
            draft(50, 200, "focus:notepad", &[1, 2, 3, 4]),
            draft(50, 200, "ai:codex", &[5, 6, 7, 8]),
        ];
        let frozen = vec![row(10, 0, Some(100), "focus:browser", true)];
        let frames = vec![
            frame(1, 50),
            frame(2, 99),
            frame(3, 100),
            frame(4, 200),
            frame(5, 50),
            frame(6, 99),
            frame(7, 100),
            frame(8, 200),
        ];

        let got = trim_drafts_against_frozen(drafts, &frozen, &frames);
        let focus = got
            .iter()
            .find(|draft| draft.kind == SessionKind::Focus)
            .unwrap();
        assert_eq!(focus.started_at, 200);
        assert_eq!(focus.frame_ids, vec![4]);
        let ai = got
            .iter()
            .find(|draft| draft.kind == SessionKind::Ai)
            .unwrap();
        assert_eq!(ai.started_at, 50, "cross-track overlap stays allowed");
    }

    #[test]
    fn frozen_guard_treats_equal_last_frame_timestamp_as_overlap() {
        let drafts = vec![draft(100, 200, "focus:notepad", &[1, 2])];
        let frozen = vec![row(10, 0, Some(100), "focus:browser", true)];
        let frames = vec![frame(1, 100), frame(2, 200)];

        let got = trim_drafts_against_frozen(drafts, &frozen, &frames);

        assert_eq!(got.len(), 1);
        assert_eq!(got[0].started_at, 200);
        assert_eq!(got[0].ended_at, 200);
        assert_eq!(got[0].frame_ids, vec![2]);
    }

    #[test]
    fn overlap_matching_reuses_one_unfrozen_id_per_draft() {
        let existing = vec![
            row(7, 0, None, "ai:codex", false),
            row(8, 500, Some(700), "ai:codex", false),
        ];
        let drafts = vec![
            draft(50, 400, "ai:codex", &[1]),
            draft(550, 750, "ai:codex", &[2]),
        ];
        let matched = match_drafts_to_existing(&drafts, &existing, 1_000);
        assert_eq!(matched, vec![Some(7), Some(8)]);
    }

    #[test]
    fn overlap_matching_does_not_reuse_a_merely_touching_session() {
        let existing = vec![row(7, 0, Some(100), "ai:codex", false)];
        let drafts = vec![draft(100, 200, "ai:codex", &[2])];

        assert_eq!(
            match_drafts_to_existing(&drafts, &existing, 1_000),
            vec![None]
        );
    }

    #[test]
    fn historical_cut_extends_to_the_next_global_merge_gap() {
        let frames = vec![frame(1, 0), frame(2, 100), frame(3, 200), frame(4, 1_000)];
        assert_eq!(safe_backfill_cut(&frames, 150, 500, 2_000), Some(1_000));
        assert_eq!(safe_backfill_cut(&frames[..3], 150, 500, 250), None);
    }

    #[test]
    fn historical_cut_never_skips_unscanned_future_frames() {
        assert_eq!(safe_backfill_cut(&[], 500, 100, 5_000), Some(500));
        assert_eq!(
            safe_backfill_cut(&[frame(1, 0), frame(2, 100)], 500, 100, 5_000),
            Some(500)
        );
    }

    #[tokio::test]
    async fn historical_backfill_retries_past_a_fixed_target_cutting_a_live_track() {
        const HOUR: i64 = 3_600_000;
        let temp = tempfile::tempdir().unwrap();
        let db = temp.path().join("backfill-restart.db");
        let store = store::SqliteStore::open_path(&db).unwrap();
        seed_continuous_backfill_track(&store).await;
        let engine = sessions::SessionEngine::new().unwrap();
        let settings = traits::Settings::default();
        let lookback = traits::SESSION_FREEZE_LOOKBACK_MS;
        crate::sessions_scheduler::run_backfill_chunk(
            &store,
            &engine,
            lookback + 6 * HOUR,
            &settings,
        )
        .await
        .unwrap();
        assert!(store
            .sessions_in_range(SessionFilter {
                now_ms: lookback + 6 * HOUR,
                ..SessionFilter::default()
            })
            .await
            .unwrap()
            .is_empty());

        drop(store);
        let store = store::SqliteStore::open_path(&db).unwrap();

        crate::sessions_scheduler::run_backfill_chunk(
            &store,
            &engine,
            lookback + 8 * HOUR,
            &settings,
        )
        .await
        .unwrap();
        let sessions = store
            .sessions_in_range(SessionFilter {
                now_ms: lookback + 8 * HOUR,
                ..SessionFilter::default()
            })
            .await
            .unwrap();
        assert_eq!(sessions.len(), 1, "retry must finish without duplicates");
        assert!(sessions[0].frozen);

        crate::sessions_scheduler::run_backfill_chunk(
            &store,
            &engine,
            lookback + 8 * HOUR,
            &settings,
        )
        .await
        .unwrap();
        assert_eq!(
            store
                .sessions_in_range(SessionFilter {
                    now_ms: lookback + 8 * HOUR,
                    ..SessionFilter::default()
                })
                .await
                .unwrap()
                .len(),
            1,
            "completed retry must be idempotent"
        );
    }

    #[tokio::test]
    async fn historical_backfill_reuses_an_exact_unfrozen_partial_row() {
        const HOUR: i64 = 3_600_000;
        let temp = tempfile::tempdir().unwrap();
        let db = temp.path().join("backfill-partial-row.db");
        let store = store::SqliteStore::open_path(&db).unwrap();
        let inserted = seed_continuous_backfill_track(&store).await;
        let historical: Vec<_> = inserted
            .iter()
            .copied()
            .filter(|(_, at)| *at < 7 * HOUR)
            .collect();
        let partial_id = store
            .insert_session(NewSession {
                started_at: historical.first().unwrap().1,
                ended_at: Some(historical.last().unwrap().1),
                kind: SessionKind::Ai,
                tool: Some("codex".to_string()),
                host: Some(SessionHost::Desktop),
                context_key: "ai:codex".to_string(),
                confidence: 0.9,
                frozen: false,
            })
            .await
            .unwrap();
        let already_assigned: Vec<i64> = historical
            .iter()
            .take(historical.len() / 2)
            .map(|(id, _)| *id)
            .collect();
        store
            .assign_frames_session(&already_assigned, Some(partial_id))
            .await
            .unwrap();
        drop(store);

        let store = store::SqliteStore::open_path(&db).unwrap();
        let engine = sessions::SessionEngine::new().unwrap();
        crate::sessions_scheduler::run_backfill_chunk(
            &store,
            &engine,
            traits::SESSION_FREEZE_LOOKBACK_MS + 8 * HOUR,
            &traits::Settings::default(),
        )
        .await
        .unwrap();

        let rows = store
            .sessions_in_range(SessionFilter {
                now_ms: traits::SESSION_FREEZE_LOOKBACK_MS + 8 * HOUR,
                ..SessionFilter::default()
            })
            .await
            .unwrap();
        assert_eq!(rows.len(), 1, "retry must not create a ghost duplicate");
        assert_eq!(rows[0].id, partial_id, "the partial row id remains stable");
        assert!(rows[0].frozen);
        assert_eq!(
            store.session_frames_meta(partial_id).await.unwrap().len(),
            historical.len()
        );
    }

    #[tokio::test]
    async fn delayed_backfill_trims_before_frozen_incremental_overlap() {
        const HOUR: i64 = 3_600_000;
        let store = store::SqliteStore::open_in_memory().unwrap();
        let inserted = seed_continuous_backfill_track(&store).await;
        let engine = sessions::SessionEngine::new().unwrap();
        let settings = traits::Settings::default();
        let lookback = traits::SESSION_FREEZE_LOOKBACK_MS;

        crate::sessions_scheduler::run_backfill_chunk(
            &store,
            &engine,
            lookback + 6 * HOUR,
            &settings,
        )
        .await
        .unwrap();

        let frozen_start = 6 * HOUR;
        let frozen_ids: Vec<i64> = inserted
            .iter()
            .filter_map(|(id, at)| (*at >= frozen_start && *at < 7 * HOUR).then_some(*id))
            .collect();
        let frozen_end = inserted
            .iter()
            .filter_map(|(_, at)| (*at >= frozen_start && *at < 7 * HOUR).then_some(*at))
            .max()
            .unwrap();
        let frozen_id = store
            .insert_session(NewSession {
                started_at: frozen_start,
                ended_at: Some(frozen_end),
                kind: SessionKind::Ai,
                tool: Some("codex".to_string()),
                host: Some(SessionHost::Desktop),
                context_key: "ai:codex".to_string(),
                confidence: 0.9,
                frozen: true,
            })
            .await
            .unwrap();
        assert_eq!(
            store
                .assign_frames_session(&frozen_ids, Some(frozen_id))
                .await
                .unwrap(),
            frozen_ids.len() as u64
        );

        crate::sessions_scheduler::run_backfill_chunk(
            &store,
            &engine,
            lookback + 8 * HOUR,
            &settings,
        )
        .await
        .unwrap();
        let rows = store
            .sessions_in_range(SessionFilter {
                now_ms: lookback + 8 * HOUR,
                ..SessionFilter::default()
            })
            .await
            .unwrap();
        assert_eq!(rows.len(), 2, "one prefix plus the immutable frozen tail");
        let prefix = rows.iter().find(|row| row.id != frozen_id).unwrap();
        assert!(prefix.frozen);
        assert!(prefix.ended_at.unwrap() < frozen_start);

        let mut owned = store
            .session_frames_meta(prefix.id)
            .await
            .unwrap()
            .into_iter()
            .chain(store.session_frames_meta(frozen_id).await.unwrap())
            .map(|frame| frame.id)
            .collect::<Vec<_>>();
        owned.sort_unstable();
        let mut expected = inserted
            .iter()
            .filter_map(|(id, at)| (*at < 7 * HOUR).then_some(*id))
            .collect::<Vec<_>>();
        expected.sort_unstable();
        assert_eq!(
            owned, expected,
            "every pre-gap frame has one assignable owner"
        );
    }

    #[test]
    fn new_session_projection_keeps_open_rows_null_ended() {
        let mut value = draft(0, 100, "ai:codex", &[1]);
        value.open = true;
        assert_eq!(value.as_new_session(false).ended_at, None);
        let _: SessionFilter = SessionFilter::default();
        let _: NewSession = value.as_new_session(false);
    }

    #[tokio::test]
    async fn incremental_reconciliation_keeps_the_unfrozen_id_stable() {
        let store = store::SqliteStore::open_in_memory().unwrap();
        for (index, at) in (0..=180_000).step_by(30_000).enumerate() {
            store
                .insert_frame(traits::NewFrame {
                    captured_at: at,
                    monitor_index: 0,
                    width: 1920,
                    height: 1080,
                    image_path: format!("frames/{at}.webp"),
                    content_hash: format!("h{index}"),
                    app_hint: Some("codex".to_string()),
                    window_title: Some("Codex".to_string()),
                    browser_url: None,
                    capture_trigger: None,
                })
                .await
                .unwrap();
        }
        let engine = sessions::SessionEngine::new().unwrap();
        let dirty = crate::graph_reconcile::new_dirty_sessions();
        crate::sessions_scheduler::run_incremental_pass(
            &store,
            &engine,
            200_000,
            &traits::Settings::default(),
            &dirty,
        )
        .await
        .unwrap();
        let first = store.unfrozen_sessions().await.unwrap();
        assert_eq!(first.len(), 1);
        let stable_id = first[0].id;

        crate::sessions_scheduler::run_incremental_pass(
            &store,
            &engine,
            250_000,
            &traits::Settings::default(),
            &dirty,
        )
        .await
        .unwrap();
        let second = store.unfrozen_sessions().await.unwrap();
        assert_eq!(second.len(), 1);
        assert_eq!(second[0].id, stable_id);
        assert_eq!(store.session_frames_meta(stable_id).await.unwrap().len(), 7);
    }

    #[tokio::test]
    async fn successful_scheduler_pass_emits_sessions_changed_after_rows_commit() {
        let store = store::SqliteStore::open_in_memory().unwrap();
        for (index, captured_at) in (0_i64..=6).map(|index| (index, index * 30_000)) {
            store
                .insert_frame(traits::NewFrame {
                    captured_at,
                    monitor_index: 0,
                    width: 1920,
                    height: 1080,
                    image_path: format!("frames/{index}.webp"),
                    content_hash: format!("sessions-changed-{index}"),
                    app_hint: Some("codex".to_string()),
                    window_title: Some("Codex".to_string()),
                    browser_url: None,
                    capture_trigger: None,
                })
                .await
                .unwrap();
        }
        let engine = sessions::SessionEngine::new().unwrap();
        let (events, mut receiver) = tokio::sync::broadcast::channel(8);

        crate::sessions_scheduler::run_scheduler_pass(
            &store,
            &engine,
            200_000,
            &traits::Settings::default(),
            false,
            &events,
            &crate::graph_reconcile::new_dirty_sessions(),
        )
        .await;

        assert!(!store.unfrozen_sessions().await.unwrap().is_empty());
        assert!(matches!(
            receiver.try_recv(),
            Ok(crate::KernelEvent::SessionsChanged)
        ));
        assert!(matches!(
            receiver.try_recv(),
            Err(tokio::sync::broadcast::error::TryRecvError::Empty)
        ));
    }

    #[tokio::test]
    async fn no_op_scheduler_pass_does_not_emit_sessions_changed() {
        let store = store::SqliteStore::open_in_memory().unwrap();
        for (index, captured_at) in (0_i64..=6).map(|index| (index, index * 30_000)) {
            store
                .insert_frame(traits::NewFrame {
                    captured_at,
                    monitor_index: 0,
                    width: 1920,
                    height: 1080,
                    image_path: format!("frames/{index}.webp"),
                    content_hash: format!("sessions-no-op-{index}"),
                    app_hint: Some("codex".to_string()),
                    window_title: Some("Codex".to_string()),
                    browser_url: None,
                    capture_trigger: None,
                })
                .await
                .unwrap();
        }
        let engine = sessions::SessionEngine::new().unwrap();
        let (events, mut receiver) = tokio::sync::broadcast::channel(8);

        crate::sessions_scheduler::run_scheduler_pass(
            &store,
            &engine,
            200_000,
            &traits::Settings::default(),
            false,
            &events,
            &crate::graph_reconcile::new_dirty_sessions(),
        )
        .await;
        assert!(matches!(
            receiver.try_recv(),
            Ok(crate::KernelEvent::SessionsChanged)
        ));

        crate::sessions_scheduler::run_scheduler_pass(
            &store,
            &engine,
            260_000,
            &traits::Settings::default(),
            false,
            &events,
            &crate::graph_reconcile::new_dirty_sessions(),
        )
        .await;

        assert!(matches!(
            receiver.try_recv(),
            Err(tokio::sync::broadcast::error::TryRecvError::Empty)
        ));
    }
}

pub use capture_health::{
    running_window_ms, CaptureHealthTracker, HEARTBEAT_INTERVAL, RUNNING_WINDOW_FLOOR_MS,
};
pub use capture_loop::{
    ocr_backstop, run_capture_loop, CaptureLoopExit, LoopCtx, PendingDemand, OCR_BACKSTOP_MARGIN_MS,
};
pub use capture_observations::{
    CaptureInterruption, CaptureInterruptionReason, CaptureObservations,
};
pub use events::KernelEvent;
pub use memory_schedule::{parse_week_label, week_label, window_local_dates};

use capture_observations::{CaptureObservation, CaptureObservationBuffer};
pub use capture_supervisor::{
    rebuild_backoff, topology_decision, MonitorEnumerator, TopologyDecision, REBUILD_BACKOFF_MAX,
    REBUILD_BACKOFF_START, REBUILD_STABLE_AFTER,
};
use capture_supervisor::{CaptureHandle, CaptureRuntime, Supervision};
pub use storage_guard::{LOW_DISK_DETAIL, LOW_DISK_RESUME_MARGIN_BYTES};
pub use throttle::RELIEF_COOLDOWN_MS;
pub use traits::{ProbeVerdict, StallClock, StallWatch, STALL_INPUT_FRESH_MS};
pub use worker_pool::process_job;

/// Timeout for one `capture_now` demand end-to-end (the worker ack, then the kernel
/// loop inserting the demanded frame and returning its id). An engineering bound, not a
/// user knob — a mark that can't be serviced this fast is surfaced as an honest failure.
const CAPTURE_NOW_TIMEOUT_MS: u64 = 5_000;

/// A platform idle-time source, injected by the composition root (the kernel forbids
/// `unsafe`, so it can't query Win32 itself). Returns milliseconds since the last user
/// input, or `None` if it can't be determined. Drives idle-triggered vision tagging
/// (`03 §5`).
pub type IdleSource = Arc<dyn Fn() -> Option<u64> + Send + Sync>;

/// Job priority ladder (`03 §5`, amended 2026-12, `06` #161). Priorities are named kernel
/// constants, never settings; the queue claims `ORDER BY priority DESC, id`.
///
/// `embed_text` for a freshly captured frame comes first, so a new frame becomes searchable
/// before any vision backlog, an explicit range request included, is serviced.
pub const PRIO_EMBED_TEXT: i64 = 20;
/// An on-demand `enqueue_vision` (single frame or range) outranks every background lane.
pub const PRIO_VISION_ONDEMAND: i64 = 10;
/// Timer/idle `vision_tag`, every `graph_*`, `session_embed`, `insight_generate` and
/// `session_summarize`. Equal priorities claim in `id` order.
pub const PRIO_BACKGROUND: i64 = 0;
/// Upper bound on frames enqueued for one `enqueue_vision` range request.
const VISION_RANGE_CAP: u32 = 1000;

/// Builds a fresh [`CaptureSource`] from the current [`CaptureConfig`]. Supplied by
/// the composition root so the kernel stays impl-agnostic; called on every
/// `start_capture` so settings changes take effect and `stop` can fully release the
/// OS capture resources by dropping the source.
pub type CaptureFactory = Arc<
    dyn Fn(CaptureConfig, CaptureNowReceiver) -> anyhow::Result<Box<dyn CaptureSource>>
        + Send
        + Sync,
>;

/// Clears the kernel's `pending_demand` slot on drop, so every `capture_now` exit path
/// (including an early `?`/`bail!`) leaves no stale frame-id sender behind to misroute
/// the next demand's frame (`03 §7b`, D8).
struct ClearPendingDemand<'a>(&'a PendingDemand);
impl Drop for ClearPendingDemand<'_> {
    fn drop(&mut self) {
        *self.0.lock().expect("pending demand lock poisoned") = None;
    }
}

/// The orchestrator. Holds the long-lived providers (store, OCR), the capture
/// factory, the event bus, and the live readiness snapshot; starts/stops the
/// capture loop on demand (`capture_control`, `03 §7`).
pub struct Kernel {
    store: Arc<dyn Store>,
    ocr: Arc<dyn OcrProvider>,
    frames_dir: PathBuf,
    events: broadcast::Sender<KernelEvent>,
    readiness: Arc<RwLock<Readiness>>,
    /// The authoritative current-session setup snapshot (`03 §7g`): startup
    /// acquisition progress + honest failures. Updated before every `SetupChanged`
    /// broadcast, so an event handler reading the bus already observes what
    /// [`Kernel::setup_status`] returns.
    setup: RwLock<SetupStatus>,
    capture: Arc<Mutex<Option<CaptureHandle>>>,
    /// Capture intent and its supervisor task (`03 §7k`): present ⇔ the user wants capture
    /// on, including while a lost source is being rebuilt or a display change halted it.
    supervision: Mutex<Option<Supervision>>,
    /// What a (re)build needs, shared with the supervisor task.
    capture_rt: Arc<CaptureRuntime>,
    /// Process-local, privacy-safe controller observations; never a health journal.
    capture_observations: Arc<std::sync::Mutex<CaptureObservationBuffer>>,
    /// Observed capture health and the heartbeat snapshot (`03 §7f.6`, `§9`, A158): memory
    /// only, so `GET /v1/health` never waits on the store or the capture mutex.
    health: Arc<CaptureHealthTracker>,
    /// The 60 s heartbeat task, once [`Kernel::start_health_heartbeat`] ran.
    heartbeat: std::sync::Mutex<Option<JoinHandle<()>>>,
    /// The loaded embedding provider, attached after it finishes loading off the
    /// launch thread (`03 §5`); `None` until [`Kernel::attach_embedder`]. Shared live
    /// with the worker pool so inference can start vision workers first.
    embedder: worker_pool::EmbedderSlot,
    /// The running enrichment worker pool; `None` until workers are started.
    workers: Mutex<Option<worker_pool::WorkerPool>>,
    /// The vision provider, shared live with the worker pool so it can be attached
    /// after the pool is running (`03 §6`). `None` until [`Kernel::attach_inference`].
    vision: worker_pool::VisionSlot,
    /// The answer provider (backs the `ask` command and the optional work-graph
    /// normalization pass); shared live with the worker pool. `None` until attached.
    answer: worker_pool::AnswerSlot,
    /// The running timer/idle vision scheduler; `None` until inference is attached.
    scheduler: Mutex<Option<vision_scheduler::SchedulerHandle>>,
    /// The session segmenter supplied by the composition root. The kernel owns only
    /// the contract; the concrete `sessions` crate remains outside this crate.
    session_segmenter: RwLock<Option<Arc<dyn SessionSegmenter>>>,
    /// The incremental + resumable historical session scheduler. Independent of
    /// capture and enrichment so a failure degrades to no sessions, never lost frames.
    sessions_scheduler: Mutex<Option<sessions_scheduler::SchedulerHandle>>,
    /// The work-graph producer scheduler (`03 §7h.6/.7`). Producer-only: it enqueues
    /// durable graph jobs on idle/on-demand and never touches the capture path. `None`
    /// until [`Kernel::attach_segmenter`] starts it.
    graph_scheduler: Mutex<Option<graph_scheduler::SchedulerHandle>>,
    /// The Ask v2 session-vector producer (`03 §7i.2`, 0.4.5 D11). Like the graph
    /// scheduler it only enqueues durable jobs on a timer, never on the capture path; it
    /// starts with the embedder because session vectors need no other provider.
    session_embed_scheduler: Mutex<Option<session_vectors::SchedulerHandle>>,
    /// The P8 insights producer (`03 §7j.3`, 0.4.5 D10). Store-only: it enqueues one
    /// `insight_generate` job per idle tick and regenerates every typed statement from the
    /// history the store already holds. Never on the capture path.
    insight_scheduler: Mutex<Option<insights::SchedulerHandle>>,
    /// The background session-summary producer (`03 §7e`, amended 2026-12, `06` #162). It
    /// enqueues one bounded `session_summarize` job per idle tick for frozen sessions without
    /// a summary; it starts with inference because the job needs the answer provider.
    session_summary_scheduler: Mutex<Option<session_summaries::SchedulerHandle>>,
    /// Sessions whose background summary failed terminally this process run, shared by the
    /// summary producer and the worker pool's job handler (U8.e: no schema records it).
    session_summary_skip: session_summaries::SkipSet,
    /// Sessions whose graph links may be missing or stale after a session-ownership change.
    /// The sessions scheduler writes it, the graph scheduler drains it in bounded batches
    /// (`crate::graph_reconcile`); process-local memory, never a setting or table.
    dirty_sessions: graph_reconcile::DirtySessions,
    /// Shared gate for the four graph job kinds: set when the graph scheduler starts, so
    /// the worker pool claims graph jobs only while a producer exists (`03 §7h.7`).
    graph_enabled: Arc<AtomicBool>,
    /// Second claim gate: cleared until the sessions historical pass reports complete, so a
    /// stale graph job from a previous process cannot extract frames before their sessions
    /// exist (`06` #43). The graph scheduler flips it once per tick.
    graph_ready: Arc<AtomicBool>,
    /// Kernel-local cluster success marker, shared between the producer loop and the
    /// `graph_cluster` job: a successful pass records the extraction state it covered, and
    /// the scheduler only re-enqueues cluster when that marker is stale. A dead-lettered
    /// cluster job therefore cannot permanently suppress the completion line.
    graph_cluster_progress: Arc<graph_cluster::ClusterProgress>,
    /// The platform idle source, shared live with the graph scheduler so the optional
    /// normalization pass can wait for an idle period (`03 §7h.2`). Filled by
    /// [`Kernel::attach_inference`].
    graph_idle: graph_scheduler::IdleSlot,
    /// System-pressure probe for the enrichment throttle (`03 §5/§8`); injected by the
    /// composition root (the kernel forbids `unsafe`). `None` if the platform probe
    /// couldn't be built — the throttle then stays off.
    pressure_probe: RwLock<Option<Arc<dyn PressureProbe>>>,
    /// The level-2 memory-relief hook — the inference supervisor, so a machine that is out
    /// of memory gets the resident model's VRAM/RAM back even while the idle backfill is
    /// asking for keep-warm (`03 §5/§6`). Injected by the composition root beside the
    /// `BackfillControl` attach; `None` when there is no sidecar to release (tests, or a
    /// future embeddings-only setup), in which case level 2 pauses lanes and nothing more.
    pressure_relief: Arc<RwLock<Option<Arc<dyn PressureRelief>>>>,
    /// Current throttle level (`0` Normal / `1` High / `2` Sustained), shared live with
    /// the worker pool so a level change reaches running workers without a pool restart.
    /// Stays `0` whenever the throttle is disabled.
    throttle_level: Arc<AtomicU8>,
    /// Unix ms until which background `vision_tag` (and `session_summarize`) claims stay
    /// closed after a level-2 relief released the model (`03 §5`, `06` #161). Written by the
    /// governor, read by the worker pool on every claim; `0` = no cooldown.
    relief_cooldown_until_ms: Arc<AtomicI64>,
    /// The level-2 `embed_text` concurrency floor (clamped `>= 1`), shared live with both
    /// the worker pool (which reads it) and the governor (which rewrites it from settings
    /// each tick) so a floor edit hot-applies seamlessly, like the thresholds/dwells.
    throttle_embed_text_floor: Arc<AtomicUsize>,
    /// Latest throttle status (level + last pressure sample), cached for the
    /// `get_throttle_status` command and the `throttle_changed` event.
    throttle_status: Arc<RwLock<ThrottleStatus>>,
    /// The running throttle governor loop; `None` when the throttle is disabled.
    throttle: Mutex<Option<throttle::ThrottleHandle>>,
    /// One-shot slot handing a demanded frame's `frame_id` back to a waiting
    /// `capture_now` caller; shared into every capture loop's `LoopCtx` (`03 §7b`, D8).
    pending_demand: PendingDemand,
    /// Serializes `capture_now` demands so two rapid mark presses each complete fully
    /// (one frame + one mark each) instead of racing the single `pending_demand` slot.
    capture_now_gate: Mutex<()>,
    /// The `file-only` settings (`03 §8`, 0.4.5 D6), loaded once at startup from
    /// `advanced.toml`. Defaults until the composition root injects the parsed file, so a
    /// bare [`Kernel::new`] (tests) behaves exactly like a default install.
    advanced: Arc<RwLock<AdvancedConfig>>,
}

impl Kernel {
    /// Wires the orchestrator. `initial_readiness` carries the `db` status the
    /// composition root already resolved; `capture` starts `Disabled` (off until
    /// the user starts it — privacy-first, recorded in `07`).
    pub fn new(
        store: Arc<dyn Store>,
        ocr: Arc<dyn OcrProvider>,
        capture_factory: CaptureFactory,
        frames_dir: PathBuf,
        initial_readiness: Readiness,
    ) -> Self {
        Self::new_inner(
            store,
            ocr,
            None,
            capture_factory,
            frames_dir,
            initial_readiness,
        )
    }

    /// Builds a kernel whose OCR dependency is known unavailable. The app can keep
    /// running, but `start_capture` fails before opening WGC so it never creates
    /// misleading empty OCR rows.
    pub fn new_with_ocr_unavailable(
        store: Arc<dyn Store>,
        ocr: Arc<dyn OcrProvider>,
        capture_factory: CaptureFactory,
        frames_dir: PathBuf,
        initial_readiness: Readiness,
        reason: String,
    ) -> Self {
        Self::new_inner(
            store,
            ocr,
            Some(reason),
            capture_factory,
            frames_dir,
            initial_readiness,
        )
    }

    fn new_inner(
        store: Arc<dyn Store>,
        ocr: Arc<dyn OcrProvider>,
        ocr_unavailable: Option<String>,
        capture_factory: CaptureFactory,
        frames_dir: PathBuf,
        mut initial_readiness: Readiness,
    ) -> Self {
        initial_readiness.capture = ComponentReadiness {
            status: ComponentStatus::Disabled,
            detail: Some("not started".to_string()),
        };
        let (events, _rx) = broadcast::channel(256);
        let readiness = Arc::new(RwLock::new(initial_readiness));
        let capture = Arc::new(Mutex::new(None));
        let capture_observations = Arc::new(std::sync::Mutex::new(CaptureObservationBuffer::new(
            worker_pool::now_ms(),
        )));
        let health = Arc::new(CaptureHealthTracker::new());
        let pending_demand: PendingDemand = Arc::new(std::sync::Mutex::new(None));
        let advanced = Arc::new(RwLock::new(AdvancedConfig::default()));
        let capture_rt = Arc::new(CaptureRuntime::new(
            store.clone(),
            ocr.clone(),
            ocr_unavailable,
            capture_factory,
            frames_dir.clone(),
            events.clone(),
            readiness.clone(),
            advanced.clone(),
            capture.clone(),
            capture_observations.clone(),
            health.clone(),
            pending_demand.clone(),
        ));
        Self {
            store,
            ocr,
            frames_dir,
            events,
            readiness,
            setup: RwLock::new(SetupStatus::default()),
            capture,
            supervision: Mutex::new(None),
            capture_rt,
            capture_observations,
            health,
            heartbeat: std::sync::Mutex::new(None),
            embedder: Arc::new(RwLock::new(None)),
            workers: Mutex::new(None),
            vision: Arc::new(RwLock::new(None)),
            answer: Arc::new(RwLock::new(None)),
            scheduler: Mutex::new(None),
            session_segmenter: RwLock::new(None),
            sessions_scheduler: Mutex::new(None),
            graph_scheduler: Mutex::new(None),
            session_embed_scheduler: Mutex::new(None),
            insight_scheduler: Mutex::new(None),
            session_summary_scheduler: Mutex::new(None),
            session_summary_skip: session_summaries::new_skip_set(),
            dirty_sessions: graph_reconcile::new_dirty_sessions(),
            graph_enabled: Arc::new(AtomicBool::new(false)),
            graph_ready: Arc::new(AtomicBool::new(false)),
            graph_cluster_progress: Arc::new(graph_cluster::ClusterProgress::new()),
            graph_idle: Arc::new(std::sync::RwLock::new(None)),
            pressure_probe: RwLock::new(None),
            pressure_relief: Arc::new(RwLock::new(None)),
            throttle_level: Arc::new(AtomicU8::new(0)),
            relief_cooldown_until_ms: Arc::new(AtomicI64::new(0)),
            // Min clamp; the real value is written from settings by `start_workers` and the
            // governor before it's ever consulted (only at level 2).
            throttle_embed_text_floor: Arc::new(AtomicUsize::new(1)),
            throttle_status: Arc::new(RwLock::new(ThrottleStatus {
                enabled: false,
                level: 0,
                sample: None,
                gpu_monitored: false,
                mem_monitored: false,
            })),
            throttle: Mutex::new(None),
            pending_demand,
            capture_now_gate: Mutex::new(()),
            advanced,
        }
    }

    /// Injects the parsed `advanced.toml` (`03 §8`, 0.4.5 D6). Called once by the
    /// composition root at startup; the kernel then serves those values for its lifetime
    /// (file-only knobs apply on app restart, unlike the `UI` keys it re-reads per use).
    pub fn set_advanced_config(&self, advanced: AdvancedConfig) {
        *self
            .advanced
            .write()
            .expect("advanced config lock poisoned") = advanced;
    }

    /// The live `file-only` settings snapshot.
    pub fn advanced_config(&self) -> AdvancedConfig {
        self.advanced
            .read()
            .expect("advanced config lock poisoned")
            .clone()
    }

    /// Subscribe to the kernel event bus (the composition root forwards these to
    /// Tauri events).
    pub fn subscribe(&self) -> broadcast::Receiver<KernelEvent> {
        self.events.subscribe()
    }

    /// The current readiness snapshot (backs the `get_readiness` command).
    pub fn readiness(&self) -> Readiness {
        self.readiness
            .read()
            .expect("readiness lock poisoned")
            .clone()
    }

    /// The authoritative setup snapshot (backs the `get_setup_status` command,
    /// `03 §7g`). The whole snapshot is also broadcast on every change, and its
    /// `revision` lets the UI discard a snapshot that arrives late.
    pub fn setup_status(&self) -> SetupStatus {
        self.setup.read().expect("setup lock poisoned").clone()
    }

    /// Registers one setup operation's current step and broadcasts the **whole**
    /// updated snapshot as [`KernelEvent::SetupChanged`] (`setup_changed`,
    /// `03 §7g`). The snapshot is updated *before* the event is sent, so a
    /// subscriber's handler observes exactly what [`Kernel::setup_status`] returns;
    /// `revision` increases by exactly one per call; the steps stay sorted by
    /// `SetupOperation`'s `Ord` and a change to one operation never overwrites
    /// another's; error text has every URL query string redacted (signed CDN
    /// parameters must never reach the UI).
    pub fn set_setup_step(&self, step: SetupStep) {
        let snapshot = {
            let mut status = self.setup.write().expect("setup lock poisoned");
            if !apply_setup_step(&mut status, step) {
                return;
            }
            status.clone()
        };
        let _ = self.events.send(KernelEvent::SetupChanged(snapshot));
    }

    /// Controller intent (`03 §7k`): the user wants capture on — also while the supervisor
    /// recovers a lost source or is halted after a display change. Drives Start/Stop toggles;
    /// [`Kernel::is_capturing`] says whether a loop is running right now.
    pub fn capture_intent(&self) -> bool {
        self.health.intent()
    }

    /// Whether the capture loop is currently running.
    pub async fn is_capturing(&self) -> bool {
        self.capture.lock().await.is_some()
    }

    /// The `GET /v1/health` document (`03 §7c`, `§7f.6`), assembled from process memory only:
    /// live capture counters plus the last heartbeat snapshot. Never touches the store, the
    /// capture mutex, the frames directory, capture or inference, so it answers while any of
    /// them is wedged. `version`/`uptime_secs` come from the caller (the API host owns them).
    pub fn health_status(&self, version: String, uptime_secs: u64) -> traits::HealthStatus {
        self.health
            .health_status(version, uptime_secs, worker_pool::now_ms())
    }

    /// The live health tracker, for the storage sweep to record measured frame bytes (A166).
    pub fn health_tracker(&self) -> Arc<CaptureHealthTracker> {
        self.health.clone()
    }

    /// Starts the 60 s capture heartbeat (`03 §9`, A158), idempotent. It runs for the rest of
    /// the kernel's life, whether or not capture is on: it closes the counter window, logs one
    /// `info` line while capture intent is on, and refreshes the health snapshot with one store
    /// read plus `disk`'s free-space probe of the app-data directory. Called by the composition
    /// root inside the async runtime (like [`Kernel::reconfigure_throttle`]).
    pub fn start_health_heartbeat(&self, disk: Option<Arc<dyn traits::DiskProbe>>) {
        let mut slot = self.heartbeat.lock().expect("heartbeat slot poisoned");
        if slot.is_some() {
            return;
        }
        let data_dir = self
            .frames_dir
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| self.frames_dir.clone());
        let low_disk = Arc::new(storage_guard::LowDiskGuard {
            tracker: self.health.clone(),
            readiness: self.readiness.clone(),
            events: self.events.clone(),
            advanced: self.advanced.clone(),
        });
        let ctx = capture_health::HeartbeatCtx {
            tracker: self.health.clone(),
            store: self.store.clone(),
            disk,
            data_dir,
            low_disk: Some(low_disk),
        };
        *slot = Some(tokio::spawn(capture_health::run_heartbeat(ctx)));
    }

    /// Read current controller intent and bounded capture observations together.
    /// This does not consult frames, start capture, or call any provider/inference.
    /// `true` means the user wants capture on (`capture_enabled`, `03 §7f.6`: controller intent
    /// only) — also while the supervisor rebuilds a lost source — never that capture is
    /// healthy.
    pub async fn capture_observations(
        &self,
        from: i64,
        to: i64,
    ) -> anyhow::Result<(bool, CaptureObservations)> {
        anyhow::ensure!(from < to, "invalid capture observation window");
        // Under the capture lock, so a start/stop transition is never seen half-applied.
        let _capture = self.capture.lock().await;
        let observations = self
            .capture_observations
            .lock()
            .expect("capture observations lock poisoned")
            .snapshot(from, to);
        Ok((self.health.intent(), observations))
    }

    fn observe_capture(&self, observation: CaptureObservation) {
        self.capture_observations
            .lock()
            .expect("capture observations lock poisoned")
            .record(worker_pool::now_ms(), observation);
    }

    /// Injects the monitor enumerator the capture supervisor uses to apply the
    /// explicit-selection topology rule on a rebuild (`03 §7k`). The composition root passes
    /// `capture::enumerate_monitors`; without one, rebuilds use the factory's own selection.
    pub fn set_monitor_enumerator(&self, enumerator: MonitorEnumerator) {
        *self
            .capture_rt
            .monitors
            .write()
            .expect("monitor enumerator lock poisoned") = Some(enumerator);
    }

    /// Starts capture (idempotent — a no-op while intent is already on, including while the
    /// supervisor is recovering a lost source). Loads settings, builds the capture source via
    /// the factory, spawns the loop and its supervisor (`03 §7k`); flips `capture` readiness
    /// Initializing → Ready (or Unavailable on failure). A failed first build leaves intent
    /// off and returns the error.
    pub async fn start_capture(&self) -> anyhow::Result<()> {
        let mut supervision = self.supervision.lock().await;
        if supervision.is_some() {
            return Ok(());
        }
        let (signal_tx, signal_rx) = mpsc::unbounded_channel();
        let run = {
            let mut guard = self.capture.lock().await;
            match self
                .capture_rt
                .build_and_install(&mut guard, false, &signal_tx)
                .await
            {
                Ok(run) => run,
                Err(capture_supervisor::BuildFailure::Failed(e)) => return Err(e),
                // A first build never applies the topology rule.
                Err(capture_supervisor::BuildFailure::Halt(detail)) => {
                    return Err(anyhow::anyhow!(detail))
                }
            }
        };
        let (cancel_tx, cancel_rx) = watch::channel(false);
        let join = tokio::spawn(capture_supervisor::supervise(
            self.capture_rt.clone(),
            run,
            signal_rx,
            signal_tx,
            cancel_rx,
        ));
        *supervision = Some(Supervision {
            cancel: cancel_tx,
            join,
        });
        drop(supervision);
        tracing::info!("capture started");
        Ok(())
    }

    /// Stops capture (idempotent): cancels supervision (also mid-backoff or mid-rebuild),
    /// signals the loop, waits for it to drop the capture source (releasing OS resources), and
    /// flips `capture` → Disabled. The `CaptureStopped` observation is recorded only when a
    /// live capture handle existed; a no-handle stop (nothing running, or a recovery that had
    /// no source yet) is a pure no-op for observations and must not relabel an
    /// already-observed worker error.
    pub async fn stop_capture(&self) {
        let mut supervision = self.supervision.lock().await;
        let outcome = match supervision.take() {
            Some(s) => {
                let _ = s.cancel.send(true);
                match s.join.await {
                    Ok(outcome) => outcome,
                    Err(e) => {
                        tracing::warn!(error = %e, "capture supervisor join failed");
                        // Never leave a handle behind a dead supervisor.
                        let handle = self.capture.lock().await.take();
                        capture_supervisor::StopOutcome {
                            had_handle: handle.is_some(),
                            join_failed: true,
                        }
                    }
                }
            }
            None => capture_supervisor::StopOutcome::default(),
        };
        self.health.intent_off();
        drop(supervision);
        if outcome.had_handle {
            // Only a stop with a live capture task is an observed stop (`03 §7f.2`/`§7f.6`).
            self.observe_capture(CaptureObservation::Interrupted(
                CaptureInterruptionReason::CaptureStopped,
            ));
            if outcome.join_failed {
                self.observe_capture(CaptureObservation::Interrupted(
                    CaptureInterruptionReason::WorkerError,
                ));
            }
            // The loop has joined — no `recognize` is in flight. Notify the OCR provider so
            // the UIA composite can disconnect its client and release Chromium/Electron apps
            // from accessibility mode. Only fires when a handle existed, so an idempotent stop
            // of already-stopped capture doesn't churn a respawn.
            self.ocr.on_capture_stopped();
        }
        self.set_capture_readiness(ComponentStatus::Disabled, None);
        tracing::info!("capture stopped");
    }

    /// Re-applies capture/privacy/storage settings by restarting capture while intent is on
    /// (`03 §7k`: also while the supervisor is recovering, or halted after a display change
    /// under an explicit selection — re-selecting monitors is how the user resumes).
    /// `start_capture` snapshots `CaptureConfig` (incl. `privacy.excluded_apps`) into the
    /// capture source at start, so without this a settings change silently waits for the next
    /// manual capture start; `set_settings` calls this whenever the derived [`CaptureConfig`]
    /// changes. A no-op when intent is off — it never *starts* capture the user had stopped.
    ///
    /// The stop+start is **not atomic**: it releases the intent lock between the two halves,
    /// and Tauri 2 async commands run concurrently, so a user-initiated `stop_capture` landing
    /// in that gap would be undone by the trailing `start_capture`. Each half is individually
    /// idempotent, which bounds the damage to an unwanted restart (never corruption). The
    /// residual risk is **accepted**: the window is sub-millisecond and the only caller is
    /// `set_settings`, while the UI surfaces no affordance to fire a save and a Stop
    /// simultaneously.
    pub async fn reload_capture(&self) -> anyhow::Result<()> {
        if self.supervision.lock().await.is_none() {
            return Ok(());
        }
        self.stop_capture().await;
        self.start_capture().await
    }

    /// Demands one capture **now**, bypassing the diff gate, and returns the stored
    /// frame's id (mark-this-moment, `03 §7b`, D8). The privacy gate still applies in the
    /// capture source (a locked screen / our own window / an excluded app is refused with
    /// an honest reason). Errors — surfaced to the user, never a silent no-op — if capture
    /// is off, the worker is gone, or the demand times out.
    ///
    /// `capture_now_gate` serializes demands so two rapid mark presses each complete
    /// fully (one guaranteed frame each) rather than racing the single `pending_demand`
    /// slot. The capture slot lock is released before awaiting, so a demand never blocks
    /// `stop_capture`.
    pub async fn capture_now(&self) -> anyhow::Result<i64> {
        let _serialize = self.capture_now_gate.lock().await;

        // Clone the live session's demand sender, then drop the capture lock before await.
        let sender = {
            let guard = self.capture.lock().await;
            match guard.as_ref() {
                Some(h) => h.capture_now.clone(),
                None => anyhow::bail!("capture is off"),
            }
        };
        // Low disk (A166): the loop stores nothing, so say so instead of timing out (`03 §7b`:
        // a capture_now that inserts nothing surfaces the reason, never a silent no-op).
        if self.health.low_disk() {
            anyhow::bail!("low disk space");
        }

        // Register the frame-id return slot before issuing the demand so the loop can fire
        // it the instant the demanded frame is inserted.
        let (frame_tx, frame_rx) = oneshot::channel::<i64>();
        *self
            .pending_demand
            .lock()
            .expect("pending demand lock poisoned") = Some(frame_tx);

        // Guard so every early return clears the slot (a stale sender would misroute the
        // next demand's frame id).
        let clear_on_drop = ClearPendingDemand(&self.pending_demand);

        let (ack_tx, ack_rx) = oneshot::channel::<anyhow::Result<()>>();
        if sender
            .send(CaptureNowRequest { ack: ack_tx })
            .await
            .is_err()
        {
            anyhow::bail!("capture stopped");
        }

        let timeout = std::time::Duration::from_millis(CAPTURE_NOW_TIMEOUT_MS);
        // 1. The worker acks once the demanded frame is queued (or denies with a reason).
        match tokio::time::timeout(timeout, ack_rx).await {
            Ok(Ok(Ok(()))) => {}
            Ok(Ok(Err(reason))) => return Err(reason),
            // Sender dropped (capture stopped mid-flight) or timed out → honest failure.
            Ok(Err(_)) => anyhow::bail!("capture stopped"),
            Err(_) => anyhow::bail!("capture timed out"),
        }
        // 2. Then the kernel loop hands back the inserted frame's id.
        let frame_id = match tokio::time::timeout(timeout, frame_rx).await {
            Ok(Ok(id)) => id,
            Ok(Err(_)) => anyhow::bail!("captured frame was dropped before it could be marked"),
            Err(_) => anyhow::bail!("capture timed out"),
        };
        drop(clear_on_drop); // slot already emptied by the loop's take(); keep it tidy
        Ok(frame_id)
    }

    /// Creates a mark (`03 §7b`, D8). Exactly one source: an existing `frame_id`, or
    /// `capture_now = true` to capture the current screen past the diff gate first. A
    /// `capture_now` failure inserts **nothing** (no orphan mark). One demand → one mark.
    pub async fn add_mark(
        &self,
        frame_id: Option<i64>,
        capture_now: bool,
        note: Option<String>,
    ) -> anyhow::Result<i64> {
        let target = match (frame_id, capture_now) {
            (Some(id), false) => id,
            (None, true) => self.capture_now().await?,
            _ => anyhow::bail!("add_mark needs exactly one of frame_id or capture_now"),
        };
        self.store
            .insert_mark(target, worker_pool::now_ms(), note)
            .await
    }

    fn set_capture_readiness(&self, status: ComponentStatus, detail: Option<String>) {
        set_capture_readiness(&self.readiness, &self.events, status, detail);
    }

    /// Attaches the loaded embedding provider: lights up the store's vector arm and
    /// starts the worker pool (`03 §5`). The composition root calls this once the
    /// fastembed model has loaded off the launch thread — independent of capture, so
    /// the queue's backlog drains in the background (`02 §5`).
    pub async fn attach_embedder(&self, embedder: Arc<dyn EmbeddingProvider>) {
        self.store.set_embedder(embedder.clone());
        *self.embedder.write().expect("embedder slot lock") = Some(embedder);
        self.set_embed_readiness(ComponentStatus::Ready, None);
        self.start_session_embed_scheduler().await;
        // The insights pass needs no model at all (`03 §7j.1`), so it starts here beside the
        // other store-backed producers rather than with a provider-gated lane.
        self.start_insight_scheduler().await;
        self.reconfigure_enrichment().await;
    }

    /// Starts the bounded enrichment worker pool (idempotent — a no-op if already
    /// running or if no provider-backed lane is available). Runs the startup stale-job
    /// sweep first so a prior run's interrupted jobs are requeued (`03 §6`).
    pub async fn start_workers(&self) {
        let mut guard = self.workers.lock().await;
        if guard.is_some() {
            return;
        }
        let advanced = self.advanced_config();
        let embedder_ready = self.embedder.read().expect("embedder slot lock").is_some();
        let vision_ready = self.vision.read().expect("vision slot lock").is_some();
        // An attached embedder backs both `embed_text` (when its setting is on) and Ask v2's
        // `session_embed`, which has no settings toggle (0.4.5 D6/D11) — so it is a worker
        // lane on its own. Each kind stays slot- and throttle-gated inside `claim_kinds`.
        // The work-graph lane is model-free (`03 §7h.7`): once its producer exists, the
        // pool runs even with no embedder or inference provider attached, so extraction,
        // linking, clustering and backfill drain independently of the model lanes.
        let graph_enabled = self.graph_enabled.load(Ordering::Relaxed);
        if !embedder_ready && !vision_ready && !graph_enabled {
            tracing::debug!("start_workers: no provider-backed worker lanes available");
            return;
        }
        // With no worker live yet, every `running` job is stale (`03 §6`).
        match self.store.reset_stale_running_jobs(0).await {
            Ok(n) if n > 0 => tracing::info!(requeued = n, "startup sweep requeued stale jobs"),
            Ok(_) => {}
            Err(e) => tracing::warn!(error = %e, "startup sweep failed"),
        }
        // `frames.image_path` is stored relative to the app-data root (`frames/…`).
        let data_dir = self
            .frames_dir
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| self.frames_dir.clone());
        let pool = worker_pool::WorkerPool::spawn(worker_pool::Shared {
            store: self.store.clone(),
            embedder: self.embedder.clone(),
            vision: self.vision.clone(),
            enable_embed_text: advanced.enrich.embed_text,
            active_jobs: Arc::new(std::sync::Mutex::new(HashSet::new())),
            data_dir,
            events: self.events.clone(),
            concurrency: advanced.enrich.worker_concurrency.max(1) as usize,
            throttle_level: self.throttle_level.clone(),
            relief_cooldown_until_ms: self.relief_cooldown_until_ms.clone(),
            claim_lock: Arc::new(tokio::sync::Mutex::new(())),
            summary_running: Arc::new(AtomicBool::new(false)),
            summary_skip: self.session_summary_skip.clone(),
            embed_text_floor: {
                // Seed the shared floor from settings; the governor keeps it current per tick.
                self.throttle_embed_text_floor.store(
                    advanced.throttle.embed_text_floor.max(1) as usize,
                    Ordering::Relaxed,
                );
                self.throttle_embed_text_floor.clone()
            },
            active_embed_text: Arc::new(AtomicUsize::new(0)),
            graph_enabled: self.graph_enabled.clone(),
            graph_ready: self.graph_ready.clone(),
            answer: self.answer.clone(),
            cluster_progress: self.graph_cluster_progress.clone(),
        });
        *guard = Some(pool);
        tracing::info!("enrichment workers started");
    }

    /// Stops the worker pool (idempotent), waiting for in-flight jobs to finish.
    pub async fn stop_workers(&self) {
        let pool = self.workers.lock().await.take();
        if let Some(pool) = pool {
            pool.shutdown().await;
            tracing::info!("enrichment workers stopped");
        }
    }

    /// Re-reads enrichment settings and restarts the worker pool so lane toggles and
    /// concurrency changes take effect without an app restart.
    pub async fn reconfigure_enrichment(&self) {
        self.stop_workers().await;
        self.start_workers().await;
    }

    /// Sets the `embed_model` readiness and broadcasts the change (`03 §7`).
    pub fn set_embed_readiness(&self, status: ComponentStatus, detail: Option<String>) {
        let snapshot = {
            let mut r = self.readiness.write().expect("readiness lock poisoned");
            r.embed_model = ComponentReadiness { status, detail };
            r.clone()
        };
        let _ = self.events.send(KernelEvent::ReadinessChanged(snapshot));
    }

    /// Attaches the inference providers (`03 §6`): the vision provider lights up the
    /// `vision_tag` worker path via the shared slot (no pool restart needed), the
    /// answer provider backs the `ask` command, and the timer/idle vision scheduler
    /// starts. The composition root calls this once the sidecar binary + default model
    /// are resolved off the launch thread.
    pub async fn attach_inference(
        &self,
        vision: Arc<dyn VisionProvider>,
        answer: Arc<dyn AnswerProvider>,
        idle: Option<IdleSource>,
        backfill: Option<Arc<dyn BackfillControl>>,
    ) {
        *self.vision.write().expect("vision slot lock") = Some(vision);
        *self.answer.write().expect("answer slot lock") = Some(answer);
        // Latch the platform idle source for the work-graph scheduler too (`03 §7h.2`):
        // the optional normalization pass waits for idle time; no new setting gates it.
        if idle.is_some() {
            let mut slot = self.graph_idle.write().expect("graph idle slot lock");
            *slot = idle.clone();
        }
        self.start_workers().await;
        self.start_vision_scheduler(idle, backfill).await;
        self.start_session_summary_scheduler().await;
        tracing::info!("inference providers attached");
    }

    /// Starts the background session-summary producer (idempotent, `03 §7e`, `06` #162). It
    /// reads the answer slot, the platform idle slot, the throttle level and the relief
    /// cooldown on every tick, so starting it once beside inference is enough.
    async fn start_session_summary_scheduler(&self) {
        let mut guard = self.session_summary_scheduler.lock().await;
        if guard.is_none() {
            *guard = Some(session_summaries::spawn(
                self.store.clone(),
                session_summaries::ProducerGates {
                    throttle_level: self.throttle_level.clone(),
                    idle: self.graph_idle.clone(),
                    answer: self.answer.clone(),
                    relief_cooldown_until_ms: self.relief_cooldown_until_ms.clone(),
                    skip: self.session_summary_skip.clone(),
                },
            ));
            tracing::info!("session summary scheduler started");
        }
    }

    /// Stops the background session-summary producer (idempotent). Like the other producers,
    /// the app relies on the handle's `Drop` at process exit; this is the graceful path.
    pub async fn stop_session_summary_scheduler(&self) {
        if let Some(handle) = self.session_summary_scheduler.lock().await.take() {
            handle.stop().await;
            tracing::info!("session summary scheduler stopped");
        }
    }

    /// The attached answer provider, if any (backs the `ask` command).
    pub async fn answer_provider(&self) -> Option<Arc<dyn AnswerProvider>> {
        self.answer.read().expect("answer slot lock").clone()
    }

    /// Attaches the pure session engine and starts its independent background
    /// scheduler. Idempotent: the first provider remains authoritative for the run.
    pub async fn attach_segmenter(&self, segmenter: Arc<dyn SessionSegmenter>) {
        {
            let mut slot = self
                .session_segmenter
                .write()
                .expect("session segmenter slot lock poisoned");
            if slot.is_some() {
                return;
            }
            *slot = Some(segmenter.clone());
        }

        let mut scheduler = self.sessions_scheduler.lock().await;
        if scheduler.is_none() {
            *scheduler = Some(sessions_scheduler::spawn(
                self.store.clone(),
                segmenter,
                self.throttle_level.clone(),
                self.events.clone(),
                self.dirty_sessions.clone(),
            ));
            tracing::info!("sessions scheduler started");
        }
        drop(scheduler);

        // The work-graph producers start with the session engine (`03 §7h.7`): the graph
        // depends on sessions for linking, and its jobs are model-free, so this is the
        // one attachment point that must not wait for the inference sidecar.
        let mut graph_scheduler = self.graph_scheduler.lock().await;
        if graph_scheduler.is_none() {
            *graph_scheduler = Some(graph_scheduler::spawn(
                self.store.clone(),
                graph_scheduler::GraphClaimGates {
                    enabled: self.graph_enabled.clone(),
                    ready: self.graph_ready.clone(),
                },
                self.throttle_level.clone(),
                self.graph_idle.clone(),
                self.answer.clone(),
                self.graph_cluster_progress.clone(),
                self.dirty_sessions.clone(),
            ));
            tracing::info!("graph scheduler started");
        }
        drop(graph_scheduler);
        // The graph lane is now enabled; start the pool so backfill can drain even when
        // no embedder or inference provider has attached yet (`03 §7h.7`).
        self.start_workers().await;
        // Insights are store-only (`03 §7j.1`), so they must not wait for a model: this is
        // the first attachment point that exists on a provider-less machine. Idempotent, so
        // a run that also attaches an embedder starts it exactly once.
        self.start_insight_scheduler().await;
    }

    /// Stops the sessions scheduler (idempotent). Called on application shutdown.
    pub async fn stop_sessions_scheduler(&self) {
        if let Some(handle) = self.sessions_scheduler.lock().await.take() {
            handle.stop().await;
            tracing::info!("sessions scheduler stopped");
        }
    }

    /// Stops the work-graph producer scheduler (idempotent) and closes the graph claim
    /// gate so the worker pool stops claiming graph jobs. Available for a graceful
    /// shutdown; the app currently does not call it and relies on the scheduler handle's
    /// `Drop` at process exit instead.
    pub async fn stop_graph_scheduler(&self) {
        if let Some(handle) = self.graph_scheduler.lock().await.take() {
            handle.stop().await;
            self.graph_enabled.store(false, Ordering::Relaxed);
            tracing::info!("graph scheduler stopped");
        }
    }

    /// Starts the Ask v2 session-vector producer (idempotent, `03 §7i.2`). It needs only the
    /// embedder, and it enqueues one bounded `session_embed` job per idle tick while the
    /// backlog is non-empty, so starting it beside the embedder is enough.
    async fn start_session_embed_scheduler(&self) {
        let mut guard = self.session_embed_scheduler.lock().await;
        if guard.is_none() {
            *guard = Some(session_vectors::spawn(
                self.store.clone(),
                self.throttle_level.clone(),
            ));
            tracing::info!("session embed scheduler started");
        }
    }

    /// Stops the Ask v2 session-vector producer (idempotent). Called on shutdown.
    pub async fn stop_session_embed_scheduler(&self) {
        if let Some(handle) = self.session_embed_scheduler.lock().await.take() {
            handle.stop().await;
            tracing::info!("session embed scheduler stopped");
        }
    }

    /// Starts the P8 insights producer (idempotent, `03 §7j.3`). It needs only the store and
    /// the platform idle source — which inference fills into the shared slot later, so an
    /// empty slot simply means "wait" — and enqueues one `insight_generate` job per idle
    /// tick. Starting it beside the other store-only producers is enough; no model provider
    /// gates it (`03 §7j.1`: the pass is heuristic).
    async fn start_insight_scheduler(&self) {
        let mut guard = self.insight_scheduler.lock().await;
        if guard.is_none() {
            *guard = Some(insights::spawn(
                self.store.clone(),
                self.throttle_level.clone(),
                self.graph_idle.clone(),
            ));
            tracing::info!("insight scheduler started");
        }
    }

    /// Stops the insights producer (idempotent). Called on shutdown.
    pub async fn stop_insight_scheduler(&self) {
        if let Some(handle) = self.insight_scheduler.lock().await.take() {
            handle.stop().await;
            tracing::info!("insight scheduler stopped");
        }
    }

    /// Regenerates the typed insights on demand (`03 §7j.3`, the P9 seam): enqueues one
    /// `insight_generate` job unless one is already queued, so a burst of requests cannot
    /// stack passes. Best-effort by design — the queue's own backoff and dead-letter bound a
    /// failing pass, and a producer must never fail the caller that asked for a refresh.
    /// Never called on the capture path.
    pub async fn request_insights_generation(&self) {
        insights::enqueue_on_demand(self.store.as_ref()).await;
    }

    /// Enqueues deferred vision tagging for a frame or a time range (`enqueue_vision`,
    /// `03 §5/§7`). On-demand, so it is the one path that may tag without a timer/idle
    /// trigger. Returns how many `vision_tag` jobs were enqueued. A single frame is
    /// always (re)tagged; a range tags only its still-untagged frames.
    pub async fn enqueue_vision(&self, target: VisionTarget) -> anyhow::Result<u64> {
        let ids = match target {
            VisionTarget::Frame { frame_id } => vec![frame_id],
            VisionTarget::Range { start, end } => {
                self.store
                    .untagged_frame_ids(VISION_RANGE_CAP, Some((start, end)))
                    .await?
            }
        };
        let mut count = 0u64;
        for frame_id in ids {
            let job = NewJob {
                kind: JobKind::VisionTag,
                frame_id: Some(frame_id),
                priority: PRIO_VISION_ONDEMAND,
                max_attempts: 3,
                not_before: 0,
            };
            match self.store.enqueue_job(job).await {
                Ok(_) => count += 1,
                Err(e) => tracing::warn!(frame_id, error = %e, "enqueue_vision: enqueue failed"),
            }
        }
        tracing::info!(count, "enqueue_vision enqueued vision_tag jobs");
        // Push fresh queue counts so the tray/quick-menu "Start/Stop vision tagging" label
        // flips immediately (0.3.2 PR3) instead of waiting for a worker to complete a job —
        // the only other JobProgress source is `worker_pool::emit_progress`.
        self.emit_job_progress().await;
        Ok(count)
    }

    /// Cancels all `pending` `vision_tag` jobs — the tray/quick-menu "Stop vision tagging"
    /// action (0.3.2 PR3; `03 §7d`). A `running` job is left to finish (no lease to
    /// revoke), so the label honestly stays "Stop" until it drains. Returns how many were
    /// cancelled and broadcasts refreshed queue counts.
    pub async fn cancel_vision(&self) -> anyhow::Result<u64> {
        let count = self.store.cancel_pending_vision_jobs().await?;
        tracing::info!(count, "cancel_vision removed pending vision_tag jobs");
        self.emit_job_progress().await;
        Ok(count)
    }

    /// Broadcasts current queue counts as [`KernelEvent::JobProgress`] (best-effort: a
    /// failed stats read logs and skips the emit). Shared by the on-demand vision
    /// enqueue/cancel paths so their label state stays live without a worker tick.
    async fn emit_job_progress(&self) {
        match self.store.job_stats().await {
            Ok(stats) => {
                let _ = self.events.send(KernelEvent::JobProgress(stats));
            }
            Err(e) => tracing::warn!(error = %e, "emit_job_progress: job_stats read failed"),
        }
    }

    /// Records a sidecar lifecycle transition: maps it onto `sidecar` readiness and
    /// re-broadcasts both the readiness change and the raw status (`sidecar_status`,
    /// `03 §6/§7`). The composition root bridges the supervisor's status channel here.
    pub fn emit_sidecar_status(&self, status: SidecarStatus) {
        let (component, detail) = sidecar_component(&status);
        let state = status.state;
        // A lane's model reached `Ready`, so whatever that lane's last download failure
        // was, it no longer stands — e.g. the user switched to a tier already on disk,
        // which resolves without the downloader and would otherwise leave a stale
        // "Setup failed" until restart (`03 §7g`, PR #146 review).
        if state == SidecarState::Ready {
            if let Some(lane) = status.lane {
                self.clear_failed_lane_step(lane);
            }
        }
        let snapshot = {
            let mut r = self.readiness.write().expect("readiness lock poisoned");
            r.sidecar = ComponentReadiness {
                status: component,
                detail,
            };
            r.clone()
        };
        let _ = self.events.send(KernelEvent::ReadinessChanged(snapshot));
        let _ = self.events.send(KernelEvent::SidecarStatus(status));
        if state == SidecarState::Crashed {
            self.emit_toast(
                ToastLevel::Error,
                "Inference sidecar crashed; the next request will try to restart it",
            );
        }
    }

    /// Replaces a `failed` model-lane setup step with `done` once that lane's model is
    /// serving. A no-op when the lane has no step or its step is not `failed`.
    fn clear_failed_lane_step(&self, lane: ModelLane) {
        let operation = match lane {
            ModelLane::Vision => SetupOperation::VisionModel,
            ModelLane::Answer => SetupOperation::AnswerModel,
        };
        let failed = self
            .setup
            .read()
            .expect("setup lock poisoned")
            .steps
            .iter()
            .any(|s| s.operation == operation && s.phase == SetupPhase::Failed);
        if failed {
            self.set_setup_step(SetupStep {
                operation,
                phase: SetupPhase::Done,
                attempt: 1,
                downloaded_bytes: None,
                total_bytes: None,
                error: None,
            });
        }
    }

    /// Re-broadcasts a model-download progress update for the UI (`model_download`)
    /// **and** mirrors it into the setup snapshot as the lane's `vision_model` /
    /// `answer_model` step (`setup_changed`, `03 §7g`). The composition root bridges
    /// the downloader's progress channel here.
    pub fn emit_model_download(&self, status: ModelDownloadStatus) {
        let operation = match status.lane {
            ModelLane::Vision => SetupOperation::VisionModel,
            ModelLane::Answer => SetupOperation::AnswerModel,
        };
        let phase = match status.phase {
            ModelDownloadPhase::Downloading => SetupPhase::Downloading,
            ModelDownloadPhase::Done => SetupPhase::Done,
            ModelDownloadPhase::Failed => SetupPhase::Failed,
        };
        self.set_setup_step(SetupStep {
            operation,
            phase,
            attempt: 1,
            downloaded_bytes: Some(status.downloaded_bytes),
            total_bytes: status.total_bytes,
            error: status.error.clone(),
        });
        let _ = self.events.send(KernelEvent::ModelDownload(status));
    }

    /// Emits a transient user-facing notification through the shell event bridge.
    pub fn emit_toast(&self, level: ToastLevel, message: impl Into<String>) {
        let _ = self.events.send(KernelEvent::Toast(Toast {
            level,
            message: message.into(),
        }));
    }

    /// Sets the `sidecar` readiness directly and broadcasts the change. Used by the
    /// composition root while resolving the binary/model before the supervisor exists
    /// (Initializing → Ready / Unavailable, `03 §7`).
    pub fn set_sidecar_readiness(&self, status: ComponentStatus, detail: Option<String>) {
        let snapshot = {
            let mut r = self.readiness.write().expect("readiness lock poisoned");
            r.sidecar = ComponentReadiness { status, detail };
            r.clone()
        };
        let _ = self.events.send(KernelEvent::ReadinessChanged(snapshot));
    }

    /// Starts the timer/idle vision scheduler (idempotent). `idle` is `None` when no
    /// platform idle source is available (timer-only); `backfill` lets the idle loop keep
    /// the sidecar warm while it drains the backlog.
    async fn start_vision_scheduler(
        &self,
        idle: Option<IdleSource>,
        backfill: Option<Arc<dyn BackfillControl>>,
    ) {
        let mut guard = self.scheduler.lock().await;
        if guard.is_some() {
            return;
        }
        *guard = Some(vision_scheduler::spawn(
            self.store.clone(),
            self.advanced_config().enrich,
            idle,
            backfill,
        ));
        tracing::info!("vision scheduler started");
    }

    /// Stops the vision scheduler (idempotent). Called on shutdown.
    pub async fn stop_vision_scheduler(&self) {
        if let Some(handle) = self.scheduler.lock().await.take() {
            handle.stop().await;
            tracing::info!("vision scheduler stopped");
        }
    }

    /// Injects the system-pressure probe for the enrichment throttle (`03 §5/§8`). The
    /// composition root builds it (the only `unsafe`, in `sysmon`) and calls this once at
    /// startup, then [`Kernel::reconfigure_throttle`] to honor the master-enable setting.
    /// Seeds the cached status' `gpu_monitored`/`mem_monitored` so the UI is truthful
    /// before the first sample lands.
    pub fn set_pressure_probe(&self, probe: Arc<dyn PressureProbe>) {
        let gpu = probe.gpu_monitored();
        let mem = probe.mem_monitored();
        *self
            .pressure_probe
            .write()
            .expect("pressure probe lock poisoned") = Some(probe);
        let mut st = self
            .throttle_status
            .write()
            .expect("throttle status lock poisoned");
        st.gpu_monitored = gpu;
        st.mem_monitored = mem;
    }

    /// Injects the level-2 memory-relief hook (`03 §5/§6`). Called by the composition root
    /// once, right after it attaches inference, so a later level-2 escalation can free the
    /// resident model. Idempotent: a second call replaces the hook.
    pub fn set_pressure_relief(&self, relief: Arc<dyn PressureRelief>) {
        *self
            .pressure_relief
            .write()
            .expect("pressure relief lock poisoned") = Some(relief);
    }

    /// Starts or stops the throttle governor to match the `throttle.enabled` setting,
    /// without an app restart. Called once at startup (after [`Kernel::set_pressure_probe`])
    /// and from the settings-save path (peer of [`Kernel::reconfigure_enrichment`]). When
    /// disabled it resets the shared level to `0` so the worker pool resumes full draining.
    pub async fn reconfigure_throttle(&self) {
        let enabled = settings::load_settings(self.store.as_ref())
            .await
            .throttle_enabled;
        let mut guard = self.throttle.lock().await;
        if enabled {
            if guard.is_some() {
                return;
            }
            let probe = self
                .pressure_probe
                .read()
                .expect("pressure probe lock poisoned")
                .clone();
            match probe {
                Some(probe) => {
                    *guard = Some(throttle::spawn(
                        probe,
                        self.advanced_config().throttle,
                        throttle::GovernorIo {
                            level: self.throttle_level.clone(),
                            embed_text_floor: self.throttle_embed_text_floor.clone(),
                            status: self.throttle_status.clone(),
                            events: self.events.clone(),
                            relief: self.pressure_relief.clone(),
                            relief_cooldown_until_ms: self.relief_cooldown_until_ms.clone(),
                        },
                    ));
                    tracing::info!("enrichment throttle governor started");
                }
                None => tracing::warn!(
                    "throttle enabled but no pressure probe injected; throttle stays off"
                ),
            }
        } else if let Some(handle) = guard.take() {
            handle.stop().await;
            self.reset_throttle_baseline();
            tracing::info!("enrichment throttle governor stopped");
        }
    }

    /// Stops the throttle governor (idempotent). Called on shutdown.
    pub async fn stop_throttle(&self) {
        if let Some(handle) = self.throttle.lock().await.take() {
            handle.stop().await;
            self.reset_throttle_baseline();
            tracing::info!("enrichment throttle governor stopped");
        }
    }

    /// Resets the shared level to `0` and the cached status to the honest disabled state
    /// (preserving the truthful `gpu_monitored`), then broadcasts the change.
    fn reset_throttle_baseline(&self) {
        self.throttle_level.store(0, Ordering::Relaxed);
        let snapshot = {
            let mut st = self
                .throttle_status
                .write()
                .expect("throttle status lock poisoned");
            st.enabled = false;
            st.level = 0;
            st.sample = None;
            *st
        };
        let _ = self.events.send(KernelEvent::ThrottleChanged(snapshot));
    }

    /// The latest throttle status (backs the `get_throttle_status` command).
    pub fn throttle_status(&self) -> ThrottleStatus {
        *self
            .throttle_status
            .read()
            .expect("throttle status lock poisoned")
    }
}

impl Drop for Kernel {
    /// The heartbeat holds no kernel reference, so it would outlive a dropped kernel (tests
    /// build many); stop it here.
    fn drop(&mut self) {
        if let Ok(mut slot) = self.heartbeat.lock() {
            if let Some(task) = slot.take() {
                task.abort();
            }
        }
        // The supervisor holds only the shared runtime, so it would also outlive the kernel.
        if let Ok(mut supervision) = self.supervision.try_lock() {
            if let Some(s) = supervision.take() {
                s.join.abort();
            }
        }
    }
}

/// Maps a sidecar lifecycle state to a `sidecar` readiness component (`03 §6/§7`). An
/// evicted (idle-unloaded) sidecar maps to `Disabled`, **not** `Ready`: the process is not
/// running, so claiming "Ready" lied to the user (the panel reads the raw `SidecarState`
/// for the precise "Idle — unloaded (loads on demand)" label). It still respawns on the
/// next request — `Disabled` is the neutral, non-alarming "not currently loaded".
fn sidecar_component(status: &SidecarStatus) -> (ComponentStatus, Option<String>) {
    match status.state {
        SidecarState::Starting => (ComponentStatus::Initializing, status.model.clone()),
        SidecarState::Ready => (ComponentStatus::Ready, status.model.clone()),
        SidecarState::Evicted => (
            ComponentStatus::Disabled,
            Some("idle — unloaded (loads on demand)".to_string()),
        ),
        SidecarState::Recycled => (ComponentStatus::Initializing, status.model.clone()),
        SidecarState::Crashed => (ComponentStatus::Error, Some("sidecar crashed".to_string())),
        SidecarState::Stopped => (ComponentStatus::Disabled, Some("stopped".to_string())),
    }
}

fn set_capture_readiness(
    readiness: &RwLock<Readiness>,
    events: &broadcast::Sender<KernelEvent>,
    status: ComponentStatus,
    detail: Option<String>,
) {
    let snapshot = {
        let mut r = readiness.write().expect("readiness lock poisoned");
        r.capture = ComponentReadiness { status, detail };
        r.clone()
    };
    let _ = events.send(KernelEvent::ReadinessChanged(snapshot));
}

/// Applies one step to the authoritative snapshot (`03 §7g`): the step replaces its
/// operation's entry (or is inserted) with the steps kept sorted by
/// `SetupOperation`'s `Ord` — a change to one operation never overwrites another's —
/// `error` is set only on `failed` with every URL query string redacted (signed CDN
/// parameters never reach the UI), and `revision` increases by exactly one.
fn apply_setup_step(status: &mut SetupStatus, mut step: SetupStep) -> bool {
    if let Some(error) = step.error.as_mut() {
        *error = redact_url_queries(error);
    }
    if step.phase != SetupPhase::Failed {
        step.error = None;
    }
    // The steps are kept in `SetupOperation` order (declaration order), so a binary
    // search by the operation's `Ord` finds an existing entry to replace, or the
    // insertion point that keeps the vec sorted.
    match status
        .steps
        .binary_search_by(|probe| probe.operation.cmp(&step.operation))
    {
        // An identical re-report is not a change: keep the revision so it only moves
        // when the snapshot does.
        Ok(index) if status.steps[index] == step => return false,
        Ok(index) => status.steps[index] = step,
        Err(index) => status.steps.insert(index, step),
    }
    status.revision += 1;
    true
}

/// Removes the query string from every `http://`/`https://` URL token in `text`
/// (`03 §7g`): a URL token runs to the next whitespace, and everything from its `?`
/// on is dropped, keeping the path and all surrounding text. A byte scan rather
/// than a URL parser: it matches the redaction contract exactly and never fails on
/// arbitrary diagnostic text.
fn redact_url_queries(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    loop {
        let Some(start) = rest
            .find("http://") // note: "https://…" does not contain "http://" — the 's' breaks it
            .into_iter()
            .chain(rest.find("https://"))
            .min()
        else {
            out.push_str(rest);
            return out;
        };
        out.push_str(&rest[..start]);
        let tail = &rest[start..];
        let token_end = tail.find(char::is_whitespace).unwrap_or(tail.len());
        let url = &tail[..token_end];
        match url.find('?') {
            // Keep only the scheme + authority + path; the query (and everything
            // after it inside the token) is dropped outright.
            Some(query) => out.push_str(&url[..query]),
            None => out.push_str(url),
        }
        rest = &tail[token_end..];
    }
}

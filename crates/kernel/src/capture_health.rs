//! Observed capture health and the 60 s capture heartbeat (`03 §7c`, `§7f.6`, `§9`; A158).
//!
//! [`CaptureHealthTracker`] is process memory only: atomics fed by the capture source's
//! per-cycle reports ([`CaptureCycleObserver`]) and by the capture loop, plus the last
//! heartbeat snapshot of the store-derived fields. `GET /v1/health` reads it without touching
//! the store connection, the frames directory, capture or inference, so health still answers
//! when the single store mutex is wedged.
//!
//! The heartbeat ([`run_heartbeat`]) runs for the kernel's whole life once the composition root
//! starts it: every [`HEARTBEAT_INTERVAL`] it closes the counter window, logs one `info` line
//! while capture intent is on, and refreshes the snapshot with one store read. A failed or
//! timed-out refresh keeps the previous snapshot and logs `warn`; `snapshot_at` then ages,
//! which is how a reader tells that the heartbeat stalled.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

use tokio::task::JoinHandle;
use traits::{
    CaptureConfig, CaptureCycleObserver, CaptureCycleReport, CaptureHealth, CaptureHealthState,
    CaptureSkipReason, CaptureWindowCounts, DiskHealth, DiskProbe, HealthStatus, HealthStoreRead,
    MonitorCycleOutcome, QueueDepth, SkipCount, Store,
};

use crate::worker_pool::now_ms;

/// The heartbeat period: one log line, one window close and one snapshot refresh per tick.
/// A fixed constant, not a setting (A158 decision b).
pub const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(60);

/// Floor of the `running` window (`03 §7f.6`): `running` = the source answered a cycle within
/// `max(60 s, 2 × the effective capture interval)` ([`running_window_ms`]).
pub const RUNNING_WINDOW_FLOOR_MS: i64 = 60_000;

/// The `running` window for a source built from `cfg` (`03 §7f.6`, maintainer ruling
/// 2026-12-07 on trap 4): `max(60 s, 2 × the effective capture interval)`. The effective
/// interval is the one that bounds the gap between two cycles in the active mode: in event
/// mode the source waits for a trigger or the `capture.event_fallback_interval_ms` fallback
/// (the timer `capture.interval_ms` is not used there); in timer mode it sleeps
/// `capture.interval_ms` between cycles.
pub fn running_window_ms(cfg: &CaptureConfig) -> i64 {
    let effective = if cfg.event_driven_enabled {
        cfg.event_fallback_interval_ms
    } else {
        cfg.interval_ms
    };
    RUNNING_WINDOW_FLOOR_MS.max(2 * i64::from(effective))
}

/// Upper bound on one snapshot refresh. A refresh that has not finished by then counts as
/// failed (the previous snapshot is kept); it stays tracked so the next tick never stacks a
/// second blocking store call behind a wedged connection.
const SNAPSHOT_REFRESH_TIMEOUT: Duration = Duration::from_secs(30);

const NONE_MS: i64 = i64::MIN;
const REASONS: usize = CaptureSkipReason::ALL.len();

fn load_opt(cell: &AtomicI64) -> Option<i64> {
    match cell.load(Ordering::Relaxed) {
        NONE_MS => None,
        v => Some(v),
    }
}

/// Counters of the window being filled.
#[derive(Default)]
struct WindowCounters {
    grabbed: AtomicU64,
    stored: AtomicU64,
    skipped: [AtomicU64; REASONS],
}

/// A completed heartbeat window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ClosedWindow {
    pub(crate) window_secs: u32,
    pub(crate) grabbed: u64,
    pub(crate) stored: u64,
    pub(crate) skipped: [u64; REASONS],
}

impl ClosedWindow {
    fn to_counts(self) -> CaptureWindowCounts {
        CaptureWindowCounts {
            window_secs: self.window_secs,
            grabbed: self.grabbed,
            stored: self.stored,
            skipped: CaptureSkipReason::ALL
                .iter()
                .map(|&reason| SkipCount {
                    reason,
                    count: self.skipped[reason.index()],
                })
                .collect(),
        }
    }
}

/// The store- and disk-derived half of the health document, refreshed by the heartbeat.
#[derive(Debug, Clone, PartialEq, Eq)]
struct StoreSnapshot {
    at: i64,
    read: HealthStoreRead,
    data_free_bytes: Option<u64>,
}

/// Process-local capture health. Cheap to read and write from any thread.
pub struct CaptureHealthTracker {
    /// The user wants capture on (start succeeded, no stop since).
    intent: AtomicBool,
    /// A capture controller handle exists (the legacy `capturing`).
    handle_present: AtomicBool,
    /// The supervisor is between a detected loss and a successful rebuild (`03 §7k`).
    recovering: AtomicBool,
    handle_started_at: AtomicI64,
    /// The installed source's `running` window ([`running_window_ms`]).
    running_window_ms: AtomicI64,
    last_cycle_at: AtomicI64,
    last_frame_at: AtomicI64,
    rebuilds_total: AtomicU64,
    /// The installed handle's source has answered a cycle or yielded a frame (the supervisor's
    /// evidence that a rebuild succeeded, `03 §7k`).
    answered: AtomicBool,
    answered_notify: tokio::sync::Notify,
    /// The installed handle's source got a frame from WGC (`Frame` or `Unchanged` on some
    /// monitor): a stall-triggered loss after that is a new episode, not a failed attempt.
    delivered: AtomicBool,
    current: WindowCounters,
    /// Monotonic start of the window being filled (a wall-clock jump cannot distort it).
    window_started_at: Mutex<tokio::time::Instant>,
    last_window: Mutex<Option<ClosedWindow>>,
    snapshot: RwLock<Option<StoreSnapshot>>,
    frames: Mutex<Option<(u64, i64)>>,
    /// The data volume is below `storage.min_free_gb`: the loop stores nothing (A166,
    /// [`crate::storage_guard`]).
    low_disk: AtomicBool,
}

impl CaptureHealthTracker {
    pub(crate) fn new() -> Self {
        Self {
            intent: AtomicBool::new(false),
            handle_present: AtomicBool::new(false),
            recovering: AtomicBool::new(false),
            handle_started_at: AtomicI64::new(NONE_MS),
            running_window_ms: AtomicI64::new(RUNNING_WINDOW_FLOOR_MS),
            last_cycle_at: AtomicI64::new(NONE_MS),
            last_frame_at: AtomicI64::new(NONE_MS),
            rebuilds_total: AtomicU64::new(0),
            answered: AtomicBool::new(false),
            answered_notify: tokio::sync::Notify::new(),
            delivered: AtomicBool::new(false),
            current: WindowCounters::default(),
            window_started_at: Mutex::new(tokio::time::Instant::now()),
            last_window: Mutex::new(None),
            snapshot: RwLock::new(None),
            frames: Mutex::new(None),
            low_disk: AtomicBool::new(false),
        }
    }

    // ---- controller transitions (kernel) ----

    /// A capture loop handle was installed at `now` (initial start or a rebuild), for a source
    /// whose `running` window is `running_window_ms` ([`running_window_ms`]).
    pub(crate) fn handle_installed(&self, now: i64, running_window_ms: i64) {
        self.handle_started_at.store(now, Ordering::Relaxed);
        self.running_window_ms
            .store(running_window_ms, Ordering::Relaxed);
        self.answered.store(false, Ordering::SeqCst);
        self.delivered.store(false, Ordering::Relaxed);
        self.intent.store(true, Ordering::Relaxed);
        self.handle_present.store(true, Ordering::Relaxed);
        self.recovering.store(false, Ordering::Relaxed);
    }

    /// The loop handle is gone while intent stays on (source lost, panic, halt).
    pub(crate) fn handle_lost(&self) {
        self.handle_present.store(false, Ordering::Relaxed);
    }

    /// The user stopped capture.
    pub(crate) fn intent_off(&self) {
        self.intent.store(false, Ordering::Relaxed);
        self.handle_present.store(false, Ordering::Relaxed);
        self.recovering.store(false, Ordering::Relaxed);
    }

    /// The supervisor is rebuilding (`true`) or gave up / rebuilt (`false`).
    pub(crate) fn set_recovering(&self, recovering: bool) {
        self.recovering.store(recovering, Ordering::Relaxed);
    }

    /// One supervised rebuild installed a new source (`rebuilds_total`).
    pub(crate) fn record_rebuild(&self) {
        self.rebuilds_total.fetch_add(1, Ordering::Relaxed);
    }

    /// Whether the installed handle's source has answered since it was installed.
    pub(crate) fn answered_since_install(&self) -> bool {
        self.answered.load(Ordering::SeqCst)
    }

    /// Whether the installed handle's source got a frame from WGC since it was installed.
    pub(crate) fn delivered_since_install(&self) -> bool {
        self.delivered.load(Ordering::Relaxed)
    }

    /// Resolves after the next first-answer signal (a stale wake-up is possible; re-check
    /// [`Self::answered_since_install`]).
    pub(crate) fn answered_notified(&self) -> tokio::sync::futures::Notified<'_> {
        self.answered_notify.notified()
    }

    fn mark_answered(&self) {
        if !self.answered.swap(true, Ordering::SeqCst) {
            self.answered_notify.notify_one();
        }
    }

    pub(crate) fn is_capturing(&self) -> bool {
        self.handle_present.load(Ordering::Relaxed)
    }

    pub(crate) fn intent(&self) -> bool {
        self.intent.load(Ordering::Relaxed)
    }

    // ---- capture loop counts ----

    /// A `Frame` outcome reached the capture loop.
    pub(crate) fn record_grabbed(&self) {
        self.mark_answered();
        self.current.grabbed.fetch_add(1, Ordering::Relaxed);
    }

    /// `process_frame` stored a frame captured at `captured_at`.
    pub(crate) fn record_stored(&self, captured_at: i64) {
        self.current.stored.fetch_add(1, Ordering::Relaxed);
        self.last_frame_at.store(captured_at, Ordering::Relaxed);
    }

    pub(crate) fn record_skip(&self, reason: CaptureSkipReason) {
        self.current.skipped[reason.index()].fetch_add(1, Ordering::Relaxed);
    }

    /// Whether capture is paused for low disk space (A166). The storage sweep reads it to run
    /// its low-disk degrade pass (`03 §8` `storage.min_free_gb`).
    pub fn low_disk(&self) -> bool {
        self.low_disk.load(Ordering::Relaxed)
    }

    pub(crate) fn set_low_disk(&self, low: bool) {
        self.low_disk.store(low, Ordering::Relaxed);
    }

    /// The last storage sweep measured `bytes` under the frames folder at `at` (A166).
    pub fn record_frames_bytes(&self, bytes: u64, at: i64) {
        *self.frames.lock().expect("health frames lock poisoned") = Some((bytes, at));
    }

    // ---- heartbeat ----

    /// Closes the window being filled and returns it; health serves it until the next close.
    pub(crate) fn close_window(&self) -> ClosedWindow {
        let now = tokio::time::Instant::now();
        let started = std::mem::replace(
            &mut *self
                .window_started_at
                .lock()
                .expect("health window lock poisoned"),
            now,
        );
        let elapsed_ms = now.duration_since(started).as_millis();
        let secs = u32::try_from((elapsed_ms + 500) / 1000).unwrap_or(u32::MAX);
        let mut skipped = [0_u64; REASONS];
        for (slot, counter) in skipped.iter_mut().zip(&self.current.skipped) {
            *slot = counter.swap(0, Ordering::Relaxed);
        }
        let closed = ClosedWindow {
            window_secs: secs,
            grabbed: self.current.grabbed.swap(0, Ordering::Relaxed),
            stored: self.current.stored.swap(0, Ordering::Relaxed),
            skipped,
        };
        *self
            .last_window
            .lock()
            .expect("health window lock poisoned") = Some(closed);
        closed
    }

    fn set_snapshot(&self, snapshot: StoreSnapshot) {
        *self
            .snapshot
            .write()
            .expect("health snapshot lock poisoned") = Some(snapshot);
    }

    /// The observed state at `now` (`03 §7f.6`).
    pub(crate) fn state(&self, now: i64) -> CaptureHealthState {
        capture_state(
            self.intent.load(Ordering::Relaxed),
            self.handle_present.load(Ordering::Relaxed),
            self.recovering.load(Ordering::Relaxed),
            load_opt(&self.last_cycle_at),
            load_opt(&self.handle_started_at),
            self.running_window_ms.load(Ordering::Relaxed),
            now,
        )
    }

    pub(crate) fn last_frame_at(&self) -> Option<i64> {
        load_opt(&self.last_frame_at)
    }

    /// Assembles the `GET /v1/health` document from memory only.
    pub(crate) fn health_status(
        &self,
        version: String,
        uptime_secs: u64,
        now: i64,
    ) -> HealthStatus {
        let window = self
            .last_window
            .lock()
            .expect("health window lock poisoned")
            .unwrap_or(ClosedWindow {
                window_secs: 0,
                grabbed: 0,
                stored: 0,
                skipped: [0; REASONS],
            })
            .to_counts();
        let snapshot = self
            .snapshot
            .read()
            .expect("health snapshot lock poisoned")
            .clone();
        let frames = *self.frames.lock().expect("health frames lock poisoned");
        let (queue, dead_jobs, last_report, db_bytes, data_free_bytes, snapshot_at) = match snapshot
        {
            Some(s) => (
                s.read.queue,
                s.read.dead_jobs,
                s.read.last_report,
                s.read.db_bytes,
                s.data_free_bytes,
                Some(s.at),
            ),
            // Before the first refresh nothing is known about the queue: every kind is
            // still listed (zeros) so the document's shape never changes, and
            // `snapshot_at: null` says the figures are not measured yet.
            None => (
                traits::JobKind::ALL
                    .iter()
                    .map(|&kind| QueueDepth {
                        kind,
                        pending: 0,
                        running: 0,
                        dead: 0,
                    })
                    .collect(),
                0,
                None,
                None,
                None,
                None,
            ),
        };
        HealthStatus {
            version,
            uptime_secs,
            capturing: self.is_capturing(),
            observed_at: now,
            snapshot_at,
            capture: CaptureHealth {
                state: self.state(now),
                last_frame_at: self.last_frame_at(),
                last_cycle_at: load_opt(&self.last_cycle_at),
                window,
                rebuilds_total: self.rebuilds_total.load(Ordering::Relaxed),
            },
            queue,
            dead_jobs,
            last_report,
            disk: DiskHealth {
                data_free_bytes,
                db_bytes,
                frames_bytes: frames.map(|(bytes, _)| bytes),
                frames_measured_at: frames.map(|(_, at)| at),
            },
        }
    }
}

impl CaptureCycleObserver for CaptureHealthTracker {
    /// Every cycle, gated or not, is "the source answered" (a lock or privacy skip runs inside
    /// the source's loop). Per-monitor outcomes count per monitor; a whole-cycle gate counts
    /// once. `Frame` is counted by the loop as `grabbed` when the frame reaches it.
    fn on_cycle(&self, report: &CaptureCycleReport) {
        self.last_cycle_at.store(now_ms(), Ordering::Relaxed);
        self.mark_answered();
        if let Some(gate) = report.gate {
            self.record_skip(gate);
        }
        for monitor in &report.monitors {
            if matches!(
                monitor.outcome,
                MonitorCycleOutcome::Frame | MonitorCycleOutcome::Unchanged
            ) {
                self.delivered.store(true, Ordering::Relaxed);
            }
            let reason = match monitor.outcome {
                MonitorCycleOutcome::Frame => continue,
                MonitorCycleOutcome::Unchanged => CaptureSkipReason::Unchanged,
                MonitorCycleOutcome::NoFrame => CaptureSkipReason::NoFrame,
                MonitorCycleOutcome::Error => CaptureSkipReason::CaptureError,
                MonitorCycleOutcome::OwnWindow => CaptureSkipReason::OwnWindow,
            };
            self.record_skip(reason);
        }
    }
}

/// The `03 §7f.6` state rule, pure so the boundaries are unit-tested. `running_window_ms` is
/// the installed source's [`running_window_ms`].
pub(crate) fn capture_state(
    intent: bool,
    handle_present: bool,
    recovering: bool,
    last_cycle_at: Option<i64>,
    handle_started_at: Option<i64>,
    running_window_ms: i64,
    now: i64,
) -> CaptureHealthState {
    if !intent {
        return CaptureHealthState::Off;
    }
    if recovering {
        return CaptureHealthState::Recovering;
    }
    if !handle_present {
        return CaptureHealthState::Error;
    }
    let answered_since_start = match (last_cycle_at, handle_started_at) {
        (Some(cycle), Some(started)) => cycle >= started,
        (Some(_), None) => true,
        (None, _) => false,
    };
    if !answered_since_start {
        return CaptureHealthState::Starting;
    }
    match last_cycle_at {
        Some(cycle) if now - cycle <= running_window_ms => CaptureHealthState::Running,
        _ => CaptureHealthState::Error,
    }
}

/// What the heartbeat needs; owns no kernel reference.
pub(crate) struct HeartbeatCtx {
    pub(crate) tracker: Arc<CaptureHealthTracker>,
    pub(crate) store: Arc<dyn Store>,
    pub(crate) disk: Option<Arc<dyn DiskProbe>>,
    /// The app-data directory (the frames folder's parent): it exists from startup, unlike
    /// the frames folder before the first frame.
    pub(crate) data_dir: PathBuf,
    /// The low-disk pause, fed every tick from the same probe before the store read.
    pub(crate) low_disk: Option<Arc<crate::storage_guard::LowDiskGuard>>,
}

/// The refresh started by an earlier tick that has not finished yet.
#[derive(Default)]
pub(crate) struct HeartbeatState {
    in_flight: Option<JoinHandle<anyhow::Result<StoreSnapshot>>>,
}

/// One heartbeat tick at `now`: close the window and log first, then refresh, so a wedged
/// store cannot delay the counts or the log line.
pub(crate) async fn heartbeat_tick(ctx: &HeartbeatCtx, state: &mut HeartbeatState, now: i64) {
    let closed = ctx.tracker.close_window();
    if ctx.tracker.intent() {
        log_heartbeat(&ctx.tracker, &closed, now);
    }
    refresh_snapshot(ctx, state, SNAPSHOT_REFRESH_TIMEOUT).await;
}

/// Free bytes on the data volume through the probe, off the async workers and bounded by
/// `timeout`; `None` when there is no probe, it fails or it does not answer.
async fn probe_free_bytes(ctx: &HeartbeatCtx, timeout: Duration) -> Option<u64> {
    let probe = ctx.disk.clone()?;
    let data_dir = ctx.data_dir.clone();
    let task = tokio::task::spawn_blocking(move || probe.free_bytes(&data_dir));
    match tokio::time::timeout(timeout, task).await {
        Ok(Ok(free)) => free,
        _ => None,
    }
}

fn log_heartbeat(tracker: &CaptureHealthTracker, w: &ClosedWindow, now: i64) {
    let age = tracker.last_frame_at().map_or_else(
        || "null".to_string(),
        |at| ((now - at).max(0) / 1000).to_string(),
    );
    let s = |reason: CaptureSkipReason| w.skipped[reason.index()];
    tracing::info!(
        state = tracker.state(now).as_str(),
        window_secs = w.window_secs,
        grabbed = w.grabbed,
        stored = w.stored,
        locked = s(CaptureSkipReason::Locked),
        own_window = s(CaptureSkipReason::OwnWindow),
        excluded_app = s(CaptureSkipReason::ExcludedApp),
        unchanged = s(CaptureSkipReason::Unchanged),
        no_frame = s(CaptureSkipReason::NoFrame),
        capture_error = s(CaptureSkipReason::CaptureError),
        process_error = s(CaptureSkipReason::ProcessError),
        ocr_timeout = s(CaptureSkipReason::OcrTimeout),
        low_disk = s(CaptureSkipReason::LowDisk),
        last_frame_age_secs = %age,
        "capture heartbeat"
    );
}

/// Probes free space once, applies it to the low-disk pause (whatever the store does), then
/// refreshes the snapshot with one store read carrying that reading, bounded by `timeout`.
/// A failure or timeout keeps the previous snapshot and warns. A refresh still in flight from
/// an earlier tick is never doubled up: this tick skips (and warns) until it finishes.
pub(crate) async fn refresh_snapshot(
    ctx: &HeartbeatCtx,
    state: &mut HeartbeatState,
    timeout: Duration,
) {
    let data_free_bytes = probe_free_bytes(ctx, timeout).await;
    if let Some(guard) = &ctx.low_disk {
        guard.observe(data_free_bytes);
    }
    if let Some(previous) = state.in_flight.as_ref() {
        if !previous.is_finished() {
            tracing::warn!(
                "health snapshot refresh skipped: the previous store read has not finished"
            );
            return;
        }
        // It finished after its tick gave up on it; that result is stale, start afresh.
        state.in_flight = None;
    }
    let store = ctx.store.clone();
    let mut task = tokio::spawn(async move {
        let read = store.health_store_read().await?;
        Ok(StoreSnapshot {
            at: now_ms(),
            read,
            data_free_bytes,
        })
    });
    match tokio::time::timeout(timeout, &mut task).await {
        Ok(Ok(Ok(snapshot))) => ctx.tracker.set_snapshot(snapshot),
        Ok(Ok(Err(e))) => {
            tracing::warn!(error = %e, "health snapshot refresh failed; keeping the previous snapshot")
        }
        Ok(Err(e)) => {
            tracing::warn!(error = %e, "health snapshot refresh task failed; keeping the previous snapshot")
        }
        Err(_) => {
            tracing::warn!(
                timeout_secs = timeout.as_secs(),
                "health snapshot refresh timed out; keeping the previous snapshot"
            );
            state.in_flight = Some(task);
        }
    }
}

/// The heartbeat loop: an immediate refresh so health has figures soon after start, then
/// one tick per [`HEARTBEAT_INTERVAL`] for the rest of the process.
pub(crate) async fn run_heartbeat(ctx: HeartbeatCtx) {
    let mut state = HeartbeatState::default();
    refresh_snapshot(&ctx, &mut state, SNAPSHOT_REFRESH_TIMEOUT).await;
    let start = tokio::time::Instant::now() + HEARTBEAT_INTERVAL;
    let mut interval = tokio::time::interval_at(start, HEARTBEAT_INTERVAL);
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        interval.tick().await;
        heartbeat_tick(&ctx, &mut state, now_ms()).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;
    use traits::{CaptureAdvanced, MonitorCycle, Settings};

    #[derive(Clone, Copy)]
    enum ReadScript {
        Ok,
        Fail,
        Hang,
    }

    /// A store whose health read follows a script, one entry per call; every other method
    /// is a wiring error here (the heartbeat performs exactly one store read).
    struct ScriptedStore {
        script: Mutex<Vec<ReadScript>>,
        calls: AtomicUsize,
    }

    impl ScriptedStore {
        fn new(script: Vec<ReadScript>) -> Self {
            Self {
                script: Mutex::new(script),
                calls: AtomicUsize::new(0),
            }
        }
    }

    fn read_with_dead(dead_jobs: u64) -> HealthStoreRead {
        HealthStoreRead {
            queue: traits::JobKind::ALL
                .iter()
                .map(|&kind| QueueDepth {
                    kind,
                    pending: 1,
                    running: 0,
                    dead: 0,
                })
                .collect(),
            dead_jobs,
            last_report: None,
            db_bytes: Some(4096),
        }
    }

    #[async_trait::async_trait]
    impl Store for ScriptedStore {
        async fn health_store_read(&self) -> anyhow::Result<HealthStoreRead> {
            let n = self.calls.fetch_add(1, Ordering::SeqCst);
            let step = self.script.lock().unwrap().get(n).copied();
            match step {
                Some(ReadScript::Ok) => Ok(read_with_dead(n as u64 + 1)),
                Some(ReadScript::Fail) | None => anyhow::bail!("scripted failure"),
                Some(ReadScript::Hang) => std::future::pending().await,
            }
        }
        async fn insert_frame(&self, _: traits::NewFrame) -> anyhow::Result<i64> {
            unreachable!("not used by the heartbeat")
        }
        async fn insert_ocr(&self, _: i64, _: traits::OcrResult) -> anyhow::Result<()> {
            unreachable!("not used by the heartbeat")
        }
        async fn insert_vision(&self, _: i64, _: traits::VisionAnalysis) -> anyhow::Result<()> {
            unreachable!("not used by the heartbeat")
        }
        async fn upsert_text_embedding(
            &self,
            _: i64,
            _: i32,
            _: &str,
            _: traits::ChunkSource,
            _: &traits::Embedding,
            _: &str,
        ) -> anyhow::Result<()> {
            unreachable!("not used by the heartbeat")
        }
        async fn hybrid_search(
            &self,
            _: &traits::SearchQuery,
        ) -> anyhow::Result<Vec<traits::SearchHit>> {
            unreachable!("not used by the heartbeat")
        }
        async fn get_enrichment_input(
            &self,
            _: i64,
        ) -> anyhow::Result<Option<traits::FrameEnrichmentInput>> {
            unreachable!("not used by the heartbeat")
        }
        async fn enqueue_job(&self, _: traits::NewJob) -> anyhow::Result<i64> {
            unreachable!("not used by the heartbeat")
        }
        async fn claim_jobs(
            &self,
            _: &[traits::JobKind],
            _: u32,
            _: i64,
        ) -> anyhow::Result<Vec<traits::Job>> {
            unreachable!("not used by the heartbeat")
        }
        async fn complete_job(&self, _: i64) -> anyhow::Result<()> {
            unreachable!("not used by the heartbeat")
        }
        async fn fail_job(&self, _: i64, _: &str, _: Option<i64>) -> anyhow::Result<()> {
            unreachable!("not used by the heartbeat")
        }
        async fn job_stats(&self) -> anyhow::Result<traits::JobStats> {
            unreachable!("not used by the heartbeat")
        }
        async fn reset_stale_running_jobs(&self, _: i64) -> anyhow::Result<u64> {
            unreachable!("not used by the heartbeat")
        }
        async fn get_setting(&self, _: &str) -> anyhow::Result<Option<String>> {
            unreachable!("not used by the heartbeat")
        }
        async fn set_setting(&self, _: &str, _: &str) -> anyhow::Result<()> {
            unreachable!("not used by the heartbeat")
        }
        async fn delete_settings(&self, _: &[&str]) -> anyhow::Result<Vec<String>> {
            unreachable!("not used by the heartbeat")
        }
    }

    struct FixedDisk(u64);
    impl DiskProbe for FixedDisk {
        fn free_bytes(&self, _: &std::path::Path) -> Option<u64> {
            Some(self.0)
        }
    }

    fn ctx(store: Arc<ScriptedStore>) -> HeartbeatCtx {
        HeartbeatCtx {
            tracker: Arc::new(CaptureHealthTracker::new()),
            store,
            disk: Some(Arc::new(FixedDisk(7))),
            data_dir: std::env::temp_dir(),
            low_disk: None,
        }
    }

    #[tokio::test]
    async fn failed_snapshot_refresh_keeps_the_previous_snapshot() {
        let store = Arc::new(ScriptedStore::new(vec![ReadScript::Ok, ReadScript::Fail]));
        let ctx = ctx(store.clone());
        let mut state = HeartbeatState::default();
        refresh_snapshot(&ctx, &mut state, Duration::from_secs(5)).await;
        let first = ctx.tracker.health_status("v".into(), 0, now_ms());
        assert!(first.snapshot_at.is_some());
        assert_eq!(first.dead_jobs, 1);
        assert_eq!(first.disk.data_free_bytes, Some(7));
        assert_eq!(first.disk.db_bytes, Some(4096));

        heartbeat_tick(&ctx, &mut state, now_ms()).await;
        let second = ctx.tracker.health_status("v".into(), 0, now_ms());
        assert_eq!(
            store.calls.load(Ordering::SeqCst),
            2,
            "the tick did refresh"
        );
        assert_eq!(
            second.snapshot_at, first.snapshot_at,
            "previous snapshot kept"
        );
        assert_eq!(second.dead_jobs, 1);
        assert_eq!(second.queue, first.queue);
    }

    #[tokio::test]
    async fn a_wedged_refresh_times_out_and_is_never_stacked() {
        let store = Arc::new(ScriptedStore::new(vec![ReadScript::Hang, ReadScript::Ok]));
        let ctx = ctx(store.clone());
        let mut state = HeartbeatState::default();
        refresh_snapshot(&ctx, &mut state, Duration::from_millis(50)).await;
        assert_eq!(
            ctx.tracker
                .health_status("v".into(), 0, now_ms())
                .snapshot_at,
            None
        );
        // The wedged read is still in flight: the next tick skips instead of queueing a
        // second blocking store call behind it.
        refresh_snapshot(&ctx, &mut state, Duration::from_millis(50)).await;
        assert_eq!(store.calls.load(Ordering::SeqCst), 1);
        // The window close and the log line do not wait for the store.
        tokio::time::timeout(Duration::from_secs(5), heartbeat_tick(&ctx, &mut state, 1))
            .await
            .expect("tick returns while the store is wedged");
    }

    /// The capture config the composition root derives from default settings.
    fn default_config() -> CaptureConfig {
        crate::settings::capture_config(&Settings::default(), &traits::AdvancedConfig::default())
    }

    fn running_at(window_ms: i64, cycle_age_ms: i64) -> CaptureHealthState {
        let started = 1_000_000;
        let cycle = started + 10;
        capture_state(
            true,
            true,
            false,
            Some(cycle),
            Some(started),
            window_ms,
            cycle + cycle_age_ms,
        )
    }

    /// The low-disk pause reads the probe before the store: with the store wedged (and its
    /// refresh skipped as in flight), a tick still pauses capture (A166).
    #[tokio::test]
    async fn low_disk_pause_applies_while_the_store_is_wedged() {
        let store = Arc::new(ScriptedStore::new(vec![ReadScript::Hang]));
        let mut ctx = ctx(store.clone());
        let (events, _rx) = tokio::sync::broadcast::channel(8);
        ctx.low_disk = Some(Arc::new(crate::storage_guard::LowDiskGuard {
            tracker: ctx.tracker.clone(),
            readiness: Arc::new(RwLock::new(traits::Readiness::default())),
            events,
            advanced: Arc::new(RwLock::new(traits::AdvancedConfig::default())),
        }));
        let mut state = HeartbeatState::default();
        // The disk probe runs on the blocking pool under the same bound as the store read, so
        // the bound must leave a loaded CI runner time to schedule it; only the first refresh
        // waits it out (the wedged read), the second skips the in-flight store read.
        let bound = Duration::from_secs(2);
        refresh_snapshot(&ctx, &mut state, bound).await;
        assert!(
            ctx.tracker.low_disk(),
            "7 free bytes is below the default 5 GiB"
        );
        ctx.tracker.set_low_disk(false);
        // The wedged read is still in flight, so this refresh skips the store; the guard ran.
        refresh_snapshot(&ctx, &mut state, bound).await;
        assert_eq!(store.calls.load(Ordering::SeqCst), 1);
        assert!(ctx.tracker.low_disk());
    }

    #[test]
    fn health_state_is_running_across_the_longest_default_cycle_gap() {
        // The longest gap between two cycles under default settings: the timer interval in
        // timer mode, the static-screen fallback in event mode.
        let timer = default_config();
        let mut event = default_config();
        event.event_driven_enabled = true;
        for cfg in [timer, event] {
            let window = running_window_ms(&cfg);
            let gap = i64::from(if cfg.event_driven_enabled {
                CaptureAdvanced::default().event_fallback_interval_ms
            } else {
                Settings::default().capture_interval_ms
            });
            assert_eq!(running_at(window, gap), CaptureHealthState::Running);
            // Short default intervals keep the 60 s floor; just past it reads `error`.
            assert_eq!(window, RUNNING_WINDOW_FLOOR_MS);
            assert_eq!(running_at(window, window + 1), CaptureHealthState::Error);
        }
    }

    #[test]
    fn a_long_capture_interval_widens_the_running_window() {
        // Maintainer ruling on trap 4: a 120 s interval with a cycle 100 s ago reads
        // `running`; with a cycle 250 s ago it does not.
        let mut timer = default_config();
        timer.interval_ms = 120_000;
        let mut event = default_config();
        event.event_driven_enabled = true;
        event.event_fallback_interval_ms = 120_000;
        // Event mode paces by the fallback, not the (short) timer interval.
        event.interval_ms = 3_000;
        for cfg in [timer, event] {
            let window = running_window_ms(&cfg);
            assert_eq!(window, 2 * 120_000);
            assert_eq!(running_at(window, 100_000), CaptureHealthState::Running);
            assert_eq!(running_at(window, 250_000), CaptureHealthState::Error);
        }
        // In timer mode the event fallback does not widen the window.
        let mut timer_only = default_config();
        timer_only.event_fallback_interval_ms = 600_000;
        assert_eq!(running_window_ms(&timer_only), RUNNING_WINDOW_FLOOR_MS);
    }

    #[test]
    fn state_rule_covers_every_member() {
        let now = 5_000_000;
        let w = RUNNING_WINDOW_FLOOR_MS;
        assert_eq!(
            capture_state(false, false, false, None, None, w, now),
            CaptureHealthState::Off
        );
        assert_eq!(
            capture_state(true, true, false, None, Some(now - 5), w, now),
            CaptureHealthState::Starting
        );
        // A cycle from a previous handle does not count for the new one.
        assert_eq!(
            capture_state(true, true, false, Some(now - 10), Some(now - 5), w, now),
            CaptureHealthState::Starting
        );
        assert_eq!(
            capture_state(true, true, false, Some(now - 1), Some(now - 5), w, now),
            CaptureHealthState::Running
        );
        assert_eq!(
            capture_state(true, false, true, Some(now - 1), Some(now - 5), w, now),
            CaptureHealthState::Recovering
        );
        assert_eq!(
            capture_state(true, false, false, Some(now - 1), Some(now - 5), w, now),
            CaptureHealthState::Error
        );
    }

    #[tokio::test(start_paused = true)]
    async fn every_gate_and_outcome_increments_its_reason() {
        let tracker = CaptureHealthTracker::new();
        for gate in [
            CaptureSkipReason::Locked,
            CaptureSkipReason::OwnWindow,
            CaptureSkipReason::ExcludedApp,
        ] {
            tracker.on_cycle(&CaptureCycleReport {
                at_ms: 1,
                gate: Some(gate),
                monitors: Vec::new(),
            });
        }
        tracker.on_cycle(&CaptureCycleReport {
            at_ms: 2,
            gate: None,
            monitors: [
                MonitorCycleOutcome::Frame,
                MonitorCycleOutcome::Unchanged,
                MonitorCycleOutcome::NoFrame,
                MonitorCycleOutcome::Error,
                MonitorCycleOutcome::OwnWindow,
            ]
            .iter()
            .enumerate()
            .map(|(i, &outcome)| MonitorCycle {
                index: i as u32,
                outcome,
            })
            .collect(),
        });
        tracker.record_grabbed();
        tracker.record_stored(42);
        tracker.record_skip(CaptureSkipReason::ProcessError);
        tokio::time::advance(Duration::from_secs(60)).await;
        let w = tracker.close_window();
        let count = |r: CaptureSkipReason| w.skipped[r.index()];
        assert_eq!(count(CaptureSkipReason::Locked), 1);
        assert_eq!(count(CaptureSkipReason::OwnWindow), 2, "gate + per-monitor");
        assert_eq!(count(CaptureSkipReason::ExcludedApp), 1);
        assert_eq!(count(CaptureSkipReason::Unchanged), 1);
        assert_eq!(count(CaptureSkipReason::NoFrame), 1);
        assert_eq!(count(CaptureSkipReason::CaptureError), 1);
        assert_eq!(count(CaptureSkipReason::ProcessError), 1);
        assert_eq!(count(CaptureSkipReason::OcrTimeout), 0);
        assert_eq!(count(CaptureSkipReason::LowDisk), 0);
        assert_eq!((w.grabbed, w.stored, w.window_secs), (1, 1, 60));
        // The next window starts from zero; health serves the closed one meanwhile.
        let health = tracker.health_status("v".into(), 0, 60_001);
        assert_eq!(health.capture.window.grabbed, 1);
        assert_eq!(
            health.capture.window.skipped.len(),
            CaptureSkipReason::ALL.len()
        );
        let next = tracker.close_window();
        assert_eq!(next.skipped, [0; REASONS]);
        assert_eq!(health.capture.last_frame_at, Some(42));
        assert!(health.capture.last_cycle_at.is_some());
    }
}

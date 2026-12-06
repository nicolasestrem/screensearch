//! Capture supervision (`03 §7k`, A159): while capture intent is on, a supervisor task
//! rebuilds the capture source (drop, re-enumerate, recreate) on positive evidence that it is
//! dead or stale:
//!
//! 1. the loop exits with `SourceShutdown`;
//! 2. the loop task panics — the handle is cleared **first**, so `is_capturing()` never
//!    reports a dead task;
//! 3. the source reports a display-topology change (`CaptureCycleObserver::on_topology_change`,
//!    raised by `crates/capture` from `WM_DISPLAYCHANGE` or `GraphicsCaptureItem.Closed`).
//!
//! Trigger 4 (stall) is **not wired** on this branch: trap 6 found that a healthy static
//! screen reports `no_frame` on every monitor (the WGC pool stays empty when nothing changes),
//! so the A159 stall rule would rebuild a healthy source every `N` seconds. The pure accounting
//! ([`StallClock`]) is here with its tests so the maintainer's ruling can wire it; see the
//! records for the STOP item.
//!
//! Failed rebuilds back off from [`REBUILD_BACKOFF_START`] doubling to [`REBUILD_BACKOFF_MAX`]
//! and retry while intent is on. Recovery is announced once the new source has answered a
//! cycle (or yielded a frame); the backoff resets only after it stayed up
//! [`REBUILD_STABLE_AFTER`]. A source lost sooner is a failed attempt, so a source that dies
//! straight after construction (or after one cycle) backs off instead of spinning. During recovery readiness is `error`
//! with detail `recovering (attempt n)` and health reads `recovering`. A user stop cancels
//! supervision at once, including during a backoff sleep or a rebuild.
//!
//! With an explicit `capture.monitors` selection, a rebuild after the display set changed
//! (a selected index is gone, or the monitor count differs from the last build) does not
//! capture: readiness `error` names the change and supervision waits for the user to
//! re-select (a settings change reloads capture). An empty selection captures the new
//! enumeration. Index semantics stay positional.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, RwLock};
use std::time::Duration;

use tokio::sync::{broadcast, mpsc, watch, Mutex};
use tokio::task::{JoinError, JoinHandle};
use traits::{
    AdvancedConfig, CaptureCycleObserver, CaptureCycleReport, CaptureNowRequest, CaptureSkipReason,
    ComponentStatus, MonitorCycleOutcome, MonitorInfo, OcrProvider, Readiness, Store, Toast,
    ToastLevel,
};

use crate::capture_health::{self, CaptureHealthTracker};
use crate::capture_loop::{self, CaptureLoopExit, LoopCtx, PendingDemand};
use crate::capture_observations::{
    CaptureInterruptionReason, CaptureObservation, CaptureObservationBuffer,
};
use crate::{settings, worker_pool, CaptureFactory, KernelEvent};

/// First wait after a failed rebuild.
pub const REBUILD_BACKOFF_START: Duration = Duration::from_secs(2);
/// Ceiling of the doubling backoff.
pub const REBUILD_BACKOFF_MAX: Duration = Duration::from_secs(300);
/// A rebuilt source must stay up this long before a later loss starts a new episode (an
/// immediate rebuild, failures reset). A source that answers and then dies sooner keeps
/// doubling the backoff, so a source that dies every cycle can never spin. Equal to the floor
/// of the `running` window (`RUNNING_WINDOW_FLOOR_MS`).
pub const REBUILD_STABLE_AFTER: Duration = Duration::from_secs(60);
/// Stall evidence needs keyboard/mouse input younger than this (A159 trigger 4).
pub const STALL_INPUT_FRESH_MS: i64 = 60_000;

/// Lists the currently connected monitors (positional indices), injected by the composition
/// root (`capture::enumerate_monitors`). Without one, the explicit-selection topology check is
/// skipped and the factory's own selection rules apply.
pub type MonitorEnumerator = Arc<dyn Fn() -> Vec<MonitorInfo> + Send + Sync>;

/// The wait before retry number `failures + 1`, after `failures` consecutive failed attempts
/// (`failures >= 1`): 2 s, 4 s, 8 s, … capped at 300 s.
pub fn rebuild_backoff(failures: u32) -> Duration {
    let shift = failures.saturating_sub(1).min(16);
    REBUILD_BACKOFF_START
        .saturating_mul(1_u32 << shift)
        .min(REBUILD_BACKOFF_MAX)
}

/// Whether a rebuild may capture after the display set changed (`03 §7k`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TopologyDecision {
    Capture,
    /// Do not capture; the detail names the change (counts and indices only).
    Halt(String),
}

/// `selection` is `capture.monitors`; `previous_count` the monitor count at the last
/// successful build; `current` the enumeration now.
pub fn topology_decision(
    selection: &[u32],
    previous_count: Option<usize>,
    current: &[MonitorInfo],
) -> TopologyDecision {
    if selection.is_empty() {
        return TopologyDecision::Capture;
    }
    let missing: Vec<String> = selection
        .iter()
        .filter(|&&index| !current.iter().any(|m| m.index == index))
        .map(u32::to_string)
        .collect();
    if !missing.is_empty() {
        return TopologyDecision::Halt(format!(
            "display layout changed: selected monitor {} is no longer connected; re-select monitors in Settings",
            missing.join(", ")
        ));
    }
    match previous_count {
        Some(before) if before != current.len() => TopologyDecision::Halt(format!(
            "display layout changed: {before} monitors before, {} now; re-select monitors in Settings",
            current.len()
        )),
        _ => TopologyDecision::Capture,
    }
}

/// Pure stall accounting for A159 trigger 4 (not wired; see the module docs). A cycle where
/// every captured monitor reported `no_frame` while the session was unlocked and the user
/// was active starts (or continues) the stall timer. A frame or `unchanged` on any monitor
/// resets it. Gated cycles (lock, own window, excluded app), cycles while the user is idle or
/// the session is locked, and error-only cycles neither count nor reset (trap 7).
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct StallClock {
    since: Option<i64>,
}

impl StallClock {
    /// Feeds one cycle observed at `now`. `input_age_ms` is the age of the last keyboard/mouse
    /// input (`None` = unknown, treated as not active).
    pub fn observe(
        &mut self,
        report: &CaptureCycleReport,
        locked: bool,
        input_age_ms: Option<i64>,
        now: i64,
    ) {
        let delivered = report.monitors.iter().any(|m| {
            matches!(
                m.outcome,
                MonitorCycleOutcome::Frame | MonitorCycleOutcome::Unchanged
            )
        });
        if delivered {
            self.since = None;
            return;
        }
        let gated = report.gate.is_some_and(|g| {
            matches!(
                g,
                CaptureSkipReason::Locked
                    | CaptureSkipReason::OwnWindow
                    | CaptureSkipReason::ExcludedApp
            )
        });
        let active = !locked && input_age_ms.is_some_and(|age| age < STALL_INPUT_FRESH_MS);
        let all_no_frame = !report.monitors.is_empty()
            && report
                .monitors
                .iter()
                .all(|m| m.outcome == MonitorCycleOutcome::NoFrame);
        if !gated && active && all_no_frame && self.since.is_none() {
            self.since = Some(now);
        }
    }

    /// How long the current stall has lasted at `now`, if one is running.
    pub fn stalled_for_ms(&self, now: i64) -> Option<i64> {
        self.since.map(|since| (now - since).max(0))
    }
}

/// The capture-loop handle in the kernel's slot: present ⇔ a loop task is running.
pub(crate) struct CaptureHandle {
    pub(crate) id: u64,
    pub(crate) stop: watch::Sender<bool>,
    /// Sender for mark-this-moment `capture_now` demands into this loop's source
    /// (`03 §7b`, D8). Dropped with the handle, closing the channel.
    pub(crate) capture_now: mpsc::Sender<CaptureNowRequest>,
}

/// A running capture loop the supervisor owns.
pub(crate) struct LoopRun {
    id: u64,
    join: JoinHandle<CaptureLoopExit>,
    /// When the loop was installed (monotonic).
    installed_at: tokio::time::Instant,
}

/// Intent: present ⇔ the user wants capture on (start succeeded, no stop since).
pub(crate) struct Supervision {
    pub(crate) cancel: watch::Sender<bool>,
    pub(crate) join: JoinHandle<StopOutcome>,
}

/// What the supervisor found when it was cancelled.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct StopOutcome {
    /// A loop was running (an observed controller stop).
    pub(crate) had_handle: bool,
    /// Joining that loop failed (it panicked while stopping).
    pub(crate) join_failed: bool,
}

/// Why a build did not produce a running loop.
pub(crate) enum BuildFailure {
    /// The display set changed under an explicit selection (`03 §7k`).
    Halt(String),
    Failed(anyhow::Error),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Trigger {
    SourceShutdown,
    Panic,
    Topology,
}

impl Trigger {
    fn as_str(self) -> &'static str {
        match self {
            Trigger::SourceShutdown => "source_shutdown",
            Trigger::Panic => "panic",
            Trigger::Topology => "topology_change",
        }
    }
}

/// Forwards one loop generation's cycle reports to health and its topology signals to the
/// supervisor, tagged with the generation so a late signal from a replaced source is ignored.
struct GenerationObserver {
    id: u64,
    health: Arc<CaptureHealthTracker>,
    topology: mpsc::UnboundedSender<u64>,
}

impl CaptureCycleObserver for GenerationObserver {
    fn on_cycle(&self, report: &CaptureCycleReport) {
        self.health.on_cycle(report);
    }
    fn on_topology_change(&self) {
        let _ = self.topology.send(self.id);
    }
}

/// Everything a (re)build needs, shared by `start_capture` and the supervisor task.
pub(crate) struct CaptureRuntime {
    pub(crate) store: Arc<dyn Store>,
    pub(crate) ocr: Arc<dyn OcrProvider>,
    pub(crate) ocr_unavailable: Option<String>,
    pub(crate) factory: CaptureFactory,
    pub(crate) frames_dir: PathBuf,
    pub(crate) events: broadcast::Sender<KernelEvent>,
    pub(crate) readiness: Arc<RwLock<Readiness>>,
    pub(crate) advanced: Arc<RwLock<AdvancedConfig>>,
    pub(crate) capture: Arc<Mutex<Option<CaptureHandle>>>,
    pub(crate) generation: AtomicU64,
    pub(crate) observations: Arc<std::sync::Mutex<CaptureObservationBuffer>>,
    pub(crate) health: Arc<CaptureHealthTracker>,
    pub(crate) pending_demand: PendingDemand,
    pub(crate) monitors: RwLock<Option<MonitorEnumerator>>,
    /// Monitor count at the last successful build (`usize::MAX` = unknown).
    last_monitor_count: AtomicUsize,
}

#[allow(clippy::too_many_arguments)]
impl CaptureRuntime {
    pub(crate) fn new(
        store: Arc<dyn Store>,
        ocr: Arc<dyn OcrProvider>,
        ocr_unavailable: Option<String>,
        factory: CaptureFactory,
        frames_dir: PathBuf,
        events: broadcast::Sender<KernelEvent>,
        readiness: Arc<RwLock<Readiness>>,
        advanced: Arc<RwLock<AdvancedConfig>>,
        capture: Arc<Mutex<Option<CaptureHandle>>>,
        observations: Arc<std::sync::Mutex<CaptureObservationBuffer>>,
        health: Arc<CaptureHealthTracker>,
        pending_demand: PendingDemand,
    ) -> Self {
        Self {
            store,
            ocr,
            ocr_unavailable,
            factory,
            frames_dir,
            events,
            readiness,
            advanced,
            capture,
            generation: AtomicU64::new(1),
            observations,
            health,
            pending_demand,
            monitors: RwLock::new(None),
            last_monitor_count: AtomicUsize::new(usize::MAX),
        }
    }

    pub(crate) fn observe(&self, observation: CaptureObservation) {
        self.observations
            .lock()
            .expect("capture observations lock poisoned")
            .record(worker_pool::now_ms(), observation);
    }

    pub(crate) fn set_readiness(&self, status: ComponentStatus, detail: Option<String>) {
        crate::set_capture_readiness(&self.readiness, &self.events, status, detail);
    }

    fn toast(&self, level: ToastLevel, message: &str) {
        let _ = self.events.send(KernelEvent::Toast(Toast {
            level,
            message: message.to_string(),
        }));
    }

    fn enumerate(&self) -> Option<Vec<MonitorInfo>> {
        let enumerator = self
            .monitors
            .read()
            .expect("monitor enumerator lock poisoned")
            .clone();
        enumerator.map(|f| f())
    }

    /// Builds a source from the current settings, spawns its loop and installs the handle in
    /// `slot` (the caller holds the capture lock). `rebuild` = a supervised rebuild (applies the
    /// explicit-selection topology rule); `false` = a user start.
    pub(crate) async fn build_and_install(
        &self,
        slot: &mut Option<CaptureHandle>,
        rebuild: bool,
        topology: &mpsc::UnboundedSender<u64>,
    ) -> Result<LoopRun, BuildFailure> {
        if let Some(reason) = &self.ocr_unavailable {
            let detail = format!("OCR unavailable: {reason}");
            self.set_readiness(ComponentStatus::Unavailable, Some(detail.clone()));
            return Err(BuildFailure::Failed(anyhow::anyhow!(detail)));
        }
        if !rebuild {
            self.set_readiness(ComponentStatus::Initializing, None);
        }

        let settings = settings::load_settings(self.store.as_ref()).await;
        let advanced = self
            .advanced
            .read()
            .expect("advanced config lock poisoned")
            .clone();
        let cfg = settings::capture_config(&settings, &advanced);
        let running_window_ms = capture_health::running_window_ms(&cfg);

        let enumeration = self.enumerate();
        if rebuild {
            if let Some(current) = &enumeration {
                let before = match self.last_monitor_count.load(Ordering::Relaxed) {
                    usize::MAX => None,
                    n => Some(n),
                };
                if let TopologyDecision::Halt(detail) =
                    topology_decision(&cfg.monitors, before, current)
                {
                    return Err(BuildFailure::Halt(detail));
                }
            }
        }

        // The mark-this-moment demand channel for this loop (`03 §7b`, D8).
        let (capture_now_tx, capture_now_rx) = mpsc::channel::<CaptureNowRequest>(4);
        let mut source = match (self.factory)(cfg, capture_now_rx) {
            Ok(source) => source,
            Err(e) => {
                if !rebuild {
                    self.set_readiness(ComponentStatus::Unavailable, Some(e.to_string()));
                    self.observe(CaptureObservation::Interrupted(
                        CaptureInterruptionReason::WorkerError,
                    ));
                }
                return Err(BuildFailure::Failed(e));
            }
        };
        self.last_monitor_count.store(
            enumeration.as_ref().map_or(usize::MAX, Vec::len),
            Ordering::Relaxed,
        );

        let id = self.generation.fetch_add(1, Ordering::Relaxed);
        source.set_cycle_observer(Arc::new(GenerationObserver {
            id,
            health: self.health.clone(),
            topology: topology.clone(),
        }));
        let (stop_tx, stop_rx) = watch::channel(false);
        let ctx = LoopCtx {
            store: self.store.clone(),
            ocr: self.ocr.clone(),
            frames_dir: self.frames_dir.clone(),
            events: self.events.clone(),
            enrich_embed_text: advanced.enrich.embed_text,
            max_width: settings.storage_max_width,
            chrome_suppress_min_seen: advanced.text.chrome_suppress_min_seen,
            chrome_protect_min_chars: advanced.text.chrome_protect_min_chars,
            chrome_region_buckets: advanced.text.chrome_region_buckets,
            pending_demand: self.pending_demand.clone(),
        };
        // Observe start before the task can emit an error; a rebuild's start closes the
        // `worker_error` interval opened at detection (`03 §7f.2`).
        self.observe(CaptureObservation::Started);
        // Before the loop can report its first cycle, so that cycle counts for this handle.
        self.health
            .handle_installed(worker_pool::now_ms(), running_window_ms);
        let observations = self.observations.clone();
        let health = self.health.clone();
        let join = tokio::spawn(async move {
            capture_loop::run_capture_loop_observed(
                source,
                ctx,
                stop_rx,
                Some(observations),
                Some(health),
            )
            .await
        });
        *slot = Some(CaptureHandle {
            id,
            stop: stop_tx,
            capture_now: capture_now_tx,
        });
        self.set_readiness(ComponentStatus::Ready, None);
        Ok(LoopRun {
            id,
            join,
            installed_at: tokio::time::Instant::now(),
        })
    }

    /// Clears the slot if it still holds loop `id`.
    async fn clear_slot(&self, id: u64) -> Option<CaptureHandle> {
        let mut guard = self.capture.lock().await;
        if guard.as_ref().is_some_and(|h| h.id == id) {
            guard.take()
        } else {
            None
        }
    }
}

/// Recovery bookkeeping between a detected loss and the rebuilt source's first answer.
#[derive(Debug, Default)]
struct Episode {
    /// Consecutive failed attempts (a factory error, or a rebuilt loop that ended before it
    /// answered a cycle).
    failures: u32,
    /// The episode's one error toast was sent.
    toasted: bool,
    /// The rebuilt source answered and recovery was announced (log, and the info toast if
    /// the error toast was sent). The episode stays open until the source proves stable.
    recovered: bool,
}

fn classify(result: Result<CaptureLoopExit, JoinError>) -> Option<Trigger> {
    match result {
        Ok(CaptureLoopExit::SourceShutdown) => Some(Trigger::SourceShutdown),
        // Only the supervisor sends stop, and it never reaches here after doing so.
        Ok(CaptureLoopExit::StopRequested) => None,
        Err(e) if e.is_panic() => Some(Trigger::Panic),
        Err(_) => None,
    }
}

/// Stops the running loop for a user stop and reports what was there.
async fn stop_running(rt: &CaptureRuntime, run: LoopRun) -> StopOutcome {
    match rt.clear_slot(run.id).await {
        Some(handle) => {
            let _ = handle.stop.send(true);
            let join_failed = match run.join.await {
                Ok(_) => false,
                Err(e) => {
                    tracing::warn!(error = %e, "capture task join failed");
                    true
                }
            };
            StopOutcome {
                had_handle: true,
                join_failed,
            }
        }
        None => {
            run.join.abort();
            StopOutcome::default()
        }
    }
}

/// The supervisor task: owns the running loop, waits for its loss or a topology signal,
/// rebuilds with backoff, and returns when cancelled (a user stop).
pub(crate) async fn supervise(
    rt: Arc<CaptureRuntime>,
    mut run: LoopRun,
    mut topology_rx: mpsc::UnboundedReceiver<u64>,
    topology_tx: mpsc::UnboundedSender<u64>,
    mut cancel: watch::Receiver<bool>,
) -> StopOutcome {
    let mut episode: Option<Episode> = None;
    loop {
        // ---- a loop is running: wait for its end, a topology change, recovery or a stop ----
        let trigger = loop {
            let answered = rt.health.answered_notified();
            tokio::pin!(answered);
            if let Some(ep) = episode.as_mut().filter(|ep| !ep.recovered) {
                if rt.health.answered_since_install() {
                    ep.recovered = true;
                    tracing::info!(
                        attempts = ep.failures + 1,
                        "capture recovered: the rebuilt source answered"
                    );
                    if ep.toasted {
                        rt.toast(ToastLevel::Info, "Capture recovered");
                    }
                }
            }
            let awaiting_answer = episode.as_ref().is_some_and(|ep| !ep.recovered);
            tokio::select! {
                biased;
                _ = cancel.changed() => return stop_running(&rt, run).await,
                result = &mut run.join => match classify(result) {
                    Some(trigger) => break trigger,
                    None => {
                        // Joined without a stop from us: treat as lost.
                        break Trigger::SourceShutdown;
                    }
                },
                Some(id) = topology_rx.recv() => {
                    if id != run.id {
                        continue; // a late signal from a replaced source
                    }
                    if let Some(handle) = rt.clear_slot(run.id).await {
                        let _ = handle.stop.send(true);
                    }
                    let _ = (&mut run.join).await;
                    break Trigger::Topology;
                }
                _ = &mut answered, if awaiting_answer => continue,
            }
        };

        // ---- detection: clear the slot first, then record and rebuild ----
        // A topology change on a source that answered is not a failure of that source: the
        // 2 s debounce already bounds the rate, so it never extends a backoff (one debounced
        // rebuild per change, `03 §7k`).
        let stable = rt.health.answered_since_install()
            && (trigger == Trigger::Topology || run.installed_at.elapsed() >= REBUILD_STABLE_AFTER);
        let _ = rt.clear_slot(run.id).await;
        rt.health.handle_lost();
        rt.health.set_recovering(true);
        rt.ocr.on_capture_stopped();
        rt.observe(CaptureObservation::Interrupted(
            CaptureInterruptionReason::WorkerError,
        ));
        tracing::warn!(
            trigger = trigger.as_str(),
            "capture source lost; rebuilding"
        );
        // A loss after a stable run starts a new episode (immediate rebuild); a rebuilt
        // source lost sooner — answered or not — counts as a failed attempt.
        match episode.as_mut() {
            Some(ep) if !stable => {
                ep.failures += 1;
                ep.recovered = false;
            }
            _ => episode = Some(Episode::default()),
        }
        let ep = episode.as_mut().expect("episode set above");
        if trigger != Trigger::Topology && !ep.toasted {
            rt.toast(ToastLevel::Error, "Capture source lost; recovering");
            ep.toasted = true;
        }

        // ---- rebuild with backoff until it builds, halts or the user stops ----
        loop {
            let attempt = ep.failures + 1;
            rt.set_readiness(
                ComponentStatus::Error,
                Some(format!("recovering (attempt {attempt})")),
            );
            if ep.failures > 0 {
                if !ep.toasted {
                    rt.toast(ToastLevel::Error, "Capture source lost; recovering");
                    ep.toasted = true;
                }
                let wait = rebuild_backoff(ep.failures);
                tracing::info!(
                    attempt,
                    wait_secs = wait.as_secs(),
                    "capture rebuild backoff"
                );
                tokio::select! {
                    biased;
                    _ = cancel.changed() => return StopOutcome::default(),
                    _ = tokio::time::sleep(wait) => {}
                }
            }
            let built = {
                let mut guard = rt.capture.lock().await;
                tokio::select! {
                    biased;
                    _ = cancel.changed() => return StopOutcome::default(),
                    built = rt.build_and_install(&mut guard, true, &topology_tx) => built,
                }
            };
            match built {
                Ok(next) => {
                    rt.health.record_rebuild();
                    tracing::info!(attempt, trigger = trigger.as_str(), "capture rebuilt");
                    run = next;
                    break;
                }
                Err(BuildFailure::Halt(detail)) => {
                    tracing::warn!(%detail, "capture halted after a display change");
                    rt.health.set_recovering(false);
                    rt.set_readiness(ComponentStatus::Error, Some(detail));
                    if !ep.toasted {
                        rt.toast(
                            ToastLevel::Error,
                            "Display layout changed; re-select monitors in Settings",
                        );
                    }
                    // Intent stays on; a settings change (re-selection) or a stop ends this.
                    let _ = cancel.changed().await;
                    return StopOutcome::default();
                }
                Err(BuildFailure::Failed(e)) => {
                    tracing::warn!(attempt, error = %e, "capture rebuild failed");
                    ep.failures += 1;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use traits::MonitorCycle;

    fn info(index: u32) -> MonitorInfo {
        MonitorInfo {
            index,
            name: format!("M{index}"),
            width: 10,
            height: 10,
            is_primary: index == 0,
        }
    }

    fn report(
        gate: Option<CaptureSkipReason>,
        outcomes: &[MonitorCycleOutcome],
    ) -> CaptureCycleReport {
        CaptureCycleReport {
            at_ms: 0,
            gate,
            monitors: outcomes
                .iter()
                .enumerate()
                .map(|(i, &outcome)| MonitorCycle {
                    index: i as u32,
                    outcome,
                })
                .collect(),
        }
    }

    #[test]
    fn backoff_doubles_from_2s_to_300s() {
        let waits: Vec<u64> = (1..=10).map(|n| rebuild_backoff(n).as_secs()).collect();
        assert_eq!(waits, [2, 4, 8, 16, 32, 64, 128, 256, 300, 300]);
        assert_eq!(rebuild_backoff(u32::MAX), REBUILD_BACKOFF_MAX);
    }

    #[test]
    fn empty_selection_always_captures_the_new_enumeration() {
        let now = [info(0), info(1), info(2)];
        assert_eq!(
            topology_decision(&[], Some(2), &now),
            TopologyDecision::Capture
        );
        assert_eq!(
            topology_decision(&[], None, &now[..1]),
            TopologyDecision::Capture
        );
    }

    #[test]
    fn explicit_selection_halts_when_a_selected_index_is_gone_or_the_count_changed() {
        let two = [info(0), info(1)];
        let three = [info(0), info(1), info(2)];
        assert_eq!(
            topology_decision(&[1], Some(2), &two),
            TopologyDecision::Capture
        );
        let TopologyDecision::Halt(gone) = topology_decision(&[1], Some(2), &two[..1]) else {
            panic!("a missing selected index must halt");
        };
        assert!(gone.contains("selected monitor 1"), "{gone}");
        let TopologyDecision::Halt(count) = topology_decision(&[0], Some(2), &three) else {
            panic!("a changed count must halt (positional indices may now mean another display)");
        };
        assert!(count.contains("2 monitors before, 3 now"), "{count}");
        assert_eq!(
            topology_decision(&[0], None, &three),
            TopologyDecision::Capture,
            "no previous count known: only the missing-index rule applies"
        );
    }

    const ACTIVE: Option<i64> = Some(1_000);

    #[test]
    fn stall_starts_on_all_no_frame_while_active() {
        let mut clock = StallClock::default();
        let all_empty = report(
            None,
            &[MonitorCycleOutcome::NoFrame, MonitorCycleOutcome::NoFrame],
        );
        clock.observe(&all_empty, false, ACTIVE, 10_000);
        clock.observe(&all_empty, false, ACTIVE, 20_000);
        assert_eq!(clock.stalled_for_ms(310_000), Some(300_000));
    }

    #[test]
    fn frame_or_unchanged_resets_the_stall_timer() {
        for delivered in [MonitorCycleOutcome::Frame, MonitorCycleOutcome::Unchanged] {
            let mut clock = StallClock::default();
            clock.observe(
                &report(None, &[MonitorCycleOutcome::NoFrame]),
                false,
                ACTIVE,
                0,
            );
            assert!(clock.stalled_for_ms(1).is_some());
            clock.observe(
                &report(None, &[MonitorCycleOutcome::NoFrame, delivered]),
                false,
                ACTIVE,
                5,
            );
            assert_eq!(clock.stalled_for_ms(10), None, "{delivered:?} resets");
        }
    }

    #[test]
    fn gated_or_idle_cycles_neither_count_nor_reset() {
        let no_frame = report(None, &[MonitorCycleOutcome::NoFrame]);
        // Neither start a stall...
        let mut clock = StallClock::default();
        for gate in [
            CaptureSkipReason::Locked,
            CaptureSkipReason::OwnWindow,
            CaptureSkipReason::ExcludedApp,
        ] {
            clock.observe(&report(Some(gate), &[]), false, ACTIVE, 0);
        }
        clock.observe(&no_frame, true, ACTIVE, 0); // locked
        clock.observe(&no_frame, false, Some(STALL_INPUT_FRESH_MS), 0); // idle
        clock.observe(&no_frame, false, None, 0); // input age unknown
        clock.observe(
            &report(
                None,
                &[MonitorCycleOutcome::NoFrame, MonitorCycleOutcome::OwnWindow],
            ),
            false,
            ACTIVE,
            0,
        );
        clock.observe(
            &report(None, &[MonitorCycleOutcome::Error]),
            false,
            ACTIVE,
            0,
        );
        assert_eq!(clock.stalled_for_ms(1_000), None);
        // ...nor reset one that is running.
        clock.observe(&no_frame, false, ACTIVE, 100);
        clock.observe(
            &report(Some(CaptureSkipReason::Locked), &[]),
            false,
            ACTIVE,
            200,
        );
        clock.observe(&no_frame, false, Some(STALL_INPUT_FRESH_MS * 2), 300);
        clock.observe(
            &report(None, &[MonitorCycleOutcome::Error]),
            false,
            ACTIVE,
            400,
        );
        assert_eq!(clock.stalled_for_ms(1_100), Some(1_000));
    }
}

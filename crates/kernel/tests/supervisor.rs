//! Capture supervision through the kernel's factory seam (`03 §7k`, A159). Paused tokio clock
//! and a non-blocking in-memory store (see `support/mem_store.rs`), so backoff schedules are
//! measured exactly.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use tokio::time::Instant;

use kernel::{
    CaptureFactory, CaptureInterruptionReason, Kernel, KernelEvent, MonitorEnumerator,
    REBUILD_BACKOFF_MAX, REBUILD_BACKOFF_START, REBUILD_STABLE_AFTER,
};
use traits::{
    CaptureCycleObserver, CaptureCycleReport, CaptureHealthState, CaptureSource, CapturedFrame,
    ComponentStatus, MonitorCycle, MonitorCycleOutcome, MonitorInfo, OcrProvider, OcrResult,
    Readiness, Result, Store, ToastLevel,
};

#[path = "support/mem_store.rs"]
mod mem_store;
use mem_store::MemStore;

/// What a scripted source does once built.
#[derive(Clone, Copy, Debug)]
enum Behaviour {
    /// Returns `Ok(None)` at once (source shutdown) without answering a cycle.
    DieAtOnce,
    /// Answers one cycle, then shuts down.
    AnswerThenDie,
    /// Answers one cycle, runs past the stability period, then shuts down.
    AnswerThenDieAfterStable,
    /// Answers one cycle, then runs forever.
    AnswerThenRun,
    /// Panics inside `next_frame`.
    Panic,
    /// Answers one cycle, raises one topology change, then runs forever.
    AnswerThenTopology,
    /// Answers one cycle with `outcome`, reports a stall (evidence met and the liveness
    /// probe silent) [`STALL_AFTER`] later, then runs forever.
    AnswerThenStall(MonitorCycleOutcome),
}

/// When a scripted source reports its stall (the default `capture.stall_rebuild_secs`).
const STALL_AFTER: Duration = Duration::from_secs(300);

/// One factory call's scripted result.
#[derive(Clone, Copy, Debug)]
enum Build {
    Ok(Behaviour),
    Fail,
}

struct ScriptedSource {
    behaviour: Behaviour,
    observer: Option<Arc<dyn CaptureCycleObserver>>,
}

impl ScriptedSource {
    fn answer(&self) {
        self.answer_with(MonitorCycleOutcome::Unchanged);
    }

    fn answer_with(&self, outcome: MonitorCycleOutcome) {
        if let Some(o) = &self.observer {
            o.on_cycle(&CaptureCycleReport {
                at_ms: 1,
                gate: None,
                monitors: vec![MonitorCycle { index: 0, outcome }],
            });
        }
    }
}

#[async_trait]
impl CaptureSource for ScriptedSource {
    fn monitors(&self) -> Vec<MonitorInfo> {
        vec![monitor(0)]
    }
    async fn next_frame(&mut self) -> Result<Option<CapturedFrame>> {
        match self.behaviour {
            Behaviour::DieAtOnce => Ok(None),
            Behaviour::Panic => panic!("scripted capture panic"),
            Behaviour::AnswerThenDie => {
                self.answer();
                Ok(None)
            }
            Behaviour::AnswerThenDieAfterStable => {
                self.answer();
                tokio::time::sleep(REBUILD_STABLE_AFTER + Duration::from_secs(1)).await;
                Ok(None)
            }
            Behaviour::AnswerThenRun => {
                self.answer();
                std::future::pending().await
            }
            Behaviour::AnswerThenTopology => {
                self.answer();
                tokio::time::sleep(Duration::from_secs(5)).await;
                if let Some(o) = &self.observer {
                    o.on_topology_change();
                }
                std::future::pending().await
            }
            Behaviour::AnswerThenStall(outcome) => {
                self.answer_with(outcome);
                tokio::time::sleep(STALL_AFTER).await;
                if let Some(o) = &self.observer {
                    o.on_stall();
                }
                std::future::pending().await
            }
        }
    }
    fn set_cycle_observer(&mut self, observer: Arc<dyn CaptureCycleObserver>) {
        self.observer = Some(observer);
    }
}

fn monitor(index: u32) -> MonitorInfo {
    MonitorInfo {
        index,
        name: format!("M{index}"),
        width: 4,
        height: 4,
        is_primary: index == 0,
    }
}

struct NoOcr;
#[async_trait]
impl OcrProvider for NoOcr {
    async fn recognize(&self, _: &CapturedFrame) -> Result<OcrResult> {
        anyhow::bail!("no frames are produced in these tests")
    }
}

/// Each factory call: when it ran and the monitor selection it was given.
type CallLog = Arc<Mutex<Vec<(Instant, Vec<u32>)>>>;

/// A factory replaying `script` (the last entry repeats) and recording when each call ran
/// and with which monitor selection.
struct Scripted {
    calls: CallLog,
    factory: CaptureFactory,
}

fn scripted(script: Vec<Build>) -> Scripted {
    let calls: CallLog = Arc::new(Mutex::new(Vec::new()));
    let log = calls.clone();
    let factory: CaptureFactory = Arc::new(move |cfg, _rx| {
        // A real (wall-clock) moment passes while a source is built, as with WGC, so the
        // observed loss interval has a non-zero length (observations use the wall clock).
        std::thread::sleep(Duration::from_millis(3));
        let mut log = log.lock().unwrap();
        let n = log.len();
        log.push((Instant::now(), cfg.monitors.clone()));
        match script.get(n).or(script.last()).copied().unwrap() {
            Build::Fail => anyhow::bail!("scripted build failure"),
            Build::Ok(behaviour) => Ok(Box::new(ScriptedSource {
                behaviour,
                observer: None,
            }) as Box<dyn CaptureSource>),
        }
    });
    Scripted { calls, factory }
}

fn kernel(store: Arc<MemStore>, factory: CaptureFactory, dir: &std::path::Path) -> Kernel {
    Kernel::new(
        store,
        Arc::new(NoOcr),
        factory,
        dir.join("frames"),
        Readiness::default(),
    )
}

/// Yields while the paused clock moves in small steps until `cond` holds.
async fn wait_until(mut cond: impl FnMut() -> bool) {
    for _ in 0..100_000 {
        if cond() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("condition never held");
}

fn calls(s: &Scripted) -> usize {
    s.calls.lock().unwrap().len()
}

fn readiness(k: &Kernel) -> (ComponentStatus, Option<String>) {
    let r = k.readiness().capture;
    (r.status, r.detail)
}

fn state(k: &Kernel) -> CaptureHealthState {
    k.health_status("v".into(), 0).capture.state
}

fn toasts(rx: &mut tokio::sync::broadcast::Receiver<KernelEvent>) -> Vec<(ToastLevel, String)> {
    let mut out = Vec::new();
    while let Ok(event) = rx.try_recv() {
        if let KernelEvent::Toast(t) = event {
            out.push((t.level, t.message));
        }
    }
    out
}

#[tokio::test(start_paused = true)]
async fn source_shutdown_triggers_rebuild_and_records_worker_error_then_started() {
    let tmp = tempfile::tempdir().unwrap();
    let s = scripted(vec![
        Build::Ok(Behaviour::DieAtOnce),
        Build::Ok(Behaviour::AnswerThenRun),
    ]);
    let k = kernel(Arc::new(MemStore::new()), s.factory.clone(), tmp.path());
    k.start_capture().await.unwrap();
    wait_until(|| calls(&s) == 2).await;
    wait_until(|| state(&k) == CaptureHealthState::Running).await;
    assert!(k.is_capturing().await);
    assert_eq!(readiness(&k).0, ComponentStatus::Ready);
    let (enabled, obs) = k.capture_observations(i64::MIN, i64::MAX).await.unwrap();
    assert!(enabled);
    // Wall-clock observations land within the same millisecond here, so find the interval
    // by reason rather than by position.
    let loss: Vec<_> = obs
        .intervals
        .iter()
        .filter(|i| i.reason == CaptureInterruptionReason::WorkerError)
        .collect();
    assert_eq!(loss.len(), 1, "{:?}", obs.intervals);
    assert!(
        loss[0].end.is_some(),
        "the rebuild's start closes the worker_error interval"
    );
    assert_eq!(k.health_status("v".into(), 0).capture.rebuilds_total, 1);
    k.stop_capture().await;
}

#[tokio::test(start_paused = true)]
async fn panicking_loop_clears_the_handle_and_rebuilds() {
    let tmp = tempfile::tempdir().unwrap();
    // The first rebuild fails so the gap between the panic and the next source is long
    // enough to observe.
    let s = scripted(vec![
        Build::Ok(Behaviour::Panic),
        Build::Fail,
        Build::Ok(Behaviour::AnswerThenRun),
    ]);
    let k = kernel(Arc::new(MemStore::new()), s.factory.clone(), tmp.path());
    k.start_capture().await.unwrap();
    wait_until(|| calls(&s) == 2).await;
    // Between the panic and a working source: no handle, recovering, readiness error.
    assert!(
        !k.is_capturing().await,
        "a dead task is never reported as capturing"
    );
    assert_eq!(state(&k), CaptureHealthState::Recovering);
    assert_eq!(
        readiness(&k),
        (
            ComponentStatus::Error,
            Some("recovering (attempt 2)".to_string())
        )
    );
    wait_until(|| calls(&s) == 3).await;
    wait_until(|| state(&k) == CaptureHealthState::Running).await;
    assert!(k.is_capturing().await);
    assert_eq!(k.health_status("v".into(), 0).capture.rebuilds_total, 1);
    k.stop_capture().await;
}

#[tokio::test(start_paused = true)]
async fn backoff_doubles_from_2s_to_300s_and_resets_on_success() {
    let tmp = tempfile::tempdir().unwrap();
    let mut script = vec![Build::Ok(Behaviour::DieAtOnce)];
    script.extend(std::iter::repeat_n(Build::Fail, 9)); // calls 2..=10
    script.push(Build::Ok(Behaviour::AnswerThenDieAfterStable)); // call 11: recovers, stays up, then is lost
    script.push(Build::Fail); // call 12: immediate rebuild of the new episode
    script.push(Build::Ok(Behaviour::AnswerThenRun)); // call 13
    let s = scripted(script);
    let k = kernel(Arc::new(MemStore::new()), s.factory.clone(), tmp.path());
    k.start_capture().await.unwrap();
    wait_until(|| calls(&s) == 13).await;
    let at: Vec<Instant> = s.calls.lock().unwrap().iter().map(|c| c.0).collect();
    let gaps: Vec<u64> = at.windows(2).map(|w| (w[1] - w[0]).as_secs()).collect();
    let start = REBUILD_BACKOFF_START.as_secs();
    let max = REBUILD_BACKOFF_MAX.as_secs();
    assert_eq!(
        gaps,
        [
            0, // loss → immediate rebuild
            start,
            start * 2,
            start * 4,
            start * 8,
            start * 16,
            start * 32,
            start * 64,
            start * 128,
            max,                                // 512 s capped
            REBUILD_STABLE_AFTER.as_secs() + 1, // stable, then lost: new episode at once
            start
        ],
        "factory call gaps (s)"
    );
    wait_until(|| state(&k) == CaptureHealthState::Running).await;
    k.stop_capture().await;
}

#[tokio::test(start_paused = true)]
async fn stop_during_backoff_cancels_supervision() {
    let tmp = tempfile::tempdir().unwrap();
    let s = scripted(vec![Build::Ok(Behaviour::DieAtOnce), Build::Fail]);
    let k = kernel(Arc::new(MemStore::new()), s.factory.clone(), tmp.path());
    k.start_capture().await.unwrap();
    wait_until(|| readiness(&k).1.as_deref() == Some("recovering (attempt 2)")).await;
    let before = calls(&s);
    tokio::time::timeout(Duration::from_secs(1), k.stop_capture())
        .await
        .expect("a stop during the backoff sleep returns at once");
    tokio::time::sleep(REBUILD_BACKOFF_MAX * 3).await;
    assert_eq!(calls(&s), before, "no rebuild after the stop");
    assert_eq!(readiness(&k).0, ComponentStatus::Disabled);
    assert_eq!(state(&k), CaptureHealthState::Off);
    let (enabled, obs) = k.capture_observations(i64::MIN, i64::MAX).await.unwrap();
    assert!(!enabled);
    assert_eq!(
        obs.intervals.last().unwrap().reason,
        CaptureInterruptionReason::WorkerError,
        "a no-handle stop does not relabel the observed worker error"
    );
}

fn enumerator(count: Arc<AtomicUsize>) -> MonitorEnumerator {
    Arc::new(move || {
        (0..count.load(Ordering::SeqCst) as u32)
            .map(monitor)
            .collect()
    })
}

#[tokio::test(start_paused = true)]
async fn explicit_selection_with_changed_topology_halts_with_error() {
    let tmp = tempfile::tempdir().unwrap();
    let store = Arc::new(MemStore::new());
    store.set_setting("capture.monitors", "[1]").await.unwrap();
    let count = Arc::new(AtomicUsize::new(2));
    let s = scripted(vec![
        Build::Ok(Behaviour::AnswerThenTopology),
        Build::Ok(Behaviour::AnswerThenRun),
    ]);
    let k = kernel(store, s.factory.clone(), tmp.path());
    k.set_monitor_enumerator(enumerator(count.clone()));
    let mut events = k.subscribe();
    k.start_capture().await.unwrap();
    assert_eq!(s.calls.lock().unwrap()[0].1, vec![1]);
    // A display is attached before the source reports the change.
    count.store(3, Ordering::SeqCst);
    wait_until(|| readiness(&k).1.is_some_and(|d| d.contains("re-select"))).await;
    let (status, detail) = readiness(&k);
    assert_eq!(status, ComponentStatus::Error);
    assert!(detail.unwrap().contains("2 monitors before, 3 now"));
    tokio::time::sleep(REBUILD_BACKOFF_MAX * 2).await;
    assert_eq!(calls(&s), 1, "never captures an unchosen display");
    assert!(!k.is_capturing().await);
    assert_eq!(state(&k), CaptureHealthState::Error);
    let errors: Vec<_> = toasts(&mut events)
        .into_iter()
        .filter(|t| t.0 == ToastLevel::Error)
        .collect();
    assert_eq!(errors.len(), 1, "{errors:?}");
    k.stop_capture().await;
    assert_eq!(state(&k), CaptureHealthState::Off);
}

#[tokio::test(start_paused = true)]
async fn empty_selection_captures_the_new_enumeration() {
    let tmp = tempfile::tempdir().unwrap();
    let count = Arc::new(AtomicUsize::new(2));
    let s = scripted(vec![
        Build::Ok(Behaviour::AnswerThenTopology),
        Build::Ok(Behaviour::AnswerThenRun),
    ]);
    let k = kernel(Arc::new(MemStore::new()), s.factory.clone(), tmp.path());
    k.set_monitor_enumerator(enumerator(count.clone()));
    let mut events = k.subscribe();
    k.start_capture().await.unwrap();
    count.store(3, Ordering::SeqCst);
    wait_until(|| calls(&s) == 2).await;
    wait_until(|| state(&k) == CaptureHealthState::Running).await;
    assert!(
        s.calls.lock().unwrap()[1].1.is_empty(),
        "empty selection = every monitor"
    );
    assert!(k.is_capturing().await);
    assert_eq!(k.health_status("v".into(), 0).capture.rebuilds_total, 1);
    assert!(
        toasts(&mut events).is_empty(),
        "a topology rebuild that works at once is not an error"
    );
    k.stop_capture().await;
}

#[tokio::test(start_paused = true)]
async fn one_error_toast_per_episode_and_one_recovery_toast() {
    let tmp = tempfile::tempdir().unwrap();
    let s = scripted(vec![
        Build::Ok(Behaviour::DieAtOnce),
        Build::Fail,
        Build::Ok(Behaviour::DieAtOnce), // built, but lost before answering: still failing
        Build::Fail,
        Build::Ok(Behaviour::AnswerThenRun),
    ]);
    let k = kernel(Arc::new(MemStore::new()), s.factory.clone(), tmp.path());
    let mut events = k.subscribe();
    k.start_capture().await.unwrap();
    wait_until(|| calls(&s) == 5).await;
    wait_until(|| state(&k) == CaptureHealthState::Running).await;
    // The recovery toast is sent when the supervisor sees the answer.
    tokio::time::sleep(Duration::from_secs(1)).await;
    let t = toasts(&mut events);
    let errors = t.iter().filter(|t| t.0 == ToastLevel::Error).count();
    let infos: Vec<_> = t.iter().filter(|t| t.0 == ToastLevel::Info).collect();
    assert_eq!(errors, 1, "{t:?}");
    assert_eq!(infos.len(), 1, "{t:?}");
    assert_eq!(infos[0].1, "Capture recovered");
    k.stop_capture().await;
}

#[tokio::test(start_paused = true)]
async fn reload_while_halted_restarts_with_the_new_selection() {
    let tmp = tempfile::tempdir().unwrap();
    let store = Arc::new(MemStore::new());
    store.set_setting("capture.monitors", "[1]").await.unwrap();
    let count = Arc::new(AtomicUsize::new(2));
    let s = scripted(vec![
        Build::Ok(Behaviour::AnswerThenTopology),
        Build::Ok(Behaviour::AnswerThenRun),
    ]);
    let k = kernel(store.clone(), s.factory.clone(), tmp.path());
    k.set_monitor_enumerator(enumerator(count.clone()));
    k.start_capture().await.unwrap();
    count.store(1, Ordering::SeqCst); // monitor 1 is gone
    wait_until(|| {
        readiness(&k)
            .1
            .is_some_and(|d| d.contains("selected monitor 1"))
    })
    .await;
    // The user re-selects; settings reload capture while intent is on.
    store.set_setting("capture.monitors", "[0]").await.unwrap();
    k.reload_capture().await.unwrap();
    assert_eq!(calls(&s), 2);
    assert_eq!(s.calls.lock().unwrap()[1].1, vec![0]);
    wait_until(|| state(&k) == CaptureHealthState::Running).await;
    k.stop_capture().await;
}

#[tokio::test(start_paused = true)]
async fn a_source_that_answers_then_dies_keeps_backing_off() {
    let tmp = tempfile::tempdir().unwrap();
    let s = scripted(vec![Build::Ok(Behaviour::AnswerThenDie)]);
    let k = kernel(Arc::new(MemStore::new()), s.factory.clone(), tmp.path());
    k.start_capture().await.unwrap();
    wait_until(|| calls(&s) == 5).await;
    let at: Vec<Instant> = s.calls.lock().unwrap().iter().map(|c| c.0).collect();
    let gaps: Vec<u64> = at.windows(2).map(|w| (w[1] - w[0]).as_secs()).collect();
    assert_eq!(gaps, [0, 2, 4, 8], "answering once is not stability");
    k.stop_capture().await;
}

#[tokio::test(start_paused = true)]
async fn each_topology_change_is_one_immediate_rebuild_without_toasts() {
    let tmp = tempfile::tempdir().unwrap();
    let s = scripted(vec![
        Build::Ok(Behaviour::AnswerThenTopology),
        Build::Ok(Behaviour::AnswerThenTopology), // a second change 5 s after the first
        Build::Ok(Behaviour::AnswerThenRun),
    ]);
    let k = kernel(Arc::new(MemStore::new()), s.factory.clone(), tmp.path());
    let mut events = k.subscribe();
    k.start_capture().await.unwrap();
    wait_until(|| calls(&s) == 3).await;
    wait_until(|| state(&k) == CaptureHealthState::Running).await;
    let at: Vec<Instant> = s.calls.lock().unwrap().iter().map(|c| c.0).collect();
    let gaps: Vec<u64> = at.windows(2).map(|w| (w[1] - w[0]).as_secs()).collect();
    assert_eq!(gaps, [5, 5], "no backoff between topology rebuilds");
    assert_eq!(k.health_status("v".into(), 0).capture.rebuilds_total, 2);
    assert!(toasts(&mut events).is_empty());
    k.stop_capture().await;
}

#[tokio::test(start_paused = true)]
async fn a_silent_stall_probe_is_one_immediate_rebuild() {
    let tmp = tempfile::tempdir().unwrap();
    let s = scripted(vec![
        Build::Ok(Behaviour::AnswerThenStall(MonitorCycleOutcome::Unchanged)),
        Build::Ok(Behaviour::AnswerThenRun),
    ]);
    let k = kernel(Arc::new(MemStore::new()), s.factory.clone(), tmp.path());
    let mut events = k.subscribe();
    k.start_capture().await.unwrap();
    wait_until(|| calls(&s) == 2).await;
    wait_until(|| state(&k) == CaptureHealthState::Running).await;
    tokio::time::sleep(Duration::from_secs(1)).await;
    let at: Vec<Instant> = s.calls.lock().unwrap().iter().map(|c| c.0).collect();
    assert_eq!(
        (at[1] - at[0]).as_secs(),
        STALL_AFTER.as_secs(),
        "a stall on a source that delivered frames rebuilds at once (new episode)"
    );
    assert_eq!(k.health_status("v".into(), 0).capture.rebuilds_total, 1);
    let t = toasts(&mut events);
    assert_eq!(
        t,
        [
            (
                ToastLevel::Error,
                "Capture source lost; recovering".to_string()
            ),
            (ToastLevel::Info, "Capture recovered".to_string()),
        ]
    );
    k.stop_capture().await;
}

#[tokio::test(start_paused = true)]
async fn a_rebuilt_source_that_never_delivers_backs_off_inside_one_episode() {
    let tmp = tempfile::tempdir().unwrap();
    let s = scripted(vec![
        Build::Ok(Behaviour::AnswerThenStall(MonitorCycleOutcome::NoFrame)),
        Build::Ok(Behaviour::AnswerThenStall(MonitorCycleOutcome::NoFrame)),
        Build::Ok(Behaviour::AnswerThenRun),
    ]);
    let k = kernel(Arc::new(MemStore::new()), s.factory.clone(), tmp.path());
    let mut events = k.subscribe();
    k.start_capture().await.unwrap();
    wait_until(|| calls(&s) == 3).await;
    wait_until(|| state(&k) == CaptureHealthState::Running).await;
    tokio::time::sleep(Duration::from_secs(1)).await;
    let at: Vec<Instant> = s.calls.lock().unwrap().iter().map(|c| c.0).collect();
    let gaps: Vec<u64> = at.windows(2).map(|w| (w[1] - w[0]).as_secs()).collect();
    assert_eq!(
        gaps,
        [
            STALL_AFTER.as_secs(),
            STALL_AFTER.as_secs() + REBUILD_BACKOFF_START.as_secs()
        ],
        "the second stall of a source that never delivered is a failed attempt"
    );
    assert_eq!(k.health_status("v".into(), 0).capture.rebuilds_total, 2);
    let t = toasts(&mut events);
    let errors = t.iter().filter(|t| t.0 == ToastLevel::Error).count();
    let infos = t.iter().filter(|t| t.0 == ToastLevel::Info).count();
    assert_eq!(errors, 1, "one error toast per episode: {t:?}");
    // "Recovered" means the rebuilt source answered a cycle, so the second build (which
    // answered `no_frame` and stalled again) announced recovery too (`03 §7k`).
    assert_eq!(infos, 2, "one recovery toast per answered rebuild: {t:?}");
    k.stop_capture().await;
}

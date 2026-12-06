//! Observed capture health and the heartbeat through the kernel's factory seam (`03 §7f.6`,
//! `§9`; A158). Paused clock, non-blocking in-memory store (see `support/mem_store.rs`).

use std::collections::VecDeque;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use image::{Rgba, RgbaImage};

use kernel::{CaptureFactory, Kernel, KernelEvent, HEARTBEAT_INTERVAL};
use traits::{
    CaptureCycleObserver, CaptureCycleReport, CaptureHealthState, CaptureSkipReason, CaptureSource,
    CapturedFrame, MonitorCycle, MonitorCycleOutcome, MonitorInfo, OcrProvider, OcrResult,
    Readiness, Result,
};

#[path = "support/mem_store.rs"]
mod mem_store;
use mem_store::MemStore;

/// One scripted step of a fake capture source.
enum Step {
    Report(CaptureCycleReport),
    Yield(CapturedFrame),
    Shutdown,
}

/// A source that replays a script: reports go to the installed observer, frames are yielded,
/// and after the script it waits forever.
struct ScriptedSource {
    steps: VecDeque<Step>,
    observer: Option<Arc<dyn CaptureCycleObserver>>,
}

#[async_trait]
impl CaptureSource for ScriptedSource {
    fn monitors(&self) -> Vec<MonitorInfo> {
        vec![MonitorInfo {
            index: 0,
            name: "FAKE".into(),
            width: 4,
            height: 4,
            is_primary: true,
        }]
    }
    async fn next_frame(&mut self) -> Result<Option<CapturedFrame>> {
        while let Some(step) = self.steps.pop_front() {
            match step {
                Step::Report(report) => {
                    if let Some(observer) = &self.observer {
                        observer.on_cycle(&report);
                    }
                }
                Step::Yield(frame) => return Ok(Some(frame)),
                Step::Shutdown => return Ok(None),
            }
        }
        std::future::pending().await
    }
    fn set_cycle_observer(&mut self, observer: Arc<dyn CaptureCycleObserver>) {
        self.observer = Some(observer);
    }
}

/// OCR that fails for one marked frame (`captured_at == FAILING_FRAME_AT`).
struct MarkedOcr;
const FAILING_FRAME_AT: i64 = 13;

#[async_trait]
impl OcrProvider for MarkedOcr {
    async fn recognize(&self, frame: &CapturedFrame) -> Result<OcrResult> {
        anyhow::ensure!(
            frame.captured_at != FAILING_FRAME_AT,
            "scripted OCR failure"
        );
        Ok(OcrResult {
            text: String::new(),
            mean_confidence: 1.0,
            engine: "fake".into(),
            spans: Vec::new(),
        })
    }
}

fn frame(captured_at: i64) -> CapturedFrame {
    CapturedFrame {
        monitor_index: 0,
        width: 4,
        height: 4,
        captured_at,
        pixels: Arc::new(RgbaImage::from_pixel(4, 4, Rgba([1, 2, 3, 255]))),
        content_hash: format!("h{captured_at}"),
        app_hint: None,
        window_title: None,
        target_rect: None,
        foreground_hwnd: None,
        trigger: traits::CaptureTrigger::Timer,
        demanded: false,
    }
}

fn gate(reason: CaptureSkipReason) -> Step {
    Step::Report(CaptureCycleReport {
        at_ms: 1,
        gate: Some(reason),
        monitors: Vec::new(),
    })
}

fn outcomes(list: &[MonitorCycleOutcome]) -> Step {
    Step::Report(CaptureCycleReport {
        at_ms: 1,
        gate: None,
        monitors: list
            .iter()
            .enumerate()
            .map(|(i, &outcome)| MonitorCycle {
                index: i as u32,
                outcome,
            })
            .collect(),
    })
}

fn scripted_factory(steps: impl Fn() -> Vec<Step> + Send + Sync + 'static) -> CaptureFactory {
    Arc::new(move |_cfg, _rx| {
        Ok(Box::new(ScriptedSource {
            steps: steps().into(),
            observer: None,
        }) as Box<dyn CaptureSource>)
    })
}

fn kernel(store: Arc<MemStore>, factory: CaptureFactory, dir: &std::path::Path) -> Kernel {
    Kernel::new(
        store,
        Arc::new(MarkedOcr),
        factory,
        dir.join("frames"),
        Readiness::default(),
    )
}

/// Yields (and lets the paused clock move a little) until `cond` holds.
async fn wait_until(mut cond: impl FnMut() -> bool) {
    for _ in 0..1_000 {
        if cond() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    panic!("condition never held");
}

#[tokio::test(start_paused = true)]
async fn every_gate_and_outcome_increments_its_reason() {
    let tmp = tempfile::tempdir().unwrap();
    let store = Arc::new(MemStore::new());
    let factory = scripted_factory(|| {
        vec![
            gate(CaptureSkipReason::Locked),
            gate(CaptureSkipReason::OwnWindow),
            gate(CaptureSkipReason::ExcludedApp),
            outcomes(&[
                MonitorCycleOutcome::Frame,
                MonitorCycleOutcome::Unchanged,
                MonitorCycleOutcome::NoFrame,
                MonitorCycleOutcome::Error,
            ]),
            Step::Yield(frame(FAILING_FRAME_AT)),
            Step::Yield(frame(42)),
        ]
    });
    let kernel = kernel(store.clone(), factory, tmp.path());
    let mut events = kernel.subscribe();
    kernel.start_capture().await.unwrap();
    // The good frame is the last scripted step; its tick means the script is done.
    loop {
        if let KernelEvent::CaptureTick(tick) = events.recv().await.unwrap() {
            assert_eq!(tick.captured_at, 42);
            break;
        }
    }
    let live = kernel.health_status("v".into(), 0);
    assert_eq!(live.capture.state, CaptureHealthState::Running);
    assert!(live.capturing);
    assert_eq!(live.capture.last_frame_at, Some(42));
    assert_eq!(live.capture.window.window_secs, 0, "no window closed yet");

    kernel.start_health_heartbeat(None);
    tokio::time::sleep(HEARTBEAT_INTERVAL + Duration::from_secs(1)).await;
    let health = kernel.health_status("v".into(), 0);
    let w = &health.capture.window;
    assert!(w.window_secs > 0);
    let count = |r: CaptureSkipReason| {
        w.skipped
            .iter()
            .find(|s| s.reason == r)
            .map(|s| s.count)
            .unwrap()
    };
    assert_eq!(
        w.skipped.iter().map(|s| s.reason).collect::<Vec<_>>(),
        CaptureSkipReason::ALL.to_vec(),
        "every reason listed, in order"
    );
    for reason in [
        CaptureSkipReason::Locked,
        CaptureSkipReason::OwnWindow,
        CaptureSkipReason::ExcludedApp,
        CaptureSkipReason::Unchanged,
        CaptureSkipReason::NoFrame,
        CaptureSkipReason::CaptureError,
        CaptureSkipReason::ProcessError,
    ] {
        assert_eq!(count(reason), 1, "{reason:?}");
    }
    assert_eq!(count(CaptureSkipReason::OcrTimeout), 0);
    assert_eq!(count(CaptureSkipReason::LowDisk), 0);
    assert_eq!((w.grabbed, w.stored), (2, 1));
    assert_eq!(store.frames_inserted.load(Ordering::SeqCst), 1);
}

#[tokio::test(start_paused = true)]
async fn snapshot_refreshes_while_capture_is_off() {
    let tmp = tempfile::tempdir().unwrap();
    let store = Arc::new(MemStore::new());
    let kernel = kernel(store.clone(), scripted_factory(Vec::new), tmp.path());
    kernel.start_health_heartbeat(None);
    wait_until(|| kernel.health_status("v".into(), 0).snapshot_at.is_some()).await;
    let first = kernel.health_status("v".into(), 0);
    assert_eq!(first.capture.state, CaptureHealthState::Off);
    assert!(!first.capturing);
    assert_eq!(first.dead_jobs, 0);
    assert_eq!(first.disk.db_bytes, Some(8192));

    store.dead_marker.store(5, Ordering::SeqCst);
    tokio::time::sleep(HEARTBEAT_INTERVAL + Duration::from_secs(1)).await;
    let later = kernel.health_status("v".into(), 0);
    assert_eq!(later.dead_jobs, 5, "the tick refreshed with capture off");
    assert_eq!(later.capture.state, CaptureHealthState::Off);
    assert!(store.health_reads.load(Ordering::SeqCst) >= 2);
}

#[tokio::test(start_paused = true)]
async fn lost_source_reads_recovering_until_the_user_stops() {
    let tmp = tempfile::tempdir().unwrap();
    let store = Arc::new(MemStore::new());
    let factory =
        scripted_factory(|| vec![outcomes(&[MonitorCycleOutcome::NoFrame]), Step::Shutdown]);
    let kernel = kernel(store, factory, tmp.path());
    kernel.start_capture().await.unwrap();
    // The supervisor rebuilds the lost source (`03 §7k`); between attempts, intent is on,
    // there is no handle and health reads `recovering`.
    wait_until(|| {
        kernel.health_status("v".into(), 0).capture.state == CaptureHealthState::Recovering
    })
    .await;
    assert!(!kernel.health_status("v".into(), 0).capturing);
    kernel.stop_capture().await;
    assert_eq!(
        kernel.health_status("v".into(), 0).capture.state,
        CaptureHealthState::Off
    );
}

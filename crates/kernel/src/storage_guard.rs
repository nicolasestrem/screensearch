//! Low-disk capture pause (`03 §8` `storage.min_free_gb`, A166, `06` #166).
//!
//! The 60 s heartbeat probes free space on the app-data volume through the
//! [`traits::DiskProbe`] seam (the Win32 call lives in the composition root) and hands the
//! reading to [`LowDiskGuard::observe`], independently of the heartbeat's store read so a
//! wedged store cannot keep capture writing onto a full disk. Below `storage.min_free_gb`
//! the capture loop stores nothing (skip `low_disk`), `readiness.capture` reads
//! `error` "low disk space" while capture intent is on, and one toast is emitted per episode.
//! Capture resumes by itself once free space is back at the threshold + 1 GiB.
//!
//! An unmeasurable reading (`None`) never pauses and never resumes: the state holds.

use std::sync::{Arc, RwLock};

use tokio::sync::broadcast;
use traits::{AdvancedConfig, ComponentStatus, Readiness, Toast, ToastLevel};

use crate::capture_health::CaptureHealthTracker;
use crate::events::KernelEvent;

/// Hysteresis above the threshold before capture resumes, so a volume hovering at the
/// threshold does not flap between paused and running every heartbeat.
pub const LOW_DISK_RESUME_MARGIN_BYTES: u64 = 1 << 30;

/// The `readiness.capture` detail while paused; also how a resume recognizes its own error.
pub const LOW_DISK_DETAIL: &str = "low disk space";

const GIB: u64 = 1 << 30;

/// Whether capture should be paused after a reading of `free` bytes, given whether it is
/// paused now. Enter strictly below the threshold; leave at the threshold + the margin.
pub(crate) fn next_low_disk(paused: bool, free: Option<u64>, min_free_bytes: u64) -> bool {
    match free {
        None => paused,
        Some(free) if paused => free < min_free_bytes.saturating_add(LOW_DISK_RESUME_MARGIN_BYTES),
        Some(free) => free < min_free_bytes,
    }
}

/// Applies each heartbeat's free-space reading to capture (see the module docs).
pub(crate) struct LowDiskGuard {
    pub(crate) tracker: Arc<CaptureHealthTracker>,
    pub(crate) readiness: Arc<RwLock<Readiness>>,
    pub(crate) events: broadcast::Sender<KernelEvent>,
    pub(crate) advanced: Arc<RwLock<AdvancedConfig>>,
}

impl LowDiskGuard {
    fn min_free_bytes(&self) -> u64 {
        let gb = self
            .advanced
            .read()
            .expect("advanced config lock poisoned")
            .storage
            .min_free_gb;
        u64::from(gb).saturating_mul(GIB)
    }

    fn capture_readiness(&self) -> (ComponentStatus, Option<String>) {
        let r = self.readiness.read().expect("readiness lock poisoned");
        (r.capture.status, r.capture.detail.clone())
    }

    fn shows_low_disk(&self) -> bool {
        let (status, detail) = self.capture_readiness();
        status == ComponentStatus::Error && detail.as_deref() == Some(LOW_DISK_DETAIL)
    }

    /// One heartbeat's reading. Re-asserts the readiness error on every paused tick (a
    /// capture start or a supervised rebuild may have set `Ready` meanwhile); the toast and
    /// the `warn` fire once, on entry.
    pub(crate) fn observe(&self, free: Option<u64>) {
        let min_free = self.min_free_bytes();
        let was = self.tracker.low_disk();
        let now = next_low_disk(was, free, min_free);
        if now != was {
            self.tracker.set_low_disk(now);
            if now {
                tracing::warn!(
                    free_bytes = free.unwrap_or(0),
                    min_free_bytes = min_free,
                    "capture paused: low disk space on the data volume"
                );
                let _ = self.events.send(KernelEvent::Toast(Toast {
                    level: ToastLevel::Warning,
                    message: "Capture paused: low disk space. It resumes when space is freed."
                        .to_string(),
                }));
            } else {
                tracing::info!(
                    free_bytes = free.unwrap_or(0),
                    min_free_bytes = min_free,
                    "capture resumed: disk space recovered"
                );
                // Restore only our own error, and only while a loop is installed; any other
                // capture state belongs to the controller and supervisor.
                if self.shows_low_disk() && self.tracker.is_capturing() {
                    crate::set_capture_readiness(
                        &self.readiness,
                        &self.events,
                        ComponentStatus::Ready,
                        None,
                    );
                }
            }
        }
        if now && self.tracker.intent() && !self.shows_low_disk() {
            crate::set_capture_readiness(
                &self.readiness,
                &self.events,
                ComponentStatus::Error,
                Some(LOW_DISK_DETAIL.to_string()),
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use traits::ComponentReadiness;

    const MIN: u64 = 5 * GIB;

    #[test]
    fn enters_strictly_below_and_leaves_at_threshold_plus_margin() {
        assert!(
            !next_low_disk(false, Some(MIN), MIN),
            "at the threshold is fine"
        );
        assert!(next_low_disk(false, Some(MIN - 1), MIN));
        assert!(
            next_low_disk(true, Some(MIN), MIN),
            "still paused at the threshold"
        );
        assert!(next_low_disk(true, Some(MIN + GIB - 1), MIN));
        assert!(
            !next_low_disk(true, Some(MIN + GIB), MIN),
            "resumes at threshold + 1 GiB"
        );
        assert!(
            next_low_disk(true, None, MIN),
            "an unmeasured reading holds the state"
        );
        assert!(!next_low_disk(false, None, MIN));
    }

    fn guard() -> (LowDiskGuard, broadcast::Receiver<KernelEvent>) {
        let (events, rx) = broadcast::channel(16);
        let tracker = Arc::new(CaptureHealthTracker::new());
        // The window production passes for a default configuration (capture supervisor).
        let window = crate::capture_health::running_window_ms(&crate::settings::capture_config(
            &traits::Settings::default(),
            &AdvancedConfig::default(),
        ));
        tracker.handle_installed(1, window);
        let readiness = Readiness {
            capture: ComponentReadiness {
                status: ComponentStatus::Ready,
                detail: None,
            },
            ..Readiness::default()
        };
        (
            LowDiskGuard {
                tracker,
                readiness: Arc::new(RwLock::new(readiness)),
                events,
                advanced: Arc::new(RwLock::new(AdvancedConfig::default())),
            },
            rx,
        )
    }

    fn toasts(rx: &mut broadcast::Receiver<KernelEvent>) -> usize {
        let mut n = 0;
        while let Ok(ev) = rx.try_recv() {
            if matches!(ev, KernelEvent::Toast(_)) {
                n += 1;
            }
        }
        n
    }

    /// Below `storage.min_free_gb` capture pauses with a readiness error and one toast;
    /// it stays paused until the threshold + 1 GiB, then resumes and clears its own error.
    #[test]
    fn pauses_below_threshold_and_resumes_with_hysteresis() {
        let (g, mut rx) = guard();
        let min = 5 * GIB; // the default `storage.min_free_gb`
        g.observe(Some(min + 10 * GIB));
        assert!(!g.tracker.low_disk());
        assert_eq!(toasts(&mut rx), 0);

        g.observe(Some(min - 1));
        assert!(g.tracker.low_disk());
        assert!(g.shows_low_disk());
        // A capture rebuild sets Ready while still paused: the next tick re-asserts the error
        // without a second toast.
        crate::set_capture_readiness(&g.readiness, &g.events, ComponentStatus::Ready, None);
        g.observe(Some(min + GIB / 2));
        assert!(g.tracker.low_disk(), "inside the hysteresis band");
        assert!(g.shows_low_disk());
        g.observe(None);
        assert!(g.tracker.low_disk(), "an unmeasured tick holds");
        assert_eq!(toasts(&mut rx), 1, "one toast per episode");

        g.observe(Some(min + GIB));
        assert!(!g.tracker.low_disk());
        assert_eq!(g.capture_readiness(), (ComponentStatus::Ready, None));
    }

    /// With capture intent off the pause still applies (a later start stores nothing), but
    /// readiness is left alone: it is not an error to be low on disk while capture is off.
    #[test]
    fn intent_off_pauses_without_touching_readiness() {
        let (g, _rx) = guard();
        g.tracker.intent_off();
        let before = g.capture_readiness();
        g.observe(Some(0));
        assert!(g.tracker.low_disk());
        assert_eq!(g.capture_readiness(), before);
    }
}

//! Pure stall accounting for capture-supervision trigger 4 (`03 §7k`, A159; maintainer ruling
//! 2026-12-07 on trap 6).
//!
//! On WGC a healthy static screen and a stalled source look the same from one cycle: the
//! frame pool stays empty, so every monitor reports `no_frame`. Stall evidence ([`StallClock`])
//! is therefore only a reason to *probe*: the capture source recreates the frame pool (which
//! makes WGC redeliver the current desktop) and waits a bounded time for a frame. A probe that
//! yields a frame resets the clock and is not a rebuild; only a probe that also yields nothing
//! asks the kernel to rebuild the source.
//!
//! Shared here (no implementation crate depends on another, `03 §2`): the capture source is
//! the one component that can both run the probe and read the lock and input state, and the
//! kernel re-exports the types.

use crate::{CaptureCycleReport, CaptureSkipReason, MonitorCycleOutcome};

/// Stall evidence needs keyboard/mouse input younger than this (A159 trigger 4).
pub const STALL_INPUT_FRESH_MS: i64 = 60_000;

/// Whether the user counts as present: the session is unlocked and the last keyboard/mouse
/// input is younger than [`STALL_INPUT_FRESH_MS`] (`None` = unknown, treated as not active).
fn active(locked: bool, input_age_ms: Option<i64>) -> bool {
    !locked && input_age_ms.is_some_and(|age| age < STALL_INPUT_FRESH_MS)
}

/// Whether any monitor of the cycle got a frame from WGC (stored or rejected as unchanged).
fn delivered(report: &CaptureCycleReport) -> bool {
    report.monitors.iter().any(|m| {
        matches!(
            m.outcome,
            MonitorCycleOutcome::Frame | MonitorCycleOutcome::Unchanged
        )
    })
}

/// Stall evidence for A159 trigger 4. A cycle where every captured monitor reported
/// `no_frame` while the session was unlocked and the user was active starts (or continues)
/// the stall timer. A frame or `unchanged` on any monitor resets it. Gated cycles (lock, own
/// window, excluded app), cycles while the user is idle or the session is locked, and
/// error-only or partly own-window cycles neither count nor reset (trap 7).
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
        if delivered(report) {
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
        let all_no_frame = !report.monitors.is_empty()
            && report
                .monitors
                .iter()
                .all(|m| m.outcome == MonitorCycleOutcome::NoFrame);
        if !gated && active(locked, input_age_ms) && all_no_frame && self.since.is_none() {
            self.since = Some(now);
        }
    }

    /// How long the current stall has lasted at `now`, if one is running.
    pub fn stalled_for_ms(&self, now: i64) -> Option<i64> {
        self.since.map(|since| (now - since).max(0))
    }

    /// Clears the evidence (a probe judged the source).
    pub fn reset(&mut self) {
        self.since = None;
    }
}

/// What a liveness probe found (`03 §7k` trigger 4).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProbeVerdict {
    /// WGC delivered a frame on a probed monitor (stored or `unchanged`): the source is alive.
    /// The stall clock is reset; this is not a rebuild.
    Answered,
    /// No probed monitor delivered a frame within the bounded wait (`no_frame` or `error`
    /// on every one): the source is rebuilt.
    Silent,
}

/// Trigger 4's decision logic: stall evidence from [`StallClock`], the probe it leads to, and
/// the verdict on that probe. `capture.stall_rebuild_secs` = `0` disables it (triggers 1–3
/// stay).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StallWatch {
    clock: StallClock,
    /// `None` = disabled.
    threshold_ms: Option<i64>,
}

impl StallWatch {
    /// `stall_rebuild_secs` is the sanitized `capture.stall_rebuild_secs`; `0` disables.
    pub fn new(stall_rebuild_secs: u32) -> Self {
        Self {
            clock: StallClock::default(),
            threshold_ms: (stall_rebuild_secs > 0).then(|| i64::from(stall_rebuild_secs) * 1_000),
        }
    }

    /// Feeds one ordinary (non-probe) cycle; see [`StallClock::observe`].
    pub fn observe(
        &mut self,
        report: &CaptureCycleReport,
        locked: bool,
        input_age_ms: Option<i64>,
        now: i64,
    ) {
        if self.threshold_ms.is_some() {
            self.clock.observe(report, locked, input_age_ms, now);
        }
    }

    /// Whether the next capture cycle should be a liveness probe: enabled, the stall has
    /// lasted `capture.stall_rebuild_secs`, and the evidence conditions still hold now
    /// (unlocked, input younger than [`STALL_INPUT_FRESH_MS`]). The caller probes only a cycle
    /// that reads every captured monitor (no privacy gate, no own-window skip, no
    /// `capture_now` demand); otherwise the probe waits for the next such cycle.
    pub fn probe_due(&self, locked: bool, input_age_ms: Option<i64>, now: i64) -> bool {
        match (self.threshold_ms, self.clock.stalled_for_ms(now)) {
            (Some(threshold), Some(stalled)) => {
                stalled >= threshold && active(locked, input_age_ms)
            }
            _ => false,
        }
    }

    /// Judges a probe cycle's report and resets the stall clock either way: an answered probe
    /// clears the evidence, and a silent one hands the source to the supervisor, so a new
    /// stall must accumulate in full before the next probe.
    pub fn on_probe(&mut self, report: &CaptureCycleReport) -> ProbeVerdict {
        self.clock.reset();
        if delivered(report) {
            ProbeVerdict::Answered
        } else {
            ProbeVerdict::Silent
        }
    }

    /// How long the current stall has lasted at `now`, if one is running.
    pub fn stalled_for_ms(&self, now: i64) -> Option<i64> {
        self.clock.stalled_for_ms(now)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::MonitorCycle;

    const ACTIVE: Option<i64> = Some(1_000);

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

    fn all_no_frame() -> CaptureCycleReport {
        report(
            None,
            &[MonitorCycleOutcome::NoFrame, MonitorCycleOutcome::NoFrame],
        )
    }

    #[test]
    fn stall_starts_on_all_no_frame_while_active() {
        let mut clock = StallClock::default();
        clock.observe(&all_no_frame(), false, ACTIVE, 10_000);
        clock.observe(&all_no_frame(), false, ACTIVE, 20_000);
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

    /// A watch whose stall has run for `secs` seconds of active, all-`no_frame` cycles.
    fn stalled_watch(threshold_secs: u32, secs: i64) -> (StallWatch, i64) {
        let mut watch = StallWatch::new(threshold_secs);
        let mut now = 0;
        while now <= secs * 1_000 {
            watch.observe(&all_no_frame(), false, ACTIVE, now);
            now += 3_000;
        }
        (watch, secs * 1_000)
    }

    #[test]
    fn a_probe_is_due_only_after_the_threshold_while_active() {
        let (watch, now) = stalled_watch(300, 300);
        assert!(!watch.probe_due(false, ACTIVE, now - 1));
        assert!(watch.probe_due(false, ACTIVE, now));
        // The evidence conditions must still hold for the probe cycle itself.
        assert!(!watch.probe_due(true, ACTIVE, now), "locked");
        assert!(
            !watch.probe_due(false, Some(STALL_INPUT_FRESH_MS), now),
            "idle"
        );
        assert!(!watch.probe_due(false, None, now), "input age unknown");
        assert!(
            !StallWatch::new(300).probe_due(false, ACTIVE, i64::MAX),
            "no evidence, no probe"
        );
    }

    #[test]
    fn a_probe_that_yields_a_frame_is_not_a_rebuild_and_resets_the_clock() {
        for answered in [MonitorCycleOutcome::Frame, MonitorCycleOutcome::Unchanged] {
            let (mut watch, now) = stalled_watch(60, 61);
            assert!(watch.probe_due(false, ACTIVE, now));
            let probe = report(None, &[MonitorCycleOutcome::NoFrame, answered]);
            assert_eq!(
                watch.on_probe(&probe),
                ProbeVerdict::Answered,
                "{answered:?}"
            );
            assert_eq!(
                watch.stalled_for_ms(now),
                None,
                "{answered:?} resets the clock"
            );
            assert!(!watch.probe_due(false, ACTIVE, now));
            // A new stall must accumulate in full before the next probe.
            watch.observe(&all_no_frame(), false, ACTIVE, now + 1);
            assert!(!watch.probe_due(false, ACTIVE, now + 60_000));
            assert!(watch.probe_due(false, ACTIVE, now + 60_001));
        }
    }

    #[test]
    fn a_probe_that_yields_nothing_rebuilds() {
        for silent in [
            vec![MonitorCycleOutcome::NoFrame, MonitorCycleOutcome::NoFrame],
            // A failed pool recreate or read-back is no frame either.
            vec![MonitorCycleOutcome::NoFrame, MonitorCycleOutcome::Error],
            vec![MonitorCycleOutcome::Error],
        ] {
            let (mut watch, now) = stalled_watch(300, 400);
            assert!(watch.probe_due(false, ACTIVE, now));
            assert_eq!(
                watch.on_probe(&report(None, &silent)),
                ProbeVerdict::Silent,
                "{silent:?}"
            );
            // The source goes to the supervisor; the clock does not ask again at once.
            assert!(!watch.probe_due(false, ACTIVE, now));
        }
    }

    #[test]
    fn zero_disables_the_stall_trigger() {
        let (watch, now) = stalled_watch(0, 3_600 * 2);
        assert_eq!(watch.stalled_for_ms(now), None);
        assert!(!watch.probe_due(false, ACTIVE, now));
        assert!(!watch.probe_due(false, ACTIVE, i64::MAX));
    }
}

//! Per-app UIA circuit breaker and walk guard — pure, no Win32, unit-tested in CI.
//!
//! ## Why
//! A UIA tree walk is synchronous cross-process COM marshalled onto the *target* app's UI
//! thread. Chromium/Electron apps (Chrome, Edge, Codex, Claude Desktop, VS Code, Discord…)
//! keep large accessibility trees, so a walk can consume the whole latency budget or time out
//! — and, worse, the first walk flips the whole browser process into accessibility mode
//! (sticky for that process's lifetime). We can't undo that stickiness from here, but we can
//! stop *re-hammering* an app that has repeatedly struggled: after
//! [`BREAKER_CONSECUTIVE_BAD`] consecutive bad walks against one app, the breaker opens for
//! that app and every subsequent frame goes straight to OCR for the opening's cooldown. A
//! single good walk resets the streak. State is keyed by the frame's foreground `app_hint`.
//!
//! ## Walk guard (`03 §8` "UIA walk guard", `06` #165)
//! - **Escalation.** The k-th opening for an app lasts `BREAKER_BASE_COOLDOWN_MS ×
//!   BREAKER_ESCALATION^(k−1)` (30 min, 2 h, 8 h, 32 h, 128 h), capped at
//!   [`BREAKER_MAX_COOLDOWN_MS`] (7 days). `k` is the app's level plus one.
//! - **Decay.** Every full [`BREAKER_DECAY_MS`] (7 days) since the app's last opening drops one
//!   level, so a k-th opening "within a rolling 7 days" escalates while a long-quiet app starts
//!   lower again. The decay is applied when the next opening happens.
//! - **One strike.** A single walk of at least [`ONE_STRIKE_BUDGET_MULTIPLE`] × the latency
//!   budget ([`is_one_strike`]) opens the breaker immediately ([`AppBreaker::record_one_strike`]).
//! - **Persistence.** The levels, open-until and last-opened times survive a restart as the
//!   internal KV row `uia.breaker_state` ([`AppBreaker::to_json`] / [`AppBreaker::from_json`]).
//!   Times are therefore **wall-clock epoch milliseconds**; a loaded open-until more than the
//!   maximum cooldown ahead (a clock rollback) is capped on load.
//!
//! Per the user decision for the 0.3.0 surface-reduction arc these are **named constants, not
//! settings** (`07` #92, amended by `06` #165).
//!
//! Time is injected (`now_ms`) so every decision is deterministic and testable; the composite
//! ([`crate::UiaTextProvider`]'s caller in `src-tauri`) supplies the wall clock.

use std::collections::{BTreeMap, HashMap};

use serde::{Deserialize, Serialize};

/// Consecutive bad walks against one app before its breaker opens.
pub const BREAKER_CONSECUTIVE_BAD: u32 = 3;
/// The first opening's cooldown (UIA skipped → OCR carries that app's frames). 30 min.
pub const BREAKER_BASE_COOLDOWN_MS: u64 = 30 * 60 * 1000;
/// Each further opening (one level up) multiplies the cooldown by this factor.
pub const BREAKER_ESCALATION: u32 = 4;
/// The longest cooldown any opening gets. 7 days.
pub const BREAKER_MAX_COOLDOWN_MS: u64 = 7 * 24 * 60 * 60 * 1000;
/// Each full stretch this long without an opening drops the app one level. 7 days.
pub const BREAKER_DECAY_MS: u64 = 7 * 24 * 60 * 60 * 1000;
/// A single walk this many times the latency budget opens the breaker at once (3 s at the
/// default 150 ms budget).
pub const ONE_STRIKE_BUDGET_MULTIPLE: u32 = 20;
/// Every walk at least this long (worker-measured wall time) logs one unsampled warning with
/// its app; shorter over-budget walks stay sampled.
pub const SLOW_WALK_WARN_MS: u64 = 1000;

/// Whether a walk is slow enough for the unsampled warning (`03 §8` "UIA walk guard").
pub fn is_slow_walk(elapsed_ms: u64) -> bool {
    elapsed_ms >= SLOW_WALK_WARN_MS
}

/// Whether one walk is long enough to open the breaker on its own: at least
/// [`ONE_STRIKE_BUDGET_MULTIPLE`] × the latency budget (a zero budget counts as 1 ms).
pub fn is_one_strike(elapsed_ms: u64, budget_ms: u64) -> bool {
    elapsed_ms
        >= budget_ms
            .max(1)
            .saturating_mul(u64::from(ONE_STRIKE_BUDGET_MULTIPLE))
}

/// How a walk ended, for the slow-walk warning's `end` field.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WalkEndLabel {
    /// The walk returned text.
    Completed,
    /// The walk returned an error (thin yield, wrong monitor, no element, …).
    Error,
    /// The caller's hard timeout or teardown cancelled the walk.
    Cancelled,
}

impl WalkEndLabel {
    /// Classifies a finished walk: cancellation wins over the outcome.
    pub fn classify(ok: bool, cancelled: bool) -> Self {
        if cancelled {
            Self::Cancelled
        } else if ok {
            Self::Completed
        } else {
            Self::Error
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Completed => "completed",
            Self::Error => "error",
            Self::Cancelled => "cancelled",
        }
    }
}

/// The cooldown of an app's k-th opening (`k >= 1`): `BASE × ESCALATION^(k−1)`, capped at
/// [`BREAKER_MAX_COOLDOWN_MS`].
pub fn cooldown_for_opening(k: u32) -> u64 {
    let factor = u64::from(BREAKER_ESCALATION).saturating_pow(k.saturating_sub(1));
    BREAKER_BASE_COOLDOWN_MS
        .saturating_mul(factor)
        .min(BREAKER_MAX_COOLDOWN_MS)
}

/// The level left after decay: one level per full [`BREAKER_DECAY_MS`] since the last opening.
pub fn decayed_level(level: u32, last_opened_at: Option<u64>, now_ms: u64) -> u32 {
    let Some(last) = last_opened_at else {
        return level;
    };
    let quiet_periods = now_ms.saturating_sub(last) / BREAKER_DECAY_MS;
    level.saturating_sub(u32::try_from(quiet_periods).unwrap_or(u32::MAX))
}

/// How one UIA walk ended, as the breaker's [`signal`] classifier sees it. Built by the
/// composite from the worker's reply (`crate::worker::WalkReply`) and the caller-side timeout.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WalkEnd {
    /// The walk returned. `ok` = it produced a usable [`traits::OcrResult`]; `over_budget` =
    /// it consumed at least the full latency budget (the target app was heavy) — true even
    /// for an `ok` walk, because that walk still hammered the target's UI thread.
    Completed { ok: bool, over_budget: bool },
    /// The caller's hard timeout (2× budget) fired before the worker replied — the worst case.
    HardTimeout,
    /// The request never reached the target: a walk was already in flight (busy skip) or the
    /// bounded queue was full. Neutral — it says nothing about the target's health.
    Busy,
}

/// The breaker's view of a walk: does it count against the app, reset its streak, or neither.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UiaSignal {
    /// A within-budget successful walk — the target answered promptly. Resets the streak.
    Good,
    /// The target struggled: a hard timeout, or a walk that consumed the full budget (even a
    /// successful one). Counts toward opening the breaker.
    Bad,
    /// Neither counts nor resets: the walk never touched the target (busy), or it returned a
    /// benign within-budget `Err` (thin yield / wrong-monitor / hwnd-changed bail) — the
    /// target answered promptly, so it isn't "bad", but it produced no text to call "good".
    Neutral,
}

/// Classifies one walk's outcome for the breaker (pure).
pub fn signal(end: WalkEnd) -> UiaSignal {
    match end {
        WalkEnd::Completed {
            over_budget: true, ..
        } => UiaSignal::Bad,
        WalkEnd::HardTimeout => UiaSignal::Bad,
        WalkEnd::Completed {
            ok: true,
            over_budget: false,
        } => UiaSignal::Good,
        // Within-budget error: the target answered quickly but we got no usable text. We
        // can't distinguish a benign thin-yield from a real element failure without typed
        // sub-errors, and both mean the target wasn't slow — so neither count nor reset.
        WalkEnd::Completed {
            ok: false,
            over_budget: false,
        } => UiaSignal::Neutral,
        WalkEnd::Busy => UiaSignal::Neutral,
    }
}

/// A breaker state change worth logging exactly once (the composite logs it and persists the
/// state).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BreakerTransition {
    /// The breaker just opened for this app — UIA suppressed to OCR for `cooldown_ms`. `level`
    /// is the opening's escalation level (`k`); `one_strike` marks an opening by a single
    /// walk of at least [`ONE_STRIKE_BUDGET_MULTIPLE`] × the budget.
    Opened {
        level: u32,
        cooldown_ms: u64,
        one_strike: bool,
    },
    /// The cooldown expired and the first walk since ran — UIA is live again for this app.
    Closed,
}

#[derive(Debug, Default, Clone, Copy)]
struct PerApp {
    /// Consecutive bad walks since the last good/open. Reset to 0 on Good, on open, on expiry.
    /// In memory only: a restart starts a fresh streak.
    consecutive_bad: u32,
    /// `Some(t)` while open; UIA is skipped for this app until `now_ms >= t` (epoch ms).
    open_until_ms: Option<u64>,
    /// The escalation level: the `k` of the last opening (0 = never opened).
    level: u32,
    /// Epoch ms of the last opening, the reference for decay.
    last_opened_at: Option<u64>,
}

/// One app's persisted state in `uia.breaker_state`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
struct PersistedApp {
    level: u32,
    open_until_ms: Option<u64>,
    last_opened_at: Option<u64>,
}

/// Per-app UIA circuit breaker. Not `Sync`; the composite wraps it in a `Mutex`.
#[derive(Debug)]
pub struct AppBreaker {
    apps: HashMap<String, PerApp>,
    threshold: u32,
}

impl AppBreaker {
    pub fn new(threshold: u32) -> Self {
        Self {
            apps: HashMap::new(),
            threshold: threshold.max(1),
        }
    }

    /// Whether UIA is currently suppressed for `app` (breaker open). Pure read: an expired
    /// cooldown reads as closed (`false`); the entry is actually cleared and the `Closed`
    /// transition emitted by the next [`record`](Self::record) call (which runs only when the
    /// breaker is closed, i.e. after a real walk).
    pub fn is_open(&self, app: &str, now_ms: u64) -> bool {
        matches!(
            self.apps.get(app),
            Some(PerApp { open_until_ms: Some(t), .. }) if now_ms < *t
        )
    }

    /// The escalation level `app` is at (0 = never opened, or fully decayed at the next
    /// opening). For logs and tests.
    pub fn level(&self, app: &str) -> u32 {
        self.apps.get(app).map_or(0, |p| p.level)
    }

    /// Clears a lapsed cooldown, reporting the resumption once.
    fn expire(p: &mut PerApp, now_ms: u64) -> Option<BreakerTransition> {
        if p.open_until_ms.is_some_and(|t| now_ms >= t) {
            p.open_until_ms = None;
            p.consecutive_bad = 0;
            Some(BreakerTransition::Closed)
        } else {
            None
        }
    }

    /// Opens the breaker for one app at the next escalation level (after decay).
    fn open(p: &mut PerApp, now_ms: u64, one_strike: bool) -> BreakerTransition {
        let k = decayed_level(p.level, p.last_opened_at, now_ms).saturating_add(1);
        let cooldown_ms = cooldown_for_opening(k);
        p.level = k;
        p.last_opened_at = Some(now_ms);
        p.open_until_ms = Some(now_ms.saturating_add(cooldown_ms));
        p.consecutive_bad = 0;
        BreakerTransition::Opened {
            level: k,
            cooldown_ms,
            one_strike,
        }
    }

    /// Feed one walk's [`signal`] for `app`. Returns `Some(transition)` exactly when the
    /// breaker state changed, so the caller logs (and persists) each open/close once. Called
    /// only when the breaker was closed for `app` (an open breaker skips the walk).
    pub fn record(
        &mut self,
        app: &str,
        signal: UiaSignal,
        now_ms: u64,
    ) -> Option<BreakerTransition> {
        // A cooldown that lapsed since it was set: clear it and report the resumption once.
        // `is_open` returned false above (now >= t), so we're genuinely running walks again.
        let mut transition = self.apps.get_mut(app).and_then(|p| Self::expire(p, now_ms));

        match signal {
            UiaSignal::Neutral => {}
            UiaSignal::Good => {
                if let Some(p) = self.apps.get_mut(app) {
                    p.consecutive_bad = 0;
                }
            }
            UiaSignal::Bad => {
                let p = self.apps.entry(app.to_string()).or_default();
                p.consecutive_bad += 1;
                if p.consecutive_bad >= self.threshold {
                    // Opening supersedes a same-call Closed (a walk can't both resume service
                    // and immediately re-trip on a single result in practice, but be explicit).
                    transition = Some(Self::open(p, now_ms, false));
                }
            }
        }

        transition
    }

    /// One walk of at least [`ONE_STRIKE_BUDGET_MULTIPLE`] × the budget against `app`: open
    /// the breaker now (escalated like any opening). A no-op while it is already open. The
    /// walk is reported after the fact (the composite's hard timeout already returned), so
    /// this is called outside [`record`](Self::record).
    pub fn record_one_strike(&mut self, app: &str, now_ms: u64) -> Option<BreakerTransition> {
        if self.is_open(app, now_ms) {
            return None;
        }
        let p = self.apps.entry(app.to_string()).or_default();
        let _ = Self::expire(p, now_ms);
        Some(Self::open(p, now_ms, true))
    }

    /// Serializes the persisted state (`uia.breaker_state`): `{app:{level,open_until_ms,
    /// last_opened_at}}` for every app that was ever opened. Deterministic (sorted by app).
    pub fn to_json(&self) -> String {
        let persisted: BTreeMap<&str, PersistedApp> = self
            .apps
            .iter()
            .filter(|(_, p)| p.level > 0 || p.open_until_ms.is_some())
            .map(|(app, p)| {
                (
                    app.as_str(),
                    PersistedApp {
                        level: p.level,
                        open_until_ms: p.open_until_ms,
                        last_opened_at: p.last_opened_at,
                    },
                )
            })
            .collect();
        serde_json::to_string(&persisted).unwrap_or_else(|_| "{}".to_string())
    }

    /// Restores a breaker from `uia.breaker_state`. An `Err` means the row is corrupt; the
    /// caller drops it with a warning and starts empty. Clock-rollback guard: an open-until
    /// more than [`BREAKER_MAX_COOLDOWN_MS`] ahead of `now_ms` is capped to that, and a
    /// last-opened time in the future is capped to `now_ms`, so a wrong clock can never pin
    /// an app to OCR beyond the longest real cooldown.
    pub fn from_json(json: &str, threshold: u32, now_ms: u64) -> Result<Self, serde_json::Error> {
        let persisted: BTreeMap<String, PersistedApp> = serde_json::from_str(json)?;
        let ceiling = now_ms.saturating_add(BREAKER_MAX_COOLDOWN_MS);
        let apps = persisted
            .into_iter()
            .map(|(app, p)| {
                (
                    app,
                    PerApp {
                        consecutive_bad: 0,
                        open_until_ms: p.open_until_ms.map(|t| t.min(ceiling)),
                        level: p.level,
                        last_opened_at: p.last_opened_at.map(|t| t.min(now_ms)),
                    },
                )
            })
            .collect();
        Ok(Self {
            apps,
            threshold: threshold.max(1),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const T: u32 = BREAKER_CONSECUTIVE_BAD; // 3
    const COOL: u64 = BREAKER_BASE_COOLDOWN_MS;
    const MIN: u64 = 60 * 1000;
    const HOUR: u64 = 60 * MIN;
    const DAY: u64 = 24 * HOUR;
    /// A realistic epoch-ms start (2026-12-06), so wall-clock arithmetic is exercised.
    const T0: u64 = 1_796_515_200_000;

    fn breaker() -> AppBreaker {
        AppBreaker::new(T)
    }

    fn opened(level: u32, cooldown_ms: u64) -> Option<BreakerTransition> {
        Some(BreakerTransition::Opened {
            level,
            cooldown_ms,
            one_strike: false,
        })
    }

    /// Drives three bad walks at `at`, `at+1`, `at+2` and returns the third's transition. The
    /// first walk after an expired cooldown reports the resumption (`Closed`) once.
    fn trip(b: &mut AppBreaker, app: &str, at: u64) -> Option<BreakerTransition> {
        let first = b.record(app, UiaSignal::Bad, at);
        assert!(
            first.is_none() || first == Some(BreakerTransition::Closed),
            "{first:?}"
        );
        assert_eq!(b.record(app, UiaSignal::Bad, at + 1), None);
        b.record(app, UiaSignal::Bad, at + 2)
    }

    #[test]
    fn constants_are_the_spec_values() {
        assert_eq!(BREAKER_CONSECUTIVE_BAD, 3);
        assert_eq!(BREAKER_BASE_COOLDOWN_MS, 30 * MIN);
        assert_eq!(BREAKER_ESCALATION, 4);
        assert_eq!(BREAKER_MAX_COOLDOWN_MS, 7 * DAY);
        assert_eq!(BREAKER_DECAY_MS, 7 * DAY);
        assert_eq!(ONE_STRIKE_BUDGET_MULTIPLE, 20);
        assert_eq!(SLOW_WALK_WARN_MS, 1000);
    }

    #[test]
    fn signal_bad_on_hard_timeout_and_over_budget() {
        assert_eq!(signal(WalkEnd::HardTimeout), UiaSignal::Bad);
        assert_eq!(
            signal(WalkEnd::Completed {
                ok: true,
                over_budget: true
            }),
            UiaSignal::Bad
        );
        assert_eq!(
            signal(WalkEnd::Completed {
                ok: false,
                over_budget: true
            }),
            UiaSignal::Bad
        );
    }

    #[test]
    fn signal_good_within_budget_ok() {
        assert_eq!(
            signal(WalkEnd::Completed {
                ok: true,
                over_budget: false
            }),
            UiaSignal::Good
        );
    }

    #[test]
    fn signal_neutral_on_busy_and_within_budget_err() {
        assert_eq!(signal(WalkEnd::Busy), UiaSignal::Neutral);
        assert_eq!(
            signal(WalkEnd::Completed {
                ok: false,
                over_budget: false
            }),
            UiaSignal::Neutral
        );
    }

    #[test]
    fn slow_walk_predicate_is_one_second_inclusive() {
        assert!(!is_slow_walk(0));
        assert!(!is_slow_walk(999));
        assert!(is_slow_walk(1000));
        assert!(is_slow_walk(10_400));
    }

    #[test]
    fn one_strike_predicate_is_twenty_budgets_inclusive() {
        // 3 s at the default 150 ms budget.
        assert!(!is_one_strike(2_999, 150));
        assert!(is_one_strike(3_000, 150));
        assert!(is_one_strike(10_400, 150));
        // Scales with the budget: 20 × 500 ms = 10 s.
        assert!(!is_one_strike(9_999, 500));
        assert!(is_one_strike(10_000, 500));
        // A zero budget is treated as 1 ms, never "every walk".
        assert!(!is_one_strike(19, 0));
        assert!(is_one_strike(20, 0));
    }

    #[test]
    fn walk_end_label_prefers_cancelled() {
        assert_eq!(WalkEndLabel::classify(true, false).as_str(), "completed");
        assert_eq!(WalkEndLabel::classify(false, false).as_str(), "error");
        assert_eq!(WalkEndLabel::classify(true, true).as_str(), "cancelled");
        assert_eq!(WalkEndLabel::classify(false, true).as_str(), "cancelled");
    }

    #[test]
    fn breaker_opens_after_three_consecutive_bad() {
        let mut b = breaker();
        assert_eq!(b.record("chrome", UiaSignal::Bad, T0), None);
        assert!(!b.is_open("chrome", T0));
        assert_eq!(b.record("chrome", UiaSignal::Bad, T0 + 1), None);
        assert!(!b.is_open("chrome", T0 + 1));
        // The 3rd consecutive bad opens the breaker for the base cooldown.
        assert_eq!(b.record("chrome", UiaSignal::Bad, T0 + 2), opened(1, COOL));
        assert!(b.is_open("chrome", T0 + 2));
        assert!(b.is_open("chrome", T0 + 2 + COOL / 2));
    }

    #[test]
    fn breaker_good_resets_the_streak() {
        let mut b = breaker();
        b.record("chrome", UiaSignal::Bad, T0);
        b.record("chrome", UiaSignal::Bad, T0 + 1);
        // A good walk clears the two bad walks…
        assert_eq!(b.record("chrome", UiaSignal::Good, T0 + 2), None);
        assert!(!b.is_open("chrome", T0 + 2));
        // …so it now takes a fresh run of 3 bad walks to open (the 3rd trips it).
        assert_eq!(trip(&mut b, "chrome", T0 + 3), opened(1, COOL));
        assert!(b.is_open("chrome", T0 + 5));
    }

    #[test]
    fn breaker_neutral_neither_counts_nor_resets() {
        let mut b = breaker();
        b.record("chrome", UiaSignal::Bad, T0);
        b.record("chrome", UiaSignal::Neutral, T0 + 1); // ignored
        b.record("chrome", UiaSignal::Bad, T0 + 2);
        // Two bad + a neutral in between = 2 bad; not yet open.
        assert!(!b.is_open("chrome", T0 + 2));
        assert_eq!(b.record("chrome", UiaSignal::Bad, T0 + 3), opened(1, COOL));
    }

    #[test]
    fn breaker_cooldown_expiry_closes_and_resets_the_streak() {
        let mut b = breaker();
        trip(&mut b, "chrome", T0); // opens at T0+2 for 30 min
        let opened_at = T0 + 2;
        assert!(b.is_open("chrome", opened_at + COOL - 1));
        let expiry = opened_at + COOL;
        assert!(!b.is_open("chrome", expiry));
        // The first walk after expiry reports the resumption exactly once.
        assert_eq!(
            b.record("chrome", UiaSignal::Good, expiry),
            Some(BreakerTransition::Closed)
        );
        assert_eq!(b.record("chrome", UiaSignal::Good, expiry + 1), None);
        // The streak is fresh: it takes 3 more bad walks to re-open.
        assert_eq!(b.record("chrome", UiaSignal::Bad, expiry + 2), None);
        assert_eq!(b.record("chrome", UiaSignal::Bad, expiry + 3), None);
        assert!(matches!(
            b.record("chrome", UiaSignal::Bad, expiry + 4),
            Some(BreakerTransition::Opened { .. })
        ));
    }

    #[test]
    fn breaker_isolates_apps() {
        let mut b = breaker();
        trip(&mut b, "chrome", T0); // chrome opens
        assert!(b.is_open("chrome", T0 + 2));
        assert!(!b.is_open("codex", T0 + 2));
        assert_eq!(b.record("codex", UiaSignal::Bad, T0 + 2), None);
        assert!(!b.is_open("codex", T0 + 2));
    }

    #[test]
    fn breaker_reports_transitions_once() {
        let mut b = breaker();
        assert_eq!(b.record("a", UiaSignal::Bad, T0), None);
        assert_eq!(b.record("a", UiaSignal::Bad, T0 + 1), None);
        assert_eq!(b.record("a", UiaSignal::Bad, T0 + 2), opened(1, COOL));
        // While open we don't call record (is_open would gate the walk); simulate the resume.
        let expiry = T0 + 2 + COOL;
        assert_eq!(
            b.record("a", UiaSignal::Neutral, expiry),
            Some(BreakerTransition::Closed)
        );
        assert_eq!(b.record("a", UiaSignal::Neutral, expiry + 1), None);
    }

    #[test]
    fn threshold_is_clamped_to_at_least_one() {
        let mut b = AppBreaker::new(0);
        // A zero threshold would open on every bad walk; clamp keeps it sane (opens on 1st bad).
        assert_eq!(b.record("x", UiaSignal::Bad, T0), opened(1, COOL));
    }

    #[test]
    fn cooldown_escalates_by_four_and_caps_at_seven_days() {
        assert_eq!(cooldown_for_opening(1), 30 * MIN);
        assert_eq!(cooldown_for_opening(2), 2 * HOUR);
        assert_eq!(cooldown_for_opening(3), 8 * HOUR);
        assert_eq!(cooldown_for_opening(4), 32 * HOUR);
        assert_eq!(cooldown_for_opening(5), 128 * HOUR);
        assert_eq!(cooldown_for_opening(6), 7 * DAY);
        assert_eq!(cooldown_for_opening(40), 7 * DAY, "no overflow far up");
        assert_eq!(cooldown_for_opening(u32::MAX), 7 * DAY);
        // `k = 0` is not an opening, but it must not underflow either.
        assert_eq!(cooldown_for_opening(0), 30 * MIN);
    }

    #[test]
    fn repeated_openings_escalate_30m_2h_8h_32h_then_cap() {
        let mut b = breaker();
        let mut now = T0;
        let mut seen = Vec::new();
        for _ in 0..7 {
            match trip(&mut b, "app", now) {
                Some(BreakerTransition::Opened {
                    level, cooldown_ms, ..
                }) => {
                    seen.push((level, cooldown_ms));
                    // Next round starts right after this cooldown ends.
                    now = now + 2 + cooldown_ms;
                }
                other => panic!("expected an opening, got {other:?}"),
            }
        }
        assert_eq!(
            seen,
            vec![
                (1, 30 * MIN),
                (2, 2 * HOUR),
                (3, 8 * HOUR),
                (4, 32 * HOUR),
                (5, 128 * HOUR),
                (6, 7 * DAY),
                // A 7-day opening is itself a full decay period: the next opening, right after
                // it, first drops a level (6 → 5) and so re-opens at level 6. The level is
                // bounded where the cooldown cap meets the decay period.
                (6, 7 * DAY),
            ]
        );
    }

    #[test]
    fn seven_quiet_days_drop_one_level() {
        assert_eq!(decayed_level(3, Some(T0), T0), 3);
        assert_eq!(decayed_level(3, Some(T0), T0 + 7 * DAY - 1), 3);
        assert_eq!(decayed_level(3, Some(T0), T0 + 7 * DAY), 2);
        assert_eq!(decayed_level(3, Some(T0), T0 + 14 * DAY), 1);
        assert_eq!(decayed_level(3, Some(T0), T0 + 100 * DAY), 0);
        assert_eq!(decayed_level(2, None, T0), 2);

        // Through the breaker: three openings (level 3, 8 h), then 7 quiet days after the last
        // opening: the next opening is at level 3 again (2 → 3), not 4.
        let mut b = breaker();
        let mut now = T0;
        for _ in 0..3 {
            if let Some(BreakerTransition::Opened { cooldown_ms, .. }) = trip(&mut b, "app", now) {
                now = now + 2 + cooldown_ms;
            }
        }
        assert_eq!(b.level("app"), 3);
        let last_opened = now - cooldown_for_opening(3);
        let after_quiet_week = last_opened + 7 * DAY;
        assert_eq!(trip(&mut b, "app", after_quiet_week), opened(3, 8 * HOUR));
        // And after two quiet weeks: level 3 → 1, so the next opening is k = 2 (2 h).
        let after_two_weeks = after_quiet_week + 2 + 14 * DAY;
        assert_eq!(trip(&mut b, "app", after_two_weeks), opened(2, 2 * HOUR));
    }

    #[test]
    fn one_strike_opens_immediately_and_escalates() {
        let mut b = breaker();
        assert_eq!(
            b.record_one_strike("app", T0),
            Some(BreakerTransition::Opened {
                level: 1,
                cooldown_ms: 30 * MIN,
                one_strike: true
            })
        );
        assert!(b.is_open("app", T0 + 1));
        // Already open: a second report changes nothing.
        assert_eq!(b.record_one_strike("app", T0 + 1), None);
        // After the cooldown, the next strike escalates to level 2.
        assert_eq!(
            b.record_one_strike("app", T0 + 30 * MIN),
            Some(BreakerTransition::Opened {
                level: 2,
                cooldown_ms: 2 * HOUR,
                one_strike: true
            })
        );
    }

    #[test]
    fn state_round_trips_through_json() {
        let mut b = breaker();
        trip(&mut b, "native app", T0);
        b.record_one_strike("other", T0 + 10);
        let json = b.to_json();
        let restored = AppBreaker::from_json(&json, T, T0 + 20).expect("valid json");
        assert!(restored.is_open("native app", T0 + 20));
        assert!(restored.is_open("other", T0 + 20));
        assert_eq!(restored.level("native app"), 1);
        assert_eq!(restored.to_json(), json);
        assert_eq!(
            json,
            format!(
                r#"{{"native app":{{"level":1,"open_until_ms":{},"last_opened_at":{}}},"other":{{"level":1,"open_until_ms":{},"last_opened_at":{}}}}}"#,
                T0 + 2 + COOL,
                T0 + 2,
                T0 + 10 + COOL,
                T0 + 10
            )
        );
        // An app that only had bad walks (never opened) is not persisted.
        let mut fresh = breaker();
        fresh.record("x", UiaSignal::Bad, T0);
        assert_eq!(fresh.to_json(), "{}");
    }

    #[test]
    fn escalation_level_survives_a_restart() {
        let mut b = breaker();
        let mut now = T0;
        for _ in 0..2 {
            if let Some(BreakerTransition::Opened { cooldown_ms, .. }) = trip(&mut b, "app", now) {
                now = now + 2 + cooldown_ms;
            }
        }
        let mut restored = AppBreaker::from_json(&b.to_json(), T, now).expect("valid");
        assert!(!restored.is_open("app", now));
        assert_eq!(trip(&mut restored, "app", now), {
            // The resumption is reported by the first walk after expiry, then the 3rd bad
            // opens at level 3.
            opened(3, 8 * HOUR)
        });
    }

    #[test]
    fn open_until_far_in_the_future_is_capped_on_load() {
        // A clock that ran ahead (then rolled back) left an open-until a year away.
        let json = format!(
            r#"{{"app":{{"level":2,"open_until_ms":{},"last_opened_at":{}}}}}"#,
            T0 + 365 * DAY,
            T0 + 360 * DAY
        );
        let b = AppBreaker::from_json(&json, T, T0).expect("valid");
        assert!(b.is_open("app", T0 + 7 * DAY - 1));
        assert!(
            !b.is_open("app", T0 + 7 * DAY),
            "never open longer than the maximum cooldown"
        );
        // The future last-opened time is capped to now, so decay counts from the load.
        let mut reloaded = AppBreaker::from_json(&json, T, T0).expect("valid");
        assert_eq!(
            reloaded.record_one_strike("app", T0 + 7 * DAY),
            Some(BreakerTransition::Opened {
                level: 2,
                cooldown_ms: 2 * HOUR,
                one_strike: true
            })
        );
    }

    #[test]
    fn corrupt_state_is_an_error() {
        for bad in [
            "",
            "not json",
            "[]",
            r#"{"app":{"level":"x"}}"#,
            r#"{"app":5}"#,
        ] {
            assert!(AppBreaker::from_json(bad, T, T0).is_err(), "{bad:?}");
        }
        assert!(AppBreaker::from_json("{}", T, T0).is_ok());
    }
}

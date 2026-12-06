//! `03 §8c` Automatic retry of scheduled base runs (A157, 06 #157).
//!
//! A scheduled base run (`schedule_id` set, `revision_of` null, no explicit range) of any
//! kind that settles finished/FAILED with `GENERATION_FAILED` or `STORE_ERROR` is requeued
//! as the **same run** at most [`AUTO_RETRY_MAX`] times, no sooner than
//! [`AUTO_RETRY_DELAYS_MS`] after the failed attempt settled. The pending state lives in
//! `ReportRun.auto_retry` (run JSON, no DDL). Every decision is a pure function of the run
//! and an explicit `now` (UTC ms), so tests drive the clock.

use super::{fail, setting, settings, storage, weekly, SCHEDULE_STATE};
use traits::{
    ReportAutoRetry, ReportError, ReportOutcome, ReportRun, ReportRunKind, ReportRunPhase,
    ReportScheduleState, Store,
};

/// Automatic retries after the first attempt (`03 §8c`, decision R1(a)).
pub(super) const AUTO_RETRY_MAX: u32 = 2;
/// Delay before automatic retry `n` (1-based), measured from the failed attempt's settle
/// time: +15 min, then +2 h (`03 §8c`, decision R1(a)).
pub(super) const AUTO_RETRY_DELAYS_MS: [i64; AUTO_RETRY_MAX as usize] = [900_000, 7_200_000];
/// Error codes that are retried automatically (`03 §8c`, decision R2(a)).
const AUTO_RETRY_CODES: [&str; 2] = ["GENERATION_FAILED", "STORE_ERROR"];
/// The catch-up caps a retried window must stay within (`03 §8c` 7 daily windows,
/// `03 §8e` 4 weekly).
const DAILY_CATCH_UP_CAP: i64 = 7;
const WEEKLY_CATCH_UP_CAP: i64 = 4;
const DAY_MS: i64 = 24 * 60 * 60 * 1000;

/// What settling a FAILED run did to its automatic retry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum SettledRetry {
    /// Not a scheduled base run, not FAILED, or a code that is never retried.
    NotEligible,
    /// Retry `attempt` (1-based) is pending at `at` (UTC ms).
    Scheduled { attempt: u32, at: i64 },
    /// Every automatic retry was used; the run is terminally FAILED.
    Exhausted { attempts: u32 },
}

/// A scheduled base run: the only kind the schedule owns and retries.
fn scheduled_base(run: &ReportRun) -> bool {
    run.schedule_id.is_some() && run.revision_of.is_none() && run.requested_range.is_none()
}

/// Called on a run that just settled, before its single store write, so FAILED and the
/// pending retry land together and the weekly missed-week sweep never sees a FAILED week
/// without its pending retry.
pub(super) fn after_settle(run: &mut ReportRun, now: i64) -> SettledRetry {
    let failed =
        run.phase == ReportRunPhase::Finished && run.outcome == Some(ReportOutcome::Failed);
    let retried_code = run
        .error
        .as_ref()
        .is_some_and(|error| AUTO_RETRY_CODES.contains(&error.code.as_str()));
    if !(failed && retried_code && scheduled_base(run)) {
        return SettledRetry::NotEligible;
    }
    let attempts = run.auto_retry.map_or(0, |retry| retry.attempts);
    if attempts >= AUTO_RETRY_MAX {
        run.auto_retry = Some(ReportAutoRetry {
            attempts,
            next_attempt_at: None,
        });
        return SettledRetry::Exhausted { attempts };
    }
    let at = now.saturating_add(AUTO_RETRY_DELAYS_MS[attempts as usize]);
    run.auto_retry = Some(ReportAutoRetry {
        attempts,
        next_attempt_at: Some(at),
    });
    SettledRetry::Scheduled {
        attempt: attempts + 1,
        at,
    }
}

/// The settle-time log line (`03 §8c`: exhaustion logs at warn with run ID, attempt and
/// error code). Codes are product-authored; no report text is logged.
pub(super) fn log_settled(run: &ReportRun, retry: SettledRetry) {
    let error_code = run.error.as_ref().map_or("", |error| error.code.as_str());
    match retry {
        SettledRetry::NotEligible => {}
        SettledRetry::Scheduled { attempt, at } => tracing::info!(
            run_id = %run.run_id,
            kind = ?run.kind,
            attempt,
            max_attempts = AUTO_RETRY_MAX,
            error_code,
            next_attempt_at = at,
            "memory report automatic retry scheduled"
        ),
        SettledRetry::Exhausted { attempts } => tracing::warn!(
            run_id = %run.run_id,
            kind = ?run.kind,
            attempt = attempts,
            max_attempts = AUTO_RETRY_MAX,
            error_code,
            "memory report automatic retries exhausted; the run stays FAILED"
        ),
    }
}

/// The live schedule that may own a due retry: its id and catch-up cursor, or `None`
/// when that kind's schedule is disabled.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ScheduleOwner {
    pub schedule_id: String,
    pub cursor_end: Option<i64>,
}

/// What a due retry does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum DueAction {
    /// Requeue the same run as automatic retry `attempt` (1-based).
    Requeue { attempt: u32 },
    /// Cancel the pending retry; the run becomes terminally FAILED.
    Cancel(&'static str),
}

/// Whole windows between the run's window and the schedule cursor, rounded so a DST
/// day (23 or 25 h) still counts as one.
fn windows_behind(cursor_end: i64, window_end: i64, period_ms: i64) -> i64 {
    (cursor_end - window_end + period_ms / 2)
        .div_euclid(period_ms)
        .max(0)
}

/// Decides a due retry (`03 §8c`): it stops when the owning schedule is disabled or was
/// replaced (R4), and when the window has fallen out of the catch-up cap behind the
/// cursor (the run's window is no longer among the 7 daily / 4 weekly most recent).
pub(super) fn due_action(run: &ReportRun, owner: Option<&ScheduleOwner>) -> DueAction {
    let Some(owner) = owner else {
        return DueAction::Cancel("the owning schedule is disabled");
    };
    if run.schedule_id.as_deref() != Some(owner.schedule_id.as_str()) {
        return DueAction::Cancel("the owning schedule was replaced");
    }
    let (period, cap) = match run.kind {
        ReportRunKind::Daily => (DAY_MS, DAILY_CATCH_UP_CAP),
        ReportRunKind::WeeklySynthesis => (7 * DAY_MS, WEEKLY_CATCH_UP_CAP),
    };
    if owner
        .cursor_end
        .is_some_and(|cursor| windows_behind(cursor, run.window_end, period) >= cap)
    {
        return DueAction::Cancel("the window is older than the catch-up cap");
    }
    DueAction::Requeue {
        attempt: run.auto_retry.map_or(0, |retry| retry.attempts) + 1,
    }
}

/// Applies [`DueAction`] to the run. A requeue is the `03 §8c` Retry transition on the
/// same run: queued/null with the failure cleared; identity, window and config snapshot
/// are untouched.
pub(super) fn apply_due(run: &mut ReportRun, action: DueAction, now: i64) {
    let attempts = run.auto_retry.map_or(0, |retry| retry.attempts);
    match action {
        DueAction::Requeue { attempt } => {
            run.phase = ReportRunPhase::Queued;
            run.outcome = None;
            run.error = None;
            run.result = None;
            run.auto_retry = Some(ReportAutoRetry {
                attempts: attempt,
                next_attempt_at: None,
            });
        }
        DueAction::Cancel(_) => {
            run.auto_retry = Some(ReportAutoRetry {
                attempts,
                next_attempt_at: None,
            });
        }
    }
    run.updated_at = now;
}

/// Clears a pending automatic retry, keeping `attempts` (manual Retry, Regenerate).
/// Returns whether one was pending.
pub(super) fn clear_pending(run: &mut ReportRun) -> bool {
    match run.auto_retry.as_mut() {
        Some(retry) if retry.next_attempt_at.is_some() => {
            retry.next_attempt_at = None;
            true
        }
        _ => false,
    }
}

/// The schedule that owns `kind`'s scheduled runs now, or `None` when it is disabled.
async fn owner(
    store: &dyn Store,
    kind: ReportRunKind,
) -> Result<Option<ScheduleOwner>, ReportError> {
    let config = settings(store).await?;
    match kind {
        ReportRunKind::Daily => {
            if !config.enabled {
                return Ok(None);
            }
            let state: Option<ReportScheduleState> = setting(store, SCHEDULE_STATE).await?;
            Ok(state.map(|state| ScheduleOwner {
                schedule_id: state.schedule_id,
                cursor_end: state.last_window_end,
            }))
        }
        ReportRunKind::WeeklySynthesis => {
            if !config.weekly_enabled {
                return Ok(None);
            }
            Ok(weekly::schedule_cursor(store)
                .await?
                .map(|(schedule_id, cursor_end)| ScheduleOwner {
                    schedule_id,
                    cursor_end,
                }))
        }
    }
}

/// Fires every automatic retry due at `now`, oldest window first, and returns how many
/// runs were requeued. The caller holds the control lock; the worker calls this after
/// both schedulers advanced their cursors and before it lists pending runs, so a
/// requeued run is claimed in the same pass.
pub(super) async fn fire_due(store: &dyn Store, now: i64) -> Result<usize, ReportError> {
    let mut requeued = 0;
    for mut run in store
        .list_report_runs_due_for_auto_retry(now)
        .await
        .map_err(storage)?
    {
        let owner = owner(store, run.kind).await?;
        let action = due_action(&run, owner.as_ref());
        let error_code = run
            .error
            .as_ref()
            .map_or(String::new(), |error| error.code.clone());
        apply_due(&mut run, action, now);
        store
            .update_report_run(run.clone())
            .await
            .map_err(storage)?;
        match action {
            DueAction::Requeue { attempt } => {
                requeued += 1;
                tracing::info!(
                    run_id = %run.run_id,
                    kind = ?run.kind,
                    attempt,
                    max_attempts = AUTO_RETRY_MAX,
                    error_code = %error_code,
                    "memory report automatically requeued after a failed attempt"
                );
            }
            DueAction::Cancel(reason) => tracing::info!(
                run_id = %run.run_id,
                kind = ?run.kind,
                error_code = %error_code,
                reason,
                "memory report automatic retry cancelled; the run stays FAILED"
            ),
        }
    }
    Ok(requeued)
}

/// Regenerate cancels the base run's pending automatic retry (`03 §8c`). `prior` is the
/// run being regenerated; its base is the first run of its revision chain.
pub(super) async fn cancel_for_regenerate(
    store: &dyn Store,
    prior: &ReportRun,
    now: i64,
) -> Result<(), ReportError> {
    let mut base = prior.clone();
    let mut hops = 0;
    while let Some(parent) = base.revision_of.clone() {
        hops += 1;
        let Some(next) = store.get_report_run(&parent).await.map_err(storage)? else {
            return Ok(());
        };
        if hops > 64 {
            return Err(fail(
                "STORE_ERROR",
                "Revision history is inconsistent; the base run could not be resolved.",
            ));
        }
        base = next;
    }
    if clear_pending(&mut base) {
        base.updated_at = now;
        store
            .update_report_run(base.clone())
            .await
            .map_err(storage)?;
        tracing::info!(
            run_id = %base.run_id,
            kind = ?base.kind,
            reason = "a regeneration was requested",
            "memory report automatic retry cancelled; the run stays FAILED"
        );
    }
    Ok(())
}

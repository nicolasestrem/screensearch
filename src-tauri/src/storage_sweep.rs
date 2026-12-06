//! Storage bounds run by the hourly sweep (`03 §5`, `§8`; A166, `06` #166).
//!
//! - **Done-job pruning** ([`prune_done_jobs`]): `done` jobs older than
//!   `jobs.done_retention_days` are deleted in batches of at most
//!   [`store::PRUNE_DONE_BATCH_MAX`] rows, one writer transaction each, with a pause between
//!   batches so capture's own transaction is never queued behind the whole backlog. Every
//!   `graph_extract` row is exempt (the backfill checkpoint, `03 §7h.6`).
//!
//! Logs carry counts and durations only.

use std::time::Duration;

use store::SqliteStore;

/// Pause between two pruning batches: the writer is released so a capture transaction that
/// queued behind one batch commits before the next batch starts.
pub(crate) const PRUNE_PAUSE: Duration = Duration::from_millis(50);

const DAY_MS: i64 = 86_400_000;

/// Deletes every `done` job last updated more than `retention_days` before `now_ms`
/// (`graph_extract` exempt), batch by batch, and returns how many went. Stops at the first
/// short batch, so a run never spins on an empty table.
pub(crate) async fn prune_done_jobs(
    store: &SqliteStore,
    retention_days: u32,
    now_ms: i64,
) -> anyhow::Result<u64> {
    let before = now_ms.saturating_sub(i64::from(retention_days).saturating_mul(DAY_MS));
    let batch = store::PRUNE_DONE_BATCH_MAX;
    let mut total = 0_u64;
    loop {
        let deleted = store.prune_done_jobs(before, batch).await?;
        total += deleted;
        if deleted < u64::from(batch) {
            return Ok(total);
        }
        tokio::time::sleep(PRUNE_PAUSE).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use traits::{JobKind, NewJob};

    /// The sweep loops over full batches until a short one, so a backlog larger than one
    /// transaction is fully pruned in one run, and `graph_extract` rows stay.
    #[tokio::test]
    async fn prune_runs_until_the_backlog_is_gone() {
        let store = SqliteStore::open_in_memory().unwrap();
        let backlog = u64::from(store::PRUNE_DONE_BATCH_MAX) + 17;
        for kind in [JobKind::EmbedText, JobKind::GraphExtract] {
            let n = if kind == JobKind::EmbedText { backlog } else { 3 };
            for _ in 0..n {
                let id = store
                    .enqueue_job(NewJob {
                        kind,
                        frame_id: None,
                        priority: 0,
                        max_attempts: 3,
                        not_before: 0,
                    })
                    .await
                    .unwrap();
                store.claim_jobs(&[kind], 1, i64::MAX).await.unwrap();
                store.complete_job(id).await.unwrap();
            }
        }
        // `updated_at` is the DB clock at completion; prune as if 8 days had passed.
        let later = super::super::now_ms() + 8 * DAY_MS;
        let pruned = prune_done_jobs(&store, 7, later).await.unwrap();
        assert_eq!(pruned, backlog);
        let stats = store.job_stats().await.unwrap();
        assert_eq!(stats.done, 3, "the graph_extract rows are exempt");
        // Nothing within retention is touched.
        assert_eq!(prune_done_jobs(&store, 7, later).await.unwrap(), 0);
    }
}

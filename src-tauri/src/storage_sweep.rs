//! Storage bounds run by the hourly sweep (`03 §5`, `§8`; A166, `06` #166).
//!
//! - **Done-job pruning** ([`prune_done_jobs`]): `done` jobs older than
//!   `jobs.done_retention_days` are deleted in batches of at most
//!   [`store::PRUNE_DONE_BATCH_MAX`] rows, one writer transaction each, with a pause between
//!   batches so capture's own transaction is never queued behind the whole backlog. Every
//!   `graph_extract` row is exempt (the backfill checkpoint, `03 §7h.6`).
//! - **Frames cap** ([`measure_and_cap`]): the frames folder is measured once per sweep (that
//!   measurement is what `/v1/health` serves as `disk.frames_bytes`); over
//!   `storage.max_frames_gb` the oldest screenshots are degraded to text through the
//!   retention path ([`expire_screenshot`]) until usage is at most 90 % of the cap. `0`
//!   disables the cap, never the measurement.
//!
//! Logs carry counts, byte totals and durations only.

use std::path::Path;
use std::time::Duration;

use store::SqliteStore;
use traits::FrameMeta;

/// Pause between two pruning batches: the writer is released so a capture transaction that
/// queued behind one batch commits before the next batch starts.
pub(crate) const PRUNE_PAUSE: Duration = Duration::from_millis(50);

const DAY_MS: i64 = 86_400_000;

/// Bytes per `storage.max_frames_gb` unit (GiB, like the `+1 GiB` low-disk margin).
pub(crate) const GIB: u64 = 1 << 30;

/// Oldest-first candidates fetched per cap-sweep batch.
const CAP_BATCH: u32 = 500;

/// Degrades one frame to text: deletes its screenshot, then marks the row purged (per-word
/// spans collapsed to per-line) in one transaction (`07` #73a). Returns the bytes the file
/// held, or `None` when the frame was left for the next sweep: a delete that failed for any
/// reason but "not found" keeps `image_purged = 0` so the file is retried, never orphaned.
pub(crate) async fn expire_screenshot(
    store: &SqliteStore,
    data_dir: &Path,
    frame: &FrameMeta,
) -> Option<u64> {
    let mut freed = 0_u64;
    if let Some(path) = super::safe_frame_path(data_dir, &frame.image_path) {
        freed = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
        if let Err(e) = std::fs::remove_file(&path) {
            if e.kind() != std::io::ErrorKind::NotFound {
                // Leave image_purged=0 so a transient failure (AV/indexer sharing
                // violation) is retried next sweep instead of marking the row text-only
                // while its file lingers.
                tracing::warn!(path = %path.display(), error = %e, "retention could not delete frame image");
                return None;
            }
            freed = 0;
        }
    }
    // Atomic so a transient failure never leaves the row flagged purged with its per-word
    // rows stranded; the file is already gone and the next `remove_file` tolerates NotFound.
    if let Err(e) = store.degrade_frame_to_text(frame.frame_id).await {
        tracing::error!(frame_id = frame.frame_id, error = %e, "retention could not degrade frame to text");
        return None;
    }
    Some(freed)
}

/// What one cap pass measured and did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct CapOutcome {
    /// Bytes under the frames folder before the pass.
    pub measured: u64,
    /// Bytes left after the pass (measured minus the files it deleted).
    pub remaining: u64,
    /// Frames degraded to text by the pass.
    pub degraded: u64,
}

/// Measures `<data_dir>/frames` once and, when `cap_bytes > 0` and usage is over it,
/// degrades the oldest screenshots until usage is at most 90 % of the cap. Each deleted
/// file's size is read before the delete and subtracted, so the folder is walked once.
/// Stops early when a batch makes no progress (every delete failed), so it never spins.
pub(crate) async fn measure_and_cap(
    store: &SqliteStore,
    data_dir: &Path,
    cap_bytes: u64,
) -> anyhow::Result<CapOutcome> {
    let frames_dir = data_dir.join("frames");
    let measured = tokio::task::spawn_blocking(move || super::dir_size(&frames_dir))
        .await
        .map_err(|e| anyhow::anyhow!("frames measurement task failed: {e}"))??;
    let mut outcome = CapOutcome {
        measured,
        remaining: measured,
        degraded: 0,
    };
    if cap_bytes == 0 || measured <= cap_bytes {
        return Ok(outcome);
    }
    let target = u64::try_from(u128::from(cap_bytes) * 9 / 10).unwrap_or(u64::MAX);
    'sweep: loop {
        let candidates = store
            .frames_with_image_older_than(i64::MAX, CAP_BATCH)
            .await?;
        if candidates.is_empty() {
            break;
        }
        let mut progressed = false;
        for frame in &candidates {
            if outcome.remaining <= target {
                break 'sweep;
            }
            if let Some(freed) = expire_screenshot(store, data_dir, frame).await {
                outcome.remaining = outcome.remaining.saturating_sub(freed);
                outcome.degraded += 1;
                progressed = true;
            }
        }
        if !progressed || outcome.remaining <= target {
            break;
        }
        tokio::time::sleep(PRUNE_PAUSE).await;
    }
    Ok(outcome)
}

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
    use traits::{JobKind, NewFrame, NewJob};

    /// Stores `n` frames one second apart, each with a `size`-byte screenshot under
    /// `<data_dir>/frames`, and returns their ids oldest first.
    async fn frames_with_files(
        store: &SqliteStore,
        data_dir: &Path,
        n: i64,
        size: usize,
    ) -> Vec<i64> {
        let mut ids = Vec::new();
        for i in 0..n {
            let captured_at = 1_000_000 + i * 1_000;
            let rel = format!("frames/day-0/{captured_at}-0.webp");
            let abs = data_dir.join(&rel);
            std::fs::create_dir_all(abs.parent().unwrap()).unwrap();
            std::fs::write(&abs, vec![7_u8; size]).unwrap();
            let id = store
                .insert_frame(NewFrame {
                    captured_at,
                    monitor_index: 0,
                    width: 1,
                    height: 1,
                    image_path: rel,
                    content_hash: format!("h{i}"),
                    app_hint: None,
                    window_title: None,
                    browser_url: None,
                    capture_trigger: None,
                })
                .await
                .unwrap();
            ids.push(id);
        }
        ids
    }

    async fn purged(store: &SqliteStore, id: i64) -> bool {
        store.get_frame(id).await.unwrap().unwrap().image_purged
    }

    /// Over the cap, the oldest screenshots go first until usage is at most 90 % of the cap;
    /// the rows and their text stay (degrade to text, never a row delete).
    #[tokio::test]
    async fn cap_sweep_degrades_oldest_first_to_90_percent() {
        let tmp = tempfile::tempdir().unwrap();
        let store = SqliteStore::open_in_memory().unwrap();
        let ids = frames_with_files(&store, tmp.path(), 15, 100).await;
        // 1500 bytes against a 1000-byte cap: down to 900 means the six oldest go.
        let out = measure_and_cap(&store, tmp.path(), 1_000).await.unwrap();
        assert_eq!(
            out,
            CapOutcome {
                measured: 1_500,
                remaining: 900,
                degraded: 6
            }
        );
        for (i, id) in ids.iter().enumerate() {
            assert_eq!(purged(&store, *id).await, i < 6, "frame {i}");
            assert!(store.get_frame(*id).await.unwrap().is_some(), "row kept");
        }
        let left = super::super::dir_size(&tmp.path().join("frames")).unwrap();
        assert_eq!(left, out.remaining, "the subtraction matches a fresh walk");
        // Under the cap now: a second pass measures and leaves everything alone.
        let again = measure_and_cap(&store, tmp.path(), 1_000).await.unwrap();
        assert_eq!((again.measured, again.degraded), (900, 0));
    }

    /// `storage.max_frames_gb = 0` disables the degrading, not the measurement.
    #[tokio::test]
    async fn cap_zero_disables_the_sweep() {
        let tmp = tempfile::tempdir().unwrap();
        let store = SqliteStore::open_in_memory().unwrap();
        let ids = frames_with_files(&store, tmp.path(), 4, 250).await;
        let out = measure_and_cap(&store, tmp.path(), 0).await.unwrap();
        assert_eq!(
            out,
            CapOutcome {
                measured: 1_000,
                remaining: 1_000,
                degraded: 0
            }
        );
        for id in ids {
            assert!(!purged(&store, id).await);
        }
        // No frames folder yet (fresh profile): measured as 0, nothing to do.
        let empty = tempfile::tempdir().unwrap();
        let out = measure_and_cap(&store, empty.path(), 1).await.unwrap();
        assert_eq!(out.measured, 0);
    }

    /// The sweep loops over full batches until a short one, so a backlog larger than one
    /// transaction is fully pruned in one run, and `graph_extract` rows stay.
    #[tokio::test]
    async fn prune_runs_until_the_backlog_is_gone() {
        let store = SqliteStore::open_in_memory().unwrap();
        let backlog = u64::from(store::PRUNE_DONE_BATCH_MAX) + 17;
        for kind in [JobKind::EmbedText, JobKind::GraphExtract] {
            let n = if kind == JobKind::EmbedText {
                backlog
            } else {
                3
            };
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

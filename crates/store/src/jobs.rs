//! The durable job queue — the heart of *enrich-deferred* (`03 §5`).
//!
//! State machine: `pending → running → done`, or `running →` (`fail`) `→ pending`
//! (retry with backoff) `→ … → dead` (dead-letter at `max_attempts`, never
//! silently dropped). Claims are a single atomic `UPDATE … RETURNING` so no job is
//! handed to two workers.

use anyhow::bail;
use rusqlite::{named_params, params_from_iter, types::Value, OptionalExtension};
use traits::{
    HealthStoreRead, Job, JobKind, JobState, JobStats, NewJob, QueueDepth, ReportHealth, ReportRun,
    ReportSummary, Result,
};

use crate::SqliteStore;

/// Upper bound on the rows one [`SqliteStore::prune_done_jobs`] call deletes, i.e. per
/// writer transaction (`03 §5`, A166).
pub const PRUNE_DONE_BATCH_MAX: u32 = 5_000;

/// DB `kind` token (`03 §4`). The four `graph_*` values are the 0.4.5 P5 work-graph job
/// kinds (`03 §7h.7`, 0.4.5 D11), `session_embed` is the P6 Ask v2 session-vector kind
/// (`03 §7i.2`, 0.4.5 D11) and `insight_generate` is the P8 insights pass (`03 §7j.3`,
/// 0.4.5 D11); every pre-existing kind keeps its persisted string.
fn kind_token(kind: JobKind) -> &'static str {
    match kind {
        JobKind::EmbedText => "embed_text",
        JobKind::VisionTag => "vision_tag",
        JobKind::GraphExtract => "graph_extract",
        JobKind::GraphNormalize => "graph_normalize",
        JobKind::GraphCluster => "graph_cluster",
        JobKind::GraphBackfill => "graph_backfill",
        JobKind::SessionEmbed => "session_embed",
        JobKind::InsightGenerate => "insight_generate",
        JobKind::SessionSummarize => "session_summarize",
    }
}

fn kind_from_token(s: &str) -> rusqlite::Result<JobKind> {
    match s {
        "embed_text" => Ok(JobKind::EmbedText),
        "vision_tag" => Ok(JobKind::VisionTag),
        "graph_extract" => Ok(JobKind::GraphExtract),
        "graph_normalize" => Ok(JobKind::GraphNormalize),
        "graph_cluster" => Ok(JobKind::GraphCluster),
        "graph_backfill" => Ok(JobKind::GraphBackfill),
        "session_embed" => Ok(JobKind::SessionEmbed),
        "insight_generate" => Ok(JobKind::InsightGenerate),
        "session_summarize" => Ok(JobKind::SessionSummarize),
        other => Err(rusqlite::Error::FromSqlConversionFailure(
            0,
            rusqlite::types::Type::Text,
            format!("unknown job kind {other:?}").into(),
        )),
    }
}

fn state_from_token(s: &str) -> rusqlite::Result<JobState> {
    match s {
        "pending" => Ok(JobState::Pending),
        "running" => Ok(JobState::Running),
        "done" => Ok(JobState::Done),
        "failed" => Ok(JobState::Failed),
        "dead" => Ok(JobState::Dead),
        other => Err(rusqlite::Error::FromSqlConversionFailure(
            0,
            rusqlite::types::Type::Text,
            format!("unknown job state {other:?}").into(),
        )),
    }
}

/// Maps a `jobs` row (in the column order used by claim) to a [`Job`].
fn row_to_job(r: &rusqlite::Row<'_>) -> rusqlite::Result<Job> {
    Ok(Job {
        id: r.get("id")?,
        kind: kind_from_token(&r.get::<_, String>("kind")?)?,
        frame_id: r.get("frame_id")?,
        state: state_from_token(&r.get::<_, String>("state")?)?,
        priority: r.get("priority")?,
        attempts: r.get("attempts")?,
        max_attempts: r.get("max_attempts")?,
        not_before: r.get("not_before")?,
        last_error: r.get("last_error")?,
        created_at: r.get("created_at")?,
        updated_at: r.get("updated_at")?,
    })
}

/// Inserts one job on `conn` (the writer, possibly inside the caller's transaction).
pub(crate) fn enqueue_job_in(conn: &rusqlite::Connection, job: &NewJob) -> Result<i64> {
    conn.execute(
        "INSERT INTO jobs (kind, frame_id, priority, max_attempts, not_before)
         VALUES (?1, ?2, ?3, ?4, ?5)",
        rusqlite::params![
            kind_token(job.kind),
            job.frame_id,
            job.priority,
            job.max_attempts,
            job.not_before
        ],
    )?;
    Ok(conn.last_insert_rowid())
}

impl SqliteStore {
    /// Enqueues a deferred job, returning its id (`03 §5`).
    pub async fn enqueue_job(&self, job: NewJob) -> Result<i64> {
        self.with_conn(move |conn| enqueue_job_in(conn, &job)).await
    }

    /// Atomically claims up to `limit` runnable jobs of the given `kinds`
    /// (`state='pending'`, `not_before <= now`), marking them `running` and
    /// returning them highest-priority-first (`03 §5`). A single
    /// `UPDATE … RETURNING` guarantees no job is claimed twice.
    pub async fn claim_jobs(&self, kinds: &[JobKind], limit: u32, now: i64) -> Result<Vec<Job>> {
        if kinds.is_empty() {
            return Ok(Vec::new());
        }
        let tokens: Vec<&'static str> = kinds.iter().map(|k| kind_token(*k)).collect();
        let placeholders = vec!["?"; tokens.len()].join(",");
        // `now` (caller-supplied) drives only the `not_before` runnability filter;
        // `updated_at` is stamped with the DB clock (`unixepoch()*1000`) — the same
        // clock the stale-job sweep compares against — so the two never mix clocks.
        // params, in order: now (not_before), kinds…, limit.
        let mut binds: Vec<Value> = vec![Value::Integer(now)];
        binds.extend(tokens.iter().map(|t| Value::Text((*t).to_string())));
        binds.push(Value::Integer(i64::from(limit)));

        let sql = format!(
            "UPDATE jobs SET state = 'running', updated_at = (unixepoch()*1000)
             WHERE id IN (
                 SELECT id FROM jobs
                 WHERE state = 'pending' AND not_before <= ? AND kind IN ({placeholders})
                 ORDER BY priority DESC, id
                 LIMIT ?
             )
             RETURNING id, kind, frame_id, state, priority, attempts, max_attempts,
                       not_before, last_error, created_at, updated_at"
        );

        self.with_conn(move |conn| {
            let mut stmt = conn.prepare(&sql)?;
            let jobs = stmt
                .query_map(params_from_iter(binds), row_to_job)?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            // RETURNING is unordered; restore the claim order (priority desc, id).
            let mut jobs = jobs;
            jobs.sort_by(|a, b| b.priority.cmp(&a.priority).then(a.id.cmp(&b.id)));
            Ok(jobs)
        })
        .await
    }

    /// Marks a claimed job `done` (`03 §5`). Errors if no such running job exists
    /// (a zero-row update means an unknown/stale/wrong-state id — surfaced rather
    /// than silently dropped).
    pub async fn complete_job(&self, id: i64) -> Result<()> {
        self.with_conn(move |conn| {
            let changed = conn.execute(
                "UPDATE jobs SET state = 'done', updated_at = (unixepoch()*1000)
                 WHERE id = ?1 AND state = 'running'",
                rusqlite::params![id],
            )?;
            if changed == 0 {
                bail!("complete_job: job {id} is missing or not running");
            }
            Ok(())
        })
        .await
    }

    /// Records a failed attempt (`03 §5`). Always increments `attempts` and stores
    /// `err`. If `retry_at` is `Some` *and* attempts remain (`< max_attempts`), the
    /// job returns to `pending` with `not_before = retry_at` (backoff); otherwise
    /// it is dead-lettered (`state='dead'`) — surfaced in diagnostics, never lost.
    /// Only a claimed/running job may be failed.
    pub async fn fail_job(&self, id: i64, err: &str, retry_at: Option<i64>) -> Result<()> {
        let err = err.to_string();
        self.with_conn(move |conn| {
            let changed = conn.execute(
                "UPDATE jobs SET
                   attempts = attempts + 1,
                   last_error = :err,
                   state = CASE
                     WHEN :retry IS NOT NULL AND attempts + 1 < max_attempts THEN 'pending'
                     ELSE 'dead' END,
                   not_before = CASE
                     WHEN :retry IS NOT NULL AND attempts + 1 < max_attempts THEN :retry
                     ELSE not_before END,
                   updated_at = (unixepoch()*1000)
                 WHERE id = :id AND state = 'running'",
                named_params! { ":err": err, ":retry": retry_at, ":id": id },
            )?;
            if changed == 0 {
                bail!("fail_job: job {id} is missing or not running");
            }
            Ok(())
        })
        .await
    }

    /// Requeues jobs stuck in `running` that a worker abandoned mid-job — there is
    /// no lease (`03 §6` "restart + requeue"; `07` gap #6). Resets them to `pending`
    /// so they are reclaimable; returns the count requeued. Does **not** touch
    /// `attempts` (a crash is not a logical failure).
    ///
    /// - `older_than_ms <= 0` — the **startup sweep**: with no worker live, requeue
    ///   *every* `running` job **unconditionally** (no `updated_at` comparison, so it
    ///   is immune to any sub-second clock skew — a job marked running in the last
    ///   fraction of a second before a crash is never missed).
    /// - `older_than_ms > 0` — the **periodic visibility sweep**: requeue jobs whose
    ///   `updated_at` (stamped by `claim` with the `unixepoch()*1000` DB clock) is at
    ///   least that far in the past. Same clock on both sides, so no mismatch.
    pub async fn reset_stale_running_jobs(&self, older_than_ms: i64) -> Result<u64> {
        self.with_conn(move |conn| {
            let changed = if older_than_ms <= 0 {
                conn.execute(
                    "UPDATE jobs SET state = 'pending', updated_at = (unixepoch()*1000)
                     WHERE state = 'running'",
                    [],
                )?
            } else {
                conn.execute(
                    "UPDATE jobs SET state = 'pending', updated_at = (unixepoch()*1000)
                     WHERE state = 'running' AND updated_at <= (unixepoch()*1000 - ?1)",
                    rusqlite::params![older_than_ms],
                )?
            };
            Ok(changed as u64)
        })
        .await
    }

    /// Deletes at most `batch` (capped at [`PRUNE_DONE_BATCH_MAX`]) `done` jobs whose
    /// `updated_at` is older than `before` (unix ms), in one transaction, returning how many
    /// went (`03 §5` Done-job pruning, A166). `pending|running|failed|dead` rows are never
    /// touched. **Every `graph_extract` row is exempt:** the graph backfill cursor is
    /// `MAX(frame_id)` over those rows and `graph_backfill_status().done_extract` counts them
    /// (`03 §7h.6`), so pruning any of them would move the cursor or the cluster marker
    /// (reliability arc 2 decision; the rows stay unbounded until both move to internal KV).
    ///
    /// The candidate scan is served by `idx_jobs_ready` (leading `state`); no new index.
    /// Callers loop until a call returns less than `batch`, yielding the writer in between.
    pub async fn prune_done_jobs(&self, before: i64, batch: u32) -> Result<u64> {
        let limit = i64::from(batch.min(PRUNE_DONE_BATCH_MAX));
        if limit == 0 {
            return Ok(0);
        }
        self.with_conn(move |conn| {
            let deleted = conn.execute(
                "DELETE FROM jobs WHERE id IN (
                     SELECT id FROM jobs
                     WHERE state = 'done' AND kind <> 'graph_extract' AND updated_at < ?1
                     LIMIT ?2
                 )",
                rusqlite::params![before, limit],
            )?;
            Ok(deleted as u64)
        })
        .await
    }

    /// Aggregate queue counts by state for the diagnostics surface (`03 §7`), plus the
    /// per-kind `vision_tag` pending/running split that drives the tray + quick-menu
    /// "Start/Stop vision tagging" label (0.3.2 PR3, `03 §7d`). One `GROUP BY state, kind`
    /// pass fills both — the vision fields are subsets of the aggregate `pending`/`running`.
    /// `done` counts the `done` rows still present: those within `jobs.done_retention_days`
    /// plus every `graph_extract` row, which pruning exempts ([`Self::prune_done_jobs`]).
    pub async fn job_stats(&self) -> Result<JobStats> {
        self.with_reader(move |conn| {
            let mut stats = JobStats::default();
            let mut stmt =
                conn.prepare("SELECT state, kind, COUNT(*) FROM jobs GROUP BY state, kind")?;
            let rows = stmt.query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, i64>(2)?,
                ))
            })?;
            for row in rows {
                let (state, kind, count) = row?;
                let count = count as u64;
                match state.as_str() {
                    "pending" => stats.pending += count,
                    "running" => stats.running += count,
                    "done" => stats.done += count,
                    "failed" => stats.failed += count,
                    "dead" => stats.dead += count,
                    _ => {}
                }
                if kind == "vision_tag" {
                    match state.as_str() {
                        "pending" => stats.vision_pending += count,
                        "running" => stats.vision_running += count,
                        _ => {}
                    }
                }
            }
            Ok(stats)
        })
        .await
    }

    /// The capture heartbeat's one store read (`03 §9`, A158): per-kind `pending`/`running`/
    /// `dead` counts (`idx_jobs_ready` leads on `state`, so the filter is index-served), the
    /// newest report run by `updated_at` projected through [`ReportSummary::from_run`] (so the
    /// error-code allowlist applies), and the database's logical size from
    /// `page_count × page_size` (the WAL file is not included). One `with_conn` call.
    pub async fn health_store_read(&self) -> Result<HealthStoreRead> {
        self.with_reader(move |conn| {
            let mut queue: Vec<QueueDepth> = JobKind::ALL
                .iter()
                .map(|&kind| QueueDepth {
                    kind,
                    pending: 0,
                    running: 0,
                    dead: 0,
                })
                .collect();
            let mut dead_jobs = 0_u64;
            let mut stmt = conn.prepare(
                "SELECT kind, state, COUNT(*) FROM jobs
                 WHERE state IN ('pending', 'running', 'dead') GROUP BY kind, state",
            )?;
            let rows = stmt.query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, i64>(2)?,
                ))
            })?;
            for row in rows {
                let (kind, state, count) = row?;
                let count = count.max(0) as u64;
                if state == "dead" {
                    dead_jobs += count;
                }
                // A retired kind still counts toward `dead_jobs`, but has no queue entry.
                let Ok(kind) = kind_from_token(&kind) else {
                    continue;
                };
                let entry = &mut queue[kind.registry_index()];
                match state.as_str() {
                    "pending" => entry.pending += count,
                    "running" => entry.running += count,
                    "dead" => entry.dead += count,
                    _ => {}
                }
            }
            drop(stmt);

            let payload: Option<String> = conn
                .query_row(
                    "SELECT payload FROM report_runs ORDER BY updated_at DESC, run_id DESC LIMIT 1",
                    [],
                    |r| r.get(0),
                )
                .optional()?;
            let last_report = payload
                .map(|json| serde_json::from_str::<ReportRun>(&json))
                .transpose()?
                .map(|run| ReportHealth::from(ReportSummary::from_run(&run)));

            let page_count: i64 = conn.query_row("PRAGMA page_count", [], |r| r.get(0))?;
            let page_size: i64 = conn.query_row("PRAGMA page_size", [], |r| r.get(0))?;
            let db_bytes = u64::try_from(page_count.saturating_mul(page_size)).ok();

            Ok(HealthStoreRead {
                queue,
                dead_jobs,
                last_report,
                db_bytes,
            })
        })
        .await
    }

    /// Count of `vision_tag` jobs currently `pending` or `running` — the in-flight
    /// vision backlog the idle backfill watches as a low-watermark (index-backed by
    /// `idx_jobs_frame_kind_state`).
    pub async fn pending_vision_job_count(&self) -> Result<u64> {
        self.with_conn(move |conn| {
            let count: i64 = conn.query_row(
                "SELECT COUNT(*) FROM jobs
                 WHERE kind = 'vision_tag' AND state IN ('pending', 'running')",
                [],
                |r| r.get(0),
            )?;
            Ok(count as u64)
        })
        .await
    }

    /// Count of jobs of one kind in `pending` or `running` — lets an idle producer tell
    /// whether a run of that kind is already queued or in flight before it enqueues another
    /// (`03 §5`; the `session_embed` producer uses it, `03 §7i.2`).
    pub async fn pending_jobs_of_kind(&self, kind: JobKind) -> Result<u64> {
        self.with_conn(move |conn| {
            let count: i64 = conn.query_row(
                "SELECT COUNT(*) FROM jobs
                 WHERE kind = ?1 AND state IN ('pending', 'running')",
                [kind_token(kind)],
                |r| r.get(0),
            )?;
            Ok(count as u64)
        })
        .await
    }

    /// Deletes all `pending` `vision_tag` jobs (the tray/quick-menu "Stop vision tagging"
    /// action, 0.3.2 PR3; `03 §7d`), returning how many were removed. Only `pending` rows
    /// are dropped: a `running` job has no lease to revoke, so vision work already in
    /// flight completes and is never lost. No schema change — a plain `DELETE` on the
    /// existing `jobs` table (D10).
    pub async fn cancel_pending_vision_jobs(&self) -> Result<u64> {
        self.with_conn(move |conn| {
            let changed = conn.execute(
                "DELETE FROM jobs WHERE kind = 'vision_tag' AND state = 'pending'",
                [],
            )?;
            Ok(changed as u64)
        })
        .await
    }
}

#[cfg(test)]
mod health_read_tests {
    use super::*;
    use traits::{ReportError, ReportOutcome, ReportRunKind, ReportRunPhase};

    fn run(run_id: &str, created_at: i64) -> ReportRun {
        ReportRun {
            requested_range: None,
            run_id: run_id.to_owned(),
            source_id: "profile".to_owned(),
            kind: ReportRunKind::Daily,
            schedule_id: None,
            revision_of: None,
            window_start: created_at,
            window_end: created_at + 1,
            timezone: "UTC".to_owned(),
            local_date: "1970-01-01".to_owned(),
            phase: ReportRunPhase::Queued,
            outcome: None,
            error: None,
            result: None,
            config_snapshot: "{}".to_owned(),
            created_at,
            updated_at: created_at,
            auto_retry: None,
        }
    }

    async fn job(store: &SqliteStore, kind: JobKind) -> i64 {
        store
            .enqueue_job(NewJob {
                kind,
                frame_id: None,
                priority: 0,
                max_attempts: 3,
                not_before: 0,
            })
            .await
            .unwrap()
    }

    async fn set_state(store: &SqliteStore, id: i64, state: &'static str) {
        store
            .with_conn(move |conn| {
                conn.execute(
                    "UPDATE jobs SET state = ?2 WHERE id = ?1",
                    rusqlite::params![id, state],
                )?;
                Ok(())
            })
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn health_read_counts_open_states_per_kind_and_projects_the_newest_run() {
        let store = SqliteStore::open_in_memory().unwrap();
        let empty = store.health_store_read().await.unwrap();
        assert_eq!(empty.queue.len(), JobKind::ALL.len());
        assert!(empty
            .queue
            .iter()
            .zip(JobKind::ALL)
            .all(|(q, k)| q.kind == k && q.pending == 0 && q.running == 0 && q.dead == 0));
        assert_eq!(empty.dead_jobs, 0);
        assert_eq!(empty.last_report, None);
        assert!(empty.db_bytes.is_some_and(|b| b > 0));

        let _pending = job(&store, JobKind::EmbedText).await;
        let running = job(&store, JobKind::EmbedText).await;
        set_state(&store, running, "running").await;
        let dead = job(&store, JobKind::VisionTag).await;
        set_state(&store, dead, "dead").await;
        let done = job(&store, JobKind::VisionTag).await;
        set_state(&store, done, "done").await;
        // A row of a retired kind counts toward `dead_jobs` only.
        store
            .with_conn(|conn| {
                conn.execute(
                    "INSERT INTO jobs(kind, state, priority, attempts, max_attempts, not_before)
                     VALUES ('embed_image', 'dead', 0, 3, 3, 0)",
                    [],
                )?;
                Ok(())
            })
            .await
            .unwrap();

        // The older run is updated last, so it is the newest by `updated_at`.
        store.create_report_run(run("older", 1_000)).await.unwrap();
        store.create_report_run(run("newer", 2_000)).await.unwrap();
        let mut older = store.get_report_run("older").await.unwrap().unwrap();
        older.phase = ReportRunPhase::Finished;
        older.outcome = Some(ReportOutcome::Failed);
        older.error = Some(ReportError {
            code: "PRIVATE_DETAIL".to_owned(),
            message: "C:/Users/someone/secret".to_owned(),
        });
        older.updated_at = 3_000;
        store.update_report_run(older).await.unwrap();

        let read = store.health_store_read().await.unwrap();
        let embed = read.queue[JobKind::EmbedText.registry_index()];
        assert_eq!((embed.pending, embed.running, embed.dead), (1, 1, 0));
        let vision = read.queue[JobKind::VisionTag.registry_index()];
        assert_eq!((vision.pending, vision.running, vision.dead), (0, 0, 1));
        assert_eq!(read.dead_jobs, 2, "retired-kind dead rows still count");
        let report = read.last_report.expect("newest run");
        assert_eq!(report.run_id, "older");
        assert_eq!(report.updated_at, 3_000);
        assert_eq!(report.outcome, Some(ReportOutcome::Failed));
        assert_eq!(
            report.error_code, None,
            "unallowlisted codes project as null"
        );
    }
}

#[cfg(test)]
mod prune_tests {
    use super::*;

    const DAY: i64 = 86_400_000;
    const NOW: i64 = 1_800_000_000_000;

    /// Inserts one job row directly with an explicit state and `updated_at`.
    async fn row(
        store: &SqliteStore,
        kind: &'static str,
        frame: Option<i64>,
        state: &'static str,
        updated_at: i64,
    ) {
        store
            .with_conn(move |conn| {
                conn.execute(
                    "INSERT INTO jobs(kind, frame_id, state, updated_at) VALUES (?1, ?2, ?3, ?4)",
                    rusqlite::params![kind, frame, state, updated_at],
                )?;
                Ok(())
            })
            .await
            .unwrap();
    }

    async fn frame(store: &SqliteStore, id: i64) {
        store
            .with_conn(move |conn| {
                conn.execute(
                    "INSERT INTO frames(id, captured_at, monitor_index, width, height, image_path, content_hash)
                     VALUES (?1, ?1, 0, 1, 1, 'frames/x.webp', 'h')",
                    [id],
                )?;
                Ok(())
            })
            .await
            .unwrap();
    }

    async fn count(store: &SqliteStore, sql: &'static str) -> i64 {
        store
            .with_conn(move |conn| Ok(conn.query_row(sql, [], |r| r.get(0))?))
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn pruning_leaves_backfill_status_unchanged() {
        let store = SqliteStore::open_in_memory().unwrap();
        for id in 1..=6 {
            frame(&store, id).await;
        }
        // Old done extraction rows, the newest of which holds the cursor, beside old done
        // rows of other kinds that pruning may take.
        for id in 1..=5 {
            row(&store, "graph_extract", Some(id), "done", NOW - 30 * DAY).await;
            row(&store, "embed_text", Some(id), "done", NOW - 30 * DAY).await;
        }
        row(&store, "graph_extract", Some(6), "pending", NOW - 30 * DAY).await;
        row(&store, "graph_cluster", None, "done", NOW - 30 * DAY).await;
        let before = store.graph_backfill_status().await.unwrap();
        assert_eq!(before.cursor, Some(6));
        assert_eq!(before.done_extract, 5);

        let pruned = store.prune_done_jobs(NOW - 7 * DAY, 5_000).await.unwrap();
        assert_eq!(pruned, 6, "the five embed_text rows and the cluster row");
        let after = store.graph_backfill_status().await.unwrap();
        assert_eq!(
            after, before,
            "cursor, done_extract and the pending counts are unchanged"
        );
        assert_eq!(
            count(
                &store,
                "SELECT COUNT(*) FROM jobs WHERE kind = 'graph_extract'"
            )
            .await,
            6
        );
    }

    #[tokio::test]
    async fn pending_running_failed_dead_rows_survive() {
        let store = SqliteStore::open_in_memory().unwrap();
        for state in ["pending", "running", "failed", "dead", "done"] {
            row(&store, "embed_text", None, state, NOW - 365 * DAY).await;
            row(&store, "vision_tag", None, state, NOW - 365 * DAY).await;
        }
        let pruned = store.prune_done_jobs(NOW, 5_000).await.unwrap();
        assert_eq!(pruned, 2);
        assert_eq!(
            count(&store, "SELECT COUNT(*) FROM jobs WHERE state = 'done'").await,
            0
        );
        for state in ["pending", "running", "failed", "dead"] {
            let n: i64 = store
                .with_conn(move |conn| {
                    Ok(conn.query_row(
                        "SELECT COUNT(*) FROM jobs WHERE state = ?1",
                        [state],
                        |r| r.get(0),
                    )?)
                })
                .await
                .unwrap();
            assert_eq!(n, 2, "{state} rows survive");
        }
    }

    #[tokio::test]
    async fn prunes_at_most_5000_rows_per_transaction() {
        let store = SqliteStore::open_in_memory().unwrap();
        store
            .with_conn(|conn| {
                conn.execute(
                    "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 5003)
                     INSERT INTO jobs(kind, state, updated_at) SELECT 'embed_text', 'done', ?1 FROM n",
                    [NOW - 30 * DAY],
                )?;
                Ok(())
            })
            .await
            .unwrap();
        // A boundary row: exactly at the cutoff is not older than it, so it stays.
        row(&store, "embed_text", None, "done", NOW - 7 * DAY).await;
        let cutoff = NOW - 7 * DAY;
        assert_eq!(store.prune_done_jobs(cutoff, 7).await.unwrap(), 7);
        assert_eq!(
            store.prune_done_jobs(cutoff, u32::MAX).await.unwrap(),
            4_996
        );
        assert_eq!(store.prune_done_jobs(cutoff, u32::MAX).await.unwrap(), 0);
        assert_eq!(store.prune_done_jobs(cutoff, 0).await.unwrap(), 0);
        assert_eq!(
            count(&store, "SELECT COUNT(*) FROM jobs").await,
            1,
            "the boundary row"
        );
    }

    #[tokio::test]
    async fn job_stats_done_means_done_within_retention() {
        let store = SqliteStore::open_in_memory().unwrap();
        frame(&store, 1).await;
        row(&store, "embed_text", None, "done", NOW - 30 * DAY).await;
        row(&store, "vision_tag", None, "done", NOW - 30 * DAY).await;
        row(&store, "embed_text", None, "done", NOW - DAY).await;
        row(&store, "graph_extract", Some(1), "done", NOW - 30 * DAY).await;
        assert_eq!(store.job_stats().await.unwrap().done, 4);
        store.prune_done_jobs(NOW - 7 * DAY, 5_000).await.unwrap();
        // Done within retention (1) plus the exempt graph_extract row (1).
        assert_eq!(store.job_stats().await.unwrap().done, 2);
    }
}

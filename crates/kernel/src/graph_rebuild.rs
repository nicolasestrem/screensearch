//! The rules-versioned graph rebuild (`03 §7h.6`, `06` #164 U9.c, maintainer ruling
//! 2026-12-07).
//!
//! When [`graph::GRAPH_RULES_VERSION`] is above the stored `graph.rules_version`, the stored
//! links were produced by older extraction rules and some of them are wrong. The rebuild runs
//! **once per version bump**:
//!
//! 1. [`ensure_rules_version`] calls the store's single-transaction rebuild: it deletes every
//!    extractor-derived row (all `session_entities` links, `source='heuristic'` aliases,
//!    heuristic entities no `llm`/`user` alias still names) and every `graph_extract` job row,
//!    which resets the queue cursor to empty. It keeps model-written entities and aliases and
//!    every thread, member and override row. It records the old cursor as the pause target and
//!    writes the new version.
//! 2. The existing resumable backfill (`crate::graph_backfill`) re-extracts history from the
//!    start, through the normal queue. A restart mid-way resumes from the queue cursor; the
//!    version is already current, so nothing is deleted twice.
//! 3. Clustering is paused while the target row exists and extraction has not reached it
//!    ([`clustering_paused`]), so thread ids change once, at the first pass over the
//!    re-extracted graph, not on every pass over a partial one.
//! 4. After that first pass, [`finish_rebuild`] marks the graph-derived insights stale and
//!    clears the target row.

use traits::{GraphBackfillStatus, Store, GRAPH_REBUILD_TARGET_KEY};

/// Runs the rules rebuild when the stored version is behind [`graph::GRAPH_RULES_VERSION`]
/// (`03 §7h.6`). Idempotent: a current version is a no-op. Logs one `info` line with the
/// deleted counts when the rebuild ran.
pub(crate) async fn ensure_rules_version(store: &dyn Store) -> anyhow::Result<()> {
    if let Some(counts) = store
        .graph_rules_rebuild(graph::GRAPH_RULES_VERSION)
        .await?
    {
        if counts.target_frame_id.is_none() && counts.links_deleted == 0 {
            // Nothing had been extracted (a new or rebuilt database): only the version moved.
            tracing::debug!(
                to_version = graph::GRAPH_RULES_VERSION,
                "graph rules version recorded on an empty graph"
            );
            return Ok(());
        }
        tracing::info!(
            from_version = counts.from_version,
            to_version = graph::GRAPH_RULES_VERSION,
            links_deleted = counts.links_deleted,
            heuristic_aliases_deleted = counts.heuristic_aliases_deleted,
            heuristic_entities_deleted = counts.heuristic_entities_deleted,
            extract_jobs_deleted = counts.extract_jobs_deleted,
            target_frame_id = counts.target_frame_id,
            "graph rules rebuild: derived rows deleted; history will be re-extracted"
        );
    }
    Ok(())
}

/// The pause target while a rules rebuild is re-extracting, `None` otherwise. A row that does
/// not parse is an error, never silently "no rebuild".
pub(crate) async fn rebuild_target(store: &dyn Store) -> anyhow::Result<Option<i64>> {
    match store.get_setting(GRAPH_REBUILD_TARGET_KEY).await? {
        None => Ok(None),
        Some(value) => value.trim().parse::<i64>().map(Some).map_err(|error| {
            anyhow::anyhow!("{GRAPH_REBUILD_TARGET_KEY} holds {value:?}, not a frame id: {error}")
        }),
    }
}

/// `true` while re-extraction has not yet covered every frame that was extracted before the
/// rebuild: work is still pending, or the queue cursor is below `target` while frames above it
/// remain. A target whose frames were purged since is reached once nothing is above the cursor.
pub(crate) fn clustering_paused(status: &GraphBackfillStatus, target: i64) -> bool {
    if status.pending_extract > 0 {
        return true;
    }
    let cursor_reached = status.cursor.is_some_and(|cursor| cursor >= target);
    let frames_above_cursor = match status.max_frame_id {
        Some(max_frame_id) => status.cursor.is_none_or(|cursor| cursor < max_frame_id),
        None => false,
    };
    !cursor_reached && frames_above_cursor
}

/// Ends a rules rebuild after its first cluster pass: marks the graph-derived insights stale
/// and clears the pause target (`03 §7h.6`, `03 §7j.5`).
pub(crate) async fn finish_rebuild(store: &dyn Store) -> anyhow::Result<()> {
    let insights_marked_stale = store.graph_finish_rebuild().await?;
    tracing::info!(
        insights_marked_stale,
        "graph rules rebuild complete: threads re-planned over the re-extracted graph"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn status(cursor: Option<i64>, max_frame_id: Option<i64>, pending: u64) -> GraphBackfillStatus {
        GraphBackfillStatus {
            cursor,
            max_frame_id,
            pending_extract: pending,
            ..GraphBackfillStatus::default()
        }
    }

    #[test]
    fn paused_until_the_cursor_reaches_the_target_with_no_pending_work() {
        // Nothing re-extracted yet.
        assert!(clustering_paused(&status(None, Some(500), 0), 400));
        // Part-way.
        assert!(clustering_paused(&status(Some(200), Some(500), 0), 400));
        // At the target but a batch is still pending.
        assert!(clustering_paused(&status(Some(400), Some(500), 3), 400));
        // At or past the target, nothing pending: the pause ends even though newer frames
        // are still above the cursor.
        assert!(!clustering_paused(&status(Some(400), Some(500), 0), 400));
        assert!(!clustering_paused(&status(Some(450), Some(500), 0), 400));
    }

    #[test]
    fn a_target_whose_frames_were_purged_is_reached_once_nothing_is_above_the_cursor() {
        // Retention removed the frames up to the old target: the cursor can never reach 400,
        // but no frame is left above it.
        assert!(!clustering_paused(&status(Some(300), Some(300), 0), 400));
        assert!(!clustering_paused(&status(None, None, 0), 400));
    }

    #[test]
    fn a_target_frame_whose_re_extraction_died_ends_the_pause() {
        // The store counts a dead `graph_extract` row toward the cursor and not as pending
        // (store test `a_dead_target_frame_still_moves_the_cursor_to_the_target_with_nothing_pending`),
        // so a target whose job dies again leaves the cursor at the target with nothing
        // pending: the pause ends, with or without newer frames above it.
        assert!(!clustering_paused(&status(Some(400), Some(400), 0), 400));
        assert!(!clustering_paused(&status(Some(400), Some(900), 0), 400));
    }

    // ---- End to end over the production pieces (store, queue, extraction, clustering) ----

    use std::sync::Arc;

    use store::SqliteStore;
    use traits::{
        EntityKind, GraphHit, JobKind, NewFrame, NewSession, NormalizationProposal, OcrResult,
        SessionKind, ThreadOverrideDraft, ThreadOverrideKind, ThreadOverridePayload,
        GRAPH_RULES_VERSION_KEY,
    };

    use crate::graph_backfill::{enqueue_next_batch, run_to_completion, Batch};
    use crate::graph_cluster::ClusterProgress;

    const DAY_MS: i64 = 86_400_000;
    const GROUP_A_URL: &str = "https://github.com/acme/widgets/pull/42";
    const GROUP_B_URL: &str = "https://gitlab.com/contoso/infra/-/merge_requests/7";

    async fn new_store() -> Arc<dyn Store> {
        Arc::new(SqliteStore::open_in_memory().expect("in-memory store"))
    }

    /// One session owning one frame on `url`, starting at `day`; returns `(session, frame)`.
    async fn session_on(store: &dyn Store, day: i64, url: &str) -> (i64, i64) {
        let started_at = day * DAY_MS;
        let frame_id = store
            .insert_frame(NewFrame {
                captured_at: started_at + 1_000,
                monitor_index: 0,
                width: 1920,
                height: 1080,
                image_path: format!("frames/{day}.webp"),
                content_hash: format!("hash-{day}"),
                app_hint: Some("firefox".to_string()),
                window_title: Some("Review".to_string()),
                browser_url: Some(url.to_string()),
                capture_trigger: None,
            })
            .await
            .expect("insert frame");
        store
            .insert_ocr(
                frame_id,
                OcrResult {
                    text: "reviewing the change".to_string(),
                    mean_confidence: 0.9,
                    engine: "test".to_string(),
                    spans: Vec::new(),
                },
            )
            .await
            .expect("insert ocr");
        let session_id = store
            .insert_session(NewSession {
                started_at,
                ended_at: Some(started_at + 3_600_000),
                kind: SessionKind::Focus,
                tool: None,
                host: None,
                context_key: format!("ctx:{day}"),
                confidence: 0.9,
                frozen: false,
            })
            .await
            .expect("insert session");
        store
            .assign_frames_session(&[frame_id], Some(session_id))
            .await
            .expect("assign frame");
        (session_id, frame_id)
    }

    /// Two disjoint pairs of sessions (one code host each): two threads under any rules.
    async fn seed_two_groups(store: &dyn Store) -> Vec<(i64, i64)> {
        vec![
            session_on(store, 1, GROUP_A_URL).await,
            session_on(store, 2, GROUP_A_URL).await,
            session_on(store, 3, GROUP_B_URL).await,
            session_on(store, 4, GROUP_B_URL).await,
        ]
    }

    /// What the pre-2026-12 rules left behind: a `UTF-8` ticket link in every session, which
    /// chains both groups into one thread. Written through the production hit upsert, then the
    /// stored version is set back to 1 as an older build would have left it.
    async fn inject_old_rules_hub(store: &dyn Store, members: &[(i64, i64)]) {
        for (index, (session_id, frame_id)) in members.iter().enumerate() {
            store
                .graph_apply_hits(
                    Some(*session_id),
                    *frame_id,
                    (index as i64 + 1) * DAY_MS + 1_000,
                    &[GraphHit {
                        kind: EntityKind::Ref,
                        canonical_name: "UTF-8".to_string(),
                        normalized_key: "utf-8".to_string(),
                        confidence: 0.85,
                        aliases: Vec::new(),
                    }],
                )
                .await
                .expect("old-rule hit");
        }
        crate::graph_cluster::run_pass(store, 10 * DAY_MS)
            .await
            .expect("old-rule pass");
        store
            .set_setting(GRAPH_RULES_VERSION_KEY, "1")
            .await
            .expect("older build's version row");
    }

    async fn thread_count(store: &dyn Store) -> u64 {
        store.graph_table_counts().await.expect("counts").threads
    }

    async fn has_entity(store: &dyn Store, normalized_key: &str) -> bool {
        store
            .graph_entity_catalog(1_000)
            .await
            .expect("catalog")
            .iter()
            .any(|row| row.normalized_key == normalized_key)
    }

    /// Claims and runs every pending `graph_extract` job through the production body.
    async fn drain_extract(store: &Arc<dyn Store>) {
        loop {
            let jobs = store
                .claim_jobs(&[JobKind::GraphExtract], 16, crate::worker_pool::now_ms())
                .await
                .expect("claim");
            if jobs.is_empty() {
                return;
            }
            for job in jobs {
                let outcome = crate::graph_extract::run(store, job.frame_id).await;
                assert!(matches!(
                    outcome,
                    crate::worker_pool::Outcome::Complete { .. }
                ));
                store.complete_job(job.id).await.expect("complete");
            }
        }
    }

    #[tokio::test]
    async fn rules_version_bump_rebuilds_once_and_only_once() {
        let store = new_store().await;
        let members = seed_two_groups(store.as_ref()).await;
        let clean = run_to_completion(&store).await.expect("first build");
        assert_eq!(clean.threads, 2, "two disjoint groups");
        inject_old_rules_hub(store.as_ref(), &members).await;
        assert_eq!(
            thread_count(store.as_ref()).await,
            1,
            "the old hub chains them"
        );
        assert!(has_entity(store.as_ref(), "utf-8").await);

        // The bump: rebuild, re-extract under the current rules, re-plan once.
        let rebuilt = run_to_completion(&store).await.expect("rebuild");
        assert_eq!(rebuilt.threads, 2);
        assert_eq!(rebuilt.entities, clean.entities, "the UTF-8 row is gone");
        assert_eq!(rebuilt.session_entities, clean.session_entities);
        assert!(!has_entity(store.as_ref(), "utf-8").await);
        assert_eq!(
            store
                .get_setting(GRAPH_RULES_VERSION_KEY)
                .await
                .expect("read")
                .as_deref(),
            Some(graph::GRAPH_RULES_VERSION.to_string().as_str())
        );
        assert_eq!(rebuild_target(store.as_ref()).await.expect("target"), None);

        // Only once: the next start finds the version current and deletes nothing.
        let done_before = store
            .graph_backfill_status()
            .await
            .expect("status")
            .done_extract;
        assert_eq!(
            store
                .graph_rules_rebuild(graph::GRAPH_RULES_VERSION)
                .await
                .expect("second check"),
            None
        );
        let again = run_to_completion(&store).await.expect("second run");
        assert_eq!(again, rebuilt);
        assert_eq!(
            store
                .graph_backfill_status()
                .await
                .expect("status")
                .done_extract,
            done_before,
            "no extract job row was deleted or re-run"
        );
    }

    #[tokio::test]
    async fn rebuild_preserves_thread_overrides() {
        let store = new_store().await;
        seed_two_groups(store.as_ref()).await;
        run_to_completion(&store).await.expect("first build");
        let stored = store.graph_stored_threads().await.expect("threads");
        assert_eq!(stored.len(), 2);
        let (survivor, source) = (&stored[0], &stored[1]);
        let now = 10 * DAY_MS;
        store
            .graph_insert_thread_override(
                &ThreadOverrideDraft {
                    kind: ThreadOverrideKind::Merge,
                    thread_id: Some(source.id),
                    target_thread_id: Some(survivor.id),
                    payload: ThreadOverridePayload::Merge {
                        session_ids: source.sessions.iter().map(|m| m.session_id).collect(),
                    },
                },
                now,
            )
            .await
            .expect("merge override");
        store
            .graph_insert_thread_override(
                &ThreadOverrideDraft {
                    kind: ThreadOverrideKind::Rename,
                    thread_id: Some(survivor.id),
                    target_thread_id: None,
                    payload: ThreadOverridePayload::Rename {
                        title: "Release work".to_string(),
                    },
                },
                now + 1,
            )
            .await
            .expect("rename override");
        crate::graph_cluster::run_pass(store.as_ref(), now + 2)
            .await
            .expect("apply overrides");
        let merged = store.graph_stored_threads().await.expect("threads");
        let overrides = store.graph_thread_overrides().await.expect("overrides");
        assert_eq!(overrides.len(), 2);
        store
            .set_setting(GRAPH_RULES_VERSION_KEY, "1")
            .await
            .expect("older build's version row");

        // The delete itself touches no thread, member or override row.
        ensure_rules_version(store.as_ref()).await.expect("rebuild");
        assert_eq!(store.graph_stored_threads().await.expect("threads"), merged);
        assert_eq!(
            store.graph_thread_overrides().await.expect("overrides"),
            overrides
        );

        // After re-extraction and the first pass the merge still holds: same ids, the
        // survivor holds all four sessions under the user's title, the source is retained
        // empty, and both override rows are still there.
        run_to_completion(&store)
            .await
            .expect("re-extract and re-plan");
        let after = store.graph_stored_threads().await.expect("threads");
        assert_eq!(
            after.iter().map(|t| t.id).collect::<Vec<_>>(),
            merged.iter().map(|t| t.id).collect::<Vec<_>>()
        );
        let survivor_after = after
            .iter()
            .find(|t| t.id == survivor.id)
            .expect("survivor");
        assert_eq!(survivor_after.sessions.len(), 4);
        assert_eq!(survivor_after.title, "Release work");
        let source_after = after.iter().find(|t| t.id == source.id).expect("source");
        assert!(source_after.sessions.is_empty());
        assert_eq!(
            store.graph_thread_overrides().await.expect("overrides"),
            overrides
        );
    }

    #[tokio::test]
    async fn model_written_entities_and_aliases_survive_the_rebuild() {
        let store = new_store().await;
        seed_two_groups(store.as_ref()).await;
        run_to_completion(&store).await.expect("first build");
        let repo = store
            .graph_entity_catalog(1_000)
            .await
            .expect("catalog")
            .into_iter()
            .find(|row| row.kind == EntityKind::Repo && row.normalized_key.contains("acme/widgets"))
            .expect("heuristic repo entity");
        store
            .graph_apply_normalization(&[
                NormalizationProposal {
                    kind: repo.kind,
                    canonical_name: repo.canonical_name.clone(),
                    normalized_key: repo.normalized_key.clone(),
                    aliases: vec!["the widgets repo".to_string()],
                    matched_entity_id: Some(repo.id),
                    confidence: 0.7,
                },
                NormalizationProposal {
                    kind: EntityKind::App,
                    canonical_name: "Release planning".to_string(),
                    normalized_key: "release planning".to_string(),
                    aliases: vec!["release plan".to_string()],
                    matched_entity_id: None,
                    confidence: 0.7,
                },
            ])
            .await
            .expect("normalization");
        let model_rows = |catalog: Vec<traits::EntityCatalogRow>| {
            catalog
                .into_iter()
                .filter(|row| {
                    row.aliases
                        .iter()
                        .any(|(_, source)| *source == traits::AliasSource::Llm)
                })
                .map(|row| (row.id, row.normalized_key, row.aliases))
                .collect::<Vec<_>>()
        };
        let before = model_rows(store.graph_entity_catalog(1_000).await.expect("catalog"));
        assert_eq!(before.len(), 2);
        store
            .set_setting(GRAPH_RULES_VERSION_KEY, "1")
            .await
            .expect("older build's version row");
        run_to_completion(&store).await.expect("rebuild");
        let after = model_rows(store.graph_entity_catalog(1_000).await.expect("catalog"));
        assert_eq!(after, before, "same ids, keys and aliases");
    }

    #[tokio::test]
    async fn clustering_waits_for_the_rebuild_and_a_restart_resumes_without_deleting_again() {
        let store = new_store().await;
        let members = seed_two_groups(store.as_ref()).await;
        run_to_completion(&store).await.expect("first build");
        inject_old_rules_hub(store.as_ref(), &members).await;
        let old_threads = store.graph_stored_threads().await.expect("threads");
        assert_eq!(old_threads.len(), 1);

        ensure_rules_version(store.as_ref()).await.expect("rebuild");
        let target = rebuild_target(store.as_ref())
            .await
            .expect("target")
            .expect("a populated graph sets the pause target");

        // A cluster job left from before the rebuild runs now: it skips without planning and
        // without recording progress, so the scheduler will enqueue it again later.
        let progress = ClusterProgress::new();
        let outcome =
            crate::graph_cluster::run(&store, crate::worker_pool::now_ms(), Some(&progress)).await;
        assert!(matches!(
            outcome,
            crate::worker_pool::Outcome::Complete { .. }
        ));
        assert_eq!(
            store.graph_stored_threads().await.expect("threads"),
            old_threads
        );
        assert_eq!(
            progress.last_clustered_done_extract(),
            ClusterProgress::NEVER
        );

        // Part of the history is re-extracted, then the app restarts: the version is current,
        // so nothing is deleted and the backfill resumes from the queue cursor.
        assert_eq!(
            enqueue_next_batch(store.as_ref(), 2, u64::MAX)
                .await
                .expect("batch"),
            Batch::Enqueued(2)
        );
        drain_extract(&store).await;
        let partial = store.graph_table_counts().await.expect("counts");
        assert!(partial.session_entities > 0);
        ensure_rules_version(store.as_ref()).await.expect("restart");
        assert_eq!(store.graph_table_counts().await.expect("counts"), partial);
        let status = store.graph_backfill_status().await.expect("status");
        assert!(status.cursor.is_some_and(|cursor| cursor < target));
        let outcome =
            crate::graph_cluster::run(&store, crate::worker_pool::now_ms(), Some(&progress)).await;
        assert!(matches!(
            outcome,
            crate::worker_pool::Outcome::Complete { .. }
        ));
        assert_eq!(
            store.graph_stored_threads().await.expect("threads"),
            old_threads,
            "still paused part-way"
        );

        // The rest is re-extracted: the next pass plans once and ends the rebuild.
        assert_eq!(
            enqueue_next_batch(store.as_ref(), 10, u64::MAX)
                .await
                .expect("batch"),
            Batch::Enqueued(2)
        );
        drain_extract(&store).await;
        let outcome =
            crate::graph_cluster::run(&store, crate::worker_pool::now_ms(), Some(&progress)).await;
        assert!(matches!(
            outcome,
            crate::worker_pool::Outcome::Complete { .. }
        ));
        assert_eq!(thread_count(store.as_ref()).await, 2);
        assert_eq!(rebuild_target(store.as_ref()).await.expect("target"), None);
        assert_ne!(
            progress.last_clustered_done_extract(),
            ClusterProgress::NEVER
        );
    }
}

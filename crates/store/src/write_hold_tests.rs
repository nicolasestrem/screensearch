//! Capture's single writer transaction and how long background writes hold the writer
//! (`03 §4` Connections / Bounded background writes, A166, `06` #166).

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use traits::{
    JobKind, NewFrame, NewJob, OcrResult, TextFilterContext, ThreadDraft, ThreadMemberDraft,
    ThreadPlan,
};

use crate::{SqliteStore, BACKGROUND_WRITE_HOLD_MS};

fn new_frame(captured_at: i64) -> NewFrame {
    NewFrame {
        captured_at,
        monitor_index: 0,
        width: 1,
        height: 1,
        image_path: format!("frames/day-0/{captured_at}-0.webp"),
        content_hash: format!("h{captured_at}"),
        app_hint: Some("Editor.exe".to_string()),
        window_title: Some("notes".to_string()),
        browser_url: None,
        capture_trigger: None,
    }
}

fn ocr() -> OcrResult {
    OcrResult {
        text: "alpha beta gamma".to_string(),
        mean_confidence: 0.9,
        engine: "test".to_string(),
        spans: Vec::new(),
    }
}

fn filter_ctx() -> TextFilterContext {
    TextFilterContext {
        target_rect: None,
        chrome_suppress_min_seen: 12,
        chrome_protect_min_chars: 48,
        chrome_region_buckets: 8,
    }
}

fn embed_job() -> NewJob {
    NewJob {
        kind: JobKind::EmbedText,
        frame_id: None,
        priority: 0,
        max_attempts: 3,
        not_before: 0,
    }
}

fn count(store: &SqliteStore, table: &str) -> i64 {
    let conn = store.conn.lock().unwrap();
    conn.query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |r| r.get(0))
        .unwrap()
}

/// The frame row, its text and its `embed_text` job commit together; when the last write
/// fails, none of them (nor the frame-id allocation) is left behind.
#[tokio::test]
async fn capture_transaction_is_all_or_nothing() {
    let store = SqliteStore::open_in_memory().unwrap();
    let id = store
        .insert_captured_frame(new_frame(1_000), ocr(), filter_ctx(), Some(embed_job()))
        .await
        .unwrap();
    assert_eq!(count(&store, "frames"), 1);
    assert_eq!(count(&store, "frame_text"), 1);
    let job_frame: i64 = store
        .conn
        .lock()
        .unwrap()
        .query_row(
            "SELECT frame_id FROM jobs WHERE kind = 'embed_text'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(job_frame, id, "the job points at the new frame");

    // Make the job insert (the transaction's last write) fail on this connection only.
    store
        .conn
        .lock()
        .unwrap()
        .execute_batch(
            "CREATE TEMP TRIGGER fail_job BEFORE INSERT ON main.jobs
             BEGIN SELECT RAISE(ABORT, 'injected'); END;",
        )
        .unwrap();
    let err = store
        .insert_captured_frame(new_frame(2_000), ocr(), filter_ctx(), Some(embed_job()))
        .await
        .unwrap_err();
    assert!(err.to_string().contains("injected"), "{err}");
    assert_eq!(count(&store, "frames"), 1, "no frame without its job");
    assert_eq!(count(&store, "frame_text"), 1, "no text without its frame");
    assert_eq!(count(&store, "jobs"), 1);

    // Without a job the same call commits frame + text only.
    store
        .conn
        .lock()
        .unwrap()
        .execute_batch("DROP TRIGGER temp.fail_job;")
        .unwrap();
    let next = store
        .insert_captured_frame(new_frame(3_000), ocr(), filter_ctx(), None)
        .await
        .unwrap();
    assert!(next > id);
    assert_eq!(count(&store, "frames"), 2);
    assert_eq!(count(&store, "jobs"), 1);
}

/// Seeds `sessions` rows `1..=n` with one raw statement.
fn seed_sessions(store: &SqliteStore, n: i64) {
    store
        .conn
        .lock()
        .unwrap()
        .execute(
            "WITH RECURSIVE k(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM k WHERE i < ?1)
             INSERT INTO sessions(id, started_at, ended_at, kind, context_key, confidence)
             SELECT i, i * 1000, i * 1000 + 500, 'focus', 'focus:x', 0.9 FROM k",
            [n],
        )
        .unwrap();
}

/// `threads` threads of `per` sessions each; `revision` changes titles so a re-apply rewrites.
fn plan(threads: i64, per: i64, revision: u32) -> ThreadPlan {
    ThreadPlan {
        threads: (0..threads)
            .map(|t| ThreadDraft {
                cluster_key: format!("k{t}"),
                title: format!("thread {t} v{revision}"),
                first_seen_at: t * per * 1000,
                last_seen_at: (t + 1) * per * 1000,
                sessions: (1..=per)
                    .map(|s| ThreadMemberDraft {
                        session_id: t * per + s,
                        confidence: 0.8,
                    })
                    .collect(),
            })
            .collect(),
        ..ThreadPlan::default()
    }
}

fn percentile(sorted: &[Duration], p: f64) -> Duration {
    let idx = ((sorted.len() as f64 - 1.0) * p).round() as usize;
    sorted[idx]
}

fn summary(label: &str, mut v: Vec<Duration>) -> Duration {
    v.sort();
    let (p50, p99, max) = (percentile(&v, 0.5), percentile(&v, 0.99), v[v.len() - 1]);
    eprintln!(
        "{label}: n={} p50={:.1}ms p99={:.1}ms max={:.1}ms",
        v.len(),
        p50.as_secs_f64() * 1e3,
        p99.as_secs_f64() * 1e3,
        max.as_secs_f64() * 1e3
    );
    max
}

/// Measurement for A166 §5 (writer versus writer), not a pass/fail bound: how long a large
/// thread plan and a full done-job prune batch hold the writer on a file database, and how
/// long a capture transaction waits behind them. Run with
/// `cargo test -p store --lib write_hold_tests::measure -- --ignored --nocapture`.
/// Sizes: `SS_PLAN_SESSIONS` (default 20000) sessions in threads of 10.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "measurement; prints p50/p99/max"]
async fn measure_background_write_holds_against_capture() {
    let sessions: i64 = std::env::var("SS_PLAN_SESSIONS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(20_000);
    let per = 10;
    let dir = tempfile::tempdir().unwrap();
    let store = SqliteStore::open_path(&dir.path().join("m.db")).unwrap();
    seed_sessions(&store, sessions);

    // Hold time of the thread plan alone.
    let mut holds = Vec::new();
    for revision in 0..10 {
        let t = Instant::now();
        store
            .graph_apply_thread_plan(&plan(sessions / per, per, revision))
            .await
            .unwrap();
        holds.push(t.elapsed());
    }
    let plan_max = summary(&format!("thread plan ({sessions} sessions) hold"), holds);

    // Hold time of one full done-job prune batch.
    let mut prune = Vec::new();
    for _ in 0..3 {
        store
            .conn
            .lock()
            .unwrap()
            .execute(
                "WITH RECURSIVE k(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM k WHERE i < 5000)
                 INSERT INTO jobs(kind, state, updated_at) SELECT 'embed_text', 'done', 0 FROM k",
                [],
            )
            .unwrap();
        let t = Instant::now();
        let n = store
            .prune_done_jobs(1, crate::PRUNE_DONE_BATCH_MAX)
            .await
            .unwrap();
        prune.push(t.elapsed());
        assert_eq!(n, 5_000);
    }
    let prune_max = summary("done-job prune batch (5000) hold", prune);

    // Capture alone, then capture while the plan is re-applied in a loop.
    let mut alone = Vec::new();
    for i in 0..200 {
        let t = Instant::now();
        store
            .insert_captured_frame(new_frame(i), ocr(), filter_ctx(), Some(embed_job()))
            .await
            .unwrap();
        alone.push(t.elapsed());
    }
    summary("capture transaction, idle writer", alone);

    let stop = Arc::new(AtomicBool::new(false));
    let bg = {
        let store = store.clone();
        let stop = stop.clone();
        tokio::spawn(async move {
            let mut revision = 100;
            while !stop.load(Ordering::Relaxed) {
                store
                    .graph_apply_thread_plan(&plan(sessions / per, per, revision))
                    .await
                    .unwrap();
                revision += 1;
            }
        })
    };
    let mut contended = Vec::new();
    for i in 0..200 {
        let t = Instant::now();
        store
            .insert_captured_frame(
                new_frame(10_000 + i),
                ocr(),
                filter_ctx(),
                Some(embed_job()),
            )
            .await
            .unwrap();
        contended.push(t.elapsed());
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    stop.store(true, Ordering::Relaxed);
    bg.await.unwrap();
    let capture_max = summary("capture transaction, plan re-applied in a loop", contended);
    eprintln!(
        "bound BACKGROUND_WRITE_HOLD_MS={BACKGROUND_WRITE_HOLD_MS}: plan max {}, prune max {}, capture wait max {}",
        plan_max.as_millis(),
        prune_max.as_millis(),
        capture_max.as_millis()
    );
}

/// A thread plan is applied in one writer transaction, so a reader on the reader connection
/// sees the old model or the new one, never a mix: every snapshot has every session in
/// exactly one thread and one title version. (A166 names this "staged then switched"; the
/// single transaction is the switch. It is not chunked: see the measurement above.)
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn staged_thread_plan_is_never_visible_half_applied() {
    let sessions = 2_000;
    let per = 10;
    let dir = tempfile::tempdir().unwrap();
    let store = SqliteStore::open_path(&dir.path().join("p.db")).unwrap();
    seed_sessions(&store, sessions);
    store
        .graph_apply_thread_plan(&plan(sessions / per, per, 0))
        .await
        .unwrap();

    let stop = Arc::new(AtomicBool::new(false));
    let writer = {
        let store = store.clone();
        let stop = stop.clone();
        tokio::spawn(async move {
            let mut revision = 1;
            while !stop.load(Ordering::Relaxed) {
                store
                    .graph_apply_thread_plan(&plan(sessions / per, per, revision))
                    .await
                    .unwrap();
                revision += 1;
            }
            revision
        })
    };
    let mut versions_seen = std::collections::HashSet::new();
    for _ in 0..200 {
        let (members, versions, version): (i64, i64, String) = store
            .with_reader(|conn| {
                let tx = conn.unchecked_transaction()?;
                let members: i64 =
                    tx.query_row("SELECT COUNT(*) FROM thread_sessions", [], |r| r.get(0))?;
                let versions: i64 = tx.query_row(
                    "SELECT COUNT(DISTINCT substr(title, instr(title, ' v'))) FROM threads",
                    [],
                    |r| r.get(0),
                )?;
                let version: String = tx.query_row(
                    "SELECT substr(title, instr(title, ' v')) FROM threads LIMIT 1",
                    [],
                    |r| r.get(0),
                )?;
                Ok((members, versions, version))
            })
            .await
            .unwrap();
        assert_eq!(members, sessions, "every session in exactly one thread");
        assert_eq!(versions, 1, "one plan version per snapshot");
        versions_seen.insert(version);
    }
    stop.store(true, Ordering::Relaxed);
    let applied = writer.await.unwrap();
    assert!(applied > 1, "the writer re-applied the plan while reading");
    eprintln!(
        "plans applied: {applied}, distinct versions observed: {}",
        versions_seen.len()
    );
}

/// Margin over [`BACKGROUND_WRITE_HOLD_MS`] for the asserted writer-versus-writer bound:
/// debug build, shared CI machine and scheduler noise.
const WAIT_MARGIN_MS: u64 = 250;

/// A166 §5 writer versus writer, asserted: while a thread plan with thousands of memberships
/// is re-applied in a loop, each capture transaction waits at most one bounded background
/// write (`BACKGROUND_WRITE_HOLD_MS` + [`WAIT_MARGIN_MS`]). p50/p99/max are printed.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn capture_waits_at_most_one_bounded_background_write() {
    let sessions = 5_000;
    let per = 10;
    let dir = tempfile::tempdir().unwrap();
    let store = SqliteStore::open_path(&dir.path().join("w.db")).unwrap();
    seed_sessions(&store, sessions);
    store
        .graph_apply_thread_plan(&plan(sessions / per, per, 0))
        .await
        .unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let bg = {
        let store = store.clone();
        let stop = stop.clone();
        tokio::spawn(async move {
            let mut revision = 1;
            while !stop.load(Ordering::Relaxed) {
                store
                    .graph_apply_thread_plan(&plan(sessions / per, per, revision))
                    .await
                    .unwrap();
                revision += 1;
            }
            revision
        })
    };
    let mut waits = Vec::new();
    for i in 0..60 {
        let t = Instant::now();
        store
            .insert_captured_frame(new_frame(i), ocr(), filter_ctx(), Some(embed_job()))
            .await
            .unwrap();
        waits.push(t.elapsed());
        tokio::time::sleep(Duration::from_millis(3)).await;
    }
    stop.store(true, Ordering::Relaxed);
    let applied = bg.await.unwrap();
    assert!(
        applied > 2,
        "the background plan ran during the measurement"
    );
    let max = summary(
        &format!("capture wait behind a {sessions}-membership plan ({applied} applies)"),
        waits,
    );
    assert!(
        max <= Duration::from_millis(BACKGROUND_WRITE_HOLD_MS + WAIT_MARGIN_MS),
        "capture waited {max:?}"
    );
}

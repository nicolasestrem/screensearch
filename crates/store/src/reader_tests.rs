//! The read-only reader connection (`03 §4` Connections, A166, `06` #166).

use std::sync::mpsc;
use std::time::Duration;

use traits::{JobKind, NewFrame, NewJob, SearchQuery};

use crate::SqliteStore;

const BOUND: Duration = Duration::from_secs(3);

fn new_frame(captured_at: i64) -> NewFrame {
    NewFrame {
        captured_at,
        monitor_index: 0,
        width: 1,
        height: 1,
        image_path: format!("frames/day-0/{captured_at}-0.webp"),
        content_hash: format!("h{captured_at}"),
        app_hint: None,
        window_title: None,
        browser_url: None,
        capture_trigger: None,
    }
}

fn job(kind: JobKind) -> NewJob {
    NewJob {
        kind,
        frame_id: None,
        priority: 0,
        max_attempts: 3,
        not_before: 0,
    }
}

/// Holds the writer connection inside an open `BEGIN IMMEDIATE` transaction with one
/// uncommitted job until `release` is sent, like a long background write would.
fn hold_writer(store: &SqliteStore) -> (mpsc::Sender<()>, std::thread::JoinHandle<()>) {
    let conn = store.conn.clone();
    let (held_tx, held_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel::<()>();
    let handle = std::thread::spawn(move || {
        let guard = conn.lock().unwrap();
        guard.execute_batch("BEGIN IMMEDIATE").unwrap();
        guard
            .execute(
                "INSERT INTO jobs(kind, state, priority, attempts, max_attempts, not_before, created_at, updated_at)
                 VALUES('embed_text', 'pending', 0, 0, 3, 0, 0, 0)",
                [],
            )
            .unwrap();
        held_tx.send(()).unwrap();
        let _ = release_rx.recv();
        guard.execute_batch("ROLLBACK").unwrap();
    });
    held_rx.recv().unwrap();
    (release_tx, handle)
}

/// With the writer mutex and a write transaction held, the routed reads still complete (WAL
/// snapshot on the reader), and they see committed state only.
#[tokio::test]
async fn reader_completes_while_a_writer_transaction_is_held() {
    let dir = tempfile::tempdir().unwrap();
    let store = SqliteStore::open_path(&dir.path().join("t.db")).unwrap();
    store.insert_frame(new_frame(1_000)).await.unwrap();
    store.enqueue_job(job(JobKind::EmbedText)).await.unwrap();

    let (release, handle) = hold_writer(&store);
    let stats = tokio::time::timeout(BOUND, store.job_stats())
        .await
        .expect("job_stats waited for the writer")
        .unwrap();
    assert_eq!(stats.pending, 1, "the uncommitted job is not visible");
    tokio::time::timeout(BOUND, store.health_store_read())
        .await
        .expect("health_store_read waited for the writer")
        .unwrap();
    let buckets = tokio::time::timeout(BOUND, store.timeline_buckets(0, 10_000, 1))
        .await
        .expect("timeline waited for the writer")
        .unwrap();
    assert_eq!(buckets.len(), 1);
    tokio::time::timeout(
        BOUND,
        store.hybrid_search(&SearchQuery {
            text: "anything".to_string(),
            limit: 5,
            time_range: None,
            include_chrome: false,
        }),
    )
    .await
    .expect("search waited for the writer")
    .unwrap();
    release.send(()).unwrap();
    handle.join().unwrap();
}

/// The other direction: a held reader (open read transaction) never blocks a write.
#[tokio::test]
async fn writer_completes_while_a_reader_transaction_is_held() {
    let dir = tempfile::tempdir().unwrap();
    let store = SqliteStore::open_path(&dir.path().join("t.db")).unwrap();
    store.insert_frame(new_frame(1_000)).await.unwrap();
    let reader = store.reader.clone().expect("a file store has a reader");
    let (held_tx, held_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel::<()>();
    let handle = std::thread::spawn(move || {
        let guard = reader.lock().unwrap();
        guard.execute_batch("BEGIN").unwrap();
        let n: i64 = guard
            .query_row("SELECT COUNT(*) FROM frames", [], |r| r.get(0))
            .unwrap();
        held_tx.send(n).unwrap();
        let _ = release_rx.recv();
        guard.execute_batch("COMMIT").unwrap();
    });
    assert_eq!(held_rx.recv().unwrap(), 1);
    tokio::time::timeout(BOUND, store.insert_frame(new_frame(2_000)))
        .await
        .expect("the write waited for the reader")
        .unwrap();
    release_tx.send(()).unwrap();
    handle.join().unwrap();
}

/// The reader cannot write: `query_only` turns any write into an error.
#[tokio::test]
async fn query_only_rejects_writes() {
    let dir = tempfile::tempdir().unwrap();
    let store = SqliteStore::open_path(&dir.path().join("t.db")).unwrap();
    let err = store
        .with_reader(|conn| {
            conn.execute(
                "INSERT INTO settings(key, value) VALUES('reader.probe', '1')",
                [],
            )?;
            Ok(())
        })
        .await
        .unwrap_err();
    assert!(
        err.to_string().to_lowercase().contains("readonly")
            || err.to_string().to_lowercase().contains("read-only")
            || err.to_string().to_lowercase().contains("read only"),
        "unexpected error: {err}"
    );
    assert!(store.get_setting("reader.probe").await.unwrap().is_none());
}

/// The reader has sqlite-vec registered (the auto-extension), so the KNN arm can run on it.
#[tokio::test]
async fn reader_has_sqlite_vec_registered() {
    let dir = tempfile::tempdir().unwrap();
    let store = SqliteStore::open_path(&dir.path().join("t.db")).unwrap();
    assert!(store.reader.is_some());
    let version: String = store
        .with_reader(|c| Ok(c.query_row("SELECT vec_version()", [], |r| r.get(0))?))
        .await
        .unwrap();
    assert!(!version.is_empty());
}

/// An in-memory store has no second connection: its reads go to its one connection and see
/// its own writes.
#[tokio::test]
async fn in_memory_store_reads_its_own_writes() {
    let store = SqliteStore::open_in_memory().unwrap();
    assert!(store.reader.is_none());
    store.enqueue_job(job(JobKind::EmbedText)).await.unwrap();
    assert_eq!(store.job_stats().await.unwrap().pending, 1);
}

/// A write committed on the writer is visible to the very next routed read.
#[tokio::test]
async fn a_committed_write_is_visible_to_the_next_routed_read() {
    let dir = tempfile::tempdir().unwrap();
    let store = SqliteStore::open_path(&dir.path().join("t.db")).unwrap();
    for n in 1..=3 {
        store.enqueue_job(job(JobKind::EmbedText)).await.unwrap();
        assert_eq!(store.job_stats().await.unwrap().pending, n);
    }
}

/// Every routed read ends its transaction inside its closure: afterwards the reader is back
/// in autocommit, so no snapshot is pinned across an `.await` (a pinned snapshot would stall
/// WAL checkpoints).
#[tokio::test]
async fn no_read_transaction_is_held_across_an_await() {
    let dir = tempfile::tempdir().unwrap();
    let store = SqliteStore::open_path(&dir.path().join("t.db")).unwrap();
    store.insert_frame(new_frame(1_000)).await.unwrap();
    let reader = store.reader.clone().unwrap();
    let autocommit = || reader.lock().unwrap().is_autocommit();
    store.job_stats().await.unwrap();
    assert!(autocommit());
    store.health_store_read().await.unwrap();
    assert!(autocommit());
    store.timeline_buckets(0, 10_000, 2).await.unwrap();
    assert!(autocommit());
    let page = store
        .frame_page(traits::FramePageRequest {
            window: traits::EvidenceWindow {
                from: 0,
                to: 10_000,
            },
            filters: traits::FrameFilters::default(),
            limit: 10,
            continuation: None,
        })
        .await
        .unwrap();
    assert_eq!(page.items.len(), 1);
    assert!(autocommit(), "frame_page's DEFERRED transaction ended");
}

/// Reads that belong to a write flow stay on the writer (settings read-modify-write, the
/// retention candidates the sweep then degrades, the scheduler's pending count): with the
/// writer held they wait, and they complete once it is released.
#[tokio::test]
async fn read_your_write_paths_use_the_writer() {
    let dir = tempfile::tempdir().unwrap();
    let store = SqliteStore::open_path(&dir.path().join("t.db")).unwrap();
    let (release, handle) = hold_writer(&store);
    let s = store.clone();
    let reads = tokio::spawn(async move {
        s.get_setting("any").await.unwrap();
        s.frames_with_image_older_than(i64::MAX, 10).await.unwrap();
        s.pending_jobs_of_kind(JobKind::EmbedText).await.unwrap()
    });
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(!reads.is_finished(), "a write-flow read went to the reader");
    release.send(()).unwrap();
    handle.join().unwrap();
    let pending = tokio::time::timeout(BOUND, reads).await.unwrap().unwrap();
    assert_eq!(pending, 0, "the held insert was rolled back");
}

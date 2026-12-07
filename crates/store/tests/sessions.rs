use store::SqliteStore;
use traits::{
    NewFrame, NewSession, NewSessionArtifact, OcrResult, SessionArtifactKind, SessionArtifactRole,
    SessionFilter, SessionHost, SessionKind,
};

fn frame(at: i64, app: &str, title: &str) -> NewFrame {
    NewFrame {
        captured_at: at,
        monitor_index: 0,
        width: 1920,
        height: 1080,
        image_path: format!("frames/{at}.webp"),
        content_hash: format!("hash-{at}"),
        app_hint: Some(app.to_string()),
        window_title: Some(title.to_string()),
        browser_url: None,
        capture_trigger: None,
    }
}

fn session(started_at: i64, ended_at: Option<i64>, key: &str) -> NewSession {
    NewSession {
        started_at,
        ended_at,
        kind: SessionKind::Ai,
        tool: Some("claude-code".to_string()),
        host: Some(SessionHost::Terminal),
        context_key: key.to_string(),
        confidence: 0.9,
        frozen: false,
    }
}

async fn seed_frame(store: &SqliteStore, at: i64, text: &str) -> i64 {
    let id = store
        .insert_frame(frame(at, "WindowsTerminal", "claude - repo"))
        .await
        .unwrap();
    store
        .insert_ocr(
            id,
            OcrResult {
                text: text.to_string(),
                mean_confidence: 0.8,
                engine: "test".to_string(),
                spans: Vec::new(),
            },
        )
        .await
        .unwrap();
    id
}

#[tokio::test]
async fn session_crud_is_unfrozen_only_and_ids_stay_stable() {
    let store = SqliteStore::open_in_memory().unwrap();
    let id = store
        .insert_session(session(100, Some(200), "ai:claude-code"))
        .await
        .unwrap();
    let mut changed = session(90, Some(250), "ai:claude-code");
    changed.confidence = 0.8;
    assert!(store
        .update_unfrozen_session(id, changed.clone())
        .await
        .unwrap());
    assert_eq!(store.get_session(id).await.unwrap().unwrap().started_at, 90);

    assert_eq!(store.freeze_sessions(300).await.unwrap(), 1);
    assert!(store.get_session(id).await.unwrap().unwrap().frozen);
    changed.started_at = 1;
    assert!(!store.update_unfrozen_session(id, changed).await.unwrap());
    assert!(!store.delete_unfrozen_session(id).await.unwrap());
    assert_eq!(store.get_session(id).await.unwrap().unwrap().started_at, 90);
}

#[tokio::test]
async fn frozen_session_frames_cannot_be_cleared_or_reassigned() {
    let store = SqliteStore::open_in_memory().unwrap();
    let frame_id = seed_frame(&store, 100, "content").await;
    let session_id = store
        .insert_session(session(100, Some(200), "ai:claude-code"))
        .await
        .unwrap();
    assert_eq!(
        store
            .assign_frames_session(&[frame_id], Some(session_id))
            .await
            .unwrap(),
        1
    );
    store.freeze_sessions(300).await.unwrap();
    assert_eq!(
        store
            .assign_frames_session(&[frame_id], None)
            .await
            .unwrap(),
        0
    );
    assert_eq!(
        store.session_frames_meta(session_id).await.unwrap().len(),
        1
    );
}

#[tokio::test]
async fn deleting_unfrozen_sessions_preserves_frames_text_and_marks() {
    let store = SqliteStore::open_in_memory().unwrap();
    let frame_id = seed_frame(&store, 100, "durable filtered content").await;
    let mark_id = store.insert_mark(frame_id, 150, None).await.unwrap();
    let session_id = store
        .insert_session(session(100, Some(200), "ai:claude-code"))
        .await
        .unwrap();
    store
        .assign_frames_session(&[frame_id], Some(session_id))
        .await
        .unwrap();
    store
        .insert_session_artifacts(
            session_id,
            &[NewSessionArtifact {
                kind: SessionArtifactKind::Exchange,
                role: Some(SessionArtifactRole::User),
                frame_id: Some(frame_id),
                content: "do the work".to_string(),
            }],
        )
        .await
        .unwrap();

    assert!(store.delete_unfrozen_session(session_id).await.unwrap());
    assert!(store.get_frame(frame_id).await.unwrap().is_some());
    assert_eq!(store.list_marks().await.unwrap()[0].mark_id, mark_id);
    assert_eq!(
        store.content_texts_for_frames(&[frame_id]).await.unwrap()[0].content_text,
        "durable filtered content"
    );
    assert!(store
        .list_session_artifacts(session_id)
        .await
        .unwrap()
        .is_empty());
}

#[tokio::test]
async fn session_queries_use_half_open_overlap_and_request_time_for_open_rows() {
    let store = SqliteStore::open_in_memory().unwrap();
    let closed = store
        .insert_session(session(100, Some(300), "ai:claude-code"))
        .await
        .unwrap();
    let open = store
        .insert_session(session(400, None, "ai:claude-code"))
        .await
        .unwrap();

    let got = store
        .sessions_in_range(SessionFilter {
            from_ms: Some(250),
            to_ms: Some(450),
            now_ms: 500,
            ..SessionFilter::default()
        })
        .await
        .unwrap();
    let ids: Vec<i64> = got.iter().map(|session| session.id).collect();
    assert_eq!(ids, vec![open, closed]);

    let touching = store
        .sessions_in_range(SessionFilter {
            from_ms: Some(300),
            to_ms: Some(400),
            now_ms: 500,
            ..SessionFilter::default()
        })
        .await
        .unwrap();
    assert!(touching.is_empty(), "half-open boundaries do not overlap");
}

#[tokio::test]
async fn frame_metadata_and_content_reads_are_chronological() {
    let store = SqliteStore::open_in_memory().unwrap();
    let later = seed_frame(&store, 200, "later").await;
    let earlier = seed_frame(&store, 100, "earlier").await;
    let frames = store.frames_meta_in_range(50, 250).await.unwrap();
    assert_eq!(
        frames.iter().map(|frame| frame.id).collect::<Vec<_>>(),
        vec![earlier, later]
    );
    let contents = store
        .content_texts_for_frames(&[later, earlier])
        .await
        .unwrap();
    assert_eq!(
        contents
            .iter()
            .map(|content| content.content_text.as_str())
            .collect::<Vec<_>>(),
        vec!["earlier", "later"]
    );
}

#[tokio::test]
async fn session_usable_content_matches_rust_trim_unicode_whitespace() {
    let store = SqliteStore::open_in_memory().unwrap();
    let rust_whitespace: String = (0..=char::MAX as u32)
        .filter_map(char::from_u32)
        .filter(|character| character.is_whitespace())
        .collect();

    let whitespace_frame = seed_frame(&store, 100, &rust_whitespace).await;
    let whitespace_session = store
        .insert_session(session(100, Some(200), "ai:whitespace"))
        .await
        .unwrap();
    store
        .assign_frames_session(&[whitespace_frame], Some(whitespace_session))
        .await
        .unwrap();
    assert!(!store
        .session_has_usable_content(whitespace_session)
        .await
        .unwrap());

    let padded_frame = seed_frame(
        &store,
        300,
        &format!("{rust_whitespace}usable{rust_whitespace}"),
    )
    .await;
    let padded_session = store
        .insert_session(session(300, Some(400), "ai:padded"))
        .await
        .unwrap();
    store
        .assign_frames_session(&[padded_frame], Some(padded_session))
        .await
        .unwrap();
    assert!(store
        .session_has_usable_content(padded_session)
        .await
        .unwrap());

    let zero_width_frame = seed_frame(&store, 500, "\u{200b}").await;
    let zero_width_session = store
        .insert_session(session(500, Some(600), "ai:zero-width"))
        .await
        .unwrap();
    store
        .assign_frames_session(&[zero_width_frame], Some(zero_width_session))
        .await
        .unwrap();
    assert!(
        store
            .session_has_usable_content(zero_width_session)
            .await
            .unwrap(),
        "zero-width space is not Rust whitespace and remains usable content"
    );
}

#[tokio::test]
async fn artifact_checks_and_delete_by_kind_are_enforced() {
    let store = SqliteStore::open_in_memory().unwrap();
    let frame_id = seed_frame(&store, 100, "content").await;
    let session_id = store
        .insert_session(session(100, Some(200), "ai:claude-code"))
        .await
        .unwrap();
    let invalid = store
        .insert_session_artifacts(
            session_id,
            &[NewSessionArtifact {
                kind: SessionArtifactKind::Exchange,
                role: None,
                frame_id: Some(frame_id),
                content: "roleless".to_string(),
            }],
        )
        .await;
    assert!(invalid.is_err(), "schema requires an exchange role");

    let ids = store
        .insert_session_artifacts(
            session_id,
            &[NewSessionArtifact {
                kind: SessionArtifactKind::Exchange,
                role: Some(SessionArtifactRole::Agent),
                frame_id: Some(frame_id),
                content: "answer".to_string(),
            }],
        )
        .await
        .unwrap();
    assert_eq!(ids.len(), 1);
    assert_eq!(
        store
            .list_session_artifacts(session_id)
            .await
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        store
            .delete_session_artifacts_by_kind(session_id, SessionArtifactKind::Exchange)
            .await
            .unwrap(),
        1
    );
}

#[tokio::test]
async fn title_summary_cache_updates_the_row_without_touching_boundaries() {
    let store = SqliteStore::open_in_memory().unwrap();
    let session_id = store
        .insert_session(session(100, Some(200), "ai:claude-code"))
        .await
        .unwrap();
    assert!(store
        .set_session_title_summary(
            session_id,
            "Fix scheduler",
            "Changed the loop.",
            "model.gguf"
        )
        .await
        .unwrap());
    let got = store.get_session(session_id).await.unwrap().unwrap();
    assert_eq!(got.title.as_deref(), Some("Fix scheduler"));
    assert_eq!(got.summary.as_deref(), Some("Changed the loop."));
    assert_eq!(got.summary_model.as_deref(), Some("model.gguf"));
    assert_eq!((got.started_at, got.ended_at), (100, Some(200)));
}

#[tokio::test]
async fn session_frame_sample_reports_total_and_even_chronological_endpoints_without_leakage() {
    let store = SqliteStore::open_in_memory().unwrap();
    let wanted = store
        .insert_session(session(0, Some(10_000), "ai:claude-code"))
        .await
        .unwrap();
    let other = store
        .insert_session(session(0, Some(10_000), "ai:other"))
        .await
        .unwrap();

    let mut wanted_ids = Vec::new();
    let mut other_ids = Vec::new();
    for index in 0..30_i64 {
        wanted_ids.push(seed_frame(&store, index * 100, "wanted").await);
        other_ids.push(seed_frame(&store, index * 100 + 50, "other").await);
    }
    store
        .assign_frames_session(&wanted_ids, Some(wanted))
        .await
        .unwrap();
    store
        .assign_frames_session(&other_ids, Some(other))
        .await
        .unwrap();

    let sample = store.session_frame_sample(wanted, 24).await.unwrap();
    assert_eq!(sample.total_count, 30);
    assert_eq!(sample.frames.len(), 24);
    assert_eq!(
        sample.frames.first().map(|frame| frame.frame_id),
        wanted_ids.first().copied()
    );
    assert_eq!(
        sample.frames.last().map(|frame| frame.frame_id),
        wanted_ids.last().copied()
    );
    assert!(sample
        .frames
        .windows(2)
        .all(|pair| pair[0].captured_at < pair[1].captured_at));
    assert!(sample
        .frames
        .iter()
        .all(|frame| wanted_ids.contains(&frame.frame_id)));
    let expected_ids: Vec<i64> = (0..24)
        .map(|index| wanted_ids[index * (wanted_ids.len() - 1) / 23])
        .collect();
    assert_eq!(
        sample
            .frames
            .iter()
            .map(|frame| frame.frame_id)
            .collect::<Vec<_>>(),
        expected_ids,
        "sample is evenly rank-spaced across the complete session"
    );

    let oversized_request = store.session_frame_sample(wanted, 100).await.unwrap();
    assert_eq!(oversized_request.total_count, 30);
    assert_eq!(
        oversized_request.frames.len(),
        24,
        "store enforces the drill-in ceiling even when a caller asks for more"
    );
    assert_eq!(
        oversized_request.frames.first().map(|frame| frame.frame_id),
        wanted_ids.first().copied()
    );
    assert_eq!(
        oversized_request.frames.last().map(|frame| frame.frame_id),
        wanted_ids.last().copied()
    );
}

#[tokio::test]
async fn session_reference_for_frame_omits_deleted_session() {
    let store = SqliteStore::open_in_memory().unwrap();
    let frame_id = seed_frame(&store, 100, "content").await;
    let session_id = store
        .insert_session(session(100, Some(200), "ai:claude-code"))
        .await
        .unwrap();
    store
        .assign_frames_session(&[frame_id], Some(session_id))
        .await
        .unwrap();

    let joined = store
        .session_reference_for_frame(frame_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(joined.id, session_id);
    assert_eq!(joined.tool.as_deref(), Some("claude-code"));

    assert!(store.delete_unfrozen_session(session_id).await.unwrap());
    assert!(store.get_frame(frame_id).await.unwrap().is_some());
    assert!(store
        .session_reference_for_frame(frame_id)
        .await
        .unwrap()
        .is_none());
}

/// `06` #162: the background summary producer reads frozen sessions still missing a title,
/// summary or model provenance, newest `ended_at` first. Unfrozen and fully cached sessions are
/// never candidates.
#[tokio::test]
async fn summary_candidates_are_frozen_uncached_sessions_newest_first() {
    use traits::Store;
    let temp = tempfile::tempdir().expect("tempdir");
    let db_path = temp.path().join("summary-candidates.sqlite");
    let store = SqliteStore::open_path(&db_path).expect("open store");
    let frozen = |started_at: i64, ended_at: i64, key: &str| NewSession {
        frozen: true,
        ..session(started_at, Some(ended_at), key)
    };
    let older = store
        .insert_session(frozen(1_000, 2_000, "ai:a"))
        .await
        .unwrap();
    let newest = store
        .insert_session(frozen(5_000, 9_000, "ai:b"))
        .await
        .unwrap();
    let middle = store
        .insert_session(frozen(3_000, 4_000, "ai:c"))
        .await
        .unwrap();
    let cached = store
        .insert_session(frozen(6_000, 8_000, "ai:d"))
        .await
        .unwrap();
    let partial = store
        .insert_session(frozen(7_000, 7_500, "ai:e"))
        .await
        .unwrap();
    let open = store
        .insert_session(session(10_000, Some(11_000), "ai:f"))
        .await
        .unwrap();
    assert!(store
        .set_session_title_summary(cached, "Title", "A summary that is long enough.", "m")
        .await
        .unwrap());
    // A title without provenance is still incomplete, so it stays a candidate.
    assert!(store
        .set_session_title_summary(partial, "Title", "A summary that is long enough.", "m")
        .await
        .unwrap());
    rusqlite::Connection::open(&db_path)
        .expect("second connection")
        .execute(
            "UPDATE sessions SET summary_model = NULL WHERE id = ?1",
            [partial],
        )
        .expect("drop the provenance");

    let all = Store::session_summary_candidates(&store, 10).await.unwrap();
    assert_eq!(all, vec![newest, partial, middle, older]);
    assert!(
        !all.contains(&open),
        "an unfrozen session is summarized only on request"
    );
    assert!(!all.contains(&cached));
    assert_eq!(
        Store::session_summary_candidates(&store, 2).await.unwrap(),
        vec![newest, partial],
        "bounded by the limit"
    );
}

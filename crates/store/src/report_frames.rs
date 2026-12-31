//! Frame rows for report selection and the computed section (`03 §8b`): labels, text length
//! and which window a frame shows, never the text.

use rusqlite::{params, params_from_iter, Row, Transaction, TransactionBehavior};
use traits::{FrameFocus, ReportFrame, Result};

use crate::SqliteStore;

/// Ids bound into one `IN (…)` predicate. SQLite's bound-parameter ceiling is per statement,
/// so a longer list is read in batches rather than refused.
const ID_CHUNK: usize = 500;

/// The row both reads share, in the column order of [`row_to_report_frame`]. The focus rule
/// lives here so SQLite can stop at the first `Here` span. `role` is not indexed, so a frame
/// with only `unknown` spans has all of them read. A frame with no `frame_text` row falls
/// through to its spans, because `NULL = 'uia'` is not true.
const REPORT_FRAME_SELECT: &str =
    "SELECT f.id, f.captured_at, f.monitor_index, f.app_hint, f.window_title,
            CASE
              WHEN ft.primary_source = 'uia' THEN 'here'
              WHEN EXISTS(SELECT 1 FROM text_spans ts WHERE ts.frame_id = f.id
                          AND ts.role IN ('content','background','system')) THEN 'here'
              WHEN EXISTS(SELECT 1 FROM text_spans ts WHERE ts.frame_id = f.id
                          AND ts.role = 'unknown') THEN 'elsewhere'
              ELSE 'undetermined'
            END,
            ft.content_text
     FROM frames f
     LEFT JOIN frame_text ft ON ft.frame_id = f.id";

fn range_sql() -> String {
    format!(
        "{REPORT_FRAME_SELECT}
         WHERE f.captured_at >= ?1 AND f.captured_at < ?2
         ORDER BY f.captured_at, f.id"
    )
}

fn ids_sql(count: usize) -> String {
    let placeholders = vec!["?"; count].join(",");
    format!("{REPORT_FRAME_SELECT} WHERE f.id IN ({placeholders})")
}

/// The text is measured in SQLite's own buffer and never copied out. Rust does the trimming
/// because SQLite's `trim()` removes only spaces and its `length()` counts characters.
fn row_to_report_frame(r: &Row<'_>) -> rusqlite::Result<ReportFrame> {
    let focus = match r.get_ref(5)?.as_str()? {
        "here" => FrameFocus::Here,
        "elsewhere" => FrameFocus::Elsewhere,
        _ => FrameFocus::Undetermined,
    };
    let text_len = r
        .get_ref(6)?
        .as_str_or_null()?
        .map_or(0, |text| text.trim().len());
    Ok(ReportFrame {
        frame_id: r.get(0)?,
        captured_at: r.get(1)?,
        monitor_index: r.get(2)?,
        app_hint: r.get(3)?,
        window_title: r.get(4)?,
        text_len: u32::try_from(text_len).unwrap_or(u32::MAX),
        focus,
    })
}

impl SqliteStore {
    /// Every frame captured in the half-open window `[start, end)`, oldest first, ties by id
    /// (`03 §8b`). An empty/invalid window (`end <= start`) yields no rows.
    pub async fn report_frames_in_range(&self, start: i64, end: i64) -> Result<Vec<ReportFrame>> {
        if end <= start {
            return Ok(Vec::new());
        }
        self.with_reader(move |conn| {
            let mut stmt = conn.prepare(&range_sql())?;
            let rows = stmt
                .query_map(params![start, end], row_to_report_frame)?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(rows)
        })
        .await
    }

    /// The rows of [`Self::report_frames_in_range`] for the given ids, oldest first, ties by
    /// id. A repeated id gives one row; an id with no stored frame gives none.
    pub async fn report_frames_by_ids(&self, frame_ids: &[i64]) -> Result<Vec<ReportFrame>> {
        if frame_ids.is_empty() {
            return Ok(Vec::new());
        }
        let mut ids = frame_ids.to_vec();
        ids.sort_unstable();
        ids.dedup();
        self.with_reader(move |conn| {
            // One read transaction, so every batch sees the same stored state.
            let tx = Transaction::new_unchecked(conn, TransactionBehavior::Deferred)?;
            let mut frames = Vec::with_capacity(ids.len());
            for chunk in ids.chunks(ID_CHUNK) {
                let mut stmt = tx.prepare(&ids_sql(chunk.len()))?;
                let rows = stmt.query_map(params_from_iter(chunk), row_to_report_frame)?;
                for row in rows {
                    frames.push(row?);
                }
            }
            tx.commit()?;
            // Id batches are not time batches: order the whole set.
            frames.sort_unstable_by_key(|f| (f.captured_at, f.frame_id));
            Ok(frames)
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use traits::{
        NewFrame, OcrResult, ReportFrame, Store, TextFilterContext, TextRole, TextSource, TextSpan,
    };

    use super::*;

    fn frame(captured_at: i64, monitor_index: u32) -> NewFrame {
        NewFrame {
            captured_at,
            monitor_index,
            width: 1920,
            height: 1080,
            image_path: format!("frames/{captured_at}-{monitor_index}.webp"),
            content_hash: format!("h{captured_at}-{monitor_index}"),
            app_hint: Some("editor.exe".to_string()),
            window_title: Some("notes".to_string()),
            browser_url: None,
            capture_trigger: None,
        }
    }

    /// One word on its own line at `(x, y)`. The filtered writer replaces `role`; the plain
    /// writer stores it as given.
    fn span(text: &str, line_index: u32, (x, y): (f32, f32), role: TextRole) -> TextSpan {
        TextSpan {
            text: text.to_string(),
            normalized_text: traits::normalize_text(text),
            source: TextSource::Ocr,
            role,
            x,
            y,
            w: 0.05,
            h: 0.02,
            line_index,
            is_searchable: true,
            suppress_reason: None,
        }
    }

    fn ocr(engine: &str, text: &str, spans: Vec<TextSpan>) -> OcrResult {
        OcrResult {
            text: text.to_string(),
            mean_confidence: -1.0,
            engine: engine.to_string(),
            spans,
        }
    }

    fn ctx(target_rect: Option<[f32; 4]>) -> TextFilterContext {
        TextFilterContext {
            target_rect,
            chrome_suppress_min_seen: 4,
            chrome_protect_min_chars: 48,
            chrome_region_buckets: 8,
        }
    }

    /// The stored span roles of a frame, so a focus test proves which roles it covers.
    async fn roles(store: &SqliteStore, frame_id: i64) -> Vec<String> {
        store
            .with_conn(move |conn| {
                let mut stmt =
                    conn.prepare("SELECT role FROM text_spans WHERE frame_id = ?1 ORDER BY role")?;
                let roles = stmt
                    .query_map(params![frame_id], |r| r.get(0))?
                    .collect::<rusqlite::Result<Vec<String>>>()?;
                Ok(roles)
            })
            .await
            .unwrap()
    }

    /// Reads through the trait: an inherent method alone would leave callers on the trait's
    /// empty default.
    async fn in_range(store: &dyn Store, start: i64, end: i64) -> Vec<ReportFrame> {
        store.report_frames_in_range(start, end).await.unwrap()
    }

    async fn only(store: &SqliteStore, frame_id: i64) -> ReportFrame {
        let rows = (store as &dyn Store)
            .report_frames_by_ids(&[frame_id])
            .await
            .unwrap();
        assert_eq!(rows.len(), 1);
        rows.into_iter().next().unwrap()
    }

    /// The roles the attention filter writes decide the focus: each one that needs a known
    /// window rect means the frame shows the focused window.
    #[tokio::test]
    async fn focus_follows_the_roles_of_the_filtered_writer() {
        let store = SqliteStore::open_in_memory().unwrap();
        let window = Some([0.0, 0.0, 0.5, 0.5]);
        let cases = [
            ("content", window, (0.2, 0.2), FrameFocus::Here),
            ("background", window, (0.8, 0.7), FrameFocus::Here),
            ("system", window, (0.8, 0.96), FrameFocus::Here),
            ("unknown", None, (0.2, 0.2), FrameFocus::Elsewhere),
        ];
        for (i, (role, rect, at, focus)) in cases.into_iter().enumerate() {
            let id = store.insert_frame(frame(i as i64, 0)).await.unwrap();
            let words = vec![span("word", 0, at, TextRole::Unknown)];
            store
                .insert_ocr_filtered(id, ocr("winrt", "word", words), ctx(rect))
                .await
                .unwrap();
            assert_eq!(roles(&store, id).await, [role]);
            assert_eq!(only(&store, id).await.focus, focus, "{role}");
        }
    }

    /// UI Automation reads the focused window itself, so it outranks unplaced spans and needs
    /// no spans at all.
    #[tokio::test]
    async fn uia_text_is_here_with_unknown_spans_or_none() {
        let store = SqliteStore::open_in_memory().unwrap();
        for spans in [
            vec![span("word", 0, (0.2, 0.2), TextRole::Unknown)],
            Vec::new(),
        ] {
            let id = store.insert_frame(frame(0, 0)).await.unwrap();
            let expected = vec!["unknown"; spans.len()];
            store
                .insert_ocr_filtered(id, ocr("uia", "word", spans), ctx(None))
                .await
                .unwrap();
            assert_eq!(roles(&store, id).await, expected);
            assert_eq!(only(&store, id).await.focus, FrameFocus::Here);
        }
    }

    /// The filter never mixes `content` and `unknown`, so the plain writer stores this frame.
    #[tokio::test]
    async fn one_content_span_outranks_unknown_spans() {
        let store = SqliteStore::open_in_memory().unwrap();
        let id = store.insert_frame(frame(0, 0)).await.unwrap();
        let spans = vec![
            span("first", 0, (0.2, 0.2), TextRole::Unknown),
            span("second", 1, (0.2, 0.3), TextRole::Content),
        ];
        store
            .insert_ocr(id, ocr("winrt", "first second", spans))
            .await
            .unwrap();
        assert_eq!(roles(&store, id).await, ["content", "unknown"]);
        assert_eq!(only(&store, id).await.focus, FrameFocus::Here);
    }

    /// Nothing places the frame: no text row, text without spans, or only `chrome` spans.
    #[tokio::test]
    async fn focus_is_undetermined_without_a_deciding_span() {
        let store = SqliteStore::open_in_memory().unwrap();
        let bare = store.insert_frame(frame(0, 0)).await.unwrap();
        let spanless = store.insert_frame(frame(1, 0)).await.unwrap();
        store
            .insert_ocr(spanless, ocr("winrt", "word", Vec::new()))
            .await
            .unwrap();
        let chrome = store.insert_frame(frame(2, 0)).await.unwrap();
        // A line that repeats the window title is stored as chrome.
        let title = vec![span("notes", 0, (0.2, 0.2), TextRole::Unknown)];
        store
            .insert_ocr_filtered(
                chrome,
                ocr("winrt", "notes", title),
                ctx(Some([0.0, 0.0, 0.5, 0.5])),
            )
            .await
            .unwrap();
        assert_eq!(roles(&store, chrome).await, ["chrome"]);
        for id in [bare, spanless, chrome] {
            assert_eq!(only(&store, id).await.focus, FrameFocus::Undetermined);
        }
        assert_eq!(only(&store, bare).await.text_len, 0);
    }

    /// Bytes, not characters, after the trim Rust callers apply (more than plain spaces).
    #[tokio::test]
    async fn text_len_is_the_trimmed_length_in_bytes() {
        let store = SqliteStore::open_in_memory().unwrap();
        for (text, bytes) in [
            ("", 0),
            (" \t\r\n\u{a0}\u{3000}", 0),
            ("plain", 5),
            ("\n\u{a0} caf\u{e9} \u{65e5}\u{672c} \t", 12),
        ] {
            let id = store.insert_frame(frame(0, 0)).await.unwrap();
            store
                .insert_ocr(id, ocr("winrt", text, Vec::new()))
                .await
                .unwrap();
            assert_eq!(text.trim().len(), bytes);
            assert_eq!(only(&store, id).await.text_len as usize, bytes, "{text:?}");
        }
    }

    /// Half-open bounds, time order whatever the insertion order, and both monitors of one
    /// capture cycle. A file store, so the rows come from the reader connection.
    #[tokio::test]
    async fn range_is_half_open_and_ordered_by_time_then_id() {
        let dir = tempfile::tempdir().unwrap();
        let store = SqliteStore::open_path(&dir.path().join("t.db")).unwrap();
        let mut ids = Vec::new();
        for (at, monitor) in [(300, 0), (200, 1), (200, 0), (100, 0), (99, 0)] {
            ids.push(store.insert_frame(frame(at, monitor)).await.unwrap());
        }
        let got: Vec<_> = in_range(&store, 100, 300)
            .await
            .into_iter()
            .map(|f| (f.frame_id, f.captured_at, f.monitor_index))
            .collect();
        assert_eq!(got, [(ids[3], 100, 0), (ids[1], 200, 1), (ids[2], 200, 0)]);

        let first = only(&store, ids[3]).await;
        assert_eq!(first.app_hint.as_deref(), Some("editor.exe"));
        assert_eq!(first.window_title.as_deref(), Some("notes"));
    }

    #[tokio::test]
    async fn empty_and_invalid_windows_have_no_rows() {
        let store = SqliteStore::open_in_memory().unwrap();
        store.insert_frame(frame(100, 0)).await.unwrap();
        for (start, end) in [(100, 100), (200, 50), (101, 200), (i64::MAX, i64::MIN)] {
            assert!(in_range(&store, start, end).await.is_empty());
        }
        assert_eq!(in_range(&store, i64::MIN, i64::MAX).await.len(), 1);
    }

    /// More ids than one batch holds, shuffled, repeated and partly missing, equal the range
    /// read. Time runs against id order, so batches joined in id order would be wrong.
    #[tokio::test]
    async fn by_ids_orders_the_whole_set_across_batches() {
        const COUNT: i64 = 1_201;
        let dir = tempfile::tempdir().unwrap();
        let store = SqliteStore::open_path(&dir.path().join("t.db")).unwrap();
        // This test is about order. Flushing every insert to disk would only slow down the
        // timing tests that run beside it.
        let no_flush =
            |conn: &rusqlite::Connection| Ok(conn.execute_batch("PRAGMA synchronous=OFF;")?);
        store.with_conn(no_flush).await.unwrap();
        let mut ids = Vec::new();
        for i in 0..COUNT {
            // Pairs share a time, as two monitors do.
            let new = frame((COUNT - i) / 2, u32::from(i % 2 == 1));
            ids.push(store.insert_frame(new).await.unwrap());
        }
        let all = in_range(&store, 0, COUNT).await;
        assert_eq!(all.len(), ids.len());

        let mut asked: Vec<i64> = ids.iter().rev().chain(&ids).copied().collect();
        asked.extend([-1, 0, i64::MAX]);
        let store: &dyn Store = &store;
        assert_eq!(store.report_frames_by_ids(&asked).await.unwrap(), all);

        assert!(store.report_frames_by_ids(&[]).await.unwrap().is_empty());
        assert!(store.report_frames_by_ids(&[-1]).await.unwrap().is_empty());
    }

    /// Both reads seek existing indexes and neither sorts the text through a temporary b-tree.
    #[tokio::test]
    async fn report_frame_reads_use_existing_indexes() {
        let store = SqliteStore::open_in_memory().unwrap();
        for (sql, frames_seek) in [
            (range_sql(), "USING INDEX idx_frames_captured_at"),
            (ids_sql(2), "USING INTEGER PRIMARY KEY (rowid=?)"),
        ] {
            let plan = store
                .with_conn(move |conn| {
                    let mut stmt = conn.prepare(&format!("EXPLAIN QUERY PLAN {sql}"))?;
                    let plan = stmt
                        .query_map(params![1_i64, 2_i64], |r| r.get(3))?
                        .collect::<rusqlite::Result<Vec<String>>>()?;
                    Ok(plan)
                })
                .await
                .unwrap();
            let has = |table: &str, seek: &str| {
                plan.iter()
                    .filter(|step| step.contains(table) && step.contains(seek))
                    .count()
            };
            assert_eq!(has("SEARCH f ", frames_seek), 1, "{plan:?}");
            assert_eq!(has("SEARCH ft ", "INTEGER PRIMARY KEY"), 1, "{plan:?}");
            assert_eq!(has("SEARCH ts ", "(frame_id=?)"), 2, "{plan:?}");
            assert!(
                !plan
                    .iter()
                    .any(|step| step.starts_with("SCAN") || step.contains("TEMP B-TREE")),
                "{plan:?}"
            );
        }
    }
}

//! Promotion into the single user-created project note (`03 §8e`).
//!
//! The note at `<selected folder>/ScreenSearch/Projects/<slug>.md` is created
//! empty by the user and is the only accumulation target. Promotion is the only
//! write path: `prepare_promotion` reads and validates a saved weekly synthesis
//! or daily report and previews dated entry blocks without appending note bytes;
//! it may finish metadata for a previously confirmed append. `confirm_promotion`
//! rebuilds those blocks and appends them in one atomic write. Unconfirmed
//! proposals are never persisted, and there is no HTTP/MCP surface.
//!
//! A confirmed append and its ownership-row update cannot be one atomic
//! operation across the filesystem and SQLite. `confirm_promotion` therefore
//! persists a bounded write intent (exact target, source/run identity and the
//! old/new hashes) in the existing settings KV before writing. If the append
//! lands but the ownership save or cleanup fails, the next `prepare`/`confirm`
//! reconciles the live bytes against that intent instead of mistaking the
//! app's own write for a user edit. The intent never contains selected text.
use std::path::{Path, PathBuf};
use std::sync::Arc;

use chrono::{DateTime, NaiveDate, Utc};
use serde::{Deserialize, Serialize};
use store::SqliteStore;
use tauri::State;
use traits::*;

use crate::memory_files::{
    append_entries_owned, content_hash, heading_title, merged_content, native_path, path_string,
    safe_read_owned, write_owned, MarkdownFence, WriteFailure,
};
use crate::{now_ms, AppState};

/// Persisted memory setting holding the selected output folder (`03 §8c`).
const OUTPUT_FOLDER: &str = "memory.schedule.output_folder";

/// Internal KV prefix for one compact confirmed-write record per note:
/// `memory.promotion.pending.<sha256(note identity)>`. `"null"` means no
/// pending intent; the keys are not settings/API surface and are never exposed
/// to the UI or HTTP reads.
const PROMOTION_INTENT: &str = "memory.promotion.pending";
/// Last committed receipt per note. Kept after the pending intent is cleared so
/// a lost success response can be answered without a second append.
const PROMOTION_RECEIPT: &str = "memory.promotion.receipt";

const MAX_LISTED_IDS: usize = 20;

/// Reserved DOS device names resolve to a device even with an extension
/// (`con.md` opens the console), so no project note may be named one. Slugs are
/// lower-case only, so the comparison is exact; `valid_slug` rejects them too.
/// Microsoft's documented list is CON, PRN, AUX, NUL, COM1–COM9 and LPT1–LPT9;
/// `COM0`/`LPT0` are not reserved file names, so they stay ordinary slugs.
const RESERVED_SLUGS: [&str; 22] = [
    "con", "prn", "aux", "nul", "com1", "com2", "com3", "com4", "com5", "com6", "com7", "com8",
    "com9", "lpt1", "lpt2", "lpt3", "lpt4", "lpt5", "lpt6", "lpt7", "lpt8", "lpt9",
];

/// Serializes every project-note mutation in this process: the create
/// scan-then-create window, and the confirm ownership-check/write/save sequence.
/// Without it two creates can both observe an empty Projects folder, or two
/// confirms can append and replace the ownership row from the same stale state.
/// A confirm moves its guard into the blocking writer and holds it until the
/// writer returns, so cancelling the async caller cannot release the lock while
/// the non-cancellable native write can still land.
/// This is a tokio lock (never held across a blocking mutex wait); the app is
/// single-instance, so a second process is outside this boundary.
static NOTE_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Durable evidence of the one confirmed append whose ownership update has not
/// been proven. It deliberately carries no selected text, preview or proposal:
/// only the exact note path, source/run identity and the old/new SHA-256 values
/// needed to decide whether the app's own write landed.
#[derive(Clone, Debug, Deserialize, Serialize)]
struct PromotionIntent {
    /// The note's stable identity (`NoteTarget::identity`), never the user's
    /// spelling: the record slot, its read guard and the ownership row share it.
    /// Records written by a previous build may still hold a path spelling; the
    /// read guard resolves it to the same identity.
    path: String,
    source_id: String,
    run_id: String,
    old_hash: String,
    new_hash: String,
    /// Digest of the exact selection plus its promotion date. Hashes and run
    /// identity alone cannot distinguish two different selections from the same
    /// snapshot; recovery success requires this to match too.
    #[serde(default)]
    fingerprint: String,
    /// False while the append may still need its ownership row; true after the
    /// ownership row is durable. The committed record is the compact last-receipt
    /// tombstone used to answer a lost-response retry without appending again.
    #[serde(default)]
    committed: bool,
}

/// Canonical digest of the user's exact selection and promotion date. This is
/// stored instead of the text, so a same-hash retry cannot be mistaken for a
/// different selection that happened to start from the same note bytes.
fn promotion_fingerprint(selection: &PromotionSelection, entry_date: &str) -> String {
    // Structured encoding preserves item boundaries even when text contains
    // newlines or delimiter characters. Only this digest is persisted.
    let canonical = serde_json::json!([selection, entry_date]).to_string();
    content_hash(canonical.as_bytes())
}

/// The one project-note target, resolved once per call from the live scan.
///
/// `path` is the forward-slash spelling the selected output folder produces;
/// proposals and receipts name the note that way (`03 §8c` path spelling).
/// `identity` is the stable file identity that keys the note's ownership row and
/// its internal promotion records, so an equivalent respelling of the same
/// physical note resolves to the same row and the same KV slot instead of
/// looking like a different, unowned note (PR #139 review).
struct NoteTarget {
    /// The live path as the scan returned it, used for every filesystem call so an
    /// unusual (non-UTF-8) name is never re-spelled through a display string.
    file: PathBuf,
    path: String,
    identity: String,
}

impl NoteTarget {
    fn resolve(note: &Path) -> Self {
        Self {
            file: note.to_owned(),
            path: path_string(note),
            identity: note_identity(note),
        }
    }
}

/// The one path-identity rule for a project note (`03 §8c` memory path
/// normalization correction, `03 §8e` project-note ownership).
///
/// The identity is the note's canonical path rendered with forward slashes and
/// without verbatim/device syntax. `std::fs::canonicalize` resolves the request
/// through the filesystem, so every spelling of the same directory entry —
/// character case, `.`/`..` components, `/` vs `\`, a trailing separator, a
/// `\\?\` or `\\.\` prefix — yields one identical string. The spelling the user
/// typed is therefore never the key, and a respelled output folder cannot make
/// the app's own note look unowned.
///
/// Case is deliberately not folded here: the canonical name already is the name
/// the filesystem stores, so two distinct directory entries that differ only by
/// case (possible only in a directory marked case-sensitive, e.g. through WSL)
/// keep two distinct identities instead of silently sharing one ownership row.
/// The note's own file name is lower-case by construction (`valid_slug`).
/// Nothing else in the rule merges names either: the string is the final path of
/// the file the OS actually opened, and the rendering below only re-spells
/// separators and prefixes, so two different files cannot collapse into one
/// identity.
///
/// A path that cannot be canonicalized falls back to the same rendering of the
/// requested spelling: duplicate/trailing separators and `.` components are
/// removed, while case and `..` are preserved. That branch is only reachable when
/// the note does not resolve — absent, or unreadable — and every promotion path
/// reads the note's bytes (or fails) before any ownership or intent decision, so a
/// miss there can never adopt bytes. Which identity a note that does not exist yet
/// should use is recorded in `specs/07_KNOWN_GAPS.md`.
fn note_identity(path: &Path) -> String {
    match std::fs::canonicalize(path) {
        Ok(resolved) => identity_text(&path_string(&resolved)),
        Err(_) => identity_text(&path_string(path)),
    }
}

/// Render one path spelling as its identity. The rule is applied in this one
/// place, so the canonical and fallback branches cannot drift apart.
fn identity_text(text: &str) -> String {
    let text = match text.strip_prefix("//?/UNC/") {
        // `\\?\UNC\server\share` is `\\server\share`.
        Some(rest) => format!("//{rest}"),
        // `\\?\C:\...` and `\\.\C:\...` are the ordinary drive path.
        None => match text
            .strip_prefix("//?/")
            .or_else(|| text.strip_prefix("//./"))
        {
            Some(rest) if is_drive_path(rest) => rest.to_string(),
            _ => text.to_string(),
        },
    };
    let root = if text.starts_with("//") {
        "//"
    } else if text.starts_with('/') {
        "/"
    } else {
        ""
    };
    let components: Vec<&str> = text
        .split('/')
        .filter(|component| !component.is_empty() && *component != ".")
        .collect();
    format!("{root}{}", components.join("/"))
}

fn is_drive_path(text: &str) -> bool {
    text.as_bytes().first().is_some_and(u8::is_ascii_alphabetic)
        && text.as_bytes().get(1) == Some(&b':')
}

/// Per-target internal KV slot, keyed by the note identity. One compact latest
/// intent/receipt per note means switching output folders cannot overwrite an
/// unresolved append for the previous target.
fn record_key(prefix: &str, identity: &str) -> String {
    format!("{prefix}.{}", content_hash(identity.as_bytes()))
}

async fn read_record(
    store: &dyn Store,
    prefix: &str,
    target: &NoteTarget,
) -> Result<Option<PromotionIntent>, ReportError> {
    let mut raw = store
        .get_setting(&record_key(prefix, &target.identity))
        .await
        .map_err(storage)?;
    if raw.is_none() && target.path != target.identity {
        // A record written before the identity existed hashed the forward-slash
        // spelling. It is still this note's record when it names the same file;
        // every write below goes to the identity slot, which shadows it.
        raw = store
            .get_setting(&record_key(prefix, &target.path))
            .await
            .map_err(storage)?;
    }
    let Some(raw) = raw else {
        return Ok(None);
    };
    let raw = raw.trim();
    if raw.is_empty() || raw == "null" {
        return Ok(None);
    }
    let intent: PromotionIntent = serde_json::from_str(raw).map_err(storage)?;
    // A collision or a hand-edited key must never apply another note's record.
    Ok(record_names_note(&intent, target).then_some(intent))
}

/// The record's stored path must name this note. A record written under an
/// equivalent spelling resolves to the same identity; a different file never
/// does, so a record can never be applied across notes.
fn record_names_note(intent: &PromotionIntent, target: &NoteTarget) -> bool {
    intent.path == target.identity || note_identity(Path::new(&intent.path)) == target.identity
}

async fn read_intent(
    store: &dyn Store,
    target: &NoteTarget,
) -> Result<Option<PromotionIntent>, ReportError> {
    read_record(store, PROMOTION_INTENT, target).await
}

async fn read_receipt(
    store: &dyn Store,
    target: &NoteTarget,
) -> Result<Option<PromotionIntent>, ReportError> {
    read_record(store, PROMOTION_RECEIPT, target).await
}

async fn write_record(
    store: &dyn Store,
    prefix: &str,
    target: &NoteTarget,
    intent: &PromotionIntent,
) -> Result<(), ReportError> {
    let value = serde_json::to_string(intent).map_err(storage)?;
    store
        .set_setting(&record_key(prefix, &target.identity), &value)
        .await
        .map_err(storage)
}

async fn write_intent(
    store: &dyn Store,
    target: &NoteTarget,
    intent: &PromotionIntent,
) -> Result<(), ReportError> {
    write_record(store, PROMOTION_INTENT, target, intent).await
}

/// Promote a pending intent to the last committed receipt. Failure is harmless:
/// the ownership row is already durable, and the next reconcile repeats this.
async fn commit_intent(store: &dyn Store, target: &NoteTarget, intent: &PromotionIntent) {
    let committed = PromotionIntent {
        committed: true,
        ..intent.clone()
    };
    if write_record(store, PROMOTION_RECEIPT, target, &committed)
        .await
        .is_ok()
    {
        clear_intent(store, target).await;
    }
}

/// Clear a pre-write intent. Failure is harmless and idempotent: the next
/// reconcile sees the same old bytes and repeats the clear.
async fn clear_intent(store: &dyn Store, target: &NoteTarget) {
    let _ = store
        .set_setting(&record_key(PROMOTION_INTENT, &target.identity), "null")
        .await;
}

/// The persisted ownership row for this note (`03 §8c`/`§8e`). The identity key
/// is authoritative; the spelling key is read only for a row written before the
/// identity existed, or by a build that stored the user's spelling. Reading that
/// row cannot widen the guard: `owner_conflict` compares the row's source and the
/// live hash, never the path, so a row that does not describe this note refuses an
/// append instead of authorizing one.
async fn ownership(
    store: &dyn Store,
    target: &NoteTarget,
) -> Result<Option<ReportFileOwnership>, ReportError> {
    if let Some(owner) = store
        .get_report_file(&target.identity)
        .await
        .map_err(storage)?
    {
        return Ok(Some(owner));
    }
    if target.path == target.identity {
        return Ok(None);
    }
    store.get_report_file(&target.path).await.map_err(storage)
}

/// What a pending intent proves about the live note.
enum Recovery {
    None,
    /// The confirmed append is installed and its ownership row is saved. The
    /// carried identity lets confirm distinguish its own retry from a different
    /// proposal that merely happened to run afterwards.
    Applied {
        old_hash: String,
        new_hash: String,
        run_id: String,
        fingerprint: String,
    },
    /// A confirmed append is associated with this note, but the live bytes are
    /// neither the pre-write nor the intended post-write hash. Never adopt them.
    Edited,
}

/// Resolve a pending confirmed-write intent against the live note, before any
/// ownership guard can call the app's own bytes a user edit.
///
/// Callers hold `NOTE_LOCK`, and a writer keeps that same guard inside its
/// blocking closure until the native write returns. Therefore a live hash that
/// still equals `old_hash` here cannot belong to an in-flight writer: it is a
/// pre-write interruption (safe to drop) rather than a race with an append that
/// might still complete. Store calls are individually durable and every step is
/// idempotent, so cancellation inside the async ownership/commit sequence is
/// repaired by the next reconcile.
async fn reconcile_intent(
    store: &dyn Store,
    target: &NoteTarget,
    current_hash: Option<&str>,
) -> Result<Recovery, ReportError> {
    let pending = read_intent(store, target).await?;
    let record = match pending {
        Some(intent)
            if !intent.committed
                && current_hash == Some(intent.old_hash.as_str())
                && intent.old_hash != intent.new_hash =>
        {
            // No writer can still be running under this guard. Discard a
            // pre-write interruption, but retain the prior successful receipt:
            // the caller may be retrying that earlier, already-landed append.
            clear_intent(store, target).await;
            read_receipt(store, target).await?
        }
        Some(intent) => Some(intent),
        None => read_receipt(store, target).await?,
    };
    let Some(intent) = record else {
        return Ok(Recovery::None);
    };
    match current_hash {
        Some(current) if current == intent.new_hash.as_str() => {
            match ownership(store, target).await? {
                Some(owner) if owner.source_id != intent.source_id => {
                    // Never move an intent across the ownership source boundary.
                    return Ok(Recovery::Edited);
                }
                Some(owner)
                    if owner.hash == intent.new_hash
                        && owner.run_id == intent.run_id
                        && owner.source_id == intent.source_id => {}
                _ => {
                    store
                        .save_report_file(ReportFileOwnership {
                            path: target.identity.clone(),
                            source_id: intent.source_id.clone(),
                            run_id: intent.run_id.clone(),
                            hash: intent.new_hash.clone(),
                            updated_at: now_ms(),
                        })
                        .await
                        .map_err(storage)?;
                }
            }
            if !intent.committed {
                // The append landed but its ownership save did not finish. The
                // last committed receipt lets a lost-response retry succeed.
                commit_intent(store, target, &intent).await;
            }
            Ok(Recovery::Applied {
                old_hash: intent.old_hash,
                new_hash: intent.new_hash,
                run_id: intent.run_id,
                fingerprint: intent.fingerprint,
            })
        }
        Some(current) if !intent.committed && current == intent.old_hash.as_str() => {
            // The append never became visible. With the writer lock held, no
            // blocking append can still install these bytes, so the intent is
            // stale evidence and can be discarded without touching the note.
            clear_intent(store, target).await;
            Ok(Recovery::None)
        }
        // A committed receipt whose note was edited/reverted has no recovery
        // claim: the normal ownership guard owns that conflict. A pending intent
        // with unknown bytes is never adopted.
        _ if intent.committed => Ok(Recovery::None),
        _ => Ok(Recovery::Edited),
    }
}

const EDITED_AFTER_CONFIRM: &str = "The project note changed after a confirmed promotion whose ownership update did not finish; nothing was appended. Reconcile the note before promoting again.";

/// A promotable section: the report headings it comes from and the project-note
/// heading it is appended under (`03 §8e`, fixed note sections). A target has one spec
/// whatever its number of sources, so a selection is checked once, against all of them.
struct SectionSpec {
    section: PromotionSection,
    sources: &'static [&'static str],
    target: &'static str,
}

/// Canonical order: Decisions, OpenQuestions, NextSteps, Log.
const SECTIONS: [SectionSpec; 4] = [
    SectionSpec {
        section: PromotionSection::Decisions,
        sources: &["Explicitly evidenced decisions"],
        target: "Decisions",
    },
    SectionSpec {
        section: PromotionSection::OpenQuestions,
        sources: &["Open questions"],
        target: "Open questions",
    },
    SectionSpec {
        section: PromotionSection::NextSteps,
        sources: &["Next steps"],
        target: "Next steps",
    },
    SectionSpec {
        section: PromotionSection::Log,
        // The single item list does not say which kind an item is, so it feeds the log.
        sources: &[REPORT_ACTIVITY_HEADING, REPORT_ITEMS_HEADING],
        target: "Log",
    },
];

/// One rebuilt entry block plus the project-note section it belongs to.
struct EntryBlock {
    section: PromotionSection,
    target: &'static str,
    items: Vec<String>,
    block: String,
}

fn fail(code: &str, message: &str) -> ReportError {
    ReportError {
        code: code.into(),
        message: message.into(),
    }
}

fn storage(_: impl std::fmt::Display) -> ReportError {
    fail("STORE_ERROR", "Could not read or save memory report state.")
}

fn db(state: &AppState) -> Result<Arc<SqliteStore>, ReportError> {
    state
        .store
        .clone()
        .ok_or_else(|| fail("STORE_ERROR", "Database unavailable."))
}

fn projects_dir(output_folder: &Path) -> PathBuf {
    output_folder.join("ScreenSearch").join("Projects")
}

/// The selected folder is the daily/weekly output folder (`03 §8c`); project
/// notes never get a separate folder choice.
async fn output_folder(store: &dyn Store) -> Result<PathBuf, ReportError> {
    let raw = store.get_setting(OUTPUT_FOLDER).await.map_err(storage)?;
    let folder: Option<String> = match raw {
        Some(value) => serde_json::from_str(&value).map_err(storage)?,
        None => None,
    };
    let folder = folder
        .filter(|folder| !folder.trim().is_empty())
        .map(|folder| native_path(Path::new(&folder)))
        .ok_or_else(|| fail("INVALID_CONFIG", "Select an output folder first."))?;
    if !folder.is_absolute() {
        return Err(fail("INVALID_CONFIG", "Select an absolute output folder."));
    }
    Ok(folder)
}

/// Reject redirected entries (Windows reparse points) and non-files so a scan
/// only ever reports a real, top-level `.md` note.
fn is_redirected(meta: &std::fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        meta.file_attributes() & 0x400 != 0
    }
    #[cfg(not(windows))]
    {
        meta.file_type().is_symlink()
    }
}

/// Prefix of the atomic writer's displaced-content recovery copy
/// (`.screensearch-recovery-<uuid>.md`, written by `memory_files::write_owned`).
/// It is the one dot-named file in `Projects/` that still counts as a project
/// note (`07`: a retained recovery copy is deliberately a second note, so the
/// exactly-one-note guard stays honest about it). Every other top-level dot-file
/// is a hidden editor/app artifact, never a note.
const RECOVERY_COPY_PREFIX: &str = ".screensearch-recovery-";

/// One non-recursive scan of `ScreenSearch/Projects`: top-level `.md` regular
/// files only, sorted for deterministic messaging. A dot-named `.md` is skipped
/// as an editor/app artifact except an app recovery copy (`07`), which counts.
fn project_notes(output_folder: &Path) -> Result<Vec<PathBuf>, ReportError> {
    let dir = projects_dir(output_folder);
    let entries = match std::fs::read_dir(&dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(_) => {
            return Err(fail(
                "SOURCE_UNAVAILABLE",
                "The Projects folder cannot be read.",
            ))
        }
    };
    let mut notes = Vec::new();
    for entry in entries {
        let entry =
            entry.map_err(|_| fail("SOURCE_UNAVAILABLE", "The Projects folder cannot be read."))?;
        let path = entry.path();
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if !meta.is_file() || is_redirected(&meta) {
            continue;
        }
        if path.extension().and_then(|extension| extension.to_str()) != Some("md") {
            continue;
        }
        let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        // A top-level dot-file is an editor/app artifact, not a user note — except
        // an app recovery copy, which `07` deliberately counts as a second note.
        if name.starts_with('.') && !name.starts_with(RECOVERY_COPY_PREFIX) {
            continue;
        }
        notes.push(path);
    }
    notes.sort();
    Ok(notes)
}

fn status_of(notes: &[PathBuf]) -> ProjectNoteStatus {
    ProjectNoteStatus {
        path: (notes.len() == 1).then(|| path_string(&notes[0])),
        exists: !notes.is_empty(),
        count: u32::try_from(notes.len()).unwrap_or(u32::MAX),
    }
}

/// Exactly one note is supported in this slice; zero and many are distinct,
/// explicit errors rather than a silent pick.
fn single_note(notes: &[PathBuf]) -> Result<&Path, ReportError> {
    match notes {
        [] => Err(fail("NOT_FOUND", "Create a project note first.")),
        [note] => Ok(note),
        many => {
            let paths: Vec<String> = many.iter().map(|path| path_string(path)).collect();
            Err(fail(
                "FILE_CONFLICT",
                &format!(
                    "More than one project note exists; keep exactly one: {}.",
                    paths.join(", ")
                ),
            ))
        }
    }
}

/// `^[a-z0-9][a-z0-9_-]{0,63}$` — a filename-safe, lower-case slug that is not a
/// reserved DOS device name.
fn valid_slug(slug: &str) -> bool {
    let bytes = slug.as_bytes();
    let Some(first) = bytes.first() else {
        return false;
    };
    (first.is_ascii_lowercase() || first.is_ascii_digit())
        && bytes.len() <= 64
        && bytes.iter().all(|byte| {
            byte.is_ascii_lowercase() || byte.is_ascii_digit() || *byte == b'-' || *byte == b'_'
        })
        && !RESERVED_SLUGS.contains(&slug)
}

/// The user-facing reason a slug is refused; `None` means it is safe to create.
fn slug_error(slug: &str) -> Option<&'static str> {
    if RESERVED_SLUGS.contains(&slug) {
        return Some("That name is reserved by Windows; choose another project note name.");
    }
    if !valid_slug(slug) {
        return Some("Use lowercase letters, digits, dashes or underscores, starting with a letter or digit (max 64 characters).");
    }
    None
}

/// Keep the potentially blocking native read off the async command thread.
async fn read_owned(path: &Path) -> Result<Option<Vec<u8>>, WriteFailure> {
    let path = path.to_owned();
    tokio::task::spawn_blocking(move || safe_read_owned(&path))
        .await
        .map_err(|_| WriteFailure {
            message: "The file reader stopped unexpectedly.".into(),
            conflict: false,
            recovery_path: None,
        })?
}

fn read_error(error: WriteFailure) -> ReportError {
    fail(
        if error.conflict {
            "FILE_CONFLICT"
        } else {
            "SOURCE_UNAVAILABLE"
        },
        &error.message,
    )
}

/// The persisted ownership row is the project-note write guard (`03 §8c`/`§8e`):
/// after the first promotion, only the same source may append, and only while the
/// live bytes still match the hash of the app's latest write. An unowned note
/// (no row) is adoptable on its first promotion; an owned note is never silently
/// adopted after an edit or by another source.
fn owner_conflict(
    owner: &ReportFileOwnership,
    run: &ReportRun,
    current: Option<&str>,
) -> Option<ReportError> {
    if owner.source_id != run.source_id {
        return Some(fail(
            "FILE_CONFLICT",
            "Another source owns this project note; promotion cannot append to it.",
        ));
    }
    if current != Some(owner.hash.as_str()) {
        return Some(fail(
            "FILE_CONFLICT",
            "The project note was edited after the app's last promotion; promotion cannot append to it.",
        ));
    }
    None
}

/// A structured `FILE_CONFLICT` receipt: the resolved note is named, but no hash
/// is claimed and no ownership row is written because nothing was appended.
fn conflict_receipt(
    path: String,
    message: &str,
    recovery_path: Option<String>,
) -> PromotionReceipt {
    PromotionReceipt {
        path,
        hash: None,
        conflict: true,
        error: Some(fail("FILE_CONFLICT", message)),
        recovery_path,
    }
}

/// Top-level dash bullets (`- ` at column 0) under `## <heading>`, verbatim.
/// Fenced content is skipped with the same marker/length rules as the UI parser,
/// so a `## heading` or bullet inside a fence is never promoted.
fn section_bullets(markdown: &str, heading: &str) -> Vec<String> {
    let target = heading.to_lowercase();
    let mut current = false;
    let mut fence = MarkdownFence::default();
    let mut items = Vec::new();
    for line in markdown.lines() {
        let line = line.trim_end();
        if fence.contains_line(line) {
            continue;
        }
        if let Some(title) = heading_title(line) {
            current = title.trim().to_lowercase() == target;
            continue;
        }
        if line == "#" || line.starts_with("# ") {
            current = false;
            continue;
        }
        if !current {
            continue;
        }
        if let Some(text) = line.strip_prefix("- ") {
            if !text.is_empty() {
                items.push(text.to_string());
            }
        }
    }
    items
}

fn sorted_ids(ids: &[i64]) -> String {
    let mut ids = ids.to_vec();
    ids.sort_unstable();
    ids.dedup();
    if ids.is_empty() {
        return "—".into();
    }
    let mut text = ids
        .iter()
        .take(MAX_LISTED_IDS)
        .map(i64::to_string)
        .collect::<Vec<_>>()
        .join(", ");
    if ids.len() > MAX_LISTED_IDS {
        text.push_str(&format!(", … ({} total)", ids.len()));
    }
    text
}

fn ordered_ids(ids: &[String]) -> String {
    if ids.is_empty() {
        return "—".into();
    }
    // Persisted order, no truncation: a week never consumes more than seven
    // dailies, and the frozen format caps only frames and sessions.
    ids.join(", ")
}

/// The provenance sentence naming the source run, its daily runs and the frame
/// and session evidence. The entry block renders it as one italic line.
fn provenance(run: &ReportRun, result: &SavedReport) -> String {
    let source = match run.kind {
        ReportRunKind::WeeklySynthesis => "weekly synthesis",
        ReportRunKind::Daily => "daily report",
    };
    let mut line = format!("Source: {source} run {}", run.run_id);
    if run.kind == ReportRunKind::WeeklySynthesis {
        line.push_str("; daily runs ");
        line.push_str(&ordered_ids(&result.daily_run_ids));
    }
    line.push_str("; frames ");
    line.push_str(&sorted_ids(&result.frame_ids));
    line.push_str("; sessions ");
    line.push_str(&sorted_ids(&result.session_ids));
    line.push('.');
    line
}

fn local_date(timezone: &str, at: i64) -> Result<String, ReportError> {
    let zone: chrono_tz::Tz = timezone
        .parse()
        .map_err(|_| fail("INVALID_CONFIG", "The saved report time zone is invalid."))?;
    let instant = DateTime::<Utc>::from_timestamp_millis(at).ok_or_else(|| {
        fail(
            "INVALID_CONFIG",
            "The promotion date could not be resolved.",
        )
    })?;
    Ok(instant.with_timezone(&zone).format("%Y-%m-%d").to_string())
}

fn entry_date(value: &str) -> Result<String, ReportError> {
    let parsed = NaiveDate::parse_from_str(value, "%Y-%m-%d")
        .map_err(|_| fail("INVALID_CONFIG", "The promotion date is invalid."))?;
    // Canonical `YYYY-MM-DD`, so a confirmed entry can never carry a heading the
    // preview did not show.
    Ok(parsed.format("%Y-%m-%d").to_string())
}

/// A run is promotable only with a saved result whose outcome is OK or PARTIAL.
async fn load_run(
    store: &dyn Store,
    run_id: &str,
) -> Result<(ReportRun, SavedReport), ReportError> {
    let run = store
        .get_report_run(run_id)
        .await
        .map_err(storage)?
        .ok_or_else(|| fail("NOT_FOUND", "Report run not found."))?;
    let promotable = matches!(
        run.outcome,
        Some(ReportOutcome::Ok | ReportOutcome::Partial)
    );
    let result = run.result.clone().filter(|_| promotable).ok_or_else(|| {
        fail(
            "SOURCE_UNAVAILABLE",
            "Only a saved report with OK or PARTIAL output can be promoted.",
        )
    })?;
    Ok((run, result))
}

/// Validate every selected item against the saved markdown and rebuild the
/// canonical entry blocks. A selection that no longer matches is an error;
/// nothing is ever silently dropped.
fn build_entries(
    result: &SavedReport,
    selection: &PromotionSelection,
    entry_date: &str,
    provenance: &str,
) -> Result<Vec<EntryBlock>, ReportError> {
    let mut blocks = Vec::new();
    for spec in SECTIONS {
        let selected: Vec<&PromotionItem> = selection
            .items
            .iter()
            .filter(|item| item.section == spec.section)
            .collect();
        if selected.is_empty() {
            continue;
        }
        let available: Vec<String> = spec
            .sources
            .iter()
            .flat_map(|source| section_bullets(&result.markdown, source))
            .collect();
        let source_names = spec.sources.join("\" or \"");
        // Count the persisted occurrences over every source heading: an identical bullet
        // may legitimately repeat in a report, but the selection may not invent extra
        // copies.
        let mut remaining: std::collections::HashMap<&str, usize> =
            std::collections::HashMap::new();
        for bullet in &available {
            *remaining.entry(bullet.as_str()).or_default() += 1;
        }
        let mut items: Vec<String> = Vec::new();
        for item in selected {
            match remaining.get_mut(item.text.as_str()) {
                Some(count) if *count > 0 => {
                    *count -= 1;
                    // The selection is item-level: each persisted occurrence can be
                    // selected once, and the preview keeps the user's multiplicity.
                    items.push(item.text.clone());
                }
                Some(_) => {
                    return Err(fail(
                        "INVALID_CONFIG",
                        &format!(
                            "The selection repeats an item more times than the saved report contains under \"{source_names}\"."
                        ),
                    ))
                }
                None => {
                    return Err(fail(
                        "INVALID_CONFIG",
                        &format!(
                            "A selected item is no longer a bullet under \"{source_names}\" in the saved report."
                        ),
                    ))
                }
            }
        }
        let mut block = format!("### {entry_date}\n\n");
        for item in &items {
            block.push_str("- ");
            block.push_str(item);
            block.push('\n');
        }
        block.push('\n');
        block.push('*');
        block.push_str(provenance);
        block.push('*');
        blocks.push(EntryBlock {
            section: spec.section,
            target: spec.target,
            items,
            block,
        });
    }
    if blocks.is_empty() {
        return Err(fail(
            "INVALID_CONFIG",
            "Select at least one item to promote.",
        ));
    }
    Ok(blocks)
}

/// Never appends note bytes. It may settle metadata for a previously confirmed
/// append (finish its ownership row / last-receipt tombstone, or discard stale
/// pre-write evidence) before either the ownership guard or `load_run` runs, so
/// recovery still works after the source run was pruned.
async fn prepare(
    store: &dyn Store,
    selection: &PromotionSelection,
    at: i64,
) -> Result<PromotionProposal, ReportError> {
    let folder = output_folder(store).await?;
    let _guard = NOTE_LOCK.lock().await;
    let notes = project_notes(&folder)?;
    let target = NoteTarget::resolve(single_note(&notes)?);
    let note_hash = read_owned(&target.file)
        .await
        .map_err(read_error)?
        .map(|bytes| content_hash(&bytes));
    // A confirmed append may have landed before its ownership row was saved.
    // Reconcile that app-owned write from the intent first; otherwise the old
    // row would permanently reject the retry as if the user had edited the note.
    if matches!(
        reconcile_intent(store, &target, note_hash.as_deref()).await?,
        Recovery::Edited
    ) {
        return Err(fail("FILE_CONFLICT", EDITED_AFTER_CONFIRM));
    }
    let (run, result) = load_run(store, &selection.run_id).await?;
    let date = local_date(&run.timezone, at)?;
    let source_line = provenance(&run, &result);
    let blocks = build_entries(&result, selection, &date, &source_line)?;
    // Fail closed before previewing when the note is already owned: the row's
    // source identity and hash must still describe the live bytes. An unowned
    // note remains adoptable on its first promotion.
    if let Some(owner) = ownership(store, &target).await? {
        if let Some(error) = owner_conflict(&owner, &run, note_hash.as_deref()) {
            return Err(error);
        }
    }
    let entries: Vec<PromotionEntryPreview> = blocks
        .iter()
        .map(|block| PromotionEntryPreview {
            section: block.section,
            heading_date: date.clone(),
            items: block.items.clone(),
            provenance: source_line.clone(),
        })
        .collect();
    Ok(PromotionProposal {
        selection: selection.clone(),
        run_id: run.run_id.clone(),
        note_path: Some(target.path),
        note_exists: note_hash.is_some(),
        note_hash,
        entry_date: date,
        entries,
    })
}

/// Rebuild the blocks from the proposal's own selection and date, then append
/// them in one atomic write. A conflict preserves the user's bytes untouched.
///
/// The proposal is client-supplied, so the target is never trusted: the folder is
/// re-scanned, the one supported note is resolved again (zero/many stay explicit
/// errors) and the proposal's path must name exactly that note. The selection-time
/// hash is mandatory — a proposal without one cannot prove the note is the file
/// the preview described, and confirm never creates a note of its own.
async fn confirm(
    store: &dyn Store,
    proposal: &PromotionProposal,
) -> Result<PromotionReceipt, ReportError> {
    if proposal.run_id != proposal.selection.run_id {
        return Err(fail(
            "INVALID_CONFIG",
            "The promotion proposal does not match its selection.",
        ));
    }
    let Some(selection_hash) = proposal.note_hash.as_deref() else {
        return Err(fail(
            "INVALID_CONFIG",
            "The promotion proposal has no selection-time note hash; prepare the promotion again.",
        ));
    };
    let date = entry_date(&proposal.entry_date)?;
    let fingerprint = promotion_fingerprint(&proposal.selection, &date);
    let folder = output_folder(store).await?;
    // Serialize the scan, ownership check, append and ownership-row save: two
    // confirms must not both append from the same stale bytes and then race the
    // row replacement. The guard is moved into the native writer below, so a
    // dropped caller cannot release it while the append can still complete.
    let guard = NOTE_LOCK.lock().await;
    let notes = project_notes(&folder)?;
    let target = NoteTarget::resolve(single_note(&notes)?);
    // The proposal is client-supplied, so its target is compared by identity: an
    // equivalent respelling of the same note still matches, any other file (or a
    // path that no longer resolves to this note) does not.
    let proposed = proposal
        .note_path
        .as_deref()
        .map(|path| note_identity(Path::new(path)));
    if proposed.as_deref() != Some(target.identity.as_str()) {
        // The folder or the note changed since the preview (an honest delete race
        // lands here as a zero-note error above): the user re-prepares against the
        // current note instead of this call inventing or writing anywhere else.
        return Ok(conflict_receipt(
            target.path,
            "The project note changed since the preview; prepare the promotion again.",
            None,
        ));
    }
    let current = match read_owned(&target.file).await {
        Ok(current) => current,
        Err(error) if error.conflict => {
            return Ok(conflict_receipt(
                target.path,
                &error.message,
                error.recovery_path,
            ))
        }
        Err(error) => return Err(read_error(error)),
    };
    let current_hash = current.as_ref().map(|bytes| content_hash(bytes));
    // Recover a confirmed append before loading its source run: ownership and the
    // last-receipt tombstone must still settle after the run has been pruned.
    match reconcile_intent(store, &target, current_hash.as_deref()).await? {
        Recovery::Edited => {
            return Ok(conflict_receipt(target.path, EDITED_AFTER_CONFIRM, None));
        }
        Recovery::Applied {
            old_hash,
            new_hash,
            run_id,
            fingerprint: intent_fingerprint,
            ..
        } if old_hash.as_str() == selection_hash
            && intent_fingerprint == fingerprint
            && run_id == proposal.selection.run_id =>
        {
            // This is a retry (including a lost-response retry) of the exact
            // confirmed append that already landed. Report its durable result
            // instead of appending the selection twice.
            return Ok(PromotionReceipt {
                path: target.path,
                hash: Some(new_hash),
                conflict: false,
                error: None,
                recovery_path: None,
            });
        }
        Recovery::None | Recovery::Applied { .. } => {}
    }
    let (run, result) = load_run(store, &proposal.selection.run_id).await?;
    let source_line = provenance(&run, &result);
    let blocks = build_entries(&result, &proposal.selection, &date, &source_line)?;
    // The persisted row, not the client-supplied hash, decides whether this note
    // is still appendable. A forged proposal cannot adopt an edited note by
    // presenting the edited bytes' hash: the row's stored hash must match too.
    if let Some(owner) = ownership(store, &target).await? {
        if let Some(error) = owner_conflict(&owner, &run, current_hash.as_deref()) {
            return Ok(conflict_receipt(target.path, &error.message, None));
        }
    }
    let Some(expected) = current_hash.filter(|hash| selection_hash == hash.as_str()) else {
        return Ok(conflict_receipt(
            target.path,
            "The project note changed since the preview; prepare the promotion again.",
            None,
        ));
    };
    let entries: Vec<(String, String)> = blocks
        .into_iter()
        .map(|block| (block.target.to_string(), block.block))
        .collect();
    let Some(current_bytes) = current.as_deref() else {
        return Ok(conflict_receipt(
            target.path,
            "The project note disappeared before it could be written; prepare the promotion again.",
            None,
        ));
    };
    let existing = match std::str::from_utf8(current_bytes) {
        Ok(existing) => existing,
        Err(_) => {
            return Ok(conflict_receipt(
                target.path,
                "The project note is not valid UTF-8; it was not changed.",
                None,
            ))
        }
    };
    // Compute the exact bytes the writer will install so the intent can name the
    // post-write hash before the append becomes visible. This stores no text.
    let intended_hash = content_hash(merged_content(existing, &entries).as_bytes());
    let intent = PromotionIntent {
        // The identity, never the user's spelling: the record slot, its read
        // guard and the ownership row all agree on this one key.
        path: target.identity.clone(),
        source_id: run.source_id.clone(),
        run_id: run.run_id.clone(),
        old_hash: expected.clone(),
        new_hash: intended_hash,
        fingerprint,
        committed: false,
    };
    if write_intent(store, &target, &intent).await.is_err() {
        // Fail before the filesystem has any side effect.
        return Err(fail(
            "STORE_ERROR",
            "The promotion could not be recorded before writing; nothing was written.",
        ));
    }
    let note_file = target.file.clone();
    // Native filesystem I/O is not cancellable. The blocking closure returns the
    // NOTE_LOCK guard with its result, so if this caller is dropped the detached
    // writer keeps the lock until it finishes; only then can the next
    // prepare/confirm reconcile the intent against settled bytes.
    let (_guard, write) = tokio::task::spawn_blocking(move || {
        let write = append_entries_owned(&note_file, &entries, Some(expected.as_str()));
        (guard, write)
    })
    .await
    .map_err(|_| fail("WRITE_FAILED", "The file writer stopped unexpectedly."))?;
    match write {
        Ok(receipt) => {
            // The writer's own installed hash is authoritative. Rebind the intent
            // to it if the two ever differ, so the committed tombstone below — like
            // the ownership row and the note — records the bytes that actually
            // landed rather than the pre-correction expectation. The conflict arm
            // keeps the original intent, which describes what this call tried to
            // write.
            let intent = if receipt.hash != intent.new_hash {
                let corrected = PromotionIntent {
                    new_hash: receipt.hash.clone(),
                    ..intent.clone()
                };
                let _ = write_intent(store, &target, &corrected).await;
                corrected
            } else {
                intent
            };
            // The ownership row is the note's write guard, not an attribution log
            // or a garbage-collection key: it stores the source identity and the
            // SHA-256 of the bytes this app last wrote for this one note. Prepare
            // and confirm both require the same source and a matching live hash,
            // so an edit or another source's ownership is never silently adopted;
            // the row survives run pruning and is replaced on every promotion.
            if store
                .save_report_file(ReportFileOwnership {
                    path: target.identity.clone(),
                    source_id: run.source_id.clone(),
                    run_id: run.run_id.clone(),
                    hash: receipt.hash.clone(),
                    updated_at: now_ms(),
                })
                .await
                .is_err()
            {
                // The append is durable; the intent makes the retry finish this
                // row instead of treating the app's write as a user edit.
                return Err(fail(
                    "STORE_ERROR",
                    "The promotion was appended, but its ownership record could not be saved. Retry the promotion to finish recording it.",
                ));
            }
            // Keep the compact last committed receipt. A lost success response
            // can then answer the same-old-hash/same-fingerprint retry without
            // appending again; a genuinely new explicit promotion has a new
            // snapshot hash and proceeds normally.
            commit_intent(store, &target, &intent).await;
            Ok(PromotionReceipt {
                path: target.path,
                hash: Some(receipt.hash),
                conflict: false,
                error: None,
                recovery_path: None,
            })
        }
        // `_guard` still holds NOTE_LOCK while the conflict is settled.
        Err(error) if error.conflict => settle_conflict(store, &target, &intent, error).await,
        Err(error) => Err(fail("WRITE_FAILED", &error.message)),
    }
}

const APPENDED_WITH_RECOVERY: &str = "The entries were appended, but the note changed or could not be verified while they were being written. The version the write replaced is kept in the recovery copy.";

/// Settle a writer conflict while the caller still holds `NOTE_LOCK`.
///
/// A conflict flag alone does not mean nothing was written. On a concurrent
/// swap `write_owned` reports a conflict after `ReplaceFileW` installed the new
/// bytes, because the version it displaced is not the one this promotion was
/// prepared from (or cannot be verified); that version is preserved in the
/// recovery copy (`03 §8c`). Decide from the live bytes, exactly as the next
/// reconcile would: when they are this promotion's bytes, record ownership now
/// and report the append as written with its recovery copy, so the receipt,
/// the ownership row and the note agree. Anything else is a conflict that
/// appended nothing, and the intent stays for the next call to decide.
async fn settle_conflict(
    store: &dyn Store,
    target: &NoteTarget,
    intent: &PromotionIntent,
    error: WriteFailure,
) -> Result<PromotionReceipt, ReportError> {
    let live_hash = match read_owned(&target.file).await {
        Ok(Some(bytes)) => Some(content_hash(&bytes)),
        _ => None,
    };
    if live_hash.as_deref() != Some(intent.new_hash.as_str()) {
        return Ok(conflict_receipt(
            target.path.clone(),
            &error.message,
            error.recovery_path,
        ));
    }
    match reconcile_intent(store, target, live_hash.as_deref()).await {
        Ok(Recovery::Applied {
            new_hash,
            fingerprint,
            ..
        }) if new_hash == intent.new_hash && fingerprint == intent.fingerprint => {
            Ok(PromotionReceipt {
                path: target.path.clone(),
                hash: Some(new_hash),
                conflict: true,
                error: Some(fail("FILE_CONFLICT", APPENDED_WITH_RECOVERY)),
                recovery_path: error.recovery_path,
            })
        }
        _ => {
            // The append is installed but could not be recorded; the pending
            // intent lets a retry finish it instead of calling it a user edit.
            let kept = error
                .recovery_path
                .as_deref()
                .map(|path| format!(" The version the write replaced is kept at {path}."))
                .unwrap_or_default();
            Err(fail(
                "STORE_ERROR",
                &format!(
                    "The promotion was appended, but its ownership record could not be saved.{kept} Retry the promotion to finish recording it."
                ),
            ))
        }
    }
}

/// State of the single project note; a count above 1 is surfaced as-is.
#[tauri::command]
pub async fn project_note_status(
    state: State<'_, AppState>,
) -> Result<ProjectNoteStatus, ReportError> {
    let store = db(&state)?;
    let folder = output_folder(store.as_ref()).await?;
    Ok(status_of(&project_notes(&folder)?))
}

/// Create the note default-empty. The app never invents, renames or deletes it,
/// so an existing note is refused rather than reused.
#[tauri::command]
pub async fn create_project_note(
    slug: String,
    state: State<'_, AppState>,
) -> Result<ProjectNoteStatus, ReportError> {
    let store = db(&state)?;
    owned_create(store, slug).await
}

/// Validate and create the note default-empty. The app never invents, renames or
/// deletes it, so an existing note is refused rather than reused. Validation lives
/// here, in the shared core, so the command and every direct caller exercise the
/// same reserved-name and slug-charset rules.
///
/// The scan-then-create window is serialized in-process: without the lock two
/// callers can both observe an empty Projects folder and each create a note, which
/// is the one state promotion refuses. The loser fails with the "already exists"
/// conflict and creates nothing. Single-instance boundary: a second app process is
/// not covered; the OS-level `create_new` still prevents overwriting.
async fn create_note(store: &dyn Store, slug: &str) -> Result<ProjectNoteStatus, ReportError> {
    let slug = slug.trim();
    if let Some(message) = slug_error(slug) {
        return Err(fail("INVALID_CONFIG", message));
    }
    let folder = output_folder(store).await?;
    let guard = NOTE_LOCK.lock().await;
    let notes = project_notes(&folder)?;
    if !notes.is_empty() {
        let detail = if notes.len() == 1 {
            format!(
                "A project note already exists at {}.",
                path_string(&notes[0])
            )
        } else {
            format!(
                "More than one project note already exists ({}); keep exactly one.",
                notes
                    .iter()
                    .map(|path| path_string(path))
                    .collect::<Vec<_>>()
                    .join(", ")
            )
        };
        return Err(fail("FILE_CONFLICT", &detail));
    }
    let path = projects_dir(&folder).join(format!("{slug}.md"));
    let target = path.clone();
    // Do not create the hierarchy eagerly: `write_owned` validates every existing
    // ancestor (including reparse points) before creating the next missing
    // directory, so a junction under ScreenSearch is rejected before any external
    // `Projects` directory can be created through it.
    // As in `confirm`, the guard is moved into the blocking writer and returned
    // with its result, so a cancelled caller cannot release NOTE_LOCK while the
    // create is still in flight; the lock then stays held across the rescan below.
    let (_guard, write) = tokio::task::spawn_blocking(move || {
        let write = write_owned(&target, "", None);
        (guard, write)
    })
    .await
    .map_err(|_| fail("WRITE_FAILED", "The file writer stopped unexpectedly."))?;
    match write {
        Ok(_) => Ok(status_of(&project_notes(&folder)?)),
        Err(error) if error.conflict => Err(fail(
            "FILE_CONFLICT",
            "The project note could not be created safely; a note or redirected folder already occupies that path.",
        )),
        Err(error) => Err(fail("WRITE_FAILED", &error.message)),
    }
}

/// Run the whole prepare core in an owned task. A dropped command await (window
/// close, IPC cancellation) detaches the task instead of the work, so any
/// recovery metadata it is settling still completes.
async fn owned_prepare(
    store: Arc<SqliteStore>,
    selection: PromotionSelection,
    at: i64,
) -> Result<PromotionProposal, ReportError> {
    tokio::spawn(async move { prepare(store.as_ref(), &selection, at).await })
        .await
        .map_err(|_| fail("STORE_ERROR", "The promotion task stopped unexpectedly."))?
}

/// Same ownership rule for confirm: the detached task keeps the NOTE_LOCK guard
/// and completes the native append plus every durable metadata step.
fn spawn_confirm(
    store: Arc<SqliteStore>,
    proposal: PromotionProposal,
) -> tokio::task::JoinHandle<Result<PromotionReceipt, ReportError>> {
    tokio::spawn(async move { confirm(store.as_ref(), &proposal).await })
}

async fn owned_confirm(
    store: Arc<SqliteStore>,
    proposal: PromotionProposal,
) -> Result<PromotionReceipt, ReportError> {
    spawn_confirm(store, proposal)
        .await
        .map_err(|_| fail("WRITE_FAILED", "The promotion task stopped unexpectedly."))?
}

async fn owned_create(
    store: Arc<SqliteStore>,
    slug: String,
) -> Result<ProjectNoteStatus, ReportError> {
    tokio::spawn(async move { create_note(store.as_ref(), &slug).await })
        .await
        .map_err(|_| fail("WRITE_FAILED", "The note task stopped unexpectedly."))?
}

/// Preview the exact blocks a confirmation would append. Writes no note bytes.
#[tauri::command]
pub async fn prepare_promotion(
    selection: PromotionSelection,
    state: State<'_, AppState>,
) -> Result<PromotionProposal, ReportError> {
    let store = db(&state)?;
    owned_prepare(store, selection, now_ms()).await
}

/// Append the previewed selection in one atomic multi-section write.
#[tauri::command]
pub async fn confirm_promotion(
    proposal: PromotionProposal,
    state: State<'_, AppState>,
) -> Result<PromotionReceipt, ReportError> {
    let store = db(&state)?;
    owned_confirm(store, proposal).await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run_fixture(kind: ReportRunKind, markdown: &str) -> ReportRun {
        ReportRun {
            requested_range: None,
            run_id: "run-fixture".into(),
            source_id: "source-fixture".into(),
            kind,
            schedule_id: None,
            revision_of: None,
            window_start: 0,
            window_end: 604_800_000,
            timezone: "UTC".into(),
            local_date: "2026-10-12".into(),
            phase: ReportRunPhase::Finished,
            outcome: Some(ReportOutcome::Ok),
            error: None,
            result: Some(SavedReport {
                markdown: markdown.into(),
                model: Some("fixture".into()),
                // Unique and count-matched like every persisted run: the store's
                // provenance invariant rejects duplicates at create_report_run.
                frame_ids: vec![102, 101],
                session_ids: vec![8, 7],
                cited_frame_ids: vec![101],
                frames_sampled: 2,
                frames_summarized: 2,
                periods_total: 1,
                periods_covered: 1,
                passes: 1,
                truncated: false,
                daily_run_ids: vec!["0a1b".into(), "1b2c".into()],
            }),
            config_snapshot: "{}".into(),
            created_at: 1,
            updated_at: 1,
            auto_retry: None,
        }
    }

    async fn store_with_folder(folder: &Path) -> SqliteStore {
        let store = SqliteStore::open_in_memory().unwrap();
        store
            .set_setting(
                OUTPUT_FOLDER,
                &serde_json::to_string(&Some(path_string(folder))).unwrap(),
            )
            .await
            .unwrap();
        store
    }

    /// File-backed store so a test can install a real SQLite trigger from a
    /// second connection (and reopen it to model a process restart).
    async fn file_store_with_folder(db: &Path, folder: &Path) -> SqliteStore {
        let store = SqliteStore::open_path(db).unwrap();
        store
            .set_setting(
                OUTPUT_FOLDER,
                &serde_json::to_string(&Some(path_string(folder))).unwrap(),
            )
            .await
            .unwrap();
        store
    }

    fn sql(db: &Path, statement: &str) {
        rusqlite::Connection::open(db)
            .unwrap()
            .execute_batch(statement)
            .unwrap();
    }

    fn seed_note(folder: &Path) -> PathBuf {
        let note_dir = folder.join("ScreenSearch").join("Projects");
        std::fs::create_dir_all(&note_dir).unwrap();
        let note = note_dir.join("launch.md");
        std::fs::write(&note, "").unwrap();
        note
    }

    async fn seed_selection(store: &dyn Store) -> PromotionSelection {
        let markdown = "## Explicitly evidenced decisions\n\n- Adopt the weekly cadence\n";
        let run = run_fixture(ReportRunKind::Daily, markdown);
        store.create_report_run(run.clone()).await.unwrap();
        PromotionSelection {
            run_id: run.run_id,
            items: vec![PromotionItem {
                section: PromotionSection::Decisions,
                text: "Adopt the weekly cadence".into(),
            }],
        }
    }

    /// The exact bytes the writer installs for a proposal, plus their hash.
    async fn merged_for(
        store: &dyn Store,
        selection: &PromotionSelection,
        proposal: &PromotionProposal,
    ) -> (String, String) {
        let (run, result) = load_run(store, &selection.run_id).await.unwrap();
        let blocks = build_entries(
            &result,
            selection,
            &proposal.entry_date,
            &provenance(&run, &result),
        )
        .unwrap();
        let entries: Vec<(String, String)> = blocks
            .into_iter()
            .map(|block| (block.target.to_string(), block.block))
            .collect();
        let path = Path::new(proposal.note_path.as_deref().unwrap());
        let existing = std::fs::read_to_string(path).unwrap();
        let merged = merged_content(&existing, &entries);
        let hash = content_hash(merged.as_bytes());
        (merged, hash)
    }

    #[tokio::test]
    async fn promotion_requires_explicit_confirm() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join("vault");
        let store = store_with_folder(&folder).await;
        let note_dir = folder.join("ScreenSearch").join("Projects");
        std::fs::create_dir_all(&note_dir).unwrap();
        let note = note_dir.join("launch.md");
        std::fs::write(&note, "").unwrap();
        let markdown = "## Activity\n\n- Shipped the capture pipeline\n\n## Explicitly evidenced decisions\n\n- Adopt the weekly cadence\n- Keep the export local\n\n## Open questions\n\n- Do we need a second note?\n\n## Next steps\n\n- Wire the promotion preview\n";
        let run = run_fixture(ReportRunKind::WeeklySynthesis, markdown);
        store.create_report_run(run.clone()).await.unwrap();
        let selection = PromotionSelection {
            run_id: run.run_id.clone(),
            items: vec![
                PromotionItem {
                    section: PromotionSection::Decisions,
                    text: "Adopt the weekly cadence".into(),
                },
                PromotionItem {
                    section: PromotionSection::Decisions,
                    text: "Keep the export local".into(),
                },
                PromotionItem {
                    section: PromotionSection::Log,
                    text: "Shipped the capture pipeline".into(),
                },
            ],
        };
        let at = 1_760_000_000_000;
        let proposal = prepare(&store, &selection, at).await.unwrap();
        assert_eq!(
            proposal.note_path.as_deref(),
            Some(path_string(&note).as_str())
        );
        assert!(proposal.note_exists);
        assert_eq!(
            proposal.note_hash.as_deref(),
            Some(content_hash(b"").as_str())
        );
        assert_eq!(proposal.entry_date, local_date("UTC", at).unwrap());
        assert_eq!(proposal.entries.len(), 2);
        assert_eq!(proposal.entries[0].section, PromotionSection::Decisions);
        assert_eq!(proposal.entries[1].section, PromotionSection::Log);
        assert!(proposal.entries[0]
            .provenance
            .starts_with("Source: weekly synthesis run run-fixture"));
        // Preparing is a read: the note bytes and the ownership table are untouched.
        assert_eq!(std::fs::read(&note).unwrap(), Vec::<u8>::new());
        assert!(store.list_report_files().await.unwrap().is_empty());
        let receipt = confirm(&store, &proposal).await.unwrap();
        assert!(!receipt.conflict);
        assert!(receipt.error.is_none());
        let written = std::fs::read_to_string(&note).unwrap();
        let expected = format!(
            "### {}\n\n- Adopt the weekly cadence\n- Keep the export local\n\n*Source: weekly synthesis run run-fixture; daily runs 0a1b, 1b2c; frames 101, 102; sessions 7, 8.*",
            proposal.entry_date
        );
        assert!(
            written.contains(&expected),
            "the entry block must match the frozen format: {written}"
        );
        assert_eq!(written.matches("*Source:").count(), 2);
        assert_eq!(
            receipt.path,
            path_string(&note),
            "the receipt names the written note"
        );
        assert_eq!(
            receipt.hash.as_deref(),
            Some(content_hash(written.as_bytes()).as_str())
        );
        let owned = store.list_report_files().await.unwrap();
        assert_eq!(owned.len(), 1);
        assert_eq!(
            owned[0].path,
            note_identity(&note),
            "the row persists the canonical note identity, not the folder spelling"
        );
        assert_eq!(owned[0].run_id, run.run_id);
        assert_eq!(owned[0].source_id, run.source_id);
        assert_eq!(Some(owned[0].hash.clone()), receipt.hash);
        assert_eq!(
            std::fs::read_to_string(&note).unwrap(),
            written,
            "a successful promotion rewrites nothing it appended"
        );
    }

    #[tokio::test]
    async fn promotion_to_edited_note_surfaces_conflict() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join("vault");
        let store = store_with_folder(&folder).await;
        let note_dir = folder.join("ScreenSearch").join("Projects");
        std::fs::create_dir_all(&note_dir).unwrap();
        let note = note_dir.join("launch.md");
        std::fs::write(&note, "").unwrap();
        let markdown = "## Explicitly evidenced decisions\n\n- Adopt the weekly cadence\n";
        let run = run_fixture(ReportRunKind::Daily, markdown);
        store.create_report_run(run.clone()).await.unwrap();
        let selection = PromotionSelection {
            run_id: run.run_id.clone(),
            items: vec![PromotionItem {
                section: PromotionSection::Decisions,
                text: "Adopt the weekly cadence".into(),
            }],
        };
        let proposal = prepare(&store, &selection, 1_760_000_000_000)
            .await
            .unwrap();
        // The user edits the note between select and confirm.
        let edited = b"## My own notes\n\n- hand written, never touched\n";
        std::fs::write(&note, edited).unwrap();
        let receipt = confirm(&store, &proposal).await.unwrap();
        assert!(receipt.conflict, "an edited note must surface a conflict");
        assert_eq!(
            receipt.error.as_ref().map(|error| error.code.as_str()),
            Some("FILE_CONFLICT")
        );
        assert_eq!(
            std::fs::read(&note).unwrap(),
            edited.to_vec(),
            "the user's bytes are preserved byte-for-byte"
        );
        assert!(
            store.list_report_files().await.unwrap().is_empty(),
            "a conflict records no ownership"
        );
    }

    #[tokio::test]
    async fn create_project_note_rejects_reserved_slug_names() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join("vault");
        let store = store_with_folder(&folder).await;
        // `con.md` is the console device, not a file: every reserved DOS name is
        // refused by the shared create core, and nothing is created.
        for slug in RESERVED_SLUGS {
            let error = create_note(&store, slug).await.unwrap_err();
            assert_eq!(error.code, "INVALID_CONFIG", "{slug}: {}", error.message);
            assert!(
                error.message.contains("reserved"),
                "{slug} must fail for being reserved: {}",
                error.message
            );
            assert!(
                project_notes(&folder).unwrap().is_empty(),
                "{slug} must not create a note"
            );
        }
        // An upper-case device name never reaches the denylist: the slug charset
        // refuses it first, and nothing is created either way.
        assert_eq!(
            create_note(&store, "CON").await.unwrap_err().code,
            "INVALID_CONFIG"
        );
        assert!(project_notes(&folder).unwrap().is_empty());
        // Near-miss names are ordinary slugs: `console` and `com10` merely start
        // with a reserved prefix and must not be rejected by the denylist.
        assert!(valid_slug("console"));
        assert!(valid_slug("com10"));
        assert!(valid_slug("lpt10"));
        // `COM0`/`LPT0` are absent from Microsoft's reserved-name list, so the
        // denylist must not widen beyond COM1–COM9/LPT1–LPT9.
        assert!(valid_slug("com0"));
        assert!(valid_slug("lpt0"));
        // A normal slug still works, so the denylist is not a blanket refusal.
        assert_eq!(create_note(&store, "console").await.unwrap().count, 1);
    }

    #[tokio::test]
    async fn confirm_refuses_a_forged_or_stale_note_target() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join("vault");
        let store = store_with_folder(&folder).await;
        let note_dir = folder.join("ScreenSearch").join("Projects");
        std::fs::create_dir_all(&note_dir).unwrap();
        let note = note_dir.join("launch.md");
        std::fs::write(&note, "").unwrap();
        let markdown = "## Explicitly evidenced decisions\n\n- Adopt the weekly cadence\n";
        let run = run_fixture(ReportRunKind::Daily, markdown);
        store.create_report_run(run.clone()).await.unwrap();
        let selection = PromotionSelection {
            run_id: run.run_id.clone(),
            items: vec![PromotionItem {
                section: PromotionSection::Decisions,
                text: "Adopt the weekly cadence".into(),
            }],
        };
        let proposal = prepare(&store, &selection, 1_760_000_000_000)
            .await
            .unwrap();
        let ghost = note_dir.join("ghost.md");
        // A forged proposal that drops the hash and names an absent note must not
        // reach the writer: its (None, None) case would create the file.
        let mut forged = proposal.clone();
        forged.note_path = Some(path_string(&ghost));
        forged.note_hash = None;
        let error = confirm(&store, &forged).await.unwrap_err();
        assert_eq!(error.code, "INVALID_CONFIG");
        assert!(
            !ghost.exists(),
            "confirm must never invent the note it writes to"
        );
        assert_eq!(std::fs::read(&note).unwrap(), Vec::<u8>::new());
        assert!(store.list_report_files().await.unwrap().is_empty());
        // A stale path with a plausible hash is the documented conflict receipt: no
        // write, the real note untouched, no ownership recorded.
        let mut stale = proposal.clone();
        stale.note_path = Some(path_string(&ghost));
        stale.note_hash = Some(content_hash(b"anything"));
        let receipt = confirm(&store, &stale).await.unwrap();
        assert!(receipt.conflict);
        assert_eq!(
            receipt.error.as_ref().map(|error| error.code.as_str()),
            Some("FILE_CONFLICT")
        );
        assert_eq!(
            receipt.path,
            path_string(&note),
            "the receipt names the note the app resolved"
        );
        assert!(!ghost.exists());
        assert_eq!(std::fs::read(&note).unwrap(), Vec::<u8>::new());
        assert!(store.list_report_files().await.unwrap().is_empty());
        // An honest delete race (zero notes now) is an explicit error, never a
        // create: the app does not put the note back.
        std::fs::remove_file(&note).unwrap();
        assert_eq!(
            confirm(&store, &proposal).await.unwrap_err().code,
            "NOT_FOUND"
        );
        assert!(!note.exists(), "confirm must not recreate the note");
    }

    #[tokio::test]
    async fn duplicate_selected_items_are_all_promoted() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join("vault");
        let store = store_with_folder(&folder).await;
        let note_dir = folder.join("ScreenSearch").join("Projects");
        std::fs::create_dir_all(&note_dir).unwrap();
        let note = note_dir.join("launch.md");
        std::fs::write(&note, "").unwrap();
        // The report legitimately repeats a bullet; the selection is item-level, so
        // ticking both entries promotes both lines in selection order.
        let markdown = "## Explicitly evidenced decisions\n\n- Repeat the same bullet\n- Repeat the same bullet\n";
        let run = run_fixture(ReportRunKind::Daily, markdown);
        store.create_report_run(run.clone()).await.unwrap();
        let item = PromotionItem {
            section: PromotionSection::Decisions,
            text: "Repeat the same bullet".into(),
        };
        let selection = PromotionSelection {
            run_id: run.run_id.clone(),
            items: vec![item.clone(), item],
        };
        let proposal = prepare(&store, &selection, 1_760_000_000_000)
            .await
            .unwrap();
        assert_eq!(
            proposal.entries[0].items,
            vec![
                "Repeat the same bullet".to_string(),
                "Repeat the same bullet".to_string()
            ],
            "the preview keeps the multiplicity the user selected"
        );
        confirm(&store, &proposal).await.unwrap();
        let written = std::fs::read_to_string(&note).unwrap();
        assert_eq!(
            written.matches("- Repeat the same bullet").count(),
            2,
            "both selected lines are written: {written}"
        );
    }

    #[tokio::test]
    async fn excess_duplicate_selected_items_are_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join("vault");
        let store = store_with_folder(&folder).await;
        let note_dir = folder.join("ScreenSearch").join("Projects");
        std::fs::create_dir_all(&note_dir).unwrap();
        let note = note_dir.join("launch.md");
        std::fs::write(&note, "").unwrap();
        // The report contains one occurrence; selecting the same text twice must
        // fail rather than fabricate a second persisted bullet.
        let markdown = "## Explicitly evidenced decisions\n\n- One persisted copy\n";
        let run = run_fixture(ReportRunKind::Daily, markdown);
        store.create_report_run(run.clone()).await.unwrap();
        let item = PromotionItem {
            section: PromotionSection::Decisions,
            text: "One persisted copy".into(),
        };
        let selection = PromotionSelection {
            run_id: run.run_id.clone(),
            items: vec![item.clone(), item],
        };
        let error = prepare(&store, &selection, 1_760_000_000_000)
            .await
            .unwrap_err();
        assert_eq!(error.code, "INVALID_CONFIG", "{}", error.message);
        assert!(
            error
                .message
                .contains("more times than the saved report contains"),
            "the rejection must name the multiplicity violation: {}",
            error.message
        );
        assert_eq!(std::fs::read(&note).unwrap(), Vec::<u8>::new());
        assert!(store.list_report_files().await.unwrap().is_empty());
    }

    const CITED_REPORT: &str = "## Estimated time on screen\n\nTime is estimated from the gaps between captures.\n\n| App | Window | Estimated time | First seen | Last seen |\n|---|---|---|---|---|\n| Code | main.rs | 1 h 05 min | 09:12 | 11:40 |\n\n## Activity\n\n- 09:12: Fixed the parser in main.rs [frame 101]\n- Same line\n\n## Possible decisions and follow-ups\n\n- 10:05: Keep the old format (\"we keep the old format for now\") [frame 102]\n- Same line\n\n2 lines were removed because their source could not be checked.\n";

    fn log_selection(texts: &[&str]) -> PromotionSelection {
        PromotionSelection {
            run_id: "run-fixture".into(),
            items: texts
                .iter()
                .map(|text| PromotionItem {
                    section: PromotionSection::Log,
                    text: (*text).into(),
                })
                .collect(),
        }
    }

    #[tokio::test]
    async fn possible_items_are_promoted_under_the_note_log() {
        // `03 §8e`: the single item list does not say which kind an item is, so its lines
        // go to `## Log`, in the same entry as selected Activity lines.
        for kind in [ReportRunKind::Daily, ReportRunKind::WeeklySynthesis] {
            let dir = tempfile::tempdir().unwrap();
            let folder = dir.path().join("vault");
            let store = store_with_folder(&folder).await;
            let note = seed_note(&folder);
            store
                .create_report_run(run_fixture(kind, CITED_REPORT))
                .await
                .unwrap();
            let item =
                "10:05: Keep the old format (\"we keep the old format for now\") [frame 102]";
            let selection =
                log_selection(&["09:12: Fixed the parser in main.rs [frame 101]", item]);
            let proposal = prepare(&store, &selection, 1_760_000_000_000)
                .await
                .unwrap();
            assert_eq!(proposal.entries.len(), 1);
            assert_eq!(proposal.entries[0].section, PromotionSection::Log);
            confirm(&store, &proposal).await.unwrap();
            let written = std::fs::read_to_string(&note).unwrap();
            assert!(written.starts_with("## Log\n"), "{written}");
            assert_eq!(written.matches("### ").count(), 1);
            assert!(written.contains(&format!("- {item}\n")));
        }
    }

    #[test]
    fn log_selection_counts_copies_over_both_source_headings() {
        let run = run_fixture(ReportRunKind::Daily, CITED_REPORT);
        let result = run.result.unwrap();
        let build = |texts: &[&str]| {
            build_entries(&result, &log_selection(texts), "2026-10-12", "Source: x.")
        };
        let blocks = build(&["Same line", "Same line"]).ok().unwrap();
        assert_eq!(blocks[0].items.len(), 2);
        let error = build(&["Same line", "Same line", "Same line"])
            .err()
            .unwrap();
        assert!(
            error
                .message
                .contains("more times than the saved report contains"),
            "{}",
            error.message
        );
        // The computed section and the removed-lines sentence are never items.
        for text in [
            "| Code | main.rs | 1 h 05 min | 09:12 | 11:40 |",
            "Code",
            "2 lines were removed because their source could not be checked.",
        ] {
            let error = build(&[text]).err().unwrap();
            assert!(
                error.message.contains("no longer a bullet"),
                "{}",
                error.message
            );
        }
        // The new list feeds the log only, never the three old targets.
        let mut wrong = log_selection(&["Same line"]);
        wrong.items[0].section = PromotionSection::Decisions;
        assert!(build_entries(&result, &wrong, "2026-10-12", "Source: x.").is_err());
    }

    #[test]
    fn reports_with_the_three_old_headings_promote_as_before() {
        let markdown = "## Activity\n\n- did\n\n## Explicitly evidenced decisions\n\n- chose\n\n## Open questions\n\n- asked\n\n## Next steps\n\n- plan\n";
        let result = run_fixture(ReportRunKind::WeeklySynthesis, markdown)
            .result
            .unwrap();
        let selection = PromotionSelection {
            run_id: "run-fixture".into(),
            items: [
                (PromotionSection::Log, "did"),
                (PromotionSection::NextSteps, "plan"),
                (PromotionSection::OpenQuestions, "asked"),
                (PromotionSection::Decisions, "chose"),
            ]
            .into_iter()
            .map(|(section, text)| PromotionItem {
                section,
                text: text.into(),
            })
            .collect(),
        };
        let blocks = build_entries(&result, &selection, "2026-10-12", "Source: x.")
            .ok()
            .unwrap();
        let built: Vec<(&str, &str)> = blocks
            .iter()
            .map(|block| (block.target, block.block.as_str()))
            .collect();
        assert_eq!(
            built,
            vec![
                ("Decisions", "### 2026-10-12\n\n- chose\n\n*Source: x.*"),
                (
                    "Open questions",
                    "### 2026-10-12\n\n- asked\n\n*Source: x.*"
                ),
                ("Next steps", "### 2026-10-12\n\n- plan\n\n*Source: x.*"),
                ("Log", "### 2026-10-12\n\n- did\n\n*Source: x.*"),
            ]
        );
    }

    #[test]
    fn section_bullets_ignores_fenced_headings_and_short_or_mismatched_closers() {
        // ```` opens a four-backtick fence; the three-backtick line inside is
        // content, not a close, so the heading and bullet stay fenced.
        let markdown = "## Activity\n\n- first\n\n````text\n## Explicitly evidenced decisions\n- fenced fake\n```\n- still fenced\n````\n\n- last\n\n## Explicitly evidenced decisions\n\n- real decision\n";
        assert_eq!(
            section_bullets(markdown, "Activity"),
            vec!["first".to_string(), "last".to_string()]
        );
        assert_eq!(
            section_bullets(markdown, "Explicitly evidenced decisions"),
            vec!["real decision".to_string()]
        );
        // A `~~~` fence is not closed by a ``` marker, regardless of length.
        let mismatched = "## Activity\n\n~~~\n## Explicitly evidenced decisions\n- fake\n```\n- still fenced\n~~~\n\n- last\n";
        assert_eq!(
            section_bullets(mismatched, "Activity"),
            vec!["last".to_string()],
            "the mismatched closer must not end the fence"
        );
        assert!(section_bullets(mismatched, "Explicitly evidenced decisions").is_empty());
    }

    #[tokio::test]
    async fn ownership_blocks_prepare_after_a_user_edit() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join("vault");
        let store = store_with_folder(&folder).await;
        let note_dir = folder.join("ScreenSearch").join("Projects");
        std::fs::create_dir_all(&note_dir).unwrap();
        let note = note_dir.join("launch.md");
        std::fs::write(&note, "").unwrap();
        let markdown = "## Explicitly evidenced decisions\n\n- Adopt the weekly cadence\n";
        let run = run_fixture(ReportRunKind::Daily, markdown);
        store.create_report_run(run.clone()).await.unwrap();
        let selection = PromotionSelection {
            run_id: run.run_id.clone(),
            items: vec![PromotionItem {
                section: PromotionSection::Decisions,
                text: "Adopt the weekly cadence".into(),
            }],
        };
        let at = 1_760_000_000_000;
        // No ownership row yet: the first promotion legitimately adopts the note.
        let first = prepare(&store, &selection, at).await.unwrap();
        assert_eq!(
            first.note_hash.as_deref(),
            Some(content_hash(b"").as_str()),
            "the unowned note's live bytes are the adoption hash"
        );
        let receipt = confirm(&store, &first).await.unwrap();
        assert!(!receipt.conflict);
        let row = store
            .get_report_file(&note_identity(&note))
            .await
            .unwrap()
            .expect("the first promotion records ownership");
        assert_eq!(row.source_id, run.source_id);
        assert_eq!(Some(row.hash.clone()), receipt.hash);
        let written = std::fs::read(&note).unwrap();
        // A user edit before the next prepare: fail closed, leave bytes and row
        // exactly as they were, and never adopt the edited bytes.
        let edited = format!("{}\n- my own line\n", String::from_utf8_lossy(&written));
        std::fs::write(&note, edited.as_bytes()).unwrap();
        let error = prepare(&store, &selection, at).await.unwrap_err();
        assert_eq!(error.code, "FILE_CONFLICT", "{}", error.message);
        assert_eq!(std::fs::read(&note).unwrap(), edited.as_bytes().to_vec());
        assert_eq!(
            store
                .get_report_file(&note_identity(&note))
                .await
                .unwrap()
                .unwrap(),
            row,
            "a rejected prepare must not rewrite ownership"
        );
    }

    #[tokio::test]
    async fn ownership_blocks_confirm_after_an_edit_or_forged_hash() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join("vault");
        let store = store_with_folder(&folder).await;
        let note_dir = folder.join("ScreenSearch").join("Projects");
        std::fs::create_dir_all(&note_dir).unwrap();
        let note = note_dir.join("launch.md");
        std::fs::write(&note, "").unwrap();
        let markdown = "## Explicitly evidenced decisions\n\n- Adopt the weekly cadence\n";
        let run = run_fixture(ReportRunKind::Daily, markdown);
        store.create_report_run(run.clone()).await.unwrap();
        let selection = PromotionSelection {
            run_id: run.run_id.clone(),
            items: vec![PromotionItem {
                section: PromotionSection::Decisions,
                text: "Adopt the weekly cadence".into(),
            }],
        };
        let at = 1_760_000_000_000;
        confirm(&store, &prepare(&store, &selection, at).await.unwrap())
            .await
            .unwrap();
        let row = store
            .get_report_file(&note_identity(&note))
            .await
            .unwrap()
            .unwrap();
        let untouched = std::fs::read(&note).unwrap();
        // The note is owned and unchanged: prepare is allowed.
        let proposal = prepare(&store, &selection, at).await.unwrap();
        let edited = format!("{}\n- my own line\n", String::from_utf8_lossy(&untouched));
        std::fs::write(&note, edited.as_bytes()).unwrap();
        // An edit between prepare and confirm conflicts even though the proposal's
        // selection-time hash is honest.
        let receipt = confirm(&store, &proposal).await.unwrap();
        assert!(receipt.conflict);
        assert_eq!(
            receipt.error.as_ref().map(|error| error.code.as_str()),
            Some("FILE_CONFLICT")
        );
        assert_eq!(std::fs::read(&note).unwrap(), edited.as_bytes().to_vec());
        assert_eq!(
            store
                .get_report_file(&note_identity(&note))
                .await
                .unwrap()
                .unwrap(),
            row
        );
        // A forged proposal that presents the edited bytes' hash still loses: the
        // persisted row's hash must match the live bytes too.
        let mut forged = proposal.clone();
        forged.note_hash = Some(content_hash(edited.as_bytes()));
        let receipt = confirm(&store, &forged).await.unwrap();
        assert!(
            receipt.conflict,
            "a client-supplied matching hash cannot bypass the ownership row"
        );
        assert_eq!(
            receipt.error.as_ref().map(|error| error.code.as_str()),
            Some("FILE_CONFLICT")
        );
        assert_eq!(std::fs::read(&note).unwrap(), edited.as_bytes().to_vec());
        assert_eq!(
            store
                .get_report_file(&note_identity(&note))
                .await
                .unwrap()
                .unwrap(),
            row,
            "a forged confirm must not replace the ownership row"
        );
    }

    #[tokio::test]
    async fn ownership_requires_same_source_and_allows_a_new_run() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join("vault");
        let store = store_with_folder(&folder).await;
        let note_dir = folder.join("ScreenSearch").join("Projects");
        std::fs::create_dir_all(&note_dir).unwrap();
        let note = note_dir.join("launch.md");
        std::fs::write(&note, "").unwrap();
        let markdown = "## Explicitly evidenced decisions\n\n- Adopt the weekly cadence\n";
        let first_run = run_fixture(ReportRunKind::Daily, markdown);
        store.create_report_run(first_run.clone()).await.unwrap();
        let item = PromotionItem {
            section: PromotionSection::Decisions,
            text: "Adopt the weekly cadence".into(),
        };
        let first_selection = PromotionSelection {
            run_id: first_run.run_id.clone(),
            items: vec![item.clone()],
        };
        let at = 1_760_000_000_000;
        confirm(
            &store,
            &prepare(&store, &first_selection, at).await.unwrap(),
        )
        .await
        .unwrap();
        // A new run from the SAME source may append to the unchanged owned note;
        // source identity, not run identity, is the ownership boundary.
        let mut second_run = run_fixture(ReportRunKind::Daily, markdown);
        second_run.run_id = "run-second".into();
        store.create_report_run(second_run.clone()).await.unwrap();
        let second_selection = PromotionSelection {
            run_id: second_run.run_id.clone(),
            items: vec![item],
        };
        let proposal = prepare(&store, &second_selection, at).await.unwrap();
        let receipt = confirm(&store, &proposal).await.unwrap();
        assert!(!receipt.conflict);
        let row_after_second = store
            .get_report_file(&note_identity(&note))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(row_after_second.source_id, second_run.source_id);
        assert_eq!(row_after_second.run_id, second_run.run_id);
        assert_eq!(
            Some(row_after_second.hash.clone()),
            receipt.hash,
            "the row follows the latest successful run"
        );
        let bytes_after_second = std::fs::read(&note).unwrap();
        // A different source can neither prepare nor forge a confirm against the
        // note the first source owns.
        let mut foreign_run = run_fixture(ReportRunKind::Daily, markdown);
        foreign_run.run_id = "run-foreign".into();
        foreign_run.source_id = "source-foreign".into();
        store.create_report_run(foreign_run.clone()).await.unwrap();
        let foreign_selection = PromotionSelection {
            run_id: foreign_run.run_id.clone(),
            items: vec![PromotionItem {
                section: PromotionSection::Decisions,
                text: "Adopt the weekly cadence".into(),
            }],
        };
        let error = prepare(&store, &foreign_selection, at).await.unwrap_err();
        assert_eq!(error.code, "FILE_CONFLICT", "{}", error.message);
        let mut forged = proposal.clone();
        forged.selection.run_id = foreign_run.run_id.clone();
        forged.run_id = foreign_run.run_id.clone();
        forged.note_hash = Some(row_after_second.hash.clone());
        let receipt = confirm(&store, &forged).await.unwrap();
        assert!(receipt.conflict, "another source must not take ownership");
        assert_eq!(std::fs::read(&note).unwrap(), bytes_after_second);
        assert_eq!(
            store
                .get_report_file(&note_identity(&note))
                .await
                .unwrap()
                .unwrap(),
            row_after_second,
            "the owner's row and bytes survive the foreign attempt"
        );
    }

    /// PR #139 review: the same physical note respelled (`C:/Vault` →
    /// `c:/vault/.`) must resolve to the row the first promotion wrote, so the
    /// app's own note never looks unowned — and a user edit made through that
    /// spelling must still conflict instead of being adopted.
    #[tokio::test]
    async fn respelled_folder_finds_the_ownership_row_and_still_conflicts() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join("Vault");
        let store = store_with_folder(&folder).await;
        let note = seed_note(&folder);
        let selection = seed_selection(&store).await;
        let at = 1_760_000_000_000;
        let first = prepare(&store, &selection, at).await.unwrap();
        assert!(!confirm(&store, &first).await.unwrap().conflict);
        let row = store
            .get_report_file(&note_identity(&note))
            .await
            .unwrap()
            .expect("the first promotion records ownership");

        // The same directory entry, respelled with a case change and a trailing
        // `.` component — both equivalent Windows spellings of one folder.
        let respelled = format!("{}/.", path_string(&folder).to_lowercase());
        let respelled_note = Path::new(&respelled)
            .join("ScreenSearch")
            .join("Projects")
            .join("launch.md");
        let respelled_target = NoteTarget::resolve(&respelled_note);
        assert_eq!(
            respelled_target.identity,
            note_identity(&note),
            "an equivalent spelling must resolve to one identity"
        );
        assert_ne!(
            respelled_target.path, respelled_target.identity,
            "the respelled spelling is not the key"
        );
        assert_eq!(
            store
                .get_report_file(&respelled_target.identity)
                .await
                .unwrap()
                .expect("the respelled note is found as owned"),
            row
        );
        // A verbatim (`\\?\`) spelling names the same file too.
        assert_eq!(
            note_identity(Path::new(&format!("\\\\?\\{}", note.to_string_lossy()))),
            note_identity(&note)
        );

        // Point the app at the respelled folder and edit the note through it.
        store
            .set_setting(
                OUTPUT_FOLDER,
                &serde_json::to_string(&Some(respelled.clone())).unwrap(),
            )
            .await
            .unwrap();
        let edited = format!(
            "{}\n- my own line\n",
            std::fs::read_to_string(&note).unwrap()
        );
        std::fs::write(&respelled_note, edited.as_bytes()).unwrap();
        let error = prepare(&store, &selection, at).await.unwrap_err();
        assert_eq!(error.code, "FILE_CONFLICT", "{}", error.message);
        assert_eq!(std::fs::read(&note).unwrap(), edited.as_bytes().to_vec());
        assert_eq!(
            store
                .get_report_file(&note_identity(&note))
                .await
                .unwrap()
                .unwrap(),
            row,
            "a rejected prepare must not rewrite the row"
        );
    }

    /// A row written before the identity existed is keyed by the forward-slash
    /// spelling. It still guards the note while that spelling is the one in use,
    /// and the hash comparison (not the key) is what refuses an edit.
    #[tokio::test]
    async fn spelling_keyed_row_still_guards_the_note_and_is_read_once_by_identity() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join("Vault");
        let note = seed_note(&folder);
        let lower = path_string(&folder).to_lowercase();
        let legacy_note = Path::new(&lower)
            .join("ScreenSearch")
            .join("Projects")
            .join("launch.md");
        assert_ne!(
            note_identity(&note),
            path_string(&legacy_note),
            "the fixture needs a spelling that differs from the canonical identity"
        );
        let store = store_with_folder(&folder).await;
        store
            .set_setting(OUTPUT_FOLDER, &serde_json::to_string(&Some(lower)).unwrap())
            .await
            .unwrap();
        store
            .save_report_file(ReportFileOwnership {
                path: path_string(&legacy_note),
                source_id: "source-fixture".into(),
                run_id: "run-fixture".into(),
                hash: content_hash(b""),
                updated_at: 1,
            })
            .await
            .unwrap();
        let selection = seed_selection(&store).await;
        let at = 1_760_000_000_000;
        // Same source, unchanged bytes: the legacy row is found through the
        // spelling key and the promotion proceeds.
        let proposal = prepare(&store, &selection, at).await.unwrap();
        assert_eq!(
            proposal.note_hash.as_deref(),
            Some(content_hash(b"").as_str())
        );
        assert!(!confirm(&store, &proposal).await.unwrap().conflict);
        // From here the note is covered by its identity row.
        assert!(store
            .get_report_file(&note_identity(&note))
            .await
            .unwrap()
            .is_some());
        std::fs::write(&note, b"my own text\n").unwrap();
        let error = prepare(&store, &selection, at).await.unwrap_err();
        assert_eq!(error.code, "FILE_CONFLICT", "{}", error.message);
    }

    /// The internal intent/receipt slot is keyed by the same identity: a retry
    /// issued after the folder was respelled is recognized as the promotion that
    /// already landed, instead of appending the selection a second time.
    #[tokio::test]
    async fn respelled_folder_finds_the_committed_receipt_without_appending() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join("Vault");
        let store = store_with_folder(&folder).await;
        let note = seed_note(&folder);
        let selection = seed_selection(&store).await;
        let at = 1_760_000_000_000;
        let proposal = prepare(&store, &selection, at).await.unwrap();
        let receipt = confirm(&store, &proposal).await.unwrap();
        assert!(!receipt.conflict);
        let written = std::fs::read(&note).unwrap();
        assert_eq!(
            String::from_utf8_lossy(&written)
                .matches("Adopt the weekly cadence")
                .count(),
            1
        );

        let respelled = format!("{}/.", path_string(&folder).to_lowercase());
        store
            .set_setting(
                OUTPUT_FOLDER,
                &serde_json::to_string(&Some(respelled)).unwrap(),
            )
            .await
            .unwrap();
        // Same proposal, same bytes, different folder spelling: the committed
        // receipt is found under the identity and reports the landed result.
        let retry = confirm(&store, &proposal).await.unwrap();
        assert!(!retry.conflict, "{:?}", retry.error);
        assert_eq!(retry.hash, receipt.hash);
        assert_eq!(
            std::fs::read(&note).unwrap(),
            written,
            "a retry through the respelled folder must not append again"
        );
    }

    /// A genuinely different note keeps its own identity and its own row: the
    /// normalization never lets one note inherit another's ownership.
    #[tokio::test]
    async fn different_project_notes_do_not_collide() {
        let dir = tempfile::tempdir().unwrap();
        let folder_a = dir.path().join("Vault");
        let folder_b = dir.path().join("Vault2");
        let note_a = seed_note(&folder_a);
        let note_b = seed_note(&folder_b);
        assert_ne!(note_identity(&note_a), note_identity(&note_b));
        let store = store_with_folder(&folder_a).await;
        let selection = seed_selection(&store).await;
        let at = 1_760_000_000_000;
        let first = prepare(&store, &selection, at).await.unwrap();
        assert!(!confirm(&store, &first).await.unwrap().conflict);
        assert!(
            store
                .get_report_file(&note_identity(&note_b))
                .await
                .unwrap()
                .is_none(),
            "another note's row must never be found for this one"
        );
        // The second note is a different file and is still unowned: it is
        // adoptable on its own first promotion, and keeps a separate row.
        store
            .set_setting(
                OUTPUT_FOLDER,
                &serde_json::to_string(&Some(path_string(&folder_b))).unwrap(),
            )
            .await
            .unwrap();
        let second = prepare(&store, &selection, at).await.unwrap();
        assert_eq!(
            second.note_hash.as_deref(),
            Some(content_hash(b"").as_str())
        );
        assert!(!confirm(&store, &second).await.unwrap().conflict);
        let mut rows = store
            .list_report_files()
            .await
            .unwrap()
            .into_iter()
            .map(|row| row.path)
            .collect::<Vec<_>>();
        rows.sort();
        assert_eq!(
            rows,
            vec![note_identity(&note_a), note_identity(&note_b)],
            "each note owns exactly one row"
        );
    }

    /// A note that does not resolve has no canonical identity: the fallback keeps
    /// the requested case (and does not resolve `..`) while removing separator and
    /// `.` noise. This is recorded in `specs/07_KNOWN_GAPS.md`; the pin here is the
    /// fallback's tested contract.
    #[test]
    fn unresolved_note_identity_falls_back_to_the_lexical_spelling() {
        let dir = tempfile::tempdir().unwrap();
        let parent = dir
            .path()
            .join("Vault")
            .join("ScreenSearch")
            .join("Projects");
        let missing = parent.join("launch.md");
        let identity = note_identity(&missing);
        assert_eq!(identity, identity_text(&path_string(&missing)));
        assert_eq!(
            note_identity(Path::new(&format!("{}/./launch.md", path_string(&parent)))),
            identity,
            "a `.` component is not part of the identity"
        );
        assert_eq!(
            note_identity(Path::new(&format!(
                "{}/launch.md",
                path_string(&parent).replace('/', "\\")
            ))),
            identity,
            "the separator style is not part of the identity"
        );
        assert_ne!(
            note_identity(Path::new(&format!(
                "{}/screensearch/projects/launch.md",
                path_string(&dir.path().join("Vault"))
            ))),
            identity,
            "no case folding is invented when there is no file to resolve"
        );
        assert_ne!(
            note_identity(Path::new(&format!(
                "{}/../Projects/launch.md",
                path_string(&parent)
            ))),
            identity,
            "`..` is not resolved lexically"
        );
    }

    #[tokio::test]
    async fn promotion_refuses_multiple_project_notes() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join("vault");
        let store = store_with_folder(&folder).await;
        let note_dir = folder.join("ScreenSearch").join("Projects");
        std::fs::create_dir_all(&note_dir).unwrap();
        let note = note_dir.join("launch.md");
        std::fs::write(&note, "").unwrap();
        let markdown = "## Explicitly evidenced decisions\n\n- Adopt the weekly cadence\n";
        let run = run_fixture(ReportRunKind::Daily, markdown);
        store.create_report_run(run.clone()).await.unwrap();
        let selection = PromotionSelection {
            run_id: run.run_id.clone(),
            items: vec![PromotionItem {
                section: PromotionSection::Decisions,
                text: "Adopt the weekly cadence".into(),
            }],
        };
        let at = 1_760_000_000_000;
        let proposal = prepare(&store, &selection, at).await.unwrap();
        let second = note_dir.join("second.md");
        std::fs::write(&second, "").unwrap();
        // The unsupported two-note state is explicit at both prepare and confirm;
        // neither call writes a note or records ownership.
        assert_eq!(
            prepare(&store, &selection, at).await.unwrap_err().code,
            "FILE_CONFLICT"
        );
        assert_eq!(
            confirm(&store, &proposal).await.unwrap_err().code,
            "FILE_CONFLICT"
        );
        assert_eq!(std::fs::read(&note).unwrap(), Vec::<u8>::new());
        assert_eq!(std::fs::read(&second).unwrap(), Vec::<u8>::new());
        assert!(store.list_report_files().await.unwrap().is_empty());
    }

    #[test]
    fn project_notes_skips_hidden_files_but_keeps_recovery_copies() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join("vault");
        let note_dir = folder.join("ScreenSearch").join("Projects");
        std::fs::create_dir_all(&note_dir).unwrap();
        let note = note_dir.join("launch.md");
        std::fs::write(&note, "").unwrap();
        // A hidden `.md` beside the note (an editor scratch file) is not a project
        // note: the scan still sees exactly one.
        std::fs::write(note_dir.join(".notes.md"), "").unwrap();
        let notes = project_notes(&folder).unwrap();
        assert_eq!(notes.len(), 1, "a hidden .md is not a note: {notes:?}");
        assert!(notes[0].ends_with("launch.md"), "the real note: {notes:?}");
        // An app recovery copy is the one dot-name that still counts: `07` makes a
        // retained recovery copy deliberately a second note.
        std::fs::write(note_dir.join(".screensearch-recovery-1234.md"), "").unwrap();
        let notes = project_notes(&folder).unwrap();
        assert_eq!(
            notes.len(),
            2,
            "a retained recovery copy counts as a second note: {notes:?}"
        );
    }

    #[tokio::test]
    async fn concurrent_create_project_note_yields_exactly_one_note() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join("vault");
        let store = store_with_folder(&folder).await;
        let (first, second) =
            tokio::join!(create_note(&store, "alpha"), create_note(&store, "beta"));
        assert_eq!(
            usize::from(first.is_ok()) + usize::from(second.is_ok()),
            1,
            "two concurrent creates cannot both win: {first:?} / {second:?}"
        );
        let loser = first.as_ref().err().or(second.as_ref().err()).unwrap();
        assert_eq!(loser.code, "FILE_CONFLICT");
        let notes = project_notes(&folder).unwrap();
        assert_eq!(notes.len(), 1, "exactly one note survives the race");
        let winner = first.as_ref().ok().or(second.as_ref().ok()).unwrap();
        assert_eq!(
            winner.path.as_deref(),
            Some(path_string(&notes[0]).as_str()),
            "the winner's status names the one note"
        );
    }

    #[tokio::test]
    async fn intent_persist_failure_leaves_note_and_ownership_untouched() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join("vault");
        let db = dir.path().join("memory.sqlite");
        let note = seed_note(&folder);
        let store = file_store_with_folder(&db, &folder).await;
        let selection = seed_selection(&store).await;
        let proposal = prepare(&store, &selection, 1_760_000_000_000)
            .await
            .unwrap();
        // Real SQLite fault: the pre-write intent cannot be inserted.
        sql(
            &db,
            r#"CREATE TRIGGER fail_intent_insert BEFORE INSERT ON settings
               WHEN NEW.key LIKE 'memory.promotion.pending.%'
               BEGIN SELECT RAISE(ABORT, 'injected intent failure'); END;"#,
        );
        let error = confirm(&store, &proposal).await.unwrap_err();
        assert_eq!(error.code, "STORE_ERROR");
        assert_eq!(
            std::fs::read(&note).unwrap(),
            Vec::<u8>::new(),
            "a pre-write persistence failure must not touch the note"
        );
        assert!(store.list_report_files().await.unwrap().is_empty());
        assert!(read_intent(&store, &NoteTarget::resolve(&note))
            .await
            .unwrap()
            .is_none());
    }

    #[tokio::test]
    async fn landed_append_with_failed_ownership_is_finished_by_a_retry_without_duplicate() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join("vault");
        let db = dir.path().join("memory.sqlite");
        let note = seed_note(&folder);
        let store = file_store_with_folder(&db, &folder).await;
        let selection = seed_selection(&store).await;
        let proposal = prepare(&store, &selection, 1_760_000_000_000)
            .await
            .unwrap();
        sql(
            &db,
            r#"CREATE TRIGGER fail_owner_write BEFORE INSERT ON report_files
               BEGIN SELECT RAISE(ABORT, 'injected ownership failure'); END;"#,
        );
        let error = confirm(&store, &proposal).await.unwrap_err();
        assert_eq!(error.code, "STORE_ERROR");
        let written = std::fs::read_to_string(&note).unwrap();
        assert_eq!(
            written.matches("Adopt the weekly cadence").count(),
            1,
            "the append itself landed once: {written}"
        );
        assert!(store.list_report_files().await.unwrap().is_empty());
        let pending = read_intent(&store, &NoteTarget::resolve(&note))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(pending.old_hash, proposal.note_hash.clone().unwrap());
        assert_eq!(pending.new_hash, content_hash(written.as_bytes()));
        assert_eq!(pending.run_id, proposal.run_id);
        // Restore the real store, then retry the exact confirmed proposal. The
        // intent proves the app's own bytes landed; recovery must finish the
        // ownership row instead of rejecting them or appending again.
        sql(&db, "DROP TRIGGER fail_owner_write;");
        let receipt = confirm(&store, &proposal).await.unwrap();
        assert!(!receipt.conflict);
        assert_eq!(receipt.hash.as_deref(), Some(pending.new_hash.as_str()));
        assert_eq!(std::fs::read_to_string(&note).unwrap(), written);
        assert_eq!(
            written.matches("Adopt the weekly cadence").count(),
            1,
            "the retry must not append the same selection twice"
        );
        let owner = store
            .get_report_file(&note_identity(&note))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(owner.hash, pending.new_hash);
        assert_eq!(owner.run_id, pending.run_id);
        let committed = read_receipt(&store, &NoteTarget::resolve(&note))
            .await
            .unwrap()
            .unwrap();
        assert!(
            committed.committed,
            "success leaves a last-receipt tombstone"
        );
    }

    #[tokio::test]
    async fn owned_note_recovers_after_append_when_ownership_update_fails() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join("vault");
        let db = dir.path().join("memory.sqlite");
        let note = seed_note(&folder);
        let identity = note_identity(&note);
        // Look the row up through a spelling that is deliberately NOT the key
        // (a case change plus a `.` component). Relying on the tempdir's own
        // spelling differing from its canonical form is what let this test pass
        // on a host where the two coincide and fail on one where they do not:
        // the identity lookup must be exercised, never assumed.
        let respelled_note = Path::new(&format!("{}/.", path_string(&folder).to_lowercase()))
            .join("ScreenSearch")
            .join("Projects")
            .join("launch.md");
        let respelled = NoteTarget::resolve(&respelled_note);
        assert_eq!(
            respelled.identity, identity,
            "an equivalent spelling must resolve to one identity"
        );
        assert_ne!(
            respelled.path, respelled.identity,
            "this test must exercise the identity lookup, not the spelling"
        );
        let store = file_store_with_folder(&db, &folder).await;
        let selection = seed_selection(&store).await;
        let first = prepare(&store, &selection, 1_760_000_000_000)
            .await
            .unwrap();
        assert!(!confirm(&store, &first).await.unwrap().conflict);
        let proposal = prepare(&store, &selection, 1_760_000_000_000)
            .await
            .unwrap();
        let old_owner = store
            .get_report_file(&respelled.identity)
            .await
            .unwrap()
            .unwrap();
        sql(
            &db,
            r#"CREATE TRIGGER fail_owner_write BEFORE INSERT ON report_files
               BEGIN SELECT RAISE(ABORT, 'injected ownership failure'); END;"#,
        );
        assert_eq!(
            confirm(&store, &proposal).await.unwrap_err().code,
            "STORE_ERROR"
        );
        let written = std::fs::read_to_string(&note).unwrap();
        assert_eq!(written.matches("Adopt the weekly cadence").count(), 2);
        assert_eq!(
            store
                .get_report_file(&respelled.identity)
                .await
                .unwrap()
                .unwrap()
                .hash,
            old_owner.hash
        );
        assert_ne!(old_owner.hash, content_hash(written.as_bytes()));
        sql(&db, "DROP TRIGGER fail_owner_write;");
        let retry = confirm(&store, &proposal).await.unwrap();
        assert!(!retry.conflict);
        assert_eq!(std::fs::read_to_string(&note).unwrap(), written);
        let preview = prepare(&store, &selection, 1_760_000_000_000)
            .await
            .unwrap();
        assert_eq!(preview.note_hash, retry.hash);
        assert_eq!(
            store
                .get_report_file(&respelled.identity)
                .await
                .unwrap()
                .unwrap()
                .hash,
            content_hash(written.as_bytes())
        );
    }

    #[tokio::test]
    async fn detached_confirmation_finishes_its_file_and_metadata() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join("vault");
        let note = seed_note(&folder);
        let store = Arc::new(store_with_folder(&folder).await);
        let selection = seed_selection(store.as_ref()).await;
        let proposal = prepare(store.as_ref(), &selection, 1_760_000_000_000)
            .await
            .unwrap();
        let held = NOTE_LOCK.lock().await;
        // This is the same owned task the IPC command awaits. Dropping its
        // response handle must not cancel confirmed work, even before it locks.
        drop(spawn_confirm(Arc::clone(&store), proposal));
        drop(held);
        let receipt = tokio::time::timeout(std::time::Duration::from_secs(10), async {
            loop {
                if let Some(receipt) = read_receipt(store.as_ref(), &NoteTarget::resolve(&note))
                    .await
                    .unwrap()
                {
                    break receipt;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("detached confirmation must finish its committed receipt");
        let _settled = NOTE_LOCK.lock().await;
        assert!(receipt.committed);
        let written = std::fs::read_to_string(&note).unwrap();
        assert_eq!(written.matches("Adopt the weekly cadence").count(), 1);
        assert_eq!(content_hash(written.as_bytes()), receipt.new_hash);
        assert_eq!(
            store
                .get_report_file(&note_identity(&note))
                .await
                .unwrap()
                .unwrap()
                .hash,
            receipt.new_hash
        );
    }

    #[tokio::test]
    async fn success_cleanup_failure_is_idempotent_and_does_not_block_prepare() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join("vault");
        let db = dir.path().join("memory.sqlite");
        let note = seed_note(&folder);
        let store = file_store_with_folder(&db, &folder).await;
        let selection = seed_selection(&store).await;
        let proposal = prepare(&store, &selection, 1_760_000_000_000)
            .await
            .unwrap();
        let (merged, new_hash) = merged_for(&store, &selection, &proposal).await;
        // The intent insert must work; only the later cleanup UPDATE fails.
        sql(
            &db,
            r#"CREATE TRIGGER fail_intent_clear BEFORE UPDATE ON settings
               WHEN NEW.key LIKE 'memory.promotion.pending.%'
               BEGIN SELECT RAISE(ABORT, 'injected cleanup failure'); END;"#,
        );
        let receipt = confirm(&store, &proposal).await.unwrap();
        assert!(!receipt.conflict);
        assert_eq!(receipt.hash.as_deref(), Some(new_hash.as_str()));
        assert_eq!(std::fs::read_to_string(&note).unwrap(), merged);
        assert_eq!(
            store
                .get_report_file(&note_identity(&note))
                .await
                .unwrap()
                .unwrap()
                .hash,
            new_hash
        );
        assert!(
            read_intent(&store, &NoteTarget::resolve(&note))
                .await
                .unwrap()
                .is_some(),
            "the failed cleanup leaves the intent for the idempotent next pass"
        );
        // A later preview repeats the same no-op reconciliation and still works.
        let next = prepare(&store, &selection, 1_760_000_000_000)
            .await
            .unwrap();
        assert_eq!(next.note_hash.as_deref(), Some(new_hash.as_str()));
        assert_eq!(std::fs::read_to_string(&note).unwrap(), merged);
    }

    #[tokio::test]
    async fn confirmed_write_interrupted_before_ownership_survives_a_restart() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join("vault");
        let db = dir.path().join("memory.sqlite");
        let note = seed_note(&folder);
        let store = file_store_with_folder(&db, &folder).await;
        let selection = seed_selection(&store).await;
        let proposal = prepare(&store, &selection, 1_760_000_000_000)
            .await
            .unwrap();
        let (merged, new_hash) = merged_for(&store, &selection, &proposal).await;
        write_intent(
            &store,
            &NoteTarget::resolve(&note),
            &PromotionIntent {
                path: path_string(&note),
                source_id: "source-fixture".into(),
                run_id: proposal.run_id.clone(),
                old_hash: proposal.note_hash.clone().unwrap(),
                new_hash: new_hash.clone(),
                fingerprint: promotion_fingerprint(&selection, &proposal.entry_date),
                committed: false,
            },
        )
        .await
        .unwrap();
        std::fs::write(&note, &merged).unwrap();
        drop(store);
        // A fresh store models the restart: the intent and note are durable.
        let store = SqliteStore::open_path(&db).unwrap();
        let receipt = confirm(&store, &proposal).await.unwrap();
        assert!(!receipt.conflict);
        assert_eq!(receipt.hash.as_deref(), Some(new_hash.as_str()));
        assert_eq!(std::fs::read_to_string(&note).unwrap(), merged);
        assert_eq!(
            store
                .get_report_file(&note_identity(&note))
                .await
                .unwrap()
                .unwrap()
                .hash,
            new_hash
        );
        assert!(
            read_receipt(&store, &NoteTarget::resolve(&note))
                .await
                .unwrap()
                .unwrap()
                .committed
        );
    }

    #[tokio::test]
    async fn stale_prewrite_intent_is_discarded_without_touching_the_note() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join("vault");
        let db = dir.path().join("memory.sqlite");
        let note = seed_note(&folder);
        let store = file_store_with_folder(&db, &folder).await;
        let selection = seed_selection(&store).await;
        let first = prepare(&store, &selection, 1_760_000_000_000)
            .await
            .unwrap();
        let old_hash = first.note_hash.clone().unwrap();
        write_intent(
            &store,
            &NoteTarget::resolve(&note),
            &PromotionIntent {
                path: path_string(&note),
                source_id: "source-fixture".into(),
                run_id: first.run_id.clone(),
                old_hash: old_hash.clone(),
                new_hash: content_hash(b"never installed"),
                fingerprint: promotion_fingerprint(&selection, &first.entry_date),
                committed: false,
            },
        )
        .await
        .unwrap();
        drop(store);
        let store = SqliteStore::open_path(&db).unwrap();
        let again = prepare(&store, &selection, 1_760_000_000_000)
            .await
            .unwrap();
        assert_eq!(again.note_hash.as_deref(), Some(old_hash.as_str()));
        assert_eq!(std::fs::read(&note).unwrap(), Vec::<u8>::new());
        assert!(store.list_report_files().await.unwrap().is_empty());
        assert!(read_intent(&store, &NoteTarget::resolve(&note))
            .await
            .unwrap()
            .is_none());
    }

    #[tokio::test]
    async fn unrelated_edit_after_a_landed_append_still_conflicts() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join("vault");
        let db = dir.path().join("memory.sqlite");
        let note = seed_note(&folder);
        let store = file_store_with_folder(&db, &folder).await;
        let selection = seed_selection(&store).await;
        let proposal = prepare(&store, &selection, 1_760_000_000_000)
            .await
            .unwrap();
        sql(
            &db,
            r#"CREATE TRIGGER fail_owner_write BEFORE INSERT ON report_files
               BEGIN SELECT RAISE(ABORT, 'injected ownership failure'); END;"#,
        );
        assert_eq!(
            confirm(&store, &proposal).await.unwrap_err().code,
            "STORE_ERROR"
        );
        sql(&db, "DROP TRIGGER fail_owner_write;");
        let written = std::fs::read_to_string(&note).unwrap();
        let edited = format!("{written}\n- my own line\n");
        std::fs::write(&note, &edited).unwrap();
        let error = prepare(&store, &selection, 1_760_000_000_000)
            .await
            .unwrap_err();
        assert_eq!(error.code, "FILE_CONFLICT");
        let receipt = confirm(&store, &proposal).await.unwrap();
        assert!(receipt.conflict, "a user edit must never be adopted");
        assert_eq!(std::fs::read_to_string(&note).unwrap(), edited);
        assert!(store.list_report_files().await.unwrap().is_empty());
        assert!(
            read_intent(&store, &NoteTarget::resolve(&note))
                .await
                .unwrap()
                .is_some(),
            "the unresolved edit keeps the evidence instead of guessing"
        );
    }

    #[tokio::test]
    async fn prepare_waits_for_the_writer_guard_before_reconciling() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join("vault");
        let note = seed_note(&folder);
        let store = Arc::new(store_with_folder(&folder).await);
        let selection = seed_selection(store.as_ref()).await;
        let proposal = prepare(store.as_ref(), &selection, 1_760_000_000_000)
            .await
            .unwrap();
        // Model a detached native writer that still owns NOTE_LOCK.
        let held = NOTE_LOCK.lock().await;
        let task_store = Arc::clone(&store);
        let task_selection = selection.clone();
        let mut task = tokio::spawn(async move {
            prepare(task_store.as_ref(), &task_selection, 1_760_000_000_000).await
        });
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(100), &mut task)
                .await
                .is_err(),
            "prepare must wait while the non-cancellable writer can still land"
        );
        let (merged, new_hash) = merged_for(store.as_ref(), &selection, &proposal).await;
        write_intent(
            store.as_ref(),
            &NoteTarget::resolve(&note),
            &PromotionIntent {
                path: path_string(&note),
                source_id: "source-fixture".into(),
                run_id: proposal.run_id.clone(),
                old_hash: proposal.note_hash.clone().unwrap(),
                new_hash: new_hash.clone(),
                fingerprint: promotion_fingerprint(&selection, &proposal.entry_date),
                committed: false,
            },
        )
        .await
        .unwrap();
        std::fs::write(&note, &merged).unwrap();
        drop(held);
        let prepared = tokio::time::timeout(std::time::Duration::from_secs(5), task)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(prepared.note_hash.as_deref(), Some(new_hash.as_str()));
        assert_eq!(
            store
                .get_report_file(&note_identity(&note))
                .await
                .unwrap()
                .unwrap()
                .hash,
            new_hash
        );
        assert!(
            read_receipt(store.as_ref(), &NoteTarget::resolve(&note))
                .await
                .unwrap()
                .unwrap()
                .committed
        );
    }

    #[tokio::test]
    async fn lost_success_response_retry_returns_the_committed_receipt_without_appending() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join("vault");
        let db = dir.path().join("memory.sqlite");
        let note = seed_note(&folder);
        let store = Arc::new(file_store_with_folder(&db, &folder).await);
        let selection = seed_selection(store.as_ref()).await;
        let proposal = prepare(store.as_ref(), &selection, 1_760_000_000_000)
            .await
            .unwrap();
        let first = owned_confirm(Arc::clone(&store), proposal.clone())
            .await
            .unwrap();
        assert!(!first.conflict);
        let written = std::fs::read_to_string(&note).unwrap();
        // The caller lost the first response; the same proposal is retried.
        let retry = owned_confirm(Arc::clone(&store), proposal).await.unwrap();
        assert!(!retry.conflict);
        assert_eq!(retry.hash, first.hash);
        assert_eq!(std::fs::read_to_string(&note).unwrap(), written);
        assert_eq!(written.matches("Adopt the weekly cadence").count(), 1);
    }

    #[tokio::test]
    async fn recovery_does_not_false_success_a_different_selection_or_date() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join("vault");
        let db = dir.path().join("memory.sqlite");
        let note = seed_note(&folder);
        let store = file_store_with_folder(&db, &folder).await;
        let selection = seed_selection(&store).await;
        let proposal = prepare(&store, &selection, 1_760_000_000_000)
            .await
            .unwrap();
        sql(
            &db,
            r#"CREATE TRIGGER fail_owner_write BEFORE INSERT ON report_files
               BEGIN SELECT RAISE(ABORT, 'injected ownership failure'); END;"#,
        );
        assert_eq!(
            confirm(&store, &proposal).await.unwrap_err().code,
            "STORE_ERROR"
        );
        sql(&db, "DROP TRIGGER fail_owner_write;");
        let written = std::fs::read_to_string(&note).unwrap();
        let mut different = proposal.clone();
        different.entry_date = "2026-10-13".into();
        let receipt = confirm(&store, &different).await.unwrap();
        assert!(
            receipt.conflict,
            "same old hash and run but a different date/selection must not inherit success"
        );
        assert_eq!(std::fs::read_to_string(&note).unwrap(), written);
        assert_eq!(written.matches("Adopt the weekly cadence").count(), 1);
    }

    #[tokio::test]
    async fn switching_output_folder_keeps_the_other_target_intent_recoverable() {
        let dir = tempfile::tempdir().unwrap();
        let folder_a = dir.path().join("vault-a");
        let folder_b = dir.path().join("vault-b");
        let db = dir.path().join("memory.sqlite");
        let note_a = seed_note(&folder_a);
        seed_note(&folder_b);
        let store = file_store_with_folder(&db, &folder_a).await;
        let selection = seed_selection(&store).await;
        let proposal_a = prepare(&store, &selection, 1_760_000_000_000)
            .await
            .unwrap();
        let (merged_a, new_a) = merged_for(&store, &selection, &proposal_a).await;
        write_intent(
            &store,
            &NoteTarget::resolve(&note_a),
            &PromotionIntent {
                path: path_string(&note_a),
                source_id: "source-fixture".into(),
                run_id: proposal_a.run_id.clone(),
                old_hash: proposal_a.note_hash.clone().unwrap(),
                new_hash: new_a.clone(),
                fingerprint: promotion_fingerprint(&selection, &proposal_a.entry_date),
                committed: false,
            },
        )
        .await
        .unwrap();
        std::fs::write(&note_a, &merged_a).unwrap();
        // Switch to another folder and confirm a new promotion there. It must
        // not overwrite the unresolved intent for the first exact target.
        store
            .set_setting(
                OUTPUT_FOLDER,
                &serde_json::to_string(&Some(path_string(&folder_b))).unwrap(),
            )
            .await
            .unwrap();
        let proposal_b = prepare(&store, &selection, 1_760_000_000_000)
            .await
            .unwrap();
        assert!(!confirm(&store, &proposal_b).await.unwrap().conflict);
        let pending_a = read_intent(&store, &NoteTarget::resolve(&note_a))
            .await
            .unwrap()
            .unwrap();
        assert!(!pending_a.committed);
        // Return to the first folder: the original intent still recovers.
        store
            .set_setting(
                OUTPUT_FOLDER,
                &serde_json::to_string(&Some(path_string(&folder_a))).unwrap(),
            )
            .await
            .unwrap();
        let receipt = confirm(&store, &proposal_a).await.unwrap();
        assert!(!receipt.conflict);
        assert_eq!(receipt.hash.as_deref(), Some(new_a.as_str()));
        assert_eq!(std::fs::read_to_string(&note_a).unwrap(), merged_a);
        assert_eq!(
            store
                .get_report_file(&note_identity(&note_a))
                .await
                .unwrap()
                .unwrap()
                .hash,
            new_a
        );
    }

    #[tokio::test]
    async fn confirmed_intent_recovers_before_a_pruned_source_run_is_loaded() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join("vault");
        let db = dir.path().join("memory.sqlite");
        let note = seed_note(&folder);
        let store = file_store_with_folder(&db, &folder).await;
        let selection = PromotionSelection {
            run_id: "pruned-run".into(),
            items: vec![PromotionItem {
                section: PromotionSection::Decisions,
                text: "Already promoted".into(),
            }],
        };
        let proposal = PromotionProposal {
            selection: selection.clone(),
            run_id: selection.run_id.clone(),
            note_path: Some(path_string(&note)),
            note_exists: true,
            note_hash: Some(content_hash(b"")),
            entry_date: "2026-10-12".into(),
            entries: vec![],
        };
        let landed = "# Launch\n\n## Decisions\n\n### 2026-10-12\n\n- Already promoted\n";
        let landed_hash = content_hash(landed.as_bytes());
        write_intent(
            &store,
            &NoteTarget::resolve(&note),
            &PromotionIntent {
                path: path_string(&note),
                source_id: "source-fixture".into(),
                run_id: selection.run_id.clone(),
                old_hash: content_hash(b""),
                new_hash: landed_hash.clone(),
                fingerprint: promotion_fingerprint(&selection, &proposal.entry_date),
                committed: false,
            },
        )
        .await
        .unwrap();
        std::fs::write(&note, landed).unwrap();
        // No report_runs row exists: only the durable intent can settle this.
        let receipt = confirm(&store, &proposal).await.unwrap();
        assert!(!receipt.conflict);
        assert_eq!(receipt.hash.as_deref(), Some(landed_hash.as_str()));
        assert_eq!(std::fs::read_to_string(&note).unwrap(), landed);
        assert_eq!(
            store
                .get_report_file(&note_identity(&note))
                .await
                .unwrap()
                .unwrap()
                .hash,
            landed_hash
        );
    }

    #[cfg(windows)]
    /// The settled state `write_owned` leaves on a concurrent swap: the note
    /// holds this promotion's bytes, the version the swap put there sits in the
    /// recovery copy, and the writer reports a conflict. Real files, real store.
    async fn swap_fixture(
        live_is_promotion: bool,
    ) -> (
        tempfile::TempDir,
        SqliteStore,
        PathBuf,
        PathBuf,
        PromotionIntent,
        String,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join("vault");
        let note = seed_note(&folder);
        let store = store_with_folder(&folder).await;
        let selection = seed_selection(&store).await;
        let proposal = prepare(&store, &selection, 1_760_000_000_000)
            .await
            .unwrap();
        let (merged, new_hash) = merged_for(&store, &selection, &proposal).await;
        let intent = PromotionIntent {
            path: path_string(&note),
            source_id: "source-fixture".into(),
            run_id: proposal.run_id.clone(),
            old_hash: proposal.note_hash.clone().unwrap(),
            new_hash,
            fingerprint: promotion_fingerprint(&selection, &proposal.entry_date),
            committed: false,
        };
        write_intent(&store, &NoteTarget::resolve(&note), &intent)
            .await
            .unwrap();
        let recovery = note.with_file_name(".screensearch-recovery-swap.md");
        let edit = "edited in another program during the promotion\n".to_string();
        if live_is_promotion {
            // ReplaceFileW installed the promotion over the swapped-in edit.
            std::fs::write(&note, &merged).unwrap();
            std::fs::write(&recovery, &edit).unwrap();
        } else {
            // Another writer replaced the installed promotion again.
            std::fs::write(&note, &edit).unwrap();
            std::fs::write(&recovery, "").unwrap();
        }
        (dir, store, note, recovery, intent, edit)
    }

    #[tokio::test]
    async fn writer_conflict_after_install_reports_the_append_and_records_it() {
        let (_dir, store, note, recovery, intent, edit) = swap_fixture(true).await;
        let merged = std::fs::read_to_string(&note).unwrap();
        let receipt = settle_conflict(
            &store,
            &NoteTarget::resolve(&note),
            &intent,
            WriteFailure {
                message: "note changed during replacement; original retained in recovery copy"
                    .into(),
                conflict: true,
                recovery_path: Some(path_string(&recovery)),
            },
        )
        .await
        .unwrap();
        assert_eq!(
            receipt.hash.as_deref(),
            Some(intent.new_hash.as_str()),
            "an installed append must never be reported as nothing written"
        );
        assert!(receipt.conflict);
        assert_eq!(receipt.error.as_ref().unwrap().code, "FILE_CONFLICT");
        assert_eq!(
            receipt.recovery_path.as_deref(),
            Some(path_string(&recovery).as_str())
        );
        // Ownership agrees with the disk now, not on a later silent reconcile.
        let owner = store
            .get_report_file(&note_identity(&note))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(owner.hash, intent.new_hash);
        assert_eq!(owner.run_id, intent.run_id);
        assert!(read_intent(&store, &NoteTarget::resolve(&note))
            .await
            .unwrap()
            .is_none());
        assert!(
            read_receipt(&store, &NoteTarget::resolve(&note))
                .await
                .unwrap()
                .unwrap()
                .committed
        );
        // Nothing was deleted or rewritten: the edit survives in the copy.
        assert_eq!(std::fs::read_to_string(&note).unwrap(), merged);
        assert_eq!(std::fs::read_to_string(&recovery).unwrap(), edit);
    }

    #[tokio::test]
    async fn writer_conflict_without_the_append_installed_appends_nothing() {
        let (_dir, store, note, recovery, intent, edit) = swap_fixture(false).await;
        let receipt = settle_conflict(
            &store,
            &NoteTarget::resolve(&note),
            &intent,
            WriteFailure {
                message: "note changed during installation; inspect the destination and retained recovery copy".into(),
                conflict: true,
                recovery_path: Some(path_string(&recovery)),
            },
        )
        .await
        .unwrap();
        assert_eq!(
            receipt.hash, None,
            "the live note does not hold this promotion"
        );
        assert!(receipt.conflict);
        assert_eq!(
            receipt.recovery_path.as_deref(),
            Some(path_string(&recovery).as_str())
        );
        assert!(
            store
                .get_report_file(&note_identity(&note))
                .await
                .unwrap()
                .is_none(),
            "bytes the app did not write are never adopted"
        );
        let pending = read_intent(&store, &NoteTarget::resolve(&note))
            .await
            .unwrap()
            .unwrap();
        assert!(
            !pending.committed,
            "the next call still decides from settled bytes"
        );
        assert_eq!(std::fs::read_to_string(&note).unwrap(), edit);
    }

    #[tokio::test]
    async fn create_project_note_rejects_a_junction_without_external_mutation() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join("vault");
        let external = dir.path().join("outside");
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::create_dir_all(&external).unwrap();
        std::fs::write(external.join("keep.txt"), "untouched").unwrap();
        let link = folder.join("ScreenSearch");
        let status = std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(&link)
            .arg(&external)
            .status()
            .unwrap();
        assert!(
            status.success(),
            "the regression needs a real junction, not a skipped test"
        );
        let store = store_with_folder(&folder).await;
        let error = create_note(&store, "launch").await.unwrap_err();
        assert_eq!(error.code, "FILE_CONFLICT");
        assert!(
            !external.join("Projects").exists(),
            "the absent Projects directory must not be created through the junction"
        );
        assert_eq!(
            std::fs::read(external.join("keep.txt")).unwrap(),
            b"untouched"
        );
        assert!(project_notes(&folder).unwrap().is_empty());
    }

    /// Text on an invented screen that the fake model quotes as proof of its item. It must
    /// reach the saved report and the project note, and never a Telegram digest (`03 §8d`).
    const SCREEN_QUOTE: &str = "the kiosk posters still show the winter crossings";
    const ACTIVITY_WORDS: &str = "Rewrote the lamp blinking code for the harbour model";
    const ITEM_WORDS: &str = "Print new timetables for the pier";
    const MINUTE: i64 = 60_000;
    const DAY: i64 = 24 * 60 * MINUTE;

    /// Plays the local model in all three stages of the cited engine. The stage is known by a
    /// phrase of its system prompt; an unknown prompt fails the test instead of leaving an
    /// empty report behind. Counts the passes of each stage.
    #[derive(Default)]
    struct StagedModel {
        passes: std::sync::Mutex<[u32; 3]>,
    }

    #[async_trait::async_trait]
    impl AnswerProvider for StagedModel {
        async fn answer(
            &self,
            _query: &str,
            _context: &[RetrievedChunk],
            _opts: AnswerOpts,
            _tx: tokio::sync::mpsc::Sender<AnswerDelta>,
        ) -> anyhow::Result<()> {
            panic!("a memory report must use report passes");
        }

        async fn summarize_report_pass(
            &self,
            system: &str,
            _instruction: &str,
            context: &[RetrievedChunk],
            _pass: ReportPassOpts,
        ) -> anyhow::Result<(String, Vec<i64>)> {
            let (stage, reply) = if system.contains("You take notes") {
                let first = &context[0];
                let mut reply = format!("- [frame {}] worked in this window", first.frame_id);
                if let Some(chunk) = context.iter().find(|c| c.text.contains(SCREEN_QUOTE)) {
                    reply.push_str(&format!(
                        "\nNEXT [frame {}] {ITEM_WORDS} | \"{SCREEN_QUOTE}\"",
                        chunk.frame_id
                    ));
                }
                (0, reply)
            } else if system.contains("You write the activity part") {
                // One bullet about the first window only: the engine keeps the note of the other.
                let notes = &context[0].text;
                let at = notes.find("[frame ").expect("a note cites its frame");
                let end = at + notes[at..].find(']').unwrap() + 1;
                (1, format!("- {ACTIVITY_WORDS} {}", &notes[at..end]))
            } else if system.contains("You check candidate items") {
                (2, "1 TODO".to_string())
            } else {
                panic!("unknown report stage: {system}");
            };
            self.passes.lock().unwrap()[stage] += 1;
            Ok((reply, context.iter().map(|c| c.frame_id).collect()))
        }
    }

    /// Two windows long enough for a weekly table and a short one, on the morning of `day`.
    async fn seed_morning(store: &SqliteStore, day: i64) {
        for (from, minutes, app, title, text) in [
            (
                9 * 60,
                12,
                "Code",
                "harbour_lights.rs",
                "fn blink the lamps",
            ),
            (10 * 60, 9, "Browser", "Ferry | crossings", SCREEN_QUOTE),
            (11 * 60, 2, "Mail", "Inbox", "no new letters"),
        ] {
            for minute in from..from + minutes {
                let at = day + minute * MINUTE;
                let frame = store
                    .insert_frame(NewFrame {
                        captured_at: at,
                        monitor_index: 0,
                        width: 1920,
                        height: 1080,
                        image_path: format!("frames/{at}.jpg"),
                        content_hash: format!("h{at}"),
                        app_hint: Some(app.into()),
                        window_title: Some(title.into()),
                        browser_url: None,
                        capture_trigger: None,
                    })
                    .await
                    .unwrap();
                let ocr = OcrResult {
                    text: text.into(),
                    mean_confidence: -1.0,
                    engine: "test".into(),
                    spans: Vec::new(),
                };
                store.insert_ocr(frame, ocr).await.unwrap();
            }
        }
    }

    /// Stores a run the way `memory.rs` does (`save_execution`, `save_weekly_execution`; both
    /// are private there). Only a report without any limitation is covered: the leads of a
    /// PARTIAL one are `memory.rs` text and tested there.
    async fn save_as_the_app_does(
        store: &SqliteStore,
        mut run: ReportRun,
        out: ReportOutput,
        daily_run_ids: Vec<String>,
    ) -> ReportRun {
        let evidence = store.report_evidence(out.frame_ids.clone()).await.unwrap();
        let empty = out.mode == ReportMode::Empty;
        assert!(!out.truncated && evidence.missing_frame_ids.is_empty());
        assert!(empty || !out.no_cited_line);
        run.outcome = Some(if empty {
            ReportOutcome::NoData
        } else {
            ReportOutcome::Ok
        });
        run.result = Some(SavedReport {
            markdown: out.markdown,
            model: None,
            frame_ids: out.frame_ids,
            session_ids: evidence.session_ids,
            cited_frame_ids: out.cited_frame_ids,
            frames_sampled: out.frames_sampled,
            frames_summarized: out.frames_summarized,
            periods_total: out.periods_total,
            periods_covered: out.periods_covered,
            passes: out.passes,
            truncated: out.truncated,
            daily_run_ids,
        });
        store.create_report_run(run.clone()).await.unwrap();
        run
    }

    fn engine_config() -> ReportConfig {
        ReportConfig::from_settings(24, &ReportsAdvanced::default())
    }

    /// The daily report of the UTC day that starts at `start`, by the real engine.
    async fn real_daily(store: &SqliteStore, model: &Arc<StagedModel>, start: i64) -> ReportRun {
        let mut run = run_fixture(ReportRunKind::Daily, "");
        run.local_date = local_date("UTC", start).unwrap();
        run.run_id = format!("daily-{}", run.local_date);
        (run.window_start, run.window_end) = (start, start + DAY);
        let answer: Arc<dyn AnswerProvider> = model.clone();
        let done = kernel::report_service::execute(
            store,
            kernel::report_service::ReportExecutionRequest {
                range: ReportRange::MemoryDaily,
                start,
                end: start + DAY,
                prompt: None,
                timezone: Some("UTC"),
                config: engine_config(),
            },
            || async move { Ok(answer) },
            None,
            &std::sync::atomic::AtomicBool::new(false),
        )
        .await
        .unwrap();
        save_as_the_app_does(store, run, done.output, Vec::new()).await
    }

    /// The ISO week 2026-W42 over one worked and six empty days, by the real engine.
    async fn real_week(store: &SqliteStore, model: &Arc<StagedModel>, start: i64) -> ReportRun {
        for day in 0..7 {
            real_daily(store, model, start + day * DAY).await;
        }
        let mut run = run_fixture(ReportRunKind::WeeklySynthesis, "");
        run.run_id = "week-fixture".into();
        (run.window_start, run.window_end) = (start, start + 7 * DAY);
        let answer: Arc<dyn AnswerProvider> = model.clone();
        let done = kernel::report_service::execute_weekly(
            store,
            kernel::report_service::WeeklyExecutionRequest {
                start,
                end: start + 7 * DAY,
                timezone: "UTC",
                config: engine_config(),
            },
            || async move { Ok(answer) },
            None,
            &std::sync::atomic::AtomicBool::new(false),
        )
        .await
        .unwrap();
        assert!(done.missing_local_dates.is_empty());
        save_as_the_app_does(store, run, done.output, done.daily_run_ids).await
    }

    /// A saved report of the real engine for each kind, with the store that holds it.
    async fn real_reports(folder: &Path) -> Vec<(SqliteStore, ReportRun)> {
        let start = DateTime::parse_from_rfc3339("2026-10-12T00:00:00Z")
            .unwrap()
            .timestamp_millis();
        let mut reports = Vec::new();
        for kind in [ReportRunKind::Daily, ReportRunKind::WeeklySynthesis] {
            let store = store_with_folder(folder).await;
            seed_morning(&store, start).await;
            let model = Arc::new(StagedModel::default());
            let run = match kind {
                ReportRunKind::Daily => real_daily(&store, &model, start).await,
                ReportRunKind::WeeklySynthesis => real_week(&store, &model, start).await,
            };
            let passes = *model.passes.lock().unwrap();
            assert!(passes.iter().all(|count| *count > 0), "{passes:?}");
            // What the two tests below look for must be in the report to begin with.
            let markdown = &run.result.as_ref().unwrap().markdown;
            assert_eq!(markdown.matches(SCREEN_QUOTE).count(), 1, "{markdown}");
            assert!(table_rows(markdown).len() >= 2, "{markdown}");
            reports.push((store, run));
        }
        reports
    }

    /// The computed table without its column names and separator.
    fn table_rows(markdown: &str) -> Vec<&str> {
        let table = markdown.lines().filter(|line| line.starts_with('|'));
        table.skip(2).collect()
    }

    /// The report line that holds `words`, without its list marker.
    fn bullet_with<'a>(markdown: &'a str, words: &str) -> &'a str {
        let line = markdown.lines().find(|line| line.contains(words)).unwrap();
        line.strip_prefix("- ").unwrap()
    }

    #[tokio::test]
    async fn real_engine_reports_reach_the_digest_without_their_quote() {
        let dir = tempfile::tempdir().unwrap();
        for (_, run) in real_reports(dir.path()).await {
            let markdown = &run.result.as_ref().unwrap().markdown;
            let digest = crate::memory_telegram::digest_chunks(&run)
                .unwrap()
                .join("\n");
            // The computed table is there, as plain lines.
            for name in ["Code, harbour_lights.rs: ", "Browser, Ferry | crossings: "] {
                assert!(
                    digest.lines().any(|line| line.starts_with(name)),
                    "{digest}"
                );
            }
            assert!(!digest.contains("---"), "{digest}");
            assert!(
                !digest.lines().any(|line| line.trim().starts_with('|')),
                "{digest}"
            );
            // A week folds its short rows into one sentence, which is sent as it is.
            let folded = markdown.lines().find(|line| line.contains("not listed"));
            assert_eq!(
                folded.is_some(),
                run.kind == ReportRunKind::WeeklySynthesis,
                "{markdown}"
            );
            assert!(folded.is_none_or(|line| digest.lines().any(|sent| sent == line)));
            // The activity line is sent as saved, the item without its quote.
            let activity = bullet_with(markdown, ACTIVITY_WORDS);
            assert!(digest.contains(&format!("- {activity}")), "{digest}");
            let item = bullet_with(markdown, ITEM_WORDS);
            let sent = item.replace(&format!(" (\"{SCREEN_QUOTE}\")"), "");
            assert_ne!(sent, item);
            assert!(digest.contains(&format!("- {sent}")), "{digest}");
            assert!(!digest.contains(SCREEN_QUOTE), "{digest}");
            assert!(!digest.contains("left out of this digest"), "{digest}");
        }
    }

    #[tokio::test]
    async fn real_engine_reports_offer_their_lines_for_promotion() {
        let at = 1_760_000_000_000;
        for index in 0..2 {
            // A note belongs to one source and one store, so each kind gets its own folder.
            let dir = tempfile::tempdir().unwrap();
            let folder = dir.path().join("vault");
            let note = seed_note(&folder);
            let (store, run) = real_reports(&folder).await.swap_remove(index);
            let result = run.result.as_ref().unwrap();
            let offered: Vec<String> = SECTIONS
                .iter()
                .flat_map(|spec| spec.sources)
                .flat_map(|heading| section_bullets(&result.markdown, heading))
                .collect();
            let activity = bullet_with(&result.markdown, ACTIVITY_WORDS);
            let item = bullet_with(&result.markdown, ITEM_WORDS);
            for line in [activity, item] {
                assert!(offered.iter().any(|text| text == line), "{offered:?}");
                let cited = |id: &i64| line.contains(&format!("[frame {id}]"));
                assert!(result.cited_frame_ids.iter().any(cited), "{line}");
            }
            let select = |texts: &[&str]| PromotionSelection {
                run_id: run.run_id.clone(),
                ..log_selection(texts)
            };
            // A row of the computed table is neither offered nor accepted.
            for row in table_rows(&result.markdown) {
                assert!(!offered.iter().any(|text| row.contains(text.as_str())));
                assert!(!offered.iter().any(|text| text.contains(row)));
                let error = prepare(&store, &select(&[row]), at).await.unwrap_err();
                assert!(
                    error.message.contains("no longer a bullet"),
                    "{}",
                    error.message
                );
            }
            let proposal = prepare(&store, &select(&[activity, item]), at)
                .await
                .unwrap();
            assert!(!confirm(&store, &proposal).await.unwrap().conflict);
            let written = std::fs::read_to_string(&note).unwrap();
            for line in [activity, item] {
                assert!(written.contains(&format!("- {line}\n")), "{written}");
            }
        }
    }
}

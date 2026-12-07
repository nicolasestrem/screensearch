//! Crash tracing (`03 §9`, reliability U1): the panic hook, the run marker that detects an
//! unclean previous run, and the retained daily log appender.
//!
//! Everything here runs at the edges of the process (startup, panic, clean exit), so each piece
//! is a small pure-or-filesystem helper with its own tests; `lib.rs` only wires them in.
//!
//! - **Panic hook.** A panic anywhere logs one `ERROR` line with the payload, location, thread
//!   and a forced backtrace, and appends the same record synchronously to `logs/panic.log`.
//!   The record also names the main module's load address and the PDB it was linked with
//!   ([`ModuleIdentity`]), so a release backtrace (addresses only) can be symbolicated offline
//!   against the `screensearch.pdb` published with the release (`06` #156). The
//!   tracing file writer is non-blocking, so the synchronous copy is what survives when the panic
//!   ends the process before the writer thread drains. Then the previous hook runs (unchanged
//!   stderr output and unwinding).
//! - **Run marker.** `run.marker` beside the database is written at startup and removed by the
//!   clean-exit path (`graceful_shutdown`). A marker found at startup means the previous run ended
//!   without a clean exit; comparing the recorded boot time with the current one tells "the system
//!   restarted since" (Windows ended the session, power loss) from "same boot" (crash, panic,
//!   forced kill). The marker holds no user content: pid, version and two timestamps.
//! - **Log retention.** The daily appender keeps the newest [`LOG_FILES_KEPT`] files
//!   (`screensearch.log.YYYY-MM-DD`); `tracing-appender` prunes older ones at startup and at
//!   each rotation.

use std::fmt::Write as _;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

/// Daily log files kept, today's included (`03 §9`, maintainer decision 2026-12-06).
pub(crate) const LOG_FILES_KEPT: usize = 14;
/// File-name prefix of the daily log; rotated files are `screensearch.log.YYYY-MM-DD` (UTC).
pub(crate) const LOG_FILE_PREFIX: &str = "screensearch.log";
/// Synchronous panic record, beside the daily logs.
const PANIC_LOG: &str = "panic.log";
/// `panic.log` is truncated before a write once it exceeds this size, so it stays bounded.
const PANIC_LOG_MAX_BYTES: u64 = 1024 * 1024;
/// The run marker's file name, in the app data dir.
pub(crate) const RUN_MARKER: &str = "run.marker";
/// Boot times derived as `now - uptime` jitter by a few hundred milliseconds between reads; two
/// readings further apart than this are different boots.
const BOOT_TOLERANCE_MS: i64 = 120_000;

/// Keeps the non-blocking file writer's worker alive. [`flush_logs`] takes and drops it, which
/// drains queued lines to disk; after that, file logging stops, so it is called only at exit.
static LOG_GUARD: Mutex<Option<tracing_appender::non_blocking::WorkerGuard>> = Mutex::new(None);
/// Where the panic hook writes `panic.log`; set once tracing is initialised.
static PANIC_LOG_DIR: Mutex<Option<PathBuf>> = Mutex::new(None);

/// Builds the retained daily appender: same file names as `rolling::daily`, plus
/// `max_log_files`. Falls back to the plain daily appender (no pruning) if the builder fails,
/// so logging never fails to start because of retention.
pub(crate) fn build_file_appender(
    log_dir: &Path,
) -> tracing_appender::rolling::RollingFileAppender {
    use tracing_appender::rolling::{Builder, Rotation};
    match Builder::new()
        .rotation(Rotation::DAILY)
        .filename_prefix(LOG_FILE_PREFIX)
        .max_log_files(LOG_FILES_KEPT)
        .build(log_dir)
    {
        Ok(appender) => appender,
        Err(e) => {
            eprintln!("log retention unavailable ({e}); falling back to unpruned daily logs");
            tracing_appender::rolling::daily(log_dir, LOG_FILE_PREFIX)
        }
    }
}

/// Stores the writer guard so [`flush_logs`] can drain it at exit.
pub(crate) fn hold_log_guard(guard: tracing_appender::non_blocking::WorkerGuard) {
    if let Ok(mut slot) = LOG_GUARD.lock() {
        *slot = Some(guard);
    }
}

/// Drains queued log lines to disk by dropping the writer guard. Idempotent. File logging stops
/// afterwards, so call it only when the process is about to end.
pub(crate) fn flush_logs() {
    let guard = LOG_GUARD.lock().ok().and_then(|mut slot| slot.take());
    drop(guard);
}

/// Installs the panic hook (`03 §9`). Call once, after tracing is initialised.
pub(crate) fn install_panic_hook(log_dir: &Path) {
    if let Ok(mut slot) = PANIC_LOG_DIR.lock() {
        *slot = Some(log_dir.to_path_buf());
    }
    // Read once at startup (a few header reads of our own exe), never inside the hook.
    let identity = ModuleIdentity::current();
    tracing::info!(module = %identity.describe(), "module identity for offline symbolication");
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let payload = panic_payload(info.payload());
        let location = info
            .location()
            .map(|l| format!("{}:{}:{}", l.file(), l.line(), l.column()))
            .unwrap_or_else(|| "unknown".to_string());
        let thread = std::thread::current();
        let thread_name = thread.name().unwrap_or("unnamed").to_string();
        let backtrace = std::backtrace::Backtrace::force_capture();
        let module = identity.describe();
        tracing::error!(
            thread = %thread_name,
            location = %location,
            payload = %payload,
            module = %module,
            backtrace = %backtrace,
            "panic"
        );
        let dir = PANIC_LOG_DIR.lock().ok().and_then(|slot| slot.clone());
        if let Some(dir) = dir {
            let record = panic_record(
                chrono::Utc::now(),
                &thread_name,
                &location,
                &payload,
                &module,
                &backtrace.to_string(),
            );
            if let Err(e) = append_bounded(&dir.join(PANIC_LOG), &record, PANIC_LOG_MAX_BYTES) {
                eprintln!("could not write {PANIC_LOG}: {e}");
            }
        }
        // A panic on the main thread ends the process (the Tauri event loop unwinds out of
        // `run`), so drain the non-blocking writer now. Elsewhere the process keeps running and
        // file logging must stay up.
        if thread_name == "main" {
            flush_logs();
        }
        previous(info);
    }));
}

/// The panic payload as text (`&str` and `String` payloads; anything else is opaque).
fn panic_payload(payload: &(dyn std::any::Any + Send)) -> String {
    if let Some(s) = payload.downcast_ref::<&str>() {
        (*s).to_string()
    } else if let Some(s) = payload.downcast_ref::<String>() {
        s.clone()
    } else {
        "<non-string panic payload>".to_string()
    }
}

/// One `panic.log` record. Pure, so its format is testable.
fn panic_record(
    at: chrono::DateTime<chrono::Utc>,
    thread: &str,
    location: &str,
    payload: &str,
    module: &str,
    backtrace: &str,
) -> String {
    let mut out = String::new();
    let _ = writeln!(
        out,
        "{} PANIC thread={thread} location={location} version={}",
        at.to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
        env!("CARGO_PKG_VERSION")
    );
    let _ = writeln!(out, "payload: {payload}");
    let _ = writeln!(out, "module: {module}");
    let _ = writeln!(out, "backtrace:\n{backtrace}");
    out
}

/// The CodeView record of a PE image: what a debugger or symbol store matches a PDB by.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CodeView {
    /// The PDB signature GUID, in the PE's little-endian layout.
    pub guid: [u8; 16],
    pub age: u32,
    /// The PDB file name only (the build machine's directory is dropped).
    pub pdb_name: String,
}

impl CodeView {
    /// The symbol-store key: GUID as `%08X%04X%04X` + 8 bytes `%02X`, then the age in hex
    /// (the `<pdb>/<id>/<pdb>` directory name `symchk` / `symstore` use).
    pub fn symbol_id(&self) -> String {
        let g = &self.guid;
        let d1 = u32::from_le_bytes([g[0], g[1], g[2], g[3]]);
        let d2 = u16::from_le_bytes([g[4], g[5]]);
        let d3 = u16::from_le_bytes([g[6], g[7]]);
        let mut id = format!("{d1:08X}{d2:04X}{d3:04X}");
        for b in &g[8..] {
            let _ = write!(id, "{b:02X}");
        }
        let _ = write!(id, "{:X}", self.age);
        id
    }
}

fn le_u16(b: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_le_bytes(b.get(at..at + 2)?.try_into().ok()?))
}

fn le_u32(b: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes(b.get(at..at + 4)?.try_into().ok()?))
}

/// Largest PE header block read (DOS header, NT headers and the section table).
const PE_HEADER_READ: usize = 8192;
/// Upper bound on debug-directory and CodeView reads.
const PE_DEBUG_READ_MAX: usize = 4096;
const IMAGE_DEBUG_TYPE_CODEVIEW: u32 = 2;

/// Finds the CodeView (`RSDS`) record of a PE file. `read_at(offset, len)` returns up to
/// `len` bytes from that file offset. Pure apart from `read_at`; `None` on anything malformed
/// or when the image has no CodeView entry (built without a PDB).
pub(crate) fn codeview_from_pe(
    read_at: impl Fn(u64, usize) -> Option<Vec<u8>>,
) -> Option<CodeView> {
    let head = read_at(0, PE_HEADER_READ)?;
    if head.get(0..2)? != b"MZ" {
        return None;
    }
    let pe = usize::try_from(le_u32(&head, 0x3C)?).ok()?;
    if head.get(pe..pe + 4)? != b"PE\0\0" {
        return None;
    }
    let coff = pe + 4;
    let sections = usize::from(le_u16(&head, coff + 2)?);
    let opt_size = usize::from(le_u16(&head, coff + 16)?);
    let opt = coff + 20;
    let (count_at, dirs_at) = match le_u16(&head, opt)? {
        0x20b => (opt + 108, opt + 112), // PE32+
        0x10b => (opt + 92, opt + 96),   // PE32
        _ => return None,
    };
    if le_u32(&head, count_at)? <= 6 {
        return None;
    }
    let debug_rva = le_u32(&head, dirs_at + 6 * 8)?;
    let debug_size = usize::try_from(le_u32(&head, dirs_at + 6 * 8 + 4)?).ok()?;
    if debug_rva == 0 || debug_size == 0 {
        return None;
    }
    // RVA → file offset through the section table.
    let table = opt + opt_size;
    let debug_off = (0..sections).find_map(|i| {
        let sec = table + i * 40;
        let virtual_size = le_u32(&head, sec + 8)?;
        let va = le_u32(&head, sec + 12)?;
        let raw_size = le_u32(&head, sec + 16)?;
        let raw_ptr = le_u32(&head, sec + 20)?;
        let span = virtual_size.max(raw_size);
        (debug_rva >= va && debug_rva - va < span)
            .then(|| u64::from(raw_ptr) + u64::from(debug_rva - va))
    })?;
    let entries = read_at(debug_off, debug_size.min(PE_DEBUG_READ_MAX))?;
    entries.chunks_exact(28).find_map(|entry| {
        if le_u32(entry, 12)? != IMAGE_DEBUG_TYPE_CODEVIEW {
            return None;
        }
        let size = usize::try_from(le_u32(entry, 16)?).ok()?;
        let ptr = le_u32(entry, 24)?;
        let cv = read_at(u64::from(ptr), size.min(PE_DEBUG_READ_MAX))?;
        if cv.get(0..4)? != b"RSDS" {
            return None;
        }
        let guid: [u8; 16] = cv.get(4..20)?.try_into().ok()?;
        let age = le_u32(&cv, 20)?;
        let path = cv.get(24..)?;
        let path = &path[..path.iter().position(|&b| b == 0).unwrap_or(path.len())];
        let path = String::from_utf8_lossy(path);
        let pdb_name = path.rsplit(['\\', '/']).next().unwrap_or("").to_string();
        Some(CodeView {
            guid,
            age,
            pdb_name,
        })
    })
}

/// Reads up to `len` bytes at `offset` of the file at `path`.
fn read_file_at(path: &Path, offset: u64, len: usize) -> Option<Vec<u8>> {
    use std::io::{Read as _, Seek as _, SeekFrom};
    let mut file = std::fs::File::open(path).ok()?;
    file.seek(SeekFrom::Start(offset)).ok()?;
    let mut buf = Vec::with_capacity(len);
    file.take(len as u64).read_to_end(&mut buf).ok()?;
    Some(buf)
}

/// What a panic record needs to symbolicate a release backtrace offline: where the main
/// module was loaded (backtrace address − base = RVA) and which PDB matches it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ModuleIdentity {
    pub exe_name: String,
    pub base: Option<usize>,
    pub codeview: Option<CodeView>,
}

impl ModuleIdentity {
    /// The running executable's identity: its load address and its CodeView record, read
    /// from the exe file on disk.
    pub fn current() -> Self {
        let exe = std::env::current_exe().ok();
        let exe_name = exe
            .as_deref()
            .and_then(Path::file_name)
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "unknown".to_string());
        let codeview = exe
            .as_deref()
            .and_then(|p| codeview_from_pe(|off, len| read_file_at(p, off, len)));
        Self {
            exe_name,
            base: main_module_base(),
            codeview,
        }
    }

    /// One line: `exe=<name> base=0x<hex> pdb=<name> id=<symbol id>` (`?` where unknown).
    pub fn describe(&self) -> String {
        let base = self
            .base
            .map(|b| format!("{b:#x}"))
            .unwrap_or_else(|| "?".to_string());
        let (pdb, id) = match &self.codeview {
            Some(cv) => (cv.pdb_name.clone(), cv.symbol_id()),
            None => ("?".to_string(), "?".to_string()),
        };
        format!("exe={} base={base} pdb={pdb} id={id}", self.exe_name)
    }
}

#[cfg(windows)]
fn main_module_base() -> Option<usize> {
    // SAFETY: GetModuleHandleW(NULL) returns the calling process's own module handle without
    // taking a reference; it has no preconditions. The handle is the image's load address.
    let module = unsafe { windows::Win32::System::LibraryLoader::GetModuleHandleW(None) }.ok()?;
    Some(module.0 as usize)
}

#[cfg(not(windows))]
fn main_module_base() -> Option<usize> {
    None
}

/// Appends `text` to `path`, first truncating the file if it already exceeds `max_bytes`.
fn append_bounded(path: &Path, text: &str, max_bytes: u64) -> std::io::Result<()> {
    let too_big = std::fs::metadata(path).is_ok_and(|m| m.len() > max_bytes);
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(!too_big)
        .write(true)
        .truncate(too_big)
        .open(path)?;
    file.write_all(text.as_bytes())?;
    file.flush()
}

/// What a run marker records about the run that wrote it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RunMarker {
    pub pid: u32,
    pub version: String,
    /// When that run started (Unix ms).
    pub started_ms: i64,
    /// When the system that run started on had booted (Unix ms, `now - uptime`).
    pub boot_ms: i64,
}

impl RunMarker {
    fn to_text(&self) -> String {
        format!(
            "pid={}\nversion={}\nstarted_ms={}\nboot_ms={}\n",
            self.pid, self.version, self.started_ms, self.boot_ms
        )
    }

    /// Parses a marker; `None` if any field is missing or malformed.
    fn parse(text: &str) -> Option<RunMarker> {
        let mut pid = None;
        let mut version = None;
        let mut started_ms = None;
        let mut boot_ms = None;
        for line in text.lines() {
            let (key, value) = line.split_once('=')?;
            match key.trim() {
                "pid" => pid = value.trim().parse().ok(),
                "version" => version = Some(value.trim().to_string()),
                "started_ms" => started_ms = value.trim().parse().ok(),
                "boot_ms" => boot_ms = value.trim().parse().ok(),
                _ => {}
            }
        }
        Some(RunMarker {
            pid: pid?,
            version: version?,
            started_ms: started_ms?,
            boot_ms: boot_ms?,
        })
    }
}

/// How the previous run ended, as far as the marker can tell.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PreviousRun {
    /// No marker: the previous run exited cleanly, or this is the first run.
    Clean,
    /// A marker from an earlier boot: the system shut down or restarted (or lost power) while
    /// the app was running, without the app's clean-exit path.
    SystemRestarted(RunMarker),
    /// A marker from this boot: the process ended without a clean exit (crash, panic, forced
    /// kill).
    SameBoot(RunMarker),
    /// A marker that could not be parsed; the previous run still did not exit cleanly.
    Unreadable,
}

/// Classifies a found marker against the current boot time. Pure.
fn classify(marker: Option<&str>, current_boot_ms: i64) -> PreviousRun {
    let Some(text) = marker else {
        return PreviousRun::Clean;
    };
    match RunMarker::parse(text) {
        None => PreviousRun::Unreadable,
        Some(m) if current_boot_ms - m.boot_ms > BOOT_TOLERANCE_MS => {
            PreviousRun::SystemRestarted(m)
        }
        Some(m) => PreviousRun::SameBoot(m),
    }
}

/// Reads and classifies any marker left in `data_dir`, then writes this run's marker. Returns
/// how the previous run ended. A marker write failure is logged and otherwise ignored: the
/// marker is diagnostics, never a reason to stop startup.
pub(crate) fn mark_run_started(data_dir: &Path, now_ms: i64, boot_ms: i64) -> PreviousRun {
    let path = data_dir.join(RUN_MARKER);
    let existing = std::fs::read_to_string(&path).ok();
    let previous = classify(existing.as_deref(), boot_ms);
    let marker = RunMarker {
        pid: std::process::id(),
        version: env!("CARGO_PKG_VERSION").to_string(),
        started_ms: now_ms,
        boot_ms,
    };
    if let Err(e) = std::fs::write(&path, marker.to_text()) {
        tracing::warn!(error = %e, "could not write the run marker; unclean-exit detection is off for this run");
    }
    previous
}

/// Removes the run marker on the clean-exit path. Idempotent.
pub(crate) fn clear_run_marker(data_dir: &Path) {
    let path = data_dir.join(RUN_MARKER);
    match std::fs::remove_file(&path) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => tracing::warn!(error = %e, "could not remove the run marker"),
    }
}

/// Logs how the previous run ended: one `WARN` line for an unclean end, nothing for a clean one.
pub(crate) fn log_previous_run(previous: &PreviousRun) {
    let at = |ms: i64| {
        chrono::DateTime::<chrono::Utc>::from_timestamp_millis(ms)
            .map(|t| t.to_rfc3339_opts(chrono::SecondsFormat::Secs, true))
            .unwrap_or_else(|| ms.to_string())
    };
    match previous {
        PreviousRun::Clean => {}
        PreviousRun::SystemRestarted(m) => tracing::warn!(
            previous_pid = m.pid,
            previous_version = %m.version,
            previous_started_at = %at(m.started_ms),
            cause = "system restarted since",
            "previous run ended uncleanly: the system shut down or restarted while the app was running"
        ),
        PreviousRun::SameBoot(m) => tracing::warn!(
            previous_pid = m.pid,
            previous_version = %m.version,
            previous_started_at = %at(m.started_ms),
            cause = "same boot",
            "previous run ended uncleanly: the process ended without a clean exit (crash, panic or forced kill)"
        ),
        PreviousRun::Unreadable => {
            tracing::warn!(cause = "unreadable marker", "previous run ended uncleanly")
        }
    }
}

/// The current boot time as Unix ms (`now - uptime`).
pub(crate) fn boot_time_ms(now_ms: i64) -> i64 {
    now_ms - uptime_ms()
}

#[cfg(windows)]
fn uptime_ms() -> i64 {
    // SAFETY: GetTickCount64 has no preconditions and only reads the system tick count.
    let ticks = unsafe { windows::Win32::System::SystemInformation::GetTickCount64() };
    i64::try_from(ticks).unwrap_or(i64::MAX)
}

#[cfg(not(windows))]
fn uptime_ms() -> i64 {
    0
}

/// Debug builds only: `SCREENSEARCH_DEBUG_PANIC_AFTER_SECS=<n>` panics a spawned thread after
/// `n` seconds, so the panic hook can be exercised on a real launch. Compiled out of release.
#[cfg(debug_assertions)]
pub(crate) fn spawn_debug_panic_if_requested() {
    let Some(secs) = std::env::var("SCREENSEARCH_DEBUG_PANIC_AFTER_SECS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
    else {
        return;
    };
    let _ = std::thread::Builder::new()
        .name("debug-panic".to_string())
        .spawn(move || {
            std::thread::sleep(std::time::Duration::from_secs(secs));
            panic!("debug panic requested by SCREENSEARCH_DEBUG_PANIC_AFTER_SECS");
        });
}

#[cfg(test)]
mod tests {
    use super::*;

    const BOOT: i64 = 1_800_000_000_000;

    fn marker() -> RunMarker {
        RunMarker {
            pid: 4242,
            version: "0.4.6".to_string(),
            started_ms: BOOT + 60_000,
            boot_ms: BOOT,
        }
    }

    #[test]
    fn no_marker_is_a_clean_previous_run() {
        assert_eq!(classify(None, BOOT), PreviousRun::Clean);
    }

    #[test]
    fn marker_round_trips() {
        let m = marker();
        assert_eq!(RunMarker::parse(&m.to_text()), Some(m));
    }

    #[test]
    fn same_boot_marker_within_tolerance_is_same_boot() {
        let text = marker().to_text();
        // Boot readings jitter; a second reading a few seconds off is the same boot.
        assert_eq!(
            classify(Some(&text), BOOT + 5_000),
            PreviousRun::SameBoot(marker())
        );
    }

    #[test]
    fn marker_from_an_earlier_boot_is_a_system_restart() {
        let text = marker().to_text();
        assert_eq!(
            classify(Some(&text), BOOT + 3_600_000),
            PreviousRun::SystemRestarted(marker())
        );
    }

    #[test]
    fn malformed_marker_is_unreadable_not_clean() {
        assert_eq!(classify(Some("garbage"), BOOT), PreviousRun::Unreadable);
        assert_eq!(classify(Some("pid=1\n"), BOOT), PreviousRun::Unreadable);
    }

    #[test]
    fn mark_then_clear_leaves_no_marker_and_the_next_start_is_clean() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(
            mark_run_started(dir.path(), BOOT + 1_000, BOOT),
            PreviousRun::Clean
        );
        assert!(dir.path().join(RUN_MARKER).exists());
        clear_run_marker(dir.path());
        assert!(!dir.path().join(RUN_MARKER).exists());
        clear_run_marker(dir.path()); // idempotent
        assert_eq!(
            mark_run_started(dir.path(), BOOT + 2_000, BOOT),
            PreviousRun::Clean
        );
    }

    #[test]
    fn a_start_without_a_clear_is_reported_by_the_next_start() {
        let dir = tempfile::tempdir().unwrap();
        mark_run_started(dir.path(), BOOT + 1_000, BOOT);
        // No clear: the run "crashed". Same boot.
        match mark_run_started(dir.path(), BOOT + 9_000, BOOT + 300) {
            PreviousRun::SameBoot(m) => {
                assert_eq!(m.pid, std::process::id());
                assert_eq!(m.started_ms, BOOT + 1_000);
            }
            other => panic!("expected SameBoot, got {other:?}"),
        }
        // No clear again, and the machine rebooted in between.
        assert!(matches!(
            mark_run_started(dir.path(), BOOT + 7_200_000, BOOT + 7_000_000),
            PreviousRun::SystemRestarted(_)
        ));
    }

    #[test]
    fn panic_record_carries_location_payload_and_backtrace() {
        let at = chrono::DateTime::<chrono::Utc>::from_timestamp_millis(BOOT).unwrap();
        let rec = panic_record(
            at,
            "worker",
            "src/x.rs:1:2",
            "boom",
            "exe=a.exe base=0x7ff600000000 pdb=a.pdb id=0011",
            "0: frame",
        );
        assert!(rec.contains("PANIC thread=worker location=src/x.rs:1:2"));
        assert!(rec.contains("payload: boom"));
        assert!(rec.contains("\nmodule: exe=a.exe base=0x7ff600000000 pdb=a.pdb id=0011\n"));
        assert!(rec.contains("backtrace:\n0: frame"));
    }

    /// A minimal PE32+ image: one `.rdata` section holding a debug directory with one CodeView
    /// entry, laid out like the linker does (`RSDS`, GUID, age, NUL-terminated PDB path).
    fn synthetic_pe(guid: [u8; 16], age: u32, pdb_path: &str) -> Vec<u8> {
        let mut img = vec![0_u8; 0x600];
        img[0..2].copy_from_slice(b"MZ");
        let pe = 0x80_usize;
        img[0x3C..0x40].copy_from_slice(&(pe as u32).to_le_bytes());
        img[pe..pe + 4].copy_from_slice(b"PE\0\0");
        let coff = pe + 4;
        img[coff + 2..coff + 4].copy_from_slice(&1_u16.to_le_bytes()); // one section
        img[coff + 16..coff + 18].copy_from_slice(&240_u16.to_le_bytes()); // PE32+ opt size
        let opt = coff + 20;
        img[opt..opt + 2].copy_from_slice(&0x20b_u16.to_le_bytes());
        img[opt + 108..opt + 112].copy_from_slice(&16_u32.to_le_bytes());
        let debug_dir = opt + 112 + 6 * 8;
        let (sec_va, sec_raw) = (0x2000_u32, 0x400_u32);
        let debug_rva = sec_va + 0x10;
        img[debug_dir..debug_dir + 4].copy_from_slice(&debug_rva.to_le_bytes());
        img[debug_dir + 4..debug_dir + 8].copy_from_slice(&28_u32.to_le_bytes());
        let sec = opt + 240;
        img[sec..sec + 6].copy_from_slice(b".rdata");
        img[sec + 8..sec + 12].copy_from_slice(&0x200_u32.to_le_bytes()); // virtual size
        img[sec + 12..sec + 16].copy_from_slice(&sec_va.to_le_bytes());
        img[sec + 16..sec + 20].copy_from_slice(&0x200_u32.to_le_bytes()); // raw size
        img[sec + 20..sec + 24].copy_from_slice(&sec_raw.to_le_bytes());
        let entry = (sec_raw + 0x10) as usize;
        let cv_off = sec_raw + 0x40;
        let cv_len = 24 + pdb_path.len() + 1;
        img[entry + 12..entry + 16].copy_from_slice(&2_u32.to_le_bytes()); // CODEVIEW
        img[entry + 16..entry + 20].copy_from_slice(&(cv_len as u32).to_le_bytes());
        img[entry + 24..entry + 28].copy_from_slice(&cv_off.to_le_bytes());
        let cv = cv_off as usize;
        img[cv..cv + 4].copy_from_slice(b"RSDS");
        img[cv + 4..cv + 20].copy_from_slice(&guid);
        img[cv + 20..cv + 24].copy_from_slice(&age.to_le_bytes());
        img[cv + 24..cv + 24 + pdb_path.len()].copy_from_slice(pdb_path.as_bytes());
        img
    }

    fn slice_reader(img: &[u8]) -> impl Fn(u64, usize) -> Option<Vec<u8>> + '_ {
        move |off, len| {
            let off = usize::try_from(off).ok()?;
            let end = off.saturating_add(len).min(img.len());
            img.get(off..end).map(<[u8]>::to_vec)
        }
    }

    #[test]
    fn codeview_is_read_from_the_debug_directory_and_keyed_like_a_symbol_store() {
        let guid = [
            0x78, 0x56, 0x34, 0x12, 0xBC, 0x9A, 0xF0, 0xDE, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06,
            0x07, 0x08,
        ];
        let img = synthetic_pe(guid, 3, r"D:\a\build\target\release\deps\screensearch.pdb");
        let cv = codeview_from_pe(slice_reader(&img)).expect("codeview");
        assert_eq!(cv.pdb_name, "screensearch.pdb", "directory dropped");
        assert_eq!(cv.age, 3);
        assert_eq!(cv.symbol_id(), "123456789ABCDEF001020304050607083");
        let identity = ModuleIdentity {
            exe_name: "screensearch.exe".to_string(),
            base: Some(0x7ff6_1234_0000),
            codeview: Some(cv),
        };
        assert_eq!(
            identity.describe(),
            "exe=screensearch.exe base=0x7ff612340000 pdb=screensearch.pdb id=123456789ABCDEF001020304050607083"
        );
    }

    #[test]
    fn malformed_or_pdb_less_images_yield_no_codeview() {
        assert_eq!(codeview_from_pe(slice_reader(b"not a pe")), None);
        let mut img = synthetic_pe([0; 16], 1, "x.pdb");
        img[0x80] = b'X'; // broken PE signature
        assert_eq!(codeview_from_pe(slice_reader(&img)), None);
        let unknown = ModuleIdentity {
            exe_name: "x.exe".to_string(),
            base: None,
            codeview: None,
        };
        assert_eq!(unknown.describe(), "exe=x.exe base=? pdb=? id=?");
    }

    /// The running test binary (MSVC, linked with a PDB) has a readable CodeView record and a
    /// load address.
    #[cfg(windows)]
    #[test]
    fn the_running_executable_has_a_base_and_a_pdb_identity() {
        let identity = ModuleIdentity::current();
        assert!(identity.base.is_some_and(|b| b != 0));
        let cv = identity
            .codeview
            .expect("test binaries are linked with a PDB");
        assert!(cv.pdb_name.ends_with(".pdb"), "{}", cv.pdb_name);
        // 32 hex digits of GUID, then the age in hex.
        let id = cv.symbol_id();
        assert!(
            id.len() > 32 && id.chars().all(|c| c.is_ascii_hexdigit()),
            "{id}"
        );
    }

    #[test]
    fn append_bounded_appends_then_truncates_past_the_cap() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(PANIC_LOG);
        append_bounded(&path, "aaaa", 8).unwrap();
        append_bounded(&path, "bbbb", 8).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "aaaabbbb");
        append_bounded(&path, "cc", 8).unwrap(); // 8 bytes is not over the cap yet
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "aaaabbbbcc");
        append_bounded(&path, "dd", 8).unwrap(); // 10 > 8: truncate first
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "dd");
    }

    #[test]
    fn appender_prunes_to_the_retention_count() {
        let dir = tempfile::tempdir().unwrap();
        for day in 1..=20 {
            let name = format!("{LOG_FILE_PREFIX}.2026-01-{day:02}");
            std::fs::write(dir.path().join(name), "x").unwrap();
        }
        // An unrelated file in the log dir is never pruned.
        std::fs::write(dir.path().join(PANIC_LOG), "keep").unwrap();
        let _appender = build_file_appender(dir.path());
        let logs = std::fs::read_dir(dir.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().starts_with(LOG_FILE_PREFIX))
            .count();
        assert!(
            logs <= LOG_FILES_KEPT,
            "{logs} daily logs kept, cap {LOG_FILES_KEPT}"
        );
        assert!(dir.path().join(PANIC_LOG).exists());
    }
}

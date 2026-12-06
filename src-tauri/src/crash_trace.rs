//! Crash tracing (`03 §9`, reliability U1): the panic hook, the run marker that detects an
//! unclean previous run, and the retained daily log appender.
//!
//! Everything here runs at the edges of the process (startup, panic, clean exit), so each piece
//! is a small pure-or-filesystem helper with its own tests; `lib.rs` only wires them in.
//!
//! - **Panic hook.** A panic anywhere logs one `ERROR` line with the payload, location, thread
//!   and a forced backtrace, and appends the same record synchronously to `logs/panic.log`. The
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
        tracing::error!(
            thread = %thread_name,
            location = %location,
            payload = %payload,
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
    let _ = writeln!(out, "backtrace:\n{backtrace}");
    out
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
        let rec = panic_record(at, "worker", "src/x.rs:1:2", "boom", "0: frame");
        assert!(rec.contains("PANIC thread=worker location=src/x.rs:1:2"));
        assert!(rec.contains("payload: boom"));
        assert!(rec.contains("backtrace:\n0: frame"));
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

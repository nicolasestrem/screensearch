//! Windows session end is a clean quit (`03 §7d` "Session end", `06` #168).
//!
//! Windows sends `WM_QUERYENDSESSION` and `WM_ENDSESSION` to **top-level** windows only; a
//! message-only window (`HWND_MESSAGE`) receives neither. This module owns one hidden,
//! never-shown top-level window on its own thread with its own message pump:
//!
//! - `WM_QUERYENDSESSION` is always answered "yes" and starts nothing.
//! - `WM_ENDSESSION` with a false `wParam` (the end was cancelled) is ignored.
//! - `WM_ENDSESSION` with a true `wParam` (sign-out, restart, power-off, or the Restart Manager's
//!   `ENDSESSION_CLOSEAPP`) runs the app's one graceful shutdown ([`crate::graceful_shutdown`])
//!   **inside** the handler under [`SESSION_END_BUDGET_MS`], clears the run marker only if that
//!   shutdown completed ([`crate::mark_clean_exit`]), always drains the log writer
//!   ([`crate::crash_trace::flush_logs`]), then ends the process. Windows may terminate the
//!   process as soon as every top-level window has returned from `WM_ENDSESSION`, so the work
//!   blocks this window's thread instead of being spawned; the Restart Manager does not
//!   terminate the process at all, so the handler ends it itself.
//!
//! Ending the process directly (not `AppHandle::exit`) is deliberate: `exit` re-enters
//! `RunEvent::ExitRequested`, whose unbounded `graceful_shutdown` + `mark_clean_exit` would clear
//! the marker after a shutdown that ran out of budget here and report a clean exit that was not.
//!
//! The Tauri main window answers these messages itself: tao maps a true `WM_ENDSESSION` to
//! `RunEvent::Exit` (log flush plus Tauri's `cleanup_before_exit`) and keeps pumping; it does not
//! end the process, so it does not race this handler.
//!
//! A shutdown block reason is registered only while a Telegram send is in flight
//! ([`TelegramSendInFlight`]), so a delivery marked `sending` is not cut off into `unknown`
//! without the user seeing why. `ShutdownBlockReasonCreate`/`Destroy` must run on the thread
//! that created the window, so the send guard only posts [`WM_APP_SEND_STATE`] to the window and
//! the window's thread makes the calls.
//!
//! Privacy: the log lines here carry only fixed strings, durations and flags.

use std::future::Future;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

/// The bounded budget for the session-end shutdown (`03 §7d`). Below the roughly five seconds
/// Windows gives a top-level window to return from `WM_ENDSESSION` before it treats the app as
/// hung.
pub(crate) const SESSION_END_BUDGET_MS: u64 = 4000;

/// `WM_QUERYENDSESSION` (winuser.h).
const WM_QUERYENDSESSION: u32 = 0x0011;
/// `WM_ENDSESSION` (winuser.h).
const WM_ENDSESSION: u32 = 0x0016;
/// `ENDSESSION_CLOSEAPP` (winuser.h): the Restart Manager, not a session end, asks the app to
/// close. The session continues, so Windows will not end the process for the app.
const ENDSESSION_CLOSEAPP: isize = 0x0000_0001;
/// `WM_APP + 1`: "the number of Telegram sends in flight changed", posted to the hidden window.
pub(crate) const WM_APP_SEND_STATE: u32 = 0x8000 + 1;

/// What the hidden window does with one window message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SessionEndAction {
    /// Not a session-end message, or a cancelled end: default handling.
    Ignore,
    /// `WM_QUERYENDSESSION`: answer TRUE ("yes") and start nothing.
    AnswerYes,
    /// A confirmed end: run the graceful shutdown under the budget, then end the process.
    Shutdown,
}

/// Classifies a window message (pure; `03 §7d`). `lparam` does not change the action: a
/// Restart Manager close (`ENDSESSION_CLOSEAPP`) is treated as a quit like a real session end.
pub(crate) fn classify(msg: u32, wparam: usize, _lparam: isize) -> SessionEndAction {
    match msg {
        WM_QUERYENDSESSION => SessionEndAction::AnswerYes,
        WM_ENDSESSION if wparam != 0 => SessionEndAction::Shutdown,
        _ => SessionEndAction::Ignore,
    }
}

/// `true` when the end message comes from the Restart Manager (`ENDSESSION_CLOSEAPP`), not a
/// session end. Logged only; the action is the same.
pub(crate) fn is_restart_manager_close(lparam: isize) -> bool {
    lparam & ENDSESSION_CLOSEAPP != 0
}

/// Runs `shutdown` under `budget` on the calling thread, then calls `on_complete` (clear the
/// run marker) only if the shutdown finished inside the budget, and `flush` (drain the log
/// writer) always, last. Returns whether the shutdown completed.
///
/// Blocks the caller: Windows may end the process as soon as the `WM_ENDSESSION` handler
/// returns, so the work must finish before it does. A shutdown cut off by the budget is
/// dropped, and the marker stays so the next start reports the run as unclean (`03 §9`).
pub(crate) fn run_session_end<F>(
    shutdown: F,
    budget: Duration,
    on_complete: impl FnOnce(),
    flush: impl FnOnce(),
) -> bool
where
    F: Future<Output = ()>,
{
    let started = Instant::now();
    let completed = tauri::async_runtime::block_on(async move {
        tokio::time::timeout(budget, shutdown).await.is_ok()
    });
    let elapsed_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    if completed {
        tracing::info!(
            elapsed_ms,
            budget_ms = u64::try_from(budget.as_millis()).unwrap_or(u64::MAX),
            "session-end shutdown completed inside its budget"
        );
        on_complete();
    } else {
        tracing::warn!(
            elapsed_ms,
            budget_ms = u64::try_from(budget.as_millis()).unwrap_or(u64::MAX),
            "session-end shutdown ran out of its budget; the run marker stays"
        );
    }
    flush();
    completed
}

/// A change to apply to the shutdown block reason.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BlockReasonChange {
    Create,
    Destroy,
}

/// Decides whether the block reason must be registered or removed (pure): registered exactly
/// while at least one Telegram send is in flight.
pub(crate) fn block_reason_change(
    sends_in_flight: usize,
    registered: bool,
) -> Option<BlockReasonChange> {
    match (sends_in_flight > 0, registered) {
        (true, false) => Some(BlockReasonChange::Create),
        (false, true) => Some(BlockReasonChange::Destroy),
        _ => None,
    }
}

/// Telegram sends currently in flight (from `sending` to the settled receipt).
static SENDS_IN_FLIGHT: AtomicUsize = AtomicUsize::new(0);

/// Marks one Telegram send as in flight for its lifetime. Held by the memory worker from the
/// moment a receipt is written `sending` until its outcome is written, so a session end in that
/// window shows a block reason. Dropping it (also on an early `?` return) ends the send.
pub(crate) struct TelegramSendInFlight(());

impl TelegramSendInFlight {
    pub(crate) fn begin() -> Self {
        SENDS_IN_FLIGHT.fetch_add(1, Ordering::AcqRel);
        notify_send_state();
        Self(())
    }
}

impl Drop for TelegramSendInFlight {
    fn drop(&mut self) {
        SENDS_IN_FLIGHT.fetch_sub(1, Ordering::AcqRel);
        notify_send_state();
    }
}

fn notify_send_state() {
    #[cfg(windows)]
    native::post_send_state();
}

/// Keeps the hidden session-end window alive; dropping it closes the window and ends its pump.
pub(crate) struct SessionEndGuard {
    #[cfg(windows)]
    window: Option<native::WindowHandle>,
}

impl Drop for SessionEndGuard {
    fn drop(&mut self) {
        #[cfg(windows)]
        if let Some(window) = self.window.take() {
            native::close(window);
        }
    }
}

/// Starts the hidden top-level window and its message-pump thread. Call once from setup, after
/// `AppState` is managed. A failure is logged and leaves session end unhandled (the previous
/// behaviour); it never stops startup.
pub(crate) fn spawn(app: tauri::AppHandle) -> SessionEndGuard {
    #[cfg(windows)]
    {
        match native::spawn(app) {
            Ok(window) => SessionEndGuard {
                window: Some(window),
            },
            Err(e) => {
                tracing::warn!(error = %e, "session-end window unavailable; a Windows sign-out or restart will not run the clean shutdown");
                SessionEndGuard { window: None }
            }
        }
    }
    #[cfg(not(windows))]
    {
        let _ = app;
        SessionEndGuard {}
    }
}

#[cfg(windows)]
mod native {
    use std::cell::Cell;
    use std::sync::atomic::{AtomicIsize, Ordering};
    use std::sync::OnceLock;
    use std::time::Duration;

    use anyhow::{anyhow, Result};
    use windows::core::w;
    use windows::Win32::Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, WPARAM};
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::System::Shutdown::{ShutdownBlockReasonCreate, ShutdownBlockReasonDestroy};
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DefWindowProcW, DispatchMessageW, GetMessageW, PostMessageW,
        PostQuitMessage, RegisterClassW, TranslateMessage, MSG, WINDOW_STYLE, WM_CLOSE, WM_DESTROY,
        WNDCLASSW, WS_EX_TOOLWINDOW,
    };

    use super::{
        block_reason_change, classify, is_restart_manager_close, run_session_end,
        BlockReasonChange, SessionEndAction, SENDS_IN_FLIGHT, SESSION_END_BUDGET_MS,
        WM_APP_SEND_STATE,
    };

    /// The app handle the window procedure shuts down. Set once, before the window exists.
    static APP: OnceLock<tauri::AppHandle> = OnceLock::new();
    /// The hidden window's `HWND` as an integer (0 = none), so other threads can post to it.
    static WINDOW: AtomicIsize = AtomicIsize::new(0);

    thread_local! {
        /// Whether the block reason is registered. Only the window's own thread reads or
        /// writes it (the block-reason calls are thread-affine).
        static REASON_REGISTERED: Cell<bool> = const { Cell::new(false) };
    }

    /// The hidden window's `HWND`, carried across threads as an integer.
    #[derive(Clone, Copy)]
    pub(super) struct WindowHandle(isize);

    fn hwnd(raw: isize) -> HWND {
        HWND(raw as *mut core::ffi::c_void)
    }

    pub(super) fn spawn(app: tauri::AppHandle) -> Result<WindowHandle> {
        if APP.set(app).is_err() {
            return Err(anyhow!("the session-end window was already started"));
        }
        let (ready_tx, ready_rx) = std::sync::mpsc::channel::<Result<isize>>();
        std::thread::Builder::new()
            .name("session-end".to_string())
            .spawn(move || window_thread(ready_tx))
            .map_err(|e| anyhow!("failed to spawn the session-end thread: {e}"))?;
        let raw = ready_rx
            .recv()
            .map_err(|e| anyhow!("session-end thread exited during init: {e}"))??;
        Ok(WindowHandle(raw))
    }

    pub(super) fn close(window: WindowHandle) {
        WINDOW.store(0, Ordering::Release);
        // SAFETY: posting to a window this module created; a stale handle only fails the post.
        unsafe {
            let _ = PostMessageW(Some(hwnd(window.0)), WM_CLOSE, WPARAM(0), LPARAM(0));
        }
    }

    /// Tells the window's thread that the in-flight count changed. A no-op before the window
    /// exists; the window syncs once on creation, so an earlier change is not lost.
    pub(super) fn post_send_state() {
        let raw = WINDOW.load(Ordering::Acquire);
        if raw == 0 {
            return;
        }
        // SAFETY: posting a private message to this module's window; no pointers are passed.
        unsafe {
            let _ = PostMessageW(Some(hwnd(raw)), WM_APP_SEND_STATE, WPARAM(0), LPARAM(0));
        }
    }

    fn window_thread(ready: std::sync::mpsc::Sender<Result<isize>>) {
        // SAFETY: class registration, window creation, the pump and teardown all run on this
        // one thread, which owns the window.
        unsafe {
            let instance: HINSTANCE = match GetModuleHandleW(None) {
                Ok(module) => module.into(),
                Err(e) => {
                    let _ = ready.send(Err(anyhow!("GetModuleHandleW failed: {e}")));
                    return;
                }
            };
            let class_name = w!("ScreenSearchSessionEnd");
            let class = WNDCLASSW {
                lpfnWndProc: Some(window_proc),
                hInstance: instance,
                lpszClassName: class_name,
                ..Default::default()
            };
            if RegisterClassW(&class) == 0 {
                let _ = ready.send(Err(anyhow!("RegisterClassW failed")));
                return;
            }
            // Top-level (no parent, not `HWND_MESSAGE`) so it receives the session messages;
            // never shown (no `WS_VISIBLE`) and kept off the taskbar (`WS_EX_TOOLWINDOW`).
            let window = match CreateWindowExW(
                WS_EX_TOOLWINDOW,
                class_name,
                w!("ScreenSearch session end"),
                WINDOW_STYLE(0),
                0,
                0,
                0,
                0,
                None,
                None,
                Some(instance),
                None,
            ) {
                Ok(window) => window,
                Err(e) => {
                    let _ = ready.send(Err(anyhow!("CreateWindowExW failed: {e}")));
                    return;
                }
            };
            let raw = window.0 as isize;
            WINDOW.store(raw, Ordering::Release);
            // A send may have started before the window existed.
            sync_block_reason(window);
            let _ = ready.send(Ok(raw));

            let mut msg = MSG::default();
            loop {
                let ret = GetMessageW(&mut msg, None, 0, 0);
                if ret.0 <= 0 {
                    break;
                }
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
    }

    /// Registers or removes the block reason to match the in-flight count. Runs on the window's
    /// thread only.
    fn sync_block_reason(window: HWND) {
        let registered = REASON_REGISTERED.with(Cell::get);
        let change = block_reason_change(SENDS_IN_FLIGHT.load(Ordering::Acquire), registered);
        // SAFETY: `window` was created by this thread, which these calls require.
        match change {
            Some(BlockReasonChange::Create) => unsafe {
                match ShutdownBlockReasonCreate(window, w!("Sending a report to Telegram")) {
                    Ok(()) => REASON_REGISTERED.with(|r| r.set(true)),
                    Err(e) => {
                        tracing::warn!(error = %e, "could not register the shutdown block reason")
                    }
                }
            },
            Some(BlockReasonChange::Destroy) => unsafe {
                let _ = ShutdownBlockReasonDestroy(window);
                REASON_REGISTERED.with(|r| r.set(false));
            },
            None => {}
        }
    }

    unsafe extern "system" fn window_proc(
        window: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        match classify(msg, wparam.0, lparam.0) {
            SessionEndAction::AnswerYes => return LRESULT(1),
            SessionEndAction::Shutdown => {
                if let Some(app) = APP.get() {
                    end_session(app, is_restart_manager_close(lparam.0));
                }
                return LRESULT(0);
            }
            SessionEndAction::Ignore => {}
        }
        match msg {
            m if m == WM_APP_SEND_STATE => {
                sync_block_reason(window);
                LRESULT(0)
            }
            WM_DESTROY => {
                // SAFETY: ends this thread's own message loop.
                unsafe { PostQuitMessage(0) };
                LRESULT(0)
            }
            // SAFETY: default handling for every other message of this window.
            _ => unsafe { DefWindowProcW(window, msg, wparam, lparam) },
        }
    }

    /// The confirmed end: the one graceful shutdown under the budget, the marker only on
    /// completion, the log flush always, then the process ends (`03 §7d`).
    fn end_session(app: &tauri::AppHandle, restart_manager: bool) -> ! {
        tracing::info!(
            budget_ms = SESSION_END_BUDGET_MS,
            restart_manager,
            "windows session ending; running the graceful shutdown"
        );
        run_session_end(
            crate::graceful_shutdown(app),
            Duration::from_millis(SESSION_END_BUDGET_MS),
            || crate::mark_clean_exit(app),
            crate::crash_trace::flush_logs,
        );
        std::process::exit(0)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use std::time::Duration;

    use super::*;
    use crate::crash_trace;

    const WM_CLOSE: u32 = 0x0010;
    const WM_PAINT: u32 = 0x000F;

    #[test]
    fn query_end_session_is_answered_yes_and_starts_nothing() {
        // `AnswerYes` is the whole response: the window procedure returns TRUE and runs no
        // shutdown, with or without the Restart Manager flag.
        assert_eq!(
            classify(WM_QUERYENDSESSION, 0, 0),
            SessionEndAction::AnswerYes
        );
        assert_eq!(
            classify(WM_QUERYENDSESSION, 0, ENDSESSION_CLOSEAPP),
            SessionEndAction::AnswerYes
        );
    }

    #[test]
    fn end_session_with_false_wparam_is_ignored() {
        assert_eq!(classify(WM_ENDSESSION, 0, 0), SessionEndAction::Ignore);
        assert_eq!(
            classify(WM_ENDSESSION, 0, ENDSESSION_CLOSEAPP),
            SessionEndAction::Ignore
        );
    }

    #[test]
    fn end_session_with_true_wparam_shuts_down() {
        assert_eq!(classify(WM_ENDSESSION, 1, 0), SessionEndAction::Shutdown);
        assert!(!is_restart_manager_close(0));
    }

    #[test]
    fn restart_manager_close_is_treated_as_a_quit() {
        assert_eq!(
            classify(WM_ENDSESSION, 1, ENDSESSION_CLOSEAPP),
            SessionEndAction::Shutdown
        );
        assert!(is_restart_manager_close(ENDSESSION_CLOSEAPP));
    }

    #[test]
    fn other_messages_are_ignored() {
        for msg in [WM_CLOSE, WM_PAINT, WM_APP_SEND_STATE] {
            assert_eq!(classify(msg, 1, 1), SessionEndAction::Ignore);
        }
    }

    #[test]
    fn budget_is_the_spec_value() {
        assert_eq!(SESSION_END_BUDGET_MS, 4000);
    }

    fn marker_exists(dir: &std::path::Path) -> bool {
        dir.join(crash_trace::RUN_MARKER).exists()
    }

    #[test]
    fn marker_survives_a_shutdown_that_exceeds_the_budget() {
        let dir = tempfile::tempdir().unwrap();
        crash_trace::mark_run_started(dir.path(), 1_000, 0);
        assert!(marker_exists(dir.path()));
        let flushed = AtomicUsize::new(0);

        let completed = run_session_end(
            std::future::pending::<()>(),
            Duration::from_millis(50),
            || crash_trace::clear_run_marker(dir.path()),
            || {
                flushed.fetch_add(1, Ordering::SeqCst);
            },
        );

        assert!(!completed);
        assert!(
            marker_exists(dir.path()),
            "a shutdown cut off by the budget must leave the marker"
        );
        assert_eq!(
            flushed.load(Ordering::SeqCst),
            1,
            "the log is flushed anyway"
        );
    }

    #[test]
    fn marker_is_cleared_after_a_shutdown_inside_the_budget() {
        let dir = tempfile::tempdir().unwrap();
        crash_trace::mark_run_started(dir.path(), 1_000, 0);
        let steps = Arc::new(AtomicUsize::new(0));
        let flushed_after = Arc::new(AtomicUsize::new(0));

        let shutdown_steps = steps.clone();
        let completed = run_session_end(
            async move {
                // A shutdown that really awaits (timer-driven), well inside the budget.
                tokio::time::sleep(Duration::from_millis(20)).await;
                shutdown_steps.fetch_add(1, Ordering::SeqCst);
            },
            Duration::from_millis(SESSION_END_BUDGET_MS),
            || crash_trace::clear_run_marker(dir.path()),
            || {
                // The flush comes after the shutdown finished.
                flushed_after.store(steps.load(Ordering::SeqCst), Ordering::SeqCst);
            },
        );

        assert!(completed);
        assert!(!marker_exists(dir.path()));
        assert_eq!(flushed_after.load(Ordering::SeqCst), 1);
        // The next start reads no marker, so it reports a clean previous run.
        assert_eq!(
            crash_trace::mark_run_started(dir.path(), 2_000, 0),
            crash_trace::PreviousRun::Clean
        );
    }

    #[test]
    fn a_second_end_session_is_harmless() {
        let dir = tempfile::tempdir().unwrap();
        crash_trace::mark_run_started(dir.path(), 1_000, 0);
        let runs = AtomicUsize::new(0);
        let flushes = AtomicUsize::new(0);
        for _ in 0..2 {
            let completed = run_session_end(
                async {
                    runs.fetch_add(1, Ordering::SeqCst);
                },
                Duration::from_millis(SESSION_END_BUDGET_MS),
                || crash_trace::clear_run_marker(dir.path()),
                || {
                    flushes.fetch_add(1, Ordering::SeqCst);
                },
            );
            assert!(completed);
            assert!(!marker_exists(dir.path()));
        }
        assert_eq!(runs.load(Ordering::SeqCst), 2);
        assert_eq!(flushes.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn block_reason_follows_sends_in_flight() {
        assert_eq!(block_reason_change(0, false), None);
        assert_eq!(
            block_reason_change(1, false),
            Some(BlockReasonChange::Create)
        );
        assert_eq!(block_reason_change(2, true), None);
        assert_eq!(
            block_reason_change(0, true),
            Some(BlockReasonChange::Destroy)
        );
    }

    #[test]
    fn send_guard_counts_in_flight_sends() {
        // Other tests do not touch the counter; read it relative to its current value.
        let before = SENDS_IN_FLIGHT.load(Ordering::SeqCst);
        let first = TelegramSendInFlight::begin();
        let second = TelegramSendInFlight::begin();
        assert_eq!(SENDS_IN_FLIGHT.load(Ordering::SeqCst), before + 2);
        drop(first);
        assert_eq!(SENDS_IN_FLIGHT.load(Ordering::SeqCst), before + 1);
        drop(second);
        assert_eq!(SENDS_IN_FLIGHT.load(Ordering::SeqCst), before);
    }
}

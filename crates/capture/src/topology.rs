//! Display-topology watcher for the capture supervisor (`03 §7k`, A159 trigger 3).
//!
//! Windows sends `WM_DISPLAYCHANGE` only to **top-level** windows; a message-only
//! (`HWND_MESSAGE`) window never receives it. So this module owns a hidden, never-shown
//! top-level `WS_POPUP` window (tool-window style, so it can never reach the taskbar or
//! Alt+Tab) on its own message-pump thread. A display attach/detach, a resolution change and a
//! scale change all raise `WM_DISPLAYCHANGE`, usually in a burst; the pure [`Debouncer`] turns
//! a burst into one signal [`TOPOLOGY_DEBOUNCE`] after the last message.
//!
//! The window is owned by the capture source and torn down when it drops (stop, reload or a
//! supervised rebuild): `WM_CLOSE` → `DestroyWindow` → `WM_QUIT` → join.

use std::time::{Duration, Instant};

/// Quiet period after the last `WM_DISPLAYCHANGE` before one topology signal fires.
pub const TOPOLOGY_DEBOUNCE: Duration = Duration::from_secs(2);

/// What the pump should do after [`Debouncer::poll`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DebouncePoll {
    /// No change is pending.
    Idle,
    /// A change is pending; poll again after this long.
    Wait(Duration),
    /// The burst is over: signal one topology change (the pending state is cleared).
    Fire,
}

/// Pure trailing-edge debounce: every event pushes the deadline to `event + quiet`; the
/// signal fires once, when polled at or after the deadline.
#[derive(Debug, Clone)]
pub(crate) struct Debouncer {
    quiet: Duration,
    due: Option<Instant>,
}

impl Debouncer {
    pub(crate) fn new(quiet: Duration) -> Self {
        Self { quiet, due: None }
    }

    /// Records an event at `now`; returns how long to wait before polling.
    pub(crate) fn on_event(&mut self, now: Instant) -> Duration {
        self.due = Some(now + self.quiet);
        self.quiet
    }

    pub(crate) fn poll(&mut self, now: Instant) -> DebouncePoll {
        match self.due {
            None => DebouncePoll::Idle,
            Some(due) if now >= due => {
                self.due = None;
                DebouncePoll::Fire
            }
            Some(due) => DebouncePoll::Wait(due - now),
        }
    }
}

#[cfg(windows)]
pub(crate) use win::TopologyWatcher;

#[cfg(windows)]
mod win {
    use std::cell::RefCell;
    use std::sync::{Arc, OnceLock};
    use std::time::Instant;

    use anyhow::{anyhow, Result};
    use windows::core::{w, PCWSTR};
    use windows::Win32::Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, WPARAM};
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::System::Threading::GetCurrentThreadId;
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetMessageW, KillTimer,
        PostMessageW, PostQuitMessage, PostThreadMessageW, RegisterClassExW, SetTimer,
        TranslateMessage, MSG, WINDOW_EX_STYLE, WM_CLOSE, WM_DESTROY, WM_DISPLAYCHANGE, WM_QUIT,
        WM_TIMER, WNDCLASSEXW, WS_EX_TOOLWINDOW, WS_POPUP,
    };

    use super::{DebouncePoll, Debouncer, TOPOLOGY_DEBOUNCE};

    const CLASS_NAME: PCWSTR = w!("ScreenSearchDisplayTopology");
    const DEBOUNCE_TIMER: usize = 1;

    /// Called once per debounced topology change, on the pump thread. Must be cheap.
    pub(crate) type TopologySink = Arc<dyn Fn() + Send + Sync>;

    struct PumpState {
        debouncer: Debouncer,
        sink: TopologySink,
    }

    thread_local! {
        /// The pump thread's state; the window procedure runs on that same thread.
        static PUMP: RefCell<Option<PumpState>> = const { RefCell::new(None) };
    }

    /// A running watcher. Dropping it destroys the window and joins the pump thread.
    pub(crate) struct TopologyWatcher {
        /// The hidden window's handle as an integer (an `HWND` is not `Send`).
        hwnd: isize,
        thread_id: u32,
        join: Option<std::thread::JoinHandle<()>>,
    }

    impl TopologyWatcher {
        /// Creates the hidden window on a new pump thread; returns once it exists.
        pub(crate) fn start(sink: TopologySink) -> Result<Self> {
            let (ready_tx, ready_rx) = std::sync::mpsc::channel::<Result<(isize, u32)>>();
            let join = std::thread::Builder::new()
                .name("display-topology".to_string())
                .spawn(move || pump_main(sink, ready_tx))
                .map_err(|e| anyhow!("failed to spawn display-topology thread: {e}"))?;
            match ready_rx.recv() {
                Ok(Ok((hwnd, thread_id))) => Ok(Self {
                    hwnd,
                    thread_id,
                    join: Some(join),
                }),
                Ok(Err(e)) => {
                    let _ = join.join();
                    Err(e)
                }
                Err(e) => Err(anyhow!("display-topology thread exited during init: {e}")),
            }
        }
    }

    impl Drop for TopologyWatcher {
        fn drop(&mut self) {
            let hwnd = HWND(self.hwnd as *mut core::ffi::c_void);
            // SAFETY: posting to a window this watcher created; the pump destroys it on
            // `WM_CLOSE` and quits on `WM_DESTROY`. If the post fails (window already gone),
            // quit the pump directly so the join below cannot hang.
            unsafe {
                if PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0)).is_err() {
                    let _ = PostThreadMessageW(self.thread_id, WM_QUIT, WPARAM(0), LPARAM(0));
                }
            }
            if let Some(join) = self.join.take() {
                let _ = join.join();
            }
        }
    }

    /// Registers the window class once per process (re-registration by a later watcher would
    /// fail with "class already exists").
    fn register_class(instance: HINSTANCE) -> Result<()> {
        static REGISTERED: OnceLock<std::result::Result<(), String>> = OnceLock::new();
        REGISTERED
            .get_or_init(|| {
                let class = WNDCLASSEXW {
                    cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
                    lpfnWndProc: Some(window_proc),
                    hInstance: instance,
                    lpszClassName: CLASS_NAME,
                    ..Default::default()
                };
                // SAFETY: a fully initialized class description with a static name.
                if unsafe { RegisterClassExW(&class) } == 0 {
                    Err(windows::core::Error::from_thread().to_string())
                } else {
                    Ok(())
                }
            })
            .clone()
            .map_err(|e| anyhow!("RegisterClassExW failed: {e}"))
    }

    fn pump_main(sink: TopologySink, ready: std::sync::mpsc::Sender<Result<(isize, u32)>>) {
        PUMP.with(|cell| {
            *cell.borrow_mut() = Some(PumpState {
                debouncer: Debouncer::new(TOPOLOGY_DEBOUNCE),
                sink,
            })
        });
        // SAFETY: module handle of this executable; window creation on this thread.
        let created = unsafe {
            GetModuleHandleW(None)
                .map_err(|e| anyhow!("GetModuleHandleW failed: {e}"))
                .and_then(|module| {
                    let instance = HINSTANCE(module.0);
                    register_class(instance)?;
                    // Hidden top-level popup: never shown (no `WS_VISIBLE`), zero size, no
                    // owner. Top-level is required to receive the `WM_DISPLAYCHANGE` broadcast.
                    CreateWindowExW(
                        WINDOW_EX_STYLE(WS_EX_TOOLWINDOW.0),
                        CLASS_NAME,
                        w!(""),
                        WS_POPUP,
                        0,
                        0,
                        0,
                        0,
                        None,
                        None,
                        Some(instance),
                        None,
                    )
                    .map_err(|e| anyhow!("CreateWindowExW failed: {e}"))
                })
        };
        let hwnd = match created {
            Ok(hwnd) => hwnd,
            Err(e) => {
                let _ = ready.send(Err(e));
                PUMP.with(|cell| *cell.borrow_mut() = None);
                return;
            }
        };
        // SAFETY: thread-id read with no arguments.
        let thread_id = unsafe { GetCurrentThreadId() };
        let _ = ready.send(Ok((hwnd.0 as isize, thread_id)));

        // SAFETY: standard message loop for the window created on this thread. `GetMessageW`
        // returns 0 on `WM_QUIT` and -1 on error; both end the loop.
        unsafe {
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
        PUMP.with(|cell| *cell.borrow_mut() = None);
    }

    /// Arms (or re-arms, same id) the debounce timer for `wait`.
    fn arm(hwnd: HWND, wait: std::time::Duration) {
        let ms = u32::try_from(wait.as_millis()).unwrap_or(u32::MAX).max(1);
        // SAFETY: a timer on our own window; re-using the id replaces the pending one.
        unsafe {
            let _ = SetTimer(Some(hwnd), DEBOUNCE_TIMER, ms, None);
        }
    }

    unsafe extern "system" fn window_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        match msg {
            WM_DISPLAYCHANGE => {
                let wait = PUMP.with(|cell| {
                    cell.borrow_mut()
                        .as_mut()
                        .map(|s| s.debouncer.on_event(Instant::now()))
                });
                if let Some(wait) = wait {
                    arm(hwnd, wait);
                }
                LRESULT(0)
            }
            WM_TIMER if wparam.0 == DEBOUNCE_TIMER => {
                let poll = PUMP.with(|cell| {
                    cell.borrow_mut().as_mut().map(|s| {
                        let poll = s.debouncer.poll(Instant::now());
                        (poll, s.sink.clone())
                    })
                });
                match poll {
                    Some((DebouncePoll::Wait(wait), _)) => arm(hwnd, wait),
                    Some((DebouncePoll::Fire, sink)) => {
                        let _ = KillTimer(Some(hwnd), DEBOUNCE_TIMER);
                        sink();
                    }
                    Some((DebouncePoll::Idle, _)) | None => {
                        let _ = KillTimer(Some(hwnd), DEBOUNCE_TIMER);
                    }
                }
                LRESULT(0)
            }
            WM_CLOSE => {
                let _ = DestroyWindow(hwnd);
                LRESULT(0)
            }
            WM_DESTROY => {
                PostQuitMessage(0);
                LRESULT(0)
            }
            _ => DefWindowProcW(hwnd, msg, wparam, lparam),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_single_change_fires_once_after_the_quiet_period() {
        let t0 = Instant::now();
        let mut d = Debouncer::new(TOPOLOGY_DEBOUNCE);
        assert_eq!(d.poll(t0), DebouncePoll::Idle);
        assert_eq!(d.on_event(t0), TOPOLOGY_DEBOUNCE);
        assert_eq!(
            d.poll(t0 + Duration::from_millis(500)),
            DebouncePoll::Wait(TOPOLOGY_DEBOUNCE - Duration::from_millis(500))
        );
        assert_eq!(d.poll(t0 + TOPOLOGY_DEBOUNCE), DebouncePoll::Fire);
        assert_eq!(
            d.poll(t0 + TOPOLOGY_DEBOUNCE * 2),
            DebouncePoll::Idle,
            "fires once"
        );
    }

    #[test]
    fn a_burst_fires_once_after_the_last_message() {
        let t0 = Instant::now();
        let mut d = Debouncer::new(TOPOLOGY_DEBOUNCE);
        // A resolution change typically raises several messages within a second.
        for ms in [0_u64, 300, 900, 1_500] {
            d.on_event(t0 + Duration::from_millis(ms));
        }
        let last = t0 + Duration::from_millis(1_500);
        // The first message's deadline has passed, but the burst is still settling.
        assert_eq!(
            d.poll(t0 + TOPOLOGY_DEBOUNCE),
            DebouncePoll::Wait(last + TOPOLOGY_DEBOUNCE - (t0 + TOPOLOGY_DEBOUNCE))
        );
        assert_eq!(d.poll(last + TOPOLOGY_DEBOUNCE), DebouncePoll::Fire);
        assert_eq!(d.poll(last + TOPOLOGY_DEBOUNCE * 3), DebouncePoll::Idle);
    }

    #[test]
    fn a_change_after_a_fire_starts_a_new_episode() {
        let t0 = Instant::now();
        let mut d = Debouncer::new(TOPOLOGY_DEBOUNCE);
        d.on_event(t0);
        assert_eq!(d.poll(t0 + TOPOLOGY_DEBOUNCE), DebouncePoll::Fire);
        let t1 = t0 + Duration::from_secs(10);
        d.on_event(t1);
        assert_eq!(d.poll(t1 + TOPOLOGY_DEBOUNCE), DebouncePoll::Fire);
    }
}

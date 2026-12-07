//! Windows logoff, restart and shutdown. Release builds have no console, so these never
//! reach the tray as console events (`ctrlc`); Windows asks every top-level window
//! instead, with `WM_QUERYENDSESSION` and then `WM_ENDSESSION`. A hidden top-level window
//! on its own thread hears them (a message-only window would not: they are broadcast).
//!
//! On `WM_ENDSESSION` the tray quits as from its menu, and the window procedure holds
//! the session open, showing why, until the app reports it has finished (so
//! `auto_stop_daemon` can stop the daemon) or `GRACE` runs out.

use std::{
    cell::RefCell,
    panic::{self, AssertUnwindSafe},
    sync::{mpsc, Arc, Condvar, Mutex},
    thread::{self, JoinHandle},
    time::Duration,
};
use windows::{
    core::{w, Error, Result, PCWSTR},
    Win32::{
        Foundation::{
            ERROR_CLASS_ALREADY_EXISTS, E_UNEXPECTED, HINSTANCE, HWND, LPARAM, LRESULT,
            WIN32_ERROR, WPARAM,
        },
        System::{
            LibraryLoader::GetModuleHandleW,
            Shutdown::{ShutdownBlockReasonCreate, ShutdownBlockReasonDestroy},
        },
        UI::WindowsAndMessaging::{
            CreateWindowExW, DefWindowProcW, DispatchMessageW, GetMessageW, PostMessageW,
            PostQuitMessage, RegisterClassW, TranslateMessage, MSG, WINDOW_EX_STYLE, WM_CLOSE,
            WM_DESTROY, WM_ENDSESSION, WM_QUERYENDSESSION, WNDCLASSW, WS_OVERLAPPED,
        },
    },
};

/// Long enough for `paseo daemon stop`; Windows shows the reason after about five
/// seconds and lets the user end the session anyway.
const GRACE: Duration = Duration::from_secs(20);
const CLASS: PCWSTR = w!("paseo-tray-session");
const REASON: PCWSTR = w!("Stopping the Paseo daemon…");

/// The session window, never null: a null window would make `PostMessageW` post to the
/// calling thread instead.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Window(HWND);

// SAFETY: a window handle is a system-wide identifier, not a pointer into this process;
// it is only posted to from other threads, which Win32 allows from any thread.
unsafe impl Send for Window {}

pub struct SessionEnd {
    window: Window,
    done: Arc<Done>,
    thread: Option<JoinHandle<()>>,
}

impl SessionEnd {
    /// Calls `on_end` on the window's thread when the session ends; it should start the
    /// app's shutdown, which reports back by dropping the `SessionEnd`.
    pub fn spawn(on_end: impl Fn() + Send + 'static) -> Result<SessionEnd> {
        Self::spawn_with_grace(on_end, GRACE)
    }

    fn spawn_with_grace(on_end: impl Fn() + Send + 'static, grace: Duration) -> Result<SessionEnd> {
        let done = Arc::new(Done::default());
        let (created, window) = mpsc::channel();
        let thread = thread::Builder::new().name("session-end".into()).spawn({
            let done = done.clone();
            move || {
                STATE.set(Some(State {
                    on_end: Box::new(on_end),
                    done,
                    grace,
                }));
                let window = create_window();
                let ok = window.is_ok();
                let _ = created.send(window);
                if ok {
                    pump();
                }
            }
        })?;
        match window.recv() {
            Ok(Ok(window)) => Ok(SessionEnd {
                window,
                done,
                thread: Some(thread),
            }),
            Ok(Err(e)) => {
                let _ = thread.join();
                Err(e)
            }
            Err(_) => {
                let _ = thread.join();
                Err(Error::new(E_UNEXPECTED, "the session window thread failed"))
            }
        }
    }
}

impl Drop for SessionEnd {
    /// The app has finished: a pending `WM_ENDSESSION` may return, and the window closes.
    fn drop(&mut self) {
        self.done.finish();
        // SAFETY: posting to our window; if it is already gone, the call fails.
        let posted =
            unsafe { PostMessageW(Some(self.window.0), WM_CLOSE, WPARAM(0), LPARAM(0)) }.is_ok();
        let Some(thread) = self.thread.take() else {
            return;
        };
        // Unposted (a full queue), the close never arrives and a join would hang the
        // app's exit; the thread then ends with the process instead.
        if posted || thread.is_finished() {
            let _ = thread.join();
        }
    }
}

#[derive(Default)]
struct Done {
    finished: Mutex<bool>,
    changed: Condvar,
}

impl Done {
    fn finish(&self) {
        *self.finished.lock().unwrap_or_else(|e| e.into_inner()) = true;
        self.changed.notify_all();
    }

    fn wait(&self, timeout: Duration) {
        let finished = self.finished.lock().unwrap_or_else(|e| e.into_inner());
        let _ = self
            .changed
            .wait_timeout_while(finished, timeout, |finished| !*finished);
    }
}

/// The window procedure's context, on the window's thread.
struct State {
    on_end: Box<dyn Fn()>,
    done: Arc<Done>,
    grace: Duration,
}

thread_local! {
    static STATE: RefCell<Option<State>> = const { RefCell::new(None) };
}

fn create_window() -> Result<Window> {
    // SAFETY: our own module.
    let instance = HINSTANCE::from(unsafe { GetModuleHandleW(PCWSTR::null()) }?);
    let class = WNDCLASSW {
        lpfnWndProc: Some(window_proc),
        hInstance: instance,
        lpszClassName: CLASS,
        ..Default::default()
    };
    // SAFETY: the class names a static string and a procedure that live forever.
    if unsafe { RegisterClassW(&class) } == 0 {
        let error = Error::from_thread();
        if WIN32_ERROR::from_error(&error) != Some(ERROR_CLASS_ALREADY_EXISTS) {
            return Err(error);
        }
    }
    // Top-level and never shown.
    // SAFETY: the class registered above; static strings.
    let hwnd = unsafe {
        CreateWindowExW(
            WINDOW_EX_STYLE::default(),
            CLASS,
            CLASS,
            WS_OVERLAPPED,
            0,
            0,
            0,
            0,
            None,
            None,
            Some(instance),
            None,
        )
    }?;
    Ok(Window(hwnd))
}

/// Runs until the window is destroyed.
fn pump() {
    let mut message = MSG::default();
    // SAFETY: a standard message loop on the thread that owns the window.
    unsafe {
        while GetMessageW(&mut message, None, 0, 0).0 > 0 {
            let _ = TranslateMessage(&message);
            DispatchMessageW(&message);
        }
    }
}

unsafe extern "system" fn window_proc(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match message {
        // Allow it; the work happens once the session really ends.
        WM_QUERYENDSESSION => LRESULT(1),
        WM_ENDSESSION => {
            if wparam.0 != 0 {
                end_session(hwnd);
            }
            LRESULT(0)
        }
        WM_DESTROY => {
            // SAFETY: on the thread whose loop should end.
            unsafe { PostQuitMessage(0) };
            LRESULT(0)
        }
        // SAFETY: the default for everything else, including `WM_CLOSE` (destroying).
        _ => unsafe { DefWindowProcW(hwnd, message, wparam, lparam) },
    }
}

/// Quits the app and holds the session until it has finished, or for the grace period.
fn end_session(hwnd: HWND) {
    let Some((done, grace)) = STATE.with_borrow(|state| {
        let state = state.as_ref()?;
        // A panic must not unwind into Windows (that aborts the process mid-logoff), and
        // an app that was never told to quit has nothing to wait for.
        panic::catch_unwind(AssertUnwindSafe(|| (state.on_end)())).ok()?;
        Some((state.done.clone(), state.grace))
    }) else {
        return;
    };
    // SAFETY: our window; the reason is static and copied by the call.
    let blocked = unsafe { ShutdownBlockReasonCreate(hwnd, REASON) }.is_ok();
    done.wait(grace);
    if blocked {
        // SAFETY: pairs the successful call above.
        let _ = unsafe { ShutdownBlockReasonDestroy(hwnd) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;
    use windows::Win32::UI::WindowsAndMessaging::{
        GetAncestor, GetDesktopWindow, IsWindow, SendMessageW, GA_PARENT,
    };

    /// Broadcasts reach top-level windows, whose parent is the desktop; a message-only
    /// window's is not.
    #[test]
    fn the_window_is_top_level() {
        let session = SessionEnd::spawn(|| {}).unwrap();
        // SAFETY: queries about our own window.
        let parent = unsafe { GetAncestor(session.window.0, GA_PARENT) };
        // SAFETY: no arguments.
        assert_eq!(parent, unsafe { GetDesktopWindow() });
    }

    fn send(session: &SessionEnd, message: u32, wparam: usize) -> isize {
        // SAFETY: a message to our own window, answered on its thread.
        unsafe { SendMessageW(session.window.0, message, Some(WPARAM(wparam)), None) }.0
    }

    #[test]
    fn the_session_ends_once_the_app_has_quit() {
        let (ended, on_end) = mpsc::channel();
        let session = SessionEnd::spawn(move || {
            let _ = ended.send(());
        })
        .unwrap();
        assert_eq!(send(&session, WM_QUERYENDSESSION, 0), 1, "allowed");
        assert_eq!(send(&session, WM_ENDSESSION, 0), 0);
        assert!(on_end.try_recv().is_err(), "a cancelled end is no end");

        // The app quits on its own time, then reports that it has finished.
        let done = session.done.clone();
        let app = thread::spawn(move || {
            on_end.recv_timeout(Duration::from_secs(2)).unwrap();
            thread::sleep(Duration::from_millis(200));
            done.finish();
        });
        let start = Instant::now();
        assert_eq!(send(&session, WM_ENDSESSION, 1), 0);
        let held = start.elapsed();
        app.join().unwrap();
        assert!(
            held >= Duration::from_millis(200),
            "held until finished: {held:?}"
        );
        assert!(held < Duration::from_secs(5), "{held:?}");

        let window = session.window;
        let start = Instant::now();
        drop(session);
        assert!(start.elapsed() < Duration::from_secs(1));
        // SAFETY: only asks whether the handle still names a window.
        assert!(!unsafe { IsWindow(Some(window.0)) }.as_bool(), "closed");
    }

    #[test]
    fn an_app_that_never_finishes_holds_the_session_only_for_the_grace_period() {
        let session = SessionEnd::spawn_with_grace(|| {}, Duration::from_millis(300)).unwrap();
        let start = Instant::now();
        send(&session, WM_ENDSESSION, 1);
        let held = start.elapsed();
        assert!(held >= Duration::from_millis(300), "{held:?}");
        assert!(held < Duration::from_secs(3), "{held:?}");
    }

    #[test]
    fn a_panicking_handler_neither_aborts_nor_holds_the_session() {
        let session = SessionEnd::spawn(|| panic!("handler failed")).unwrap();
        let start = Instant::now();
        assert_eq!(send(&session, WM_ENDSESSION, 1), 0);
        assert!(start.elapsed() < Duration::from_secs(5));
        let start = Instant::now();
        drop(session);
        assert!(start.elapsed() < Duration::from_secs(1), "still closes");
    }

    /// If the close cannot be posted, exiting must not wait on a thread that never ends.
    #[test]
    fn a_close_that_cannot_be_posted_does_not_hang_the_exit() {
        // A window that no longer exists.
        let closed = SessionEnd::spawn(|| {}).unwrap();
        let window = closed.window;
        drop(closed);
        let (release, wait) = mpsc::channel::<()>();
        let session = SessionEnd {
            window,
            done: Arc::default(),
            thread: Some(thread::spawn(move || {
                let _ = wait.recv();
            })),
        };
        let start = Instant::now();
        drop(session);
        assert!(start.elapsed() < Duration::from_secs(1));
        drop(release);
    }

    #[test]
    fn quitting_from_the_menu_closes_the_window() {
        let session = SessionEnd::spawn(|| panic!("the session did not end")).unwrap();
        let start = Instant::now();
        drop(session);
        assert!(start.elapsed() < Duration::from_secs(1));
    }
}

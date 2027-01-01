//! The title's life cycle. A console title is never told it is closing:
//! quitting it or launching a new game first suspends it (its suspend
//! routines run, and it has a second to save) and then ends the process.
//! Closing the title's window does the same here; a new launch then starts
//! `larp` again, which waits for this process to be gone.
#![allow(non_snake_case)]
#![allow(clippy::not_unsafe_ptr_arg_deref)]
#![allow(clippy::too_many_arguments)]

use std::collections::HashMap;
use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Condvar, LazyLock, Mutex};
use std::thread::ThreadId;
use std::time::Duration;

use windows_sys::Win32::Foundation::{
    GetLastError, HINSTANCE, HWND, LPARAM, LRESULT, RECT, SetLastError, WPARAM,
};
use windows_sys::Win32::System::Threading::{GetCurrentProcess, TerminateProcess};
use windows_sys::Win32::UI::WindowsAndMessaging::{self as wm, HMENU};
use windows_sys::core::{PCSTR, PCWSTR};

use crate::{HleModule, hle_export};

type Routine = extern "system" fn(quiesced: u8, context: *mut c_void);

// Port of VIctory's constrained-before-quiesced delivery. A desktop host
// does not deliver the constrained notification on a title window close.
type Registration = (usize, Routine, usize);
struct Subscribers {
    entries: Vec<Registration>,
    running: Vec<(usize, ThreadId)>,
}
struct Notifications {
    subscribers: Mutex<Subscribers>,
    done: Condvar,
}
impl Notifications {
    const fn new() -> Self {
        Self { subscribers: Mutex::new(Subscribers { entries: Vec::new(), running: Vec::new() }), done: Condvar::new() }
    }

    fn register(&self, routine: Option<Routine>, context: *mut c_void, out: *mut usize) -> u32 {
        let Some(routine) = routine else { return ERROR_INVALID_PARAMETER };
        if out.is_null() { return ERROR_INVALID_PARAMETER; }
        static NEXT: AtomicUsize = AtomicUsize::new(1);
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        let mut state = self.subscribers.lock().unwrap_or_else(|e| e.into_inner());
        // SAFETY: the title provides room for its token; publish it before the callback can run.
        unsafe { out.write(id) };
        state.entries.push((id, routine, context as usize));
        0
    }

    fn unregister(&self, id: usize) {
        let me = std::thread::current().id();
        let mut state = self.subscribers.lock().unwrap_or_else(|e| e.into_inner());
        state.entries.retain(|entry| entry.0 != id);
        while state.running.iter().any(|t| t.0 == id && t.1 != me) {
            state = self.done.wait(state).unwrap_or_else(|e| e.into_inner());
        }
    }

    fn notify(&self) {
        let ids: Vec<_> = self.subscribers.lock().unwrap_or_else(|e| e.into_inner()).entries.iter().map(|e| e.0).collect();
        let me = std::thread::current().id();
        for id in ids {
            let mut state = self.subscribers.lock().unwrap_or_else(|e| e.into_inner());
            let Some((_, routine, context)) = state.entries.iter().find(|e| e.0 == id).copied() else { continue };
            state.running.push((id, me));
            drop(state);
            routine(1, context as *mut c_void);
            let mut state = self.subscribers.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(i) = state.running.iter().rposition(|v| *v == (id, me)) { state.running.swap_remove(i); }
            drop(state);
            self.done.notify_all();
        }
    }
}

static CONSTRAINED: Notifications = Notifications::new();
static ROUTINES: Notifications = Notifications::new();

fn constrain_then_suspend(constrained: &Notifications, suspend: &Notifications) {
    constrained.notify();
    suspend.notify();
}

#[cfg(test)]
mod suspend_tests {
    use super::*;

    #[test]
    fn constrain_precedes_quiesce_and_can_cancel_a_later_callback() {
        struct State { suspend: Notifications, cancel: usize, calls: Mutex<Vec<u8>> }
        extern "system" fn prepare(flag: u8, ctx: *mut c_void) {
            // SAFETY: these callbacks run on this test's thread while the state lives.
            let s = unsafe { &*ctx.cast::<State>() };
            s.calls.lock().unwrap().push(flag);
            s.suspend.unregister(s.cancel);
        }
        extern "system" fn save(flag: u8, ctx: *mut c_void) {
            // SAFETY: same caller-owned test context as `prepare`.
            unsafe { &*ctx.cast::<State>() }.calls.lock().unwrap().push(1 + flag);
        }
        let mut s = State { suspend: Notifications::new(), cancel: 0, calls: Default::default() };
        let ctx = std::ptr::from_mut(&mut s).cast();
        let constrained = Notifications::new();
        let mut id = 0;
        assert_eq!(constrained.register(Some(prepare), ctx, &mut id), 0);
        assert_eq!(s.suspend.register(Some(save), ctx, &mut s.cancel), 0);
        assert_eq!(s.suspend.register(Some(save), ctx, &mut id), 0);
        constrain_then_suspend(&constrained, &s.suspend);
        assert_eq!(*s.calls.lock().unwrap(), [1, 2]);
    }
}

/// How long the console lets suspend routines run before it ends the title.
const SUSPEND_DEADLINE: Duration = Duration::from_secs(1);

/// Absolute upper bound for the entire title shutdown sequence, armed BEFORE
/// suspend routines, the shutdown callback (`then`), GPU teardown, or cache
/// saving can block.
const SHUTDOWN_DEADLINE: Duration = Duration::from_secs(3);

const ERROR_INVALID_PARAMETER: u32 = 87;

pub extern "system" fn RegisterAppStateChangeNotification(
    routine: Option<Routine>,
    context: *mut c_void,
    registration: *mut usize,
) -> u32 {
    ROUTINES.register(routine, context, registration)
}

pub extern "system" fn UnregisterAppStateChangeNotification(registration: usize) {
    ROUTINES.unregister(registration);
}

pub extern "system" fn RegisterAppConstrainedChangeNotification(
    routine: Option<Routine>, context: *mut c_void, registration: *mut usize,
) -> u32 {
    CONSTRAINED.register(routine, context, registration)
}

pub extern "system" fn UnregisterAppConstrainedChangeNotification(registration: usize) {
    CONSTRAINED.unregister(registration);
}

/// The window procedure each subclassed title window had before ours, keyed by
/// `hwnd as usize`. Kept in process-local storage rather than a Win32 window
/// property (`SetPropW`), because `SetPropW` allocates a global atom and fails
/// with `ERROR_NOT_ENOUGH_MEMORY` when the session's global atom table is
/// exhausted (#2155).
static TITLE_PROCS: LazyLock<Mutex<HashMap<usize, isize>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

pub extern "system" fn CreateWindowExW(
    ex_style: u32,
    class: PCWSTR,
    name: PCWSTR,
    style: u32,
    x: i32,
    y: i32,
    width: i32,
    height: i32,
    parent: HWND,
    menu: HMENU,
    instance: HINSTANCE,
    param: *const c_void,
) -> HWND {
    let (x, y, width, height) = fit(parent, x, y, width, height);
    // SAFETY: the title's own arguments, forwarded (the size fitted).
    let hwnd = unsafe {
        wm::CreateWindowExW(
            ex_style, class, name, style, x, y, width, height, parent, menu, instance, param,
        )
    };
    hook(hwnd);
    hwnd
}

/// See [`CreateWindowExW`].
pub extern "system" fn CreateWindowExA(
    ex_style: u32,
    class: PCSTR,
    name: PCSTR,
    style: u32,
    x: i32,
    y: i32,
    width: i32,
    height: i32,
    parent: HWND,
    menu: HMENU,
    instance: HINSTANCE,
    param: *const c_void,
) -> HWND {
    let (x, y, width, height) = fit(parent, x, y, width, height);
    // SAFETY: the title's own arguments, forwarded (the size fitted).
    let hwnd = unsafe {
        wm::CreateWindowExA(
            ex_style, class, name, style, x, y, width, height, parent, menu, instance, param,
        )
    };
    hook(hwnd);
    hwnd
}

/// A console title sizes its window to its render target (
/// the title: 3840x2160 on a Series X), which can exceed the host's screen.
/// A top-level window larger than the work area is shrunk to fit, keeping
/// its proportions, and centred; what it shows is scaled to it (the swap
/// chain stretches).
fn fit(parent: HWND, x: i32, y: i32, width: i32, height: i32) -> (i32, i32, i32, i32) {
    let mut area = RECT::default();
    // SAFETY: `area` receives the primary monitor's work area.
    let known =
        unsafe { wm::SystemParametersInfoW(wm::SPI_GETWORKAREA, 0, (&raw mut area).cast(), 0) };
    let fitted = fit_into(&area, width, height);
    if !parent.is_null() || known == 0 || fitted == (width, height) {
        return (x, y, width, height);
    }
    tracing::debug!(width, height, to = ?fitted, "title window: fitted to the screen");
    let (w, h) = fitted;
    let left = area.left + (area.right - area.left - w) / 2;
    let top = area.top + (area.bottom - area.top - h) / 2;
    (left, top, w, h)
}

/// `width` x `height` scaled down to fit `area`, or unchanged if it fits
/// (or is `CW_USEDEFAULT`).
fn fit_into(area: &RECT, width: i32, height: i32) -> (i32, i32) {
    let (aw, ah) = (area.right - area.left, area.bottom - area.top);
    if width <= 0 || height <= 0 || aw <= 0 || ah <= 0 || (width <= aw && height <= ah) {
        return (width, height);
    }
    let scale = f64::min(
        f64::from(aw) / f64::from(width),
        f64::from(ah) / f64::from(height),
    );
    (
        (f64::from(width) * scale) as i32,
        (f64::from(height) * scale) as i32,
    )
}

/// Puts our procedure in front of the title's.
fn hook(hwnd: HWND) {
    #[cfg(windows)]
    {
        larp_gpu::on_presenter_message(Some(super::gameinput::mouse::handle_window_message));
    }
    if hwnd.is_null() {
        return;
    }
    let ours = window_proc as *const () as isize;
    // SAFETY: a window this thread just created. The title's procedure is
    // recorded before installing `window_proc`, so every forwarded message
    // reaches it without relying on Win32 window properties (`SetPropW`).
    unsafe {
        let previous = wm::GetWindowLongPtrW(hwnd, wm::GWLP_WNDPROC);
        if previous == 0 || previous == ours {
            return;
        }
        TITLE_PROCS
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(hwnd as usize, previous);
        SetLastError(0);
        let replaced = wm::SetWindowLongPtrW(hwnd, wm::GWLP_WNDPROC, ours);
        if replaced == 0 && GetLastError() != 0 {
            TITLE_PROCS
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&(hwnd as usize));
            tracing::warn!(
                hwnd = hwnd as usize,
                error = %std::io::Error::last_os_error(),
                "title window: failed to install window procedure; leaving original intact"
            );
            return;
        }
        if replaced != 0 && replaced != previous && replaced != ours {
            TITLE_PROCS
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(hwnd as usize, replaced);
        }
    }
    super::theme::apply(hwnd);
    detach_ime(hwnd);
}

/// Detaches the Windows IME from `hwnd` so CJK input methods (MS Pinyin,
/// Sogou, etc.) never pop up candidate boxes or intercept WASD/Shift keys
/// during gameplay. Opt out with `LARP_IME_DETACH=0`.
fn detach_ime(hwnd: HWND) {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    let enabled = *ENABLED.get_or_init(crate::input_method::detached);
    if !enabled || hwnd.is_null() {
        return;
    }
    #[link(name = "imm32")]
    unsafe extern "system" {
        fn ImmAssociateContextEx(hwnd: HWND, himc: *mut c_void, flags: u32) -> i32;
    }
    // SAFETY: `hwnd` is a valid window handle on this thread; passing a null
    // HIMC with flags=0 detaches the IME only from this window.
    unsafe {
        let _ = ImmAssociateContextEx(hwnd, std::ptr::null_mut(), 0);
    }
}

const SIZEMOVE_TIMER_ID: usize = 0x5A17_E001;
const SIZEMOVE_TIMER_MS: u32 = 1000;
static SIZEMOVE_ACTIVE: LazyLock<Mutex<std::collections::HashSet<usize>>> =
    LazyLock::new(|| Mutex::new(std::collections::HashSet::new()));

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SizeMoveAction {
    None,
    StartTimer,
    Pulse,
    StopTimer,
}

fn classify_sizemove(hwnd: usize, message: u32, wparam: WPARAM, lparam: LPARAM) -> SizeMoveAction {
    match message {
        wm::WM_ENTERSIZEMOVE => SizeMoveAction::StartTimer,
        wm::WM_TIMER if wparam == SIZEMOVE_TIMER_ID => SizeMoveAction::Pulse,
        wm::WM_EXITSIZEMOVE | wm::WM_CANCELMODE | wm::WM_KILLFOCUS | wm::WM_DESTROY | wm::WM_NCDESTROY => {
            SizeMoveAction::StopTimer
        }
        wm::WM_CAPTURECHANGED if lparam as usize != hwnd => SizeMoveAction::StopTimer,
        _ => SizeMoveAction::None,
    }
}

fn handle_sizemove_watchdog(hwnd: HWND, message: u32, wparam: WPARAM, lparam: LPARAM) -> bool {
    let key = hwnd as usize;
    match classify_sizemove(key, message, wparam, lparam) {
        SizeMoveAction::None => false,
        SizeMoveAction::StartTimer => {
            let mut active = SIZEMOVE_ACTIVE.lock().unwrap_or_else(|e| e.into_inner());
            if active.insert(key) {
                // SAFETY: valid window handle on its owning thread; null timer proc posts WM_TIMER.
                unsafe { wm::SetTimer(hwnd, SIZEMOVE_TIMER_ID, SIZEMOVE_TIMER_MS, None) };
            }
            drop(active);
            super::d3d12x::pulse_watchdog();
            false
        }
        SizeMoveAction::Pulse => {
            super::d3d12x::pulse_watchdog();
            true
        }
        SizeMoveAction::StopTimer => {
            let was_active = SIZEMOVE_ACTIVE.lock().unwrap_or_else(|e| e.into_inner()).remove(&key);
            if was_active {
                // SAFETY: kills the scoped timer we installed on `hwnd`.
                unsafe { wm::KillTimer(hwnd, SIZEMOVE_TIMER_ID) };
            }
            false
        }
    }
}

fn is_close_message(message: u32, wparam: WPARAM) -> bool {
    message == wm::WM_CLOSE || (message == wm::WM_SYSCOMMAND && wparam & 0xFFF0 == wm::SC_CLOSE as usize)
}

extern "system" fn window_proc(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    // A user close (close button, Alt+F4, window/taskbar menu, or WM_CLOSE from another app/F10);
    // a console title never sees one, so handle both WM_CLOSE and WM_SYSCOMMAND/SC_CLOSE cleanly.
    if is_close_message(message, wparam) {
        handle_sizemove_watchdog(hwnd, wm::WM_EXITSIZEMOVE, 0, 0);
        end_title("window closed", Box::new(|| {}));
        return 0;
    }
    // Alt, F10, or Alt+Space puts a window into menu mode: the system runs a
    // modal menu loop on the thread that owns the window, which is the title's.
    // The title then stops (no frames, no input) until a key ends the loop, and
    // nothing shows it, since the window has no menu bar;
    // the title aborts itself about half a minute later. A console has no window
    // menu. The mouse still opens it from the title bar.
    if message == wm::WM_SYSCOMMAND && wparam & 0xFFF0 == wm::SC_KEYMENU as usize {
        return 0;
    }
    if handle_sizemove_watchdog(hwnd, message, wparam, lparam) {
        return 0;
    }
    // Alt+Enter is the layer's (a console title has no such key): the
    // window the picture is shown in becomes a borderless one over its
    // monitor, or goes back.
    if message == wm::WM_SETTINGCHANGE {
        super::theme::apply_for_setting(hwnd, lparam);
    }
    if message == wm::WM_SETFOCUS {
        detach_ime(hwnd);
    }
    if message == wm::WM_KILLFOCUS {
        let _ = crate::settings::menu::suspend();
    }
    if larp_gpu::alt_enter(hwnd, message, wparam, lparam) {
        return 0;
    }
    if super::gameinput::mouse::handle_window_message(hwnd, message, wparam, lparam) {
        return 0;
    }
    let title = {
        let mut procs = TITLE_PROCS.lock().unwrap_or_else(|e| e.into_inner());
        if message == wm::WM_NCDESTROY {
            procs.remove(&(hwnd as usize))
        } else {
            procs.get(&(hwnd as usize)).copied()
        }
    };
    // SAFETY: `title` is the procedure or Win32 ANSI/Unicode call-proc token
    // saved by `hook`. Fall back to `DefWindowProcW` if absent rather than
    // calling `CallWindowProcW(NULL, ...)`.
    unsafe {
        match title.filter(|&p| p != 0) {
            Some(proc) => {
                let proc = std::mem::transmute::<isize, wm::WNDPROC>(proc);
                wm::CallWindowProcW(proc, hwnd, message, wparam, lparam)
            }
            None => wm::DefWindowProcW(hwnd, message, wparam, lparam),
        }
    }
}

static ENDING: AtomicBool = AtomicBool::new(false);

/// Whether final shutdown has started, including the title's suspend callbacks.
pub fn title_ending() -> bool {
    ENDING.load(Ordering::Acquire)
}

/// Claims the one-shot shutdown callback under `slot`, runs it before dropping
/// the lock (so e.g. `relaunch` finishes before any exit path), and returns
/// `true` strictly for the winning caller.
fn claim_and_run_once(slot: &Mutex<Option<Box<dyn FnOnce() + Send>>>, how: &str) -> bool {
    let mut guard = slot.lock().unwrap_or_else(|e| e.into_inner());
    let Some(cb) = guard.take() else {
        return false;
    };
    tracing::info!("title: ending ({how})");
    cb();
    true
}

/// Runs the shutdown orchestration with injectable sleeps, termination hook,
/// suspend routines, and finalization path. Arms ONE independent absolute
/// [`SHUTDOWN_DEADLINE`] failsafe BEFORE suspend routines or the potentially
/// blocking `then` callback can run, while keeping [`SUSPEND_DEADLINE`] inside
/// it and preserving exactly-once execution of `then` (`relaunch`).
fn start_end_title_with(
    failsafe_sleep: impl FnOnce(Duration) + Send + 'static,
    suspend_sleep: impl FnOnce(Duration) + Send + 'static,
    terminate_failsafe: impl FnOnce() + Send + 'static,
    suspend_routines: impl FnOnce() + Send + 'static,
    then: Box<dyn FnOnce() + Send>,
    end_fn: impl Fn(bool) + Send + Sync + 'static,
) {
    // One independent failsafe armed BEFORE suspend routines, the `then`
    // callback, GPU teardown, or pipeline-cache saving so nothing in shutdown
    // can stall past `SHUTDOWN_DEADLINE`.
    std::thread::spawn(move || {
        failsafe_sleep(SHUTDOWN_DEADLINE);
        terminate_failsafe();
    });
    // Whoever comes first (the routines or the suspend deadline) claims `then`,
    // runs it while holding the lock so `relaunch` completes before exit,
    // releases the lock, and proceeds to `end_fn`. The losing thread returns
    // immediately without double-calling `end_fn` or `save_pipeline_cache()`.
    let then = std::sync::Arc::new(Mutex::new(Some(then)));
    let end_fn = std::sync::Arc::new(end_fn);
    let finish = {
        let then = then.clone();
        let end_fn = end_fn.clone();
        move |how: &str, timed_out: bool| {
            if !claim_and_run_once(&then, how) {
                return;
            }
            end_fn(timed_out);
        }
    };
    let late = finish.clone();
    // Not on the calling thread: titles hand the suspend to their window
    // thread and wait for it inside the routine.
    std::thread::spawn(move || {
        suspend_routines();
        finish("suspended", false);
    });
    std::thread::spawn(move || {
        suspend_sleep(SUSPEND_DEADLINE);
        late("did not finish suspending in time", true);
    });
}

/// Suspends the title as the console does when it ends it, runs `then`
/// (once), then ends the process. Returns at once; later calls do nothing.
pub(crate) fn end_title(why: &'static str, then: Box<dyn FnOnce() + Send>) {
    if ENDING.swap(true, Ordering::SeqCst) {
        return;
    }
    tracing::info!("title: constraining then suspending ({why})");
    start_end_title_with(
        std::thread::sleep,
        std::thread::sleep,
        || {
            // SAFETY: last-resort process termination if clean exit stalls.
            unsafe { TerminateProcess(GetCurrentProcess(), 0) };
        },
        || {
            larp_tracy::thread_name("larp: title suspend routines");
            super::placement::title_thread();
            constrain_then_suspend(&CONSTRAINED, &ROUTINES);
        },
        then,
        end,
    );
}

/// Set in the environment of a relaunched `larp`: an inherited handle
/// of the process it replaces.
const RELAUNCHED_FROM: &str = "LARP_RELAUNCHED_FROM";

/// Starts `larp` again with `args` (after the title has suspended); the
/// new process waits until this one has ended.
pub(crate) fn relaunch(args: Vec<std::ffi::OsString>) {
    use windows_sys::Win32::Foundation::{DUPLICATE_SAME_ACCESS, DuplicateHandle, HANDLE};
    let mut me: HANDLE = std::ptr::null_mut();
    // SAFETY: an inheritable duplicate of our own process handle.
    let duplicated = unsafe {
        DuplicateHandle(
            GetCurrentProcess(),
            GetCurrentProcess(),
            GetCurrentProcess(),
            &mut me,
            0,
            1,
            DUPLICATE_SAME_ACCESS,
        )
    } != 0;
    let spawned = std::env::current_exe().and_then(|exe| {
        let mut command = std::process::Command::new(exe);
        command.args(&args);
        if duplicated {
            command.env(RELAUNCHED_FROM, (me as usize).to_string());
        }
        command.spawn()
    });
    match spawned {
        Ok(child) => tracing::info!(pid = child.id(), ?args, "relaunch: started"),
        Err(e) => tracing::warn!(%e, "relaunch: failed, the title just ends"),
    }
}

/// In a relaunched `larp`: waits (30 s at most) for the process it
/// replaces to be gone, so the two never share the title's files.
pub fn wait_for_previous() {
    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
    use windows_sys::Win32::System::Threading::WaitForSingleObject;
    let Some(handle) = std::env::var(RELAUNCHED_FROM)
        .ok()
        .and_then(|h| h.parse::<usize>().ok())
    else {
        return;
    };
    // SAFETY: removing our own variable before any other thread reads it.
    unsafe { std::env::remove_var(RELAUNCHED_FROM) };
    let handle = handle as HANDLE;
    // SAFETY: the inherited process handle the previous process gave us.
    unsafe {
        WaitForSingleObject(handle, 30_000);
        CloseHandle(handle);
    }
}

/// Finalizes process shutdown after `then` has run:
/// - On suspend timeout (`timed_out`), bypasses GPU teardown and pipeline cache
///   saving so a wedged title/render thread never stalls termination.
/// - On clean suspend, runs bounded GPU teardown (`gpu_shutdown`); saves
///   pipeline caches ONLY when teardown reports [`larp_gpu::ShutdownOutcome::Healthy`],
///   bypassing potentially blocking cache saves on confirmed device loss or timeout.
fn run_end_sequence(
    timed_out: bool,
    gpu_shutdown: impl FnOnce() -> larp_gpu::ShutdownOutcome,
    save_cache: impl FnOnce(),
    terminate: impl FnOnce(),
) {
    let should_save = if timed_out {
        false
    } else {
        gpu_shutdown() == larp_gpu::ShutdownOutcome::Healthy
    };
    if should_save {
        save_cache();
    }
    terminate();
}

fn end(timed_out: bool) {
    // Release any stiff DualSense triggers and stop pad rumble before terminating.
    super::gameinput::shutdown();
    run_end_sequence(
        timed_out,
        larp_gpu::shutdown,
        larp_gpu::pipeline::save_pipeline_cache,
        || {
            // SAFETY: ends this process, as the console ends a suspended title.
            unsafe { TerminateProcess(GetCurrentProcess(), 0) };
        },
    );
}

pub(crate) fn module() -> HleModule {
    HleModule {
        name: "lifecycle",
        dlls: &[
            "api-ms-win-core-psm-appnotify-*",
            "ext-ms-win-rtcore-ntuser-window-*",
        ],
        exports: vec![
            hle_export!(RegisterAppStateChangeNotification),
            hle_export!(UnregisterAppStateChangeNotification),
            hle_export!(RegisterAppConstrainedChangeNotification),
            hle_export!(UnregisterAppConstrainedChangeNotification),
            hle_export!(CreateWindowExW),
            hle_export!(CreateWindowExA),
        ],
    }
}

#[cfg(test)]
mod wndproc_tests {
    use super::*;
    use std::ffi::CString;
    use windows_sys::Win32::Graphics::Gdi::{
        BeginPaint, EndPaint, GetUpdateRect, InvalidateRect, PAINTSTRUCT,
    };
    use windows_sys::Win32::System::LibraryLoader::GetModuleHandleA;
    use windows_sys::core::w;

    const CUSTOM_MSG: u32 = wm::WM_APP + 0x42;
    static PAINT_COUNT: AtomicUsize = AtomicUsize::new(0);
    static CUSTOM_COUNT: AtomicUsize = AtomicUsize::new(0);

    extern "system" fn ansi_title_proc(
        hwnd: HWND,
        message: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        if message == wm::WM_PAINT {
            PAINT_COUNT.fetch_add(1, Ordering::SeqCst);
            let mut ps = PAINTSTRUCT::default();
            // SAFETY: valid HWND inside WM_PAINT.
            unsafe {
                BeginPaint(hwnd, &mut ps);
                EndPaint(hwnd, &ps);
            }
            return 0;
        }
        if message == CUSTOM_MSG {
            CUSTOM_COUNT.fetch_add(1, Ordering::SeqCst);
            return 0x1234;
        }
        // SAFETY: forwarding unhandled messages to the ANSI default procedure.
        unsafe { wm::DefWindowProcA(hwnd, message, wparam, lparam) }
    }

    #[test]
    fn subclassed_ansi_window_forwards_paint_and_cleans_up_without_window_props() {
        PAINT_COUNT.store(0, Ordering::SeqCst);
        CUSTOM_COUNT.store(0, Ordering::SeqCst);

        let class_name = CString::new(format!("larp_lifecycle_test_{}", std::process::id())).unwrap();
        // SAFETY: registering a temporary ANSI window class for this test process.
        let instance = unsafe { GetModuleHandleA(std::ptr::null()) };
        let wc = wm::WNDCLASSA {
            lpfnWndProc: Some(ansi_title_proc),
            hInstance: instance,
            lpszClassName: class_name.as_ptr().cast(),
            ..Default::default()
        };
        let atom = unsafe { wm::RegisterClassA(&wc) };
        assert_ne!(atom, 0, "RegisterClassA failed: {}", std::io::Error::last_os_error());

        // CreateWindowExA hooks the window via `hook(hwnd)` and produces a
        // Win32 ANSI->Unicode call-proc handle from `GetWindowLongPtrW`.
        let hwnd = CreateWindowExA(
            0,
            class_name.as_ptr().cast(),
            c"larp-test".as_ptr().cast(),
            wm::WS_OVERLAPPEDWINDOW,
            0,
            0,
            64,
            64,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            instance,
            std::ptr::null(),
        );
        assert!(!hwnd.is_null(), "CreateWindowExA failed: {}", std::io::Error::last_os_error());

        // Must not depend on `SetPropW(hwnd, L"larp.wndproc", ...)`.
        // SAFETY: querying property on a live HWND we own.
        assert!(unsafe { wm::GetPropW(hwnd, w!("larp.wndproc")) }.is_null());

        // Invalidate and dispatch WM_PAINT: must reach `ansi_title_proc` and
        // clear the pending update region.
        // SAFETY: valid HWND we own.
        unsafe {
            InvalidateRect(hwnd, std::ptr::null(), 0);
            wm::SendMessageW(hwnd, wm::WM_PAINT, 0, 0);
        }
        assert_eq!(PAINT_COUNT.load(Ordering::SeqCst), 1);
        let mut rect = RECT::default();
        // SAFETY: valid HWND we own.
        assert_eq!(unsafe { GetUpdateRect(hwnd, &mut rect, 0) }, 0, "update region must be validated");

        // Custom message reaches the original ANSI procedure.
        // SAFETY: valid HWND we own.
        assert_eq!(unsafe { wm::SendMessageW(hwnd, CUSTOM_MSG, 0, 0) }, 0x1234);
        assert_eq!(CUSTOM_COUNT.load(Ordering::SeqCst), 1);

        // Hooking the same window a second time must be a no-op (no recursion).
        hook(hwnd);
        // SAFETY: valid HWND we own.
        assert_eq!(unsafe { wm::SendMessageW(hwnd, CUSTOM_MSG, 0, 0) }, 0x1234);
        assert_eq!(CUSTOM_COUNT.load(Ordering::SeqCst), 2);

        // Destroying the window removes its entry on WM_NCDESTROY.
        // SAFETY: valid HWND we own.
        assert_ne!(unsafe { wm::DestroyWindow(hwnd) }, 0);
        assert!(
            !TITLE_PROCS.lock().unwrap_or_else(|e| e.into_inner()).contains_key(&(hwnd as usize)),
            "WM_NCDESTROY must remove the TITLE_PROCS entry"
        );

        // SAFETY: unregistering our test class after its window is destroyed.
        unsafe { wm::UnregisterClassA(class_name.as_ptr().cast(), instance) };
    }

    #[test]
    fn close_message_handles_wm_close_and_sc_close_only() {
        assert!(is_close_message(wm::WM_CLOSE, 0));
        assert!(is_close_message(wm::WM_SYSCOMMAND, wm::SC_CLOSE as usize));
        // Win32 ignores the low 4 bits of SC_* system command wparam.
        assert!(is_close_message(wm::WM_SYSCOMMAND, (wm::SC_CLOSE as usize) | 0x0002));
        assert!(!is_close_message(wm::WM_SYSCOMMAND, wm::SC_KEYMENU as usize));
        assert!(!is_close_message(wm::WM_SYSCOMMAND, wm::SC_MINIMIZE as usize));
        assert!(!is_close_message(wm::WM_NCDESTROY, 0));
    }

    #[test]
    fn sizemove_watchdog_starts_pulses_and_stops_on_exit_cancel_or_capture_loss() {
        let hwnd = 0x1234usize;
        assert_eq!(classify_sizemove(hwnd, wm::WM_ENTERSIZEMOVE, 0, 0), SizeMoveAction::StartTimer);
        assert_eq!(classify_sizemove(hwnd, wm::WM_TIMER, SIZEMOVE_TIMER_ID, 0), SizeMoveAction::Pulse);
        assert_eq!(classify_sizemove(hwnd, wm::WM_TIMER, 99, 0), SizeMoveAction::None);
        assert_eq!(classify_sizemove(hwnd, wm::WM_EXITSIZEMOVE, 0, 0), SizeMoveAction::StopTimer);
        assert_eq!(classify_sizemove(hwnd, wm::WM_CANCELMODE, 0, 0), SizeMoveAction::StopTimer);
        assert_eq!(classify_sizemove(hwnd, wm::WM_CAPTURECHANGED, 0, 0), SizeMoveAction::StopTimer);
        assert_eq!(
            classify_sizemove(hwnd, wm::WM_CAPTURECHANGED, 0, hwnd as isize),
            SizeMoveAction::None
        );
        assert_eq!(classify_sizemove(hwnd, wm::WM_KILLFOCUS, 0, 0), SizeMoveAction::StopTimer);
        assert_eq!(classify_sizemove(hwnd, wm::WM_NCDESTROY, 0, 0), SizeMoveAction::StopTimer);
    }

    #[test]
    fn claim_and_run_once_wins_exactly_once_and_drops_lock_after_cb() {
        let ran = std::sync::Arc::new(AtomicUsize::new(0));
        let ran_cb = ran.clone();
        let slot: std::sync::Arc<Mutex<Option<Box<dyn FnOnce() + Send>>>> =
            std::sync::Arc::new(Mutex::new(Some(Box::new(move || {
                ran_cb.fetch_add(1, Ordering::SeqCst);
            }))));

        assert!(claim_and_run_once(&slot, "suspended"));
        assert_eq!(ran.load(Ordering::SeqCst), 1);
        // Lock must already be dropped and subsequent callers must lose immediately.
        assert!(!claim_and_run_once(&slot, "timed out"));
        assert_eq!(ran.load(Ordering::SeqCst), 1);
    }

    struct FakeClockInner {
        now: Duration,
        waiters: Vec<Duration>,
        cancelled: bool,
    }

    #[derive(Clone)]
    struct FakeClock {
        inner: std::sync::Arc<(Mutex<FakeClockInner>, std::sync::Condvar)>,
    }

    impl FakeClock {
        fn new() -> Self {
            Self {
                inner: std::sync::Arc::new((
                    Mutex::new(FakeClockInner {
                        now: Duration::ZERO,
                        waiters: Vec::new(),
                        cancelled: false,
                    }),
                    std::sync::Condvar::new(),
                )),
            }
        }

        fn sleep(&self, dur: Duration) -> bool {
            let (lock, cv) = &*self.inner;
            let mut state = lock.lock().unwrap();
            let target = state.now + dur;
            state.waiters.push(target);
            cv.notify_all();
            while !state.cancelled && state.now < target {
                state = cv.wait(state).unwrap();
            }
            !state.cancelled
        }

        fn wait_registered(&self, count: usize) {
            let (lock, cv) = &*self.inner;
            let mut state = lock.lock().unwrap();
            while state.waiters.len() < count {
                state = cv.wait(state).unwrap();
            }
        }

        fn advance(&self, delta: Duration) {
            let (lock, cv) = &*self.inner;
            let mut state = lock.lock().unwrap();
            state.now += delta;
            cv.notify_all();
        }

        fn now(&self) -> Duration {
            self.inner.0.lock().unwrap().now
        }

        fn cancel(&self) {
            let (lock, cv) = &*self.inner;
            let mut state = lock.lock().unwrap();
            state.cancelled = true;
            cv.notify_all();
        }
    }

    #[test]
    fn shutdown_failsafe_terminates_hung_callback_within_3s_absolute_deadline() {
        let clock = FakeClock::new();
        let (cb_entered_tx, cb_entered_rx) = std::sync::mpsc::channel();
        let (unblock_cb_tx, unblock_cb_rx) = std::sync::mpsc::channel::<()>();
        let (term_tx, term_rx) = std::sync::mpsc::channel();
        let gpu_calls = std::sync::Arc::new(AtomicUsize::new(0));
        let save_calls = std::sync::Arc::new(AtomicUsize::new(0));

        let c_fail = clock.clone();
        let c_susp = clock.clone();
        let c_term = clock.clone();
        let term_tx_fail = term_tx.clone();
        let gpu_c = gpu_calls.clone();
        let save_c = save_calls.clone();

        start_end_title_with(
            move |d| {
                assert_eq!(d, SHUTDOWN_DEADLINE);
                if c_fail.sleep(d) {
                    let _ = term_tx_fail.send(("failsafe", c_fail.now()));
                }
            },
            move |d| {
                assert_eq!(d, SUSPEND_DEADLINE);
                let _ = c_susp.sleep(d);
            },
            move || {
                // Terminate fired via failsafe sleep above.
                let _ = c_term.now();
            },
            || {},
            Box::new(move || {
                let _ = cb_entered_tx.send(());
                let _ = unblock_cb_rx.recv();
            }),
            move |timed_out| {
                let gpu_c = gpu_c.clone();
                let save_c = save_c.clone();
                let term_tx = term_tx.clone();
                run_end_sequence(
                    timed_out,
                    move || {
                        gpu_c.fetch_add(1, Ordering::SeqCst);
                        larp_gpu::ShutdownOutcome::Healthy
                    },
                    move || {
                        save_c.fetch_add(1, Ordering::SeqCst);
                    },
                    move || {
                        let _ = term_tx.send(("normal", Duration::ZERO));
                    },
                );
            },
        );

        // Both the 3s failsafe and 1s suspend deadline register while `then` is hung.
        clock.wait_registered(2);
        cb_entered_rx.recv_timeout(Duration::from_secs(2)).unwrap();

        // Advance to 2.999s: not terminated yet.
        clock.advance(Duration::from_millis(2999));
        assert!(term_rx.recv_timeout(Duration::from_millis(25)).is_err());

        // Advance 1ms to 3.000s: failsafe fires within absolute 3s deadline.
        clock.advance(Duration::from_millis(1));
        let (who, at) = term_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(who, "failsafe");
        assert_eq!(at, SHUTDOWN_DEADLINE);
        assert_eq!(gpu_calls.load(Ordering::SeqCst), 0);
        assert_eq!(save_calls.load(Ordering::SeqCst), 0);

        clock.cancel();
        let _ = unblock_cb_tx.send(());
    }

    #[test]
    fn shutdown_suspend_timeout_runs_relaunch_once_and_bypasses_gpu_and_cache_save() {
        let clock = FakeClock::new();
        let (unblock_susp_tx, unblock_susp_rx) = std::sync::mpsc::channel::<()>();
        let (term_tx, term_rx) = std::sync::mpsc::channel();
        let relaunch_calls = std::sync::Arc::new(AtomicUsize::new(0));
        let gpu_calls = std::sync::Arc::new(AtomicUsize::new(0));
        let save_calls = std::sync::Arc::new(AtomicUsize::new(0));

        let c_fail = clock.clone();
        let c_susp = clock.clone();
        let c_end = clock.clone();
        let relaunch_c = relaunch_calls.clone();
        let gpu_c = gpu_calls.clone();
        let save_c = save_calls.clone();

        start_end_title_with(
            move |d| {
                let _ = c_fail.sleep(d);
            },
            move |d| {
                assert_eq!(d, SUSPEND_DEADLINE);
                let _ = c_susp.sleep(d);
            },
            || {},
            move || {
                let _ = unblock_susp_rx.recv();
            },
            Box::new(move || {
                relaunch_c.fetch_add(1, Ordering::SeqCst);
            }),
            move |timed_out| {
                assert!(timed_out);
                let gpu_c = gpu_c.clone();
                let save_c = save_c.clone();
                let term_tx = term_tx.clone();
                let now = c_end.now();
                run_end_sequence(
                    timed_out,
                    move || {
                        gpu_c.fetch_add(1, Ordering::SeqCst);
                        larp_gpu::ShutdownOutcome::Healthy
                    },
                    move || {
                        save_c.fetch_add(1, Ordering::SeqCst);
                    },
                    move || {
                        let _ = term_tx.send(now);
                    },
                );
            },
        );

        clock.wait_registered(2);
        clock.advance(SUSPEND_DEADLINE);
        let at = term_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(at, SUSPEND_DEADLINE);
        assert_eq!(relaunch_calls.load(Ordering::SeqCst), 1);
        assert_eq!(gpu_calls.load(Ordering::SeqCst), 0);
        assert_eq!(save_calls.load(Ordering::SeqCst), 0);

        // Even if suspend eventually returns later, `then` must never run twice.
        let _ = unblock_susp_tx.send(());
        clock.cancel();
        std::thread::sleep(Duration::from_millis(15));
        assert_eq!(relaunch_calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn shutdown_hung_suspend_plus_hung_callback_still_hits_3s_absolute_deadline() {
        let clock = FakeClock::new();
        let (unblock_susp_tx, unblock_susp_rx) = std::sync::mpsc::channel::<()>();
        let (cb_entered_tx, cb_entered_rx) = std::sync::mpsc::channel();
        let (unblock_cb_tx, unblock_cb_rx) = std::sync::mpsc::channel::<()>();
        let (term_tx, term_rx) = std::sync::mpsc::channel();

        let c_fail = clock.clone();
        let c_susp = clock.clone();
        let term_tx_fail = term_tx.clone();

        start_end_title_with(
            move |d| {
                if c_fail.sleep(d) {
                    let _ = term_tx_fail.send(c_fail.now());
                }
            },
            move |d| {
                let _ = c_susp.sleep(d);
            },
            || {},
            move || {
                let _ = unblock_susp_rx.recv();
            },
            Box::new(move || {
                let _ = cb_entered_tx.send(());
                let _ = unblock_cb_rx.recv();
            }),
            |_| {},
        );

        clock.wait_registered(2);
        // 1s: suspend deadline fires and enters the hung callback.
        clock.advance(SUSPEND_DEADLINE);
        cb_entered_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        // +2s (total 3s, NOT 1s + 3s = 4s): absolute failsafe terminates.
        clock.advance(SHUTDOWN_DEADLINE - SUSPEND_DEADLINE);
        let at = term_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(at, SHUTDOWN_DEADLINE);

        clock.cancel();
        let _ = unblock_susp_tx.send(());
        let _ = unblock_cb_tx.send(());
    }

    #[test]
    fn shutdown_hung_sdk_and_hung_saver_both_terminate_at_3s_failsafe() {
        for hang_saver in [false, true] {
            let clock = FakeClock::new();
            let (entered_tx, entered_rx) = std::sync::mpsc::channel();
            let (unblock_tx, unblock_rx) = std::sync::mpsc::channel::<()>();
            let (term_tx, term_rx) = std::sync::mpsc::channel();
            let unblock_rx = std::sync::Arc::new(Mutex::new(Some(unblock_rx)));
            let entered_tx = std::sync::Arc::new(Mutex::new(Some(entered_tx)));

            let c_fail = clock.clone();
            let c_susp = clock.clone();
            let term_tx_fail = term_tx.clone();

            start_end_title_with(
                move |d| {
                    if c_fail.sleep(d) {
                        let _ = term_tx_fail.send(c_fail.now());
                    }
                },
                move |d| {
                    let _ = c_susp.sleep(d);
                },
                || {},
                || {},
                Box::new(|| {}),
                move |timed_out| {
                    let entered_sdk = entered_tx.clone();
                    let unblock_sdk = unblock_rx.clone();
                    let entered_save = entered_tx.clone();
                    let unblock_save = unblock_rx.clone();
                    run_end_sequence(
                        timed_out,
                        move || {
                            if !hang_saver {
                                if let Some(tx) = entered_sdk.lock().unwrap().take() {
                                    let _ = tx.send(());
                                }
                                if let Some(rx) = unblock_sdk.lock().unwrap().take() {
                                    let _ = rx.recv();
                                }
                            }
                            larp_gpu::ShutdownOutcome::Healthy
                        },
                        move || {
                            if hang_saver {
                                if let Some(tx) = entered_save.lock().unwrap().take() {
                                    let _ = tx.send(());
                                }
                                if let Some(rx) = unblock_save.lock().unwrap().take() {
                                    let _ = rx.recv();
                                }
                            }
                        },
                        || {},
                    );
                },
            );

            clock.wait_registered(2);
            entered_rx.recv_timeout(Duration::from_secs(2)).unwrap();
            clock.advance(SHUTDOWN_DEADLINE);
            let at = term_rx.recv_timeout(Duration::from_secs(2)).unwrap();
            assert_eq!(at, SHUTDOWN_DEADLINE);
            clock.cancel();
            let _ = unblock_tx.send(());
        }
    }

    #[test]
    fn shutdown_healthy_path_saves_cache_and_runs_relaunch_once_while_loss_or_timeout_bypasses_save() {
        // 1. Healthy path: relaunch once, gpu shutdown once, cache saved once.
        let clock = FakeClock::new();
        let (term_tx, term_rx) = std::sync::mpsc::channel();
        let relaunch = std::sync::Arc::new(AtomicUsize::new(0));
        let gpu = std::sync::Arc::new(AtomicUsize::new(0));
        let saved = std::sync::Arc::new(AtomicUsize::new(0));
        let c_fail = clock.clone();
        let c_susp = clock.clone();
        let r_c = relaunch.clone();
        let g_c = gpu.clone();
        let s_c = saved.clone();

        start_end_title_with(
            move |d| {
                let _ = c_fail.sleep(d);
            },
            move |d| {
                let _ = c_susp.sleep(d);
            },
            || {},
            || {},
            Box::new(move || {
                r_c.fetch_add(1, Ordering::SeqCst);
            }),
            move |timed_out| {
                assert!(!timed_out);
                let g_c = g_c.clone();
                let s_c = s_c.clone();
                let term_tx = term_tx.clone();
                run_end_sequence(
                    timed_out,
                    move || {
                        g_c.fetch_add(1, Ordering::SeqCst);
                        larp_gpu::ShutdownOutcome::Healthy
                    },
                    move || {
                        s_c.fetch_add(1, Ordering::SeqCst);
                    },
                    move || {
                        let _ = term_tx.send(());
                    },
                );
            },
        );

        term_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(relaunch.load(Ordering::SeqCst), 1);
        assert_eq!(gpu.load(Ordering::SeqCst), 1);
        assert_eq!(saved.load(Ordering::SeqCst), 1);
        // Advancing past suspend deadline must never double-run relaunch or save.
        clock.advance(SUSPEND_DEADLINE);
        std::thread::sleep(Duration::from_millis(15));
        assert_eq!(relaunch.load(Ordering::SeqCst), 1);
        assert_eq!(saved.load(Ordering::SeqCst), 1);
        clock.cancel();

        // 2. Confirmed device loss and GPU teardown timeout: cache save MUST be bypassed.
        for outcome in [
            larp_gpu::ShutdownOutcome::DeviceLost,
            larp_gpu::ShutdownOutcome::TimedOut,
        ] {
            let saved = std::sync::Arc::new(AtomicUsize::new(0));
            let terminated = std::sync::Arc::new(AtomicUsize::new(0));
            let s_c = saved.clone();
            let t_c = terminated.clone();
            run_end_sequence(
                false,
                move || outcome,
                move || {
                    s_c.fetch_add(1, Ordering::SeqCst);
                },
                move || {
                    t_c.fetch_add(1, Ordering::SeqCst);
                },
            );
            assert_eq!(saved.load(Ordering::SeqCst), 0);
            assert_eq!(terminated.load(Ordering::SeqCst), 1);
        }
    }
}

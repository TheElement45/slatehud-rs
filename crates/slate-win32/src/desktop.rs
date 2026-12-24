//! Desktop-layer window pinning, subclassing, and Windows 11 24H2+ `Win + D` recovery.
//!
//! Uses `SetWindowSubclass` / `DefSubclassProc` (never replaces `GWLP_WNDPROC`) and
//! `SetWinEventHook` wrapped in RAII guards. All cards are kept immediately above
//! the active desktop shell host (`WorkerW` / `Progman` owning `SHELLDLL_DefView`)
//! so they stay above the wallpaper and desktop icons while remaining strictly
//! below normal application windows.

use std::cell::{Cell, RefCell};
use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use anyhow::{Context as _, Result, bail};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::Graphics::Dwm::{
    DWMNCRP_DISABLED, DWMWA_BORDER_COLOR, DWMWA_COLOR_NONE, DWMWA_EXCLUDED_FROM_PEEK,
    DWMWA_NCRENDERING_POLICY, DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_DONOTROUND,
    DwmSetWindowAttribute,
};
use windows::Win32::UI::Accessibility::{HWINEVENTHOOK, SetWinEventHook, UnhookWinEvent};
use windows::Win32::UI::Shell::{DefSubclassProc, RemoveWindowSubclass, SetWindowSubclass};
use windows::Win32::UI::WindowsAndMessaging::{
    EVENT_SYSTEM_FOREGROUND, EVENT_SYSTEM_MINIMIZEEND, EVENT_SYSTEM_MINIMIZESTART, EnumWindows,
    FindWindowExW, FindWindowW, GW_HWNDNEXT, GW_HWNDPREV, GWL_EXSTYLE, GWL_STYLE, GetWindow,
    GetWindowLongPtrW, HWND_BOTTOM, HWND_TOP, IsIconic, IsWindow, IsWindowVisible, KillTimer,
    MA_NOACTIVATE, SC_MAXIMIZE, SC_MINIMIZE, SC_MOVE, SC_SIZE, SW_SHOWNOACTIVATE,
    SWP_FRAMECHANGED, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER, SWP_SHOWWINDOW,
    SetTimer, SetWindowLongPtrW, SetWindowPos, ShowWindow, WINDOWPOS, WINEVENT_OUTOFCONTEXT,
    WINEVENT_SKIPOWNPROCESS, WM_MOUSEACTIVATE, WM_NCDESTROY, WM_NCHITTEST, WM_SYSCOMMAND,
    WM_TIMER, WM_WINDOWPOSCHANGING, WS_BORDER, WS_CAPTION, WS_DLGFRAME, WS_EX_APPWINDOW,
    WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_MAXIMIZEBOX, WS_MINIMIZEBOX, WS_POPUP,
    WS_SYSMENU, WS_THICKFRAME,
};
use windows::core::{BOOL, w};

use crate::window_class_name;

const SUBCLASS_ID: usize = 0x51A7_E000;
const WIN_D_RETRY_TIMER_ID_1: usize = 0x51A7_E001;
const WIN_D_RETRY_TIMER_ID_2: usize = 0x51A7_E002;
const HTCAPTION_CODE: isize = 2;
const HTCLIENT_CODE: isize = 1;

static DEBUG_LOGGING: AtomicBool = AtomicBool::new(false);
static REPIN_COUNT: AtomicU64 = AtomicU64::new(0);
static WIN_D_RECOVERY_COUNT: AtomicU64 = AtomicU64::new(0);

/// Snapshot of desktop-layer activity for diagnostics UI.
#[derive(Debug, Clone, Copy, Default)]
pub struct DesktopDebugStats {
    pub repin_count: u64,
    pub win_d_recovery_count: u64,
}

impl DesktopDebugStats {
    pub fn current() -> Self {
        Self {
            repin_count: REPIN_COUNT.load(Ordering::Relaxed),
            win_d_recovery_count: WIN_D_RECOVERY_COUNT.load(Ordering::Relaxed),
        }
    }
}

/// RAII wrapper for a `SetWinEventHook` handle.
struct WinEventHookGuard(HWINEVENTHOOK);

impl WinEventHookGuard {
    fn new(event_min: u32, event_max: u32) -> Option<Self> {
        // SAFETY: `win_event_proc` matches `WINEVENTPROC` and runs out-of-context
        // on the UI thread with its message loop, skipping our own process.
        let hook = unsafe {
            SetWinEventHook(
                event_min,
                event_max,
                None,
                Some(win_event_proc),
                0,
                0,
                WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS,
            )
        };
        if hook.0.is_null() {
            None
        } else {
            Some(Self(hook))
        }
    }
}

impl Drop for WinEventHookGuard {
    fn drop(&mut self) {
        if !self.0.0.is_null() {
            // SAFETY: `self.0` was returned by `SetWinEventHook` on this thread.
            let _ = unsafe { UnhookWinEvent(self.0) };
        }
    }
}

struct RegisteredCard {
    hwnd: HWND,
    label: String,
    subclass_active: bool,
}

#[derive(Default)]
struct DesktopRegistry {
    cards: Vec<RegisteredCard>,
    hooks: Vec<WinEventHookGuard>,
}

impl DesktopRegistry {
    fn ensure_hooks(&mut self) {
        if !self.hooks.is_empty() {
            return;
        }
        // Hook foreground transitions (catches Win+D raising Progman/WorkerW and
        // switching back to normal windows) plus minimize start/end bursts.
        if let Some(h) = WinEventHookGuard::new(EVENT_SYSTEM_FOREGROUND, EVENT_SYSTEM_FOREGROUND) {
            self.hooks.push(h);
        }
        if let Some(h) =
            WinEventHookGuard::new(EVENT_SYSTEM_MINIMIZESTART, EVENT_SYSTEM_MINIMIZEEND)
        {
            self.hooks.push(h);
        }
        if DEBUG_LOGGING.load(Ordering::Relaxed) {
            eprintln!(
                "[desktop] installed {} WinEventHook(s) for Win+D & z-order tracking",
                self.hooks.len()
            );
        }
    }

    fn clear_hooks_if_empty(&mut self) {
        if self.cards.is_empty() && !self.hooks.is_empty() {
            let count = self.hooks.len();
            self.hooks.clear();
            if DEBUG_LOGGING.load(Ordering::Relaxed) {
                eprintln!("[desktop] unhooked {count} WinEventHook(s)");
            }
        }
    }

    fn is_registered(&self, hwnd: HWND) -> bool {
        self.cards.iter().any(|c| c.hwnd == hwnd)
    }
}

thread_local! {
    static REGISTRY: RefCell<DesktopRegistry> = RefCell::new(DesktopRegistry::default());
    static REPINNING: Cell<bool> = const { Cell::new(false) };
}

/// RAII handle that keeps a single `gpui` window pinned to the desktop layer
/// and cleanly removes its subclass and WinEventHooks on `Drop`.
///
/// Must be created and dropped on the UI thread that owns the `HWND`.
pub struct DesktopWidgetPin {
    hwnd: HWND,
    label: String,
    released: bool,
    // Keep `!Send + !Sync` because Win32 subclasses and out-of-context WinEventHooks
    // belong strictly to the owning UI thread.
    _not_send_sync: std::marker::PhantomData<*mut ()>,
}

impl DesktopWidgetPin {
    /// Turns an existing `gpui` top-level `HWND` (from `raw-window-handle`) into a
    /// non-draggable, non-activating, taskbar/Alt+Tab-hidden desktop widget pinned
    /// above the wallpaper and below normal app windows.
    pub fn attach(hwnd_raw: isize, label: impl Into<String>, debug_desktop: bool) -> Result<Self> {
        if debug_desktop {
            DEBUG_LOGGING.store(true, Ordering::Relaxed);
        }
        let hwnd = HWND(hwnd_raw as *mut c_void);
        if hwnd.0.is_null() {
            bail!("cannot attach DesktopWidgetPin to null HWND");
        }
        // SAFETY: validating the raw HWND handle before mutating it.
        if !unsafe { IsWindow(Some(hwnd)) }.as_bool() {
            bail!("cannot attach DesktopWidgetPin to invalid HWND {hwnd_raw:#x}");
        }

        let label = label.into();
        apply_desktop_window_styles(hwnd);
        apply_dwm_frameless_attributes(hwnd);

        // SAFETY: `subclass_proc` has the exact `SUBCLASSPROC` ABI, and `Drop` /
        // `WM_NCDESTROY` remove the subclass cleanly.
        let installed = unsafe { SetWindowSubclass(hwnd, Some(subclass_proc), SUBCLASS_ID, 0) };
        if !installed.as_bool() {
            bail!("SetWindowSubclass failed for HWND {hwnd_raw:#x} ({label})");
        }

        REGISTRY.with(|reg| {
            let mut reg = reg.borrow_mut();
            reg.cards.push(RegisteredCard {
                hwnd,
                label: label.clone(),
                subclass_active: true,
            });
            reg.ensure_hooks();
        });

        // Flush style/frame changes and pin immediately to the desktop z-order layer.
        // SAFETY: valid window handle on owning thread.
        unsafe {
            let _ = SetWindowPos(
                hwnd,
                None,
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_NOZORDER | SWP_FRAMECHANGED,
            );
        }
        repin_all_widgets("attach").context("initial desktop z-order pin")?;

        if DEBUG_LOGGING.load(Ordering::Relaxed) {
            eprintln!(
                "[desktop] attached pin label={label:?} hwnd={:#x} shell={:#x}",
                hwnd.0 as usize,
                desktop_shell_hwnd().map(|h| h.0 as usize).unwrap_or(0)
            );
        }

        Ok(Self {
            hwnd,
            label,
            released: false,
            _not_send_sync: std::marker::PhantomData,
        })
    }

    pub fn hwnd_raw(&self) -> isize {
        self.hwnd.0 as isize
    }
}

impl Drop for DesktopWidgetPin {
    fn drop(&mut self) {
        if self.released {
            return;
        }
        self.released = true;

        let mut was_subclassed = false;
        REGISTRY.with(|reg| {
            let mut reg = reg.borrow_mut();
            if let Some(pos) = reg.cards.iter().position(|c| c.hwnd == self.hwnd) {
                let entry = reg.cards.remove(pos);
                was_subclassed = entry.subclass_active;
            }
            reg.clear_hooks_if_empty();
        });

        // SAFETY: only kill timers and unsubclass if the window still exists.
        if unsafe { IsWindow(Some(self.hwnd)) }.as_bool() {
            unsafe {
                let _ = KillTimer(Some(self.hwnd), WIN_D_RETRY_TIMER_ID_1);
                let _ = KillTimer(Some(self.hwnd), WIN_D_RETRY_TIMER_ID_2);
                if was_subclassed {
                    let _ = RemoveWindowSubclass(self.hwnd, Some(subclass_proc), SUBCLASS_ID);
                }
            }
        }

        if DEBUG_LOGGING.load(Ordering::Relaxed) {
            eprintln!(
                "[desktop] detached pin label={:?} hwnd={:#x}",
                self.label, self.hwnd.0 as usize
            );
        }
    }
}

/// Re-pins every registered widget immediately above the desktop shell host
/// (or `HWND_BOTTOM` if no shell window can be found).
pub fn repin_all_widgets(reason: &str) -> Result<()> {
    if REPINNING.replace(true) {
        return Ok(());
    }
    struct Guard;
    impl Drop for Guard {
        fn drop(&mut self) {
            REPINNING.set(false);
        }
    }
    let _guard = Guard;

    let cards: Vec<(HWND, String)> = REGISTRY.with(|reg| {
        reg.borrow()
            .cards
            .iter()
            .map(|c| (c.hwnd, c.label.clone()))
            .collect()
    });
    if cards.is_empty() {
        return Ok(());
    }

    let shell = desktop_shell_hwnd();
    let debug = DEBUG_LOGGING.load(Ordering::Relaxed);

    for (hwnd, label) in &cards {
        // SAFETY: guard against stale destroyed HWNDs.
        if !unsafe { IsWindow(Some(*hwnd)) }.as_bool() {
            continue;
        }

        // Recover if Win+D somehow minimized or hid the card.
        // SAFETY: valid HWND on owning thread.
        let iconic = unsafe { IsIconic(*hwnd) }.as_bool();
        let visible = unsafe { IsWindowVisible(*hwnd) }.as_bool();
        if iconic {
            unsafe {
                let _ = ShowWindow(*hwnd, SW_SHOWNOACTIVATE);
            }
            if debug {
                eprintln!("[desktop] restored minimized card={label:?} reason={reason}");
            }
        }

        let insert_after = compute_insert_after(*hwnd, shell);
        let already_positioned = match shell {
            Some(shell_hwnd) => is_pinned_directly_above_shell(*hwnd, shell_hwnd),
            None => false,
        };

        if already_positioned && visible && !iconic {
            continue;
        }

        let mut flags = SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE;
        if !visible {
            flags |= SWP_SHOWWINDOW;
        }

        // SAFETY: `hwnd` is a valid top-level window and `insert_after` is either
        // a valid non-self sibling HWND, `HWND_TOP`, or `HWND_BOTTOM`.
        let res = unsafe { SetWindowPos(*hwnd, Some(insert_after), 0, 0, 0, 0, flags) };
        if let Err(err) = res {
            if debug {
                eprintln!("[desktop] SetWindowPos failed card={label:?} reason={reason}: {err}");
            }
        } else {
            REPIN_COUNT.fetch_add(1, Ordering::Relaxed);
            if debug {
                let after_desc = if insert_after == HWND_BOTTOM {
                    "HWND_BOTTOM".to_string()
                } else if insert_after == HWND_TOP {
                    "HWND_TOP(non-topmost)".to_string()
                } else {
                    format!(
                        "{:#x}({})",
                        insert_after.0 as usize,
                        window_class_name(insert_after)
                    )
                };
                eprintln!(
                    "[desktop] repinned card={label:?} reason={reason} after={after_desc} shell={:#x}({})",
                    shell.map(|s| s.0 as usize).unwrap_or(0),
                    shell.map(window_class_name).unwrap_or_default()
                );
            }
        }
    }

    Ok(())
}

fn apply_desktop_window_styles(hwnd: HWND) {
    // SAFETY: mutating style bits on a valid HWND owned by this thread.
    unsafe {
        let style = GetWindowLongPtrW(hwnd, GWL_STYLE) as u32;
        let strip_style = (WS_CAPTION
            | WS_THICKFRAME
            | WS_MINIMIZEBOX
            | WS_MAXIMIZEBOX
            | WS_SYSMENU
            | WS_BORDER
            | WS_DLGFRAME)
            .0;
        let new_style = (style & !strip_style) | WS_POPUP.0;
        let _ = SetWindowLongPtrW(hwnd, GWL_STYLE, new_style as isize);

        // Preserve existing flags such as WS_EX_NOREDIRECTIONBITMAP set by gpui's
        // DirectComposition renderer.
        let ex_style = GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32;
        let strip_ex = (WS_EX_APPWINDOW | WS_EX_TOPMOST).0;
        let new_ex_style = (ex_style & !strip_ex) | (WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE).0;
        let _ = SetWindowLongPtrW(hwnd, GWL_EXSTYLE, new_ex_style as isize);
    }
}

fn apply_dwm_frameless_attributes(hwnd: HWND) {
    let border_none = DWMWA_COLOR_NONE;
    let corner_none = DWMWCP_DONOTROUND;
    let ncrp_disabled = DWMNCRP_DISABLED;
    let excluded_from_peek = BOOL(1);

    // SAFETY: each attribute pointer matches the exact size expected by DWM.
    unsafe {
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_BORDER_COLOR,
            (&raw const border_none).cast(),
            std::mem::size_of_val(&border_none) as u32,
        );
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_WINDOW_CORNER_PREFERENCE,
            (&raw const corner_none).cast(),
            std::mem::size_of_val(&corner_none) as u32,
        );
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_NCRENDERING_POLICY,
            (&raw const ncrp_disabled).cast(),
            std::mem::size_of_val(&ncrp_disabled) as u32,
        );
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_EXCLUDED_FROM_PEEK,
            (&raw const excluded_from_peek).cast(),
            std::mem::size_of_val(&excluded_from_peek) as u32,
        );
    }
}

fn is_topmost(hwnd: HWND) -> bool {
    // SAFETY: read-only extended style query.
    let ex_style = unsafe { GetWindowLongPtrW(hwnd, GWL_EXSTYLE) } as u32;
    (ex_style & WS_EX_TOPMOST.0) != 0
}

/// Checks if `hwnd` sits in the contiguous stack of registered cards directly
/// above `shell_hwnd` (so no repin `SetWindowPos` call is needed).
fn is_pinned_directly_above_shell(hwnd: HWND, shell_hwnd: HWND) -> bool {
    let mut cursor = hwnd;
    for _ in 0..32 {
        // SAFETY: walking top-level z-order downwards with bounded iterations.
        let Ok(next) = (unsafe { GetWindow(cursor, GW_HWNDNEXT) }) else {
            return false;
        };
        if next.0.is_null() {
            return false;
        }
        if next == shell_hwnd {
            return true;
        }
        let is_sibling_card = REGISTRY.with(|reg| reg.borrow().is_registered(next));
        if !is_sibling_card {
            return false;
        }
        cursor = next;
    }
    false
}

/// Computes the `hWndInsertAfter` parameter that puts `hwnd` immediately above
/// the desktop shell host (and strictly below normal non-topmost windows).
/// Falls back to `HWND_BOTTOM` if no desktop shell window can be found.
fn compute_insert_after(hwnd: HWND, shell: Option<HWND>) -> HWND {
    let Some(shell_hwnd) = shell else {
        return HWND_BOTTOM;
    };
    if shell_hwnd == hwnd {
        return HWND_BOTTOM;
    }

    // Walk upwards from the shell host skipping our own cards and WS_EX_TOPMOST
    // windows. On Win11 24H2+, when Win+D raises Progman/WorkerW above normal
    // windows, this yields `HWND_TOP` (top of the non-topmost band — still below
    // taskbar, Start Menu, Alt+Tab, and overlays).
    let mut cursor = shell_hwnd;
    for _ in 0..256 {
        // SAFETY: walking top-level z-order upwards with bounded iterations.
        let Ok(prev) = (unsafe { GetWindow(cursor, GW_HWNDPREV) }) else {
            return HWND_TOP;
        };
        if prev.0.is_null() {
            return HWND_TOP;
        }
        let is_card = prev == hwnd || REGISTRY.with(|reg| reg.borrow().is_registered(prev));
        if is_card {
            cursor = prev;
            continue;
        }
        if is_topmost(prev) {
            cursor = prev;
            continue;
        }
        return prev;
    }

    HWND_BOTTOM
}

/// Finds the top-level desktop shell window (`WorkerW` or `Progman`) that owns
/// the `SHELLDLL_DefView` child window.
pub(crate) fn desktop_shell_hwnd() -> Option<HWND> {
    struct SearchState {
        workerw_with_defview: Option<HWND>,
    }

    unsafe extern "system" fn enum_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
        let state = unsafe { &mut *(lparam.0 as *mut SearchState) };
        if window_class_name(hwnd) == "WorkerW" {
            let defview = unsafe { FindWindowExW(Some(hwnd), None, w!("SHELLDLL_DefView"), None) };
            if defview.is_ok_and(|h| !h.0.is_null()) {
                state.workerw_with_defview = Some(hwnd);
                return BOOL(0);
            }
        }
        BOOL(1)
    }

    // Prefer a top-level WorkerW hosting SHELLDLL_DefView if present (Win10 / 23H2 / some wallpaper setups).
    let mut state = SearchState {
        workerw_with_defview: None,
    };
    // SAFETY: `state` outlives synchronous `EnumWindows`.
    unsafe {
        let _ = EnumWindows(Some(enum_proc), LPARAM((&raw mut state) as isize));
    }
    if let Some(workerw) = state.workerw_with_defview {
        return Some(workerw);
    }

    // On Windows 11 24H2+, Progman hosts SHELLDLL_DefView directly (with WorkerW as a child).
    // SAFETY: querying shell window by fixed class name.
    if let Ok(progman) = unsafe { FindWindowW(w!("Progman"), None) }
        && !progman.0.is_null()
    {
        return Some(progman);
    }

    None
}

fn is_desktop_shell_class(class_name: &str) -> bool {
    matches!(class_name, "Progman" | "WorkerW")
}

fn schedule_win_d_recovery_timers() {
    let first_hwnd = REGISTRY.with(|reg| reg.borrow().cards.first().map(|c| c.hwnd));
    let Some(hwnd) = first_hwnd else {
        return;
    };
    // One-shot timers catch Win11 24H2's async desktop-raise animation without any idle polling.
    // SAFETY: valid card HWND owned by this thread.
    unsafe {
        let _ = SetTimer(Some(hwnd), WIN_D_RETRY_TIMER_ID_1, 60, None);
        let _ = SetTimer(Some(hwnd), WIN_D_RETRY_TIMER_ID_2, 240, None);
    }
}

unsafe extern "system" fn win_event_proc(
    _hook: HWINEVENTHOOK,
    event: u32,
    hwnd: HWND,
    id_object: i32,
    id_child: i32,
    _event_thread: u32,
    _event_time: u32,
) {
    // Only care about top-level window events (`OBJID_WINDOW == 0`, `CHILDID_SELF == 0`).
    if id_object != 0 || id_child != 0 || hwnd.0.is_null() {
        return;
    }

    let debug = DEBUG_LOGGING.load(Ordering::Relaxed);
    let fg_class = window_class_name(hwnd);

    match event {
        EVENT_SYSTEM_FOREGROUND => {
            let is_shell = is_desktop_shell_class(&fg_class);
            if is_shell {
                WIN_D_RECOVERY_COUNT.fetch_add(1, Ordering::Relaxed);
                if debug {
                    eprintln!(
                        "[desktop] Win+D/shell foreground detected hwnd={:#x} class={fg_class}",
                        hwnd.0 as usize
                    );
                }
                let _ = repin_all_widgets("shell_foreground");
                schedule_win_d_recovery_timers();
            } else {
                if debug {
                    eprintln!(
                        "[desktop] foreground changed hwnd={:#x} class={fg_class}",
                        hwnd.0 as usize
                    );
                }
                let _ = repin_all_widgets("app_foreground");
            }
        }
        EVENT_SYSTEM_MINIMIZESTART | EVENT_SYSTEM_MINIMIZEEND => {
            let reason = if event == EVENT_SYSTEM_MINIMIZESTART {
                "minimize_start"
            } else {
                "minimize_end"
            };
            let _ = repin_all_widgets(reason);
            schedule_win_d_recovery_timers();
        }
        _ => {}
    }
}

unsafe extern "system" fn subclass_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    uid_subclass: usize,
    _ref_data: usize,
) -> LRESULT {
    match msg {
        WM_MOUSEACTIVATE => {
            // Never steal focus or raise z-order on click, while still forwarding the mouse event.
            return LRESULT(MA_NOACTIVATE as isize);
        }
        WM_NCHITTEST => {
            // Keep the window strictly non-draggable by disallowing HTCAPTION.
            // SAFETY: forwarding to next subclass / gpui window proc.
            let res = unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) };
            if res.0 == HTCAPTION_CODE {
                return LRESULT(HTCLIENT_CODE);
            }
            return res;
        }
        WM_SYSCOMMAND => {
            let cmd = (wparam.0 & 0xFFF0) as u32;
            if cmd == SC_MOVE || cmd == SC_SIZE || cmd == SC_MINIMIZE || cmd == SC_MAXIMIZE {
                return LRESULT(0);
            }
        }
        WM_WINDOWPOSCHANGING => {
            if !REPINNING.get() && lparam.0 != 0 {
                // SAFETY: Win32 guarantees `lparam` points to a mutable `WINDOWPOS` for `WM_WINDOWPOSCHANGING`.
                let pos = unsafe { &mut *(lparam.0 as *mut WINDOWPOS) };
                if (pos.flags.0 & SWP_NOZORDER.0) == 0 {
                    let shell = desktop_shell_hwnd();
                    let target = compute_insert_after(hwnd, shell);
                    if pos.hwndInsertAfter != target {
                        pos.hwndInsertAfter = target;
                        if DEBUG_LOGGING.load(Ordering::Relaxed) {
                            eprintln!(
                                "[desktop] WM_WINDOWPOSCHANGING clamped hwnd={:#x} -> after={:#x}",
                                hwnd.0 as usize, target.0 as usize
                            );
                        }
                    }
                }
            }
        }
        WM_TIMER => {
            if wparam.0 == WIN_D_RETRY_TIMER_ID_1 || wparam.0 == WIN_D_RETRY_TIMER_ID_2 {
                // SAFETY: cancelling our own one-shot timer.
                unsafe {
                    let _ = KillTimer(Some(hwnd), wparam.0);
                }
                let reason = if wparam.0 == WIN_D_RETRY_TIMER_ID_1 {
                    "win_d_retry_60ms"
                } else {
                    "win_d_retry_240ms"
                };
                let _ = repin_all_widgets(reason);
                return LRESULT(0);
            }
        }
        WM_NCDESTROY => {
            REGISTRY.with(|reg| {
                let mut reg = reg.borrow_mut();
                if let Some(entry) = reg.cards.iter_mut().find(|c| c.hwnd == hwnd) {
                    entry.subclass_active = false;
                }
            });
            // SAFETY: Microsoft docs require removing the subclass in `WM_NCDESTROY`.
            unsafe {
                let _ = RemoveWindowSubclass(hwnd, Some(subclass_proc), uid_subclass);
            }
        }
        _ => {}
    }

    // SAFETY: pass unhandled messages down to gpui's window procedure intact.
    unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) }
}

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
use crossbeam_channel::Sender;
use slate_core::PixelRect;
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Dwm::{
    DWMNCRP_DISABLED, DWMWA_BORDER_COLOR, DWMWA_COLOR_NONE, DWMWA_EXCLUDED_FROM_PEEK,
    DWMWA_NCRENDERING_POLICY, DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_DONOTROUND,
    DwmSetWindowAttribute,
};
use windows::Win32::Graphics::Gdi::{GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromPoint};
use windows::Win32::UI::Accessibility::{HWINEVENTHOOK, SetWinEventHook, UnhookWinEvent};
use windows::Win32::UI::HiDpi::{AdjustWindowRectExForDpi, GetDpiForWindow};
use windows::Win32::UI::Input::KeyboardAndMouse::SetFocus;
use windows::Win32::UI::Shell::{DefSubclassProc, RemoveWindowSubclass, SetWindowSubclass};
use windows::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, EVENT_SYSTEM_FOREGROUND, EVENT_SYSTEM_MINIMIZEEND, EVENT_SYSTEM_MINIMIZESTART,
    EnumWindows, FindWindowExW, FindWindowW, GW_HWNDNEXT, GW_HWNDPREV, GWL_EXSTYLE, GWL_STYLE,
    GetClientRect, GetCursorPos, GetWindow, GetWindowLongPtrW, GetWindowRect, HC_ACTION, HHOOK,
    HWND_BOTTOM, HWND_TOP, HWND_TOPMOST, IsIconic, IsWindow, IsWindowVisible, KillTimer,
    MA_ACTIVATE, MA_NOACTIVATE, MSLLHOOKSTRUCT, SC_MAXIMIZE, SC_MINIMIZE, SC_MOVE, SC_SIZE,
    SW_HIDE, SW_SHOWNOACTIVATE, SWP_FRAMECHANGED, SWP_HIDEWINDOW, SWP_NOACTIVATE, SWP_NOMOVE,
    SWP_NOSIZE, SWP_NOZORDER, SWP_SHOWWINDOW, SetForegroundWindow, SetTimer, SetWindowLongPtrW,
    SetWindowPos, SetWindowsHookExW, ShowWindow, UnhookWindowsHookEx, WA_INACTIVE, WH_MOUSE_LL,
    WINDOW_EX_STYLE, WINDOW_STYLE, WINDOWPOS, WINEVENT_OUTOFCONTEXT, WINEVENT_SKIPOWNPROCESS,
    WM_ACTIVATE, WM_LBUTTONDOWN, WM_MBUTTONDOWN, WM_MOUSEACTIVATE, WM_NCDESTROY, WM_NCHITTEST,
    WM_RBUTTONDOWN, WM_SYSCOMMAND, WM_TIMER, WM_WINDOWPOSCHANGING, WS_BORDER, WS_CAPTION,
    WS_DLGFRAME, WS_EX_APPWINDOW, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_MAXIMIZE,
    WS_MAXIMIZEBOX, WS_MINIMIZE, WS_MINIMIZEBOX, WS_POPUP, WS_SYSMENU, WS_THICKFRAME,
};
use windows::core::{BOOL, w};

use crate::window_class_name;

const SUBCLASS_ID: usize = 0x51A7_E000;
const POPUP_SUBCLASS_ID: usize = 0x51A7_E010;
const WIN_D_RETRY_TIMER_ID_1: usize = 0x51A7_E001;
const WIN_D_RETRY_TIMER_ID_2: usize = 0x51A7_E002;
const HTCAPTION_CODE: isize = 2;
const HTCLIENT_CODE: isize = 1;

static DEBUG_LOGGING: AtomicBool = AtomicBool::new(false);
static REPIN_COUNT: AtomicU64 = AtomicU64::new(0);
static WIN_D_RECOVERY_COUNT: AtomicU64 = AtomicU64::new(0);
static MOUSE_LL_GUARD_SEQ: AtomicU64 = AtomicU64::new(1);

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
    desired_visible: bool,
    keyboard_focus_enabled: bool,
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

struct MouseLlState {
    id: u64,
    hook: HHOOK,
    popup_hwnd: HWND,
    on_dismiss: Sender<()>,
}

thread_local! {
    static REGISTRY: RefCell<DesktopRegistry> = RefCell::new(DesktopRegistry::default());
    static REPINNING: Cell<bool> = const { Cell::new(false) };
    static MOUSE_LL_STATE: RefCell<Option<MouseLlState>> = const { RefCell::new(None) };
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

        // Preserve caller's initial visibility so hidden-created windows (`show: false`)
        // never flash at `(0, 0)` before `apply_layout()` sets exact bounds and visibility.
        // SAFETY: validating visibility on an already-validated HWND.
        let initially_visible = unsafe { IsWindowVisible(hwnd) }.as_bool();
        REGISTRY.with(|reg| {
            let mut reg = reg.borrow_mut();
            reg.cards.push(RegisteredCard {
                hwnd,
                label: label.clone(),
                subclass_active: true,
                desired_visible: initially_visible,
                keyboard_focus_enabled: false,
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

    /// Moves and resizes the widget card in exact physical pixels without flickering
    /// or stealing focus. Re-applies once if a cross-monitor `WM_DPICHANGED` alters the rect.
    pub fn set_bounds(&self, rect: PixelRect) {
        // SAFETY: validate owned HWND before querying/mutating bounds.
        if !unsafe { IsWindow(Some(self.hwnd)) }.as_bool() {
            return;
        }
        let target_w = rect.width().max(1);
        let target_h = rect.height().max(1);

        let mut cur = RECT::default();
        if unsafe { GetWindowRect(self.hwnd, &mut cur) }.is_ok()
            && cur.left == rect.left
            && cur.top == rect.top
            && cur.right - cur.left == target_w
            && cur.bottom - cur.top == target_h
        {
            return;
        }

        // SAFETY: valid top-level card HWND on owning UI thread.
        unsafe {
            let _ = SetWindowPos(
                self.hwnd,
                None,
                rect.left,
                rect.top,
                target_w,
                target_h,
                SWP_NOACTIVATE | SWP_NOZORDER,
            );
        }

        // Cross-monitor DPI transitions cause gpui's WM_DPICHANGED handler to apply
        // Windows's suggested rect; re-apply once at the destination DPI if needed.
        if unsafe { GetWindowRect(self.hwnd, &mut cur) }.is_ok()
            && (cur.left != rect.left
                || cur.top != rect.top
                || cur.right - cur.left != target_w
                || cur.bottom - cur.top != target_h)
        {
            unsafe {
                let _ = SetWindowPos(
                    self.hwnd,
                    None,
                    rect.left,
                    rect.top,
                    target_w,
                    target_h,
                    SWP_NOACTIVATE | SWP_NOZORDER,
                );
            }
        }
    }

    /// Shows or hides the widget card without stealing focus. Hidden cards stay hidden
    /// across `Win + D` and foreground repins until shown again.
    pub fn set_visible(&self, visible: bool) {
        REGISTRY.with(|reg| {
            let mut reg = reg.borrow_mut();
            if let Some(entry) = reg.cards.iter_mut().find(|c| c.hwnd == self.hwnd) {
                entry.desired_visible = visible;
            }
        });

        // SAFETY: validate owned HWND before toggling visibility.
        if !unsafe { IsWindow(Some(self.hwnd)) }.as_bool() {
            return;
        }
        let currently_visible = unsafe { IsWindowVisible(self.hwnd) }.as_bool();
        if currently_visible == visible {
            return;
        }
        unsafe {
            if visible {
                let _ = ShowWindow(self.hwnd, SW_SHOWNOACTIVATE);
            } else {
                let _ = ShowWindow(self.hwnd, SW_HIDE);
            }
        }
        if visible {
            let _ = repin_all_widgets("set_visible_show");
        }
    }

    pub fn is_visible(&self) -> bool {
        REGISTRY.with(|reg| {
            reg.borrow()
                .cards
                .iter()
                .find(|c| c.hwnd == self.hwnd)
                .map(|c| c.desired_visible)
                .unwrap_or(false)
        })
    }

    /// Re-pins the widget stack immediately above the desktop shell host.
    pub fn repin(&self) {
        let _ = repin_all_widgets("card_repin");
    }

    /// Temporarily allows keyboard focus/activation while an inline text input is active,
    /// keeping `WS_EX_TOOLWINDOW` and clamping z-order to the desktop layer in `WM_WINDOWPOSCHANGING`.
    /// Passing `false` cleanly restores `WS_EX_NOACTIVATE` + `MA_NOACTIVATE`.
    pub fn set_keyboard_focus_enabled(&self, enabled: bool) {
        // SAFETY: validate owned HWND before mutating styles or focus.
        if !unsafe { IsWindow(Some(self.hwnd)) }.as_bool() {
            return;
        }
        REGISTRY.with(|reg| {
            let mut reg = reg.borrow_mut();
            if let Some(entry) = reg.cards.iter_mut().find(|c| c.hwnd == self.hwnd) {
                entry.keyboard_focus_enabled = enabled;
            }
        });
        apply_keyboard_focus_style(self.hwnd, enabled);
        if enabled {
            // SAFETY: invoked synchronously from a user click inside this card on the UI thread.
            unsafe {
                let _ = SetForegroundWindow(self.hwnd);
                let _ = SetFocus(Some(self.hwnd));
            }
            let _ = repin_all_widgets("keyboard_focus_on");
        }
    }
}

fn apply_keyboard_focus_style(hwnd: HWND, enabled: bool) {
    // SAFETY: valid top-level card HWND on owning UI thread.
    unsafe {
        let ex_style = GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32;
        let next_ex = if enabled {
            (ex_style & !WS_EX_NOACTIVATE.0) | WS_EX_TOOLWINDOW.0
        } else {
            ex_style | WS_EX_TOOLWINDOW.0 | WS_EX_NOACTIVATE.0
        };
        if next_ex != ex_style {
            let _ = SetWindowLongPtrW(hwnd, GWL_EXSTYLE, next_ex as isize);
            let _ = SetWindowPos(
                hwnd,
                None,
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_FRAMECHANGED,
            );
        }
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

    let cards: Vec<(HWND, String, bool)> = REGISTRY.with(|reg| {
        reg.borrow()
            .cards
            .iter()
            .map(|c| (c.hwnd, c.label.clone(), c.desired_visible))
            .collect()
    });
    if cards.is_empty() {
        return Ok(());
    }

    let shell = desktop_shell_hwnd();
    let debug = DEBUG_LOGGING.load(Ordering::Relaxed);

    for (hwnd, label, desired_visible) in &cards {
        // SAFETY: guard against stale destroyed HWNDs.
        if !unsafe { IsWindow(Some(*hwnd)) }.as_bool() {
            continue;
        }
        if !*desired_visible {
            if unsafe { IsWindowVisible(*hwnd) }.as_bool() {
                unsafe {
                    let _ = SetWindowPos(
                        *hwnd,
                        None,
                        0,
                        0,
                        0,
                        0,
                        SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_NOZORDER | SWP_HIDEWINDOW,
                    );
                }
            }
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
            let focus_enabled = REGISTRY.with(|reg| {
                reg.borrow()
                    .cards
                    .iter()
                    .find(|c| c.hwnd == hwnd)
                    .is_some_and(|c| c.keyboard_focus_enabled)
            });
            if focus_enabled {
                return LRESULT(MA_ACTIVATE as isize);
            }
            // Never steal focus or raise z-order on click, while still forwarding the mouse event.
            return LRESULT(MA_NOACTIVATE as isize);
        }
        WM_ACTIVATE => {
            if (wparam.0 & 0xFFFF) as u32 == WA_INACTIVE {
                let was_enabled = REGISTRY.with(|reg| {
                    let mut reg = reg.borrow_mut();
                    if let Some(entry) = reg.cards.iter_mut().find(|c| c.hwnd == hwnd)
                        && entry.keyboard_focus_enabled
                    {
                        entry.keyboard_focus_enabled = false;
                        true
                    } else {
                        false
                    }
                });
                if was_enabled {
                    apply_keyboard_focus_style(hwnd, false);
                }
            }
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

/// Returns the current cursor position in physical virtual-screen coordinates.
pub fn get_cursor_pos() -> Option<(i32, i32)> {
    let mut pt = POINT::default();
    // SAFETY: reading cursor position into stack `POINT`.
    unsafe { GetCursorPos(&mut pt) }.ok()?;
    Some((pt.x, pt.y))
}

/// Returns the DPI scale factor of the monitor containing physical point `(x, y)`.
pub fn monitor_scale_at_point(x: i32, y: i32) -> f32 {
    use windows::Win32::UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI};
    let pt = POINT { x, y };
    // SAFETY: querying nearest monitor handle for physical point.
    let hmon = unsafe { MonitorFromPoint(pt, MONITOR_DEFAULTTONEAREST) };
    let mut dx = 96u32;
    let mut dy = 96u32;
    if unsafe { GetDpiForMonitor(hmon, MDT_EFFECTIVE_DPI, &mut dx, &mut dy) }.is_ok() && dx > 0 {
        dx as f32 / 96.0
    } else {
        1.0
    }
}

/// Scales logical client dimensions `(logical_w, logical_h)` to physical pixels at `dpi_x`.
fn scale_logical_client_size(logical_w: f32, logical_h: f32, dpi_x: u32) -> (i32, i32) {
    let dpi = if dpi_x > 0 { dpi_x } else { 96 };
    let dpi_scale = dpi as f32 / 96.0;
    (
        (logical_w * dpi_scale).round().max(1.0) as i32,
        (logical_h * dpi_scale).round().max(1.0) as i32,
    )
}

/// Computes outer physical window dimensions `(outer_w, outer_h)` for a client rect
/// using the window's actual Win32 style/ex-style at `dpi` (stripping transient
/// `WS_MINIMIZE` / `WS_MAXIMIZE` bits so normal windowed frame metrics are used).
fn compute_outer_size_for_style_dpi(
    client_w: i32,
    client_h: i32,
    style: WINDOW_STYLE,
    ex_style: WINDOW_EX_STYLE,
    dpi: u32,
) -> (i32, i32) {
    let cw = client_w.max(1);
    let ch = client_h.max(1);
    let normal_style = WINDOW_STYLE(style.0 & !(WS_MINIMIZE.0 | WS_MAXIMIZE.0));
    let mut frame = RECT {
        left: 0,
        top: 0,
        right: cw,
        bottom: ch,
    };
    // SAFETY: `frame` is a valid stack `RECT` initialized to the desired physical client size.
    if unsafe { AdjustWindowRectExForDpi(&mut frame, normal_style, false, ex_style, dpi.max(96)) }
        .is_ok()
    {
        (
            (frame.right - frame.left).max(1),
            (frame.bottom - frame.top).max(1),
        )
    } else {
        (cw, ch)
    }
}

/// Measures the live non-client frame delta `(outer - client)` when `hwnd` is already at
/// `expected_dpi` and not minimized, accurately reflecting both standard Win32 chrome and
/// custom `WM_NCCALCSIZE` (borderless/custom-titlebar) windows.
fn measure_live_non_client_delta(hwnd: HWND, expected_dpi: u32) -> Option<(i32, i32)> {
    // SAFETY: read-only DPI, state, and geometry queries on a validated HWND.
    unsafe {
        if IsIconic(hwnd).as_bool() || GetDpiForWindow(hwnd) != expected_dpi {
            return None;
        }
        let mut wr = RECT::default();
        let mut cr = RECT::default();
        if GetWindowRect(hwnd, &mut wr).is_err() || GetClientRect(hwnd, &mut cr).is_err() {
            return None;
        }
        let win_w = wr.right - wr.left;
        let win_h = wr.bottom - wr.top;
        let cli_w = cr.right - cr.left;
        let cli_h = cr.bottom - cr.top;
        if cli_w > 0 && cli_h > 0 && win_w >= cli_w && win_h >= cli_h {
            Some((win_w - cli_w, win_h - cli_h))
        } else {
            None
        }
    }
}

/// Computes a centered physical pixel rect for a window of outer size `(outer_w, outer_h)`
/// clamped cleanly inside `work_area`.
pub fn compute_centered_window_rect(
    work_area: PixelRect,
    outer_w: i32,
    outer_h: i32,
) -> PixelRect {
    let wa_w = work_area.width().max(1);
    let wa_h = work_area.height().max(1);
    let clamped_w = outer_w.max(1).min(wa_w);
    let clamped_h = outer_h.max(1).min(wa_h);
    let left = (work_area.left + (wa_w - clamped_w) / 2)
        .clamp(work_area.left, work_area.right - clamped_w);
    let top = (work_area.top + (wa_h - clamped_h) / 2)
        .clamp(work_area.top, work_area.bottom - clamped_h);
    PixelRect::new(left, top, left + clamped_w, top + clamped_h)
}

/// Centers a top-level framed window (`WindowKind::Normal`) on `work_area` at `target_dpi_x`,
/// clamping to `work_area`, re-applying once if a cross-monitor `WM_DPICHANGED` or live
/// non-client frame delta alters the rect, and ensuring the window is shown in place.
pub fn center_window_on_work_area(
    hwnd_raw: isize,
    work_area: PixelRect,
    logical_w: f32,
    logical_h: f32,
    target_dpi_x: u32,
) {
    let hwnd = HWND(hwnd_raw as *mut c_void);
    // SAFETY: validate owned top-level HWND before querying styles or mutating bounds.
    if hwnd.0.is_null() || !unsafe { IsWindow(Some(hwnd)) }.as_bool() {
        return;
    }
    if work_area.width() <= 0 || work_area.height() <= 0 {
        return;
    }

    let dpi = if target_dpi_x > 0 { target_dpi_x } else { 96 };
    let (client_w, client_h) = scale_logical_client_size(logical_w, logical_h, dpi);

    // SAFETY: read-only style queries on validated HWND.
    let style = WINDOW_STYLE(unsafe { GetWindowLongPtrW(hwnd, GWL_STYLE) } as u32);
    let ex_style = WINDOW_EX_STYLE(unsafe { GetWindowLongPtrW(hwnd, GWL_EXSTYLE) } as u32);
    let (outer_w, outer_h) = if let Some((nc_w, nc_h)) = measure_live_non_client_delta(hwnd, dpi) {
        (client_w + nc_w, client_h + nc_h)
    } else {
        compute_outer_size_for_style_dpi(client_w, client_h, style, ex_style, dpi)
    };

    let target = compute_centered_window_rect(work_area, outer_w, outer_h);
    let w = target.width().max(1);
    let h = target.height().max(1);

    // Move/size into place (only if current bounds differ).
    let mut cur = RECT::default();
    let needs_initial_move = unsafe { GetWindowRect(hwnd, &mut cur) }.is_err()
        || cur.left != target.left
        || cur.top != target.top
        || cur.right - cur.left != w
        || cur.bottom - cur.top != h;
    if needs_initial_move {
        // SAFETY: valid top-level HWND owned by this UI thread.
        unsafe {
            let _ = SetWindowPos(
                hwnd,
                None,
                target.left,
                target.top,
                w,
                h,
                SWP_NOZORDER | SWP_NOACTIVATE,
            );
        }
    }

    // Re-check at the destination DPI: handles cross-monitor WM_DPICHANGED suggested-rect
    // adjustments and refines outer dimensions with the real measured non-client frame delta.
    let (final_outer_w, final_outer_h) =
        if let Some((nc_w, nc_h)) = measure_live_non_client_delta(hwnd, dpi) {
            (client_w + nc_w, client_h + nc_h)
        } else {
            (outer_w, outer_h)
        };
    let final_target = compute_centered_window_rect(work_area, final_outer_w, final_outer_h);
    let fw = final_target.width().max(1);
    let fh = final_target.height().max(1);
    if unsafe { GetWindowRect(hwnd, &mut cur) }.is_ok()
        && (cur.left != final_target.left
            || cur.top != final_target.top
            || cur.right - cur.left != fw
            || cur.bottom - cur.top != fh)
    {
        // SAFETY: valid top-level HWND owned by this UI thread.
        unsafe {
            let _ = SetWindowPos(
                hwnd,
                None,
                final_target.left,
                final_target.top,
                fw,
                fh,
                SWP_NOZORDER | SWP_NOACTIVATE,
            );
        }
    }

    // Ensure the centered window is visible if called on a hidden HWND.
    // SAFETY: valid top-level HWND owned by this UI thread.
    if !unsafe { IsWindowVisible(hwnd) }.as_bool() {
        unsafe {
            let _ = SetWindowPos(
                hwnd,
                None,
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_SHOWWINDOW,
            );
        }
    }
}

/// Positions a topmost borderless popup menu window in physical pixels, clamping it
/// cleanly inside the nearest monitor's work area so short cards never clip menus.
pub fn position_popup_window(hwnd_raw: isize, phys_x: i32, phys_y: i32, phys_w: i32, phys_h: i32) {
    let hwnd = HWND(hwnd_raw as *mut c_void);
    if hwnd.0.is_null() || !unsafe { IsWindow(Some(hwnd)) }.as_bool() {
        return;
    }
    let w = phys_w.max(1);
    let h = phys_h.max(1);
    let pt = POINT { x: phys_x, y: phys_y };
    let hmon = unsafe { MonitorFromPoint(pt, MONITOR_DEFAULTTONEAREST) };
    let mut info = MONITORINFO {
        cbSize: std::mem::size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    let (mut x, mut y) = (phys_x, phys_y);
    if unsafe { GetMonitorInfoW(hmon, &mut info) }.as_bool() {
        let wa = info.rcWork;
        let pad = 6;
        if x + w > wa.right - pad {
            x = (wa.right - pad - w).max(wa.left + pad);
        }
        if x < wa.left + pad {
            x = wa.left + pad;
        }
        if y + h > wa.bottom - pad {
            y = (wa.bottom - pad - h).max(wa.top + pad);
        }
        if y < wa.top + pad {
            y = wa.top + pad;
        }
    }

    // Apply clean borderless DWM settings (no blur/acrylic) and show topmost without clipping.
    apply_dwm_frameless_attributes(hwnd);
    unsafe {
        let _ = SetWindowPos(hwnd, Some(HWND_TOPMOST), x, y, w, h, SWP_SHOWWINDOW);
    }
    // Re-apply once if crossing DPI monitors changed size via WM_DPICHANGED.
    let mut cur = RECT::default();
    if unsafe { GetWindowRect(hwnd, &mut cur) }.is_ok()
        && (cur.left != x || cur.top != y || cur.right - cur.left != w || cur.bottom - cur.top != h)
    {
        unsafe {
            let _ = SetWindowPos(hwnd, Some(HWND_TOPMOST), x, y, w, h, SWP_SHOWWINDOW);
        }
    }
}

/// RAII subclass guard for a shared context-menu popup window that signals `on_dismiss`
/// whenever the popup loses activation (`WM_ACTIVATE(WA_INACTIVE)`).
pub struct PopupDismissGuard {
    hwnd: HWND,
    state_ptr: *mut Sender<()>,
    _not_send_sync: std::marker::PhantomData<*mut ()>,
}

impl PopupDismissGuard {
    pub fn attach(hwnd_raw: isize, on_dismiss: Sender<()>) -> Result<Self> {
        let hwnd = HWND(hwnd_raw as *mut c_void);
        if hwnd.0.is_null() || !unsafe { IsWindow(Some(hwnd)) }.as_bool() {
            bail!("cannot attach PopupDismissGuard to invalid HWND {hwnd_raw:#x}");
        }
        let state_ptr = Box::into_raw(Box::new(on_dismiss));
        let ok = unsafe {
            SetWindowSubclass(
                hwnd,
                Some(popup_dismiss_proc),
                POPUP_SUBCLASS_ID,
                state_ptr as usize,
            )
        };
        if !ok.as_bool() {
            // SAFETY: subclass was not installed, reclaim box immediately.
            unsafe { drop(Box::from_raw(state_ptr)) };
            bail!("SetWindowSubclass failed for popup HWND {hwnd_raw:#x}");
        }
        Ok(Self {
            hwnd,
            state_ptr,
            _not_send_sync: std::marker::PhantomData,
        })
    }
}

impl Drop for PopupDismissGuard {
    fn drop(&mut self) {
        if !self.hwnd.0.is_null() && unsafe { IsWindow(Some(self.hwnd)) }.as_bool() {
            unsafe {
                let _ = RemoveWindowSubclass(self.hwnd, Some(popup_dismiss_proc), POPUP_SUBCLASS_ID);
            }
        }
        if !self.state_ptr.is_null() {
            // SAFETY: subclass has been removed (or window destroyed), safe to reclaim.
            unsafe { drop(Box::from_raw(self.state_ptr)) };
            self.state_ptr = std::ptr::null_mut();
        }
    }
}

unsafe extern "system" fn popup_dismiss_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    uid_subclass: usize,
    ref_data: usize,
) -> LRESULT {
    match msg {
        WM_ACTIVATE => {
            if (wparam.0 & 0xFFFF) as u32 == WA_INACTIVE && ref_data != 0 {
                // SAFETY: `ref_data` stays valid until `PopupDismissGuard::drop` removes the subclass.
                let tx = unsafe { &*(ref_data as *const Sender<()>) };
                let _ = tx.try_send(());
            }
        }
        WM_NCDESTROY => {
            unsafe {
                let _ = RemoveWindowSubclass(hwnd, Some(popup_dismiss_proc), uid_subclass);
            }
        }
        _ => {}
    }
    unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) }
}

/// Short-lived RAII `WH_MOUSE_LL` watcher installed ONLY while a context menu popup is open.
/// Dismisses the popup when `WM_LBUTTONDOWN` / `WM_RBUTTONDOWN` / `WM_MBUTTONDOWN` falls outside
/// `GetWindowRect(popup_hwnd)` (handles wallpaper, taskbar, other apps, and `WS_EX_NOACTIVATE` cards).
/// Unhooks immediately on `Drop`. Must be created and dropped on the UI thread.
pub struct PopupOutsideClickGuard {
    id: u64,
    released: bool,
    _not_send_sync: std::marker::PhantomData<*mut ()>,
}

impl PopupOutsideClickGuard {
    pub fn attach(popup_hwnd_raw: isize, on_dismiss: Sender<()>) -> Result<Self> {
        let popup_hwnd = HWND(popup_hwnd_raw as *mut c_void);
        if popup_hwnd.0.is_null() || !unsafe { IsWindow(Some(popup_hwnd)) }.as_bool() {
            bail!("cannot attach PopupOutsideClickGuard to invalid HWND {popup_hwnd_raw:#x}");
        }

        // Unhook any lingering previous watcher first so at most one WH_MOUSE_LL hook is active.
        if let Some(prev) = MOUSE_LL_STATE.with(|slot| slot.borrow_mut().take()) {
            // SAFETY: unhooks previous handle installed on this thread.
            let _ = unsafe { UnhookWindowsHookEx(prev.hook) };
        }

        let id = MOUSE_LL_GUARD_SEQ.fetch_add(1, Ordering::Relaxed);
        // SAFETY: `mouse_ll_proc` matches `HOOKPROC`; `hMod = None`, `dwThreadId = 0` installs
        // a process-local low-level mouse hook pumped on the calling UI thread.
        let hook = unsafe { SetWindowsHookExW(WH_MOUSE_LL, Some(mouse_ll_proc), None, 0) }
            .context("SetWindowsHookExW(WH_MOUSE_LL) failed")?;

        MOUSE_LL_STATE.with(|slot| {
            *slot.borrow_mut() = Some(MouseLlState {
                id,
                hook,
                popup_hwnd,
                on_dismiss,
            });
        });

        Ok(Self {
            id,
            released: false,
            _not_send_sync: std::marker::PhantomData,
        })
    }
}

impl Drop for PopupOutsideClickGuard {
    fn drop(&mut self) {
        if self.released {
            return;
        }
        self.released = true;
        let removed = MOUSE_LL_STATE.with(|slot| {
            let mut guard = slot.borrow_mut();
            if guard.as_ref().is_some_and(|st| st.id == self.id) {
                guard.take()
            } else {
                None
            }
        });
        if let Some(state) = removed {
            // SAFETY: handle returned by `SetWindowsHookExW` on this thread and not yet unhooked.
            let _ = unsafe { UnhookWindowsHookEx(state.hook) };
        }
    }
}

unsafe extern "system" fn mouse_ll_proc(ncode: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if ncode == HC_ACTION as i32 && lparam.0 != 0 {
        let msg = wparam.0 as u32;
        if msg == WM_LBUTTONDOWN || msg == WM_RBUTTONDOWN || msg == WM_MBUTTONDOWN {
            // SAFETY: Win32 guarantees `lparam` points to `MSLLHOOKSTRUCT` for `WH_MOUSE_LL`.
            let info = unsafe { &*(lparam.0 as *const MSLLHOOKSTRUCT) };
            let pt = info.pt;
            MOUSE_LL_STATE.with(|slot| {
                if let Ok(guard) = slot.try_borrow()
                    && let Some(st) = guard.as_ref()
                {
                    if unsafe { IsWindow(Some(st.popup_hwnd)) }.as_bool() {
                        let mut rect = RECT::default();
                        if unsafe { GetWindowRect(st.popup_hwnd, &mut rect) }.is_ok() {
                            let outside = pt.x < rect.left
                                || pt.x >= rect.right
                                || pt.y < rect.top
                                || pt.y >= rect.bottom;
                            if outside {
                                let _ = st.on_dismiss.try_send(());
                            }
                        }
                    } else {
                        let _ = st.on_dismiss.try_send(());
                    }
                }
            });
        }
    }
    // SAFETY: always pass mouse input untouched to the hook chain.
    unsafe { CallNextHookEx(None, ncode, wparam, lparam) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn centered_window_rect_handles_standard_1080p_positive_negative_and_undersized() {
        // Standard 1080p primary monitor with bottom 40px taskbar (1920x1040 work area).
        let primary_1080p = PixelRect::new(0, 0, 1920, 1040);
        let p = compute_centered_window_rect(primary_1080p, 796, 599);
        assert_eq!(p, PixelRect::new(562, 220, 1358, 819));
        assert!(p.left > 0 && p.top > 0);
        assert!((p.left - primary_1080p.left - (primary_1080p.right - p.right)).abs() <= 1);
        assert!((p.top - primary_1080p.top - (primary_1080p.bottom - p.bottom)).abs() <= 1);

        // 1080p primary monitor with left or top taskbar (non-zero work_area origin).
        let left_taskbar = PixelRect::new(80, 0, 1920, 1080);
        let lt = compute_centered_window_rect(left_taskbar, 780, 560);
        assert_eq!(lt, PixelRect::new(610, 260, 1390, 820));
        let top_taskbar = PixelRect::new(0, 48, 1920, 1080);
        let tt = compute_centered_window_rect(top_taskbar, 780, 560);
        assert_eq!(tt, PixelRect::new(570, 284, 1350, 844));

        // Standard secondary monitor right of primary (2560x1400 work area).
        let right_mon = PixelRect::new(1920, 0, 4480, 1400);
        let r = compute_centered_window_rect(right_mon, 1000, 700);
        assert_eq!(r, PixelRect::new(2700, 350, 3700, 1050));

        // Secondary monitor left of primary (negative X coordinates).
        let left_mon = PixelRect::new(-1920, 0, 0, 1040);
        let l = compute_centered_window_rect(left_mon, 780, 560);
        assert_eq!(l, PixelRect::new(-1350, 240, -570, 800));

        // Secondary monitor above primary (negative Y coordinates).
        let above_mon = PixelRect::new(0, -1440, 2560, -40);
        let a = compute_centered_window_rect(above_mon, 980, 700);
        assert_eq!(a, PixelRect::new(790, -1090, 1770, -390));

        // Secondary monitor left & above primary (negative X and Y).
        let neg_both = PixelRect::new(-3840, -2160, 0, -60);
        let nb = compute_centered_window_rect(neg_both, 1190, 896);
        assert_eq!(nb, PixelRect::new(-2515, -1558, -1325, -662));

        // Undersized work areas (positive and negative) clamp cleanly without overflowing bounds.
        let small_pos = PixelRect::new(100, 50, 700, 450); // 600x400
        assert_eq!(compute_centered_window_rect(small_pos, 1170, 840), small_pos);

        let small_neg = PixelRect::new(-800, -500, -200, -100); // 600x400
        assert_eq!(compute_centered_window_rect(small_neg, 1170, 840), small_neg);
    }

    #[test]
    fn mixed_dpi_scaling_frame_adjustment_and_centering() {
        // Logical 780x560 Settings window across 100% (96), 125% (120), 150% (144), and invalid 0 DPI.
        assert_eq!(scale_logical_client_size(780.0, 560.0, 0), (780, 560));
        assert_eq!(scale_logical_client_size(780.0, 560.0, 96), (780, 560));
        assert_eq!(scale_logical_client_size(780.0, 560.0, 120), (975, 700));
        assert_eq!(scale_logical_client_size(780.0, 560.0, 144), (1170, 840));

        let normal_style =
            WS_CAPTION | WS_THICKFRAME | WS_SYSMENU | WS_MINIMIZEBOX | WS_MAXIMIZEBOX;
        let normal_ex = WS_EX_APPWINDOW;

        let (c96_w, c96_h) = scale_logical_client_size(780.0, 560.0, 96);
        let (o96_w, o96_h) =
            compute_outer_size_for_style_dpi(c96_w, c96_h, normal_style, normal_ex, 96);
        let (c120_w, c120_h) = scale_logical_client_size(780.0, 560.0, 120);
        let (o120_w, o120_h) =
            compute_outer_size_for_style_dpi(c120_w, c120_h, normal_style, normal_ex, 120);
        let (c144_w, c144_h) = scale_logical_client_size(780.0, 560.0, 144);
        let (o144_w, o144_h) =
            compute_outer_size_for_style_dpi(c144_w, c144_h, normal_style, normal_ex, 144);

        // Framed outer size must include non-client chrome and grow strictly with DPI.
        assert!(o96_w > c96_w && o96_h > c96_h);
        assert!(o120_w > o96_w && o120_h > o96_h);
        assert!(o144_w > o120_w && o144_h > o120_h);

        // Transient WS_MAXIMIZE / WS_MINIMIZE bits must not skew normal frame metrics.
        assert_eq!(
            compute_outer_size_for_style_dpi(
                c120_w,
                c120_h,
                normal_style | WS_MAXIMIZE | WS_MINIMIZE,
                normal_ex,
                120,
            ),
            (o120_w, o120_h)
        );

        // Borderless style adds zero frame overhead.
        assert_eq!(
            compute_outer_size_for_style_dpi(
                c144_w,
                c144_h,
                WINDOW_STYLE(0),
                WINDOW_EX_STYLE(0),
                144,
            ),
            (c144_w, c144_h)
        );

        // Mixed-DPI centering on 1440p @ 125% (negative left) and 4K @ 150% (positive right).
        let left_1440p_125 = PixelRect::new(-2560, 0, 0, 1390);
        let rect_125 = compute_centered_window_rect(left_1440p_125, o120_w, o120_h);
        assert_eq!(rect_125.width(), o120_w);
        assert_eq!(rect_125.height(), o120_h);
        assert!(rect_125.left > left_1440p_125.left && rect_125.right < left_1440p_125.right);
        assert!(rect_125.top > left_1440p_125.top && rect_125.bottom < left_1440p_125.bottom);
        assert!(
            ((rect_125.left - left_1440p_125.left) - (left_1440p_125.right - rect_125.right)).abs()
                <= 1
        );
        assert!(
            ((rect_125.top - left_1440p_125.top) - (left_1440p_125.bottom - rect_125.bottom)).abs()
                <= 1
        );

        let right_4k_150 = PixelRect::new(1920, 0, 5760, 2100);
        let rect_150 = compute_centered_window_rect(right_4k_150, o144_w, o144_h);
        assert_eq!(rect_150.width(), o144_w);
        assert_eq!(rect_150.height(), o144_h);
        assert!(rect_150.left > right_4k_150.left && rect_150.right < right_4k_150.right);
        assert!(rect_150.top > right_4k_150.top && rect_150.bottom < right_4k_150.bottom);
        assert!(
            ((rect_150.left - right_4k_150.left) - (right_4k_150.right - rect_150.right)).abs()
                <= 1
        );
        assert!(
            ((rect_150.top - right_4k_150.top) - (right_4k_150.bottom - rect_150.bottom)).abs()
                <= 1
        );
    }
}

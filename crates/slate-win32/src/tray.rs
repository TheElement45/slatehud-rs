//! RAII native Win32 system tray icon with embedded `IDI_APP_ICON`, left-click/double-click
//! opening Settings, `SlateHUD.OpenSettings` second-launch IPC listener, and streamlined
//! right-click menu (`Open Settings`, `Reload Layout`, `Start with Windows`, `Quit`).

use std::cell::RefCell;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicU32, Ordering};
use std::thread::{self, JoinHandle};

use crossbeam_channel::{Receiver, Sender, bounded};
use windows::Win32::Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Shell::{
    NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NOTIFYICONDATAW, Shell_NotifyIconW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyMenu, DestroyWindow,
    DispatchMessageW, GWLP_USERDATA, GetCursorPos, GetMessageW, GetSystemMetrics,
    GetWindowLongPtrW, HMENU, IDI_APPLICATION, LoadIconW, MF_CHECKED, MF_SEPARATOR, MF_STRING,
    MF_UNCHECKED, MSG, PostMessageW, PostQuitMessage, RegisterClassW, RegisterWindowMessageW,
    SetForegroundWindow, SetMenuDefaultItem, SetWindowLongPtrW, SM_CXSMICON, SM_CYSMICON,
    SPI_SETWORKAREA, TPM_BOTTOMALIGN, TPM_LEFTALIGN, TPM_NONOTIFY, TPM_RETURNCMD, TPM_RIGHTBUTTON,
    TrackPopupMenu, TranslateMessage, UnregisterClassW, WM_APP, WM_CLOSE, WM_CONTEXTMENU,
    WM_DESTROY, WM_DISPLAYCHANGE, WM_LBUTTONDBLCLK, WM_LBUTTONUP, WM_NULL, WM_RBUTTONUP,
    WM_SETTINGCHANGE, WNDCLASSW, WS_EX_TOOLWINDOW,
};
use windows::core::{HSTRING, PCWSTR, w};

use crate::icons::{OwnedHIcon, load_embedded_icon};
use crate::instance::{TRAY_WINDOW_CLASS, register_open_settings_message};

const WM_TRAY_CALLBACK: u32 = WM_APP + 42;
const CMD_OPEN_SETTINGS: usize = 1001;
const CMD_RELOAD_LAYOUT: usize = 1002;
const CMD_TOGGLE_AUTOSTART: usize = 1003;
const CMD_QUIT: usize = 1004;
const CMD_TOGGLE_PRIVACY: usize = 1005;
const TRAY_ICON_ID: u32 = 1;

static TASKBAR_CREATED_MSG: AtomicU32 = AtomicU32::new(0);
static OPEN_SETTINGS_MSG: AtomicU32 = AtomicU32::new(0);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayEvent {
    OpenSettings,
    ReloadLayout,
    TogglePrivacyMode,
    ToggleAutostart,
    DisplayTopologyChanged,
    Quit,
}

struct OwnedMenu(HMENU);

impl Drop for OwnedMenu {
    fn drop(&mut self) {
        if !self.0.0.is_null() {
            // SAFETY: `self.0` was created by `CreatePopupMenu` and is owned here.
            let _ = unsafe { DestroyMenu(self.0) };
        }
    }
}

struct OwnedTrayWindow {
    hwnd: HWND,
    hinstance: HINSTANCE,
    class_name: HSTRING,
    registered_class: bool,
}

impl Drop for OwnedTrayWindow {
    fn drop(&mut self) {
        if !self.hwnd.0.is_null() {
            // SAFETY: destroying the hidden message-only window owned by this thread.
            let _ = unsafe { DestroyWindow(self.hwnd) };
        }
        if self.registered_class {
            // SAFETY: unregistering our class after its window has been destroyed.
            let _ = unsafe { UnregisterClassW(PCWSTR(self.class_name.as_ptr()), Some(self.hinstance)) };
        }
    }
}

struct NotifyIconGuard {
    hwnd: HWND,
    added: bool,
    _owned_icon: Option<OwnedHIcon>,
}

impl NotifyIconGuard {
    fn add(&mut self, tooltip: &str) {
        // Prefer embedded `IDI_APP_ICON` at small-icon metrics; fall back to shared system icon.
        // SAFETY: querying standard small-icon dimensions.
        let (cx, cy) = unsafe { (GetSystemMetrics(SM_CXSMICON), GetSystemMetrics(SM_CYSMICON)) };
        let embedded = load_embedded_icon(cx, cy);
        let icon = match embedded.as_ref() {
            Some(owned) => owned.raw(),
            // Shared system icon does not need DestroyIcon.
            None => unsafe { LoadIconW(None, IDI_APPLICATION) }.unwrap_or_default(),
        };

        let mut data = NOTIFYICONDATAW {
            cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
            hWnd: self.hwnd,
            uID: TRAY_ICON_ID,
            uFlags: NIF_MESSAGE | NIF_ICON | NIF_TIP,
            uCallbackMessage: WM_TRAY_CALLBACK,
            hIcon: icon,
            ..Default::default()
        };
        let utf16: Vec<u16> = tooltip.encode_utf16().collect();
        let max_len = data.szTip.len().saturating_sub(1);
        let copy_len = utf16.len().min(max_len);
        data.szTip[..copy_len].copy_from_slice(&utf16[..copy_len]);

        // SAFETY: `data` has initialized `cbSize`, valid `hWnd`, and NUL-terminated tip.
        self.added = unsafe { Shell_NotifyIconW(NIM_ADD, &data) }.as_bool();
        self._owned_icon = embedded;
    }

    fn delete(&mut self) {
        if self.added {
            let data = NOTIFYICONDATAW {
                cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
                hWnd: self.hwnd,
                uID: TRAY_ICON_ID,
                ..Default::default()
            };
            // SAFETY: removing our own tray icon registration.
            let _ = unsafe { Shell_NotifyIconW(NIM_DELETE, &data) };
            self.added = false;
        }
        self._owned_icon = None;
    }
}

impl Drop for NotifyIconGuard {
    fn drop(&mut self) {
        self.delete();
    }
}

struct TrayContext {
    tx: Sender<TrayEvent>,
    tooltip: String,
    privacy_enabled: Arc<AtomicBool>,
    autostart_enabled: Arc<AtomicBool>,
    icon_guard: RefCell<NotifyIconGuard>,
}

/// System tray handle running a dedicated message-only Win32 thread.
pub struct SystemTray {
    hwnd_raw: Arc<AtomicIsize>,
    privacy_enabled: Arc<AtomicBool>,
    autostart_enabled: Arc<AtomicBool>,
    events_rx: Receiver<TrayEvent>,
    thread: Option<JoinHandle<()>>,
}

impl SystemTray {
    pub fn start(tooltip: impl Into<String>) -> Self {
        let tooltip = tooltip.into();
        let (tx, events_rx) = bounded::<TrayEvent>(16);
        let (ready_tx, ready_rx) = bounded::<isize>(1);
        let hwnd_raw = Arc::new(AtomicIsize::new(0));
        let privacy_enabled = Arc::new(AtomicBool::new(false));
        let autostart_enabled = Arc::new(AtomicBool::new(false));
        let thread_hwnd = Arc::clone(&hwnd_raw);
        let thread_privacy = Arc::clone(&privacy_enabled);
        let thread_autostart = Arc::clone(&autostart_enabled);

        let thread = thread::Builder::new()
            .name("slate-tray".to_string())
            .spawn(move || {
                tray_thread_main(tx, tooltip, thread_privacy, thread_autostart, ready_tx);
            })
            .expect("failed to spawn slate-tray thread");

        if let Ok(raw) = ready_rx.recv() {
            thread_hwnd.store(raw, Ordering::Release);
        }

        Self {
            hwnd_raw,
            privacy_enabled,
            autostart_enabled,
            events_rx,
            thread: Some(thread),
        }
    }

    /// Updates the checkmark state for the `Privacy Mode` tray menu item.
    pub fn set_privacy_mode(&self, enabled: bool) {
        self.privacy_enabled.store(enabled, Ordering::Release);
    }

    /// Updates the checkmark state for the `Start with Windows` tray menu item.
    pub fn set_autostart_enabled(&self, enabled: bool) {
        self.autostart_enabled.store(enabled, Ordering::Release);
    }

    pub fn events(&self) -> &Receiver<TrayEvent> {
        &self.events_rx
    }
}

impl Drop for SystemTray {
    fn drop(&mut self) {
        let raw = self.hwnd_raw.swap(0, Ordering::AcqRel);
        if raw != 0 {
            let hwnd = HWND(raw as *mut std::ffi::c_void);
            // SAFETY: posting `WM_CLOSE` to our hidden message-only tray window cleanly
            // deletes the icon and exits its `GetMessageW` loop.
            unsafe {
                let _ = PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0));
            }
        }
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

fn tray_thread_main(
    tx: Sender<TrayEvent>,
    tooltip: String,
    privacy_enabled: Arc<AtomicBool>,
    autostart_enabled: Arc<AtomicBool>,
    ready_tx: Sender<isize>,
) {
    // SAFETY: retrieving current module handle.
    let Ok(hmodule) = (unsafe { GetModuleHandleW(None) }) else {
        let _ = ready_tx.send(0);
        return;
    };
    let hinstance = HINSTANCE(hmodule.0);

    // SAFETY: register `TaskbarCreated` once so the icon survives Explorer restarts,
    // and `SlateHUD.OpenSettings` so a second GUI launch wakes Settings.
    let taskbar_msg = unsafe { RegisterWindowMessageW(w!("TaskbarCreated")) };
    TASKBAR_CREATED_MSG.store(taskbar_msg, Ordering::Relaxed);
    OPEN_SETTINGS_MSG.store(register_open_settings_message(), Ordering::Relaxed);

    let class_name = HSTRING::from(TRAY_WINDOW_CLASS);
    let wc = WNDCLASSW {
        lpfnWndProc: Some(tray_wnd_proc),
        hInstance: hinstance,
        lpszClassName: PCWSTR(class_name.as_ptr()),
        ..Default::default()
    };
    // SAFETY: `wc` uses an owned UTF-16 class name alive for the thread and a valid wndproc.
    let registered = unsafe { RegisterClassW(&wc) } != 0;

    // SAFETY: creating an unshown top-level tool window so it receives `TaskbarCreated`
    // broadcasts, `SlateHUD.OpenSettings`, and works cleanly with `SetForegroundWindow`.
    let hwnd = match unsafe {
        CreateWindowExW(
            WS_EX_TOOLWINDOW,
            PCWSTR(class_name.as_ptr()),
            w!("SlateHUD Tray"),
            Default::default(),
            0,
            0,
            0,
            0,
            None,
            None,
            Some(hinstance),
            None,
        )
    } {
        Ok(h) if !h.0.is_null() => h,
        _ => {
            if registered {
                unsafe {
                    let _ = UnregisterClassW(PCWSTR(class_name.as_ptr()), Some(hinstance));
                }
            }
            let _ = ready_tx.send(0);
            return;
        }
    };

    let _window_guard = OwnedTrayWindow {
        hwnd,
        hinstance,
        class_name,
        registered_class: registered,
    };

    let ctx = Box::new(TrayContext {
        tx,
        tooltip,
        privacy_enabled,
        autostart_enabled,
        icon_guard: RefCell::new(NotifyIconGuard {
            hwnd,
            added: false,
            _owned_icon: None,
        }),
    });
    ctx.icon_guard.borrow_mut().add(&ctx.tooltip);

    // SAFETY: storing leaked context pointer for the lifetime of this thread's message loop;
    // reclaimed via `Box::from_raw` after the loop exits (never double-freed).
    let ctx_ptr = Box::into_raw(ctx);
    unsafe {
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, ctx_ptr as isize);
    }

    let _ = ready_tx.send(hwnd.0 as isize);

    let mut msg = MSG::default();
    // SAFETY: standard Win32 message loop for the tray thread.
    loop {
        let ret = unsafe { GetMessageW(&mut msg, None, 0, 0) };
        if ret.0 <= 0 {
            break;
        }
        unsafe {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }

    // SAFETY: clear pointer before dropping `_window_guard` and reclaiming `Box`.
    unsafe {
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
        drop(Box::from_raw(ctx_ptr));
    }
}

fn show_tray_menu(
    hwnd: HWND,
    tx: &Sender<TrayEvent>,
    privacy_enabled: &Arc<AtomicBool>,
    autostart_enabled: &Arc<AtomicBool>,
) {
    // SAFETY: creating popup menu owned by `OwnedMenu`.
    let Ok(hmenu) = (unsafe { CreatePopupMenu() }) else {
        return;
    };
    let menu = OwnedMenu(hmenu);
    let privacy_flags = MF_STRING
        | if privacy_enabled.load(Ordering::Acquire) {
            MF_CHECKED
        } else {
            MF_UNCHECKED
        };
    let autostart_flags = MF_STRING
        | if autostart_enabled.load(Ordering::Acquire) {
            MF_CHECKED
        } else {
            MF_UNCHECKED
        };

    // SAFETY: appending streamlined menu items with static UTF-16 labels.
    unsafe {
        let _ = AppendMenuW(menu.0, MF_STRING, CMD_OPEN_SETTINGS, w!("Open Settings"));
        let _ = SetMenuDefaultItem(menu.0, CMD_OPEN_SETTINGS as u32, 0);
        let _ = AppendMenuW(menu.0, MF_STRING, CMD_RELOAD_LAYOUT, w!("Reload Layout"));
        let _ = AppendMenuW(menu.0, privacy_flags, CMD_TOGGLE_PRIVACY, w!("Privacy Mode"));
        let _ = AppendMenuW(menu.0, MF_SEPARATOR, 0, PCWSTR::null());
        let _ = AppendMenuW(
            menu.0,
            autostart_flags,
            CMD_TOGGLE_AUTOSTART,
            w!("Start with Windows"),
        );
        let _ = AppendMenuW(menu.0, MF_STRING, CMD_QUIT, w!("Quit"));
    }

    let mut pt = POINT::default();
    // SAFETY: retrieving current cursor position and showing the menu with required foreground call.
    let cmd = unsafe {
        let _ = GetCursorPos(&mut pt);
        let _ = SetForegroundWindow(hwnd);
        let cmd = TrackPopupMenu(
            menu.0,
            TPM_RETURNCMD | TPM_NONOTIFY | TPM_RIGHTBUTTON | TPM_LEFTALIGN | TPM_BOTTOMALIGN,
            pt.x,
            pt.y,
            Some(0),
            hwnd,
            None,
        );
        // Per Microsoft KB Q135788, post WM_NULL so the popup menu dismisses cleanly.
        let _ = PostMessageW(Some(hwnd), WM_NULL, WPARAM(0), LPARAM(0));
        cmd
    };

    match cmd.0 as usize {
        CMD_OPEN_SETTINGS => {
            let _ = tx.try_send(TrayEvent::OpenSettings);
        }
        CMD_RELOAD_LAYOUT => {
            let _ = tx.try_send(TrayEvent::ReloadLayout);
        }
        CMD_TOGGLE_PRIVACY => {
            let _ = tx.try_send(TrayEvent::TogglePrivacyMode);
        }
        CMD_TOGGLE_AUTOSTART => {
            let _ = tx.try_send(TrayEvent::ToggleAutostart);
        }
        CMD_QUIT => {
            let _ = tx.try_send(TrayEvent::Quit);
        }
        _ => {}
    }
}

unsafe extern "system" fn tray_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    // SAFETY: `GWLP_USERDATA` points to `TrayContext` while the message loop is live.
    // Never form `&mut *ctx_ptr` here because Win32 callbacks (e.g. `TrackPopupMenu` or
    // `DestroyWindow`) can re-enter `tray_wnd_proc` synchronously on the same thread.
    let ctx_ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *const TrayContext;

    if msg == WM_TRAY_CALLBACK && !ctx_ptr.is_null() {
        let event = lparam.0 as u32;
        if event == WM_LBUTTONUP || event == WM_LBUTTONDBLCLK {
            let ctx = unsafe { &*ctx_ptr };
            let _ = ctx.tx.try_send(TrayEvent::OpenSettings);
        } else if event == WM_RBUTTONUP || event == WM_CONTEXTMENU {
            // Clone handles and drop `&TrayContext` before entering `TrackPopupMenu`'s nested loop.
            let (tx, privacy_enabled, autostart_enabled) = {
                let ctx = unsafe { &*ctx_ptr };
                (
                    ctx.tx.clone(),
                    Arc::clone(&ctx.privacy_enabled),
                    Arc::clone(&ctx.autostart_enabled),
                )
            };
            show_tray_menu(hwnd, &tx, &privacy_enabled, &autostart_enabled);
        }
        return LRESULT(0);
    }

    let open_settings_msg = OPEN_SETTINGS_MSG.load(Ordering::Relaxed);
    if open_settings_msg != 0 && msg == open_settings_msg && !ctx_ptr.is_null() {
        let ctx = unsafe { &*ctx_ptr };
        let _ = ctx.tx.try_send(TrayEvent::OpenSettings);
        return LRESULT(0);
    }

    let taskbar_created = TASKBAR_CREATED_MSG.load(Ordering::Relaxed);
    if taskbar_created != 0 && msg == taskbar_created && !ctx_ptr.is_null() {
        let ctx = unsafe { &*ctx_ptr };
        if let Ok(mut guard) = ctx.icon_guard.try_borrow_mut() {
            guard.add(&ctx.tooltip);
        }
        return LRESULT(0);
    }

    match msg {
        WM_DISPLAYCHANGE => {
            if !ctx_ptr.is_null() {
                let ctx = unsafe { &*ctx_ptr };
                let _ = ctx.tx.try_send(TrayEvent::DisplayTopologyChanged);
            }
            unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
        }
        WM_SETTINGCHANGE => {
            if wparam.0 == SPI_SETWORKAREA.0 as usize && !ctx_ptr.is_null() {
                let ctx = unsafe { &*ctx_ptr };
                let _ = ctx.tx.try_send(TrayEvent::DisplayTopologyChanged);
            }
            unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
        }
        WM_CLOSE => {
            if !ctx_ptr.is_null() {
                // SAFETY: remove tray icon before destroying its owner HWND; drop borrow first.
                let ctx = unsafe { &*ctx_ptr };
                if let Ok(mut guard) = ctx.icon_guard.try_borrow_mut() {
                    guard.delete();
                }
            }
            unsafe {
                let _ = DestroyWindow(hwnd);
            }
            LRESULT(0)
        }
        WM_DESTROY => {
            unsafe { PostQuitMessage(0) };
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

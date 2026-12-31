//! RAII native Win32 system tray icon with embedded `IDI_APP_ICON`, left-click/double-click
//! opening Settings, `SlateHUD.OpenSettings` / `SlateHUD.Quit` IPC listeners, global `RegisterHotKey`
//! / `WM_HOTKEY` dispatch on the tray HWND thread, and streamlined right-click menu
//! (`Open Settings`, `Profiles`, `Hide/Show HUD`, `Reload Layout`, `Privacy Mode`, `Start with Windows`, `Quit`).

use std::cell::RefCell;
use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};

use crossbeam_channel::{Receiver, Sender, bounded};
use slate_core::{HotkeyAction, HotkeyRegState, HotkeySpec, MAX_PROFILES};
use windows::Win32::Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::GetCurrentProcessId;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    HOT_KEY_MODIFIERS, MOD_NOREPEAT, RegisterHotKey, UnregisterHotKey,
};
use windows::Win32::UI::Shell::{
    NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NOTIFYICONDATAW, Shell_NotifyIconW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AllowSetForegroundWindow, AppendMenuW, CreatePopupMenu, CreateWindowExW, DefWindowProcW,
    DestroyMenu, DestroyWindow, DispatchMessageW, GWLP_USERDATA, GetCursorPos, GetMessageW,
    GetSystemMetrics, GetWindowLongPtrW, HMENU, IDI_APPLICATION, LoadIconW, MF_CHECKED,
    MF_POPUP, MF_SEPARATOR, MF_STRING, MF_UNCHECKED, MSG, PostMessageW, PostQuitMessage,
    RegisterClassW, RegisterWindowMessageW, SM_CXSMICON, SM_CYSMICON, SPI_SETWORKAREA,
    SetForegroundWindow, SetMenuDefaultItem, SetWindowLongPtrW, TPM_BOTTOMALIGN, TPM_LEFTALIGN,
    TPM_NONOTIFY, TPM_RETURNCMD, TPM_RIGHTBUTTON, TrackPopupMenu, TranslateMessage,
    UnregisterClassW, WM_APP, WM_CLOSE, WM_CONTEXTMENU, WM_DESTROY, WM_DISPLAYCHANGE, WM_HOTKEY,
    WM_LBUTTONDBLCLK, WM_LBUTTONUP, WM_NULL, WM_RBUTTONUP, WM_SETTINGCHANGE, WNDCLASSW,
    WS_EX_TOOLWINDOW,
};
use windows::core::{HSTRING, PCWSTR, w};

use crate::icons::{OwnedHIcon, load_embedded_icon};
use crate::instance::{
    TRAY_WINDOW_CLASS, register_open_settings_message, register_quit_message,
};

const WM_TRAY_CALLBACK: u32 = WM_APP + 42;
const WM_APP_SYNC_HOTKEYS: u32 = WM_APP + 43;
const WM_APP_SHUTDOWN_TRAY: u32 = WM_APP + 44;
const CMD_OPEN_SETTINGS: usize = 1001;
const CMD_RELOAD_LAYOUT: usize = 1002;
const CMD_TOGGLE_AUTOSTART: usize = 1003;
const CMD_QUIT: usize = 1004;
const CMD_TOGGLE_PRIVACY: usize = 1005;
const CMD_TOGGLE_HUD: usize = 1006;
const CMD_PROFILE_BASE: usize = 2000;
const TRAY_ICON_ID: u32 = 1;

static TASKBAR_CREATED_MSG: AtomicU32 = AtomicU32::new(0);
static OPEN_SETTINGS_MSG: AtomicU32 = AtomicU32::new(0);
static QUIT_MSG: AtomicU32 = AtomicU32::new(0);

type HotkeyBindingEntry = (HotkeyAction, Result<Option<HotkeySpec>, String>);

#[derive(Default)]
struct HotkeySyncPayload {
    bindings: Vec<HotkeyBindingEntry>,
    suspended: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TrayEvent {
    OpenSettings,
    SelectProfile(String),
    ToggleHudVisibility,
    ReloadLayout,
    TogglePrivacyMode,
    ToggleAutostart,
    DisplayTopologyChanged,
    Hotkey(HotkeyAction),
    HotkeysSynced(Vec<(HotkeyAction, HotkeyRegState)>),
    Quit,
    ExternalQuit,
}

struct OwnedMenu(HMENU);

impl OwnedMenu {
    fn disarm(&mut self) {
        self.0 = HMENU::default();
    }
}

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
    hud_hidden: Arc<AtomicBool>,
    privacy_enabled: Arc<AtomicBool>,
    autostart_enabled: Arc<AtomicBool>,
    profiles: Arc<Mutex<Vec<(String, bool)>>>,
    hotkey_payload: Arc<Mutex<HotkeySyncPayload>>,
    registered_hotkey_ids: RefCell<Vec<i32>>,
    icon_guard: RefCell<NotifyIconGuard>,
}

/// System tray handle running a dedicated message-only Win32 thread.
pub struct SystemTray {
    hwnd_raw: Arc<AtomicIsize>,
    hud_hidden: Arc<AtomicBool>,
    privacy_enabled: Arc<AtomicBool>,
    autostart_enabled: Arc<AtomicBool>,
    profiles: Arc<Mutex<Vec<(String, bool)>>>,
    hotkey_payload: Arc<Mutex<HotkeySyncPayload>>,
    events_rx: Receiver<TrayEvent>,
    thread: Mutex<Option<JoinHandle<()>>>,
}

impl SystemTray {
    pub fn start(tooltip: impl Into<String>) -> Self {
        let tooltip = tooltip.into();
        let (tx, events_rx) = bounded::<TrayEvent>(32);
        let (ready_tx, ready_rx) = bounded::<isize>(1);
        let hwnd_raw = Arc::new(AtomicIsize::new(0));
        let hud_hidden = Arc::new(AtomicBool::new(false));
        let privacy_enabled = Arc::new(AtomicBool::new(false));
        let autostart_enabled = Arc::new(AtomicBool::new(false));
        let profiles = Arc::new(Mutex::new(Vec::new()));
        let hotkey_payload = Arc::new(Mutex::new(HotkeySyncPayload::default()));
        let thread_hwnd = Arc::clone(&hwnd_raw);
        let thread_hud_hidden = Arc::clone(&hud_hidden);
        let thread_privacy = Arc::clone(&privacy_enabled);
        let thread_autostart = Arc::clone(&autostart_enabled);
        let thread_profiles = Arc::clone(&profiles);
        let thread_hotkeys = Arc::clone(&hotkey_payload);

        let thread = thread::Builder::new()
            .name("slate-tray".to_string())
            .spawn(move || {
                tray_thread_main(
                    tx,
                    tooltip,
                    thread_hud_hidden,
                    thread_privacy,
                    thread_autostart,
                    thread_profiles,
                    thread_hotkeys,
                    ready_tx,
                );
            })
            .expect("failed to spawn slate-tray thread");

        if let Ok(raw) = ready_rx.recv() {
            thread_hwnd.store(raw, Ordering::Release);
        }

        Self {
            hwnd_raw,
            hud_hidden,
            privacy_enabled,
            autostart_enabled,
            profiles,
            hotkey_payload,
            events_rx,
            thread: Mutex::new(Some(thread)),
        }
    }

    /// Replaces the dynamic `Profiles` submenu entries `(name, is_active)`.
    pub fn set_profiles(&self, profiles: Vec<(String, bool)>) {
        let mut guard = self.profiles.lock().unwrap_or_else(|e| e.into_inner());
        *guard = profiles.into_iter().take(MAX_PROFILES).collect();
    }

    /// Updates the `"Hide HUD"` / `"Show HUD"` label for the tray menu item.
    pub fn set_hud_hidden(&self, hidden: bool) {
        self.hud_hidden.store(hidden, Ordering::Release);
    }

    /// Updates the checkmark state for the `Privacy Mode` tray menu item.
    pub fn set_privacy_mode(&self, enabled: bool) {
        self.privacy_enabled.store(enabled, Ordering::Release);
    }

    /// Updates the checkmark state for the `Start with Windows` tray menu item.
    pub fn set_autostart_enabled(&self, enabled: bool) {
        self.autostart_enabled.store(enabled, Ordering::Release);
    }

    /// Replaces desired global hotkey bindings and requests registration sync on the tray HWND thread.
    pub fn set_hotkeys(&self, bindings: Vec<(HotkeyAction, Result<Option<HotkeySpec>, String>)>) {
        {
            let mut guard = self
                .hotkey_payload
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            guard.bindings = bindings;
        }
        self.post_sync_hotkeys();
    }

    /// Temporarily suspends or resumes global hotkey registration (used while recording chords in Settings).
    pub fn set_hotkeys_suspended(&self, suspended: bool) {
        {
            let mut guard = self
                .hotkey_payload
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if guard.suspended == suspended {
                return;
            }
            guard.suspended = suspended;
        }
        self.post_sync_hotkeys();
    }

    fn post_sync_hotkeys(&self) {
        let raw = self.hwnd_raw.load(Ordering::Acquire);
        if raw != 0 {
            let hwnd = HWND(raw as *mut std::ffi::c_void);
            // SAFETY: posting our custom `WM_APP_SYNC_HOTKEYS` message to the live tray HWND
            // so `RegisterHotKey` / `UnregisterHotKey` always execute on the tray thread.
            unsafe {
                let _ = PostMessageW(Some(hwnd), WM_APP_SYNC_HOTKEYS, WPARAM(0), LPARAM(0));
            }
        }
    }

    pub fn events(&self) -> &Receiver<TrayEvent> {
        &self.events_rx
    }

    /// Idempotently shuts down the tray HWND, unregisters global hotkeys, deletes the
    /// notification icon, and joins the tray thread synchronously so callers (e.g.
    /// `cx.on_app_quit`) do not rely on `Rc<SystemTray>` drop timing.
    pub fn shutdown(&self) {
        let raw = self.hwnd_raw.swap(0, Ordering::AcqRel);
        if raw != 0 {
            let hwnd = HWND(raw as *mut std::ffi::c_void);
            // SAFETY: posting our internal `WM_APP_SHUTDOWN_TRAY` message cleanly unregisters
            // hotkeys, deletes the tray icon, destroys the owner HWND, and exits `GetMessageW`.
            unsafe {
                let _ = PostMessageW(Some(hwnd), WM_APP_SHUTDOWN_TRAY, WPARAM(0), LPARAM(0));
            }
        }
        let handle = self
            .thread
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        if let Some(handle) = handle {
            let _ = handle.join();
        }
    }
}

impl Drop for SystemTray {
    fn drop(&mut self) {
        self.shutdown();
    }
}

#[allow(clippy::too_many_arguments)]
fn tray_thread_main(
    tx: Sender<TrayEvent>,
    tooltip: String,
    hud_hidden: Arc<AtomicBool>,
    privacy_enabled: Arc<AtomicBool>,
    autostart_enabled: Arc<AtomicBool>,
    profiles: Arc<Mutex<Vec<(String, bool)>>>,
    hotkey_payload: Arc<Mutex<HotkeySyncPayload>>,
    ready_tx: Sender<isize>,
) {
    // SAFETY: retrieving current module handle.
    let Ok(hmodule) = (unsafe { GetModuleHandleW(None) }) else {
        let _ = ready_tx.send(0);
        return;
    };
    let hinstance = HINSTANCE(hmodule.0);

    // SAFETY: register `TaskbarCreated` once so the icon survives Explorer restarts,
    // `SlateHUD.OpenSettings` so a second GUI launch wakes Settings, and `SlateHUD.Quit`
    // so `--quit` or the installer can request a graceful shutdown.
    let taskbar_msg = unsafe { RegisterWindowMessageW(w!("TaskbarCreated")) };
    TASKBAR_CREATED_MSG.store(taskbar_msg, Ordering::Relaxed);
    OPEN_SETTINGS_MSG.store(register_open_settings_message(), Ordering::Relaxed);
    QUIT_MSG.store(register_quit_message(), Ordering::Relaxed);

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
        hud_hidden,
        privacy_enabled,
        autostart_enabled,
        profiles,
        hotkey_payload,
        registered_hotkey_ids: RefCell::new(Vec::new()),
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

    // Perform initial hotkey sync on the tray thread after HWND creation.
    // SAFETY: `ctx_ptr` was just allocated and remains valid until after the message loop exits.
    sync_registered_hotkeys(hwnd, unsafe { &*ctx_ptr });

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

fn unregister_all_hotkeys(hwnd: HWND, registered_ids: &RefCell<Vec<i32>>) {
    // Take ownership of the registered ID list and drop the RefCell borrow before Win32 calls.
    let ids = match registered_ids.try_borrow_mut() {
        Ok(mut guard) => std::mem::take(&mut *guard),
        Err(_) => return,
    };
    for id in ids {
        // SAFETY: `id` was registered on this tray `hwnd` on the same thread.
        let _ = unsafe { UnregisterHotKey(Some(hwnd), id) };
    }
}

fn sync_registered_hotkeys(hwnd: HWND, ctx: &TrayContext) {
    unregister_all_hotkeys(hwnd, &ctx.registered_hotkey_ids);

    // Clone payload and release mutex before calling Win32 APIs.
    let (bindings, suspended) = {
        let guard = ctx
            .hotkey_payload
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        (guard.bindings.clone(), guard.suspended)
    };
    if suspended || bindings.is_empty() {
        return;
    }

    let mut newly_registered = Vec::with_capacity(bindings.len());
    let mut report = Vec::with_capacity(bindings.len());

    for (action, parsed) in bindings {
        match parsed {
            Ok(None) => {
                report.push((action, HotkeyRegState::Unset));
            }
            Err(reason) => {
                report.push((action, HotkeyRegState::Invalid(reason)));
            }
            Ok(Some(spec)) => {
                let id = action.id();
                let mods = HOT_KEY_MODIFIERS(spec.modifiers | MOD_NOREPEAT.0);
                // SAFETY: registering a global hotkey on our own tray HWND from its owning thread.
                let res = unsafe { RegisterHotKey(Some(hwnd), id, mods, spec.vk) };
                if res.is_ok() {
                    newly_registered.push(id);
                    report.push((action, HotkeyRegState::Active));
                } else {
                    report.push((action, HotkeyRegState::Conflict));
                }
            }
        }
    }

    if let Ok(mut guard) = ctx.registered_hotkey_ids.try_borrow_mut() {
        *guard = newly_registered;
    }
    let _ = ctx.tx.try_send(TrayEvent::HotkeysSynced(report));
}

fn show_tray_menu(
    hwnd: HWND,
    tx: &Sender<TrayEvent>,
    hud_hidden: &Arc<AtomicBool>,
    privacy_enabled: &Arc<AtomicBool>,
    autostart_enabled: &Arc<AtomicBool>,
    profiles: &Arc<Mutex<Vec<(String, bool)>>>,
) {
    // Snapshot profiles while holding the lock briefly, then release before creating menus.
    let profile_items: Vec<(String, bool)> = profiles
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .take(MAX_PROFILES)
        .cloned()
        .collect();

    // SAFETY: creating popup menu owned by `OwnedMenu`.
    let Ok(hmenu) = (unsafe { CreatePopupMenu() }) else {
        return;
    };
    let menu = OwnedMenu(hmenu);
    let hud_label = if hud_hidden.load(Ordering::Acquire) {
        w!("Show HUD")
    } else {
        w!("Hide HUD")
    };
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

    // SAFETY: appending streamlined menu items with static UTF-16 labels and optional dynamic Profiles submenu.
    unsafe {
        let _ = AppendMenuW(menu.0, MF_STRING, CMD_OPEN_SETTINGS, w!("Open Settings"));
        let _ = SetMenuDefaultItem(menu.0, CMD_OPEN_SETTINGS as u32, 0);
        if !profile_items.is_empty()
            && let Ok(sub_hmenu) = CreatePopupMenu()
        {
            let mut sub_menu = OwnedMenu(sub_hmenu);
            for (idx, (name, active)) in profile_items.iter().enumerate() {
                let flags = MF_STRING | if *active { MF_CHECKED } else { MF_UNCHECKED };
                let label = HSTRING::from(name.replace('&', "&&"));
                let _ = AppendMenuW(
                    sub_menu.0,
                    flags,
                    CMD_PROFILE_BASE + idx,
                    PCWSTR(label.as_ptr()),
                );
            }
            if AppendMenuW(
                menu.0,
                MF_POPUP | MF_STRING,
                sub_menu.0.0 as usize,
                w!("Profiles"),
            )
            .is_ok()
            {
                // Ownership transfers to `menu` once `AppendMenuW(MF_POPUP)` succeeds.
                sub_menu.disarm();
            }
        }
        let _ = AppendMenuW(menu.0, MF_STRING, CMD_TOGGLE_HUD, hud_label);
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
        id if (CMD_PROFILE_BASE..CMD_PROFILE_BASE + profile_items.len()).contains(&id) => {
            let name = profile_items[id - CMD_PROFILE_BASE].0.clone();
            let _ = tx.try_send(TrayEvent::SelectProfile(name));
        }
        CMD_TOGGLE_HUD => {
            let _ = tx.try_send(TrayEvent::ToggleHudVisibility);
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
            let (tx, hud_hidden, privacy_enabled, autostart_enabled, profiles) = {
                let ctx = unsafe { &*ctx_ptr };
                (
                    ctx.tx.clone(),
                    Arc::clone(&ctx.hud_hidden),
                    Arc::clone(&ctx.privacy_enabled),
                    Arc::clone(&ctx.autostart_enabled),
                    Arc::clone(&ctx.profiles),
                )
            };
            show_tray_menu(
                hwnd,
                &tx,
                &hud_hidden,
                &privacy_enabled,
                &autostart_enabled,
                &profiles,
            );
        }
        return LRESULT(0);
    }

    if msg == WM_APP_SYNC_HOTKEYS && !ctx_ptr.is_null() {
        let ctx = unsafe { &*ctx_ptr };
        sync_registered_hotkeys(hwnd, ctx);
        return LRESULT(0);
    }

    let open_settings_msg = OPEN_SETTINGS_MSG.load(Ordering::Relaxed);
    if open_settings_msg != 0 && msg == open_settings_msg && !ctx_ptr.is_null() {
        let ctx = unsafe { &*ctx_ptr };
        let _ = ctx.tx.try_send(TrayEvent::OpenSettings);
        return LRESULT(0);
    }

    let quit_msg = QUIT_MSG.load(Ordering::Relaxed);
    if quit_msg != 0 && msg == quit_msg && !ctx_ptr.is_null() {
        let ctx = unsafe { &*ctx_ptr };
        let _ = ctx.tx.try_send(TrayEvent::ExternalQuit);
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
        WM_HOTKEY => {
            if !ctx_ptr.is_null()
                && let Ok(id) = i32::try_from(wparam.0)
                && let Some(action) = HotkeyAction::from_id(id)
            {
                // SAFETY: grant our own process foreground-activation permission during the
                // Win32 `WM_HOTKEY` event so the GPUI UI thread's `bring_window_to_foreground`
                // succeeds reliably even when another application currently owns focus.
                unsafe {
                    let _ = AllowSetForegroundWindow(GetCurrentProcessId());
                }
                let ctx = unsafe { &*ctx_ptr };
                let _ = ctx.tx.try_send(TrayEvent::Hotkey(action));
            }
            LRESULT(0)
        }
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
                // External close requests (e.g. Restart Manager / taskkill) must shut down the
                // GPUI app cleanly rather than destroying the tray HWND and stranding the shell.
                let ctx = unsafe { &*ctx_ptr };
                let _ = ctx.tx.try_send(TrayEvent::ExternalQuit);
            }
            LRESULT(0)
        }
        WM_APP_SHUTDOWN_TRAY => {
            if !ctx_ptr.is_null() {
                // SAFETY: unregister hotkeys and remove tray icon before destroying owner HWND.
                let ctx = unsafe { &*ctx_ptr };
                unregister_all_hotkeys(hwnd, &ctx.registered_hotkey_ids);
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
            if !ctx_ptr.is_null() {
                let ctx = unsafe { &*ctx_ptr };
                unregister_all_hotkeys(hwnd, &ctx.registered_hotkey_ids);
            }
            unsafe { PostQuitMessage(0) };
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

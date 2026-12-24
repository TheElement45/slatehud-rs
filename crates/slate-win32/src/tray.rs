//! Minimal RAII native Win32 system tray icon with `Reload Layout` and `Quit`.

use std::sync::atomic::{AtomicU32, Ordering};
use std::thread::{self, JoinHandle};

use crossbeam_channel::{Receiver, Sender, bounded};
use windows::Win32::Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Shell::{
    NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NOTIFYICONDATAW, Shell_NotifyIconW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyMenu, DestroyWindow,
    DispatchMessageW, GWLP_USERDATA, GetCursorPos, GetMessageW, GetWindowLongPtrW, HMENU,
    IDI_APPLICATION, LoadIconW, MF_SEPARATOR, MF_STRING, MSG, PostMessageW, PostQuitMessage,
    RegisterClassW, RegisterWindowMessageW, SetForegroundWindow, SetWindowLongPtrW,
    TPM_BOTTOMALIGN, TPM_LEFTALIGN, TPM_NONOTIFY, TPM_RETURNCMD, TPM_RIGHTBUTTON, TrackPopupMenu,
    TranslateMessage, UnregisterClassW, WM_APP, WM_CLOSE, WM_CONTEXTMENU, WM_DESTROY,
    WM_LBUTTONUP, WM_NULL, WM_RBUTTONUP, WNDCLASSW, WS_EX_TOOLWINDOW,
};
use windows::core::{PCWSTR, w};

const WM_TRAY_CALLBACK: u32 = WM_APP + 42;
const CMD_RELOAD_LAYOUT: usize = 1001;
const CMD_QUIT: usize = 1002;
const TRAY_ICON_ID: u32 = 1;

static TASKBAR_CREATED_MSG: AtomicU32 = AtomicU32::new(0);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayEvent {
    ReloadLayout,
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
            let _ = unsafe { UnregisterClassW(w!("SlateHudTrayMessageWindow"), Some(self.hinstance)) };
        }
    }
}

struct NotifyIconGuard {
    hwnd: HWND,
    added: bool,
}

impl NotifyIconGuard {
    fn add(&mut self, tooltip: &str) {
        // Shared system icon does not need DestroyIcon.
        // SAFETY: loading built-in shared application icon.
        let icon = unsafe { LoadIconW(None, IDI_APPLICATION) }.unwrap_or_default();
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
    icon_guard: NotifyIconGuard,
}

/// System tray handle running a dedicated message-only Win32 thread.
pub struct SystemTray {
    hwnd_raw: std::sync::Arc<std::sync::atomic::AtomicIsize>,
    events_rx: Receiver<TrayEvent>,
    thread: Option<JoinHandle<()>>,
}

impl SystemTray {
    pub fn start(tooltip: impl Into<String>) -> Self {
        let tooltip = tooltip.into();
        let (tx, events_rx) = bounded::<TrayEvent>(16);
        let (ready_tx, ready_rx) = bounded::<isize>(1);
        let hwnd_raw = std::sync::Arc::new(std::sync::atomic::AtomicIsize::new(0));
        let thread_hwnd = std::sync::Arc::clone(&hwnd_raw);

        let thread = thread::Builder::new()
            .name("slate-tray".to_string())
            .spawn(move || {
                tray_thread_main(tx, tooltip, ready_tx);
            })
            .expect("failed to spawn slate-tray thread");

        if let Ok(raw) = ready_rx.recv() {
            thread_hwnd.store(raw, Ordering::Release);
        }

        Self {
            hwnd_raw,
            events_rx,
            thread: Some(thread),
        }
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

fn tray_thread_main(tx: Sender<TrayEvent>, tooltip: String, ready_tx: Sender<isize>) {
    // SAFETY: retrieving current module handle.
    let Ok(hmodule) = (unsafe { GetModuleHandleW(None) }) else {
        let _ = ready_tx.send(0);
        return;
    };
    let hinstance = HINSTANCE(hmodule.0);

    // SAFETY: register `TaskbarCreated` once so the icon survives Explorer restarts.
    let taskbar_msg = unsafe { RegisterWindowMessageW(w!("TaskbarCreated")) };
    TASKBAR_CREATED_MSG.store(taskbar_msg, Ordering::Relaxed);

    let class_name = w!("SlateHudTrayMessageWindow");
    let wc = WNDCLASSW {
        lpfnWndProc: Some(tray_wnd_proc),
        hInstance: hinstance,
        lpszClassName: class_name,
        ..Default::default()
    };
    // SAFETY: `wc` uses a static UTF-16 class name and valid window proc.
    let registered = unsafe { RegisterClassW(&wc) } != 0;

    // SAFETY: creating an unshown top-level tool window so it receives `TaskbarCreated`
    // broadcasts and works cleanly with `SetForegroundWindow` for `TrackPopupMenu`.
    let hwnd = match unsafe {
        CreateWindowExW(
            WS_EX_TOOLWINDOW,
            class_name,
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
                    let _ = UnregisterClassW(class_name, Some(hinstance));
                }
            }
            let _ = ready_tx.send(0);
            return;
        }
    };

    let _window_guard = OwnedTrayWindow {
        hwnd,
        hinstance,
        registered_class: registered,
    };

    let mut ctx = Box::new(TrayContext {
        tx,
        tooltip,
        icon_guard: NotifyIconGuard { hwnd, added: false },
    });
    ctx.icon_guard.add(&ctx.tooltip);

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

fn show_tray_menu(hwnd: HWND, tx: &Sender<TrayEvent>) {
    // SAFETY: creating popup menu owned by `OwnedMenu`.
    let Ok(hmenu) = (unsafe { CreatePopupMenu() }) else {
        return;
    };
    let menu = OwnedMenu(hmenu);

    // SAFETY: appending menu items with static UTF-16 labels.
    unsafe {
        let _ = AppendMenuW(menu.0, MF_STRING, CMD_RELOAD_LAYOUT, w!("Reload Layout"));
        let _ = AppendMenuW(menu.0, MF_SEPARATOR, 0, PCWSTR::null());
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
        CMD_RELOAD_LAYOUT => {
            let _ = tx.try_send(TrayEvent::ReloadLayout);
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
    let ctx_ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *mut TrayContext;

    if msg == WM_TRAY_CALLBACK {
        let event = lparam.0 as u32;
        if (event == WM_RBUTTONUP || event == WM_CONTEXTMENU || event == WM_LBUTTONUP)
            && !ctx_ptr.is_null()
        {
            let ctx = unsafe { &*ctx_ptr };
            show_tray_menu(hwnd, &ctx.tx);
        }
        return LRESULT(0);
    }

    let taskbar_created = TASKBAR_CREATED_MSG.load(Ordering::Relaxed);
    if taskbar_created != 0 && msg == taskbar_created && !ctx_ptr.is_null() {
        let ctx = unsafe { &mut *ctx_ptr };
        ctx.icon_guard.add(&ctx.tooltip);
        return LRESULT(0);
    }

    match msg {
        WM_CLOSE => {
            if !ctx_ptr.is_null() {
                // SAFETY: remove tray icon before destroying its owner HWND.
                let ctx = unsafe { &mut *ctx_ptr };
                ctx.icon_guard.delete();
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

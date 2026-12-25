//! Live Windows accent color watcher (`RegNotifyChangeKeyValue` + 30 s fallback).
//!
//! Reads:
//! 1. `HKCU\Software\Microsoft\Windows\CurrentVersion\Explorer\Accent\AccentColorMenu` (`0xAABBGGRR`)
//! 2. `HKCU\Software\Microsoft\Windows\DWM\AccentColor` (`0xAABBGGRR`)
//! 3. `HKCU\Software\Microsoft\Windows\DWM\ColorizationColor` (`0xAARRGGBB`)
//!
//! Every `HKEY`, event `HANDLE`, and background thread handle is owned by an RAII `Drop` guard.

use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};

use crossbeam_channel::{Receiver, Sender, bounded};
use windows::Win32::Foundation::{HANDLE, WAIT_EVENT, WAIT_OBJECT_0, WAIT_TIMEOUT, WIN32_ERROR};
use windows::Win32::System::Registry::{
    HKEY, HKEY_CURRENT_USER, KEY_NOTIFY, KEY_READ, REG_NOTIFY_CHANGE_LAST_SET, REG_VALUE_TYPE,
    RegCloseKey, RegNotifyChangeKeyValue, RegOpenKeyExW, RegQueryValueExW,
};
use windows::Win32::System::Threading::{CreateEventW, SetEvent, WaitForMultipleObjects};
use windows::core::{PCWSTR, w};

use crate::OwnedHandle;

const ACCENT_SUBKEY: PCWSTR = w!(r"Software\Microsoft\Windows\CurrentVersion\Explorer\Accent");
const DWM_SUBKEY: PCWSTR = w!(r"Software\Microsoft\Windows\DWM");
const FALLBACK_TIMEOUT_MS: u32 = 30_000;

struct OwnedRegKey(HKEY);

impl Drop for OwnedRegKey {
    fn drop(&mut self) {
        if !self.0.is_invalid() && !self.0.0.is_null() {
            // SAFETY: `self.0` was opened by `RegOpenKeyExW`.
            let _ = unsafe { RegCloseKey(self.0) };
        }
    }
}

fn open_hkcu(subkey: PCWSTR, access: u32) -> Option<OwnedRegKey> {
    let mut key = HKEY::default();
    let flags = windows::Win32::System::Registry::REG_SAM_FLAGS(access);
    // SAFETY: read/notify HKCU subkey wrapped in RAII `OwnedRegKey`.
    let err = unsafe { RegOpenKeyExW(HKEY_CURRENT_USER, subkey, Some(0), flags, &mut key) };
    if err == WIN32_ERROR(0) && !key.is_invalid() && !key.0.is_null() {
        Some(OwnedRegKey(key))
    } else {
        None
    }
}

fn read_dword(key: &OwnedRegKey, value_name: PCWSTR) -> Option<u32> {
    let mut data = 0u32;
    let mut len = std::mem::size_of::<u32>() as u32;
    let mut val_type = REG_VALUE_TYPE::default();
    // SAFETY: querying a 4-byte DWORD value into aligned stack storage.
    let err = unsafe {
        RegQueryValueExW(
            key.0,
            value_name,
            None,
            Some(&mut val_type),
            Some((&raw mut data).cast()),
            Some(&mut len),
        )
    };
    if err == WIN32_ERROR(0) && len == 4 {
        Some(data)
    } else {
        None
    }
}

/// Decodes `0xAABBGGRR` (`AccentColorMenu` / `DWM\AccentColor`).
const fn decode_abgr(v: u32) -> (u8, u8, u8) {
    ((v & 0xFF) as u8, ((v >> 8) & 0xFF) as u8, ((v >> 16) & 0xFF) as u8)
}

/// Decodes `0xAARRGGBB` (`DWM\ColorizationColor`).
const fn decode_argb(v: u32) -> (u8, u8, u8) {
    (((v >> 16) & 0xFF) as u8, ((v >> 8) & 0xFF) as u8, (v & 0xFF) as u8)
}

/// Reads the current Windows accent RGB color from HKCU registry keys.
pub fn read_windows_accent_color() -> Option<(u8, u8, u8)> {
    if let Some(accent_key) = open_hkcu(ACCENT_SUBKEY, KEY_READ.0)
        && let Some(raw) = read_dword(&accent_key, w!("AccentColorMenu"))
    {
        return Some(decode_abgr(raw));
    }
    if let Some(dwm_key) = open_hkcu(DWM_SUBKEY, KEY_READ.0) {
        if let Some(raw) = read_dword(&dwm_key, w!("AccentColor")) {
            return Some(decode_abgr(raw));
        }
        if let Some(raw) = read_dword(&dwm_key, w!("ColorizationColor")) {
            return Some(decode_argb(raw));
        }
    }
    None
}

fn create_auto_reset_event() -> Option<OwnedHandle> {
    // SAFETY: creates an unnamed auto-reset event wrapped in RAII `OwnedHandle`.
    let raw = unsafe { CreateEventW(None, false, false, PCWSTR::null()) }.ok()?;
    let guard = OwnedHandle(raw);
    guard.is_valid().then_some(guard)
}

/// Clears the shared raw stop-event pointer under its mutex before closing `OwnedHandle`.
struct WorkerStopEvent {
    handle: OwnedHandle,
    shared_raw: Arc<Mutex<usize>>,
}

impl Drop for WorkerStopEvent {
    fn drop(&mut self) {
        if let Ok(mut raw) = self.shared_raw.lock() {
            *raw = 0;
        }
        // `self.handle` drops immediately after clearing `shared_raw`.
    }
}

/// Event-driven Windows accent watcher with RAII shutdown.
pub struct AccentWatcher {
    stop_raw: Arc<Mutex<usize>>,
    events_rx: Receiver<(u8, u8, u8)>,
    current: (u8, u8, u8),
    thread: Option<JoinHandle<()>>,
}

impl AccentWatcher {
    pub fn start() -> Self {
        let initial = read_windows_accent_color().unwrap_or((22, 153, 255));
        let (tx, events_rx) = bounded::<(u8, u8, u8)>(8);
        let stop_raw = Arc::new(Mutex::new(0usize));
        let worker_stop_raw = Arc::clone(&stop_raw);

        let (ready_tx, ready_rx) = bounded::<()>(1);
        let thread = thread::Builder::new()
            .name("slate-accent-watch".to_string())
            .spawn(move || {
                let stop = create_auto_reset_event().map(|handle| {
                    if let Ok(mut slot) = worker_stop_raw.lock() {
                        *slot = handle.0.0 as usize;
                    }
                    WorkerStopEvent {
                        handle,
                        shared_raw: worker_stop_raw,
                    }
                });
                let _ = ready_tx.send(());
                accent_watch_loop(stop, tx, initial);
            })
            .expect("failed to spawn slate-accent-watch thread");

        let _ = ready_rx.recv();

        Self {
            stop_raw,
            events_rx,
            current: initial,
            thread: Some(thread),
        }
    }

    pub fn current(&self) -> (u8, u8, u8) {
        self.current
    }

    pub fn events(&self) -> &Receiver<(u8, u8, u8)> {
        &self.events_rx
    }
}

impl Drop for AccentWatcher {
    fn drop(&mut self) {
        if let Ok(raw) = self.stop_raw.lock()
            && *raw != 0
        {
            let h = HANDLE(*raw as *mut std::ffi::c_void);
            // SAFETY: mutex guarantees `WorkerStopEvent` has not dropped/closed `h`.
            let _ = unsafe { SetEvent(h) };
        }
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

fn accent_watch_loop(
    stop_event: Option<WorkerStopEvent>,
    tx: Sender<(u8, u8, u8)>,
    mut last: (u8, u8, u8),
) {
    let Some(stop) = stop_event else {
        return;
    };
    let notify_accent = create_auto_reset_event();
    let notify_dwm = create_auto_reset_event();
    let accent_key = open_hkcu(ACCENT_SUBKEY, KEY_READ.0 | KEY_NOTIFY.0);
    let dwm_key = open_hkcu(DWM_SUBKEY, KEY_READ.0 | KEY_NOTIFY.0);

    loop {
        let mut wait_handles: Vec<HANDLE> = vec![stop.handle.0];
        if let (Some(key), Some(ev)) = (&accent_key, &notify_accent) {
            // SAFETY: valid open HKCU key and auto-reset event for async notify.
            let err = unsafe {
                RegNotifyChangeKeyValue(key.0, false, REG_NOTIFY_CHANGE_LAST_SET, Some(ev.0), true)
            };
            if err == WIN32_ERROR(0) {
                wait_handles.push(ev.0);
            }
        }
        if let (Some(key), Some(ev)) = (&dwm_key, &notify_dwm) {
            // SAFETY: valid open HKCU key and auto-reset event for async notify.
            let err = unsafe {
                RegNotifyChangeKeyValue(key.0, false, REG_NOTIFY_CHANGE_LAST_SET, Some(ev.0), true)
            };
            if err == WIN32_ERROR(0) {
                wait_handles.push(ev.0);
            }
        }

        // SAFETY: all handles in `wait_handles` are owned and live for the call.
        let wait_res: WAIT_EVENT =
            unsafe { WaitForMultipleObjects(&wait_handles, false, FALLBACK_TIMEOUT_MS) };

        if wait_res == WAIT_OBJECT_0 {
            break;
        }
        if wait_res.0 == WAIT_TIMEOUT.0
            || (wait_res.0 > WAIT_OBJECT_0.0
                && wait_res.0 < WAIT_OBJECT_0.0 + wait_handles.len() as u32)
        {
            if let Some(next) = read_windows_accent_color()
                && next != last
            {
                last = next;
                if let Err(crossbeam_channel::TrySendError::Disconnected(_)) = tx.try_send(next) {
                    break;
                }
            }
        } else {
            break;
        }
    }
}

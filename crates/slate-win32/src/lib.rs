#![cfg(windows)]
#![deny(unsafe_op_in_unsafe_fn)]

pub mod battery;
pub mod desktop;
pub mod display;
pub mod elevated;
pub(crate) mod http;
pub mod network;
pub mod telemetry;
pub mod tray;

pub use battery::{BatteryMonitor, cycle_power_mode, read_power_mode, set_power_mode};
pub use desktop::{DesktopDebugStats, DesktopWidgetPin, repin_all_widgets};
pub use display::{DisplayProbe, ensure_per_monitor_dpi_v2};
pub use elevated::{DnsApplyError, apply_dns_command, apply_dns_direct, is_process_elevated};
pub use network::{NetworkMonitor, icmp_ping_ipv4};
pub use telemetry::{TelemetryEngine, system_boot_unix_secs};
pub use tray::{SystemTray, TrayEvent};

use windows::Win32::Foundation::{CloseHandle, HANDLE, HWND};

/// Shared RAII wrapper for owned Win32 kernel `HANDLE`s.
pub(crate) struct OwnedHandle(pub(crate) HANDLE);

impl OwnedHandle {
    pub(crate) fn is_valid(&self) -> bool {
        !self.0.is_invalid() && !self.0.0.is_null()
    }
}

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        if self.is_valid() {
            // SAFETY: `self.0` is an owned Win32 kernel handle.
            let _ = unsafe { CloseHandle(self.0) };
        }
    }
}

/// Decode a NUL-terminated UTF-16 slice into a native UTF-8 `String`.
pub(crate) fn utf16_nul_to_string(buf: &[u16]) -> String {
    let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..end])
}

/// Decode a NUL-terminated raw wide pointer into a native UTF-8 `String`.
pub(crate) unsafe fn pwstr_to_string(ptr: *const u16) -> String {
    if ptr.is_null() {
        return String::new();
    }
    let mut len = 0usize;
    while len < 512 && unsafe { *ptr.add(len) } != 0 {
        len += 1;
    }
    String::from_utf16_lossy(unsafe { std::slice::from_raw_parts(ptr, len) })
}

/// Safe wrapper around `GetClassNameW`.
pub(crate) fn window_class_name(hwnd: HWND) -> String {
    let mut buf = [0u16; 256];
    // SAFETY: `hwnd` is queried with a valid fixed-size stack buffer.
    let len = unsafe { windows::Win32::UI::WindowsAndMessaging::GetClassNameW(hwnd, &mut buf) };
    if len <= 0 {
        String::new()
    } else {
        String::from_utf16_lossy(&buf[..len as usize])
    }
}

/// Safe wrapper around `GetWindowTextW`.
pub(crate) fn window_title(hwnd: HWND) -> String {
    let mut buf = [0u16; 256];
    // SAFETY: `hwnd` is queried with a valid fixed-size stack buffer.
    let len = unsafe { windows::Win32::UI::WindowsAndMessaging::GetWindowTextW(hwnd, &mut buf) };
    if len <= 0 {
        String::new()
    } else {
        String::from_utf16_lossy(&buf[..len as usize])
    }
}

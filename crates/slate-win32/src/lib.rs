#![cfg(windows)]
#![deny(unsafe_op_in_unsafe_fn)]

pub mod desktop;
pub mod display;
pub mod tray;

pub use desktop::{DesktopDebugStats, DesktopWidgetPin, repin_all_widgets};
pub use display::{DisplayProbe, ensure_per_monitor_dpi_v2};
pub use tray::{SystemTray, TrayEvent};

use windows::Win32::Foundation::HWND;

/// Decode a NUL-terminated UTF-16 slice into a native UTF-8 `String`.
pub(crate) fn utf16_nul_to_string(buf: &[u16]) -> String {
    let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..end])
}

/// Safe RAII wrapper around `GetClassNameW`.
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

/// Safe RAII wrapper around `GetWindowTextW`.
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

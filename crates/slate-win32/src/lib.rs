#![cfg(windows)]
#![deny(unsafe_op_in_unsafe_fn)]

pub mod accent;
pub mod audio;
pub mod audio_fft;
pub mod battery;
pub mod clipboard;
pub mod desktop;
pub mod display;
pub mod elevated;
pub(crate) mod http;
pub mod icons;
pub mod instance;
pub mod launcher;
pub mod media;
pub mod network;
pub mod scanners;
pub mod telemetry;
pub mod tray;
pub mod updater;

pub use accent::{AccentWatcher, read_windows_accent_color};
pub use audio::AudioController;
pub use audio_fft::{VisualizerEngine, VisualizerSnapshot};
pub use battery::{BatteryMonitor, cycle_power_mode, read_power_mode, set_power_mode};
pub use clipboard::set_clipboard_text;
pub use desktop::{
    DesktopDebugStats, DesktopWidgetPin, PopupDismissGuard, PopupOutsideClickGuard,
    center_window_on_work_area, compute_centered_window_rect, get_cursor_pos,
    monitor_scale_at_point, position_popup_window, repin_all_widgets,
};
pub use display::{DisplayProbe, ensure_per_monitor_dpi_v2};
pub use elevated::{DnsApplyError, apply_dns_command, apply_dns_direct, is_process_elevated};
pub use http::RateLimitError;
pub use icons::{
    APP_ICON_RESOURCE_ID, ICON_CACHE_GC_MAX_AGE_SECS, ICON_SIZE_PX, OwnedHIcon, WindowIconGuard,
    apply_window_icon, bring_window_to_foreground, ensure_fallback_icon, extract_icon_png_atomic,
    gc_icon_cache, load_embedded_icon, set_window_immersive_dark_mode,
};
pub use instance::{
    OPEN_SETTINGS_MESSAGE_NAME, QUIT_MESSAGE_NAME, SINGLE_INSTANCE_MUTEX_NAME,
    SingleInstanceGuard, TRAY_WINDOW_CLASS, attach_parent_console, install_start_menu_shortcut,
    is_autostart_enabled, is_start_menu_shortcut_installed, notify_running_instance_open_settings,
    register_open_settings_message, register_quit_message, remove_start_menu_shortcut,
    set_autostart_enabled, signal_existing_instance_quit, start_menu_shortcut_path,
    wait_for_single_instance_release,
};
pub use launcher::{
    launch_app_or_uri, launch_executable_with_args, launch_executable_with_args_in_dir,
    open_folder, pick_app_target, pick_config_export_json, pick_config_import_json,
    pick_game_target_exe, pick_manual_game_target, reveal_in_explorer,
};
pub use media::MediaEngine;
pub use network::{NetworkMonitor, PingWorker, icmp_ping_ipv4};
pub use scanners::{
    AppScanOptions, AppScanReport, GameScanOptions, GameScanReport, LegacyScanSettings,
    LnkShortcutInfo, apply_desktop_tidy, default_common_start_menu_programs_dir,
    default_desktop_dir, default_public_desktop_dir, default_user_start_menu_programs_dir,
    read_legacy_scan_settings, read_lnk_shortcut, reapply_desktop_tidy_on_startup,
    rollback_copied_shortcuts, scan_apps, scan_games,
};
pub use telemetry::{TelemetryEngine, TelemetryPollOptions, system_boot_unix_secs};
pub use tray::{SystemTray, TrayEvent};
pub use updater::{
    INNO_UNINSTALL_SUBKEY, StagedUpdate, apply_portable_update, cleanup_stale_portable_old,
    detect_install_kind, download_and_verify_release, fetch_latest_release,
    launch_verified_installer, match_install_location, verify_file_sha256,
};

use std::ffi::c_void;

use windows::Win32::Foundation::{CloseHandle, HANDLE, HWND, S_FALSE, S_OK};
use windows::Win32::System::Com::{
    COINIT_APARTMENTTHREADED, COINIT_MULTITHREADED, CoInitializeEx, CoTaskMemFree, CoUninitialize,
};
use windows::Win32::System::WinRT::{RO_INIT_MULTITHREADED, RoInitialize, RoUninitialize};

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

/// Shared RAII wrapper for COM task-allocator memory (`CoTaskMemFree`).
pub(crate) struct OwnedCoTaskMem(pub(crate) *mut c_void);

impl Drop for OwnedCoTaskMem {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: `self.0` was allocated by COM (`GetId`, `GetMixFormat`, `PropVariantToStringAlloc`, etc.).
            unsafe { CoTaskMemFree(Some(self.0)) };
        }
    }
}

/// RAII guard for COM initialization on a worker or dialog thread.
pub(crate) struct ComInitGuard {
    should_uninit: bool,
}

impl ComInitGuard {
    pub(crate) fn init_mta() -> Self {
        // SAFETY: balanced by `CoUninitialize` in `Drop` when init returns `S_OK` or `S_FALSE`.
        let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        Self {
            should_uninit: hr == S_OK || hr == S_FALSE,
        }
    }

    pub(crate) fn init_sta() -> Self {
        // SAFETY: balanced by `CoUninitialize` in `Drop` when init returns `S_OK` or `S_FALSE`.
        let hr = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
        Self {
            should_uninit: hr == S_OK || hr == S_FALSE,
        }
    }
}

impl Drop for ComInitGuard {
    fn drop(&mut self) {
        if self.should_uninit {
            // SAFETY: matches successful `CoInitializeEx` on the same thread.
            unsafe { CoUninitialize() };
        }
    }
}

/// RAII guard for WinRT MTA initialization on a dedicated worker thread.
pub(crate) struct RoInitGuard {
    should_uninit: bool,
}

impl RoInitGuard {
    pub(crate) fn init_mta() -> Self {
        // SAFETY: balanced by `RoUninitialize` in `Drop` only when `RoInitialize` succeeds.
        let ok = unsafe { RoInitialize(RO_INIT_MULTITHREADED) }.is_ok();
        Self { should_uninit: ok }
    }
}

impl Drop for RoInitGuard {
    fn drop(&mut self) {
        if self.should_uninit {
            // SAFETY: matches successful `RoInitialize` on the same thread.
            unsafe { RoUninitialize() };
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
    while len < 32_768 && unsafe { *ptr.add(len) } != 0 {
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

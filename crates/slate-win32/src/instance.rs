//! Single-instance mutex guard, `OpenSettings` / `Quit` IPC messages,
//! Start Menu shortcut COM helper (`IShellLinkW` + `IPersistFile`),
//! per-user Windows Startup (`HKCU\...\Run`) toggle, and release console attachment.

use std::fs;
use std::path::PathBuf;
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result};
use windows::Win32::Foundation::{
    ERROR_ACCESS_DENIED, ERROR_ALREADY_EXISTS, GetLastError, LPARAM, WPARAM,
};
use windows::Win32::Storage::FileSystem::{FILE_TYPE_UNKNOWN, GetFileType};
use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance, IPersistFile};
use windows::Win32::System::Console::{
    ATTACH_PARENT_PROCESS, AttachConsole, GetStdHandle, STD_OUTPUT_HANDLE,
};
use windows::Win32::System::Registry::HKEY_CURRENT_USER;
use windows::Win32::System::Threading::{CreateMutexW, OpenMutexW, SYNCHRONIZATION_SYNCHRONIZE};
use windows::Win32::UI::Shell::{
    FOLDERID_Programs, IShellLinkW, KF_FLAG_DEFAULT, SHGetKnownFolderPath, ShellLink,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AllowSetForegroundWindow, FindWindowW, GetWindowThreadProcessId, PostMessageW,
    RegisterWindowMessageW,
};
use windows::core::{HSTRING, Interface as _, PCWSTR, w};

use crate::scanners::{delete_reg_value, read_reg_string, write_reg_string};
use crate::{ComInitGuard, OwnedCoTaskMem, OwnedHandle, pwstr_to_string};

/// Named kernel mutex guarding against duplicate SlateHUD GUI instances.
pub const SINGLE_INSTANCE_MUTEX_NAME: &str = "Local\\SlateHUD.SingleInstance";
/// Class name of the hidden message-only tray window owned by the running instance.
pub const TRAY_WINDOW_CLASS: &str = "SlateHudTrayMessageWindow";
/// Registered window message posted by a second GUI launch to open/focus Settings.
pub const OPEN_SETTINGS_MESSAGE_NAME: &str = "SlateHUD.OpenSettings";
/// Registered window message posted to request a running instance to quit gracefully.
pub const QUIT_MESSAGE_NAME: &str = "SlateHUD.Quit";

const RUN_SUBKEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
const AUTOSTART_VALUE_NAME: &str = "SlateHUD";
const START_MENU_SHORTCUT_FILENAME: &str = "SlateHUD.lnk";

/// Registers (or retrieves) the system-wide `SlateHUD.OpenSettings` window message ID.
pub fn register_open_settings_message() -> u32 {
    // SAFETY: static NUL-terminated UTF-16 message name.
    unsafe { RegisterWindowMessageW(w!("SlateHUD.OpenSettings")) }
}

/// Registers (or retrieves) the system-wide `SlateHUD.Quit` window message ID.
pub fn register_quit_message() -> u32 {
    let name_w = HSTRING::from(QUIT_MESSAGE_NAME);
    // SAFETY: `name_w` is a valid NUL-terminated UTF-16 message name.
    unsafe { RegisterWindowMessageW(&name_w) }
}

/// Posts `SlateHUD.OpenSettings` to the already-running instance's hidden tray/message HWND.
/// Returns `true` if the running instance window was found and the message was queued.
pub fn notify_running_instance_open_settings() -> bool {
    let class_w = HSTRING::from(TRAY_WINDOW_CLASS);
    // SAFETY: locating the running SlateHUD hidden message window by class name.
    let Ok(hwnd) = (unsafe { FindWindowW(PCWSTR(class_w.as_ptr()), PCWSTR::null()) }) else {
        return false;
    };
    if hwnd.0.is_null() {
        return false;
    }
    let msg = register_open_settings_message();
    if msg == 0 {
        return false;
    }
    let mut pid = 0u32;
    // SAFETY: granting foreground activation permission to the running instance before posting.
    unsafe {
        let _ = GetWindowThreadProcessId(hwnd, Some(&mut pid));
        if pid != 0 {
            let _ = AllowSetForegroundWindow(pid);
        }
        PostMessageW(Some(hwnd), msg, WPARAM(0), LPARAM(0)).is_ok()
    }
}

/// Posts `SlateHUD.Quit` to the already-running instance's hidden tray/message HWND.
/// Returns `true` if the running instance window was found and the message was queued.
pub fn signal_existing_instance_quit() -> bool {
    let class_w = HSTRING::from(TRAY_WINDOW_CLASS);
    // SAFETY: locating the running SlateHUD hidden message window by class name.
    let Ok(hwnd) = (unsafe { FindWindowW(PCWSTR(class_w.as_ptr()), PCWSTR::null()) }) else {
        return false;
    };
    if hwnd.0.is_null() {
        return false;
    }
    let msg = register_quit_message();
    if msg == 0 {
        return false;
    }
    // SAFETY: posting our registered quit IPC message to the running instance's tray HWND.
    unsafe { PostMessageW(Some(hwnd), msg, WPARAM(0), LPARAM(0)).is_ok() }
}

fn is_named_mutex_held(name: &str) -> bool {
    let name_w = HSTRING::from(name);
    // SAFETY: `name_w` is a valid NUL-terminated UTF-16 mutex name; any opened handle
    // is closed immediately when `OwnedHandle` drops.
    match unsafe { OpenMutexW(SYNCHRONIZATION_SYNCHRONIZE, false, &name_w) } {
        Ok(handle) => {
            let _owned = OwnedHandle(handle);
            true
        }
        Err(err) => err.code() == ERROR_ACCESS_DENIED.to_hresult(),
    }
}

fn wait_for_named_mutex_release(name: &str, timeout_ms: u64) -> bool {
    if !is_named_mutex_held(name) {
        return true;
    }
    let deadline = Instant::now() + Duration::from_millis(timeout_ms);
    while Instant::now() < deadline {
        let remaining = deadline.saturating_duration_since(Instant::now());
        thread::sleep(remaining.min(Duration::from_millis(50)));
        if !is_named_mutex_held(name) {
            return true;
        }
    }
    !is_named_mutex_held(name)
}

/// Polls the single-instance mutex in short (~50 ms) sleeps until no running instance
/// holds it or `timeout_ms` elapses. Returns `true` once the mutex is no longer held.
pub fn wait_for_single_instance_release(timeout_ms: u64) -> bool {
    wait_for_named_mutex_release(SINGLE_INSTANCE_MUTEX_NAME, timeout_ms)
}

/// RAII handle holding the process's single-instance named mutex.
/// Released and closed cleanly when dropped at exit.
pub struct SingleInstanceGuard {
    _handle: OwnedHandle,
}

impl SingleInstanceGuard {
    /// Acquires `name` without waiting.
    /// Returns `Ok(Some(guard))` for the first instance, or `Ok(None)` if another instance owns it.
    pub fn acquire(name: &str) -> Result<Option<Self>> {
        let name_w = HSTRING::from(name);
        // SAFETY: `name_w` is a valid NUL-terminated UTF-16 string; returned handle is owned.
        let handle = unsafe { CreateMutexW(None, false, &name_w) }
            .with_context(|| format!("CreateMutexW({name}) failed"))?;
        let owned = OwnedHandle(handle);
        // SAFETY: reading thread-local Win32 last-error immediately after `CreateMutexW`.
        let already_exists = unsafe { GetLastError() } == ERROR_ALREADY_EXISTS;
        if already_exists {
            return Ok(None);
        }
        Ok(Some(Self { _handle: owned }))
    }
}

/// Returns `%APPDATA%\Microsoft\Windows\Start Menu\Programs\SlateHUD.lnk`.
pub fn start_menu_shortcut_path() -> Result<PathBuf> {
    // SAFETY: known folder path string is freed via `OwnedCoTaskMem`.
    if let Ok(raw) = unsafe { SHGetKnownFolderPath(&FOLDERID_Programs, KF_FLAG_DEFAULT, None) } {
        let _mem = OwnedCoTaskMem(raw.0.cast());
        let dir = unsafe { pwstr_to_string(raw.0) };
        if !dir.is_empty() {
            return Ok(PathBuf::from(dir).join(START_MENU_SHORTCUT_FILENAME));
        }
    }
    let appdata = std::env::var_os("APPDATA")
        .context("neither FOLDERID_Programs nor APPDATA could be resolved")?;
    Ok(PathBuf::from(appdata)
        .join(r"Microsoft\Windows\Start Menu\Programs")
        .join(START_MENU_SHORTCUT_FILENAME))
}

/// Returns `true` when the per-user Start Menu shortcut (`SlateHUD.lnk`) exists.
pub fn is_start_menu_shortcut_installed() -> bool {
    start_menu_shortcut_path().is_ok_and(|p| p.is_file())
}

/// Creates or updates `%APPDATA%\Microsoft\Windows\Start Menu\Programs\SlateHUD.lnk`
/// pointing to `std::env::current_exe()` with the embedded app icon via COM (no PowerShell/admin).
pub fn install_start_menu_shortcut() -> Result<PathBuf> {
    let exe = std::env::current_exe().context("resolving current executable path")?;
    let lnk_path = start_menu_shortcut_path()?;
    if let Some(parent) = lnk_path.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("creating Start Menu folder {}", parent.display()))?;
    }

    let _com = ComInitGuard::init_sta();
    // SAFETY: COM smart pointers release `IShellLinkW` and `IPersistFile` on drop.
    let link: IShellLinkW = unsafe { CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER) }
        .context("CoCreateInstance(ShellLink) failed")?;
    let exe_w = HSTRING::from(exe.as_os_str());
    unsafe { link.SetPath(&exe_w) }.context("IShellLinkW::SetPath failed")?;
    if let Some(parent) = exe.parent() {
        let dir_w = HSTRING::from(parent.as_os_str());
        unsafe { link.SetWorkingDirectory(&dir_w) }
            .context("IShellLinkW::SetWorkingDirectory failed")?;
    }
    unsafe { link.SetDescription(w!("SlateHUD Native Desktop Suite")) }
        .context("IShellLinkW::SetDescription failed")?;
    unsafe { link.SetIconLocation(&exe_w, 0) }.context("IShellLinkW::SetIconLocation failed")?;

    let persist: IPersistFile = link.cast().context("cast IShellLinkW -> IPersistFile")?;
    let lnk_w = HSTRING::from(lnk_path.as_os_str());
    unsafe { persist.Save(&lnk_w, true) }
        .with_context(|| format!("IPersistFile::Save({})", lnk_path.display()))?;

    Ok(lnk_path)
}

/// Removes `%APPDATA%\Microsoft\Windows\Start Menu\Programs\SlateHUD.lnk` if present.
/// Returns `Ok(true)` if removed or `Ok(false)` if it did not exist.
pub fn remove_start_menu_shortcut() -> Result<bool> {
    let lnk_path = start_menu_shortcut_path()?;
    if !lnk_path.exists() {
        return Ok(false);
    }
    fs::remove_file(&lnk_path)
        .with_context(|| format!("removing shortcut {}", lnk_path.display()))?;
    Ok(true)
}

/// Returns `true` when `HKCU\Software\Microsoft\Windows\CurrentVersion\Run\SlateHUD`
/// is present and non-empty.
pub fn is_autostart_enabled() -> bool {
    read_reg_string(HKEY_CURRENT_USER, RUN_SUBKEY, Some(AUTOSTART_VALUE_NAME))
        .is_some_and(|val| !val.trim().is_empty())
}

/// Creates or removes `HKCU\Software\Microsoft\Windows\CurrentVersion\Run\SlateHUD`
/// pointing to the current executable path (no elevation required).
pub fn set_autostart_enabled(enabled: bool) -> Result<()> {
    if enabled {
        let exe = std::env::current_exe().context("resolving current executable path")?;
        let quoted = format!("\"{}\"", exe.display());
        write_reg_string(HKEY_CURRENT_USER, RUN_SUBKEY, AUTOSTART_VALUE_NAME, &quoted)
    } else {
        delete_reg_value(HKEY_CURRENT_USER, RUN_SUBKEY, AUTOSTART_VALUE_NAME)
    }
}

/// Attaches to the parent console when running a `windows_subsystem = "windows"` release build
/// with CLI flags, while preserving redirected/piped stdout handles untouched.
pub fn attach_parent_console() {
    // SAFETY: inspecting the current process's standard output handle without closing it.
    let has_usable_stdout = unsafe {
        match GetStdHandle(STD_OUTPUT_HANDLE) {
            Ok(h) if !h.is_invalid() && !h.0.is_null() => GetFileType(h) != FILE_TYPE_UNKNOWN,
            _ => false,
        }
    };
    if has_usable_stdout {
        return;
    }
    // SAFETY: harmless best-effort attach; fails silently if launched without a parent console.
    unsafe {
        let _ = AttachConsole(ATTACH_PARENT_PROCESS);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quit_message_registers_non_zero_distinct_id() {
        assert_eq!(QUIT_MESSAGE_NAME, "SlateHUD.Quit");
        let quit_msg = register_quit_message();
        let open_msg = register_open_settings_message();
        assert_ne!(quit_msg, 0, "RegisterWindowMessageW should return non-zero");
        assert_ne!(
            quit_msg, open_msg,
            "quit and open-settings IPC messages must be distinct"
        );
    }

    #[test]
    fn wait_for_mutex_release_handles_absent_and_released_mutex() {
        let test_mutex = format!("Local\\SlateHUD.Test.Release.{}", std::process::id());
        assert!(wait_for_named_mutex_release(&test_mutex, 50));

        let guard = SingleInstanceGuard::acquire(&test_mutex)
            .expect("acquire test mutex")
            .expect("first acquire should succeed");
        assert!(!wait_for_named_mutex_release(&test_mutex, 60));

        drop(guard);
        assert!(wait_for_named_mutex_release(&test_mutex, 100));

        if !is_named_mutex_held(SINGLE_INSTANCE_MUTEX_NAME) {
            assert!(wait_for_single_instance_release(50));
        }
    }
}

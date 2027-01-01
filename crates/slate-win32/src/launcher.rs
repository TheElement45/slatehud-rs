//! Safe Win32 launcher (`ShellExecuteW`) and native `IFileOpenDialog` EXE picker
//! replacing `SetGameTarget.ps1`. Never elevates and never invokes PowerShell/cmd/wmic.

use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result, bail};
use windows::Win32::Foundation::{ERROR_CANCELLED, HWND};
use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance};
use windows::Win32::UI::Shell::Common::COMDLG_FILTERSPEC;
use windows::Win32::UI::Shell::{
    FOS_FILEMUSTEXIST, FOS_FORCEFILESYSTEM, FOS_NOCHANGEDIR, FOS_NODEREFERENCELINKS,
    FOS_OVERWRITEPROMPT, FOS_PATHMUSTEXIST, FileOpenDialog, FileSaveDialog, IFileOpenDialog,
    IFileSaveDialog, IShellItem, SHCreateItemFromParsingName, SIGDN_FILESYSPATH, ShellExecuteW,
};
use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
use windows::core::{HSTRING, PCWSTR, w};

use crate::{ComInitGuard, OwnedCoTaskMem, pwstr_to_string};

fn shell_execute_open_sync(
    target: &str,
    args: Option<&str>,
    working_dir: Option<&str>,
) -> Result<()> {
    let target_w = HSTRING::from(target);
    let args_w = args
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(HSTRING::from);
    let dir_w = working_dir
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(HSTRING::from);

    // SAFETY: `ShellExecuteW` with `"open"` never elevates and keeps all HSTRING buffers alive for the call.
    let inst = unsafe {
        ShellExecuteW(
            None,
            w!("open"),
            PCWSTR(target_w.as_ptr()),
            args_w.as_ref().map_or(PCWSTR::null(), |s| PCWSTR(s.as_ptr())),
            dir_w.as_ref().map_or(PCWSTR::null(), |s| PCWSTR(s.as_ptr())),
            SW_SHOWNORMAL,
        )
    };
    let code = inst.0 as isize;
    if code <= 32 {
        bail!("ShellExecuteW failed for '{target}' (code {code})");
    }
    Ok(())
}

/// Runs a blocking Win32 shell launch on a short-lived STA COM worker thread so
/// `ShellExecuteW` never pumps a nested Win32 message loop while `gpui` holds `App`.
fn spawn_shell_launch(label: String, work: impl FnOnce() -> Result<()> + Send + 'static) -> Result<()> {
    std::thread::Builder::new()
        .name("slate-shell-launch".to_string())
        .spawn(move || {
            let _com = ComInitGuard::init_sta();
            if let Err(err) = work() {
                eprintln!("[launcher] {label}: {err:#}");
            }
        })
        .context("failed to spawn slate-shell-launch thread")?;
    Ok(())
}

/// Launches an app, shortcut, executable, or URI via `ShellExecuteW("open", ...)` on a
/// background STA thread. Never elevates and never shells out to `powershell.exe`, `cmd.exe`, or `wmic.exe`.
pub fn launch_app_or_uri(
    target: &str,
    args: Option<&str>,
    working_dir: Option<&str>,
) -> Result<()> {
    let trimmed = target.trim();
    if trimmed.is_empty() {
        bail!("launch target cannot be empty");
    }
    let target_owned = trimmed.to_string();
    let args_owned = args.map(str::trim).filter(|s| !s.is_empty()).map(str::to_string);
    let dir_owned = working_dir
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let label = format!("open '{target_owned}'");
    spawn_shell_launch(label, move || {
        shell_execute_open_sync(
            &target_owned,
            args_owned.as_deref(),
            dir_owned.as_deref(),
        )
    })
}

fn resolve_executable_launch(
    path: &str,
    args: &str,
    working_dir: Option<&str>,
) -> Result<(String, Option<String>, Option<String>)> {
    let trimmed_path = path.trim();
    if trimmed_path.is_empty() {
        bail!("launch target cannot be empty");
    }
    let explicit_dir = working_dir
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let trimmed_args = args.trim();
    if trimmed_args.is_empty() {
        return Ok((trimmed_path.to_string(), None, explicit_dir));
    }
    if !slate_core::classify_game_launch_target(trimmed_path).supports_launch_args() {
        return Ok((trimmed_path.to_string(), None, explicit_dir));
    }
    let resolved_dir = explicit_dir.or_else(|| {
        slate_core::should_default_parent_working_dir(trimmed_path)
            .then(|| {
                Path::new(trimmed_path)
                    .parent()
                    .map(|p| p.to_string_lossy().into_owned())
                    .filter(|s| !s.trim().is_empty())
            })
            .flatten()
    });
    Ok((
        trimmed_path.to_string(),
        Some(trimmed_args.to_string()),
        resolved_dir,
    ))
}

/// Launches a local executable with optional CLI arguments via `ShellExecuteW("open", ...)` on
/// a background STA thread, passing `args` via `lpParameters` and defaulting `lpDirectory` to
/// the executable's parent directory (matching games like `ZenlessZoneZero.exe` that load assets
/// relative to their install directory).
///
/// Never invokes `cmd.exe`, `powershell.exe`, or `wmic.exe`. When `args` is empty, behaves
/// identically to `launch_app_or_uri(path, None, None)`. For `shell:AppsFolder\` / `appsfolder|`
/// and launcher URIs (`steam://`, etc.), ignores raw CLI arguments cleanly.
pub fn launch_executable_with_args(path: &str, args: &str) -> Result<()> {
    launch_executable_with_args_in_dir(path, args, None)
}

/// Like [`launch_executable_with_args`], honoring an explicit `working_dir` override when set
/// (and falling back to the executable's parent directory when `working_dir` is `None`/empty).
pub fn launch_executable_with_args_in_dir(
    path: &str,
    args: &str,
    working_dir: Option<&str>,
) -> Result<()> {
    let (target, resolved_args, resolved_dir) =
        resolve_executable_launch(path, args, working_dir)?;
    launch_app_or_uri(&target, resolved_args.as_deref(), resolved_dir.as_deref())
}

/// Opens a folder directly in Windows Explorer via `ShellExecuteW` on a background STA thread.
pub fn open_folder(path: &Path) -> Result<()> {
    launch_app_or_uri(&path.to_string_lossy(), None, None)
}

/// Reveals a file or folder in Explorer using `explorer.exe /select,"<path>"` on a
/// background STA thread (no PowerShell).
pub fn reveal_in_explorer(path: &Path) -> Result<()> {
    let path_display = path.display().to_string();
    let arg = format!("/select,\"{}\"", path.to_string_lossy());
    let label = format!("reveal '{path_display}'");
    spawn_shell_launch(label, move || {
        shell_execute_open_sync("explorer.exe", Some(&arg), None)
    })
}

fn shell_item_to_path(item: &IShellItem) -> Result<Option<PathBuf>> {
    let raw_pwstr =
        unsafe { item.GetDisplayName(SIGDN_FILESYSPATH) }.context("GetDisplayName failed")?;
    let _mem = OwnedCoTaskMem(raw_pwstr.0.cast());
    // SAFETY: `raw_pwstr` is a valid NUL-terminated UTF-16 COM string freed by `_mem`.
    let path_str = unsafe { pwstr_to_string(raw_pwstr.0) };
    if path_str.is_empty() {
        Ok(None)
    } else {
        Ok(Some(PathBuf::from(path_str)))
    }
}

/// Native Win32 `IFileOpenDialog` EXE/script picker replacing `SetGameTarget.ps1`.
/// Returns `Ok(None)` when the user cancels the dialog.
pub fn pick_game_target_exe(
    initial_dir: Option<&Path>,
    title: Option<&str>,
) -> Result<Option<PathBuf>> {
    let _com = ComInitGuard::init_sta();

    // SAFETY: `IFileOpenDialog` is released automatically via COM smart pointer `Drop`.
    let dialog: IFileOpenDialog =
        unsafe { CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER) }
            .context("CoCreateInstance(FileOpenDialog) failed")?;

    let flags = unsafe { dialog.GetOptions() }.context("GetOptions failed")?;
    unsafe {
        dialog.SetOptions(
            flags | FOS_FILEMUSTEXIST | FOS_PATHMUSTEXIST | FOS_FORCEFILESYSTEM | FOS_NOCHANGEDIR,
        )
    }
    .context("SetOptions failed")?;

    let filters = [
        COMDLG_FILTERSPEC {
            pszName: w!("Game Executables (*.exe;*.bat;*.cmd)"),
            pszSpec: w!("*.exe;*.bat;*.cmd"),
        },
        COMDLG_FILTERSPEC {
            pszName: w!("All Files (*.*)"),
            pszSpec: w!("*.*"),
        },
    ];
    unsafe { dialog.SetFileTypes(&filters) }.context("SetFileTypes failed")?;
    unsafe { dialog.SetFileTypeIndex(1) }.context("SetFileTypeIndex failed")?;

    let title_w = HSTRING::from(title.unwrap_or("Select Game Executable"));
    unsafe { dialog.SetTitle(&title_w) }.context("SetTitle failed")?;

    if let Some(dir) = initial_dir
        && dir.is_dir()
    {
        let dir_w = HSTRING::from(dir.as_os_str());
        if let Ok(folder_item) =
            unsafe { SHCreateItemFromParsingName::<_, _, IShellItem>(&dir_w, None) }
        {
            let _ = unsafe { dialog.SetFolder(&folder_item) };
        }
    }

    match unsafe { dialog.Show(Some(HWND::default())) } {
        Ok(()) => {}
        Err(err) if err.code() == ERROR_CANCELLED.to_hresult() => return Ok(None),
        Err(err) => return Err(err).context("IFileOpenDialog::Show failed"),
    }

    let item = unsafe { dialog.GetResult() }.context("IFileOpenDialog::GetResult failed")?;
    shell_item_to_path(&item)
}

/// Native Win32 `IFileSaveDialog` JSON config export picker.
/// Always runs on a background STA thread (never on the GPUI UI thread) and passes
/// a null owner (`HWND::default()`) to avoid cross-thread `EnableWindow` hazards.
/// Returns `Ok(None)` when the user cancels the dialog.
pub fn pick_config_export_json(default_filename: &str) -> Result<Option<PathBuf>> {
    let _com = ComInitGuard::init_sta();

    // SAFETY: `IFileSaveDialog` is released automatically via COM smart pointer `Drop`.
    let dialog: IFileSaveDialog =
        unsafe { CoCreateInstance(&FileSaveDialog, None, CLSCTX_INPROC_SERVER) }
            .context("CoCreateInstance(FileSaveDialog) failed")?;

    let flags = unsafe { dialog.GetOptions() }.context("GetOptions failed")?;
    unsafe {
        dialog.SetOptions(
            flags | FOS_OVERWRITEPROMPT | FOS_PATHMUSTEXIST | FOS_FORCEFILESYSTEM | FOS_NOCHANGEDIR,
        )
    }
    .context("SetOptions failed")?;

    let filters = [
        COMDLG_FILTERSPEC {
            pszName: w!("JSON Files (*.json)"),
            pszSpec: w!("*.json"),
        },
        COMDLG_FILTERSPEC {
            pszName: w!("All Files (*.*)"),
            pszSpec: w!("*.*"),
        },
    ];
    unsafe { dialog.SetFileTypes(&filters) }.context("SetFileTypes failed")?;
    unsafe { dialog.SetFileTypeIndex(1) }.context("SetFileTypeIndex failed")?;
    unsafe { dialog.SetDefaultExtension(w!("json")) }.context("SetDefaultExtension failed")?;

    let name_w = HSTRING::from(default_filename);
    unsafe { dialog.SetFileName(&name_w) }.context("SetFileName failed")?;
    unsafe { dialog.SetTitle(w!("Export SlateHUD Config")) }.context("SetTitle failed")?;

    match unsafe { dialog.Show(Some(HWND::default())) } {
        Ok(()) => {}
        Err(err) if err.code() == ERROR_CANCELLED.to_hresult() => return Ok(None),
        Err(err) => return Err(err).context("IFileSaveDialog::Show failed"),
    }

    let item = unsafe { dialog.GetResult() }.context("IFileSaveDialog::GetResult failed")?;
    shell_item_to_path(&item)
}

/// Native Win32 `IFileOpenDialog` JSON config import picker.
/// Always runs on a background STA thread (never on the GPUI UI thread) and passes
/// a null owner (`HWND::default()`) to avoid cross-thread `EnableWindow` hazards.
/// Returns `Ok(None)` when the user cancels the dialog.
pub fn pick_config_import_json() -> Result<Option<PathBuf>> {
    let _com = ComInitGuard::init_sta();

    // SAFETY: `IFileOpenDialog` is released automatically via COM smart pointer `Drop`.
    let dialog: IFileOpenDialog =
        unsafe { CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER) }
            .context("CoCreateInstance(FileOpenDialog) failed")?;

    let flags = unsafe { dialog.GetOptions() }.context("GetOptions failed")?;
    unsafe {
        dialog.SetOptions(
            flags | FOS_FILEMUSTEXIST | FOS_PATHMUSTEXIST | FOS_FORCEFILESYSTEM | FOS_NOCHANGEDIR,
        )
    }
    .context("SetOptions failed")?;

    let filters = [
        COMDLG_FILTERSPEC {
            pszName: w!("JSON Files (*.json)"),
            pszSpec: w!("*.json"),
        },
        COMDLG_FILTERSPEC {
            pszName: w!("All Files (*.*)"),
            pszSpec: w!("*.*"),
        },
    ];
    unsafe { dialog.SetFileTypes(&filters) }.context("SetFileTypes failed")?;
    unsafe { dialog.SetFileTypeIndex(1) }.context("SetFileTypeIndex failed")?;
    unsafe { dialog.SetTitle(w!("Import SlateHUD Config")) }.context("SetTitle failed")?;

    match unsafe { dialog.Show(Some(HWND::default())) } {
        Ok(()) => {}
        Err(err) if err.code() == ERROR_CANCELLED.to_hresult() => return Ok(None),
        Err(err) => return Err(err).context("IFileOpenDialog::Show failed"),
    }

    let item = unsafe { dialog.GetResult() }.context("IFileOpenDialog::GetResult failed")?;
    shell_item_to_path(&item)
}

/// Native Win32 `IFileOpenDialog` picker for adding a manual app (`.exe`, `.lnk`, `.url`).
/// Sets `FOS_NODEREFERENCELINKS` so `.lnk` selections preserve the shortcut path (including UWP
/// arguments and icons). Always runs on a background STA thread with a null owner (`HWND::default()`).
/// Returns `Ok(None)` when the user cancels the dialog.
pub fn pick_app_target() -> Result<Option<PathBuf>> {
    let _com = ComInitGuard::init_sta();

    // SAFETY: `IFileOpenDialog` is released automatically via COM smart pointer `Drop`.
    let dialog: IFileOpenDialog =
        unsafe { CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER) }
            .context("CoCreateInstance(FileOpenDialog) failed")?;

    let flags = unsafe { dialog.GetOptions() }.context("GetOptions failed")?;
    unsafe {
        dialog.SetOptions(
            flags
                | FOS_FILEMUSTEXIST
                | FOS_PATHMUSTEXIST
                | FOS_FORCEFILESYSTEM
                | FOS_NOCHANGEDIR
                | FOS_NODEREFERENCELINKS,
        )
    }
    .context("SetOptions failed")?;

    let filters = [
        COMDLG_FILTERSPEC {
            pszName: w!("Applications (*.exe;*.lnk;*.url)"),
            pszSpec: w!("*.exe;*.lnk;*.url"),
        },
        COMDLG_FILTERSPEC {
            pszName: w!("All Files (*.*)"),
            pszSpec: w!("*.*"),
        },
    ];
    unsafe { dialog.SetFileTypes(&filters) }.context("SetFileTypes failed")?;
    unsafe { dialog.SetFileTypeIndex(1) }.context("SetFileTypeIndex failed")?;
    unsafe { dialog.SetTitle(w!("Add App to SlateHUD")) }.context("SetTitle failed")?;

    match unsafe { dialog.Show(Some(HWND::default())) } {
        Ok(()) => {}
        Err(err) if err.code() == ERROR_CANCELLED.to_hresult() => return Ok(None),
        Err(err) => return Err(err).context("IFileOpenDialog::Show failed"),
    }

    let item = unsafe { dialog.GetResult() }.context("IFileOpenDialog::GetResult failed")?;
    shell_item_to_path(&item)
}

/// Native Win32 `IFileOpenDialog` picker for adding a manual game (`.exe`, `.lnk`, `.url`).
/// Sets `FOS_NODEREFERENCELINKS` so `.lnk` selections preserve the shortcut path (including
/// arguments and icons). Always runs on a background STA thread with a null owner (`HWND::default()`).
/// Returns `Ok(None)` when the user cancels the dialog.
pub fn pick_manual_game_target() -> Result<Option<PathBuf>> {
    let _com = ComInitGuard::init_sta();

    // SAFETY: `IFileOpenDialog` is released automatically via COM smart pointer `Drop`.
    let dialog: IFileOpenDialog =
        unsafe { CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER) }
            .context("CoCreateInstance(FileOpenDialog) failed")?;

    let flags = unsafe { dialog.GetOptions() }.context("GetOptions failed")?;
    unsafe {
        dialog.SetOptions(
            flags
                | FOS_FILEMUSTEXIST
                | FOS_PATHMUSTEXIST
                | FOS_FORCEFILESYSTEM
                | FOS_NOCHANGEDIR
                | FOS_NODEREFERENCELINKS,
        )
    }
    .context("SetOptions failed")?;

    let filters = [
        COMDLG_FILTERSPEC {
            pszName: w!("Games (*.exe;*.lnk;*.url)"),
            pszSpec: w!("*.exe;*.lnk;*.url"),
        },
        COMDLG_FILTERSPEC {
            pszName: w!("All Files (*.*)"),
            pszSpec: w!("*.*"),
        },
    ];
    unsafe { dialog.SetFileTypes(&filters) }.context("SetFileTypes failed")?;
    unsafe { dialog.SetFileTypeIndex(1) }.context("SetFileTypeIndex failed")?;
    unsafe { dialog.SetTitle(w!("Add Game to SlateHUD")) }.context("SetTitle failed")?;

    match unsafe { dialog.Show(Some(HWND::default())) } {
        Ok(()) => {}
        Err(err) if err.code() == ERROR_CANCELLED.to_hresult() => return Ok(None),
        Err(err) => return Err(err).context("IFileOpenDialog::Show failed"),
    }

    let item = unsafe { dialog.GetResult() }.context("IFileOpenDialog::GetResult failed")?;
    shell_item_to_path(&item)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolve_executable_launch_sets_parent_working_dir_and_preserves_empty_args() {
        let exe = r"D:\Games\HoYoPlay\games\ZenlessZoneZero Game\ZenlessZoneZero.exe";

        // With custom args: passes lpParameters and defaults lpDirectory to executable parent folder.
        let (target, args, dir) = resolve_executable_launch(exe, "  -use-d3d12  ", None).unwrap();
        assert_eq!(target, exe);
        assert_eq!(args.as_deref(), Some("-use-d3d12"));
        assert_eq!(
            dir.as_deref(),
            Some(r"D:\Games\HoYoPlay\games\ZenlessZoneZero Game")
        );

        // Explicit working_dir override wins over parent directory.
        let (_, args_ov, dir_ov) =
            resolve_executable_launch(exe, "-dx12", Some(r"D:\CustomDir")).unwrap();
        assert_eq!(args_ov.as_deref(), Some("-dx12"));
        assert_eq!(dir_ov.as_deref(), Some(r"D:\CustomDir"));

        // Empty args preserves 100% identical launch_app_or_uri behavior.
        let (target_e, args_e, dir_e) = resolve_executable_launch(exe, "   ", None).unwrap();
        assert_eq!(target_e, exe);
        assert_eq!(args_e, None);
        assert_eq!(dir_e, None);

        // Store/AppsFolder and Steam URIs ignore raw CLI parameters cleanly.
        let (_, xbox_args, xbox_dir) = resolve_executable_launch(
            r"shell:AppsFolder\Microsoft.SeaofThieves_8wekyb3d8bbwe!App",
            "-use-d3d12",
            None,
        )
        .unwrap();
        assert_eq!(xbox_args, None);
        assert_eq!(xbox_dir, None);

        let (_, steam_args, steam_dir) =
            resolve_executable_launch("steam://rungameid/730", "-dx12", None).unwrap();
        assert_eq!(steam_args, None);
        assert_eq!(steam_dir, None);

        // Empty path errors cleanly.
        assert!(resolve_executable_launch("   ", "-dx12", None).is_err());
    }
}

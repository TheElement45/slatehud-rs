//! Safe Win32 launcher (`ShellExecuteW`) and native `IFileOpenDialog` EXE picker
//! replacing `SetGameTarget.ps1`. Never elevates and never invokes PowerShell/cmd/wmic.

use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result, bail};
use windows::Win32::Foundation::{ERROR_CANCELLED, HWND};
use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance};
use windows::Win32::UI::Shell::Common::COMDLG_FILTERSPEC;
use windows::Win32::UI::Shell::{
    FOS_FILEMUSTEXIST, FOS_FORCEFILESYSTEM, FOS_PATHMUSTEXIST, FileOpenDialog, IFileOpenDialog,
    IShellItem, SHCreateItemFromParsingName, SIGDN_FILESYSPATH, ShellExecuteW,
};
use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
use windows::core::{HSTRING, PCWSTR, w};

use crate::{ComInitGuard, OwnedCoTaskMem, pwstr_to_string};

/// Launches an app, shortcut, executable, or URI via `ShellExecuteW("open", ...)`.
/// Never elevates and never shells out to `powershell.exe`, `cmd.exe`, or `wmic.exe`.
pub fn launch_app_or_uri(
    target: &str,
    args: Option<&str>,
    working_dir: Option<&str>,
) -> Result<()> {
    let trimmed = target.trim();
    if trimmed.is_empty() {
        bail!("launch target cannot be empty");
    }
    let target_w = HSTRING::from(trimmed);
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
        bail!("ShellExecuteW failed for '{trimmed}' (code {code})");
    }
    Ok(())
}

/// Opens a folder directly in Windows Explorer via `ShellExecuteW`.
pub fn open_folder(path: &Path) -> Result<()> {
    launch_app_or_uri(&path.to_string_lossy(), None, None)
}

/// Reveals a file or folder in Explorer using `explorer.exe /select,"<path>"` (no PowerShell).
pub fn reveal_in_explorer(path: &Path) -> Result<()> {
    let arg = format!("/select,\"{}\"", path.to_string_lossy());
    let arg_w = HSTRING::from(arg);
    // SAFETY: permitted Explorer launch via `ShellExecuteW`.
    let inst = unsafe {
        ShellExecuteW(
            None,
            w!("open"),
            w!("explorer.exe"),
            PCWSTR(arg_w.as_ptr()),
            PCWSTR::null(),
            SW_SHOWNORMAL,
        )
    };
    let code = inst.0 as isize;
    if code <= 32 {
        bail!(
            "Explorer reveal failed for '{}' (code {code})",
            path.display()
        );
    }
    Ok(())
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
        dialog.SetOptions(flags | FOS_FILEMUSTEXIST | FOS_PATHMUSTEXIST | FOS_FORCEFILESYSTEM)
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

//! Shared native Win32 scanner helpers (COM `.lnk` parser, Registry RAII, known folders,
//! .NET tick timestamps, and read-only legacy `Variables.inc`/`UserSettings.inc` reader).

pub mod apps;
pub mod games;

pub use apps::{
    AppScanOptions, AppScanReport, apply_desktop_tidy, reapply_desktop_tidy_on_startup,
    rollback_copied_shortcuts, scan_apps,
};
pub use games::{GameScanOptions, GameScanReport, scan_games};

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use anyhow::{Context as _, Result};
use slate_core::{DOTNET_TICKS_UNIX_OFFSET, expand_env_vars, parse_icon_location};
use windows::Win32::Foundation::{ERROR_SUCCESS, PROPERTYKEY};
use windows::Win32::System::Com::StructuredStorage::{
    PROPVARIANT, PropVariantClear, PropVariantToStringAlloc,
};
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, CoCreateInstance, IPersistFile, STGM_READ,
};
use windows::Win32::System::Registry::{
    HKEY, KEY_READ, KEY_SET_VALUE, REG_DWORD, REG_EXPAND_SZ, REG_SZ, REG_VALUE_TYPE, RegCloseKey,
    RegCreateKeyExW, RegDeleteValueW, RegEnumKeyExW, RegOpenKeyExW, RegQueryValueExW,
    RegSetValueExW,
};
use windows::Win32::UI::Shell::PropertiesSystem::{
    GPS_DEFAULT, IPropertyStore, SHGetPropertyStoreFromParsingName,
};
use windows::Win32::UI::Shell::{
    FOLDERID_CommonPrograms, FOLDERID_Desktop, FOLDERID_Programs, FOLDERID_PublicDesktop,
    IShellLinkW, KF_FLAG_DEFAULT, SHGetKnownFolderPath, SLGP_RAWPATH, ShellLink,
};
use windows::core::{GUID, HSTRING, Interface as _, PCWSTR};

use crate::{ComInitGuard, OwnedCoTaskMem, pwstr_to_string, utf16_nul_to_string};

/// `PKEY_Link_TargetParsingPath` (`{b9b4b3fc-2b51-4a42-b5d8-324146afcf25}`, pid 2).
const PKEY_LINK_TARGET_PARSING_PATH: PROPERTYKEY = PROPERTYKEY {
    fmtid: GUID::from_u128(0xb9b4b3fc_2b51_4a42_b5d8_324146afcf25),
    pid: 2,
};

/// `PKEY_AppUserModel_ID` (`{9f4c2855-9f79-4b39-a8d0-e1d42de1d5f3}`, pid 5).
pub(crate) const PKEY_APP_USER_MODEL_ID: PROPERTYKEY = PROPERTYKEY {
    fmtid: GUID::from_u128(0x9f4c2855_9f79_4b39_a8d0_e1d42de1d5f3),
    pid: 5,
};

/// Parsed `.lnk` metadata read purely via COM (`IShellLinkW` + `IPersistFile` + `IPropertyStore`).
#[derive(Debug, Clone, Default)]
pub struct LnkShortcutInfo {
    pub target_path: String,
    pub arguments: String,
    pub working_dir: String,
    pub icon_location: String,
    pub icon_index: i32,
    pub target_parsing_path: String,
}

/// RAII wrapper for owned Win32 registry keys (`RegCloseKey`).
pub(crate) struct OwnedHKey(pub(crate) HKEY);

impl Drop for OwnedHKey {
    fn drop(&mut self) {
        if !self.0.0.is_null() {
            // SAFETY: `self.0` was opened or created by `RegOpenKeyExW` / `RegCreateKeyExW`.
            let _ = unsafe { RegCloseKey(self.0) };
        }
    }
}

/// RAII wrapper for COM `PROPVARIANT` (`PropVariantClear`).
struct OwnedPropVariant(PROPVARIANT);

impl Drop for OwnedPropVariant {
    fn drop(&mut self) {
        // SAFETY: `self.0` was returned by `IPropertyStore::GetValue`.
        let _ = unsafe { PropVariantClear(&mut self.0) };
    }
}

/// Reads a `.lnk` file natively via COM without `WScript.Shell` or `Shell.Application`.
pub fn read_lnk_shortcut(path: &Path) -> Result<LnkShortcutInfo> {
    let _com = ComInitGuard::init_sta();

    // SAFETY: COM smart pointers release `IShellLinkW`, `IPersistFile`, and `IPropertyStore` on drop.
    let link: IShellLinkW = unsafe { CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER) }
        .context("CoCreateInstance(ShellLink) failed")?;
    let persist: IPersistFile = link.cast().context("cast IShellLinkW -> IPersistFile")?;
    let path_w = HSTRING::from(path.as_os_str());
    unsafe { persist.Load(&path_w, STGM_READ) }
        .with_context(|| format!("IPersistFile::Load({})", path.display()))?;

    let mut buf = vec![0u16; 1024];

    let target_path = {
        buf.fill(0);
        if unsafe { link.GetPath(&mut buf, std::ptr::null_mut(), SLGP_RAWPATH.0 as u32) }.is_ok() {
            expand_env_vars(&utf16_nul_to_string(&buf))
        } else {
            String::new()
        }
    };

    let arguments = {
        buf.fill(0);
        if unsafe { link.GetArguments(&mut buf) }.is_ok() {
            utf16_nul_to_string(&buf)
        } else {
            String::new()
        }
    };

    let working_dir = {
        buf.fill(0);
        if unsafe { link.GetWorkingDirectory(&mut buf) }.is_ok() {
            expand_env_vars(&utf16_nul_to_string(&buf))
        } else {
            String::new()
        }
    };

    let (icon_location, icon_index) = {
        buf.fill(0);
        let mut idx = 0i32;
        if unsafe { link.GetIconLocation(&mut buf, &mut idx) }.is_ok() {
            let raw = utf16_nul_to_string(&buf);
            if raw.is_empty() {
                (String::new(), 0)
            } else {
                let (expanded, parsed_idx) = parse_icon_location(&raw);
                (expanded, if parsed_idx != 0 { parsed_idx } else { idx })
            }
        } else {
            (String::new(), 0)
        }
    };

    let mut target_parsing_path = String::new();
    if target_path.trim().is_empty() {
        let read_store_key = |store: &IPropertyStore| -> String {
            for key in [&PKEY_LINK_TARGET_PARSING_PATH, &PKEY_APP_USER_MODEL_ID] {
                if let Ok(raw_pv) = unsafe { store.GetValue(key) } {
                    let pv = OwnedPropVariant(raw_pv);
                    if let Ok(pwstr) = unsafe { PropVariantToStringAlloc(&pv.0) } {
                        let _mem = OwnedCoTaskMem(pwstr.0.cast());
                        // SAFETY: valid NUL-terminated wide string allocated by `PropVariantToStringAlloc`.
                        let candidate = unsafe { pwstr_to_string(pwstr.0) };
                        if !candidate.trim().is_empty() {
                            return candidate;
                        }
                    }
                }
            }
            String::new()
        };

        // Try the Shell Item property store first (`PKEY_Link_TargetParsingPath` is exposed by the
        // Shell item handler rather than raw `IShellLinkW`), then fall back to `ShellLink`'s store.
        if let Ok(shell_store) = unsafe {
            SHGetPropertyStoreFromParsingName::<_, _, IPropertyStore>(&path_w, None, GPS_DEFAULT)
        } {
            target_parsing_path = read_store_key(&shell_store);
        }
        if target_parsing_path.is_empty()
            && let Ok(store) = link.cast::<IPropertyStore>()
        {
            target_parsing_path = read_store_key(&store);
        }
    }

    Ok(LnkShortcutInfo {
        target_path,
        arguments,
        working_dir,
        icon_location,
        icon_index,
        target_parsing_path,
    })
}

/// Resolves the current user's Desktop folder (`FOLDERID_Desktop`).
pub fn default_desktop_dir() -> Option<PathBuf> {
    known_folder_path(&FOLDERID_Desktop).or_else(|| {
        std::env::var_os("USERPROFILE").map(|p| PathBuf::from(p).join("Desktop"))
    })
}

/// Resolves the Public Desktop folder (`FOLDERID_PublicDesktop`).
pub fn default_public_desktop_dir() -> Option<PathBuf> {
    known_folder_path(&FOLDERID_PublicDesktop)
}

/// Resolves the current user's Start Menu Programs folder (`FOLDERID_Programs`).
pub fn default_user_start_menu_programs_dir() -> Option<PathBuf> {
    known_folder_path(&FOLDERID_Programs).or_else(|| {
        std::env::var_os("APPDATA")
            .map(|p| PathBuf::from(p).join(r"Microsoft\Windows\Start Menu\Programs"))
    })
}

/// Resolves the shared All Users Start Menu Programs folder (`FOLDERID_CommonPrograms`).
pub fn default_common_start_menu_programs_dir() -> Option<PathBuf> {
    known_folder_path(&FOLDERID_CommonPrograms).or_else(|| {
        std::env::var_os("ProgramData")
            .map(|p| PathBuf::from(p).join(r"Microsoft\Windows\Start Menu\Programs"))
    })
}

fn known_folder_path(folder_id: &GUID) -> Option<PathBuf> {
    // SAFETY: returned PWSTR is freed immediately via `OwnedCoTaskMem`.
    let pwstr = unsafe { SHGetKnownFolderPath(folder_id, KF_FLAG_DEFAULT, None) }.ok()?;
    let _mem = OwnedCoTaskMem(pwstr.0.cast());
    let path_str = unsafe { pwstr_to_string(pwstr.0) };
    if path_str.is_empty() {
        None
    } else {
        Some(PathBuf::from(path_str))
    }
}

/// Returns file last-write UTC time in .NET ticks (compatible with legacy icon cache keys & ledger).
pub fn file_mtime_dotnet_ticks(path: &Path) -> i64 {
    fs::metadata(path)
        .ok()
        .and_then(|m| m.modified().ok())
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| (d.as_nanos() / 100) as i64 + DOTNET_TICKS_UNIX_OFFSET)
        .unwrap_or(0)
}

/// Enumerates direct child subkey names under `root\subkey` (empty if key is missing/unreadable).
pub(crate) fn list_reg_subkeys(root: HKEY, subkey: &str) -> Vec<String> {
    let sub_w = HSTRING::from(subkey);
    let mut hkey = HKEY::default();
    // SAFETY: `hkey` is wrapped in `OwnedHKey` when open succeeds.
    if unsafe { RegOpenKeyExW(root, &sub_w, Some(0), KEY_READ, &mut hkey) } != ERROR_SUCCESS {
        return Vec::new();
    }
    let key = OwnedHKey(hkey);
    let mut out = Vec::new();
    let mut buf = [0u16; 260];
    let mut index = 0u32;
    loop {
        let mut name_len = buf.len() as u32;
        // SAFETY: `buf` is valid for `name_len` UTF-16 code units; optional output pointers are `None`.
        let status = unsafe {
            RegEnumKeyExW(
                key.0,
                index,
                Some(windows::core::PWSTR(buf.as_mut_ptr())),
                &mut name_len,
                None,
                None,
                None,
                None,
            )
        };
        if status != ERROR_SUCCESS {
            break;
        }
        let len = (name_len as usize).min(buf.len());
        let name = String::from_utf16_lossy(&buf[..len]);
        if !name.is_empty() {
            out.push(name);
        }
        index += 1;
    }
    out
}

/// Reads a `REG_SZ` or `REG_EXPAND_SZ` string value safely.
pub(crate) fn read_reg_string(root: HKEY, subkey: &str, value_name: Option<&str>) -> Option<String> {
    const MAX_REG_STRING_BYTES: u32 = 65_536;
    let sub_w = HSTRING::from(subkey);
    let mut hkey = HKEY::default();
    // SAFETY: `hkey` is wrapped in `OwnedHKey` when open succeeds.
    if unsafe { RegOpenKeyExW(root, &sub_w, Some(0), KEY_READ, &mut hkey) } != ERROR_SUCCESS {
        return None;
    }
    let key = OwnedHKey(hkey);
    let val_w = value_name.map(HSTRING::from);
    let name_ptr = val_w.as_ref().map_or(PCWSTR::null(), |s| PCWSTR(s.as_ptr()));
    let mut kind = REG_VALUE_TYPE::default();
    let mut byte_len = 0u32;
    if unsafe { RegQueryValueExW(key.0, name_ptr, None, Some(&mut kind), None, Some(&mut byte_len)) }
        != ERROR_SUCCESS
        || !matches!(kind, REG_SZ | REG_EXPAND_SZ)
        || byte_len == 0
        || byte_len > MAX_REG_STRING_BYTES
    {
        return None;
    }
    let mut buf = vec![0u16; (byte_len as usize).div_ceil(2)];
    let mut actual_len = (buf.len() * 2) as u32;
    if unsafe {
        RegQueryValueExW(
            key.0,
            name_ptr,
            None,
            Some(&mut kind),
            Some(buf.as_mut_ptr().cast()),
            Some(&mut actual_len),
        )
    } != ERROR_SUCCESS
        || !matches!(kind, REG_SZ | REG_EXPAND_SZ)
        || actual_len == 0
    {
        return None;
    }
    let units = (actual_len as usize / 2).min(buf.len());
    let raw = utf16_nul_to_string(&buf[..units]);
    if kind == REG_EXPAND_SZ {
        Some(expand_env_vars(&raw))
    } else {
        Some(raw)
    }
}

/// Reads a `REG_DWORD` value safely (`None` if key or value is absent).
pub(crate) fn read_reg_dword(root: HKEY, subkey: &str, value_name: &str) -> Option<u32> {
    let sub_w = HSTRING::from(subkey);
    let mut hkey = HKEY::default();
    if unsafe { RegOpenKeyExW(root, &sub_w, Some(0), KEY_READ, &mut hkey) } != ERROR_SUCCESS {
        return None;
    }
    let key = OwnedHKey(hkey);
    let val_w = HSTRING::from(value_name);
    let mut kind = REG_VALUE_TYPE::default();
    let mut data = 0u32;
    let mut size = std::mem::size_of::<u32>() as u32;
    if unsafe {
        RegQueryValueExW(
            key.0,
            &val_w,
            None,
            Some(&mut kind),
            Some((&raw mut data).cast()),
            Some(&mut size),
        )
    } != ERROR_SUCCESS
        || kind != REG_DWORD
    {
        return None;
    }
    Some(data)
}

/// Creates/opens `subkey` and sets a `REG_DWORD` value.
pub(crate) fn write_reg_dword(root: HKEY, subkey: &str, value_name: &str, value: u32) -> Result<()> {
    let sub_w = HSTRING::from(subkey);
    let mut hkey = HKEY::default();
    let err = unsafe {
        RegCreateKeyExW(
            root,
            &sub_w,
            Some(0),
            PCWSTR::null(),
            Default::default(),
            KEY_SET_VALUE | KEY_READ,
            None,
            &mut hkey,
            None,
        )
    };
    if err != ERROR_SUCCESS {
        anyhow::bail!("RegCreateKeyExW({subkey}) failed with code {}", err.0);
    }
    let key = OwnedHKey(hkey);
    let val_w = HSTRING::from(value_name);
    let bytes = value.to_le_bytes();
    let set_err = unsafe { RegSetValueExW(key.0, &val_w, Some(0), REG_DWORD, Some(&bytes)) };
    if set_err != ERROR_SUCCESS {
        anyhow::bail!(
            "RegSetValueExW({subkey}\\{value_name}) failed with code {}",
            set_err.0
        );
    }
    Ok(())
}

/// Creates/opens `subkey` and sets a `REG_SZ` string value (UTF-16 NUL-terminated).
pub(crate) fn write_reg_string(
    root: HKEY,
    subkey: &str,
    value_name: &str,
    value: &str,
) -> Result<()> {
    let sub_w = HSTRING::from(subkey);
    let mut hkey = HKEY::default();
    let err = unsafe {
        RegCreateKeyExW(
            root,
            &sub_w,
            Some(0),
            PCWSTR::null(),
            Default::default(),
            KEY_SET_VALUE | KEY_READ,
            None,
            &mut hkey,
            None,
        )
    };
    if err != ERROR_SUCCESS {
        anyhow::bail!("RegCreateKeyExW({subkey}) failed with code {}", err.0);
    }
    let key = OwnedHKey(hkey);
    let val_w = HSTRING::from(value_name);
    let mut bytes = Vec::with_capacity((value.len() + 1) * 2);
    for unit in value.encode_utf16().chain(std::iter::once(0u16)) {
        bytes.extend_from_slice(&unit.to_le_bytes());
    }
    let set_err = unsafe { RegSetValueExW(key.0, &val_w, Some(0), REG_SZ, Some(&bytes)) };
    if set_err != ERROR_SUCCESS {
        anyhow::bail!(
            "RegSetValueExW({subkey}\\{value_name}) failed with code {}",
            set_err.0
        );
    }
    Ok(())
}

/// Deletes a registry value if present (ignores missing key/value).
pub(crate) fn delete_reg_value(root: HKEY, subkey: &str, value_name: &str) -> Result<()> {
    let sub_w = HSTRING::from(subkey);
    let mut hkey = HKEY::default();
    if unsafe { RegOpenKeyExW(root, &sub_w, Some(0), KEY_SET_VALUE, &mut hkey) } != ERROR_SUCCESS {
        return Ok(());
    }
    let key = OwnedHKey(hkey);
    let val_w = HSTRING::from(value_name);
    let _ = unsafe { RegDeleteValueW(key.0, &val_w) };
    Ok(())
}

/// Read-only snapshot of legacy Rainmeter `Variables.inc` + `UserSettings.inc` scanner settings.
#[derive(Debug, Clone, Default)]
pub struct LegacyScanSettings {
    pub games_folder: Option<PathBuf>,
    pub extra_games_folders: Vec<PathBuf>,
    pub excluded_drives: Vec<String>,
    pub xxmi_launcher: Option<PathBuf>,
    pub desktop_tidy: bool,
    pub apps_auto_import: bool,
    pub game_favorite_limit: usize,
}

/// Reads legacy Rainmeter `@Resources/{Variables.inc,UserSettings.inc}` strictly read-only.
pub fn read_legacy_scan_settings(resources_dir: &Path) -> LegacyScanSettings {
    let mut map: BTreeMap<String, String> = BTreeMap::new();
    for file_name in ["Variables.inc", "UserSettings.inc"] {
        let p = resources_dir.join(file_name);
        let Ok(text) = fs::read_to_string(p) else {
            continue;
        };
        for line in text.lines() {
            let trimmed = line.trim_start_matches('\u{feff}').trim();
            if trimmed.is_empty() || trimmed.starts_with(';') || trimmed.starts_with('[') {
                continue;
            }
            if let Some((k, v)) = trimmed.split_once('=') {
                let key = k.trim();
                if !key.is_empty() {
                    let val = expand_env_vars(v.trim().trim_matches('"')).trim().to_string();
                    map.insert(key.to_ascii_lowercase(), val);
                }
            }
        }
    }

    let get = |k: &str| map.get(k).filter(|s| !s.is_empty()).cloned();
    let games_folder = get("gamesfolder").map(PathBuf::from);
    let extra_games_folders = get("gamesfolders")
        .map(|s| {
            s.split('|')
                .map(|p| p.trim().trim_matches('"'))
                .filter(|p| !p.is_empty())
                .map(PathBuf::from)
                .collect()
        })
        .unwrap_or_default();
    let excluded_drives = get("gamesexcludeddrives")
        .and_then(|s| slate_core::parse_excluded_drives(&s).ok())
        .unwrap_or_default();
    let xxmi_launcher = get("xxmilauncher").map(PathBuf::from);
    let desktop_tidy = get("desktoptidy").is_some_and(|v| v == "1");
    let apps_auto_import = get("appsautoimport").is_some_and(|v| v == "1");
    let game_favorite_limit = get("gamefavoritelimit")
        .and_then(|v| v.parse::<usize>().ok())
        .map(slate_core::clamp_favorite_limit)
        .unwrap_or(slate_core::GAME_DEFAULT_FAVORITE_LIMIT);

    LegacyScanSettings {
        games_folder,
        extra_games_folders,
        excluded_drives,
        xxmi_launcher,
        desktop_tidy,
        apps_auto_import,
        game_favorite_limit,
    }
}

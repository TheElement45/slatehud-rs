//! Native Apps Hub scanner, transactional auto-import rollback, `DesktopTidy`
//! (registry snapshot/toggle, folder attrs, Explorer refresh, startup re-apply),
//! and 128 px PNG icon extraction + GC.

use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result};
use slate_core::{
    APP_CATALOG_VERSION, AppCatalog, AppCategory, AppEntry, AppPrefEntry, AppsSourceMode,
    ImportLedger, app_icon_cache_hash, build_app_entries, default_cache_dir, default_data_dir,
    has_unsafe_shortcut_chars, is_allowed_app_target_ext, is_app_game_launcher_name,
    is_app_noise_name, is_apps_folder_target, is_eligible_app_url_target,
    is_excluded_app_target_exe, is_excluded_game_source, is_excluded_start_menu_subdir,
    is_excluded_start_menu_target_exe, is_noisy_store_app, is_packaged_store_aumid,
    is_start_menu_noise_name, is_uwp_appsfolder_target, load_game_catalog, load_manual_apps,
    merge_extra_app_entries, normalize_app_target_key, normalize_dir_key, ordered_app_favorites,
    parse_apps_preferences, parse_shortcuts_csv, parse_url_shortcut_ini, save_app_catalog,
    write_bytes_atomic,
};
use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::Storage::FileSystem::{
    FILE_ATTRIBUTE_HIDDEN, FILE_ATTRIBUTE_SYSTEM, FILE_FLAGS_AND_ATTRIBUTES, GetFileAttributesW,
    INVALID_FILE_ATTRIBUTES, SetFileAttributesW,
};
use windows::Win32::System::Registry::HKEY_CURRENT_USER;
use windows::Win32::UI::Shell::{
    BHID_EnumItems, CSIDL_DESKTOP, FOLDERID_AppsFolder, IEnumShellItems, IShellItem, IShellItem2,
    KF_FLAG_DEFAULT, SHCNE_UPDATEDIR, SHCNF_IDLIST, SHCNF_PATHW, SHChangeNotify,
    SHGetKnownFolderItem, SHGetSpecialFolderLocation, SIGDN_NORMALDISPLAY,
};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, FindWindowExW, FindWindowW, PostMessageW, WM_COMMAND,
};
use windows::core::{BOOL, HSTRING, Interface as _, PCWSTR, w};

use crate::icons::{
    ICON_CACHE_GC_MAX_AGE_SECS, OwnedPidl, ensure_fallback_icon, extract_icon_png_atomic,
    gc_icon_cache,
};
use crate::scanners::{
    LnkShortcutInfo, PKEY_APP_USER_MODEL_ID, default_common_start_menu_programs_dir,
    default_desktop_dir, default_public_desktop_dir, default_user_start_menu_programs_dir,
    delete_reg_value, file_mtime_dotnet_ticks, read_lnk_shortcut, read_reg_dword, write_reg_dword,
};
use crate::{ComInitGuard, OwnedCoTaskMem, pwstr_to_string, window_class_name};

const HIDE_DESKTOP_ICONS_ROOT: &str =
    r"Software\Microsoft\Windows\CurrentVersion\Explorer\HideDesktopIcons";
const DESKTOP_TIDY_SUBKEYS: &[&str] = &["NewStartPanel", "ClassicStartMenu"];
const DESKTOP_TIDY_GUIDS: &[&str] = &[
    "{20D04FE0-3AEA-1069-A2D8-08002B30309D}", // This PC
    "{645FF040-5081-101B-9F08-00AA002F954E}", // Recycle Bin
];
const IDM_REFRESH: usize = 0x7103;
const START_MENU_MAX_DEPTH: usize = 4;
const APPS_FOLDER_ENUM_CAP: usize = 1024;

/// Configuration for `scan_apps`.
#[derive(Debug, Clone)]
pub struct AppScanOptions {
    pub source_mode: AppsSourceMode,
    pub include_store: bool,
    pub auto_import: bool,
    pub desktop_tidy: bool,
    pub games_folder: PathBuf,
    pub extra_game_folders: Vec<PathBuf>,
    pub excluded_drives: Vec<String>,
    pub xxmi_launcher: Option<PathBuf>,
    pub user_desktop: Option<PathBuf>,
    pub public_desktop: Option<PathBuf>,
    pub apps_folder: Option<PathBuf>,
    pub user_start_menu_dir: Option<PathBuf>,
    pub common_start_menu_dir: Option<PathBuf>,
    pub icon_cache_dir: PathBuf,
    pub data_dir: PathBuf,
    pub cache_dir: PathBuf,
    pub shortcuts_csv_path: Option<PathBuf>,
    pub preferences_path: Option<PathBuf>,
    pub manual_apps_path: Option<PathBuf>,
    pub ledger_path: PathBuf,
    pub extract_icons: bool,
}

impl Default for AppScanOptions {
    fn default() -> Self {
        let cache_dir = default_cache_dir();
        let data_dir = default_data_dir();
        let user_desktop = default_desktop_dir();
        let apps_folder = user_desktop.as_ref().map(|d| d.join("Apps"));
        Self {
            source_mode: AppsSourceMode::Auto,
            include_store: true,
            auto_import: false,
            desktop_tidy: false,
            games_folder: PathBuf::from(r"C:\Games"),
            extra_game_folders: Vec::new(),
            excluded_drives: Vec::new(),
            xxmi_launcher: None,
            public_desktop: default_public_desktop_dir(),
            user_desktop,
            apps_folder,
            user_start_menu_dir: None,
            common_start_menu_dir: None,
            icon_cache_dir: cache_dir.join("AppIcons"),
            ledger_path: cache_dir.join("apps-import.txt"),
            data_dir,
            cache_dir,
            shortcuts_csv_path: None,
            preferences_path: None,
            manual_apps_path: None,
            extract_icons: true,
        }
    }
}

/// Summary returned by `scan_apps`.
#[derive(Debug, Clone)]
pub struct AppScanReport {
    pub apps: Vec<AppEntry>,
    pub shortcut_folder: PathBuf,
    pub favorite_keys: Vec<String>,
    pub counts_by_category: BTreeMap<AppCategory, usize>,
    pub imported_count: usize,
    pub rolled_back: bool,
    pub icon_hits: usize,
    pub icon_fallbacks: usize,
    pub icon_cache_dir: PathBuf,
    pub warnings: Vec<String>,
    pub elapsed_ms: u128,
}

/// Runs the native Apps Hub scan, optional transactional auto-import, Start Menu discovery
/// (governed by `AppsSourceMode`), manual apps merge (`apps-manual.json`), 128 px icon extraction,
/// and cache GC.
pub fn scan_apps(opts: &AppScanOptions) -> Result<AppScanReport> {
    let start = Instant::now();
    let mut warnings = Vec::new();

    let user_desktop = opts.user_desktop.clone().or_else(default_desktop_dir);
    let public_desktop = opts.public_desktop.clone().or_else(default_public_desktop_dir);
    let apps_folder = opts
        .apps_folder
        .clone()
        .or_else(|| user_desktop.as_ref().map(|d| d.join("Apps")))
        .unwrap_or_else(|| PathBuf::from(r"C:\Users\Public\Desktop\Apps"));
    let user_start_menu = opts
        .user_start_menu_dir
        .clone()
        .or_else(default_user_start_menu_programs_dir);
    let common_start_menu = opts
        .common_start_menu_dir
        .clone()
        .or_else(default_common_start_menu_programs_dir);

    let mut copied_shortcuts: Vec<PathBuf> = Vec::new();
    let mut pending_ledger: Option<ImportLedger> = None;
    let mut created_apps_dir = false;

    if opts.auto_import && opts.source_mode != AppsSourceMode::StartMenu {
        match run_auto_import(opts, user_desktop.as_deref(), public_desktop.as_deref(), &apps_folder) {
            Ok((copied, ledger, created_dir, mut import_warnings)) => {
                copied_shortcuts = copied;
                pending_ledger = ledger;
                created_apps_dir = created_dir;
                warnings.append(&mut import_warnings);
            }
            Err(err) => {
                warnings.push(format!("auto-import error: {err:#}"));
            }
        }
    }

    let has_curated_apps = has_shortcut_files(&apps_folder)
        || opts.shortcuts_csv_path.as_ref().is_some_and(|p| p.is_file());
    let (scan_apps_folder, scan_start_menu) = match opts.source_mode {
        AppsSourceMode::Auto => {
            if has_curated_apps {
                (true, false)
            } else {
                (false, true)
            }
        }
        AppsSourceMode::StartMenu => (false, true),
        AppsSourceMode::AppsFolder => (true, false),
        AppsSourceMode::Both => (true, true),
    };

    let configured_rows = if scan_apps_folder
        && let Some(csv_path) = &opts.shortcuts_csv_path
        && csv_path.is_file()
    {
        match fs::read_to_string(csv_path)
            .map_err(anyhow::Error::from)
            .and_then(|t| parse_shortcuts_csv(&t))
        {
            Ok(rows) => rows,
            Err(err) => {
                warnings.push(format!("Shortcuts.csv skipped: {err:#}"));
                Vec::new()
            }
        }
    } else {
        Vec::new()
    };

    let prefs: Vec<AppPrefEntry> = if let Some(pref_path) = &opts.preferences_path
        && pref_path.is_file()
    {
        fs::read_to_string(pref_path)
            .map(|t| parse_apps_preferences(&t))
            .unwrap_or_default()
    } else {
        Vec::new()
    };

    let mut apps = if scan_apps_folder {
        // Precedence: public desktop < user desktop < Desktop\Apps (later wins).
        let mut links: BTreeMap<String, PathBuf> = BTreeMap::new();
        for dir in [
            public_desktop.as_deref(),
            user_desktop.as_deref(),
            Some(apps_folder.as_path()),
        ]
        .into_iter()
        .flatten()
        {
            if !dir.is_dir() {
                continue;
            }
            let Ok(rd) = fs::read_dir(dir) else {
                continue;
            };
            let mut entries: Vec<PathBuf> = rd.flatten().map(|e| e.path()).collect();
            entries.sort_by_key(|p| p.file_name().map(|n| n.to_string_lossy().to_ascii_lowercase()));
            for path in entries {
                if !path.is_file() {
                    continue;
                }
                let ext = path
                    .extension()
                    .and_then(|e| e.to_str())
                    .map(|e| e.to_ascii_lowercase());
                if !matches!(ext.as_deref(), Some("lnk") | Some("url")) {
                    continue;
                }
                if let Some(stem) = path.file_stem().and_then(|s| s.to_str()) {
                    links.insert(stem.to_string(), path);
                }
            }
        }
        build_app_entries(&links, &configured_rows, &prefs, &apps_folder)
    } else {
        Vec::new()
    };

    let discovered_links = if scan_start_menu {
        let mut seen_stems: HashSet<String> = apps
            .iter()
            .map(|a| a.name.to_ascii_lowercase())
            .collect();
        let mut seen_targets: HashSet<String> = HashSet::new();
        for app in &apps {
            if let Some(tk) = shortcut_target_dedup_key(&app.path) {
                seen_targets.insert(tk);
            }
        }

        let mut links = scan_start_menu_shortcuts(
            opts,
            user_start_menu.as_deref(),
            common_start_menu.as_deref(),
            user_desktop.as_deref(),
            public_desktop.as_deref(),
            &mut seen_stems,
            &mut seen_targets,
            &mut warnings,
        );

        if opts.include_store {
            // Skip known Xbox/MS Store games already present in the cached Game Hub catalog
            // without running any cross-scanner crawling or blocking I/O.
            if let Ok(Some(games_cat)) = load_game_catalog(&opts.data_dir.join("games-catalog.json"))
            {
                for g in &games_cat.games {
                    if is_apps_folder_target(&g.path) {
                        seen_targets.insert(g.path.trim().to_ascii_lowercase());
                    }
                }
            }
            let store_links =
                scan_apps_folder_com(&mut seen_stems, &mut seen_targets, &mut warnings);
            links.extend(store_links);
        }
        links
    } else {
        Vec::new()
    };

    let manual_path = opts
        .manual_apps_path
        .clone()
        .unwrap_or_else(|| opts.data_dir.join("apps-manual.json"));
    let manual_entries = match load_manual_apps(&manual_path) {
        Ok(list) => list,
        Err(err) => {
            warnings.push(format!("apps-manual.json skipped: {err:#}"));
            Vec::new()
        }
    };

    if !discovered_links.is_empty() || !manual_entries.is_empty() {
        merge_extra_app_entries(&mut apps, &discovered_links, &manual_entries, &prefs);
    }

    let effective_shortcut_folder = if !scan_apps_folder && scan_start_menu {
        user_start_menu
            .filter(|p| p.is_dir())
            .or_else(|| common_start_menu.filter(|p| p.is_dir()))
            .unwrap_or_else(|| apps_folder.clone())
    } else {
        apps_folder.clone()
    };

    // Icon extraction & cache GC.
    let mut icon_hits = 0usize;
    let mut icon_fallbacks = 0usize;
    let mut active_icons: HashSet<String> = HashSet::new();

    if opts.extract_icons {
        let fallback = match ensure_fallback_icon(&opts.icon_cache_dir) {
            Ok(p) => Some(p),
            Err(err) => {
                warnings.push(format!("fallback icon failed: {err:#}"));
                None
            }
        };

        for app in &mut apps {
            let (resolved_path, is_fallback) =
                resolve_and_cache_app_icon(&app.path, &opts.icon_cache_dir, fallback.as_deref(), &mut warnings);
            if let Some(ref p) = resolved_path
                && !is_fallback
                && let Some(name) = p.file_name().and_then(|n| n.to_str())
            {
                active_icons.insert(name.to_ascii_lowercase());
            }
            if is_fallback {
                icon_fallbacks += 1;
            } else {
                icon_hits += 1;
            }
            app.icon_path = resolved_path;
            app.icon_is_fallback = is_fallback;
        }

        let _ = gc_icon_cache(
            &opts.icon_cache_dir,
            &active_icons,
            Duration::from_secs(ICON_CACHE_GC_MAX_AGE_SECS),
        );
    }

    let catalog = AppCatalog {
        version: APP_CATALOG_VERSION,
        shortcut_folder: effective_shortcut_folder.clone(),
        warnings: warnings.len(),
        apps: apps.clone(),
    };
    let catalog_path = opts.data_dir.join("apps-catalog.json");

    // Mandatory transactional rollback: if catalog publish fails, remove shortcuts copied during this run.
    if let Err(err) = save_app_catalog(&catalog_path, &catalog) {
        let mut did_rollback = false;
        if !copied_shortcuts.is_empty() {
            rollback_copied_shortcuts(&copied_shortcuts);
            if created_apps_dir {
                let _ = fs::remove_dir(&apps_folder);
            }
            did_rollback = true;
        }
        return Err(err).with_context(|| {
            if did_rollback {
                "publishing apps-catalog.json (auto-import rolled back)"
            } else {
                "publishing apps-catalog.json"
            }
        });
    }

    if let Some(ledger) = pending_ledger
        && let Err(err) = ledger.save_atomic(&opts.ledger_path)
    {
        warnings.push(format!("saving apps-import.txt ledger failed: {err:#}"));
    }

    let mut counts_by_category: BTreeMap<AppCategory, usize> = BTreeMap::new();
    for &cat in AppCategory::ALL {
        counts_by_category.insert(cat, 0);
    }
    for app in &apps {
        if !app.hidden {
            *counts_by_category.entry(app.category).or_insert(0) += 1;
        }
    }
    let favorite_keys: Vec<String> = ordered_app_favorites(&apps)
        .into_iter()
        .map(|a| a.key.clone())
        .collect();

    Ok(AppScanReport {
        apps,
        shortcut_folder: effective_shortcut_folder,
        favorite_keys,
        counts_by_category,
        imported_count: copied_shortcuts.len(),
        rolled_back: false,
        icon_hits,
        icon_fallbacks,
        icon_cache_dir: opts.icon_cache_dir.clone(),
        warnings,
        elapsed_ms: start.elapsed().as_millis(),
    })
}

/// Removes any shortcuts copied during a failed auto-import run (best-effort rollback).
pub fn rollback_copied_shortcuts(copied: &[PathBuf]) {
    for path in copied {
        if path.is_file() {
            let _ = fs::remove_file(path);
        }
    }
}

fn is_explorer_exe(target: &str) -> bool {
    Path::new(target.trim().trim_matches('"'))
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.eq_ignore_ascii_case("explorer.exe"))
}

/// Extracts a `shell:AppsFolder\<id>` target from `explorer.exe` shortcut arguments.
/// Handles quoted/unquoted paths, mixed casing, and trailing CLI flags (` -...` / ` /...`).
pub(crate) fn extract_uwp_appsfolder_arg(arguments: &str) -> Option<String> {
    let trimmed = arguments.trim();
    if trimmed.is_empty() {
        return None;
    }
    let lower = trimmed.to_ascii_lowercase();
    let needle = "shell:appsfolder\\";
    let start = lower.find(needle)?;
    let rest = &trimmed[start..];
    let quoted = start > 0 && trimmed.as_bytes()[start - 1] == b'"';
    let raw_uri = if quoted {
        rest.split_once('"').map_or(rest, |(u, _)| u)
    } else {
        let mut end = rest.len();
        let bytes = rest.as_bytes();
        for i in 0..bytes.len().saturating_sub(1) {
            if bytes[i].is_ascii_whitespace() && matches!(bytes[i + 1], b'-' | b'/') {
                end = i;
                break;
            }
        }
        rest[..end].trim_end_matches('"').trim_end()
    };
    let suffix = raw_uri.get(needle.len()..)?.trim();
    if suffix.is_empty() {
        return None;
    }
    Some(format!("shell:AppsFolder\\{suffix}"))
}

pub(crate) fn resolve_lnk_icon_source(info: &LnkShortcutInfo) -> (String, i32) {
    if !info.icon_location.is_empty() {
        return (info.icon_location.clone(), info.icon_index);
    }
    let target = info.target_path.trim().trim_matches('"');
    if !target.is_empty() {
        if is_explorer_exe(target)
            && let Some(apps_uri) = extract_uwp_appsfolder_arg(&info.arguments)
        {
            return (apps_uri, 0);
        }
        return (info.target_path.clone(), info.icon_index);
    }
    if is_uwp_appsfolder_target(&info.target_parsing_path) {
        let s = if info
            .target_parsing_path
            .get(..17)
            .is_some_and(|p| p.eq_ignore_ascii_case("shell:AppsFolder\\"))
        {
            info.target_parsing_path.clone()
        } else {
            format!("shell:AppsFolder\\{}", info.target_parsing_path)
        };
        return (s, 0);
    }
    (String::new(), 0)
}

fn has_shortcut_files(dir: &Path) -> bool {
    let Ok(rd) = fs::read_dir(dir) else {
        return false;
    };
    for entry in rd.flatten() {
        let path = entry.path();
        if path.is_file()
            && path
                .extension()
                .and_then(|e| e.to_str())
                .is_some_and(|e| e.eq_ignore_ascii_case("lnk") || e.eq_ignore_ascii_case("url"))
        {
            return true;
        }
    }
    false
}

fn shortcut_target_dedup_key(path: &Path) -> Option<String> {
    let raw = path.to_string_lossy();
    if is_apps_folder_target(&raw) {
        return Some(raw.trim().to_ascii_lowercase());
    }
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase())
        .unwrap_or_default();
    if ext == "lnk" {
        let info = read_lnk_shortcut(path).ok()?;
        let target = info.target_path.trim().trim_matches('"');
        if target.is_empty() {
            if is_uwp_appsfolder_target(&info.target_parsing_path) {
                let s = if info
                    .target_parsing_path
                    .get(..17)
                    .is_some_and(|p| p.eq_ignore_ascii_case("shell:AppsFolder\\"))
                {
                    info.target_parsing_path.to_ascii_lowercase()
                } else {
                    format!(
                        "shell:appsfolder\\{}",
                        info.target_parsing_path.trim().to_ascii_lowercase()
                    )
                };
                return Some(s);
            }
            return None;
        }
        if is_apps_folder_target(target) {
            return Some(target.trim().to_ascii_lowercase());
        }
        if is_explorer_exe(target)
            && let Some(uri) = extract_uwp_appsfolder_arg(&info.arguments)
        {
            return Some(uri.to_ascii_lowercase());
        }
        let norm_target = normalize_app_target_key(Path::new(target));
        let norm_args = info.arguments.trim().to_ascii_lowercase();
        Some(format!("{norm_target}|{norm_args}"))
    } else if ext == "url" {
        let ini = fs::read_to_string(path).ok()?;
        let parsed = parse_url_shortcut_ini(&ini);
        let url = parsed.url.trim().to_ascii_lowercase();
        (!url.is_empty()).then_some(url)
    } else {
        None
    }
}

fn is_obvious_store_game_aumid(aumid: &str) -> bool {
    aumid.split_once('!').is_some_and(|(_, app_id)| {
        let lower = app_id.trim().to_ascii_lowercase();
        lower == "game"
            || lower.ends_with("clientshipping")
            || lower.ends_with("win64shipping")
            || lower.ends_with("-win64-shipping")
    })
}

/// Enumerates packaged Store/MSIX/UWP apps natively via COM (`FOLDERID_AppsFolder`),
/// running strictly off the GPUI UI thread inside `scan_apps`.
fn scan_apps_folder_com(
    seen_stems: &mut HashSet<String>,
    seen_targets: &mut HashSet<String>,
    warnings: &mut Vec<String>,
) -> Vec<(String, PathBuf)> {
    let _com = ComInitGuard::init_sta();

    // SAFETY: `ComInitGuard::init_sta()` initialized COM (or observed an existing apartment
    // without calling `CoUninitialize` on `RPC_E_CHANGED_MODE`). COM smart pointers release on drop.
    let folder_item: IShellItem =
        match unsafe { SHGetKnownFolderItem(&FOLDERID_AppsFolder, KF_FLAG_DEFAULT, None) } {
            Ok(item) => item,
            Err(err) => {
                warnings.push(format!("FOLDERID_AppsFolder lookup failed: {err}"));
                return Vec::new();
            }
        };

    let enumerator: IEnumShellItems =
        match unsafe { folder_item.BindToHandler(None, &BHID_EnumItems) } {
            Ok(e) => e,
            Err(err) => {
                warnings.push(format!("FOLDERID_AppsFolder BindToHandler failed: {err}"));
                return Vec::new();
            }
        };

    let mut out = Vec::new();
    let mut batch: [Option<IShellItem>; 16] = Default::default();
    let mut enumerated = 0usize;

    loop {
        if enumerated >= APPS_FOLDER_ENUM_CAP {
            break;
        }
        let mut fetched = 0u32;
        // SAFETY: `batch` holds empty `Option<IShellItem>` slots; COM populates `fetched` entries
        // which are taken and released automatically.
        let hr = unsafe { enumerator.Next(&mut batch, Some(&mut fetched)) };
        if hr.is_err() || fetched == 0 {
            break;
        }
        let count = (fetched as usize).min(batch.len());
        for slot in batch.iter_mut().take(count) {
            let Some(item) = slot.take() else {
                continue;
            };
            enumerated += 1;
            if enumerated > APPS_FOLDER_ENUM_CAP {
                break;
            }

            let Ok(item2) = item.cast::<IShellItem2>() else {
                continue;
            };
            // `IShellItem2::GetString` reads `PKEY_AppUserModel_ID` directly as `PWSTR`
            // without requiring `Win32_System_Variant`.
            let Ok(raw_aumid) = (unsafe { item2.GetString(&PKEY_APP_USER_MODEL_ID) }) else {
                continue;
            };
            let aumid = {
                let _mem = OwnedCoTaskMem(raw_aumid.0.cast());
                // SAFETY: COM-allocated NUL-terminated UTF-16 string freed by `_mem`.
                unsafe { pwstr_to_string(raw_aumid.0) }
            };
            let aumid_trim = aumid.trim();
            if !is_packaged_store_aumid(aumid_trim) || is_obvious_store_game_aumid(aumid_trim) {
                continue;
            }

            let Ok(raw_name) = (unsafe { item.GetDisplayName(SIGDN_NORMALDISPLAY) }) else {
                continue;
            };
            let display_name = {
                let _mem = OwnedCoTaskMem(raw_name.0.cast());
                // SAFETY: COM-allocated NUL-terminated UTF-16 string freed by `_mem`.
                unsafe { pwstr_to_string(raw_name.0) }
            };
            let name_trim = display_name.trim();
            if is_noisy_store_app(aumid_trim, name_trim) {
                continue;
            }

            let target = format!("shell:AppsFolder\\{aumid_trim}");
            let target_key = target.to_ascii_lowercase();
            let stem_key = name_trim.to_ascii_lowercase();

            if seen_stems.contains(&stem_key) || seen_targets.contains(&target_key) {
                continue;
            }
            seen_stems.insert(stem_key);
            seen_targets.insert(target_key);
            out.push((name_trim.to_string(), PathBuf::from(target)));
        }
    }

    out
}

fn build_no_probe_dirs(
    user_desktop: Option<&Path>,
    public_desktop: Option<&Path>,
) -> (HashSet<String>, Option<String>) {
    let mut no_probe_exact: HashSet<String> = HashSet::new();
    for var in ["ProgramFiles", "ProgramFiles(x86)", "LOCALAPPDATA", "USERPROFILE"] {
        if let Some(v) = std::env::var_os(var) {
            no_probe_exact.insert(normalize_dir_key(Path::new(&v)));
        }
    }
    if let Some(d) = user_desktop {
        no_probe_exact.insert(normalize_dir_key(d));
    }
    if let Some(d) = public_desktop {
        no_probe_exact.insert(normalize_dir_key(d));
    }
    let windir_norm = std::env::var_os("WINDIR").map(|w| normalize_dir_key(Path::new(&w)));
    (no_probe_exact, windir_norm)
}

#[allow(clippy::too_many_arguments)]
fn scan_start_menu_shortcuts(
    opts: &AppScanOptions,
    user_start_menu: Option<&Path>,
    common_start_menu: Option<&Path>,
    user_desktop: Option<&Path>,
    public_desktop: Option<&Path>,
    seen_stems: &mut HashSet<String>,
    seen_targets: &mut HashSet<String>,
    warnings: &mut Vec<String>,
) -> Vec<(String, PathBuf)> {
    let mut game_roots: Vec<String> = Vec::new();
    game_roots.push(opts.games_folder.to_string_lossy().into_owned());
    for extra in &opts.extra_game_folders {
        game_roots.push(extra.to_string_lossy().into_owned());
    }
    let (no_probe_exact, windir_norm) = build_no_probe_dirs(user_desktop, public_desktop);
    let xxmi_str = opts
        .xxmi_launcher
        .as_ref()
        .map(|p| p.to_string_lossy().into_owned());

    let mut collected = Vec::new();
    // User Start Menu takes precedence over All Users Start Menu.
    for root in [user_start_menu, common_start_menu].into_iter().flatten() {
        if !root.is_dir() {
            continue;
        }
        collect_start_menu_dir(
            root,
            root,
            0,
            opts,
            &game_roots,
            xxmi_str.as_deref(),
            &no_probe_exact,
            windir_norm.as_deref(),
            seen_stems,
            seen_targets,
            &mut collected,
            warnings,
        );
    }
    collected
}

#[allow(clippy::too_many_arguments)]
fn collect_start_menu_dir(
    root: &Path,
    dir: &Path,
    depth: usize,
    opts: &AppScanOptions,
    game_roots: &[String],
    xxmi_str: Option<&str>,
    no_probe_exact: &HashSet<String>,
    windir_norm: Option<&str>,
    seen_stems: &mut HashSet<String>,
    seen_targets: &mut HashSet<String>,
    out: &mut Vec<(String, PathBuf)>,
    warnings: &mut Vec<String>,
) {
    let Ok(rd) = fs::read_dir(dir) else {
        return;
    };
    let mut entries: Vec<(std::fs::FileType, PathBuf)> = rd
        .flatten()
        .filter_map(|e| e.file_type().ok().map(|ft| (ft, e.path())))
        .collect();
    entries.sort_by_key(|(_, p)| p.file_name().map(|n| n.to_string_lossy().to_ascii_lowercase()));

    for (ft, path) in entries {
        if ft.is_dir() {
            if depth >= START_MENU_MAX_DEPTH {
                continue;
            }
            if let Some(dir_name) = path.file_name().and_then(|n| n.to_str())
                && is_excluded_start_menu_subdir(dir_name)
            {
                continue;
            }
            collect_start_menu_dir(
                root,
                &path,
                depth + 1,
                opts,
                game_roots,
                xxmi_str,
                no_probe_exact,
                windir_norm,
                seen_stems,
                seen_targets,
                out,
                warnings,
            );
            continue;
        }
        if !ft.is_file() {
            continue;
        }
        let ext = path
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| e.to_ascii_lowercase())
            .unwrap_or_default();
        if ext != "lnk" && ext != "url" {
            continue;
        }
        let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
            continue;
        };
        let rel_dir = dir
            .strip_prefix(root)
            .map(|r| r.to_string_lossy().into_owned())
            .unwrap_or_default();
        if has_unsafe_shortcut_chars(stem) || is_start_menu_noise_name(stem, &rel_dir) {
            continue;
        }
        let stem_lower = stem.to_ascii_lowercase();
        if seen_stems.contains(&stem_lower) {
            continue;
        }

        let target_key = if ext == "lnk" {
            match read_lnk_shortcut(&path) {
                Ok(info) => {
                    let target = info.target_path.trim().trim_matches('"');
                    if target.is_empty() {
                        if is_uwp_appsfolder_target(&info.target_parsing_path) {
                            let s = if info
                                .target_parsing_path
                                .get(..17)
                                .is_some_and(|p| p.eq_ignore_ascii_case("shell:AppsFolder\\"))
                            {
                                info.target_parsing_path.to_ascii_lowercase()
                            } else {
                                format!(
                                    "shell:appsfolder\\{}",
                                    info.target_parsing_path.trim().to_ascii_lowercase()
                                )
                            };
                            Some(s)
                        } else {
                            None
                        }
                    } else if is_explorer_exe(target) {
                        extract_uwp_appsfolder_arg(&info.arguments)
                            .map(|u| u.to_ascii_lowercase())
                    } else {
                        let target_path = Path::new(target);
                        if target.starts_with(r"\\")
                            || is_excluded_game_source(target_path, &opts.excluded_drives)
                            || target_path.is_dir()
                            || !target_path.is_file()
                            || !is_allowed_app_target_ext(target)
                            || is_excluded_start_menu_target_exe(target, xxmi_str)
                            || is_excluded_game_source(target_path, game_roots)
                        {
                            None
                        } else if target_path
                            .parent()
                            .is_some_and(|p| has_game_marker_in_parent(p, no_probe_exact, windir_norm))
                        {
                            None
                        } else {
                            Some(format!(
                                "{}|{}",
                                normalize_app_target_key(target_path),
                                info.arguments.trim().to_ascii_lowercase()
                            ))
                        }
                    }
                }
                Err(err) => {
                    warnings.push(format!("start menu .lnk '{}': {err:#}", path.display()));
                    None
                }
            }
        } else {
            let text = fs::read_to_string(&path).unwrap_or_default();
            let parsed = parse_url_shortcut_ini(&text);
            if is_eligible_app_url_target(&parsed.url) {
                Some(parsed.url.trim().to_ascii_lowercase())
            } else {
                None
            }
        };

        let Some(tk) = target_key else {
            continue;
        };
        if !seen_targets.insert(tk) {
            continue;
        }
        seen_stems.insert(stem_lower);
        out.push((stem.to_string(), path));
    }
}

fn resolve_and_cache_app_icon(
    shortcut_path: &Path,
    icon_cache_dir: &Path,
    fallback: Option<&Path>,
    warnings: &mut Vec<String>,
) -> (Option<PathBuf>, bool) {
    let raw_target = shortcut_path.to_string_lossy();
    if is_apps_folder_target(&raw_target) {
        let target_path = raw_target.trim();
        let hash = app_icon_cache_hash(target_path, target_path, 0, 0);
        let candidate = icon_cache_dir.join(format!("{hash}.png"));
        if candidate.is_file() {
            return (Some(candidate), false);
        }
        return match extract_icon_png_atomic(None, target_path, 0, &candidate) {
            Ok(true) if candidate.is_file() => (Some(candidate), false),
            Ok(_) => (fallback.map(Path::to_path_buf), true),
            Err(err) => {
                warnings.push(format!("icon extract '{target_path}': {err:#}"));
                (fallback.map(Path::to_path_buf), true)
            }
        };
    }

    let ext = shortcut_path
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase())
        .unwrap_or_default();

    let (source, icon_index) = if ext == "lnk" {
        match read_lnk_shortcut(shortcut_path) {
            Ok(info) => resolve_lnk_icon_source(&info),
            Err(err) => {
                warnings.push(format!("reading .lnk '{}': {err:#}", shortcut_path.display()));
                (String::new(), 0)
            }
        }
    } else if ext == "url" {
        let ini = fs::read_to_string(shortcut_path).unwrap_or_default();
        let parsed = parse_url_shortcut_ini(&ini);
        (parsed.icon_file, parsed.icon_index)
    } else if ext == "exe" {
        (shortcut_path.to_string_lossy().into_owned(), 0)
    } else {
        (String::new(), 0)
    };

    let src_path = Path::new(&source);
    let stamp = if !source.is_empty() && src_path.is_file() {
        file_mtime_dotnet_ticks(src_path)
    } else {
        file_mtime_dotnet_ticks(shortcut_path)
    };
    let hash = app_icon_cache_hash(&shortcut_path.to_string_lossy(), &source, icon_index, stamp);
    let candidate = icon_cache_dir.join(format!("{hash}.png"));
    if candidate.is_file() {
        return (Some(candidate), false);
    }

    match extract_icon_png_atomic(Some(shortcut_path), &source, icon_index, &candidate) {
        Ok(true) if candidate.is_file() => (Some(candidate), false),
        Ok(_) => (fallback.map(Path::to_path_buf), true),
        Err(err) => {
            warnings.push(format!("icon extract '{}': {err:#}", shortcut_path.display()));
            (fallback.map(Path::to_path_buf), true)
        }
    }
}

fn run_auto_import(
    opts: &AppScanOptions,
    user_desktop: Option<&Path>,
    public_desktop: Option<&Path>,
    dest: &Path,
) -> Result<(Vec<PathBuf>, Option<ImportLedger>, bool, Vec<String>)> {
    let mut warnings = Vec::new();
    let mut copied = Vec::new();
    let mut ledger = ImportLedger::load(&opts.ledger_path);
    let mut ledger_dirty = false;
    let mut created_dir = false;

    let dest_norm = normalize_dir_key(dest);
    let mut game_roots: Vec<String> = Vec::new();
    game_roots.push(opts.games_folder.to_string_lossy().into_owned());
    for extra in &opts.extra_game_folders {
        game_roots.push(extra.to_string_lossy().into_owned());
    }

    let (no_probe_exact, windir_norm) = build_no_probe_dirs(user_desktop, public_desktop);
    let xxmi_str = opts
        .xxmi_launcher
        .as_ref()
        .map(|p| p.to_string_lossy().into_owned());

    let mut seen_base_names: HashSet<String> = HashSet::new();
    let mut candidates: Vec<PathBuf> = Vec::new();
    for src_dir in [user_desktop, public_desktop].into_iter().flatten() {
        if !src_dir.is_dir() || normalize_dir_key(src_dir) == dest_norm {
            continue;
        }
        let Ok(rd) = fs::read_dir(src_dir) else {
            continue;
        };
        let mut files: Vec<PathBuf> = rd.flatten().map(|e| e.path()).collect();
        files.sort_by_key(|p| p.file_name().map(|n| n.to_string_lossy().to_ascii_lowercase()));
        for file in files {
            if !file.is_file() {
                continue;
            }
            let ext = file
                .extension()
                .and_then(|e| e.to_str())
                .map(|e| e.to_ascii_lowercase())
                .unwrap_or_default();
            if ext != "lnk" && ext != "url" {
                continue;
            }
            let Some(stem) = file.file_stem().and_then(|s| s.to_str()) else {
                continue;
            };
            if seen_base_names.insert(stem.to_ascii_lowercase()) {
                candidates.push(file);
            }
        }
    }

    for src in candidates {
        let Some(file_name) = src.file_name() else {
            continue;
        };
        let Some(stem) = src.file_stem().and_then(|s| s.to_str()) else {
            continue;
        };
        if has_unsafe_shortcut_chars(stem)
            || is_app_noise_name(stem)
            || is_app_game_launcher_name(stem)
        {
            continue;
        }
        if dest.join(format!("{stem}.lnk")).exists() || dest.join(format!("{stem}.url")).exists() {
            continue;
        }
        let Ok(meta) = fs::metadata(&src) else {
            continue;
        };
        if meta.len() == 0 {
            continue;
        }
        let mtime_ticks = file_mtime_dotnet_ticks(&src);
        let src_str = src.to_string_lossy();
        if ledger.matches(&src_str, meta.len(), mtime_ticks) {
            continue;
        }

        let ext = src
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| e.to_ascii_lowercase())
            .unwrap_or_default();

        let eligible = if ext == "lnk" {
            match read_lnk_shortcut(&src) {
                Ok(info) => {
                    let target = info.target_path.trim().trim_matches('"');
                    if target.is_empty() {
                        is_uwp_appsfolder_target(&info.target_parsing_path)
                    } else if target
                        .get(..17)
                        .is_some_and(|p| p.eq_ignore_ascii_case("shell:AppsFolder\\"))
                    {
                        true
                    } else if is_explorer_exe(target) {
                        extract_uwp_appsfolder_arg(&info.arguments).is_some()
                    } else {
                        let target_path = Path::new(target);
                        if target.starts_with(r"\\")
                            || is_excluded_game_source(target_path, &opts.excluded_drives)
                        {
                            false
                        } else if target_path.is_dir() || !is_allowed_app_target_ext(target) {
                            false
                        } else if is_excluded_app_target_exe(target, xxmi_str.as_deref())
                            || is_excluded_game_source(target_path, &game_roots)
                        {
                            false
                        } else if let Some(parent) = target_path.parent() {
                            !has_game_marker_in_parent(parent, &no_probe_exact, windir_norm.as_deref())
                        } else {
                            true
                        }
                    }
                }
                Err(err) => {
                    warnings.push(format!("auto-import .lnk '{}': {err:#}", src.display()));
                    false
                }
            }
        } else {
            let text = fs::read_to_string(&src).unwrap_or_default();
            let parsed = parse_url_shortcut_ini(&text);
            is_eligible_app_url_target(&parsed.url)
        };

        if !eligible {
            continue;
        }

        if !dest.exists() {
            fs::create_dir_all(dest)
                .with_context(|| format!("creating {}", dest.display()))?;
            created_dir = true;
            if opts.desktop_tidy {
                let _ = set_hidden_system_attr(dest, true);
            }
        }

        let dst_path = dest.join(file_name);
        let bytes = match fs::read(&src) {
            Ok(b) if !b.is_empty() => b,
            _ => {
                warnings.push(format!("auto-import skipped unreadable '{}'", src.display()));
                continue;
            }
        };
        if let Err(err) = write_bytes_atomic(&dst_path, &bytes) {
            warnings.push(format!("auto-import copy failed '{}': {err:#}", src.display()));
            continue;
        }
        copied.push(dst_path);
        ledger.insert(&src_str, meta.len(), mtime_ticks);
        ledger_dirty = true;
    }

    Ok((
        copied,
        if ledger_dirty { Some(ledger) } else { None },
        created_dir,
        warnings,
    ))
}

fn has_game_marker_in_parent(
    parent: &Path,
    no_probe_exact: &HashSet<String>,
    windir_norm: Option<&str>,
) -> bool {
    let norm = normalize_dir_key(parent);
    if norm.len() <= 3 || no_probe_exact.contains(&norm) {
        return false;
    }
    if let Some(wd) = windir_norm
        && (norm == wd || norm.strip_prefix(wd).is_some_and(|r| r.starts_with('\\')))
    {
        return false;
    }
    if !parent.is_dir() {
        return false;
    }
    if parent.join("steam_appid.txt").is_file() {
        return true;
    }
    if let Ok(rd) = fs::read_dir(parent) {
        for entry in rd.flatten() {
            let name = entry.file_name().to_string_lossy().to_ascii_lowercase();
            let p = entry.path();
            if p.is_dir() && name.ends_with("_data") {
                return true;
            }
            if p.is_file() && name.ends_with("-win64-shipping.exe") {
                return true;
            }
        }
    }
    false
}

// ---------------------------------------------------------------------------
// DesktopTidy (HKCU HideDesktopIcons snapshot/toggle + folder attrs + Explorer refresh)
// ---------------------------------------------------------------------------

/// Applies `DesktopTidy` (`hide = true` snapshots & hides the 4 icons + `Desktop\Apps`/`Games`;
/// `hide = false` restores the saved snapshot & clears `Hidden|System`).
pub fn apply_desktop_tidy(
    hide: bool,
    desktop_path: Option<&Path>,
    state_path: Option<&Path>,
    notify: bool,
) -> Result<()> {
    let default_state = default_cache_dir().join("desktop-tidy-state.txt");
    let effective_state = state_path.unwrap_or(&default_state);
    let effective_desktop = desktop_path
        .map(Path::to_path_buf)
        .or_else(default_desktop_dir);

    if hide {
        if !effective_state.is_file() {
            let mut lines = Vec::new();
            for sub in DESKTOP_TIDY_SUBKEYS {
                let reg_path = format!(r"{HIDE_DESKTOP_ICONS_ROOT}\{sub}");
                for guid in DESKTOP_TIDY_GUIDS {
                    let val = read_reg_dword(HKEY_CURRENT_USER, &reg_path, guid)
                        .map(|v| v.to_string())
                        .unwrap_or_else(|| "absent".to_string());
                    lines.push(format!("{sub}|{guid}={val}"));
                }
            }
            let body = format!("{}\r\n", lines.join("\r\n"));
            write_bytes_atomic(effective_state, body.as_bytes())?;
        }
        for sub in DESKTOP_TIDY_SUBKEYS {
            let reg_path = format!(r"{HIDE_DESKTOP_ICONS_ROOT}\{sub}");
            for guid in DESKTOP_TIDY_GUIDS {
                write_reg_dword(HKEY_CURRENT_USER, &reg_path, guid, 1)?;
            }
        }
    } else if effective_state.is_file() {
        let saved_text = fs::read_to_string(effective_state).unwrap_or_default();
        let mut saved: BTreeMap<String, String> = BTreeMap::new();
        for line in saved_text.lines() {
            if let Some((k, v)) = line.trim().split_once('=') {
                saved.insert(k.to_string(), v.trim().to_string());
            }
        }
        for sub in DESKTOP_TIDY_SUBKEYS {
            let reg_path = format!(r"{HIDE_DESKTOP_ICONS_ROOT}\{sub}");
            for guid in DESKTOP_TIDY_GUIDS {
                let key = format!("{sub}|{guid}");
                match saved.get(&key).map(String::as_str) {
                    Some("absent") => delete_reg_value(HKEY_CURRENT_USER, &reg_path, guid)?,
                    Some(num) => {
                        let parsed = num.parse::<u32>().unwrap_or(0);
                        write_reg_dword(HKEY_CURRENT_USER, &reg_path, guid, parsed)?;
                    }
                    None => write_reg_dword(HKEY_CURRENT_USER, &reg_path, guid, 0)?,
                }
            }
        }
        let _ = fs::remove_file(effective_state);
    } else {
        for sub in DESKTOP_TIDY_SUBKEYS {
            let reg_path = format!(r"{HIDE_DESKTOP_ICONS_ROOT}\{sub}");
            for guid in DESKTOP_TIDY_GUIDS {
                write_reg_dword(HKEY_CURRENT_USER, &reg_path, guid, 0)?;
            }
        }
    }

    if let Some(ref desk) = effective_desktop {
        for folder in ["Apps", "Games"] {
            let dir = desk.join(folder);
            if dir.is_dir() {
                let _ = set_hidden_system_attr(&dir, hide);
            }
        }
    }

    if notify {
        refresh_explorer_desktop(effective_desktop.as_deref());
    }
    Ok(())
}

/// Startup entry point fixing the legacy bug where `DesktopTidy=1` was not re-applied on startup.
pub fn reapply_desktop_tidy_on_startup(enabled: bool) -> Result<()> {
    if enabled {
        apply_desktop_tidy(true, None, None, true)?;
    }
    Ok(())
}

fn set_hidden_system_attr(dir: &Path, enable: bool) -> Result<()> {
    let dir_w = HSTRING::from(dir.as_os_str());
    // SAFETY: queries and sets attributes on an existing local directory.
    let attrs = unsafe { GetFileAttributesW(&dir_w) };
    if attrs == INVALID_FILE_ATTRIBUTES {
        return Ok(());
    }
    let mask = FILE_ATTRIBUTE_HIDDEN.0 | FILE_ATTRIBUTE_SYSTEM.0;
    let next = if enable { attrs | mask } else { attrs & !mask };
    if next != attrs {
        unsafe { SetFileAttributesW(&dir_w, FILE_FLAGS_AND_ATTRIBUTES(next)) }
            .with_context(|| format!("SetFileAttributesW({})", dir.display()))?;
    }
    Ok(())
}

fn refresh_explorer_desktop(desktop_dir: Option<&Path>) {
    // SAFETY: PIDL is freed immediately by `OwnedPidl`.
    if let Ok(raw_pidl) = unsafe { SHGetSpecialFolderLocation(None, CSIDL_DESKTOP as i32) }
        && !raw_pidl.is_null()
    {
        let pidl = OwnedPidl(raw_pidl);
        unsafe {
            SHChangeNotify(SHCNE_UPDATEDIR, SHCNF_IDLIST, Some(pidl.0.cast()), None);
        }
    }

    if let Some(desk) = desktop_dir {
        let desk_w = HSTRING::from(desk.as_os_str());
        unsafe {
            SHChangeNotify(SHCNE_UPDATEDIR, SHCNF_PATHW, Some(desk_w.as_ptr().cast()), None);
        }
    }

    if let Some(def_view) = find_shell_def_view() {
        // SAFETY: posts standard Explorer refresh command `IDM_REFRESH (0x7103)` asynchronously.
        let _ = unsafe {
            PostMessageW(Some(def_view), WM_COMMAND, WPARAM(IDM_REFRESH), LPARAM(0))
        };
    }
}

fn find_shell_def_view() -> Option<HWND> {
    // SAFETY: standard Win32 Progman / WorkerW SHELLDLL_DefView lookup.
    if let Ok(progman) = unsafe { FindWindowW(w!("Progman"), PCWSTR::null()) }
        && !progman.0.is_null()
        && let Ok(def_view) = unsafe {
            FindWindowExW(Some(progman), None, w!("SHELLDLL_DefView"), PCWSTR::null())
        }
        && !def_view.0.is_null()
    {
        return Some(def_view);
    }

    let mut found = HWND::default();
    unsafe extern "system" fn enum_worker(hwnd: HWND, lparam: LPARAM) -> BOOL {
        if window_class_name(hwnd) == "WorkerW"
            && let Ok(child) = unsafe {
                FindWindowExW(Some(hwnd), None, w!("SHELLDLL_DefView"), PCWSTR::null())
            }
            && !child.0.is_null()
        {
            // SAFETY: `lparam` points to stack-local `found` for the duration of `EnumWindows`.
            unsafe { *(lparam.0 as *mut HWND) = child };
            return BOOL(0);
        }
        BOOL(1)
    }

    let _ = unsafe { EnumWindows(Some(enum_worker), LPARAM((&raw mut found) as isize)) };
    if found.0.is_null() {
        None
    } else {
        Some(found)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn auto_import_rolls_back_copied_shortcuts_if_catalog_publish_fails() {
        let base = std::env::temp_dir().join(format!(
            "slatehud_app_rollback_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&base);
        let user_desk = base.join("desktop");
        let apps_dir = user_desk.join("Apps");
        let data_as_file = base.join("data_blocker");
        fs::create_dir_all(&user_desk).unwrap();
        // Force `save_app_catalog` to fail by making `data_dir` a regular file.
        fs::write(&data_as_file, b"not a directory").unwrap();

        let url_sc = user_desk.join("Settings.url");
        fs::write(
            &url_sc,
            "[InternetShortcut]\r\nURL=ms-settings:display\r\n",
        )
        .unwrap();

        let empty_dir = base.join("empty_dir");
        let opts = AppScanOptions {
            source_mode: AppsSourceMode::AppsFolder,
            include_store: false,
            auto_import: true,
            desktop_tidy: false,
            games_folder: base.join("Games"),
            extra_game_folders: Vec::new(),
            excluded_drives: Vec::new(),
            xxmi_launcher: None,
            user_desktop: Some(user_desk.clone()),
            public_desktop: Some(empty_dir.clone()),
            apps_folder: Some(apps_dir.clone()),
            user_start_menu_dir: Some(empty_dir.clone()),
            common_start_menu_dir: Some(empty_dir),
            icon_cache_dir: base.join("icons"),
            data_dir: data_as_file,
            cache_dir: base.join("cache"),
            shortcuts_csv_path: None,
            preferences_path: None,
            manual_apps_path: None,
            ledger_path: base.join("cache").join("apps-import.txt"),
            extract_icons: false,
        };

        let res = scan_apps(&opts);
        assert!(res.is_err());
        // Transactional rollback must remove the copied shortcut and empty Apps dir.
        assert!(!apps_dir.join("Settings.url").exists());
        assert!(!apps_dir.exists());
        assert!(!opts.ledger_path.exists());
        // Original desktop shortcut must remain intact.
        assert!(url_sc.is_file());

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn uwp_explorer_exe_icon_source_extraction() {
        // Unquoted explorer.exe shell:AppsFolder\...
        let unquoted = LnkShortcutInfo {
            target_path: r"C:\Windows\explorer.exe".to_string(),
            arguments: r"shell:AppsFolder\Microsoft.WindowsCalculator_8wekyb3d8bbwe!App".to_string(),
            ..Default::default()
        };
        assert_eq!(
            resolve_lnk_icon_source(&unquoted),
            (
                r"shell:AppsFolder\Microsoft.WindowsCalculator_8wekyb3d8bbwe!App".to_string(),
                0
            )
        );

        // Quoted, mixed case, and trailing flag.
        let quoted = LnkShortcutInfo {
            target_path: r"C:\Windows\Explorer.EXE".to_string(),
            arguments: r#""SHELL:APPSFOLDER\CanonicalGroupLimited.Ubuntu_79rhkp1fndgsc!ubuntu" --flag"#.to_string(),
            ..Default::default()
        };
        assert_eq!(
            resolve_lnk_icon_source(&quoted),
            (
                r"shell:AppsFolder\CanonicalGroupLimited.Ubuntu_79rhkp1fndgsc!ubuntu".to_string(),
                0
            )
        );

        // Empty suffix after `shell:AppsFolder\` falls back to explorer.exe.
        let empty_uwp = LnkShortcutInfo {
            target_path: r"C:\Windows\explorer.exe".to_string(),
            arguments: r"shell:AppsFolder\   ".to_string(),
            ..Default::default()
        };
        assert_eq!(
            resolve_lnk_icon_source(&empty_uwp),
            (r"C:\Windows\explorer.exe".to_string(), 0)
        );

        // Explicit icon_location always wins over explorer.exe arguments.
        let explicit = LnkShortcutInfo {
            target_path: r"C:\Windows\explorer.exe".to_string(),
            arguments: r"shell:AppsFolder\Microsoft.WindowsCalculator_8wekyb3d8bbwe!App".to_string(),
            icon_location: r"C:\Custom\calc.ico".to_string(),
            icon_index: 2,
            ..Default::default()
        };
        assert_eq!(
            resolve_lnk_icon_source(&explicit),
            (r"C:\Custom\calc.ico".to_string(), 2)
        );

        // Unquoted non-UWP explorer.exe argument stays on explorer.exe.
        let normal_exp = LnkShortcutInfo {
            target_path: r"C:\Windows\explorer.exe".to_string(),
            arguments: r"C:\Users\Public".to_string(),
            ..Default::default()
        };
        assert_eq!(
            resolve_lnk_icon_source(&normal_exp),
            (r"C:\Windows\explorer.exe".to_string(), 0)
        );
        assert!(extract_uwp_appsfolder_arg(r"shell:AppsFolder\Pkg!App /new").is_some());
    }

    #[test]
    fn start_menu_source_mode_auto_and_both_and_manual_merge() {
        let base = std::env::temp_dir().join(format!(
            "slatehud_apps_source_modes_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&base);
        let apps_dir = base.join("DesktopApps");
        let user_sm = base.join("UserStartMenu");
        let common_sm = base.join("CommonStartMenu");
        let empty = base.join("empty");
        let data_dir = base.join("data");
        let cache_dir = base.join("cache");
        fs::create_dir_all(&apps_dir).unwrap();
        fs::create_dir_all(user_sm.join("Tools")).unwrap();
        fs::create_dir_all(common_sm.join("Startup")).unwrap();
        fs::create_dir_all(common_sm.join("a").join("b").join("c").join("d").join("e").join("f")).unwrap();
        fs::create_dir_all(&empty).unwrap();
        fs::create_dir_all(&data_dir).unwrap();
        fs::create_dir_all(&cache_dir).unwrap();

        // Populate Start Menu with valid `.url` entries + noise + duplicate + over-depth entry.
        fs::write(
            user_sm.join("Tools").join("DisplaySettings.url"),
            "[InternetShortcut]\r\nURL=ms-settings:display\r\n",
        )
        .unwrap();
        fs::write(
            common_sm.join("DisplaySettings.url"),
            "[InternetShortcut]\r\nURL=ms-settings:display\r\n",
        )
        .unwrap();
        fs::write(
            common_sm.join("Uninstall DisplaySettings.url"),
            "[InternetShortcut]\r\nURL=ms-settings:appsfeatures\r\n",
        )
        .unwrap();
        fs::write(
            common_sm.join("Startup").join("AutoHelper.url"),
            "[InternetShortcut]\r\nURL=ms-settings:startupapps\r\n",
        )
        .unwrap();
        fs::write(
            common_sm.join("RandomWeb.url"),
            "[InternetShortcut]\r\nURL=https://example.com\r\n",
        )
        .unwrap();
        fs::write(
            common_sm
                .join("a")
                .join("b")
                .join("c")
                .join("d")
                .join("e")
                .join("f")
                .join("TooDeep.url"),
            "[InternetShortcut]\r\nURL=ms-settings:about\r\n",
        )
        .unwrap();

        let manual_exe = base.join("Everything.exe");
        fs::write(&manual_exe, b"MZ").unwrap();
        let manual_path = data_dir.join("apps-manual.json");
        slate_core::save_manual_apps(
            &manual_path,
            &[slate_core::ManualAppEntry::from_path(manual_exe.clone())],
        )
        .unwrap();

        let make_opts = |mode: AppsSourceMode, include_store: bool| AppScanOptions {
            source_mode: mode,
            include_store,
            auto_import: false,
            desktop_tidy: false,
            games_folder: base.join("Games"),
            extra_game_folders: Vec::new(),
            excluded_drives: Vec::new(),
            xxmi_launcher: None,
            user_desktop: Some(empty.clone()),
            public_desktop: Some(empty.clone()),
            apps_folder: Some(apps_dir.clone()),
            user_start_menu_dir: Some(user_sm.clone()),
            common_start_menu_dir: Some(common_sm.clone()),
            icon_cache_dir: cache_dir.join("AppIcons"),
            data_dir: data_dir.clone(),
            cache_dir: cache_dir.clone(),
            shortcuts_csv_path: None,
            preferences_path: None,
            manual_apps_path: Some(manual_path.clone()),
            ledger_path: cache_dir.join("apps-import.txt"),
            extract_icons: false,
        };

        // Empty Desktop\Apps -> Auto falls back to Start Menu + merges manual entry.
        let auto_sm = scan_apps(&make_opts(AppsSourceMode::Auto, false)).unwrap();
        assert_eq!(auto_sm.apps.len(), 2);
        assert!(auto_sm.apps.iter().any(|a| a.name == "DisplaySettings" && !a.is_manual));
        assert!(auto_sm.apps.iter().any(|a| a.name == "Everything" && a.is_manual));
        assert_eq!(auto_sm.shortcut_folder, user_sm);

        // Once Desktop\Apps has a shortcut, Auto stays on Desktop\Apps (+ manual) and skips COM Store scan even when `include_store == true`.
        let curated = apps_dir.join("CuratedSound.url");
        fs::write(
            &curated,
            "[InternetShortcut]\r\nURL=ms-settings:sound\r\n",
        )
        .unwrap();
        let auto_curated = scan_apps(&make_opts(AppsSourceMode::Auto, true)).unwrap();
        assert_eq!(auto_curated.apps.len(), 2);
        assert!(auto_curated.apps.iter().any(|a| a.name == "CuratedSound"));
        assert!(!auto_curated.apps.iter().any(|a| a.name == "DisplaySettings"));
        assert!(auto_curated.apps.iter().any(|a| a.name == "Everything" && a.is_manual));
        assert_eq!(auto_curated.shortcut_folder, apps_dir);

        // Both merges Desktop\Apps + Start Menu + manual.
        let both = scan_apps(&make_opts(AppsSourceMode::Both, false)).unwrap();
        assert_eq!(both.apps.len(), 3);
        assert!(both.apps.iter().any(|a| a.name == "CuratedSound"));
        assert!(both.apps.iter().any(|a| a.name == "DisplaySettings"));
        assert!(both.apps.iter().any(|a| a.name == "Everything" && a.is_manual));

        // AppsFolder excludes Start Menu and COM Store discovery even when `include_store == true`.
        let folder_only = scan_apps(&make_opts(AppsSourceMode::AppsFolder, true)).unwrap();
        assert_eq!(folder_only.apps.len(), 2);
        assert!(!folder_only.apps.iter().any(|a| a.name == "DisplaySettings"));

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn apps_folder_icon_cache_early_branch_and_default_options() {
        assert!(AppScanOptions::default().include_store);
        assert!(is_obvious_store_game_aumid("Foo.Game_8wekyb3d8bbwe!Game"));
        assert!(is_obvious_store_game_aumid(
            "Microsoft.SeaofThieves_8wekyb3d8bbwe!AthenaClientShipping"
        ));
        assert!(!is_obvious_store_game_aumid(
            "Microsoft.WindowsTerminal_8wekyb3d8bbwe!App"
        ));

        let cache_dir = std::env::temp_dir().join(format!(
            "slatehud_appsfolder_icon_cache_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&cache_dir);
        fs::create_dir_all(&cache_dir).unwrap();

        let target = r"shell:AppsFolder\Microsoft.WindowsTerminal_8wekyb3d8bbwe!App";
        let expected_hash = app_icon_cache_hash(target, target, 0, 0);
        let expected_png = cache_dir.join(format!("{expected_hash}.png"));
        fs::write(&expected_png, b"fake-png").unwrap();

        let mut warnings = Vec::new();
        let (resolved, is_fallback) = resolve_and_cache_app_icon(
            Path::new(target),
            &cache_dir,
            None,
            &mut warnings,
        );
        assert_eq!(resolved, Some(expected_png));
        assert!(!is_fallback);
        assert!(warnings.is_empty());

        let _ = fs::remove_dir_all(&cache_dir);
    }

    #[test]
    fn scan_apps_folder_com_enumerates_valid_packaged_entries_and_dedups() {
        let mut seen_stems = HashSet::new();
        let mut seen_targets = HashSet::new();
        let mut warnings = Vec::new();
        let first = scan_apps_folder_com(&mut seen_stems, &mut seen_targets, &mut warnings);

        assert!(first.len() <= APPS_FOLDER_ENUM_CAP);
        for (name, path) in &first {
            let path_str = path.to_string_lossy();
            assert!(
                is_apps_folder_target(&path_str),
                "unexpected non-AppsFolder path: {path_str}"
            );
            let aumid = path_str
                .strip_prefix("shell:AppsFolder\\")
                .expect("canonical shell:AppsFolder\\ prefix");
            assert!(
                is_packaged_store_aumid(aumid),
                "non-packaged AUMID leaked through COM scanner: {aumid}"
            );
            assert!(
                !is_noisy_store_app(aumid, name),
                "noisy Store app leaked through COM scanner: {aumid} / {name}"
            );
            assert!(
                !is_obvious_store_game_aumid(aumid),
                "obvious game AUMID leaked through COM scanner: {aumid}"
            );
        }

        // Re-running with the populated dedup sets yields zero duplicates.
        let mut warnings2 = Vec::new();
        let second = scan_apps_folder_com(&mut seen_stems, &mut seen_targets, &mut warnings2);
        assert!(second.is_empty());

        // Pre-populating a single target or stem excludes that exact item on a fresh pass.
        if let Some((sample_name, sample_path)) = first.first() {
            let sample_target = sample_path.to_string_lossy().to_ascii_lowercase();
            let mut target_only = HashSet::from([sample_target.clone()]);
            let mut empty_stems = HashSet::new();
            let mut w3 = Vec::new();
            let by_target = scan_apps_folder_com(&mut empty_stems, &mut target_only, &mut w3);
            assert!(
                !by_target
                    .iter()
                    .any(|(_, p)| p.to_string_lossy().eq_ignore_ascii_case(&sample_target))
            );

            let sample_stem = sample_name.to_ascii_lowercase();
            let mut stem_only = HashSet::from([sample_stem.clone()]);
            let mut empty_targets = HashSet::new();
            let mut w4 = Vec::new();
            let by_stem = scan_apps_folder_com(&mut stem_only, &mut empty_targets, &mut w4);
            assert!(
                !by_stem
                    .iter()
                    .any(|(n, _)| n.eq_ignore_ascii_case(&sample_stem))
            );
        }
    }
}

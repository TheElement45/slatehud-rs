//! Native Apps Hub scanner, transactional auto-import rollback, `DesktopTidy`
//! (registry snapshot/toggle, folder attrs, Explorer refresh, startup re-apply),
//! and 128 px PNG icon extraction + GC.

use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result};
use slate_core::{
    APP_CATALOG_VERSION, AppCatalog, AppCategory, AppEntry, AppPrefEntry, ImportLedger,
    app_icon_cache_hash,
    build_app_entries, default_cache_dir, default_data_dir, has_unsafe_shortcut_chars,
    is_allowed_app_target_ext, is_app_game_launcher_name, is_app_noise_name,
    is_eligible_app_url_target, is_excluded_app_target_exe, is_excluded_game_source,
    is_uwp_appsfolder_target, normalize_dir_key, ordered_app_favorites, parse_apps_preferences,
    parse_shortcuts_csv, parse_url_shortcut_ini, save_app_catalog, write_bytes_atomic,
};
use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::Storage::FileSystem::{
    FILE_ATTRIBUTE_HIDDEN, FILE_ATTRIBUTE_SYSTEM, FILE_FLAGS_AND_ATTRIBUTES, GetFileAttributesW,
    INVALID_FILE_ATTRIBUTES, SetFileAttributesW,
};
use windows::Win32::System::Registry::HKEY_CURRENT_USER;
use windows::Win32::UI::Shell::{
    CSIDL_DESKTOP, SHCNE_UPDATEDIR, SHCNF_IDLIST, SHCNF_PATHW, SHChangeNotify,
    SHGetSpecialFolderLocation,
};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, FindWindowExW, FindWindowW, PostMessageW, WM_COMMAND,
};
use windows::core::{BOOL, HSTRING, PCWSTR, w};

use crate::icons::{
    ICON_CACHE_GC_MAX_AGE_SECS, OwnedPidl, ensure_fallback_icon, extract_icon_png_atomic,
    gc_icon_cache,
};
use crate::scanners::{
    default_desktop_dir, default_public_desktop_dir, delete_reg_value, file_mtime_dotnet_ticks,
    read_lnk_shortcut, read_reg_dword, write_reg_dword,
};
use crate::window_class_name;

const HIDE_DESKTOP_ICONS_ROOT: &str =
    r"Software\Microsoft\Windows\CurrentVersion\Explorer\HideDesktopIcons";
const DESKTOP_TIDY_SUBKEYS: &[&str] = &["NewStartPanel", "ClassicStartMenu"];
const DESKTOP_TIDY_GUIDS: &[&str] = &[
    "{20D04FE0-3AEA-1069-A2D8-08002B30309D}", // This PC
    "{645FF040-5081-101B-9F08-00AA002F954E}", // Recycle Bin
];
const IDM_REFRESH: usize = 0x7103;

/// Configuration for `scan_apps`.
#[derive(Debug, Clone)]
pub struct AppScanOptions {
    pub auto_import: bool,
    pub desktop_tidy: bool,
    pub games_folder: PathBuf,
    pub extra_game_folders: Vec<PathBuf>,
    pub excluded_drives: Vec<String>,
    pub xxmi_launcher: Option<PathBuf>,
    pub user_desktop: Option<PathBuf>,
    pub public_desktop: Option<PathBuf>,
    pub apps_folder: Option<PathBuf>,
    pub icon_cache_dir: PathBuf,
    pub data_dir: PathBuf,
    pub cache_dir: PathBuf,
    pub shortcuts_csv_path: Option<PathBuf>,
    pub preferences_path: Option<PathBuf>,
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
            auto_import: false,
            desktop_tidy: false,
            games_folder: PathBuf::from(r"C:\Games"),
            extra_game_folders: Vec::new(),
            excluded_drives: Vec::new(),
            xxmi_launcher: None,
            public_desktop: default_public_desktop_dir(),
            user_desktop,
            apps_folder,
            icon_cache_dir: cache_dir.join("AppIcons"),
            ledger_path: cache_dir.join("apps-import.txt"),
            data_dir,
            cache_dir,
            shortcuts_csv_path: None,
            preferences_path: None,
            extract_icons: true,
        }
    }
}

/// Summary returned by `scan_apps`.
#[derive(Debug, Clone)]
pub struct AppScanReport {
    pub apps: Vec<AppEntry>,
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

/// Runs the native Apps Hub scan, optional transactional auto-import, 128 px icon extraction, and GC.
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

    let mut copied_shortcuts: Vec<PathBuf> = Vec::new();
    let mut pending_ledger: Option<ImportLedger> = None;
    let mut created_apps_dir = false;

    if opts.auto_import {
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

    let configured_rows = if let Some(csv_path) = &opts.shortcuts_csv_path
        && csv_path.is_file()
    {
        match fs::read_to_string(csv_path).map_err(anyhow::Error::from).and_then(|t| parse_shortcuts_csv(&t)) {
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

    let mut apps = build_app_entries(&links, &configured_rows, &prefs, &apps_folder);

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
        shortcut_folder: apps_folder.clone(),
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

fn resolve_and_cache_app_icon(
    shortcut_path: &Path,
    icon_cache_dir: &Path,
    fallback: Option<&Path>,
    warnings: &mut Vec<String>,
) -> (Option<PathBuf>, bool) {
    let ext = shortcut_path
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase())
        .unwrap_or_default();

    let (source, icon_index) = if ext == "lnk" {
        match read_lnk_shortcut(shortcut_path) {
            Ok(info) => {
                if !info.icon_location.is_empty() {
                    (info.icon_location, info.icon_index)
                } else if !info.target_path.is_empty() {
                    (info.target_path, info.icon_index)
                } else if is_uwp_appsfolder_target(&info.target_parsing_path) {
                    let s = if info
                        .target_parsing_path
                        .get(..17)
                        .is_some_and(|p| p.eq_ignore_ascii_case("shell:AppsFolder\\"))
                    {
                        info.target_parsing_path
                    } else {
                        format!("shell:AppsFolder\\{}", info.target_parsing_path)
                    };
                    (s, 0)
                } else {
                    (String::new(), 0)
                }
            }
            Err(err) => {
                warnings.push(format!("reading .lnk '{}': {err:#}", shortcut_path.display()));
                (String::new(), 0)
            }
        }
    } else if ext == "url" {
        let ini = fs::read_to_string(shortcut_path).unwrap_or_default();
        let parsed = parse_url_shortcut_ini(&ini);
        (parsed.icon_file, parsed.icon_index)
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
                    } else if Path::new(target)
                        .file_name()
                        .and_then(|n| n.to_str())
                        .is_some_and(|n| n.eq_ignore_ascii_case("explorer.exe"))
                    {
                        info.arguments
                            .trim()
                            .trim_start_matches('"')
                            .get(..17)
                            .is_some_and(|p| p.eq_ignore_ascii_case("shell:AppsFolder\\"))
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

        let opts = AppScanOptions {
            auto_import: true,
            desktop_tidy: false,
            games_folder: base.join("Games"),
            extra_game_folders: Vec::new(),
            excluded_drives: Vec::new(),
            xxmi_launcher: None,
            user_desktop: Some(user_desk.clone()),
            public_desktop: Some(base.join("empty_public")),
            apps_folder: Some(apps_dir.clone()),
            icon_cache_dir: base.join("icons"),
            data_dir: data_as_file,
            cache_dir: base.join("cache"),
            shortcuts_csv_path: None,
            preferences_path: None,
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
}

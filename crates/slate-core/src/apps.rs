//! Apps Hub domain logic: identity key hashing (`SHA256(lower(base_name))`),
//! 6 categories, noise & game-launcher exclusion filters, favorite rank cap (8),
//! `Shortcuts.csv` + `Preferences.txt` parsing/persistence, and `apps-import.txt` ledger.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result, bail};
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};

use crate::config::write_bytes_atomic;
use crate::migrate::AppPrefEntry;

pub const APP_MAX_FAVORITES: usize = 8;
pub const APP_CATALOG_VERSION: u32 = 2;
pub const APP_ICON_CACHE_VERSION: &str = "v2";
pub const MANUAL_APPS_SCHEMA_VERSION: u32 = 1;

/// Unix-epoch to .NET `DateTime.Ticks` offset (100-ns ticks between 0001-01-01 and 1970-01-01).
pub const DOTNET_TICKS_UNIX_OFFSET: i64 = 621_355_968_000_000_000;

/// The 6 supported Apps Hub categories.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub enum AppCategory {
    Communication,
    Development,
    Creative,
    Utilities,
    System,
    Productivity,
}

impl AppCategory {
    pub const ALL: &[AppCategory] = &[
        Self::Communication,
        Self::Development,
        Self::Creative,
        Self::Utilities,
        Self::System,
        Self::Productivity,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Communication => "Communication",
            Self::Development => "Development",
            Self::Creative => "Creative",
            Self::Utilities => "Utilities",
            Self::System => "System",
            Self::Productivity => "Productivity",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "communication" => Some(Self::Communication),
            "development" => Some(Self::Development),
            "creative" => Some(Self::Creative),
            "utilities" => Some(Self::Utilities),
            "system" => Some(Self::System),
            "productivity" => Some(Self::Productivity),
            _ => None,
        }
    }
}

/// Configured row from `Apps/Shortcuts.csv`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppShortcutRow {
    pub shortcut: String,
    pub label: String,
    pub category: AppCategory,
    pub favorite: bool,
    pub secondary: String,
}

/// Resolved Apps Hub catalog entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppEntry {
    pub id: String,
    pub key: String,
    pub name: String,
    pub label: String,
    pub path: PathBuf,
    pub category: AppCategory,
    pub favorite: bool,
    pub rank: u32,
    pub hidden: bool,
    pub catalog_index: usize,
    pub icon_path: Option<PathBuf>,
    pub icon_is_fallback: bool,
    pub secondary_path: Option<PathBuf>,
    pub secondary_label: String,
    #[serde(default)]
    pub is_manual: bool,
}

/// User-added manual app entry persisted in `%LOCALAPPDATA%\SlateHUD\Data\apps-manual.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManualAppEntry {
    pub key: String,
    pub name: String,
    pub path: PathBuf,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub category: Option<AppCategory>,
}

impl ManualAppEntry {
    /// Constructs a manual app entry from a picked `.exe`, `.lnk`, or `.url` path.
    pub fn from_path(path: PathBuf) -> Self {
        let name = path
            .file_stem()
            .and_then(|s| s.to_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
            .or_else(|| {
                path.file_name()
                    .and_then(|s| s.to_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToOwned::to_owned)
            })
            .unwrap_or_else(|| path.to_string_lossy().into_owned());
        let key = manual_app_key(&path);
        Self {
            key,
            name,
            path,
            category: None,
        }
    }
}

/// Persisted `apps-manual.json` document.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManualAppsFile {
    pub version: u32,
    #[serde(default)]
    pub apps: Vec<ManualAppEntry>,
}

/// Default `%LOCALAPPDATA%\SlateHUD\Data\apps-manual.json` path.
pub fn default_manual_apps_path() -> PathBuf {
    crate::notes::default_data_dir().join("apps-manual.json")
}

/// Normalizes a Windows file path string for case-insensitive deduplication.
pub fn normalize_app_target_key(path: &Path) -> String {
    normalize_dir_key(path)
}

/// Deterministic SHA-256 identity key for a manual app entry (collision-free with `.lnk` stems).
pub fn manual_app_key(path: &Path) -> String {
    sha256_hex(format!("manual|{}", normalize_app_target_key(path)).as_bytes())
}

/// Deduplicates manual entries in place by normalized path (first entry wins).
pub fn dedup_manual_apps(entries: &mut Vec<ManualAppEntry>) {
    let mut seen: BTreeSet<String> = BTreeSet::new();
    entries.retain(|e| {
        let raw = e.path.to_string_lossy();
        if raw.trim().is_empty() {
            return false;
        }
        seen.insert(normalize_app_target_key(&e.path))
    });
}

/// Inserts `entry` into `entries` if no entry already shares its normalized path.
/// Returns `true` when newly added, `false` when deduplicated.
pub fn upsert_manual_app(entries: &mut Vec<ManualAppEntry>, mut entry: ManualAppEntry) -> bool {
    let norm = normalize_app_target_key(&entry.path);
    if norm.is_empty() {
        return false;
    }
    if entries
        .iter()
        .any(|existing| normalize_app_target_key(&existing.path) == norm)
    {
        return false;
    }
    if entry.key.trim().is_empty() {
        entry.key = manual_app_key(&entry.path);
    }
    entries.push(entry);
    true
}

/// Removes the manual app entry matching `key`. Returns `true` if one was removed.
pub fn remove_manual_app(entries: &mut Vec<ManualAppEntry>, key: &str) -> bool {
    let before = entries.len();
    entries.retain(|e| e.key != key);
    entries.len() != before
}

/// Reads and deduplicates `apps-manual.json`; returns an empty list if missing.
pub fn load_manual_apps(path: &Path) -> Result<Vec<ManualAppEntry>> {
    if !path.is_file() {
        return Ok(Vec::new());
    }
    let bytes = fs::read(path).with_context(|| format!("reading {}", path.display()))?;
    let mut file: ManualAppsFile = serde_json::from_slice(&bytes)
        .with_context(|| format!("parsing {}", path.display()))?;
    for entry in &mut file.apps {
        if entry.key.trim().is_empty() {
            entry.key = manual_app_key(&entry.path);
        }
    }
    dedup_manual_apps(&mut file.apps);
    Ok(file.apps)
}

/// Deduplicates and atomically writes `apps-manual.json`.
pub fn save_manual_apps(path: &Path, entries: &[ManualAppEntry]) -> Result<()> {
    let mut deduped = entries.to_vec();
    dedup_manual_apps(&mut deduped);
    let doc = ManualAppsFile {
        version: MANUAL_APPS_SCHEMA_VERSION,
        apps: deduped,
    };
    let bytes = serde_json::to_vec_pretty(&doc).context("serializing apps-manual.json")?;
    write_bytes_atomic(path, &bytes)
}

/// Persisted Apps Hub catalog (`%LOCALAPPDATA%\SlateHUD\Data\apps-catalog.json`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppCatalog {
    pub version: u32,
    pub shortcut_folder: PathBuf,
    pub warnings: usize,
    pub apps: Vec<AppEntry>,
}

/// Parsed fields of a `.url` `[InternetShortcut]` INI file.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UrlShortcutInfo {
    pub url: String,
    pub icon_file: String,
    pub icon_index: i32,
}

/// Computes lowercase 64-hex SHA-256 digest of `bytes`.
pub fn sha256_hex(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

/// Stable Apps Hub identity key: `SHA256(base_name.to_lowercase())` as 64 lowercase hex chars.
pub fn app_shortcut_key(base_name: &str) -> String {
    sha256_hex(base_name.to_lowercase().as_bytes())
}

const APPS_FOLDER_URI_PREFIX: &str = "shell:AppsFolder\\";

/// Extracts the trimmed AUMID suffix after `shell:AppsFolder\` (case-insensitive, UTF-8 safe).
fn apps_folder_suffix(path: &str) -> Option<&str> {
    let trimmed = path.trim();
    if trimmed
        .get(..APPS_FOLDER_URI_PREFIX.len())
        .is_some_and(|p| p.eq_ignore_ascii_case(APPS_FOLDER_URI_PREFIX))
    {
        let suffix = trimmed[APPS_FOLDER_URI_PREFIX.len()..].trim();
        (!suffix.is_empty()).then_some(suffix)
    } else {
        None
    }
}

/// Returns `true` if `path` has a `shell:AppsFolder\` prefix (case-insensitive, non-empty target).
pub fn is_apps_folder_target(path: &str) -> bool {
    apps_folder_suffix(path).is_some()
}

/// Display-name-independent stable key for a `FOLDERID_AppsFolder` Store/MSIX entry:
/// `SHA256("appsfolder|" + aumid.trim().to_ascii_lowercase())`.
pub fn appsfolder_entry_key(aumid: &str) -> String {
    sha256_hex(format!("appsfolder|{}", aumid.trim().to_ascii_lowercase()).as_bytes())
}

/// Validates a packaged Store/MSIX/UWP AUMID (`<PackageFamilyName>!<AppId>`):
/// non-empty parts on both sides of `!`, `<PackageName>_<PublisherId>` containing `_` in the
/// PackageFamilyName segment, and no path separators, quotes, braces, colons, or whitespace.
/// Selects true Store/MSIX/UWP apps and excludes Win32 Start Menu / Control Panel items.
pub fn is_packaged_store_aumid(aumid: &str) -> bool {
    let trimmed = aumid.trim();
    if trimmed.is_empty() {
        return false;
    }
    if trimmed.chars().any(|c| {
        c.is_control()
            || c.is_whitespace()
            || matches!(c, '\\' | '/' | '"' | '\'' | '{' | '}' | ':')
    }) {
        return false;
    }
    let Some((family, app_id)) = trimmed.split_once('!') else {
        return false;
    };
    if family.is_empty() || app_id.is_empty() || app_id.contains('!') {
        return false;
    }
    let Some((pkg_name, publisher_id)) = family.rsplit_once('_') else {
        return false;
    };
    if pkg_name.is_empty() || publisher_id.is_empty() {
        return false;
    }
    let ok_char = |c: char| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-');
    family.chars().all(ok_char) && app_id.chars().all(ok_char)
}

/// Filters out non-user Windows system hosts, inbox framework/codec extensions, unresolved
/// resource-string display names (`@{...}` / `ms-resource:`), and noise/game-launcher entries
/// while keeping real user-facing Store/MSIX apps (Terminal, WhatsApp, Spotify, Calculator, etc.).
pub fn is_noisy_store_app(aumid: &str, display_name: &str) -> bool {
    let name = display_name.trim();
    if name.is_empty()
        || name.starts_with("@{")
        || name
            .get(..12)
            .is_some_and(|p| p.eq_ignore_ascii_case("ms-resource:"))
        || has_unsafe_shortcut_chars(name)
        || is_app_noise_name(name)
        || is_app_game_launcher_name(name)
    {
        return true;
    }

    let raw_aumid = apps_folder_suffix(aumid).unwrap_or(aumid.trim());
    let family = raw_aumid.split('!').next().unwrap_or(raw_aumid);
    let pkg = family
        .rsplit_once('_')
        .map_or(family, |(p, _)| p)
        .to_ascii_lowercase();
    if pkg.is_empty() {
        return true;
    }

    const NOISY_EXACT_PACKAGES: &[&str] = &[
        "microsoft.windows.sechealthui",
        "microsoft.windows.cloudexperiencehost",
        "microsoft.windows.startmenuexperiencehost",
        "microsoft.windows.search",
        "microsoft.windows.shellexperiencehost",
        "microsoft.windows.contentdeliverymanager",
        "microsoft.windows.apprep.chxapp",
        "microsoft.windows.assignedaccesslockapp",
        "microsoft.windows.parentalcontrols",
        "microsoft.windows.peopleexperiencehost",
        "microsoft.windows.pinningconfirmationdialog",
        "microsoft.windows.narratorquickstart",
        "microsoft.windows.capturepicker",
        "microsoft.windows.xgpuejectdialog",
        "microsoft.aad.brokerplugin",
        "microsoft.accountscontrol",
        "microsoft.asynctextservice",
        "microsoft.bioenrollment",
        "microsoft.creddialoghost",
        "microsoft.ecapp",
        "microsoft.lockapp",
        "microsoft.win32webviewhost",
        "windows.cbspreview",
        "windows.immersivecontrolpanel",
        "microsoft.gethelp",
        "microsoft.getstarted",
        "microsoft.windowsfeedbackhub",
        "microsoft.xboxgamingoverlay",
        "microsoft.xboxidentityprovider",
        "microsoft.xboxspeechtotextoverlay",
        "microsoft.gamingservices",
        "microsoft.services.store.engagement",
    ];
    if NOISY_EXACT_PACKAGES.contains(&pkg.as_str()) {
        return true;
    }

    const NOISY_PACKAGE_PREFIXES: &[&str] = &[
        "microsoft.windows.oobenetwork",
        "microsoft.ui.xaml",
        "microsoft.vclibs",
        "microsoft.net.native",
        "microsoft.windowsappruntime",
        "microsoft.webmediaextensions",
        "microsoft.av1videoextension",
        "microsoft.heifimageextension",
        "microsoft.hevcvideoextension",
        "microsoft.mpeg2videoextension",
        "microsoft.rawimageextension",
        "microsoft.vp9videoextensions",
        "microsoft.webpimageextension",
    ];
    NOISY_PACKAGE_PREFIXES.iter().any(|prefix| pkg.starts_with(prefix))
}

/// Cache filename stem for an app icon (versioned so extractor upgrades invalidate stale PNGs).
pub fn app_icon_cache_hash(path: &str, source: &str, icon_index: i32, mtime_ticks: i64) -> String {
    sha256_hex(
        format!("{APP_ICON_CACHE_VERSION}|{path}|{source}|{icon_index}|{mtime_ticks}").as_bytes(),
    )
}

/// Auto-categorizes an app shortcut by display name matching `AppDiscovery.ps1` precedence.
pub fn categorize_app(name: &str) -> AppCategory {
    let lower = name.to_lowercase();

    const DEV: &[&str] = &[
        "git bash",
        "visual studio",
        "vscode",
        "eclipse",
        "antigravity",
        "pycharm",
        "intellij",
        "notepad++",
    ];
    if DEV.iter().any(|k| lower.contains(k)) {
        return AppCategory::Development;
    }

    const COMM: &[&str] = &[
        "discord",
        "whatsapp",
        "telegram",
        "brave",
        "microsoft edge",
        "firefox",
        "chrome",
        "signal",
        "slack",
        "zoom",
    ];
    if COMM.iter().any(|k| lower.contains(k)) {
        return AppCategory::Communication;
    }

    const CREATIVE: &[&str] = &[
        "media player",
        "music",
        "spotify",
        "vlc",
        "obs studio",
        "resolve",
        "photoshop",
        "blender",
        "audacity",
        "wallpaper",
        "peace",
    ];
    if CREATIVE.iter().any(|k| lower.contains(k)) {
        return AppCategory::Creative;
    }

    const SYSTEM: &[&str] = &[
        "crystaldiskinfo",
        "crystaldiskmark",
        "wiztree",
        "msi afterburner",
        "flydigi",
        "nvidia app",
        "revo uninstaller",
        "superposition",
        "windhawk",
        "hwinfo",
        "hwmonitor",
        "gpu-z",
        "cpu-z",
        "occt",
        "aida64",
        "speccy",
        "geekbench",
        "cinebench",
    ];
    if SYSTEM.iter().any(|k| lower.contains(k)) {
        return AppCategory::System;
    }

    const PROD_PHRASES: &[&str] = &[
        "google docs",
        "google sheets",
        "google slides",
        "google drive",
        "microsoft word",
        "microsoft excel",
        "microsoft powerpoint",
        "microsoft onenote",
        "microsoft office",
    ];
    const PROD_WORDS: &[&str] = &[
        "word",
        "excel",
        "powerpoint",
        "onenote",
        "outlook",
        "notion",
        "obsidian",
        "todoist",
        "trello",
        "gemini",
        "pdfgear",
        "libreoffice",
    ];
    if PROD_PHRASES.iter().any(|k| lower.contains(k))
        || PROD_WORDS.iter().any(|w| contains_word(&lower, w))
    {
        return AppCategory::Productivity;
    }

    AppCategory::Utilities
}

/// Checks whether `haystack` contains `word` surrounded by non-word boundaries (`\b`).
pub(crate) fn contains_word(haystack: &str, word: &str) -> bool {
    let mut start = 0usize;
    while let Some(rel) = haystack[start..].find(word) {
        let pos = start + rel;
        let end = pos + word.len();
        let left_ok = haystack[..pos]
            .chars()
            .next_back()
            .is_none_or(|c| !is_word_char(c));
        let right_ok = haystack[end..]
            .chars()
            .next()
            .is_none_or(|c| !is_word_char(c));
        if left_ok && right_ok {
            return true;
        }
        start = pos + word.chars().next().map(char::len_utf8).unwrap_or(1);
    }
    false
}

fn is_word_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// Anchored noise-prefix filter matching `AppImport.ps1` (keeps `Revo Uninstaller` allowed).
pub fn is_app_noise_name(base_name: &str) -> bool {
    let lower = base_name.trim_start().to_ascii_lowercase();
    if let Some(rest) = lower.strip_prefix("unins") {
        let after_digits = rest.trim_start_matches(|c: char| c.is_ascii_digit());
        if after_digits.is_empty()
            || !after_digits
                .chars()
                .next()
                .is_some_and(is_word_char)
        {
            return true;
        }
    }
    const PREFIXES: &[&str] = &[
        "uninstall",
        "setup",
        "installer",
        "wizard",
        "readme",
        "help",
        "website",
    ];
    PREFIXES.iter().any(|prefix| {
        lower.strip_prefix(prefix).is_some_and(|rest| {
            rest.is_empty() || !rest.chars().next().is_some_and(is_word_char)
        })
    })
}

/// Returns `true` if a Start Menu subfolder contains background/admin/help items rather than apps.
pub fn is_excluded_start_menu_subdir(dir_name: &str) -> bool {
    let lower = dir_name.trim().to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "startup" | "administrative tools" | "accessibility" | "maintenance"
    )
}

/// Additional noise filter applied strictly to recursive Start Menu Programs discovery.
/// Reuses `is_app_noise_name` and `is_app_game_launcher_name` and suppresses common doc/SDK/tool
/// clutter while keeping real tools (such as `Revo Uninstaller` and `Visual Studio Code`).
pub fn is_start_menu_noise_name(base_name: &str, rel_dir: &str) -> bool {
    if is_app_noise_name(base_name) || is_app_game_launcher_name(base_name) {
        return true;
    }
    let lower = base_name.trim().to_ascii_lowercase();
    const PREFIXES: &[&str] = &[
        "license",
        "changelog",
        "release notes",
        "documentation",
        "manual",
        "user guide",
        "reference",
        "faq",
        "visit ",
        "check for updates",
        "update ",
        "report a bug",
        "feedback",
        "remove ",
        "repair ",
        "modify ",
        "configure ",
        "register ",
        "activate ",
        "developer command prompt",
        "developer powershell",
        "command prompt for vs",
        "x64 native tools",
        "x86 native tools",
        "x64_x86 cross tools",
        "x86_x64 cross tools",
        "debuggable package manager",
        "windows software development kit",
    ];
    if PREFIXES.iter().any(|p| lower.starts_with(p)) {
        return true;
    }
    const TOKENS: &[&str] = &[
        "documentation",
        "release notes",
        "changelog",
        "user guide",
        "troubleshooting",
        "uninstall ",
        " (debug)",
    ];
    if TOKENS.iter().any(|t| lower.contains(t)) {
        return true;
    }
    if lower.ends_with(" documentation")
        || lower.ends_with(" manual")
        || lower.ends_with(" license")
        || lower.ends_with(" faq")
        || lower.ends_with(" website")
        || lower.ends_with(" help")
    {
        return true;
    }
    // Skip Windows SDK / Redist tool folders under Start Menu.
    let rel_lower = rel_dir.replace('/', "\\").to_ascii_lowercase();
    rel_lower
        .split('\\')
        .any(is_excluded_start_menu_subdir)
}

/// Extends `is_excluded_app_target_exe` with Windows help/script/installer hosts found in Start Menu.
pub fn is_excluded_start_menu_target_exe(full_path: &str, xxmi_path: Option<&str>) -> bool {
    if is_excluded_app_target_exe(full_path, xxmi_path) {
        return true;
    }
    let normalized = full_path.replace('/', "\\");
    let lower = normalized.to_ascii_lowercase();
    let exe_name = lower.rsplit('\\').next().unwrap_or(&lower);
    matches!(
        exe_name,
        "hh.exe" | "winhlp32.exe" | "msiexec.exe" | "rundll32.exe" | "wscript.exe" | "cscript.exe"
    )
}

/// Platform game-launcher shortcut names excluded from Apps auto-import.
pub fn is_app_game_launcher_name(base_name: &str) -> bool {
    let lower = base_name.trim().to_ascii_lowercase();
    lower == "steam"
        || lower == "hoyoplay"
        || lower.starts_with("epic games")
        || lower.starts_with("xxmi")
}

/// Returns `true` when `ch` is disallowed inside shortcut names imported by legacy scripts.
/// Preserved for compatibility safety on auto-import (rejects control chars `\r`, `\n`).
pub fn has_unsafe_shortcut_chars(text: &str) -> bool {
    text.chars().any(|c| matches!(c, '\r' | '\n'))
}

/// Returns `true` if a shortcut `.lnk` target executable belongs to an excluded uninstaller,
/// platform launcher, XXMI, or UE `-Win64-Shipping.exe` binary.
pub fn is_excluded_app_target_exe(full_path: &str, xxmi_path: Option<&str>) -> bool {
    let normalized = full_path.replace('/', "\\");
    let lower = normalized.to_ascii_lowercase();
    let exe_name = lower.rsplit('\\').next().unwrap_or(&lower);

    if let Some(rest) = exe_name
        .strip_suffix(".exe")
        .and_then(|stem| stem.strip_prefix("unins"))
        && rest.chars().all(|c| c.is_ascii_digit())
    {
        return true;
    }
    if matches!(
        exe_name,
        "uninst.exe" | "uninstall.exe" | "steam.exe" | "epicgameslauncher.exe"
    ) {
        return true;
    }
    if lower.contains("\\hoyoplay\\launcher.exe") {
        return true;
    }
    if exe_name.starts_with("xxmi") && exe_name.ends_with(".exe") {
        return true;
    }
    if let Some(xxmi) = xxmi_path
        && !xxmi.trim().is_empty()
        && normalized.eq_ignore_ascii_case(&xxmi.replace('/', "\\"))
    {
        return true;
    }
    exe_name.ends_with("-win64-shipping.exe")
}

/// Returns `true` if `ext` (without or with leading dot) is an eligible `.lnk` target extension.
pub fn is_allowed_app_target_ext(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    lower.ends_with(".exe")
        || lower.ends_with(".bat")
        || lower.ends_with(".cmd")
        || lower.ends_with(".msc")
}

/// Returns `true` if a `.url` shortcut target qualifies for Apps auto-import.
pub fn is_eligible_app_url_target(url: &str) -> bool {
    let lower = url.trim().to_ascii_lowercase();
    lower.starts_with("shell:appsfolder\\") || lower.starts_with("ms-settings:")
}

/// Returns `true` if `app_id` matches a UWP `PackageFamilyName!AppId` or `shell:AppsFolder\` URI.
pub fn is_uwp_appsfolder_target(target: &str) -> bool {
    const PREFIX: &str = "shell:AppsFolder\\";
    let trimmed = target.trim();
    if trimmed.len() > PREFIX.len()
        && trimmed
            .get(..PREFIX.len())
            .is_some_and(|p| p.eq_ignore_ascii_case(PREFIX))
    {
        return true;
    }
    let Some((family, app)) = trimmed.split_once('!') else {
        return false;
    };
    !family.is_empty()
        && !app.is_empty()
        && !app.contains('!')
        && family
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-'))
        && app
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-'))
}

/// Expands `%VAR%` environment variables using case-insensitive lookup.
pub fn expand_env_vars(input: &str) -> String {
    if !input.contains('%') {
        return input.to_string();
    }
    let mut out = String::with_capacity(input.len());
    let chars: Vec<char> = input.chars().collect();
    let mut i = 0usize;
    while i < chars.len() {
        if chars[i] == '%'
            && let Some(rel_end) = chars[i + 1..].iter().position(|&c| c == '%')
        {
            if rel_end == 0 {
                out.push('%');
                i += 2;
                continue;
            }
            let name: String = chars[i + 1..i + 1 + rel_end].iter().collect();
            if let Some(val) = lookup_env_case_insensitive(&name) {
                out.push_str(&val);
            } else {
                out.push('%');
                out.push_str(&name);
                out.push('%');
            }
            i += rel_end + 2;
        } else {
            out.push(chars[i]);
            i += 1;
        }
    }
    out
}

fn lookup_env_case_insensitive(name: &str) -> Option<String> {
    if let Some(v) = std::env::var_os(name) {
        return Some(v.to_string_lossy().into_owned());
    }
    std::env::vars_os()
        .find(|(k, _)| k.to_string_lossy().eq_ignore_ascii_case(name))
        .map(|(_, v)| v.to_string_lossy().into_owned())
}

/// Parses a `"path,index"` icon location string, trimming quotes and expanding `%VAR%`.
pub fn parse_icon_location(raw: &str) -> (String, i32) {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return (String::new(), 0);
    }
    if let Some((path_part, idx_part)) = trimmed.rsplit_once(',')
        && let Ok(index) = idx_part.trim().parse::<i32>()
    {
        let clean = expand_env_vars(path_part.trim().trim_matches('"'));
        return (clean, index);
    }
    (expand_env_vars(trimmed.trim_matches('"')), 0)
}

/// Parses a Windows `.url` INI shortcut (`[InternetShortcut]`).
pub fn parse_url_shortcut_ini(text: &str) -> UrlShortcutInfo {
    let mut info = UrlShortcutInfo::default();
    let mut in_section = false;
    for line in text.lines() {
        let trimmed = line.trim_start_matches('\u{feff}').trim();
        if trimmed.is_empty() || trimmed.starts_with(';') || trimmed.starts_with('#') {
            continue;
        }
        if let Some(sec) = trimmed.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
            in_section = sec.eq_ignore_ascii_case("InternetShortcut");
            continue;
        }
        if !in_section {
            continue;
        }
        if let Some((k, v)) = trimmed.split_once('=') {
            let key = k.trim().to_ascii_lowercase();
            let val = v.trim();
            match key.as_str() {
                "url" => info.url = val.to_string(),
                "iconfile" => {
                    let (src, idx) = parse_icon_location(val);
                    info.icon_file = src;
                    if idx != 0 {
                        info.icon_index = idx;
                    }
                }
                "iconindex" => {
                    if let Ok(idx) = val.parse::<i32>() {
                        info.icon_index = idx;
                    }
                }
                _ => {}
            }
        }
    }
    info
}

/// Parses `Apps/Shortcuts.csv` validating category names.
pub fn parse_shortcuts_csv(text: &str) -> Result<Vec<AppShortcutRow>> {
    let mut rows = Vec::new();
    let mut lines = text.lines().map(|l| l.trim_start_matches('\u{feff}'));
    let Some(header_line) = lines.next() else {
        return Ok(rows);
    };
    let headers: Vec<String> = split_csv_line(header_line)
        .into_iter()
        .map(|h| h.trim().to_ascii_lowercase())
        .collect();

    let col_idx = |name: &str| headers.iter().position(|h| h == name);
    let (Some(i_shortcut), Some(i_category)) = (col_idx("shortcut"), col_idx("category")) else {
        bail!("Shortcuts.csv missing required Shortcut/Category columns");
    };
    let i_label = col_idx("label");
    let i_favorite = col_idx("favorite");
    let i_secondary = col_idx("secondary");

    for raw_line in lines {
        if raw_line.trim().is_empty() {
            continue;
        }
        let cols = split_csv_line(raw_line);
        let get = |idx: Option<usize>| -> String {
            idx.and_then(|i| cols.get(i))
                .map(|s| s.trim().to_string())
                .unwrap_or_default()
        };
        let shortcut = get(Some(i_shortcut));
        if shortcut.is_empty() {
            continue;
        }
        let cat_raw = get(Some(i_category));
        let Some(category) = AppCategory::parse(&cat_raw) else {
            bail!("unknown app category '{cat_raw}' in Shortcuts.csv for '{shortcut}'");
        };
        let label = {
            let l = get(i_label);
            if l.is_empty() { shortcut.clone() } else { l }
        };
        let favorite = matches!(
            get(i_favorite).to_ascii_lowercase().as_str(),
            "1" | "true" | "yes"
        );
        let secondary = get(i_secondary);
        rows.push(AppShortcutRow {
            shortcut,
            label,
            category,
            favorite,
            secondary,
        });
    }
    Ok(rows)
}

/// Formats `Apps/Shortcuts.csv` cleanly in UTF-8.
pub fn format_shortcuts_csv(rows: &[AppShortcutRow]) -> String {
    let mut out = String::from("Shortcut,Label,Category,Favorite,Secondary\n");
    for row in rows {
        out.push_str(&format!(
            "{},{},{},{},{}\n",
            escape_csv_field(&row.shortcut),
            escape_csv_field(&row.label),
            row.category.as_str(),
            u8::from(row.favorite),
            escape_csv_field(&row.secondary),
        ));
    }
    out
}

fn split_csv_line(line: &str) -> Vec<String> {
    let mut fields = Vec::new();
    let mut cur = String::new();
    let mut in_quotes = false;
    let mut chars = line.chars().peekable();
    while let Some(c) = chars.next() {
        if in_quotes {
            if c == '"' {
                if chars.peek() == Some(&'"') {
                    chars.next();
                    cur.push('"');
                } else {
                    in_quotes = false;
                }
            } else {
                cur.push(c);
            }
        } else if c == '"' {
            in_quotes = true;
        } else if c == ',' {
            fields.push(std::mem::take(&mut cur));
        } else {
            cur.push(c);
        }
    }
    fields.push(cur);
    fields
}

fn escape_csv_field(field: &str) -> String {
    if field.contains([',', '"', '\r', '\n']) {
        format!("\"{}\"", field.replace('"', "\"\""))
    } else {
        field.to_string()
    }
}

/// Formats `Apps/Preferences.txt` (tab-separated v2 format).
pub fn format_apps_preferences(entries: &[AppPrefEntry]) -> String {
    let mut out = String::from(
        "# Apps preferences v2: stable shortcut key, favorite, category, hidden, order (tab separated)\n",
    );
    let mut sorted = entries.to_vec();
    sorted.sort_by(|a, b| a.key.cmp(&b.key));
    for e in sorted {
        out.push_str(&format!(
            "{}\t{}\t{}\t{}\t{}\n",
            e.key,
            u8::from(e.favorite),
            e.category,
            u8::from(e.hidden),
            e.rank
        ));
    }
    out
}

/// Saves `Apps/Preferences.txt` atomically.
pub fn save_apps_preferences(path: &Path, entries: &[AppPrefEntry]) -> Result<()> {
    write_bytes_atomic(path, format_apps_preferences(entries).as_bytes())
}

/// Auto-import deduplication ledger (`%LOCALAPPDATA%\SlateHUD\Cache\apps-import.txt`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ImportLedger {
    entries: BTreeMap<String, (String, String)>, // lower_path -> (original_path, "len|ticks")
}

impl ImportLedger {
    pub fn load(path: &Path) -> Self {
        let Ok(text) = fs::read_to_string(path) else {
            return Self::default();
        };
        Self::parse(&text)
    }

    pub fn parse(text: &str) -> Self {
        let mut ledger = Self::default();
        for line in text.lines() {
            let trimmed = line.trim_start_matches('\u{feff}').trim();
            if trimmed.is_empty() {
                continue;
            }
            if let Some((src, sig)) = trimmed.split_once('|')
                && !src.is_empty()
            {
                ledger
                    .entries
                    .insert(src.to_ascii_lowercase(), (src.to_string(), sig.trim().to_string()));
            }
        }
        ledger
    }

    pub fn matches(&self, full_path: &str, len: u64, mtime_ticks: i64) -> bool {
        let sig = format!("{len}|{mtime_ticks}");
        self.entries
            .get(&full_path.to_ascii_lowercase())
            .is_some_and(|(_, existing)| existing == &sig)
    }

    pub fn insert(&mut self, full_path: &str, len: u64, mtime_ticks: i64) {
        self.entries.insert(
            full_path.to_ascii_lowercase(),
            (full_path.to_string(), format!("{len}|{mtime_ticks}")),
        );
    }

    pub fn format(&self) -> String {
        let mut lines: Vec<String> = self
            .entries
            .values()
            .map(|(orig, sig)| format!("{orig}|{sig}"))
            .collect();
        lines.sort_by_key(|a| a.to_ascii_lowercase());
        let mut out = lines.join("\r\n");
        if !out.is_empty() {
            out.push_str("\r\n");
        }
        out
    }

    pub fn save_atomic(&self, path: &Path) -> Result<()> {
        write_bytes_atomic(path, self.format().as_bytes())
    }
}

/// Normalizes a Windows directory path string for case-insensitive comparison.
pub fn normalize_dir_key(path: &Path) -> String {
    let raw = path.to_string_lossy().replace('/', "\\");
    if raw.len() > 3 {
        raw.trim_end_matches('\\').to_ascii_lowercase()
    } else {
        raw.to_ascii_lowercase()
    }
}

/// Builds the resolved Apps Hub catalog entries matching `AppDiscovery.ps1`:
/// - `links` maps shortcut base name -> full `.lnk`/`.url` path (Apps folder wins over desktop).
/// - Configured rows appear first in `Shortcuts.csv` order (if present in `links`).
/// - Unconfigured shortcuts strictly inside `discovery_folder` are auto-discovered sorted by name.
/// - Applies `Preferences.txt` overrides (`favorite`, `category`, `hidden`, `rank`).
/// - Caps active favorites at `APP_MAX_FAVORITES` (8) ordered by `(rank, catalog_index)`.
pub fn build_app_entries(
    links: &BTreeMap<String, PathBuf>,
    configured_rows: &[AppShortcutRow],
    prefs: &[AppPrefEntry],
    discovery_folder: &Path,
) -> Vec<AppEntry> {
    let mut known_lower: BTreeSet<String> = BTreeSet::new();
    for row in configured_rows {
        known_lower.insert(row.shortcut.to_ascii_lowercase());
        if !row.secondary.is_empty() {
            known_lower.insert(row.secondary.to_ascii_lowercase());
        }
    }

    // Case-insensitive lookup map for `links`.
    let links_ci: BTreeMap<String, (&String, &PathBuf)> = links
        .iter()
        .map(|(k, v)| (k.to_ascii_lowercase(), (k, v)))
        .collect();

    let pref_by_key: BTreeMap<String, &AppPrefEntry> = prefs
        .iter()
        .map(|p| (p.key.to_ascii_lowercase(), p))
        .collect();

    let mut entries = Vec::new();
    for row in configured_rows {
        let Some((orig_name, path)) = links_ci.get(&row.shortcut.to_ascii_lowercase()) else {
            continue;
        };
        let (secondary_path, secondary_label) = if !row.secondary.is_empty() {
            if let Some((sec_name, sec_p)) = links_ci.get(&row.secondary.to_ascii_lowercase()) {
                (Some((*sec_p).clone()), (*sec_name).clone())
            } else {
                (None, String::new())
            }
        } else {
            (None, String::new())
        };
        entries.push(make_app_entry(
            entries.len(),
            orig_name,
            &row.label,
            (*path).clone(),
            row.category,
            row.favorite,
            secondary_path,
            secondary_label,
            &pref_by_key,
        ));
    }

    let disc_norm = normalize_dir_key(discovery_folder);
    let mut extras: Vec<(&String, &PathBuf)> = links
        .iter()
        .filter(|(name, path)| {
            if known_lower.contains(&name.to_ascii_lowercase()) {
                return false;
            }
            path.parent()
                .map(normalize_dir_key)
                .is_some_and(|p| p == disc_norm)
        })
        .collect();
    extras.sort_by_cached_key(|(a, _)| a.to_ascii_lowercase());

    for (name, path) in extras {
        let category = categorize_app(name);
        entries.push(make_app_entry(
            entries.len(),
            name,
            name,
            path.clone(),
            category,
            false,
            None,
            String::new(),
            &pref_by_key,
        ));
    }

    enforce_app_favorite_cap(&mut entries, APP_MAX_FAVORITES);
    entries
}

fn normalized_merge_path_key(path: &Path) -> String {
    let raw = path.to_string_lossy();
    if let Some(aumid) = apps_folder_suffix(&raw) {
        format!("shell:appsfolder\\{}", aumid.to_ascii_lowercase())
    } else {
        normalize_app_target_key(path)
    }
}

/// Appends deduplicated Start Menu / Store discoveries and manual app entries onto `entries`
/// (giving existing `Desktop\Apps` entries higher precedence), preserves `appsfolder_entry_key`
/// for `shell:AppsFolder\` entries, applies `Preferences.txt` overrides, renumbers
/// `id`/`catalog_index`, and re-enforces `APP_MAX_FAVORITES`.
pub fn merge_extra_app_entries(
    entries: &mut Vec<AppEntry>,
    start_menu_links: &[(String, PathBuf)],
    manual_entries: &[ManualAppEntry],
    prefs: &[AppPrefEntry],
) {
    let pref_by_key: BTreeMap<String, &AppPrefEntry> = prefs
        .iter()
        .map(|p| (p.key.to_ascii_lowercase(), p))
        .collect();

    let mut seen_stems: BTreeSet<String> = entries
        .iter()
        .map(|e| e.name.to_ascii_lowercase())
        .collect();
    let mut seen_paths: BTreeSet<String> = entries
        .iter()
        .map(|e| normalized_merge_path_key(&e.path))
        .collect();

    let mut sorted_sm: Vec<&(String, PathBuf)> = start_menu_links.iter().collect();
    sorted_sm.sort_by_cached_key(|(name, path)| {
        (
            name.to_ascii_lowercase(),
            is_apps_folder_target(&path.to_string_lossy()),
        )
    });

    for (name, path) in sorted_sm {
        let stem_key = name.to_ascii_lowercase();
        let path_key = normalized_merge_path_key(path);
        if seen_stems.contains(&stem_key) || seen_paths.contains(&path_key) {
            continue;
        }
        seen_stems.insert(stem_key);
        seen_paths.insert(path_key);
        let category = categorize_app(name);
        entries.push(make_app_entry(
            entries.len(),
            name,
            name,
            path.clone(),
            category,
            false,
            None,
            String::new(),
            &pref_by_key,
        ));
    }

    for manual in manual_entries {
        let path_key = normalized_merge_path_key(&manual.path);
        if path_key.is_empty() || seen_paths.contains(&path_key) {
            continue;
        }
        seen_paths.insert(path_key);
        let key = if manual.key.trim().is_empty() {
            manual_app_key(&manual.path)
        } else {
            manual.key.clone()
        };
        let default_cat = manual
            .category
            .unwrap_or_else(|| categorize_app(&manual.name));
        let (favorite, category, hidden, rank) = if let Some(pref) = pref_by_key.get(&key.to_ascii_lowercase()) {
            let cat = AppCategory::parse(&pref.category).unwrap_or(default_cat);
            (pref.favorite, cat, pref.hidden, pref.rank)
        } else {
            (false, default_cat, false, 0)
        };
        entries.push(AppEntry {
            id: format!("App{:02}", entries.len() + 1),
            key,
            name: manual.name.clone(),
            label: manual.name.clone(),
            path: manual.path.clone(),
            category,
            favorite,
            rank,
            hidden,
            catalog_index: entries.len(),
            icon_path: None,
            icon_is_fallback: true,
            secondary_path: None,
            secondary_label: String::new(),
            is_manual: true,
        });
    }

    for (idx, entry) in entries.iter_mut().enumerate() {
        entry.id = format!("App{:02}", idx + 1);
        entry.catalog_index = idx;
    }
    enforce_app_favorite_cap(entries, APP_MAX_FAVORITES);
}

#[allow(clippy::too_many_arguments)]
fn make_app_entry(
    idx: usize,
    name: &str,
    label: &str,
    path: PathBuf,
    default_cat: AppCategory,
    default_fav: bool,
    secondary_path: Option<PathBuf>,
    secondary_label: String,
    pref_by_key: &BTreeMap<String, &AppPrefEntry>,
) -> AppEntry {
    let key = match apps_folder_suffix(&path.to_string_lossy()) {
        Some(aumid) => appsfolder_entry_key(aumid),
        None => app_shortcut_key(name),
    };
    let (favorite, category, hidden, rank) = if let Some(pref) = pref_by_key.get(&key) {
        let cat = AppCategory::parse(&pref.category).unwrap_or(default_cat);
        (pref.favorite, cat, pref.hidden, pref.rank)
    } else {
        (default_fav, default_cat, false, 0)
    };
    AppEntry {
        id: format!("App{:02}", idx + 1),
        key,
        name: name.to_string(),
        label: label.to_string(),
        path,
        category,
        favorite,
        rank,
        hidden,
        catalog_index: idx,
        icon_path: None,
        icon_is_fallback: true,
        secondary_path,
        secondary_label,
        is_manual: false,
    }
}

/// Orders favorite non-hidden entries by `(rank, catalog_index)` and keeps at most `limit`.
pub fn enforce_app_favorite_cap(entries: &mut [AppEntry], limit: usize) {
    let mut fav_indices: Vec<(u32, usize, usize)> = entries
        .iter()
        .enumerate()
        .filter(|(_, e)| e.favorite && !e.hidden)
        .map(|(i, e)| (e.rank, e.catalog_index, i))
        .collect();
    fav_indices.sort_unstable();
    for (_, _, entry_idx) in fav_indices.into_iter().skip(limit) {
        entries[entry_idx].favorite = false;
    }
}

/// Returns references to favorite non-hidden apps ordered by `(rank, catalog_index)` capped at `APP_MAX_FAVORITES`.
pub fn ordered_app_favorites(entries: &[AppEntry]) -> Vec<&AppEntry> {
    let mut favs: Vec<&AppEntry> = entries
        .iter()
        .filter(|e| e.favorite && !e.hidden)
        .collect();
    favs.sort_by_key(|e| (e.rank, e.catalog_index));
    favs.truncate(APP_MAX_FAVORITES);
    favs
}

fn order_keys_match(a: &str, b: &str, case_insensitive: bool) -> bool {
    if case_insensitive {
        a.eq_ignore_ascii_case(b)
    } else {
        a == b
    }
}

fn normalize_order_key(key: &str, case_insensitive: bool) -> String {
    if case_insensitive {
        key.to_ascii_lowercase()
    } else {
        key.to_string()
    }
}

/// Reorders `from_key` to the position of `to_key` in a canonical list seeded from
/// `current_order` plus any unseen keys from `visible_keys` (appended in visible order,
/// deduplicated). Dragging forward places `from_key` right after `to_key`; dragging backward
/// places `from_key` right before `to_key`. Preserves the relative order of all non-visible /
/// other-category keys untouched. Returns `current_order` unchanged if `from_key == to_key`
/// or either key is missing from `visible_keys`.
pub fn reorder_order_list(
    visible_keys: &[String],
    current_order: &[String],
    from_key: &str,
    to_key: &str,
    case_insensitive: bool,
) -> Vec<String> {
    let from_trimmed = from_key.trim();
    let to_trimmed = to_key.trim();
    if from_trimmed.is_empty()
        || to_trimmed.is_empty()
        || order_keys_match(from_trimmed, to_trimmed, case_insensitive)
    {
        return current_order.to_vec();
    }

    let Some(vis_from) = visible_keys
        .iter()
        .position(|k| order_keys_match(k.trim(), from_trimmed, case_insensitive))
    else {
        return current_order.to_vec();
    };
    let Some(vis_to) = visible_keys
        .iter()
        .position(|k| order_keys_match(k.trim(), to_trimmed, case_insensitive))
    else {
        return current_order.to_vec();
    };
    if vis_from == vis_to {
        return current_order.to_vec();
    }

    let mut order: Vec<String> = Vec::with_capacity(current_order.len() + visible_keys.len());
    let mut seen: BTreeSet<String> = BTreeSet::new();
    for raw in current_order.iter().chain(visible_keys.iter()) {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        if seen.insert(normalize_order_key(trimmed, case_insensitive)) {
            order.push(trimmed.to_string());
        }
    }

    let Some(from_idx) = order
        .iter()
        .position(|k| order_keys_match(k, from_trimmed, case_insensitive))
    else {
        return current_order.to_vec();
    };
    let moved = order.remove(from_idx);
    let Some(to_idx) = order
        .iter()
        .position(|k| order_keys_match(k, to_trimmed, case_insensitive))
    else {
        order.insert(from_idx, moved);
        return current_order.to_vec();
    };

    let insert_idx = if vis_from < vis_to {
        to_idx + 1
    } else {
        to_idx
    };
    order.insert(insert_idx, moved);
    order
}

/// Parses a line-based order file (`apps-order.txt` / `games-order.txt`): one stable key/ID
/// per non-empty trimmed line (ignoring UTF-8 BOM and `#` comments), deduplicated preserving
/// first occurrence.
pub fn parse_order_file(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut seen = BTreeSet::new();
    for raw_line in text.lines() {
        let trimmed = raw_line.trim_start_matches('\u{feff}').trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if seen.insert(trimmed.to_string()) {
            out.push(trimmed.to_string());
        }
    }
    out
}

/// Serializes an order list into a line-based file: one trimmed non-empty key/ID per line
/// (`\n`-terminated when non-empty), deduplicated preserving first occurrence.
pub fn serialize_order_file(keys: &[String]) -> String {
    let mut out = String::new();
    let mut seen = BTreeSet::new();
    for raw in keys {
        let trimmed = raw.trim();
        if trimmed.is_empty() || trimmed.contains(['\r', '\n']) {
            continue;
        }
        if seen.insert(trimmed.to_string()) {
            out.push_str(trimmed);
            out.push('\n');
        }
    }
    out
}

/// Sorts `entries` so keys present in `custom_order` appear first in that exact order,
/// followed by any unlisted/newly discovered entries preserving their existing relative order,
/// and renumbers `catalog_index` cleanly (`0..entries.len()`).
pub fn apply_custom_app_order(entries: &mut [AppEntry], custom_order: &[String]) {
    let mut rank_by_key: BTreeMap<&str, usize> = BTreeMap::new();
    for raw in custom_order {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        let next_rank = rank_by_key.len();
        rank_by_key.entry(trimmed).or_insert(next_rank);
    }
    if !rank_by_key.is_empty() {
        entries.sort_by_key(|e| {
            rank_by_key
                .get(e.key.as_str())
                .copied()
                .unwrap_or(usize::MAX)
        });
    }
    for (idx, entry) in entries.iter_mut().enumerate() {
        entry.catalog_index = idx;
    }
}

/// Reorders pinned Apps Hub favorites directly by stable `AppEntry::key`, updating favorite
/// `rank` values deterministically to `0..n`. Returns `true` when order changed.
pub fn reorder_app_favorites(entries: &mut [AppEntry], from_key: &str, to_key: &str) -> bool {
    let visible_keys: Vec<String> = ordered_app_favorites(entries)
        .into_iter()
        .map(|e| e.key.clone())
        .collect();
    let next_keys = reorder_order_list(&visible_keys, &visible_keys, from_key, to_key, false);
    if next_keys == visible_keys {
        return false;
    }
    for (idx, key) in next_keys.iter().enumerate() {
        if let Some(entry) = entries.iter_mut().find(|e| e.key == *key) {
            entry.rank = idx as u32;
        }
    }
    true
}

/// Serializes `apps-catalog.json` to pretty-printed UTF-8 JSON bytes.
pub fn serialize_app_catalog_json(catalog: &AppCatalog) -> Result<Vec<u8>> {
    serde_json::to_vec_pretty(catalog).context("serializing apps-catalog.json")
}

/// Saves `apps-catalog.json` atomically.
pub fn save_app_catalog(path: &Path, catalog: &AppCatalog) -> Result<()> {
    let bytes = serialize_app_catalog_json(catalog)?;
    write_bytes_atomic(path, &bytes)
}

/// Reads `apps-catalog.json` if present.
pub fn load_app_catalog(path: &Path) -> Result<Option<AppCatalog>> {
    if !path.is_file() {
        return Ok(None);
    }
    let bytes = fs::read(path).with_context(|| format!("reading {}", path.display()))?;
    let catalog = serde_json::from_slice(&bytes)
        .with_context(|| format!("parsing {}", path.display()))?;
    Ok(Some(catalog))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn key_hash_matches_legacy_sha256_lowercase() {
        // Known hash from Rainmeter Apps\Catalog.inc for "Brave".
        assert_eq!(
            app_shortcut_key("Brave"),
            "a1bb216b2bbb7eb30b25960e6840aea87490f642a086e0c0ef4aae2ee7ce56f4"
        );
        assert_eq!(app_shortcut_key("BRAVE"), app_shortcut_key("brave"));
        assert_eq!(app_shortcut_key("Visual Studio Code").len(), 64);
    }

    #[test]
    fn noise_and_launcher_filters_match_rules() {
        assert!(is_app_noise_name("Uninstall Foo"));
        assert!(is_app_noise_name("unins000"));
        assert!(is_app_noise_name("Setup Wizard"));
        assert!(is_app_noise_name("README"));
        assert!(is_app_noise_name("Help"));
        assert!(is_app_noise_name("Website"));
        assert!(!is_app_noise_name("Revo Uninstaller"));
        assert!(!is_app_noise_name("Brave"));

        assert!(is_app_game_launcher_name("Steam"));
        assert!(is_app_game_launcher_name("HoYoPlay"));
        assert!(is_app_game_launcher_name("Epic Games Launcher"));
        assert!(is_app_game_launcher_name("XXMI Launcher"));
        assert!(!is_app_game_launcher_name("Discord"));

        assert!(is_excluded_app_target_exe(
            r"C:\Games\Game\Binaries\Win64\Foo-Win64-Shipping.exe",
            None
        ));
        assert!(is_excluded_app_target_exe(
            r"D:\Games\HoYoPlay\launcher.exe",
            None
        ));
        assert!(is_excluded_app_target_exe(
            r"D:\Tools\CustomXXMI.exe",
            Some(r"D:\Tools\CustomXXMI.exe")
        ));
        assert!(!is_excluded_app_target_exe(
            r"C:\Program Files\Git\git-bash.exe",
            None
        ));
    }

    #[test]
    fn category_precedence_and_word_boundaries() {
        // Development checked before Communication / Utilities.
        assert_eq!(categorize_app("Visual Studio Code"), AppCategory::Development);
        assert_eq!(categorize_app("Git Bash"), AppCategory::Development);
        assert_eq!(categorize_app("Notepad++"), AppCategory::Development);
        assert_eq!(categorize_app("Discord"), AppCategory::Communication);
        assert_eq!(categorize_app("Personal - Brave"), AppCategory::Communication);
        assert_eq!(categorize_app("OBS Studio"), AppCategory::Creative);
        assert_eq!(categorize_app("Revo Uninstaller"), AppCategory::System);
        assert_eq!(categorize_app("MSI Afterburner"), AppCategory::System);
        assert_eq!(categorize_app("Google Docs"), AppCategory::Productivity);
        assert_eq!(categorize_app("PDFgear"), AppCategory::Productivity);
        // Word boundary: "Sword" must NOT match "word".
        assert_eq!(categorize_app("Sword Utility"), AppCategory::Utilities);
        assert_eq!(categorize_app("Word"), AppCategory::Productivity);
    }

    #[test]
    fn favorites_capped_at_eight_ordered_by_rank_then_catalog_index() {
        let disc = PathBuf::from(r"C:\Users\Test\Desktop\Apps");
        let mut links = BTreeMap::new();
        let mut prefs = Vec::new();
        for i in 1..=10 {
            let name = format!("App{i:02}");
            links.insert(name.clone(), disc.join(format!("{name}.lnk")));
            prefs.push(AppPrefEntry {
                key: app_shortcut_key(&name),
                favorite: true,
                category: "Utilities".to_string(),
                hidden: false,
                rank: 100 - i, // App10 rank=90 .. App01 rank=99
            });
        }
        let entries = build_app_entries(&links, &[], &prefs, &disc);
        let favs = ordered_app_favorites(&entries);
        assert_eq!(favs.len(), APP_MAX_FAVORITES);
        assert_eq!(favs[0].name, "App10");
        assert_eq!(favs[7].name, "App03");
        assert!(!entries.iter().find(|e| e.name == "App02").unwrap().favorite);
        assert!(!entries.iter().find(|e| e.name == "App01").unwrap().favorite);
    }

    #[test]
    fn shortcuts_csv_and_url_ini_parse() {
        let csv = "Shortcut,Label,Category,Favorite,Secondary\nBrave,Brave,Communication,1,\nOBS Studio,\"OBS, Studio\",Creative,0,\n";
        let rows = parse_shortcuts_csv(csv).unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].category, AppCategory::Communication);
        assert!(rows[0].favorite);
        assert_eq!(rows[1].label, "OBS, Studio");

        let ini = "[InternetShortcut]\r\nURL=ms-settings:display\r\nIconFile=\"%SystemRoot%\\System32\\shell32.dll\",3\r\n";
        let parsed = parse_url_shortcut_ini(ini);
        assert_eq!(parsed.url, "ms-settings:display");
        assert!(parsed.icon_file.to_ascii_lowercase().contains("shell32.dll"));
        assert_eq!(parsed.icon_index, 3);
        assert!(is_eligible_app_url_target(&parsed.url));
    }

    #[test]
    fn manual_app_entry_json_round_trip_dedup_and_remove() {
        let path_a = PathBuf::from(r"C:\Tools\Everything.exe");
        let path_a_dup = PathBuf::from(r"c:/tools/everything.exe");
        let path_b = PathBuf::from(r"C:\Users\Test\Desktop\MyTool.lnk");

        let mut list = Vec::new();
        let entry_a = ManualAppEntry::from_path(path_a.clone());
        assert_eq!(entry_a.name, "Everything");
        assert!(upsert_manual_app(&mut list, entry_a.clone()));
        // Case/slash-insensitive path deduplication.
        assert!(!upsert_manual_app(
            &mut list,
            ManualAppEntry::from_path(path_a_dup)
        ));
        let entry_b = ManualAppEntry::from_path(path_b.clone());
        assert!(upsert_manual_app(&mut list, entry_b.clone()));
        assert_eq!(list.len(), 2);

        let temp_file = std::env::temp_dir().join(format!(
            "slatehud_manual_apps_test_{}.json",
            std::process::id()
        ));
        let _ = fs::remove_file(&temp_file);
        save_manual_apps(&temp_file, &list).unwrap();

        let loaded = load_manual_apps(&temp_file).unwrap();
        assert_eq!(loaded.len(), 2);
        assert_eq!(loaded[0].key, entry_a.key);
        assert_eq!(loaded[1].name, "MyTool");

        // Removing by key leaves only the other entry.
        let mut remaining = loaded;
        assert!(remove_manual_app(&mut remaining, &entry_a.key));
        assert!(!remove_manual_app(&mut remaining, "nonexistent"));
        save_manual_apps(&temp_file, &remaining).unwrap();
        let reloaded = load_manual_apps(&temp_file).unwrap();
        assert_eq!(reloaded.len(), 1);
        assert_eq!(reloaded[0].key, entry_b.key);

        // Malformed JSON errors cleanly.
        fs::write(&temp_file, b"{broken").unwrap();
        assert!(load_manual_apps(&temp_file).is_err());
        let _ = fs::remove_file(&temp_file);

        // Missing file returns empty list.
        let missing = std::env::temp_dir().join(format!(
            "slatehud_manual_apps_missing_{}.json",
            std::process::id()
        ));
        let _ = fs::remove_file(&missing);
        assert!(load_manual_apps(&missing).unwrap().is_empty());
    }

    #[test]
    fn start_menu_noise_filters_and_merge_precedence() {
        assert!(is_start_menu_noise_name("Uninstall Foo", ""));
        assert!(is_start_menu_noise_name("Foo Documentation", "Foo"));
        assert!(is_start_menu_noise_name("Release Notes", "Tool"));
        assert!(is_start_menu_noise_name("Developer Command Prompt for VS", "Visual Studio 2022"));
        assert!(is_start_menu_noise_name("x64 Native Tools Command Prompt", "Visual Studio 2022"));
        assert!(is_start_menu_noise_name("Check for Updates", "App"));
        assert!(is_start_menu_noise_name("License", "App"));
        assert!(is_start_menu_noise_name("Helper App", "Startup"));
        assert!(is_start_menu_noise_name("Steam", ""));
        assert!(is_excluded_start_menu_subdir("Startup"));
        assert!(is_excluded_start_menu_subdir("Administrative Tools"));
        assert!(is_excluded_start_menu_target_exe(r"C:\Windows\hh.exe", None));
        assert!(is_excluded_start_menu_target_exe(r"C:\Windows\System32\msiexec.exe", None));

        // Real apps stay allowed.
        assert!(!is_start_menu_noise_name("Revo Uninstaller", "Revo Uninstaller"));
        assert!(!is_start_menu_noise_name("Visual Studio Code", "Visual Studio Code"));
        assert!(!is_start_menu_noise_name("Git Bash", "Git"));
        assert!(!is_start_menu_noise_name("Discord", "Discord Inc"));
        assert!(!is_excluded_start_menu_target_exe(r"C:\Program Files\Git\git-bash.exe", None));

        // Precedence: Desktop\Apps wins over Start Menu duplicates; manual entries keep flag & prefs.
        let apps_dir = PathBuf::from(r"C:\Users\Test\Desktop\Apps");
        let mut links = BTreeMap::new();
        links.insert("Brave".to_string(), apps_dir.join("Brave.lnk"));
        let mut entries = build_app_entries(&links, &[], &[], &apps_dir);

        let sm_links = vec![
            (
                "Brave".to_string(),
                PathBuf::from(r"C:\ProgramData\Microsoft\Windows\Start Menu\Programs\Brave.lnk"),
            ),
            (
                "Obsidian".to_string(),
                PathBuf::from(r"C:\Users\Test\AppData\Roaming\Microsoft\Windows\Start Menu\Programs\Obsidian.lnk"),
            ),
        ];
        let manual = ManualAppEntry::from_path(PathBuf::from(r"C:\Tools\Everything.exe"));
        let prefs = vec![AppPrefEntry {
            key: manual.key.clone(),
            favorite: true,
            category: "System".to_string(),
            hidden: false,
            rank: 1,
        }];

        merge_extra_app_entries(&mut entries, &sm_links, std::slice::from_ref(&manual), &prefs);
        assert_eq!(entries.len(), 3);
        let brave = entries.iter().find(|e| e.name == "Brave").unwrap();
        assert_eq!(brave.path, apps_dir.join("Brave.lnk"));
        assert!(!brave.is_manual);
        let obsidian = entries.iter().find(|e| e.name == "Obsidian").unwrap();
        assert_eq!(obsidian.category, AppCategory::Productivity);
        assert!(!obsidian.is_manual);
        let everything = entries.iter().find(|e| e.name == "Everything").unwrap();
        assert!(everything.is_manual);
        assert!(everything.favorite);
        assert_eq!(everything.category, AppCategory::System);
        assert_eq!(entries[0].id, "App01");
        assert_eq!(entries[2].id, "App03");
    }

    #[test]
    fn is_uwp_appsfolder_target_handles_non_ascii_utf8_boundaries() {
        // Multi-byte UTF-8 sequences crossing byte index 17 must never panic.
        assert!(!is_uwp_appsfolder_target("中文应用路径测试没有叹号"));
        assert!(!is_uwp_appsfolder_target("🚀🎉✨🔥💻📦🎮"));
        assert!(!is_uwp_appsfolder_target("shell:AppsFolder\\"));
        assert!(is_uwp_appsfolder_target("SHELL:appsfolder\\App中文"));
        assert!(is_uwp_appsfolder_target("Microsoft.WindowsStore_8wekyb3d8bbwe!App"));
    }

    #[test]
    fn apps_folder_target_key_and_packaged_aumid_helpers() {
        assert!(is_apps_folder_target(
            r"shell:AppsFolder\Microsoft.WindowsTerminal_8wekyb3d8bbwe!App"
        ));
        assert!(is_apps_folder_target(
            r"  SHELL:APPSFOLDER\SpotifyAB.SpotifyMusic_zpdnekdrzrea0!Spotify  "
        ));
        assert!(!is_apps_folder_target(r"shell:AppsFolder\"));
        assert!(!is_apps_folder_target(r"shell:AppsFolder\   "));
        assert!(!is_apps_folder_target(r"C:\Windows\notepad.exe"));
        assert!(!is_apps_folder_target("中文应用路径测试没有叹号"));

        // Deterministic & case/whitespace-insensitive `appsfolder_entry_key`.
        let k1 = appsfolder_entry_key("Microsoft.WindowsTerminal_8wekyb3d8bbwe!App");
        let k2 = appsfolder_entry_key("  MICROSOFT.WINDOWSTERMINAL_8WEKYB3D8BBWE!APP ");
        assert_eq!(k1, k2);
        assert_eq!(k1.len(), 64);
        assert_eq!(
            k1,
            sha256_hex(b"appsfolder|microsoft.windowsterminal_8wekyb3d8bbwe!app")
        );
        assert_ne!(k1, app_shortcut_key("Windows Terminal"));

        // Valid packaged Store/MSIX AUMIDs.
        for valid in [
            "Microsoft.WindowsTerminal_8wekyb3d8bbwe!App",
            "5319275A.WhatsAppDesktop_cv1g1gvanyjgm!App",
            "SpotifyAB.SpotifyMusic_zpdnekdrzrea0!Spotify",
            "Microsoft.WindowsCalculator_8wekyb3d8bbwe!App",
            "CanonicalGroupLimited.Ubuntu22.04LTS_79rhkp1fndgsc!ubuntu2204",
        ] {
            assert!(
                is_packaged_store_aumid(valid),
                "expected packaged Store AUMID: {valid}"
            );
        }

        // Win32 exe paths, shell GUIDs, quoted strings, and malformed AUMIDs are rejected.
        for invalid in [
            "",
            "   ",
            r"C:\Windows\System32\notepad.exe",
            r"{1AC14E77-02E7-4E5D-B744-2EB1AE5198B7}\notepad.exe",
            r"{6D809377-6AF0-444B-8957-A3773F02200E}\Foo_Bar!App",
            "Microsoft.AutoGenerated.{12345678-1234-1234-1234-1234567890AB}",
            "Chrome",
            "com.squirrel.Discord.Discord",
            "NoUnderscore!App",
            "Microsoft.WindowsTerminal_8wekyb3d8bbwe",
            "Microsoft.WindowsTerminal_8wekyb3d8bbwe!",
            "!App",
            "_8wekyb3d8bbwe!App",
            "Microsoft.WindowsTerminal_!App",
            "Microsoft.WindowsTerminal_8wekyb3d8bbwe!App!Extra",
            r#""Microsoft.WindowsTerminal_8wekyb3d8bbwe!App""#,
            "Microsoft.WindowsTerminal_8wekyb3d8bbwe!App/Sub",
            "Microsoft.WindowsTerminal_8wekyb3d8bbwe!App Sub",
        ] {
            assert!(
                !is_packaged_store_aumid(invalid),
                "expected rejection for non-packaged AUMID: {invalid}"
            );
        }
    }

    #[test]
    fn noisy_store_app_filter_removes_hosts_and_keeps_user_apps() {
        for (aumid, name) in [
            ("Microsoft.Windows.SecHealthUI_cw5n1h2txyewy!SecHealthUI", "Windows Security"),
            ("Microsoft.Windows.CloudExperienceHost_cw5n1h2txyewy!App", "Cloud Experience"),
            ("Microsoft.Windows.StartMenuExperienceHost_cw5n1h2txyewy!App", "Start"),
            ("Microsoft.Windows.Search_cw5n1h2txyewy!CortanaUI", "Search"),
            ("Microsoft.Windows.ShellExperienceHost_cw5n1h2txyewy!App", "Shell Host"),
            ("Microsoft.Windows.ContentDeliveryManager_cw5n1h2txyewy!App", "Content Delivery"),
            ("Microsoft.Windows.OOBENetworkCaptivePortal_cw5n1h2txyewy!App", "Captive Portal"),
            ("Microsoft.Windows.Apprep.ChxApp_cw5n1h2txyewy!App", "SmartScreen"),
            ("Microsoft.Windows.AssignedAccessLockApp_cw5n1h2txyewy!App", "Assigned Access"),
            ("Microsoft.Windows.ParentalControls_cw5n1h2txyewy!App", "Family Safety"),
            ("Microsoft.Windows.PeopleExperienceHost_cw5n1h2txyewy!App", "People"),
            ("Microsoft.Windows.PinningConfirmationDialog_cw5n1h2txyewy!App", "Pinning"),
            ("Microsoft.Windows.NarratorQuickStart_8wekyb3d8bbwe!App", "Narrator"),
            ("Microsoft.BioEnrollment_cw5n1h2txyewy!App", "Windows Hello"),
            ("Microsoft.CredDialogHost_cw5n1h2txyewy!App", "Credential Dialog"),
            ("Microsoft.ECApp_8wekyb3d8bbwe!App", "Eye Control"),
            ("Microsoft.LockApp_cw5n1h2txyewy!WindowsDefaultLockScreen", "Lock"),
            ("Microsoft.Win32WebViewHost_cw5n1h2txyewy!DPI.PerMonitorAware", "WebView Host"),
            ("Windows.CBSPreview_cw5n1h2txyewy!App", "CBS Preview"),
            ("Windows.ImmersiveControlPanel_cw5n1h2txyewy!microsoft.windows.immersivecontrolpanel", "Settings"),
            ("Microsoft.GetHelp_8wekyb3d8bbwe!App", "Get Help"),
            ("Microsoft.Getstarted_8wekyb3d8bbwe!App", "Tips"),
            ("Microsoft.WindowsFeedbackHub_8wekyb3d8bbwe!App", "Feedback Hub"),
            ("Microsoft.XboxGamingOverlay_8wekyb3d8bbwe!App", "Game Bar"),
            ("Microsoft.XboxIdentityProvider_8wekyb3d8bbwe!App", "Xbox Identity Provider"),
            ("Microsoft.XboxSpeechToTextOverlay_8wekyb3d8bbwe!App", "Xbox Speech"),
            ("Microsoft.GamingServices_8wekyb3d8bbwe!App", "Gaming Services"),
            ("Microsoft.Services.Store.Engagement_8wekyb3d8bbwe!App", "Store Engagement"),
            ("Microsoft.UI.Xaml.2.8_8wekyb3d8bbwe!App", "UI Xaml"),
            ("Microsoft.VCLibs.140.00_8wekyb3d8bbwe!App", "VCLibs"),
            ("Microsoft.NET.Native.Framework.2.2_8wekyb3d8bbwe!App", ".NET Native"),
            ("Microsoft.WebMediaExtensions_8wekyb3d8bbwe!App", "Web Media Extensions"),
            ("Microsoft.AV1VideoExtension_8wekyb3d8bbwe!App", "AV1 Video Extension"),
            ("Microsoft.HEIFImageExtension_8wekyb3d8bbwe!App", "HEIF Image Extensions"),
            ("Microsoft.VP9VideoExtensions_8wekyb3d8bbwe!App", "VP9 Video Extensions"),
            ("Microsoft.WebpImageExtension_8wekyb3d8bbwe!App", "Webp Image Extensions"),
            ("Contoso.SomeApp_8wekyb3d8bbwe!App", ""),
            ("Contoso.SomeApp_8wekyb3d8bbwe!App", "   "),
            ("Contoso.SomeApp_8wekyb3d8bbwe!App", "@{Contoso.SomeApp_1.0?ms-resource://AppName}"),
            ("Contoso.SomeApp_8wekyb3d8bbwe!App", "ms-resource:DisplayName"),
        ] {
            assert!(
                is_noisy_store_app(aumid, name),
                "expected noisy store app to be filtered: {aumid} / {name:?}"
            );
        }

        for (aumid, name) in [
            ("Microsoft.WindowsTerminal_8wekyb3d8bbwe!App", "Windows Terminal"),
            ("5319275A.WhatsAppDesktop_cv1g1gvanyjgm!App", "WhatsApp"),
            ("SpotifyAB.SpotifyMusic_zpdnekdrzrea0!Spotify", "Spotify"),
            ("Microsoft.WindowsCalculator_8wekyb3d8bbwe!App", "Calculator"),
            ("Microsoft.Paint_8wekyb3d8bbwe!App", "Paint"),
            ("Microsoft.Windows.Photos_8wekyb3d8bbwe!App", "Photos"),
            ("Microsoft.WindowsNotepad_8wekyb3d8bbwe!App", "Notepad"),
            ("Microsoft.ScreenSketch_8wekyb3d8bbwe!App", "Snipping Tool"),
            ("Microsoft.WindowsAlarms_8wekyb3d8bbwe!App", "Clock"),
            ("Microsoft.WindowsStore_8wekyb3d8bbwe!App", "Microsoft Store"),
            ("Microsoft.PowerToys_8wekyb3d8bbwe!PowerToys", "PowerToys"),
        ] {
            assert!(
                !is_noisy_store_app(aumid, name),
                "expected useful Store/MSIX app to be preserved: {aumid} / {name}"
            );
        }
    }

    #[test]
    fn merge_extra_app_entries_preserves_appsfolder_key_prefs_and_dedups() {
        let term_aumid = "Microsoft.WindowsTerminal_8wekyb3d8bbwe!App";
        let wa_aumid = "5319275A.WhatsAppDesktop_cv1g1gvanyjgm!App";
        let spot_aumid = "SpotifyAB.SpotifyMusic_zpdnekdrzrea0!Spotify";
        let calc_aumid = "Microsoft.WindowsCalculator_8wekyb3d8bbwe!App";

        // Seed existing entries: one Start Menu `.lnk` (matching stem "WhatsApp") and one
        // existing `shell:AppsFolder\` entry (matching target with different display name).
        let mut entries = vec![
            AppEntry {
                id: "App01".to_string(),
                key: app_shortcut_key("WhatsApp"),
                name: "WhatsApp".to_string(),
                label: "WhatsApp".to_string(),
                path: PathBuf::from(
                    r"C:\Users\Test\AppData\Roaming\Microsoft\Windows\Start Menu\Programs\WhatsApp.lnk",
                ),
                category: AppCategory::Communication,
                favorite: false,
                rank: 0,
                hidden: false,
                catalog_index: 0,
                icon_path: None,
                icon_is_fallback: true,
                secondary_path: None,
                secondary_label: String::new(),
                is_manual: false,
            },
            AppEntry {
                id: "App02".to_string(),
                key: appsfolder_entry_key(spot_aumid),
                name: "Spotify Music".to_string(),
                label: "Spotify Music".to_string(),
                path: PathBuf::from(format!(r"shell:AppsFolder\{spot_aumid}")),
                category: AppCategory::Creative,
                favorite: false,
                rank: 0,
                hidden: false,
                catalog_index: 1,
                icon_path: None,
                icon_is_fallback: true,
                secondary_path: None,
                secondary_label: String::new(),
                is_manual: false,
            },
        ];

        let extra_links = vec![
            // Duplicate by stem against existing Start Menu `.lnk` -> must be skipped.
            (
                "whatsapp".to_string(),
                PathBuf::from(format!(r"shell:AppsFolder\{wa_aumid}")),
            ),
            // Duplicate by normalized target against existing Spotify entry -> must be skipped.
            (
                "Spotify".to_string(),
                PathBuf::from(format!(r"SHELL:APPSFOLDER\{}", spot_aumid.to_ascii_uppercase())),
            ),
            // New Store entry with Preferences override keyed by `appsfolder_entry_key`.
            (
                "Windows Terminal".to_string(),
                PathBuf::from(format!(r"shell:AppsFolder\{term_aumid}")),
            ),
            // Same stem appearing in both COM and Start Menu `.lnk` inside `extra_links` -> `.lnk` wins.
            (
                "Calculator".to_string(),
                PathBuf::from(format!(r"shell:AppsFolder\{calc_aumid}")),
            ),
            (
                "Calculator".to_string(),
                PathBuf::from(r"C:\ProgramData\Microsoft\Windows\Start Menu\Programs\Calculator.lnk"),
            ),
        ];

        let prefs = vec![AppPrefEntry {
            key: appsfolder_entry_key(term_aumid),
            favorite: true,
            category: "Development".to_string(),
            hidden: false,
            rank: 2,
        }];

        merge_extra_app_entries(&mut entries, &extra_links, &[], &prefs);

        assert_eq!(entries.len(), 4);
        assert_eq!(
            entries
                .iter()
                .filter(|e| e.name.eq_ignore_ascii_case("WhatsApp"))
                .count(),
            1
        );
        assert_eq!(
            entries
                .iter()
                .filter(|e| e.path.to_string_lossy().to_ascii_lowercase().contains("spotify"))
                .count(),
            1
        );

        let term = entries
            .iter()
            .find(|e| e.name == "Windows Terminal")
            .unwrap();
        assert_eq!(term.key, appsfolder_entry_key(term_aumid));
        assert!(term.favorite);
        assert_eq!(term.category, AppCategory::Development);
        assert_eq!(term.rank, 2);

        let calc = entries.iter().find(|e| e.name == "Calculator").unwrap();
        assert!(calc.path.to_string_lossy().ends_with("Calculator.lnk"));
    }

    #[test]
    fn reorder_order_list_handles_forward_backward_subsets_and_invalid_keys() {
        let s = |v: &[&str]| v.iter().map(|x| (*x).to_string()).collect::<Vec<_>>();

        // Forward drag (from before to -> places from right after to).
        let vis = s(&["a", "b", "c", "d"]);
        assert_eq!(
            reorder_order_list(&vis, &[], "a", "c", false),
            s(&["b", "c", "a", "d"])
        );
        // Forward adjacent swap.
        assert_eq!(
            reorder_order_list(&vis, &[], "a", "b", false),
            s(&["b", "a", "c", "d"])
        );
        // Backward drag (from after to -> places from right before to).
        assert_eq!(
            reorder_order_list(&vis, &[], "d", "b", false),
            s(&["a", "d", "b", "c"])
        );
        // Backward adjacent swap.
        assert_eq!(
            reorder_order_list(&vis, &[], "b", "a", false),
            s(&["b", "a", "c", "d"])
        );

        // Same-item and missing-key no-ops preserve current_order unchanged.
        let cur = s(&["x", "y"]);
        assert_eq!(reorder_order_list(&vis, &cur, "a", "a", false), cur);
        assert_eq!(reorder_order_list(&vis, &cur, "a", "missing", false), cur);
        assert_eq!(reorder_order_list(&vis, &cur, "missing", "a", false), cur);

        // Filtered category subset preserves non-visible / other-category items untouched.
        let mixed_cur = s(&["h1", "v1", "h2", "v2", "h3", "v3", "h4"]);
        let subset = s(&["v1", "v2", "v3"]);
        let fwd = reorder_order_list(&subset, &mixed_cur, "v1", "v3", false);
        assert_eq!(fwd, s(&["h1", "h2", "v2", "h3", "v3", "v1", "h4"]));
        let bwd = reorder_order_list(&subset, &mixed_cur, "v3", "v1", false);
        assert_eq!(bwd, s(&["h1", "v3", "v1", "h2", "v2", "h3", "h4"]));

        // Case-insensitive matching.
        let ci_vis = s(&["steam:1", "Steam:2", "STEAM:3"]);
        let ci_cur = s(&["steam:1", "steam:2"]);
        let ci_res = reorder_order_list(&ci_vis, &ci_cur, "STEAM:3", "STEAM:1", true);
        assert_eq!(ci_res, s(&["STEAM:3", "steam:1", "steam:2"]));
        assert_eq!(
            reorder_order_list(&ci_vis, &ci_cur, "steam:1", "STEAM:1", true),
            ci_cur
        );
    }

    #[test]
    fn order_file_parse_serialize_round_trip_and_dedup() {
        let raw = "\u{feff}  k1  \r\n\n# comment\nk2\nk1\n  k3\t\nk2\n";
        let parsed = parse_order_file(raw);
        assert_eq!(parsed, vec!["k1", "k2", "k3"]);

        let serialized = serialize_order_file(&[
            " k1 ".to_string(),
            "".to_string(),
            "k2".to_string(),
            "k1".to_string(),
            "k3".to_string(),
        ]);
        assert_eq!(serialized, "k1\nk2\nk3\n");
        assert_eq!(parse_order_file(&serialized), vec!["k1", "k2", "k3"]);
        assert_eq!(serialize_order_file(&[]), "");
        assert!(parse_order_file("").is_empty());
    }

    #[test]
    fn apply_custom_app_order_and_reorder_app_favorites() {
        let mk = |name: &str, cat: AppCategory, fav: bool, rank: u32, idx: usize| AppEntry {
            id: format!("App{:02}", idx + 1),
            key: app_shortcut_key(name),
            name: name.to_string(),
            label: name.to_string(),
            path: PathBuf::from(format!(r"C:\Apps\{name}.lnk")),
            category: cat,
            favorite: fav,
            rank,
            hidden: false,
            catalog_index: idx,
            icon_path: None,
            icon_is_fallback: true,
            secondary_path: None,
            secondary_label: String::new(),
            is_manual: false,
        };

        let mut entries = vec![
            mk("Alpha", AppCategory::Utilities, true, 1, 0),
            mk("Beta", AppCategory::Utilities, true, 2, 1),
            mk("Gamma", AppCategory::Utilities, true, 3, 2),
            mk("Delta", AppCategory::Utilities, false, 0, 3),
        ];

        // Custom order puts Gamma then Alpha first, keeping unlisted Beta and Delta in existing order.
        let order = vec![app_shortcut_key("Gamma"), app_shortcut_key("Alpha")];
        apply_custom_app_order(&mut entries, &order);
        let names: Vec<&str> = entries.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, vec!["Gamma", "Alpha", "Beta", "Delta"]);
        let indices: Vec<usize> = entries.iter().map(|e| e.catalog_index).collect();
        assert_eq!(indices, vec![0, 1, 2, 3]);

        // Reorder favorites backward: Gamma onto Alpha -> [Gamma, Alpha, Beta] with ranks 0..3.
        assert!(reorder_app_favorites(
            &mut entries,
            &app_shortcut_key("Gamma"),
            &app_shortcut_key("Alpha")
        ));
        let fav_names: Vec<(&str, u32)> = ordered_app_favorites(&entries)
            .into_iter()
            .map(|e| (e.name.as_str(), e.rank))
            .collect();
        assert_eq!(fav_names, vec![("Gamma", 0), ("Alpha", 1), ("Beta", 2)]);

        // Reorder favorites forward: Gamma onto Beta -> [Alpha, Beta, Gamma] with ranks 0..3.
        assert!(reorder_app_favorites(
            &mut entries,
            &app_shortcut_key("Gamma"),
            &app_shortcut_key("Beta")
        ));
        let fav_names2: Vec<(&str, u32)> = ordered_app_favorites(&entries)
            .into_iter()
            .map(|e| (e.name.as_str(), e.rank))
            .collect();
        assert_eq!(fav_names2, vec![("Alpha", 0), ("Beta", 1), ("Gamma", 2)]);

        // Same key or non-favorite key returns false cleanly.
        assert!(!reorder_app_favorites(
            &mut entries,
            &app_shortcut_key("Alpha"),
            &app_shortcut_key("Alpha")
        ));
        assert!(!reorder_app_favorites(
            &mut entries,
            &app_shortcut_key("Delta"),
            &app_shortcut_key("Alpha")
        ));
    }
}

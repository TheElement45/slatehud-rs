//! Game Hub domain logic: Steam VDF/ACF parsers, Epic v2 JSONL/catalog-cache (16 MiB cap)
//! and v1 `.item` parsers, HoYoPlay 4-game matcher, standalone BFS exe heuristic scorer,
//! dedup/merge, exact-ID + substring `Overrides.txt`, categorization & genre cache v3,
//! platform rail entries (including Discord), and Favorites / Preferences / Recent MRU persistence.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::apps::sha256_hex;
use crate::config::write_bytes_atomic;
use crate::media::percent_encode_query;
use crate::migrate::{GameFavoriteEntry, GamePrefEntry};

pub const EPIC_CATALOG_CACHE_MAX_BYTES: u64 = 16 * 1024 * 1024;
pub const GAME_DEFAULT_FAVORITE_LIMIT: usize = 8;
pub const GAME_MAX_RECENT: usize = 4;
pub const GAME_CATALOG_VERSION: u32 = 2;
pub const GAME_ICON_CACHE_VERSION: &str = "v2";
pub const GENRE_CACHE_VERSION: u32 = 3;
pub const GENRE_TTL_CATEGORIZED_SECS: i64 = 30 * 86_400;
pub const GENRE_TTL_NEGATIVE_SECS: i64 = 86_400;

/// Subdirectories skipped during standalone game BFS (depth 4).
pub const EXCLUDED_INSTALL_DIRS: &[&str] = &[
    "tools",
    "CrashReporter",
    "_CommonRedist",
    "redist",
    "Artbook",
    "Soundtrack",
    "OST",
    "Bonus",
    "Extras",
    "Support",
    "Diagnostics",
];

/// Top-level folders skipped inside standalone game roots.
pub const EXCLUDED_TOP_LEVEL_GAME_FOLDERS: &[&str] = &[
    "HoYoPlay",
    "Riot Games",
    "Riot Client",
    "$Recycle.Bin",
    "System Volume Information",
    "SteamLibrary",
];

/// Clamps favorite limit into the supported `1..=12` range (default `8`).
pub const fn clamp_favorite_limit(raw: usize) -> usize {
    if raw < 1 {
        1
    } else if raw > 12 {
        12
    } else {
        raw
    }
}

/// Game Hub categories (`RPG`, `ACTION`, `STRATEGY`, `OTHER`, and `HIDE` override sentinel).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub enum GameCategory {
    Rpg,
    Action,
    Strategy,
    Other,
    Hide,
}

impl GameCategory {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Rpg => "RPG",
            Self::Action => "ACTION",
            Self::Strategy => "STRATEGY",
            Self::Other => "OTHER",
            Self::Hide => "HIDE",
        }
    }

    pub const fn sort_order(self) -> u8 {
        match self {
            Self::Rpg => 0,
            Self::Action => 1,
            Self::Strategy => 2,
            Self::Other => 3,
            Self::Hide => 4,
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_uppercase().as_str() {
            "RPG" => Some(Self::Rpg),
            "ACTION" => Some(Self::Action),
            "STRATEGY" => Some(Self::Strategy),
            "OTHER" => Some(Self::Other),
            "HIDE" => Some(Self::Hide),
            _ => None,
        }
    }
}

/// Source kind used for reporting and merge priority.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub enum GameSourceKind {
    Steam,
    Epic,
    HoYo,
    Standalone,
    Desktop,
    Legacy,
}

impl GameSourceKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Steam => "Steam",
            Self::Epic => "Epic",
            Self::HoYo => "HoYo",
            Self::Standalone => "Standalone",
            Self::Desktop => "Desktop",
            Self::Legacy => "Legacy",
        }
    }
}

/// Stable Game Hub record.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GameRecord {
    pub id: String,
    pub title: String,
    pub path: String,
    pub source: String,
    pub source_kind: GameSourceKind,
    pub folder: String,
    pub category: GameCategory,
    pub arguments: String,
    pub working_directory: String,
    pub confidence: String,
    pub available: bool,
    pub aliases: Vec<String>,
    pub override_applied: bool,
    #[serde(default)]
    pub steam_install_missing: bool,
    #[serde(default)]
    pub presentation_override: bool,
    #[serde(default)]
    pub hidden: bool,
    #[serde(default)]
    pub favorite: bool,
    pub icon_path: Option<PathBuf>,
    pub icon_is_fallback: bool,
}

/// Platform/utility rail entry (`Steam`, `Epic Games`, `HoYoPlay`, `XXMI Launcher`, `Discord`, `Open Games Folder`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlatformEntry {
    pub id: String,
    pub title: String,
    pub path: String,
    pub icon_source: String,
    pub icon_index: i32,
    pub icon_path: Option<PathBuf>,
    pub icon_is_fallback: bool,
    pub available: bool,
}

/// Result of scanning a single source root (passed into `merge_game_sources`).
#[derive(Debug, Clone)]
pub struct SourceScanResult {
    pub source: String,
    pub kind: GameSourceKind,
    pub success: bool,
    pub games: Vec<GameRecord>,
}

/// Resolved pinned favorite item in Game Hub (`games` entry or `platform:*` entry).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PinnedGameItem {
    Game(GameRecord),
    Platform(PlatformEntry),
}

impl PinnedGameItem {
    pub fn id(&self) -> &str {
        match self {
            Self::Game(g) => &g.id,
            Self::Platform(p) => &p.id,
        }
    }

    pub fn title(&self) -> &str {
        match self {
            Self::Game(g) => &g.title,
            Self::Platform(p) => &p.title,
        }
    }

    pub fn path(&self) -> &str {
        match self {
            Self::Game(g) => &g.path,
            Self::Platform(p) => &p.path,
        }
    }

    pub fn icon_path(&self) -> Option<&Path> {
        match self {
            Self::Game(g) => g.icon_path.as_deref(),
            Self::Platform(p) => p.icon_path.as_deref(),
        }
    }

    pub fn available(&self) -> bool {
        match self {
            Self::Game(g) => g.available,
            Self::Platform(p) => p.available,
        }
    }
}

/// Resolves pinned Game Hub favorite IDs preserving order and capping at `limit`,
/// matching visible games first and falling back to `platforms` (e.g. `platform:steam`).
pub fn resolve_pinned_favorites(
    favorite_ids: &[String],
    games: &[GameRecord],
    platforms: &[PlatformEntry],
    limit: usize,
) -> Vec<PinnedGameItem> {
    let cap = clamp_favorite_limit(limit);
    let mut out = Vec::with_capacity(favorite_ids.len().min(cap));
    for id in favorite_ids {
        if out.len() >= cap {
            break;
        }
        if let Some(g) = games.iter().find(|g| {
            g.id.eq_ignore_ascii_case(id) && !g.hidden && g.category != GameCategory::Hide
        }) {
            out.push(PinnedGameItem::Game(g.clone()));
        } else if let Some(p) = platforms.iter().find(|p| p.id.eq_ignore_ascii_case(id)) {
            out.push(PinnedGameItem::Platform(p.clone()));
        }
    }
    out
}

/// Persisted Game Hub catalog (`%LOCALAPPDATA%\SlateHUD\Data\games-catalog.json`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GameCatalog {
    pub version: u32,
    pub games: Vec<GameRecord>,
    pub platforms: Vec<PlatformEntry>,
    pub favorites: Vec<String>,
    pub recents: Vec<String>,
    pub warnings: Vec<String>,
}

/// Computes `kind:<sha256(value.trim_end('\').to_lowercase())>` matching legacy `Get-GameId`.
pub fn game_id(kind: &str, value: &str) -> String {
    let norm = value.trim_end_matches('\\').to_lowercase();
    format!("{kind}:{}", sha256_hex(norm.as_bytes()))
}

/// Computes `kind:<full_path_trimmed_lowercase>` matching legacy `Get-SourceId`.
pub fn source_id(kind: &str, path: &Path) -> String {
    let norm = path
        .to_string_lossy()
        .replace('/', "\\")
        .trim_end_matches('\\')
        .to_ascii_lowercase();
    format!("{kind}:{norm}")
}

/// Cache filename stem for a game icon (versioned so extractor upgrades invalidate stale PNGs).
pub fn game_icon_cache_hash(
    shortcut_path: &str,
    source: &str,
    icon_index: i32,
    mtime_ticks: i64,
) -> String {
    let key = if !shortcut_path.is_empty() {
        format!("{GAME_ICON_CACHE_VERSION}|{shortcut_path}|{source}|{icon_index}|{mtime_ticks}")
    } else {
        format!("{GAME_ICON_CACHE_VERSION}|{source}|{icon_index}|{mtime_ticks}")
    };
    sha256_hex(key.as_bytes())
}

/// Returns `true` if `path` uses a URI scheme (`scheme://...`).
pub fn is_game_uri(path: &str) -> bool {
    let Some((scheme, _)) = path.split_once("://") else {
        return false;
    };
    let mut chars = scheme.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    first.is_ascii_alphabetic()
        && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '.' | '-'))
}

/// Returns `true` if `path` resides on one of the excluded roots (e.g., `G:\`).
pub fn is_excluded_game_source(path: &Path, excluded_roots: &[String]) -> bool {
    let full = path
        .to_string_lossy()
        .replace('/', "\\")
        .trim_end_matches('\\')
        .to_ascii_lowercase();
    for root in excluded_roots {
        let ex = root
            .replace('/', "\\")
            .trim_end_matches('\\')
            .to_ascii_lowercase();
        if ex.is_empty() {
            continue;
        }
        if full == ex
            || full
                .strip_prefix(&ex)
                .is_some_and(|rest| rest.starts_with('\\'))
        {
            return true;
        }
    }
    false
}

/// Parses a `GamesExcludedDrives` string (comma/semicolon/space separated drive letters like `"G:, H"`).
pub fn parse_excluded_drives(raw: &str) -> Result<Vec<String>> {
    let mut out = Vec::new();
    for tok in raw.split(|c: char| matches!(c, ',' | ';') || c.is_whitespace()) {
        let t = tok.trim();
        if t.is_empty() {
            continue;
        }
        let bytes = t.as_bytes();
        let valid = (bytes.len() == 1 && bytes[0].is_ascii_alphabetic())
            || (bytes.len() == 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':');
        if !valid {
            bail!("invalid GamesExcludedDrives entry: '{t}'");
        }
        let letter = (bytes[0] as char).to_ascii_uppercase();
        out.push(format!("{letter}:\\"));
    }
    Ok(out)
}

// ---------------------------------------------------------------------------
// HoYoPlay 4-game matcher
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HoyoGameInfo {
    pub title: &'static str,
    pub id: &'static str,
    pub exe: &'static str,
}

const HOYO_GAMES: &[(&str, HoyoGameInfo)] = &[
    (
        "star rail",
        HoyoGameInfo {
            title: "Honkai: Star Rail",
            id: "hoyo:starrail",
            exe: "StarRail.exe",
        },
    ),
    (
        "zenless",
        HoyoGameInfo {
            title: "Zenless Zone Zero",
            id: "hoyo:zenless",
            exe: "ZenlessZoneZero.exe",
        },
    ),
    (
        "genshin",
        HoyoGameInfo {
            title: "Genshin Impact",
            id: "hoyo:genshin",
            exe: "GenshinImpact.exe",
        },
    ),
    (
        "honkai 3",
        HoyoGameInfo {
            title: "Honkai Impact 3rd",
            id: "hoyo:honkai3",
            exe: "BH3.exe",
        },
    ),
];

pub fn match_hoyo_folder(name: &str) -> Option<HoyoGameInfo> {
    let lower = name.to_ascii_lowercase();
    HOYO_GAMES
        .iter()
        .find(|(needle, _)| lower.contains(needle))
        .map(|(_, info)| *info)
}

pub fn match_hoyo_exe(exe_name: &str) -> Option<HoyoGameInfo> {
    HOYO_GAMES
        .iter()
        .find(|(_, info)| info.exe.eq_ignore_ascii_case(exe_name))
        .map(|(_, info)| *info)
}

// ---------------------------------------------------------------------------
// Overrides.txt (exact-ID precedence fix over legacy substring matching)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GameOverrideRule {
    pub matcher: String,
    pub is_exact_id: bool,
    pub exact_id_value: String,
    pub title: Option<String>,
    pub category: Option<GameCategory>,
    pub path: Option<String>,
    pub arguments: Option<String>,
    pub working_dir: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedOverride {
    pub title: String,
    pub path: String,
    pub category: Option<GameCategory>,
    pub arguments: String,
    pub working_dir: String,
    pub applied: bool,
    pub matched_exact_id: bool,
}

fn looks_like_full_game_id(s: &str) -> bool {
    let Some((prefix, rest)) = s.split_once(':') else {
        return false;
    };
    if rest.is_empty() || rest.contains(char::is_whitespace) {
        return false;
    }
    matches!(
        prefix.to_ascii_lowercase().as_str(),
        "steam" | "epic" | "hoyo" | "folder" | "shortcut" | "legacy" | "platform"
    )
}

/// Parses `Games/Overrides.txt` supporting both:
/// - exact ID match: `id:<game_id>` OR bare full ID (`steam:730`, `hoyo:zenless`, `folder:<64hex>`, etc.)
/// - legacy case-insensitive substring match against folder/raw name or title.
pub fn parse_game_overrides_rules(text: &str) -> Result<Vec<GameOverrideRule>> {
    let mut rules = Vec::new();
    for line in text.lines() {
        let trimmed = line.trim_start_matches('\u{feff}').trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let parts: Vec<&str> = trimmed.split('|').map(str::trim).collect();
        if parts.len() > 6 {
            bail!("too many override fields in line: {trimmed}");
        }
        let matcher = parts[0];
        if matcher.is_empty() {
            bail!("override match cannot be empty");
        }
        let (is_exact_id, exact_id_value) = if let Some(rest) = matcher
            .strip_prefix("id:")
            .or_else(|| matcher.strip_prefix("ID:"))
            .or_else(|| matcher.strip_prefix("Id:"))
        {
            let v = rest.trim();
            if v.is_empty() {
                bail!("override 'id:' matcher cannot be empty");
            }
            (true, v.to_string())
        } else if looks_like_full_game_id(matcher) {
            (true, matcher.to_string())
        } else {
            (false, String::new())
        };

        let opt = |idx: usize| -> Option<String> {
            parts
                .get(idx)
                .copied()
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned)
        };
        let category = match opt(2) {
            Some(raw) => match GameCategory::parse(&raw) {
                Some(c) => Some(c),
                None => bail!("unknown override category: '{raw}'"),
            },
            None => None,
        };
        rules.push(GameOverrideRule {
            matcher: matcher.to_string(),
            is_exact_id,
            exact_id_value,
            title: opt(1),
            category,
            path: opt(3),
            arguments: opt(4),
            working_dir: opt(5),
        });
    }
    Ok(rules)
}

/// Applies `Overrides.txt` rules with exact-ID precedence:
/// 1. Pass 1: exact case-insensitive match against `game_id` (`id:<game_id>` or full ID).
/// 2. Pass 2 (only if no exact-ID rule matched): case-insensitive substring match against `raw_name` or `default_title`.
pub fn apply_game_override(
    rules: &[GameOverrideRule],
    game_id: &str,
    raw_name: &str,
    default_title: &str,
    default_path: &str,
) -> ResolvedOverride {
    let mut out = ResolvedOverride {
        title: default_title.to_string(),
        path: default_path.to_string(),
        category: None,
        arguments: String::new(),
        working_dir: String::new(),
        applied: false,
        matched_exact_id: false,
    };

    if !game_id.is_empty()
        && let Some(rule) = rules
            .iter()
            .find(|r| r.is_exact_id && r.exact_id_value.eq_ignore_ascii_case(game_id))
    {
        fill_override(&mut out, rule, true);
        return out;
    }

    let raw_lower = raw_name.to_lowercase();
    let title_lower = default_title.to_lowercase();
    if let Some(rule) = rules.iter().find(|r| {
        if r.is_exact_id {
            return false;
        }
        let m = r.matcher.to_lowercase();
        (!raw_lower.is_empty() && raw_lower.contains(&m))
            || (!title_lower.is_empty() && title_lower.contains(&m))
    }) {
        fill_override(&mut out, rule, false);
    }

    out
}

fn fill_override(out: &mut ResolvedOverride, rule: &GameOverrideRule, exact: bool) {
    if let Some(t) = &rule.title {
        out.title = t.clone();
    }
    if let Some(c) = rule.category {
        out.category = Some(c);
    }
    if let Some(p) = &rule.path {
        out.path = p.clone();
    }
    if let Some(a) = &rule.arguments {
        out.arguments = a.clone();
    }
    if let Some(w) = &rule.working_dir {
        out.working_dir = w.clone();
    }
    out.applied = true;
    out.matched_exact_id = exact;
}

// ---------------------------------------------------------------------------
// Steam VDF / ACF parsers
// ---------------------------------------------------------------------------

/// Parses Steam `libraryfolders.vdf`, returning all library paths with `\\` unescaped.
pub fn parse_steam_library_folders_vdf(text: &str) -> Vec<String> {
    let mut paths = Vec::new();
    for line in text.lines() {
        let pairs = extract_vdf_kv_pair(line);
        if let Some((k, v)) = pairs
            && k.eq_ignore_ascii_case("path")
            && !v.is_empty()
        {
            paths.push(v.replace("\\\\", "\\"));
        }
    }
    paths
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SteamManifest {
    pub app_id: String,
    pub name: String,
    pub install_dir: String,
}

/// Parses a Steam `appmanifest_*.acf` file extracting `appid`, `name`, and `installdir`.
pub fn parse_steam_appmanifest_acf(text: &str) -> Result<SteamManifest> {
    let mut app_id = None;
    let mut name = None;
    let mut install_dir = None;

    for line in text.lines() {
        if let Some((k, v)) = extract_vdf_kv_pair(line) {
            if k.eq_ignore_ascii_case("appid") {
                if !v.is_empty() && v.chars().all(|c| c.is_ascii_digit()) {
                    app_id = Some(v);
                }
            } else if k.eq_ignore_ascii_case("name") && !v.is_empty() {
                name = Some(v);
            } else if k.eq_ignore_ascii_case("installdir") && !v.is_empty() {
                install_dir = Some(v);
            }
        }
    }

    match (app_id, name, install_dir) {
        (Some(app_id), Some(name), Some(install_dir)) => Ok(SteamManifest {
            app_id,
            name,
            install_dir,
        }),
        _ => bail!("invalid Steam appmanifest: missing appid, name, or installdir"),
    }
}

fn extract_vdf_kv_pair(line: &str) -> Option<(String, String)> {
    let mut parts = Vec::new();
    let bytes = line.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() && parts.len() < 2 {
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() || bytes[i] != b'"' {
            return None;
        }
        i += 1;
        let start = i;
        while i < bytes.len() && bytes[i] != b'"' {
            if bytes[i] == b'\\' && i + 1 < bytes.len() && bytes[i + 1] == b'"' {
                i += 2;
            } else {
                i += 1;
            }
        }
        if i >= bytes.len() {
            return None;
        }
        parts.push(line[start..i].replace("\\\"", "\""));
        i += 1;
    }
    if parts.len() == 2 {
        let mut it = parts.into_iter();
        Some((it.next()?, it.next()?))
    } else {
        None
    }
}

/// Returns `true` for non-game Steam entries excluded by `GameDiscovery.ps1`.
pub fn is_excluded_steam_title(title: &str) -> bool {
    let lower = title.to_ascii_lowercase();
    const SKIP: &[&str] = &[
        "wallpaper engine",
        "common redistributables",
        "dedicated server",
        "steamworks",
        "steamvr",
        "proton",
        "soundtrack",
        "benchmark",
    ];
    SKIP.iter().any(|s| lower.contains(s))
}

/// Cleans verbose Steam display title prefixes/suffixes matching legacy rules.
pub fn clean_steam_title(title: &str) -> String {
    let s = strip_ci_substring(title, "The Elder Scrolls V:");
    let s = strip_ci_substring(&s, ": Pretty Derby");
    s.trim().to_string()
}

fn strip_ci_substring(input: &str, needle: &str) -> String {
    let lower = input.to_ascii_lowercase();
    let needle_lower = needle.to_ascii_lowercase();
    let mut out = String::with_capacity(input.len());
    let mut cursor = 0usize;
    while let Some(rel) = lower[cursor..].find(&needle_lower) {
        let pos = cursor + rel;
        out.push_str(&input[cursor..pos]);
        cursor = pos + needle.len();
        // Also eat horizontal spaces right after "The Elder Scrolls V:" if present.
        if needle.ends_with(':') {
            while cursor < input.len() && input.as_bytes()[cursor] == b' ' {
                cursor += 1;
            }
        }
    }
    out.push_str(&input[cursor..]);
    out
}

/// Cleans a game folder or shortcut title (` - GOG...`, `(...)`, `[...]`).
pub fn clean_game_title(raw: &str) -> String {
    let lower = raw.to_ascii_lowercase();
    let cut = if let Some(idx) = lower.find("- gog") {
        let before = raw[..idx].trim_end();
        let after = &lower[idx + 5..];
        if after.is_empty() || !after.chars().next().is_some_and(|c| c.is_alphanumeric()) {
            before
        } else {
            raw
        }
    } else {
        raw
    };
    let mut out = String::with_capacity(cut.len());
    let mut paren_depth = 0usize;
    let mut bracket_depth = 0usize;
    for c in cut.chars() {
        match c {
            '(' => paren_depth += 1,
            ')' if paren_depth > 0 => paren_depth -= 1,
            '[' => bracket_depth += 1,
            ']' if bracket_depth > 0 => bracket_depth -= 1,
            _ if paren_depth == 0 && bracket_depth == 0 => out.push(c),
            _ => {}
        }
    }
    let cleaned = out.split_whitespace().collect::<Vec<_>>().join(" ");
    if cleaned.is_empty() {
        raw.trim().to_string()
    } else {
        cleaned
    }
}

// ---------------------------------------------------------------------------
// Epic v2 (installations.jsonl + catalog-cache.json capped at 16 MiB) & v1 (*.item)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EpicManifest {
    pub id: String,
    pub identity: String,
    pub title: String,
    pub install_dir: String,
    pub launch_uri: String,
}

/// Parses Epic v2 `cache/prod/catalog-cache.json` enforcing the strict 16 MiB cap.
pub fn parse_epic_catalog_cache_json(bytes: &[u8]) -> Result<BTreeMap<String, String>> {
    if bytes.len() as u64 > EPIC_CATALOG_CACHE_MAX_BYTES {
        bail!(
            "Epic catalog-cache.json exceeded {} byte cap ({} bytes)",
            EPIC_CATALOG_CACHE_MAX_BYTES,
            bytes.len()
        );
    }
    let root: Value =
        serde_json::from_slice(bytes).context("parsing Epic catalog-cache.json")?;
    let mut titles = BTreeMap::new();
    if let Some(items) = root.get("items").and_then(Value::as_object) {
        for (key, val) in items {
            if let Some(item_obj) = val.get("item").and_then(Value::as_object)
                && let Some(title) = item_obj.get("title").and_then(Value::as_str)
                && !title.is_empty()
            {
                if !key.is_empty() {
                    titles.insert(key.clone(), title.to_string());
                }
                if let Some(item_id) = item_obj.get("id").and_then(Value::as_str)
                    && !item_id.is_empty()
                {
                    titles.insert(item_id.to_string(), title.to_string());
                }
            }
        }
    }
    Ok(titles)
}

/// Parses Epic v2 `installations.jsonl` where later records supersede earlier ones by key.
pub fn parse_epic_v2_installations_jsonl(
    text: &str,
    catalog_titles: &BTreeMap<String, String>,
) -> Result<Vec<EpicManifest>> {
    let mut latest: BTreeMap<String, Value> = BTreeMap::new();
    for line in text.lines() {
        let trimmed = line.trim_start_matches('\u{feff}').trim();
        if trimmed.is_empty() {
            continue;
        }
        let entry: Value =
            serde_json::from_str(trimmed).context("parsing Epic v2 installations.jsonl line")?;
        let obj = entry
            .as_object()
            .context("Epic v2 installations.jsonl line is not a JSON object")?;
        let has_entries = obj.contains_key("entries");
        let inst_id = obj.get("installationId").and_then(Value::as_str).unwrap_or("");
        let ns = obj.get("namespace").and_then(Value::as_str).unwrap_or("");
        let item_id = obj.get("itemId").and_then(Value::as_str).unwrap_or("");
        let artifact = obj.get("artifactId").and_then(Value::as_str).unwrap_or("");
        let dir = obj.get("dir").and_then(Value::as_str).unwrap_or("");
        if has_entries && inst_id.is_empty() && artifact.is_empty() && dir.is_empty() {
            continue;
        }
        let key = if !inst_id.is_empty() {
            inst_id.to_string()
        } else if !ns.is_empty() && !item_id.is_empty() && !artifact.is_empty() {
            format!("{ns}:{item_id}:{artifact}")
        } else {
            bail!("invalid Epic v2 manifest entry in installations.jsonl");
        };
        latest.insert(key, entry);
    }

    let mut manifests = Vec::new();
    for entry in latest.into_values() {
        let complete = entry.get("complete").and_then(Value::as_bool) == Some(true);
        let removed = entry.get("removed").and_then(Value::as_bool) == Some(true);
        let deleted = entry.get("deleted").and_then(Value::as_bool) == Some(true);
        let uninstalled = entry.get("uninstalled").and_then(Value::as_bool) == Some(true);
        if !complete || removed || deleted || uninstalled {
            continue;
        }
        if let Some(platform) = entry.get("platform").and_then(Value::as_str)
            && !platform.is_empty()
            && platform != "Windows"
        {
            continue;
        }
        let dir = entry
            .get("dir")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .context("Epic v2 entry missing dir")?;
        let ns = entry
            .get("namespace")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .context("Epic v2 entry missing namespace")?;
        let item_id = entry
            .get("itemId")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .context("Epic v2 entry missing itemId")?;
        let artifact = entry
            .get("artifactId")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .context("Epic v2 entry missing artifactId")?;

        let display_name = if let Some(title) = catalog_titles.get(item_id).filter(|s| !s.is_empty())
        {
            title.clone()
        } else if !is_hex_32(artifact) {
            artifact.to_string()
        } else {
            dir.trim_end_matches(['\\', '/'])
                .rsplit(['\\', '/'])
                .next()
                .unwrap_or(artifact)
                .to_string()
        };

        let identity = format!("{ns}:{item_id}:{artifact}");
        let launch_uri = format!(
            "com.epicgames.launcher://apps/{}?action=launch&silent=true",
            percent_encode_query(&identity)
        );
        manifests.push(EpicManifest {
            id: game_id("epic", &identity),
            identity,
            title: display_name,
            install_dir: dir.to_string(),
            launch_uri,
        });
    }
    Ok(manifests)
}

/// Parses a single Epic v1 `*.item` JSON manifest.
pub fn parse_epic_v1_item_json(text: &str) -> Result<Option<EpicManifest>> {
    let item: Value = serde_json::from_str(text.trim_start_matches('\u{feff}'))
        .context("parsing Epic v1 .item JSON")?;
    if item.get("bIsApplication").and_then(Value::as_bool) == Some(false) {
        return Ok(None);
    }
    if item.get("bIsIncompleteInstall").and_then(Value::as_bool) == Some(true) {
        return Ok(None);
    }
    let display = item
        .get("DisplayName")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .context("Epic v1 manifest missing DisplayName")?;
    let install = item
        .get("InstallLocation")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .context("Epic v1 manifest missing InstallLocation")?;
    let app_name = item
        .get("AppName")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .context("Epic v1 manifest missing AppName")?;
    let ns = item
        .get("CatalogNamespace")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .context("Epic v1 manifest missing CatalogNamespace")?;
    let item_id = item
        .get("CatalogItemId")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .context("Epic v1 manifest missing CatalogItemId")?;

    let identity = format!("{ns}:{item_id}:{app_name}");
    let launch_uri = format!(
        "com.epicgames.launcher://apps/{}?action=launch&silent=true",
        percent_encode_query(&identity)
    );
    Ok(Some(EpicManifest {
        id: game_id("epic", &identity),
        identity,
        title: display.to_string(),
        install_dir: install.to_string(),
        launch_uri,
    }))
}

fn is_hex_32(s: &str) -> bool {
    s.len() == 32 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Extracts an Epic `namespace:itemId:artifactId` identity from a `com.epicgames.launcher://apps/...` URL.
pub fn parse_epic_launch_url_identity(url: &str) -> Option<String> {
    const PREFIX: &str = "com.epicgames.launcher://apps/";
    let rest = url
        .get(..PREFIX.len())
        .filter(|p| p.eq_ignore_ascii_case(PREFIX))
        .and_then(|_| url.get(PREFIX.len()..))?;
    let (encoded_id, query_and_frag) = rest.split_once('?')?;
    let query = query_and_frag.split('#').next().unwrap_or(query_and_frag);
    let has_launch = query.split('&').any(|kv| kv.eq_ignore_ascii_case("action=launch"));
    if !has_launch {
        return None;
    }
    let decoded = percent_decode(encoded_id);
    let parts: Vec<&str> = decoded.split(':').collect();
    if parts.len() == 3 && parts.iter().all(|p| !p.is_empty()) {
        Some(decoded)
    } else {
        None
    }
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2]))
        {
            out.push((hi << 4) | lo);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

// ---------------------------------------------------------------------------
// Standalone BFS exe heuristic scorer
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CandidateExe {
    pub path: String,
    pub file_name: String,
    pub base_name: String,
    pub dir: String,
    pub size_bytes: u64,
    pub has_unity_data: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GameTargetChoice {
    pub path: String,
    pub confidence: String,
    pub score: i64,
}

/// Excludes installer/helper/crash/redist executables matching `GameDiscovery.ps1`.
pub fn is_excluded_game_exe(file_name: &str) -> bool {
    let lower = file_name.to_ascii_lowercase();
    if lower.starts_with("7za") || lower == "scc.exe" || lower.starts_with("redmod") {
        return true;
    }
    if lower.ends_with("diag.exe") || lower.ends_with("editor.exe") {
        return true;
    }
    const TOKENS: &[&str] = &[
        "unins",
        "uninstall",
        "setup",
        "installer",
        "wizard",
        "quicksfv",
        "verify",
        "crash",
        "dump",
        "easyanticheat",
        "codsecure",
        "codbroker",
        "downloader",
        "updater",
        "patcher",
        "vc_redist",
        "dxwebsetup",
        "dotnet",
        "ue4prereq",
        "language",
        "changer",
        "benchmark",
        "server",
        "config",
        "errorreporter",
        "artbook",
        "soundtrack",
        "steamdiag",
        "diagnostic",
        "manual",
        "modmanager",
    ];
    TOKENS.iter().any(|t| lower.contains(t))
}

/// Excludes auxiliary binaries when picking a fallback icon executable.
pub fn is_excluded_icon_exe(file_name: &str) -> bool {
    let lower = file_name.to_ascii_lowercase();
    lower.contains("helper")
        || lower.contains("cef")
        || lower.contains("unitycrash")
        || lower.contains("launcher")
}

/// Matches recognizable play batch scripts (`!start*.bat`, `play.bat`, `launch.bat`, `start.bat`).
pub fn is_play_script(file_name: &str) -> bool {
    let lower = file_name.to_ascii_lowercase();
    let Some(stem) = lower.strip_suffix(".bat") else {
        return false;
    };
    const BAD: &[&str] = &["verify", "install", "setup", "language", "redist"];
    if BAD.iter().any(|b| lower.contains(b)) {
        return false;
    }
    stem.starts_with("!start") || matches!(stem, "play" | "launch" | "start")
}

/// Parses `Button.Launch=<APP_PATH>\<rel>` from `Launcher.ini`.
pub fn parse_launcher_ini_target(ini_text: &str) -> Option<String> {
    for line in ini_text.lines() {
        let trimmed = line.trim();
        let Some((k, v)) = trimmed.split_once('=') else {
            continue;
        };
        if !k.trim().eq_ignore_ascii_case("Button.Launch") {
            continue;
        }
        let val = v.trim();
        let prefix = "<app_path>\\";
        if val.len() <= prefix.len() || !val[..prefix.len()].eq_ignore_ascii_case(prefix) {
            continue;
        }
        let rel = val[prefix.len()..].trim().trim_matches('"');
        let leaf = rel.rsplit(['\\', '/']).next().unwrap_or(rel).to_ascii_lowercase();
        if leaf.starts_with("hvg.")
            || leaf.starts_with("vbs.")
            || ["install", "setup", "unins", "guide", "verify", "redist", "language", "updater"]
                .iter()
                .any(|bad| leaf.contains(bad))
        {
            continue;
        }
        let is_exe = leaf.ends_with(".exe");
        let is_script = (leaf.ends_with(".bat") || leaf.ends_with(".cmd"))
            && {
                let stem = leaf.rsplit_once('.').map(|(s, _)| s).unwrap_or("");
                stem.starts_with("!start") || matches!(stem, "play" | "launch" | "start")
            };
        if is_exe || is_script {
            return Some(rel.to_string());
        }
    }
    None
}

/// Computes acronym + Roman-numeral acronym (e.g., `Hearts of Iron IV` -> `("hoii", "hoi4")`).
fn title_acronyms(title: &str) -> (String, String) {
    let words: Vec<String> = title
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .map(ToOwned::to_owned)
        .collect();
    let initials: String = words
        .iter()
        .filter_map(|w| w.chars().next())
        .flat_map(char::to_lowercase)
        .collect();
    let roman = if words.len() >= 2 {
        let last = words[words.len() - 1].to_ascii_uppercase();
        let digit = match last.as_str() {
            "II" => Some("2"),
            "III" => Some("3"),
            "IV" => Some("4"),
            "V" => Some("5"),
            "VI" => Some("6"),
            "VII" => Some("7"),
            "VIII" => Some("8"),
            "IX" => Some("9"),
            "X" => Some("10"),
            _ => None,
        };
        if let Some(d) = digit {
            let prefix: String = words[..words.len() - 1]
                .iter()
                .filter_map(|w| w.chars().next())
                .flat_map(char::to_lowercase)
                .collect();
            format!("{prefix}{d}")
        } else {
            initials.clone()
        }
    } else {
        initials.clone()
    };
    (initials, roman)
}

fn normalize_alnum_lower(s: &str) -> String {
    s.chars()
        .filter(|c| c.is_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect()
}

fn matches_acronym_base(base_name: &str, initials: &str, roman_initials: &str) -> bool {
    if initials.len() < 3 {
        return false;
    }
    let lower = base_name.to_ascii_lowercase();
    let stripped = lower
        .strip_suffix("-win64-shipping")
        .or_else(|| lower.strip_suffix("_win64_shipping"))
        .or_else(|| lower.strip_suffix("win64shipping"))
        .unwrap_or(&lower);
    let norm = normalize_alnum_lower(base_name);
    norm == initials || norm == roman_initials || stripped == initials || stripped == roman_initials
}

/// Scores candidate executables inside a standalone game folder matching `GameDiscovery.ps1`.
pub fn score_game_exe(
    exe: &CandidateExe,
    folder_root: &str,
    normalized_title: &str,
    initials: &str,
    roman_initials: &str,
) -> i64 {
    let size_pts = (exe.size_bytes / (1024 * 1024)).min(50) as i64;
    let mut score = size_pts;

    let norm_name = normalize_alnum_lower(&exe.base_name);
    if normalized_title.len() >= 4
        && norm_name.len() >= 4
        && (norm_name.contains(normalized_title) || normalized_title.contains(&norm_name))
    {
        score += 500;
    } else if matches_acronym_base(&exe.base_name, initials, roman_initials) {
        score += 450;
    }

    let file_lower = exe.file_name.to_ascii_lowercase();
    if file_lower == "start_protected_game.exe" {
        score += 650;
    }
    if matches!(file_lower.as_str(), "game.exe" | "launcher.exe" | "start.exe") {
        score += 200;
    }
    if exe.has_unity_data {
        score += 300;
    }
    if file_lower.ends_with("-win64-shipping.exe") {
        score += 100;
    }
    if exe
        .dir
        .trim_end_matches('\\')
        .eq_ignore_ascii_case(folder_root.trim_end_matches('\\'))
    {
        score += 50;
    }
    score
}

/// Selects the best launch target for a standalone/HoYo folder from pre-scanned metadata.
pub fn choose_game_target(
    folder_root: &str,
    title: &str,
    known_exe: Option<&str>,
    metadata_rel_path: Option<&str>,
    exes: &[CandidateExe],
    scripts: &[String],
) -> Option<GameTargetChoice> {
    if let Some(rel) = metadata_rel_path {
        let joined = format!("{}\\{}", folder_root.trim_end_matches('\\'), rel.trim_start_matches('\\'));
        return Some(GameTargetChoice {
            path: joined,
            confidence: "metadata".to_string(),
            score: 10_000,
        });
    }
    if let Some(known) = known_exe
        && !known.is_empty()
    {
        let mut matches: Vec<&CandidateExe> = exes
            .iter()
            .filter(|e| e.file_name.eq_ignore_ascii_case(known))
            .collect();
        matches.sort_by(|a, b| a.path.to_ascii_lowercase().cmp(&b.path.to_ascii_lowercase()));
        if let Some(first) = matches.first() {
            return Some(GameTargetChoice {
                path: first.path.clone(),
                confidence: "known".to_string(),
                score: 9_000,
            });
        }
    }
    if scripts.len() == 1 {
        return Some(GameTargetChoice {
            path: scripts[0].clone(),
            confidence: "script".to_string(),
            score: 8_000,
        });
    }
    if exes.is_empty() {
        return None;
    }
    let normalized_title = normalize_alnum_lower(title);
    let (initials, roman_initials) = title_acronyms(title);

    let mut scored: Vec<(i64, &CandidateExe)> = exes
        .iter()
        .map(|exe| {
            (
                score_game_exe(exe, folder_root, &normalized_title, &initials, &roman_initials),
                exe,
            )
        })
        .collect();
    scored.sort_by(|(sa, ea), (sb, eb)| {
        sb.cmp(sa)
            .then_with(|| ea.path.to_ascii_lowercase().cmp(&eb.path.to_ascii_lowercase()))
    });

    let (best_score, best_exe) = scored[0];
    let uncertain = best_score < 200
        || (scored.len() > 1 && best_score - scored[1].0 < 50);
    Some(GameTargetChoice {
        path: best_exe.path.clone(),
        confidence: if uncertain { "uncertain" } else { "heuristic" }.to_string(),
        score: best_score,
    })
}

/// Returns `true` for desktop shortcuts that point to platform launchers instead of games.
pub fn is_platform_shortcut(
    title: &str,
    target_path: &str,
    url: &str,
    platforms: &[PlatformEntry],
) -> bool {
    if !target_path.is_empty() {
        let t_lower = target_path.replace('/', "\\").to_ascii_lowercase();
        let leaf = t_lower.rsplit('\\').next().unwrap_or(&t_lower);
        if matches!(leaf, "steam.exe" | "epicgameslauncher.exe") {
            return true;
        }
        if t_lower.contains("\\hoyoplay\\launcher.exe") {
            return true;
        }
        if leaf.starts_with("xxmi") && leaf.ends_with(".exe") {
            return true;
        }
    }
    if !url.is_empty() {
        let u = url.trim().trim_end_matches('/').to_ascii_lowercase();
        if u == "steam://open/main" || u == "com.epicgames.launcher:/" || u == "com.epicgames.launcher:" {
            return true;
        }
    }
    let strip_launcher = |s: &str| -> String {
        let t = s.trim();
        let lower = t.to_ascii_lowercase();
        let base = lower.strip_suffix("launcher").map(|x| x.trim_end()).unwrap_or(&lower);
        normalize_alnum_lower(base)
    };
    let t_norm = normalize_alnum_lower(title);
    let t_trim = strip_launcher(title);
    for p in platforms {
        if !p.path.is_empty() {
            if !url.is_empty() && url.eq_ignore_ascii_case(&p.path) {
                return true;
            }
            if !target_path.is_empty()
                && !is_game_uri(&p.path)
                && target_path.eq_ignore_ascii_case(&p.path)
            {
                return true;
            }
        }
        let p_norm = normalize_alnum_lower(&p.title);
        let p_trim = strip_launcher(&p.title);
        if !t_norm.is_empty()
            && (t_norm == p_norm
                || t_trim == p_norm
                || t_norm == p_trim
                || (!p_trim.is_empty() && t_trim == p_trim))
        {
            return true;
        }
    }
    matches!(t_trim.as_str(), "steam" | "epicgames" | "hoyoplay" | "xxmi")
}

// ---------------------------------------------------------------------------
// Dedup & Merge (offline retention, non-desktop > desktop, Fortnite rewrite, .lnk merge)
// ---------------------------------------------------------------------------

pub fn merge_game_sources(
    previous: &[GameRecord],
    results: &[SourceScanResult],
    platforms: &[PlatformEntry],
) -> Vec<GameRecord> {
    let mut prev_by_source: BTreeMap<String, Vec<&GameRecord>> = BTreeMap::new();
    let mut prev_by_id: BTreeMap<String, Vec<&GameRecord>> = BTreeMap::new();
    for p in previous {
        if !p.source.is_empty() {
            prev_by_source
                .entry(p.source.to_ascii_lowercase())
                .or_default()
                .push(p);
        }
        if !p.id.is_empty() {
            prev_by_id
                .entry(p.id.to_ascii_lowercase())
                .or_default()
                .push(p);
        }
    }

    let mut has_failed_steam_source = false;
    let mut all_games: Vec<GameRecord> = Vec::new();
    for res in results {
        if res.kind == GameSourceKind::Steam && !res.success {
            has_failed_steam_source = true;
        }
        if res.success {
            all_games.extend(res.games.iter().cloned());
        } else if let Some(prev_items) = prev_by_source.get(&res.source.to_ascii_lowercase()) {
            for p in prev_items {
                if !is_platform_shortcut(&p.title, &p.path, "", platforms) {
                    let mut copy = (*p).clone();
                    copy.available = false;
                    all_games.push(copy);
                }
            }
        }
    }

    // Collect available Epic Fortnite matches before rewriting standalone Fortnite.
    let epic_fortnite: Vec<(String, String, String)> = all_games
        .iter()
        .filter(|g| g.available && is_epic_fortnite_uri(&g.path))
        .map(|g| (g.id.clone(), g.path.clone(), g.source.clone()))
        .collect();
    let unique_epic_ids: BTreeSet<&str> = epic_fortnite
        .iter()
        .map(|(id, _, _)| id.as_str())
        .collect();

    for game in &mut all_games {
        let leaf = game
            .path
            .replace('/', "\\")
            .rsplit('\\')
            .next()
            .unwrap_or("")
            .to_ascii_lowercase();
        if game.source_kind == GameSourceKind::Standalone
            && game.confidence != "override"
            && leaf == "fortniteclient-win64-shipping.exe"
        {
            if !game.path.is_empty() {
                game.aliases.push(game.path.clone());
            }
            if !game.id.is_empty() {
                game.aliases.push(game.id.clone());
            }
            if unique_epic_ids.len() == 1 {
                let (ref eid, ref epath, ref esource) = epic_fortnite[0];
                game.id = eid.clone();
                game.path = epath.clone();
                game.source = esource.clone();
                game.source_kind = GameSourceKind::Epic;
            } else {
                game.path =
                    "com.epicgames.launcher://apps/Fortnite?action=launch&silent=true".to_string();
                game.source_kind = GameSourceKind::Epic;
            }
            game.arguments.clear();
            game.working_directory.clear();
            game.confidence = "platform".to_string();
        }
    }

    let (desktop_games, primary_games): (Vec<GameRecord>, Vec<GameRecord>) = all_games
        .into_iter()
        .partition(|g| g.source_kind == GameSourceKind::Desktop);

    let mut by_id: BTreeMap<String, GameRecord> = BTreeMap::new();
    for game in primary_games {
        let key = game.id.to_ascii_lowercase();
        match by_id.get(&key) {
            None => {
                by_id.insert(key, game);
            }
            Some(existing) if !existing.available && game.available => {
                by_id.insert(key, game);
            }
            _ => {}
        }
    }

    for mut game in desktop_games {
        let key = game.id.to_ascii_lowercase();
        if game.steam_install_missing && !by_id.contains_key(&key) && !has_failed_steam_source {
            continue;
        }
        if let Some(existing) = by_id.get_mut(&key) {
            if !existing.available && game.available {
                // Desktop copy is live while primary is offline; keep desktop live and fold primary path into aliases.
                if !existing.path.is_empty() {
                    game.aliases.push(existing.path.clone());
                }
                game.aliases.extend(existing.aliases.iter().cloned());
                *existing = game;
            } else {
                // Non-desktop beats desktop: merge losing desktop path into primary's aliases.
                if !game.path.is_empty() {
                    existing.aliases.push(game.path.clone());
                }
                existing.aliases.extend(game.aliases.into_iter());
            }
            continue;
        }

        // Plain `.lnk` shortcut merging against unique available non-desktop game by target path.
        let is_plain_lnk = game.confidence == "shortcut"
            && game.path.to_ascii_lowercase().ends_with(".lnk")
            && game.arguments.is_empty()
            && game.working_directory.is_empty();

        if is_plain_lnk {
            let matching_keys: Vec<String> = by_id
                .iter()
                .filter(|(_, primary)| {
                    if !primary.available || !primary.arguments.is_empty() {
                        return false;
                    }
                    if game.presentation_override
                        && (primary.title != game.title || primary.category != game.category)
                    {
                        return false;
                    }
                    if !primary
                        .working_directory
                        .trim_end_matches('\\')
                        .eq_ignore_ascii_case(primary.folder.trim_end_matches('\\'))
                    {
                        return false;
                    }
                    let path_matches = game
                        .aliases
                        .iter()
                        .any(|a| a.eq_ignore_ascii_case(&primary.path));
                    let launcher_exe = format!(
                        "{}\\Launcher.exe",
                        primary.folder.trim_end_matches('\\')
                    );
                    let meta_matches = primary.confidence == "metadata"
                        && primary.folder.eq_ignore_ascii_case(&game.folder)
                        && primary.title == game.title
                        && primary.category == game.category
                        && game
                            .aliases
                            .iter()
                            .any(|a| a.eq_ignore_ascii_case(&launcher_exe));
                    path_matches || meta_matches
                })
                .map(|(k, _)| k.clone())
                .collect();

            if matching_keys.len() == 1 {
                let target = by_id.get_mut(&matching_keys[0]).unwrap();
                if !game.path.is_empty() {
                    target.aliases.push(game.path);
                }
                if !game.id.is_empty() {
                    target.aliases.push(game.id);
                }
                target.aliases.extend(game.aliases);
                continue;
            }
        }

        by_id.insert(key, game);
    }

    let mut out = Vec::with_capacity(by_id.len());
    for (_, mut game) in by_id {
        let mut seen: BTreeSet<String> = BTreeSet::new();
        if !game.path.is_empty() {
            seen.insert(game.path.to_ascii_lowercase());
        }
        let mut unique_aliases: Vec<String> = Vec::new();
        let mut push_alias = |a: &str| {
            if !a.is_empty() && seen.insert(a.to_ascii_lowercase()) {
                unique_aliases.push(a.to_string());
            }
        };
        for a in game.aliases.clone() {
            push_alias(&a);
        }
        if let Some(olds) = prev_by_id.get(&game.id.to_ascii_lowercase()) {
            for old in olds {
                push_alias(&old.path);
                for a in &old.aliases {
                    push_alias(a);
                }
            }
        }
        unique_aliases.sort_by_key(|a| a.to_ascii_lowercase());
        game.aliases = unique_aliases;
        out.push(game);
    }
    out.sort_by(|a, b| {
        a.category
            .sort_order()
            .cmp(&b.category.sort_order())
            .then_with(|| a.title.to_ascii_lowercase().cmp(&b.title.to_ascii_lowercase()))
            .then_with(|| a.id.cmp(&b.id))
    });
    out
}

fn is_epic_fortnite_uri(uri: &str) -> bool {
    let lower = uri.to_ascii_lowercase();
    let Some(rest) = lower.strip_prefix("com.epicgames.launcher://apps/") else {
        return false;
    };
    let Some((target, _)) = rest.split_once('?') else {
        return false;
    };
    target == "fortnite" || target.ends_with("%3afortnite") || target.ends_with(":fortnite")
}

// ---------------------------------------------------------------------------
// Categorization & Genre Cache v3 (`RPG > STRATEGY > ACTION` tie-break)
// ---------------------------------------------------------------------------

/// Resolves category from weighted provider tags/genres.
/// Uses strongest signal per bucket (never additive), tie-break `RPG > STRATEGY > ACTION`.
pub fn resolve_metadata_category(signals: &[(&str, f64)]) -> Option<GameCategory> {
    let mut rpg = 0.0f64;
    let mut strategy = 0.0f64;
    let mut action = 0.0f64;

    for &(raw_name, weight) in signals {
        if !weight.is_finite() || weight <= 0.0 {
            continue;
        }
        let name = raw_name.trim().to_ascii_lowercase();
        let slot = match name.as_str() {
            "adventure" | "jrpg" | "rpg" | "action rpg" | "mmorpg" | "party-based rpg"
            | "crpg" | "visual novel" => &mut rpg,
            "strategy" | "grand strategy" | "4x" | "rts" | "turn-based strategy" | "colony sim"
            | "city builder" | "management" | "base building" | "simulation" | "wargame" => {
                &mut strategy
            }
            "action" | "fps" | "shooter" | "hero shooter" | "tactical shooter"
            | "third-person shooter" | "combat flight" | "flight" | "battle royale"
            | "arena shooter" | "hack and slash" | "fighting" => &mut action,
            _ => continue,
        };
        if weight > *slot {
            *slot = weight;
        }
    }

    let mut winner: Option<GameCategory> = None;
    let mut best = 0.0f64;
    for (cat, score) in [
        (GameCategory::Rpg, rpg),
        (GameCategory::Strategy, strategy),
        (GameCategory::Action, action),
    ] {
        if score > best {
            best = score;
            winner = Some(cat);
        }
    }
    winner
}

/// Parses SteamSpy JSON (`{"tags": {"RPG": 500, ...}}`) into `Option<GameCategory>`.
pub fn parse_steamspy_category_json(bytes: &[u8]) -> Option<(bool, Option<GameCategory>)> {
    let root: Value = serde_json::from_slice(bytes).ok()?;
    let tags = root.get("tags")?.as_object()?;
    let signals: Vec<(&str, f64)> = tags
        .iter()
        .filter_map(|(k, v)| v.as_f64().map(|w| (k.as_str(), w)))
        .collect();
    Some((true, resolve_metadata_category(&signals)))
}

/// Parses Steam Store genres JSON (`{"<appid>": {"success": true, "data": {"genres": [...]}}}`).
pub fn parse_steam_store_category_json(
    bytes: &[u8],
    app_id: &str,
) -> Option<(bool, Option<GameCategory>)> {
    let root: Value = serde_json::from_slice(bytes).ok()?;
    let app_obj = root.get(app_id)?;
    if app_obj.get("success").and_then(Value::as_bool) != Some(true) {
        return None;
    }
    let genres = app_obj.get("data")?.get("genres")?.as_array()?;
    let signals: Vec<(&str, f64)> = genres
        .iter()
        .filter_map(|g| g.get("description").and_then(Value::as_str).map(|d| (d, 1.0)))
        .collect();
    Some((true, resolve_metadata_category(&signals)))
}

/// Keyword fallback matching `ScanGames.ps1`'s `Resolve-GameCategory`.
pub fn categorize_game_by_title(title: &str) -> GameCategory {
    let lower = title.to_lowercase();
    const RPG_TOKENS: &[&str] = &[
        "wuthering waves",
        "honkai",
        "zenless zone zero",
        "arknights endfield",
        "witcher",
        "skyrim",
        "genshin impact",
        "cyberpunk 2077",
        "elden ring",
        "final fantasy",
        "dragon age",
        "dragon quest",
        "rpg",
        "tales of",
        "umamusume",
        "blue archive",
        "nikke",
        "atelier",
        "granblue fantasy",
    ];
    if RPG_TOKENS
        .iter()
        .any(|t| crate::apps::contains_word(&lower, t))
        || has_persona_digit(&lower)
    {
        return GameCategory::Rpg;
    }
    const ACTION_TOKENS: &[&str] = &[
        "counter-strike",
        "delta force",
        "call of duty",
        "far cry",
        "ace combat",
        "battlefield",
        "apex legends",
        "valorant",
        "overwatch",
        "doom",
        "halo",
        "sniper",
        "shooter",
        "fps",
        "armored core",
        "fortnite",
        "pubg",
        "rainbow six",
        "marvel rivals",
        "helldivers",
    ];
    if ACTION_TOKENS
        .iter()
        .any(|t| crate::apps::contains_word(&lower, t))
    {
        return GameCategory::Action;
    }
    const STRATEGY_TOKENS: &[&str] = &[
        "hearts of iron",
        "stellaris",
        "rimworld",
        "civilization",
        "total war",
        "simcity",
        "the sims",
        "simulator",
        "inzoi",
        "crusader kings",
        "europa universalis",
        "age of empires",
        "age of mythology",
        "factorio",
        "satisfactory",
        "frostpunk",
        "manor lords",
        "strategy",
    ];
    if STRATEGY_TOKENS
        .iter()
        .any(|t| crate::apps::contains_word(&lower, t))
        || lower.contains("cities skylines")
        || lower.contains("cities: skylines")
    {
        return GameCategory::Strategy;
    }
    GameCategory::Other
}

fn has_persona_digit(lower: &str) -> bool {
    let mut start = 0usize;
    while let Some(rel) = lower[start..].find("persona ") {
        let pos = start + rel;
        let after = &lower[pos + 8..];
        if after.chars().next().is_some_and(|c| c.is_ascii_digit()) {
            let left_ok = lower[..pos]
                .chars()
                .next_back()
                .is_none_or(|c| !c.is_alphanumeric());
            if left_ok {
                return true;
            }
        }
        start = pos + 8;
    }
    false
}

/// Persisted `steam_genres.json` cache entry (v3).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GenreCacheEntry {
    #[serde(rename = "Version")]
    pub version: u32,
    #[serde(rename = "Category")]
    pub category: String,
    #[serde(rename = "Source")]
    pub source: String,
    #[serde(rename = "ExpiresUtc", default)]
    pub expires_utc: String,
}

/// `steam_genres.json` v3 cache supporting 30 d TTL categorized and 1 d negative cache.
#[derive(Debug, Clone, Default)]
pub struct GenreCache {
    pub entries: BTreeMap<String, GenreCacheEntry>,
    pub dirty: bool,
}

impl GenreCache {
    pub fn load(path: &Path) -> Self {
        let Ok(bytes) = fs::read(path) else {
            return Self::default();
        };
        Self::parse_json(&bytes)
    }

    pub fn parse_json(bytes: &[u8]) -> Self {
        let Ok(Value::Object(map)) = serde_json::from_slice(bytes) else {
            return Self::default();
        };
        let mut entries = BTreeMap::new();
        for (app_id, val) in map {
            if let Some(s) = val.as_str() {
                entries.insert(
                    app_id,
                    GenreCacheEntry {
                        version: 0,
                        category: s.to_string(),
                        source: "legacy".to_string(),
                        expires_utc: String::new(),
                    },
                );
            } else if let Ok(entry) = serde_json::from_value::<GenreCacheEntry>(val) {
                entries.insert(app_id, entry);
            }
        }
        Self {
            entries,
            dirty: false,
        }
    }

    /// Returns `(fresh_hit, last_known_category)`.
    pub fn lookup(&self, app_id: &str, now_unix: i64) -> (bool, Option<GameCategory>) {
        let Some(entry) = self.entries.get(app_id) else {
            return (false, None);
        };
        let last_known = match GameCategory::parse(&entry.category) {
            Some(c @ (GameCategory::Rpg | GameCategory::Action | GameCategory::Strategy)) => {
                Some(c)
            }
            _ => None,
        };
        let fresh = entry.version == GENRE_CACHE_VERSION
            && entry
                .expires_utc
                .parse::<jiff::Timestamp>()
                .is_ok_and(|ts| ts.as_second() > now_unix);
        (fresh, last_known)
    }

    /// Stores a lookup result ONLY if `category.is_some()` (30 d TTL) OR both SteamSpy and
    /// Steam Store succeeded (1 d negative cache as `OTHER`).
    pub fn record_outcome(
        &mut self,
        app_id: &str,
        category: Option<GameCategory>,
        source: &str,
        spy_succeeded: bool,
        store_succeeded: bool,
        now_unix: i64,
    ) -> bool {
        if category.is_none() && !(spy_succeeded && store_succeeded) {
            return false;
        }
        let ttl = if category.is_some() {
            GENRE_TTL_CATEGORIZED_SECS
        } else {
            GENRE_TTL_NEGATIVE_SECS
        };
        let expires = jiff::Timestamp::from_second(now_unix.saturating_add(ttl))
            .map(|t| t.to_string())
            .unwrap_or_default();
        self.entries.insert(
            app_id.to_string(),
            GenreCacheEntry {
                version: GENRE_CACHE_VERSION,
                category: category.unwrap_or(GameCategory::Other).as_str().to_string(),
                source: if category.is_some() {
                    source.to_string()
                } else {
                    "SteamSpy+SteamStore".to_string()
                },
                expires_utc: expires,
            },
        );
        self.dirty = true;
        true
    }

    pub fn save_atomic(&mut self, path: &Path) -> Result<()> {
        let bytes = serde_json::to_vec_pretty(&self.entries)
            .context("serializing steam_genres.json")?;
        write_bytes_atomic(path, &bytes)?;
        self.dirty = false;
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Favorites / Preferences / Recent MRU persistence
// ---------------------------------------------------------------------------

pub fn format_game_favorites(entries: &[GameFavoriteEntry]) -> String {
    let mut out = String::from("# GameHub favorites v2: ID, title, previous path (tab separated)\n");
    for e in entries {
        out.push_str(&format!("{}\t{}\t{}\n", e.id, e.title, e.path));
    }
    out
}

pub fn save_game_favorites(path: &Path, entries: &[GameFavoriteEntry], limit: usize) -> Result<()> {
    let capped = &entries[..entries.len().min(clamp_favorite_limit(limit))];
    write_bytes_atomic(path, format_game_favorites(capped).as_bytes())
}

pub fn format_game_preferences(entries: &[GamePrefEntry]) -> String {
    let mut sorted = entries.to_vec();
    sorted.sort_by(|a, b| a.id.cmp(&b.id));
    let mut out = String::new();
    for e in sorted {
        out.push_str(&format!(
            "{}\t{}\t{}\n",
            e.id,
            u8::from(e.hidden),
            e.category.as_deref().unwrap_or("")
        ));
    }
    out
}

pub fn save_game_preferences(path: &Path, entries: &[GamePrefEntry]) -> Result<()> {
    write_bytes_atomic(path, format_game_preferences(entries).as_bytes())
}

/// Inserts `game_id` at the head of the MRU list, deduplicating and capping at `GAME_MAX_RECENT` (4).
pub fn push_recent_game(recents: &mut Vec<String>, game_id: &str) {
    let id = game_id.trim();
    if id.is_empty() {
        return;
    }
    recents.retain(|r| !r.eq_ignore_ascii_case(id));
    recents.insert(0, id.to_string());
    recents.truncate(GAME_MAX_RECENT);
}

pub fn load_recent_games(path: &Path) -> Vec<String> {
    let Ok(text) = fs::read_to_string(path) else {
        return Vec::new();
    };
    text.lines()
        .map(|l| l.trim_start_matches('\u{feff}').trim())
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .take(GAME_MAX_RECENT)
        .map(ToOwned::to_owned)
        .collect()
}

pub fn save_recent_games(path: &Path, recents: &[String]) -> Result<()> {
    let capped: Vec<&str> = recents
        .iter()
        .map(String::as_str)
        .take(GAME_MAX_RECENT)
        .collect();
    let mut out = capped.join("\n");
    if !out.is_empty() {
        out.push('\n');
    }
    write_bytes_atomic(path, out.as_bytes())
}

pub fn save_game_catalog(path: &Path, catalog: &GameCatalog) -> Result<()> {
    let bytes = serde_json::to_vec_pretty(catalog).context("serializing games-catalog.json")?;
    write_bytes_atomic(path, &bytes)
}

pub fn load_game_catalog(path: &Path) -> Result<Option<GameCatalog>> {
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
    fn steam_vdf_and_acf_parsing() {
        let vdf = r#"
"libraryfolders"
{
    "0"
    {
        "path"        "C:\\Program Files (x86)\\Steam"
    }
    "1"
    {
        "path"        "D:\\SteamLibrary"
    }
}
"#;
        let libs = parse_steam_library_folders_vdf(vdf);
        assert_eq!(
            libs,
            vec![r"C:\Program Files (x86)\Steam", r"D:\SteamLibrary"]
        );

        let acf = r#"
"AppState"
{
    "appid"      "489830"
    "name"       "The Elder Scrolls V: Skyrim Special Edition"
    "installdir" "Skyrim Special Edition"
}
"#;
        let m = parse_steam_appmanifest_acf(acf).unwrap();
        assert_eq!(m.app_id, "489830");
        assert_eq!(clean_steam_title(&m.name), "Skyrim Special Edition");
        assert_eq!(m.install_dir, "Skyrim Special Edition");
        assert!(is_excluded_steam_title("Wallpaper Engine"));
        assert!(!is_excluded_steam_title("RimWorld"));
    }

    #[test]
    fn epic_v2_and_v1_parsing_and_16mib_cap() {
        let catalog_json = br#"{
            "items": {
                "itemA": { "item": { "id": "itemA", "title": "Fortnite" } }
            }
        }"#;
        let titles = parse_epic_catalog_cache_json(catalog_json).unwrap();
        assert_eq!(titles.get("itemA").map(String::as_str), Some("Fortnite"));

        let oversized = vec![b' '; EPIC_CATALOG_CACHE_MAX_BYTES as usize + 1];
        assert!(parse_epic_catalog_cache_json(&oversized).is_err());

        let jsonl = r#"{"entries":[]}
{"installationId":"i1","namespace":"fn","itemId":"itemA","artifactId":"Fortnite","dir":"D:\\Games\\Fortnite","complete":true,"platform":"Windows"}
{"installationId":"i2","namespace":"ns","itemId":"itemB","artifactId":"OldGame","dir":"D:\\Games\\Old","complete":true,"removed":true}
"#;
        let v2 = parse_epic_v2_installations_jsonl(jsonl, &titles).unwrap();
        assert_eq!(v2.len(), 1);
        assert_eq!(v2[0].title, "Fortnite");
        assert_eq!(
            v2[0].launch_uri,
            "com.epicgames.launcher://apps/fn%3AitemA%3AFortnite?action=launch&silent=true"
        );
        assert_eq!(
            parse_epic_launch_url_identity(&v2[0].launch_uri).as_deref(),
            Some("fn:itemA:Fortnite")
        );

        let v1_item = r#"{
            "bIsApplication": true,
            "bIsIncompleteInstall": false,
            "DisplayName": "Alan Wake 2",
            "InstallLocation": "D:\\Games\\AW2",
            "AppName": "AW2App",
            "CatalogNamespace": "ns1",
            "CatalogItemId": "id1"
        }"#;
        let v1 = parse_epic_v1_item_json(v1_item).unwrap().unwrap();
        assert_eq!(v1.title, "Alan Wake 2");
        assert_eq!(v1.id, game_id("epic", "ns1:id1:AW2App"));
    }

    #[test]
    fn exe_heuristic_scoring_and_uncertain_threshold() {
        let root = r"D:\Games\My Game";
        let exes = vec![
            CandidateExe {
                path: format!(r"{root}\start_protected_game.exe"),
                file_name: "start_protected_game.exe".to_string(),
                base_name: "start_protected_game".to_string(),
                dir: root.to_string(),
                size_bytes: 2 * 1024 * 1024,
                has_unity_data: false,
            },
            CandidateExe {
                path: format!(r"{root}\Game\Binaries\Win64\MyGame-Win64-Shipping.exe"),
                file_name: "MyGame-Win64-Shipping.exe".to_string(),
                base_name: "MyGame-Win64-Shipping".to_string(),
                dir: format!(r"{root}\Game\Binaries\Win64"),
                size_bytes: 60 * 1024 * 1024,
                has_unity_data: false,
            },
        ];
        // start_protected_game: 2 + 650 + 50 = 702
        // MyGame-Win64-Shipping: 50 + 500 + 100 = 650 -> margin 52 (>= 50), heuristic!
        let choice = choose_game_target(root, "My Game", None, None, &exes, &[]).unwrap();
        assert!(choice.path.ends_with("start_protected_game.exe"));
        assert_eq!(choice.confidence, "heuristic");
        assert_eq!(choice.score, 702);

        // Low score (< 200) -> uncertain.
        let low = vec![CandidateExe {
            path: format!(r"{root}\AmericasLauncher.exe"),
            file_name: "AmericasLauncher.exe".to_string(),
            base_name: "AmericasLauncher".to_string(),
            dir: root.to_string(),
            size_bytes: 1024,
            has_unity_data: false,
        }];
        let c_low = choose_game_target(root, "Grand Theft Auto VI", None, None, &low, &[]).unwrap();
        assert_eq!(c_low.confidence, "uncertain");

        // Unity *_Data + acronym Roman numeral (HOI4)
        let hoi = vec![CandidateExe {
            path: r"D:\Games\HOI\hoi4.exe".to_string(),
            file_name: "hoi4.exe".to_string(),
            base_name: "hoi4".to_string(),
            dir: r"D:\Games\HOI".to_string(),
            size_bytes: 10 * 1024 * 1024,
            has_unity_data: true,
        }];
        let c_hoi =
            choose_game_target(r"D:\Games\HOI", "Hearts of Iron IV", None, None, &hoi, &[])
                .unwrap();
        assert_eq!(c_hoi.score, 10 + 450 + 300 + 50);
    }

    #[test]
    fn overrides_exact_id_beats_substring_regardless_of_line_order() {
        let rules = parse_game_overrides_rules(
            r#"
# Broad substring rule appears FIRST
Witcher | Substring Title | ACTION |
# Exact id: rule appears SECOND and MUST win!
id:steam:292030 | The Witcher 3 Exact | RPG |
# Bare full ID also counts as exact ID
steam:730 | CS2 Bare ID | ACTION |
"#,
        )
        .unwrap();

        let exact = apply_game_override(
            &rules,
            "steam:292030",
            "The Witcher 3",
            "The Witcher 3",
            "steam://rungameid/292030",
        );
        assert!(exact.applied);
        assert!(exact.matched_exact_id);
        assert_eq!(exact.title, "The Witcher 3 Exact");
        assert_eq!(exact.category, Some(GameCategory::Rpg));

        let bare = apply_game_override(
            &rules,
            "steam:730",
            "Counter-Strike 2",
            "Counter-Strike 2",
            "steam://rungameid/730",
        );
        assert!(bare.matched_exact_id);
        assert_eq!(bare.title, "CS2 Bare ID");

        let sub = apply_game_override(
            &rules,
            "steam:20900",
            "The Witcher 1",
            "The Witcher 1",
            "steam://rungameid/20900",
        );
        assert!(sub.applied);
        assert!(!sub.matched_exact_id);
        assert_eq!(sub.title, "Substring Title");
        assert_eq!(sub.category, Some(GameCategory::Action));
    }

    #[test]
    fn genre_tie_break_and_negative_cache_rules() {
        // Equal weights tie-break: RPG > STRATEGY > ACTION
        assert_eq!(
            resolve_metadata_category(&[("Action", 1.0), ("Strategy", 1.0), ("RPG", 1.0)]),
            Some(GameCategory::Rpg)
        );
        assert_eq!(
            resolve_metadata_category(&[("Action", 1.0), ("Strategy", 1.0)]),
            Some(GameCategory::Strategy)
        );
        // Strongest signal per bucket (not additive!).
        assert_eq!(
            resolve_metadata_category(&[("Action", 80.0), ("FPS", 80.0), ("RPG", 100.0)]),
            Some(GameCategory::Rpg)
        );

        let mut cache = GenreCache::default();
        let now = 1_800_000_000i64;
        // Negative cache MUST NOT be written if only one provider succeeded.
        assert!(!cache.record_outcome("100", None, "", true, false, now));
        assert!(cache.entries.is_empty());

        // Written with 1-day TTL only when BOTH succeeded.
        assert!(cache.record_outcome("100", None, "", true, true, now));
        let (fresh, cat) = cache.lookup("100", now + 3600);
        assert!(fresh);
        assert_eq!(cat, None);
        let (fresh_after_1d, _) = cache.lookup("100", now + GENRE_TTL_NEGATIVE_SECS + 1);
        assert!(!fresh_after_1d);

        // Categorized entry uses 30-day TTL.
        assert!(cache.record_outcome("200", Some(GameCategory::Action), "SteamSpy", true, false, now));
        let (fresh_29d, cat_29d) = cache.lookup("200", now + 29 * 86_400);
        assert!(fresh_29d);
        assert_eq!(cat_29d, Some(GameCategory::Action));
        let (fresh_31d, _) = cache.lookup("200", now + 31 * 86_400);
        assert!(!fresh_31d);
    }

    #[test]
    fn merge_prefers_non_desktop_rewrites_fortnite_and_retains_offline() {
        let primary_steam = GameRecord {
            id: "steam:730".to_string(),
            title: "Counter-Strike 2".to_string(),
            path: "steam://rungameid/730".to_string(),
            source: "steam:d:\\steamlibrary".to_string(),
            source_kind: GameSourceKind::Steam,
            folder: r"D:\SteamLibrary\steamapps\common\Counter-Strike Global Offensive".to_string(),
            category: GameCategory::Action,
            arguments: String::new(),
            working_directory: String::new(),
            confidence: "platform".to_string(),
            available: true,
            aliases: Vec::new(),
            override_applied: false,
            steam_install_missing: false,
            presentation_override: false,
            hidden: false,
            favorite: false,
            icon_path: None,
            icon_is_fallback: true,
        };
        let desktop_steam = GameRecord {
            source: "desktop:c:\\users\\test\\desktop\\games".to_string(),
            source_kind: GameSourceKind::Desktop,
            path: r"C:\Users\Test\Desktop\Games\CS2.url".to_string(),
            confidence: "shortcut".to_string(),
            ..primary_steam.clone()
        };
        let standalone_fn = GameRecord {
            id: "folder:abc".to_string(),
            title: "Fortnite".to_string(),
            path: r"D:\Games\Fortnite\FortniteGame\Binaries\Win64\FortniteClient-Win64-Shipping.exe".to_string(),
            source: "standalone:d:\\games".to_string(),
            source_kind: GameSourceKind::Standalone,
            folder: r"D:\Games\Fortnite".to_string(),
            category: GameCategory::Action,
            arguments: String::new(),
            working_directory: r"D:\Games\Fortnite\FortniteGame\Binaries\Win64".to_string(),
            confidence: "heuristic".to_string(),
            available: true,
            aliases: Vec::new(),
            override_applied: false,
            steam_install_missing: false,
            presentation_override: false,
            hidden: false,
            favorite: false,
            icon_path: None,
            icon_is_fallback: true,
        };
        let offline_prev = GameRecord {
            id: "steam:999".to_string(),
            title: "Disconnected Game".to_string(),
            path: "steam://rungameid/999".to_string(),
            source: "steam:z:\\offline".to_string(),
            ..primary_steam.clone()
        };

        let results = vec![
            SourceScanResult {
                source: "steam:d:\\steamlibrary".to_string(),
                kind: GameSourceKind::Steam,
                success: true,
                games: vec![primary_steam],
            },
            SourceScanResult {
                source: "desktop:c:\\users\\test\\desktop\\games".to_string(),
                kind: GameSourceKind::Desktop,
                success: true,
                games: vec![desktop_steam],
            },
            SourceScanResult {
                source: "standalone:d:\\games".to_string(),
                kind: GameSourceKind::Standalone,
                success: true,
                games: vec![standalone_fn],
            },
            SourceScanResult {
                source: "steam:z:\\offline".to_string(),
                kind: GameSourceKind::Steam,
                success: false,
                games: Vec::new(),
            },
        ];

        let merged = merge_game_sources(&[offline_prev], &results, &[]);
        assert_eq!(merged.len(), 3);
        let cs = merged.iter().find(|g| g.id == "steam:730").unwrap();
        assert_eq!(cs.path, "steam://rungameid/730");
        assert!(cs.aliases.contains(&r"C:\Users\Test\Desktop\Games\CS2.url".to_string()));
        let fn_game = merged.iter().find(|g| g.title == "Fortnite").unwrap();
        assert_eq!(
            fn_game.path,
            "com.epicgames.launcher://apps/Fortnite?action=launch&silent=true"
        );
        let off = merged.iter().find(|g| g.id == "steam:999").unwrap();
        assert!(!off.available);

        // Recent MRU cap 4.
        let mut rec = Vec::new();
        for i in 1..=6 {
            push_recent_game(&mut rec, &format!("g{i}"));
        }
        assert_eq!(rec, vec!["g6", "g5", "g4", "g3"]);
        push_recent_game(&mut rec, "g4");
        assert_eq!(rec, vec!["g4", "g6", "g5", "g3"]);
        assert_eq!(clamp_favorite_limit(0), 1);
        assert_eq!(clamp_favorite_limit(99), 12);
    }

    #[test]
    fn resolve_pinned_favorites_includes_platform_entries_in_order() {
        let make_game = |id: &str, title: &str, hidden: bool| GameRecord {
            id: id.to_string(),
            title: title.to_string(),
            path: format!("steam://rungameid/{id}"),
            source: "steam:c".to_string(),
            source_kind: GameSourceKind::Steam,
            folder: r"C:\Steam".to_string(),
            category: GameCategory::Action,
            arguments: String::new(),
            working_directory: String::new(),
            confidence: "platform".to_string(),
            available: true,
            aliases: Vec::new(),
            override_applied: false,
            steam_install_missing: false,
            presentation_override: false,
            hidden,
            favorite: true,
            icon_path: None,
            icon_is_fallback: true,
        };
        let games = vec![
            make_game("steam:730", "CS2", false),
            make_game("steam:999", "Hidden Game", true),
        ];
        let platforms = vec![PlatformEntry {
            id: "platform:steam".to_string(),
            title: "Steam".to_string(),
            path: "steam://open/main".to_string(),
            icon_source: String::new(),
            icon_index: 0,
            icon_path: None,
            icon_is_fallback: true,
            available: true,
        }];
        let fav_ids = vec![
            "steam:730".to_string(),
            "platform:steam".to_string(),
            "steam:999".to_string(),
        ];
        let resolved = resolve_pinned_favorites(&fav_ids, &games, &platforms, 8);
        assert_eq!(resolved.len(), 2);
        assert_eq!(resolved[0].id(), "steam:730");
        assert!(matches!(resolved[0], PinnedGameItem::Game(_)));
        assert_eq!(resolved[1].id(), "platform:steam");
        assert!(matches!(resolved[1], PinnedGameItem::Platform(_)));
        assert_eq!(resolved[1].title(), "Steam");
    }
}

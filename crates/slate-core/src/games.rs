//! Game Hub domain logic: Steam VDF/ACF parsers, Epic v2 JSONL/catalog-cache (16 MiB cap)
//! and v1 `.item` parsers, Riot/GOG/Ubisoft/Battle.net/Xbox pure-Rust helpers, HoYoPlay 4-game
//! matcher, standalone BFS exe heuristic scorer, manual games store (`games-manual.json`),
//! dedup/merge, exact-ID + substring `Overrides.txt`, categorization & genre cache v3,
//! dynamic platform rail entries, and Favorites / Preferences / Recent MRU persistence.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::apps::{normalize_dir_key, reorder_order_list, sha256_hex};
use crate::config::write_bytes_atomic;
use crate::media::percent_encode_query;
use crate::migrate::{GameFavoriteEntry, GamePrefEntry};

pub const EPIC_CATALOG_CACHE_MAX_BYTES: u64 = 16 * 1024 * 1024;
pub const GAME_DEFAULT_FAVORITE_LIMIT: usize = 8;
pub const GAME_MAX_RECENT: usize = 4;
pub const GAME_CATALOG_VERSION: u32 = 3;
pub const MANUAL_GAMES_SCHEMA_VERSION: u32 = 1;
pub const GAME_LAUNCH_ARGS_MAX_LEN: usize = 512;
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
    Riot,
    Gog,
    Ubisoft,
    BattleNet,
    Xbox,
    HoYo,
    Standalone,
    Desktop,
    Manual,
    Legacy,
}

impl GameSourceKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Steam => "Steam",
            Self::Epic => "Epic",
            Self::Riot => "Riot",
            Self::Gog => "GOG",
            Self::Ubisoft => "Ubisoft",
            Self::BattleNet => "Battle.net",
            Self::Xbox => "Xbox",
            Self::HoYo => "HoYo",
            Self::Standalone => "Standalone",
            Self::Desktop => "Desktop",
            Self::Manual => "Manual",
            Self::Legacy => "Legacy",
        }
    }

    pub const fn is_launcher_managed(self) -> bool {
        matches!(
            self,
            Self::Steam
                | Self::Epic
                | Self::Riot
                | Self::Gog
                | Self::Ubisoft
                | Self::BattleNet
                | Self::Xbox
                | Self::HoYo
        )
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
    #[serde(default)]
    pub is_manual: bool,
    pub icon_path: Option<PathBuf>,
    pub icon_is_fallback: bool,
}

/// Platform/utility rail entry (dynamically filtered to installed/available launchers).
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

/// Filters platform rail entries to only those currently installed/available on disk.
pub fn filter_available_platforms(platforms: Vec<PlatformEntry>) -> Vec<PlatformEntry> {
    platforms.into_iter().filter(|p| p.available).collect()
}

/// User-added manual game entry persisted in `%LOCALAPPDATA%\SlateHUD\Data\games-manual.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManualGameEntry {
    pub id: String,
    pub title: String,
    pub path: PathBuf,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub category: Option<GameCategory>,
}

impl ManualGameEntry {
    /// Constructs a manual game entry from a picked `.exe`, `.lnk`, or `.url` path.
    pub fn from_path(path: PathBuf) -> Self {
        let stem = path
            .file_stem()
            .and_then(|s| s.to_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(clean_game_title)
            .filter(|s| !s.is_empty());
        let title = stem
            .or_else(|| {
                path.file_name()
                    .and_then(|s| s.to_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToOwned::to_owned)
            })
            .unwrap_or_else(|| path.to_string_lossy().into_owned());
        let id = manual_game_id(&path);
        Self {
            id,
            title,
            path,
            category: None,
        }
    }
}

/// Persisted `games-manual.json` document.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManualGamesFile {
    pub version: u32,
    #[serde(default)]
    pub games: Vec<ManualGameEntry>,
}

/// Default `%LOCALAPPDATA%\SlateHUD\Data\games-manual.json` path.
pub fn default_manual_games_path() -> PathBuf {
    crate::notes::default_data_dir().join("games-manual.json")
}

/// Normalizes a Windows file path string for case-insensitive game deduplication.
pub fn normalize_game_target_key(path: &Path) -> String {
    normalize_dir_key(path)
}

/// Deterministic `manual:<sha256>` ID for a manually added game path.
pub fn manual_game_id(path: &Path) -> String {
    game_id("manual", &normalize_game_target_key(path))
}

/// Deduplicates manual game entries in place by normalized path (first entry wins).
pub fn dedup_manual_games(entries: &mut Vec<ManualGameEntry>) {
    let mut seen: BTreeSet<String> = BTreeSet::new();
    entries.retain(|e| {
        if e.path.to_string_lossy().trim().is_empty() {
            return false;
        }
        seen.insert(normalize_game_target_key(&e.path))
    });
}

/// Inserts `entry` into `entries` if no entry already shares its normalized path.
/// Returns `true` when newly added, `false` when deduplicated or empty.
pub fn upsert_manual_game(entries: &mut Vec<ManualGameEntry>, mut entry: ManualGameEntry) -> bool {
    let norm = normalize_game_target_key(&entry.path);
    if norm.is_empty() {
        return false;
    }
    if entries
        .iter()
        .any(|existing| normalize_game_target_key(&existing.path) == norm)
    {
        return false;
    }
    if entry.id.trim().is_empty() {
        entry.id = manual_game_id(&entry.path);
    }
    entries.push(entry);
    true
}

/// Removes the manual game entry matching `id` (case-insensitive). Returns `true` if removed.
pub fn remove_manual_game(entries: &mut Vec<ManualGameEntry>, id: &str) -> bool {
    let before = entries.len();
    entries.retain(|e| !e.id.eq_ignore_ascii_case(id));
    entries.len() != before
}

/// Reads and deduplicates `games-manual.json`; returns an empty list if missing.
pub fn load_manual_games(path: &Path) -> Result<Vec<ManualGameEntry>> {
    if !path.is_file() {
        return Ok(Vec::new());
    }
    let bytes = fs::read(path).with_context(|| format!("reading {}", path.display()))?;
    let mut file: ManualGamesFile = serde_json::from_slice(&bytes)
        .with_context(|| format!("parsing {}", path.display()))?;
    for entry in &mut file.games {
        if entry.id.trim().is_empty() {
            entry.id = manual_game_id(&entry.path);
        }
    }
    dedup_manual_games(&mut file.games);
    Ok(file.games)
}

/// Deduplicates and atomically writes `games-manual.json`.
pub fn save_manual_games(path: &Path, entries: &[ManualGameEntry]) -> Result<()> {
    let mut deduped = entries.to_vec();
    dedup_manual_games(&mut deduped);
    let doc = ManualGamesFile {
        version: MANUAL_GAMES_SCHEMA_VERSION,
        games: deduped,
    };
    let bytes = serde_json::to_vec_pretty(&doc).context("serializing games-manual.json")?;
    write_bytes_atomic(path, &bytes)
}

/// Merges resolved manual game records into `games`, deduplicating against existing IDs,
/// normalized paths, and aliases. Non-duplicate manual entries keep `is_manual = true`
/// and are sorted with the rest of the catalog.
pub fn merge_manual_game_entries(games: &mut Vec<GameRecord>, manual_games: Vec<GameRecord>) {
    let mut seen_ids: BTreeSet<String> = games.iter().map(|g| g.id.to_ascii_lowercase()).collect();
    let mut seen_targets: BTreeSet<String> = BTreeSet::new();
    for g in games.iter() {
        if !g.path.trim().is_empty() {
            seen_targets.insert(normalize_game_target_key(Path::new(&g.path)));
        }
        for a in &g.aliases {
            if !a.trim().is_empty() {
                seen_targets.insert(normalize_game_target_key(Path::new(a)));
            }
        }
    }

    let mut added = false;
    for mut rec in manual_games {
        let id_key = rec.id.to_ascii_lowercase();
        let path_key = normalize_game_target_key(Path::new(&rec.path));
        if seen_ids.contains(&id_key)
            || (!path_key.is_empty() && seen_targets.contains(&path_key))
            || rec.aliases.iter().any(|a| {
                let ak = normalize_game_target_key(Path::new(a));
                !ak.is_empty() && seen_targets.contains(&ak)
            })
        {
            continue;
        }
        rec.is_manual = true;
        seen_ids.insert(id_key);
        if !path_key.is_empty() {
            seen_targets.insert(path_key);
        }
        for a in &rec.aliases {
            let ak = normalize_game_target_key(Path::new(a));
            if !ak.is_empty() {
                seen_targets.insert(ak);
            }
        }
        games.push(rec);
        added = true;
    }

    if added {
        games.sort_by(|a, b| {
            a.category
                .sort_order()
                .cmp(&b.category.sort_order())
                .then_with(|| a.title.to_ascii_lowercase().cmp(&b.title.to_ascii_lowercase()))
                .then_with(|| a.id.cmp(&b.id))
        });
    }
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

/// Returns `true` if `path` uses a `shell:AppsFolder\` launch target.
pub fn is_shell_apps_folder(path: &str) -> bool {
    path.trim()
        .get(..17)
        .is_some_and(|p| p.eq_ignore_ascii_case("shell:AppsFolder\\"))
}

/// Returns `true` if `path` uses a `shell:AppsFolder\` or `appsfolder|` Store/Xbox activation target.
pub fn is_apps_folder_game_target(path: &str) -> bool {
    let trimmed = path.trim();
    is_shell_apps_folder(trimmed)
        || trimmed
            .get(..11)
            .is_some_and(|p| p.eq_ignore_ascii_case("appsfolder|"))
}

/// Classification of a `GameRecord::path` for per-game CLI launch-argument support.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GameLaunchTargetKind {
    /// Direct local executable, script, or shortcut (`.exe`, `.bat`, `.cmd`, `.lnk`) where
    /// `ShellExecuteW` passes `lpParameters` directly. For `.exe`/`.bat`/`.cmd` targets,
    /// `lpDirectory` defaults to the executable's parent directory so games loading relative
    /// assets (e.g. `ZenlessZoneZero.exe -use-d3d12`) start cleanly.
    Executable,
    /// Steam protocol URI (`steam://rungameid/...`). Steam manages launch options internally
    /// and ignores raw `ShellExecuteW` `lpParameters`; users can switch to the direct `.exe`
    /// via `Change launch target...` to apply saved CLI arguments.
    SteamUri,
    /// Other launcher protocol URI (`com.epicgames.launcher://`, `uplay://`, `battlenet://`, `.url`)
    /// where Win32 protocol activation does not accept arbitrary CLI parameters.
    OtherUri,
    /// Windows Store / Xbox / MSIX activation target (`shell:AppsFolder\...` or `appsfolder|...`).
    /// Win32 shell activation does not accept raw CLI arguments, so custom args are disabled/ignored.
    AppsFolder,
}

impl GameLaunchTargetKind {
    /// Returns `true` when custom CLI launch arguments can be passed via `ShellExecuteW` `lpParameters`.
    pub const fn supports_launch_args(self) -> bool {
        matches!(self, Self::Executable)
    }
}

/// Classifies a game launch target path/URI to determine whether custom CLI launch arguments apply.
pub fn classify_game_launch_target(target: &str) -> GameLaunchTargetKind {
    let trimmed = target.trim();
    if is_apps_folder_game_target(trimmed) {
        return GameLaunchTargetKind::AppsFolder;
    }
    if trimmed
        .get(..8)
        .is_some_and(|p| p.eq_ignore_ascii_case("steam://"))
    {
        return GameLaunchTargetKind::SteamUri;
    }
    if is_game_uri(trimmed)
        || Path::new(trimmed)
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("url"))
    {
        return GameLaunchTargetKind::OtherUri;
    }
    GameLaunchTargetKind::Executable
}

/// Returns `true` when `target` is a direct executable/script (not `.lnk`, URI, or `AppsFolder`)
/// whose working directory should default to its parent folder when no explicit working dir is set.
pub fn should_default_parent_working_dir(target: &str) -> bool {
    let trimmed = target.trim();
    if trimmed.is_empty() || classify_game_launch_target(trimmed) != GameLaunchTargetKind::Executable {
        return false;
    }
    !Path::new(trimmed)
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("lnk"))
}

/// Resolved launch target, combined arguments, and working directory for a `GameRecord`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GameLaunchSpec {
    pub target_kind: GameLaunchTargetKind,
    pub path: String,
    pub arguments: String,
    pub working_directory: String,
}

/// Combines a `GameRecord`'s built-in/override launch fields with optional persisted custom
/// launch arguments from `games-args.json`.
///
/// - Direct executables (`.exe`, `.bat`, `.cmd`, `.lnk`): appends normalized `custom_args`
///   to `game.arguments` (preserving required launcher flags such as Riot's `--launch-product=...`)
///   and defaults `working_directory` to the executable's parent directory for non-`.lnk` binaries.
/// - `shell:AppsFolder\` / `appsfolder|` and launcher URIs (`steam://`, `com.epicgames.launcher://`,
///   `uplay://`, `battlenet://`, `.url`): ignores `custom_args` so shell protocol activation is
///   never disrupted.
pub fn resolve_game_launch_spec(game: &GameRecord, custom_args: Option<&str>) -> GameLaunchSpec {
    let path = game.path.trim().to_string();
    let target_kind = classify_game_launch_target(&path);
    let base_args = game.arguments.trim();
    let custom_clean = if target_kind.supports_launch_args() {
        custom_args
            .and_then(|raw| normalize_game_launch_args(raw).ok().flatten())
    } else {
        None
    };

    let arguments = match (base_args.is_empty(), custom_clean) {
        (true, None) => String::new(),
        (false, None) => base_args.to_string(),
        (true, Some(extra)) => extra,
        (false, Some(extra)) => {
            if base_args.eq_ignore_ascii_case(&extra) {
                base_args.to_string()
            } else {
                format!("{base_args} {extra}")
            }
        }
    };

    let working_directory = if !game.working_directory.trim().is_empty() {
        game.working_directory.trim().to_string()
    } else if should_default_parent_working_dir(&path) {
        windows_parent_dir(&path).unwrap_or_default()
    } else {
        String::new()
    };

    GameLaunchSpec {
        target_kind,
        path,
        arguments,
        working_directory,
    }
}

fn windows_parent_dir(path: &str) -> Option<String> {
    let trimmed = path.trim().trim_end_matches(['\\', '/']);
    let idx = trimmed.rfind(['\\', '/'])?;
    if idx == 0 {
        return None;
    }
    let parent = &trimmed[..idx];
    if parent.len() == 2 && parent.as_bytes()[1] == b':' {
        Some(format!("{parent}\\"))
    } else {
        Some(parent.to_string())
    }
}

/// Default `%LOCALAPPDATA%\SlateHUD\Data\games-args.json` path.
pub fn default_game_args_path() -> PathBuf {
    crate::notes::default_data_dir().join("games-args.json")
}

/// Validates and normalizes a per-game custom launch argument string:
/// - Rejects control characters (`\0`, `\r`, `\n`, etc.).
/// - Trims surrounding whitespace; returns `Ok(None)` when blank (caller should delete entry).
/// - Enforces `<= GAME_LAUNCH_ARGS_MAX_LEN` (512) characters.
pub fn normalize_game_launch_args(raw: &str) -> std::result::Result<Option<String>, String> {
    if raw.chars().any(char::is_control) {
        return Err("Launch arguments cannot contain control characters".to_string());
    }
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    if trimmed.chars().count() > GAME_LAUNCH_ARGS_MAX_LEN {
        return Err(format!(
            "Launch arguments must be at most {GAME_LAUNCH_ARGS_MAX_LEN} characters"
        ));
    }
    Ok(Some(trimmed.to_string()))
}

/// Case-insensitively looks up saved custom launch arguments for `game_id`.
pub fn lookup_game_launch_args<'a>(
    args_map: &'a BTreeMap<String, String>,
    game_id: &str,
) -> Option<&'a str> {
    let needle = game_id.trim();
    if needle.is_empty() {
        return None;
    }
    let lower = needle.to_ascii_lowercase();
    args_map
        .get(&lower)
        .map(String::as_str)
        .or_else(|| {
            args_map
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case(needle))
                .map(|(_, v)| v.as_str())
        })
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

/// Updates or deletes the custom launch arguments entry for `game_id` (case-insensitive key).
/// Empty/whitespace `raw_args` removes the entry so `games-args.json` stays clean.
/// Returns `Ok(true)` if the map changed, `Ok(false)` on a no-op, or `Err(msg)` on invalid input.
pub fn set_game_launch_args(
    args_map: &mut BTreeMap<String, String>,
    game_id: &str,
    raw_args: &str,
) -> std::result::Result<bool, String> {
    let key = game_id.trim().to_ascii_lowercase();
    if key.is_empty() {
        return Err("Game ID cannot be empty".to_string());
    }
    let normalized = normalize_game_launch_args(raw_args)?;
    let prev = lookup_game_launch_args(args_map, &key).map(ToOwned::to_owned);
    let had_non_canonical = args_map
        .keys()
        .any(|k| k.eq_ignore_ascii_case(&key) && k != &key);
    args_map.retain(|k, _| !k.eq_ignore_ascii_case(&key));
    match normalized {
        Some(val) => {
            let changed = prev.as_deref() != Some(val.as_str()) || had_non_canonical;
            args_map.insert(key, val);
            Ok(changed)
        }
        None => Ok(prev.is_some() || had_non_canonical),
    }
}

/// Serializes `games-args.json` as a clean canonical `BTreeMap<String, String>` UTF-8 JSON payload.
pub fn serialize_game_args_json(args_map: &BTreeMap<String, String>) -> Result<Vec<u8>> {
    let mut clean: BTreeMap<String, String> = BTreeMap::new();
    for (raw_id, raw_args) in args_map {
        let key = raw_id.trim().to_ascii_lowercase();
        if key.is_empty() {
            continue;
        }
        if let Ok(Some(val)) = normalize_game_launch_args(raw_args) {
            clean.insert(key, val);
        }
    }
    serde_json::to_vec_pretty(&clean).context("serializing games-args.json")
}

/// Loads `games-args.json` keyed by canonical lowercase `GameRecord::id`.
/// Returns an empty map when the file does not exist (backward-compatible with `v1.6.0`).
pub fn load_game_args(path: &Path) -> Result<BTreeMap<String, String>> {
    if !path.is_file() {
        return Ok(BTreeMap::new());
    }
    let bytes = fs::read(path).with_context(|| format!("reading {}", path.display()))?;
    let raw: BTreeMap<String, String> = serde_json::from_slice(&bytes)
        .with_context(|| format!("parsing {}", path.display()))?;
    let mut clean = BTreeMap::new();
    for (raw_id, raw_args) in raw {
        let key = raw_id.trim().to_ascii_lowercase();
        if key.is_empty() {
            continue;
        }
        if let Ok(Some(val)) = normalize_game_launch_args(&raw_args) {
            clean.insert(key, val);
        }
    }
    Ok(clean)
}

/// Atomically persists `games-args.json` via `write_bytes_atomic`.
pub fn save_game_args(path: &Path, args_map: &BTreeMap<String, String>) -> Result<()> {
    let bytes = serialize_game_args_json(args_map)?;
    write_bytes_atomic(path, &bytes)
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
        "steam"
            | "epic"
            | "riot"
            | "gog"
            | "ubisoft"
            | "battlenet"
            | "xbox"
            | "hoyo"
            | "folder"
            | "shortcut"
            | "manual"
            | "legacy"
            | "platform"
    )
}

/// Sanitizes a single field destined for pipe-delimited `Games/Overrides.txt`
/// so embedded `|` or line breaks never corrupt field counts or inject lines.
pub fn sanitize_override_field(raw: &str) -> String {
    raw.chars()
        .filter(|c| !matches!(c, '\r' | '\n'))
        .map(|c| if c == '|' { '-' } else { c })
        .collect::<String>()
        .trim()
        .to_string()
}

/// Formats an exact-ID `Games/Overrides.txt` line safely (6 pipe-delimited fields).
pub fn format_game_override_rule(
    game_id: &str,
    title: &str,
    category: GameCategory,
    target_path: &str,
    arguments: &str,
    working_dir: &str,
) -> String {
    let clean_id = sanitize_override_field(game_id);
    let clean_title = sanitize_override_field(title);
    let clean_path = sanitize_override_field(target_path);
    let clean_args = sanitize_override_field(arguments);
    let clean_wd = sanitize_override_field(working_dir);
    if clean_args.is_empty() {
        format!(
            "id:{clean_id} | {clean_title} | {} | {clean_path} | | {clean_wd}",
            category.as_str()
        )
    } else {
        format!(
            "id:{clean_id} | {clean_title} | {} | {clean_path} | {clean_args} | {clean_wd}",
            category.as_str()
        )
    }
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
            if bytes[i] == b'\\'
                && i + 1 < bytes.len()
                && matches!(bytes[i + 1], b'\\' | b'"')
            {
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
/// Individual malformed or incomplete/tombstone lines are skipped rather than aborting the library.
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
        let Ok(entry) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };
        let Some(obj) = entry.as_object() else {
            continue;
        };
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
            continue;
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
            && !platform.eq_ignore_ascii_case("Windows")
        {
            continue;
        }
        let Some(dir) = entry
            .get("dir")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        let Some(ns) = entry
            .get("namespace")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        let Some(item_id) = entry
            .get("itemId")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        let Some(artifact) = entry
            .get("artifactId")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };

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
// Riot Games, Battle.net & Xbox / Microsoft Store pure-Rust parsers
// ---------------------------------------------------------------------------

/// Parsed `%ProgramData%\Riot Games\RiotClientInstalls.json`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RiotClientInstalls {
    pub rc_default: Option<String>,
    pub rc_live: Option<String>,
    pub associated_clients: Vec<String>,
}

impl RiotClientInstalls {
    /// Returns the preferred `RiotClientServices.exe` path (`rc_default`, then `rc_live`).
    pub fn preferred_client_exe(&self) -> Option<&str> {
        self.rc_default
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .or_else(|| self.rc_live.as_deref().filter(|s| !s.trim().is_empty()))
    }
}

/// Parses `%ProgramData%\Riot Games\RiotClientInstalls.json`.
pub fn parse_riot_client_installs_json(bytes: &[u8]) -> Result<RiotClientInstalls> {
    let text = std::str::from_utf8(bytes).context("RiotClientInstalls.json is not valid UTF-8")?;
    let root: Value = serde_json::from_str(text.trim_start_matches('\u{feff}'))
        .context("parsing RiotClientInstalls.json")?;
    let rc_default = root
        .get("rc_default")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);
    let rc_live = root
        .get("rc_live")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);
    let associated_clients = root
        .get("associated_client")
        .and_then(Value::as_object)
        .map(|obj| obj.keys().cloned().collect())
        .unwrap_or_default();
    Ok(RiotClientInstalls {
        rc_default,
        rc_live,
        associated_clients,
    })
}

/// Extracted Riot product identity from an uninstall key or `UninstallString`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RiotProductInfo {
    pub id: String,
    pub product: String,
    pub patchline: Option<String>,
}

fn extract_cli_flag_value(input: &str, flag: &str) -> Option<String> {
    let lower = input.to_ascii_lowercase();
    let flag_lower = flag.to_ascii_lowercase();
    let mut cursor = 0usize;
    while let Some(rel) = lower[cursor..].find(&flag_lower) {
        let pos = cursor + rel;
        let left_ok = pos == 0 || input.as_bytes()[pos - 1].is_ascii_whitespace() || input.as_bytes()[pos - 1] == b'"';
        let after_pos = pos + flag.len();
        if left_ok && let Some(rest) = input.get(after_pos..) {
            let trimmed = rest.trim_start();
            let val_slice = if let Some(after_eq) = trimmed.strip_prefix('=') {
                after_eq
            } else if after_pos < input.len() && input.as_bytes()[after_pos].is_ascii_whitespace() {
                trimmed
            } else {
                cursor = after_pos;
                continue;
            };
            let val = if let Some(quoted) = val_slice.strip_prefix('"') {
                quoted.split_once('"').map(|(v, _)| v).unwrap_or(quoted)
            } else {
                val_slice
                    .split(|c: char| c.is_ascii_whitespace() || c == '"')
                    .next()
                    .unwrap_or("")
            };
            let clean = val.trim();
            if !clean.is_empty() {
                return Some(clean.to_string());
            }
        }
        cursor = after_pos;
    }
    None
}

/// Extracts `(product, patchline)` from a `HKCU\...\Uninstall\Riot Game *` key name
/// and/or its `UninstallString`. Excludes the Riot Client itself.
pub fn parse_riot_uninstall_product(
    key_name: &str,
    uninstall_string: &str,
) -> Option<RiotProductInfo> {
    let mut product: Option<String> = None;
    let mut patchline: Option<String> = None;

    const PREFIX: &str = "Riot Game ";
    if let Some(suffix) = key_name
        .get(..PREFIX.len())
        .filter(|p| p.eq_ignore_ascii_case(PREFIX))
        .and_then(|_| key_name.get(PREFIX.len()..))
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        if let Some((prod, pl)) = suffix.rsplit_once('.') {
            let p = prod.trim();
            let l = pl.trim();
            if !p.is_empty() {
                product = Some(p.to_string());
            }
            if !l.is_empty() {
                patchline = Some(l.to_string());
            }
        } else {
            product = Some(suffix.to_string());
        }
    }

    if product.is_none() {
        product = extract_cli_flag_value(uninstall_string, "--uninstall-product");
    }
    if patchline.is_none() {
        patchline = extract_cli_flag_value(uninstall_string, "--uninstall-patchline");
    }

    let prod = product?.trim().to_ascii_lowercase();
    if prod.is_empty() || matches!(prod.as_str(), "riot_client" | "riot client" | "riotclient") {
        return None;
    }
    let clean_patchline = patchline
        .map(|pl| pl.trim().to_ascii_lowercase())
        .filter(|pl| !pl.is_empty());
    let id = match clean_patchline.as_deref() {
        None | Some("live") => format!("riot:{prod}"),
        Some(pl) => format!("riot:{prod}:{pl}"),
    };
    Some(RiotProductInfo {
        id,
        product: prod,
        patchline: clean_patchline,
    })
}

/// Formats launch arguments for `RiotClientServices.exe`.
/// Returns an empty string when `patchline` is unknown so the caller falls back to launching
/// `RiotClientServices.exe` directly.
pub fn format_riot_launch_args(product: &str, patchline: Option<&str>) -> String {
    let prod = product.trim();
    if prod.is_empty() {
        return String::new();
    }
    match patchline.map(str::trim).filter(|s| !s.is_empty()) {
        Some(pl) => format!("--launch-product={prod} --launch-patchline={pl}"),
        None => String::new(),
    }
}

/// Returns `true` if an `UninstallString` appears to belong to Blizzard / Battle.net.
pub fn is_battlenet_uninstall_string(uninstall_string: &str) -> bool {
    let lower = uninstall_string.to_ascii_lowercase();
    lower.contains("--uid") && (lower.contains("battle.net") || lower.contains("agent.exe"))
}

/// Extracts `--uid=<value>` (or `--uid <value>`) from a Battle.net uninstall command.
pub fn extract_battlenet_uid(uninstall_string: &str) -> Option<String> {
    if !is_battlenet_uninstall_string(uninstall_string) {
        return None;
    }
    extract_cli_flag_value(uninstall_string, "--uid").map(|u| u.to_ascii_lowercase())
}

/// Returns `true` when an Uninstall entry represents the Battle.net client itself rather than a game.
pub fn is_battlenet_client_entry(key_name: &str, display_name: &str, uid: Option<&str>) -> bool {
    let key_l = key_name.trim().to_ascii_lowercase();
    let name_l = display_name.trim().to_ascii_lowercase();
    let uid_l = uid.map(|u| u.trim().to_ascii_lowercase()).unwrap_or_default();
    matches!(key_l.as_str(), "battle.net" | "battlenet")
        || matches!(name_l.as_str(), "battle.net" | "battlenet")
        || matches!(uid_l.as_str(), "battle.net" | "battlenet" | "bna")
}

/// Normalizes a Battle.net game slug for `battlenet:<slug>`.
pub fn battlenet_slug(uid: Option<&str>, display_name: &str) -> String {
    let raw = uid
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(display_name.trim());
    let mut out = String::with_capacity(raw.len());
    let mut prev_sep = false;
    for c in raw.chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c.to_ascii_lowercase());
            prev_sep = false;
        } else if matches!(c, '_' | '-' | ' ') && !out.is_empty() && !prev_sep {
            out.push('_');
            prev_sep = true;
        }
    }
    out.trim_matches('_').to_string()
}

/// Maps a Battle.net agent UID or display title to a `battlenet://<product_code>` code.
pub fn map_battlenet_product_code(uid: &str, display_name: &str) -> Option<&'static str> {
    let u = uid.trim().to_ascii_lowercase();
    match u.as_str() {
        "pro" | "prometheus" => return Some("Pro"),
        "wow" | "wow_classic" | "wow_classic_era" | "wow_anniversary" => return Some("WoW"),
        "fen" | "fenris" => return Some("Fen"),
        "s2" => return Some("S2"),
        "wtcg" | "hs_beta" => return Some("WTCG"),
        "vipr" => return Some("VIPR"),
        "odin" => return Some("ODIN"),
        "lazr" => return Some("LAZR"),
        "zeus" => return Some("ZEUS"),
        "fore" => return Some("FORE"),
        "auks" => return Some("AUKS"),
        "hero" | "heroes" => return Some("Hero"),
        "d3" | "diablo3" => return Some("D3"),
        "osi" => return Some("OSI"),
        "s1" => return Some("S1"),
        "w3" => return Some("W3"),
        "wlby" => return Some("WLBY"),
        "anbs" => return Some("ANBS"),
        _ => {}
    }

    let t = display_name.trim().to_ascii_lowercase();
    if t.contains("overwatch") {
        Some("Pro")
    } else if t.contains("world of warcraft") {
        Some("WoW")
    } else if t.contains("diablo iv") || t.contains("diablo 4") {
        Some("Fen")
    } else if t.contains("diablo iii") || t.contains("diablo 3") {
        Some("D3")
    } else if t.contains("diablo ii") || t.contains("diablo 2") {
        Some("OSI")
    } else if t.contains("diablo immortal") {
        Some("ANBS")
    } else if t.contains("starcraft ii") || t.contains("starcraft 2") {
        Some("S2")
    } else if t.contains("starcraft") {
        Some("S1")
    } else if t.contains("hearthstone") {
        Some("WTCG")
    } else if t.contains("heroes of the storm") {
        Some("Hero")
    } else if t.contains("warcraft iii") || t.contains("warcraft 3") {
        Some("W3")
    } else if t.contains("crash bandicoot 4") {
        Some("WLBY")
    } else if t.contains("black ops 4") {
        Some("VIPR")
    } else if t.contains("black ops cold war") {
        Some("ZEUS")
    } else if t.contains("vanguard") {
        Some("FORE")
    } else if t.contains("modern warfare 2 campaign remastered") {
        Some("LAZR")
    } else if t.contains("call of duty: modern warfare") && !t.contains("ii") && !t.contains("iii")
    {
        Some("ODIN")
    } else if t.contains("call of duty") {
        Some("AUKS")
    } else {
        None
    }
}

/// Parsed fields from an Xbox / Microsoft Store `Content\MicrosoftGame.config` XML manifest.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct XboxGameConfig {
    pub identity_name: String,
    pub default_display_name: Option<String>,
    pub executable_name: Option<String>,
    pub executable_id: Option<String>,
    pub logo_rel_path: Option<String>,
}

fn strip_xml_comments(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(start) = rest.find("<!--") {
        out.push_str(&rest[..start]);
        if let Some(end) = rest[start + 4..].find("-->") {
            rest = &rest[start + 4 + end + 3..];
        } else {
            return out;
        }
    }
    out.push_str(rest);
    out
}

fn unescape_xml_attr(raw: &str) -> String {
    if !raw.contains('&') {
        return raw.to_string();
    }
    raw.replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&amp;", "&")
}

fn parse_xml_attributes(attr_str: &str) -> Vec<(String, String)> {
    let mut attrs = Vec::new();
    let bytes = attr_str.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() || bytes[i] == b'/' || bytes[i] == b'>' {
            break;
        }
        let name_start = i;
        while i < bytes.len()
            && !bytes[i].is_ascii_whitespace()
            && !matches!(bytes[i], b'=' | b'/' | b'>')
        {
            i += 1;
        }
        let name = attr_str[name_start..i].to_string();
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() || bytes[i] != b'=' {
            continue;
        }
        i += 1;
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }
        let quote = bytes[i];
        if quote != b'"' && quote != b'\'' {
            continue;
        }
        i += 1;
        let val_start = i;
        while i < bytes.len() && bytes[i] != quote {
            i += 1;
        }
        let val = unescape_xml_attr(&attr_str[val_start..i]);
        if i < bytes.len() {
            i += 1;
        }
        if !name.is_empty() {
            attrs.push((name, val));
        }
    }
    attrs
}

fn find_xml_tag_occurrences(xml: &str, tag_name: &str) -> Vec<Vec<(String, String)>> {
    let mut out = Vec::new();
    let bytes = xml.as_bytes();
    let tag_bytes = tag_name.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        let Some(rel) = xml[i..].find('<') else {
            break;
        };
        let pos = i + rel;
        let after_lt = pos + 1;
        if after_lt >= bytes.len()
            || matches!(bytes[after_lt], b'/' | b'?' | b'!')
            || after_lt + tag_bytes.len() > bytes.len()
        {
            i = after_lt;
            continue;
        }
        let after_tag = after_lt + tag_bytes.len();
        let Some(cand) = xml.get(after_lt..after_tag) else {
            i = after_lt;
            continue;
        };
        let boundary_ok = after_tag < bytes.len()
            && (bytes[after_tag].is_ascii_whitespace()
                || matches!(bytes[after_tag], b'>' | b'/'));
        if !cand.eq_ignore_ascii_case(tag_name) || !boundary_ok {
            i = after_lt;
            continue;
        }
        // Scan to closing `>` while respecting quoted attribute strings.
        let mut j = after_tag;
        let mut in_quote: Option<u8> = None;
        while j < bytes.len() {
            let b = bytes[j];
            match in_quote {
                Some(q) if b == q => in_quote = None,
                Some(_) => {}
                None if b == b'"' || b == b'\'' => in_quote = Some(b),
                None if b == b'>' => break,
                None => {}
            }
            j += 1;
        }
        if j >= bytes.len() {
            break;
        }
        let attr_str = xml[after_tag..j].trim_end_matches('/');
        out.push(parse_xml_attributes(attr_str));
        i = j + 1;
    }
    out
}

fn find_attr<'a>(attrs: &'a [(String, String)], key: &str) -> Option<&'a str> {
    attrs
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(key))
        .map(|(_, v)| v.trim())
        .filter(|v| !v.is_empty())
}

fn non_resource_value(raw: Option<&str>) -> Option<String> {
    let v = raw?.trim();
    if v.is_empty() || v.to_ascii_lowercase().starts_with("ms-resource:") {
        None
    } else {
        Some(v.to_string())
    }
}

/// Parses an Xbox / Microsoft Store `Content\MicrosoftGame.config` manifest without external XML crates.
/// Skips unresolved `ms-resource:` tokens so callers fall back cleanly to the folder name.
pub fn parse_microsoft_game_config(xml: &str, folder_name: &str) -> Result<XboxGameConfig> {
    let stripped = strip_xml_comments(xml.trim_start_matches('\u{feff}'));
    if !stripped.contains('<') {
        bail!("MicrosoftGame.config is empty or not XML");
    }

    let identity_name = find_xml_tag_occurrences(&stripped, "Identity")
        .first()
        .and_then(|attrs| find_attr(attrs, "Name"))
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| folder_name.trim().to_string());

    let visuals = find_xml_tag_occurrences(&stripped, "ShellVisuals");
    let (default_display_name, logo_rel_path) = if let Some(attrs) = visuals.first() {
        let display = non_resource_value(find_attr(attrs, "DefaultDisplayName"));
        let logo = non_resource_value(find_attr(attrs, "Square150x150Logo"))
            .or_else(|| non_resource_value(find_attr(attrs, "Square44x44Logo")))
            .or_else(|| non_resource_value(find_attr(attrs, "StoreLogo")));
        (display, logo)
    } else {
        (None, None)
    };

    let executables = find_xml_tag_occurrences(&stripped, "Executable");
    let chosen_exec = executables
        .iter()
        .find(|attrs| find_attr(attrs, "Name").is_some() && find_attr(attrs, "Id").is_some())
        .or_else(|| executables.iter().find(|attrs| find_attr(attrs, "Name").is_some()));

    let executable_name = chosen_exec
        .and_then(|attrs| find_attr(attrs, "Name"))
        .map(ToOwned::to_owned);
    let executable_id = chosen_exec
        .and_then(|attrs| find_attr(attrs, "Id"))
        .map(ToOwned::to_owned);

    Ok(XboxGameConfig {
        identity_name,
        default_display_name,
        executable_name,
        executable_id,
        logo_rel_path,
    })
}

/// Returns the display title for an Xbox game, falling back to `clean_game_title(folder_name)`.
pub fn xbox_game_display_title(cfg: &XboxGameConfig, folder_name: &str) -> String {
    cfg.default_display_name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| clean_game_title(folder_name))
}

/// Computes the stable `xbox:<id>` identifier for an Xbox game.
pub fn xbox_game_id(cfg: &XboxGameConfig, folder_name: &str) -> String {
    let raw = if !cfg.identity_name.trim().is_empty() {
        cfg.identity_name.trim()
    } else {
        folder_name.trim()
    };
    let clean: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_') {
                c.to_ascii_lowercase()
            } else {
                '_'
            }
        })
        .collect();
    format!("xbox:{}", clean.trim_matches('_'))
}

/// Matches an `<Identity Name="...">` value against AppModel Repository package subkey names
/// (`<Name>_<Version>_<Arch>_<ResourceId>_<PublisherId>`) and returns the `PackageFamilyName`
/// (`<Name>_<PublisherId>`).
pub fn match_xbox_package_family_name(
    identity_name: &str,
    package_full_names: &[String],
) -> Option<String> {
    let target = identity_name.trim();
    if target.is_empty() {
        return None;
    }
    for full_name in package_full_names {
        let Some((name, _)) = full_name.split_once('_') else {
            continue;
        };
        if !name.eq_ignore_ascii_case(target) {
            continue;
        }
        let Some((_, publisher_id)) = full_name.rsplit_once('_') else {
            continue;
        };
        if !publisher_id.is_empty() {
            return Some(format!("{name}_{publisher_id}"));
        }
    }
    None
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
        const PREFIX: &str = "<app_path>\\";
        let Some(rest) = val
            .get(..PREFIX.len())
            .filter(|p| p.eq_ignore_ascii_case(PREFIX))
            .and_then(|_| val.get(PREFIX.len()..))
        else {
            continue;
        };
        let rel = rest.trim().trim_matches('"');
        if rel.is_empty() {
            continue;
        }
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
        matches.sort_by_key(|a| a.path.to_ascii_lowercase());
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
        if matches!(
            leaf,
            "steam.exe"
                | "epicgameslauncher.exe"
                | "riotclientservices.exe"
                | "galaxyclient.exe"
                | "ubisoftconnect.exe"
                | "upc.exe"
                | "battle.net.exe"
        ) {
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
    matches!(
        t_trim.as_str(),
        "steam"
            | "epicgames"
            | "riotclient"
            | "goggalaxy"
            | "ubisoftconnect"
            | "uplay"
            | "battlenet"
            | "xbox"
            | "hoyoplay"
            | "xxmi"
    )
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

    // Deduplicate Standalone folder entries whose install folder matches an available
    // launcher-managed install (GOG, Ubisoft, Battle.net, Riot, Xbox, Steam, Epic, HoYo).
    let launcher_folder_to_id: BTreeMap<String, String> = by_id
        .iter()
        .filter(|(_, g)| g.available && g.source_kind.is_launcher_managed() && !g.folder.is_empty())
        .map(|(k, g)| (normalize_game_target_key(Path::new(&g.folder)), k.clone()))
        .collect();
    let dup_standalone_keys: Vec<(String, String)> = by_id
        .iter()
        .filter_map(|(k, g)| {
            if g.source_kind != GameSourceKind::Standalone || g.override_applied || g.folder.is_empty()
            {
                return None;
            }
            let fk = normalize_game_target_key(Path::new(&g.folder));
            launcher_folder_to_id
                .get(&fk)
                .filter(|target_k| *target_k != k)
                .map(|target_k| (k.clone(), target_k.clone()))
        })
        .collect();
    for (standalone_key, launcher_key) in dup_standalone_keys {
        if let Some(removed) = by_id.remove(&standalone_key)
            && let Some(target) = by_id.get_mut(&launcher_key)
        {
            if !removed.path.is_empty() {
                target.aliases.push(removed.path);
            }
            if !removed.id.is_empty() {
                target.aliases.push(removed.id);
            }
            target.aliases.extend(removed.aliases);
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
                existing.aliases.extend(game.aliases);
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
        "grand theft auto",
        "gta",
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

/// Sorts `games` using case-insensitive `GameRecord::id` matching so games present in
/// `custom_order` appear first in that exact order, followed by unlisted/newly discovered
/// games in default `(category, title, id)` order.
pub fn apply_custom_game_order(games: &mut [GameRecord], custom_order: &[String]) {
    let mut rank_by_id: BTreeMap<String, usize> = BTreeMap::new();
    for raw in custom_order {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        let next_rank = rank_by_id.len();
        rank_by_id
            .entry(trimmed.to_ascii_lowercase())
            .or_insert(next_rank);
    }
    games.sort_by_cached_key(|g| {
        let id_lower = g.id.to_ascii_lowercase();
        let rank = rank_by_id.get(&id_lower).copied().unwrap_or(usize::MAX);
        (
            rank,
            g.category.sort_order(),
            g.title.to_ascii_lowercase(),
            g.id.clone(),
        )
    });
}

/// Direction for Game Hub pagination drop targets (`<` previous page / `>` next page).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PageTurnDirection {
    Prev,
    Next,
}

/// Computes `(target_visible_index, next_page)` when dropping a dragged game onto the
/// Prev (`<`) or Next (`>`) pagination button.
///
/// - `Next`: first slot of the next page (`((current_page + 1) * page_size).min(visible_len - 1)`)
/// - `Prev`: last slot of the previous page (`(current_page * page_size).saturating_sub(1)`)
///
/// Returns `None` if `page_size == 0`, `visible_len == 0`, or the requested page turn is out of range.
pub fn pagination_drop_target(
    direction: PageTurnDirection,
    current_page: usize,
    page_size: usize,
    visible_len: usize,
) -> Option<(usize, usize)> {
    if page_size == 0 || visible_len == 0 {
        return None;
    }
    let page_count = visible_len.div_ceil(page_size).max(1);
    let cur = current_page.min(page_count - 1);
    match direction {
        PageTurnDirection::Next => {
            let next_page = cur.checked_add(1)?;
            if next_page >= page_count {
                return None;
            }
            let target_index = next_page
                .saturating_mul(page_size)
                .min(visible_len.saturating_sub(1));
            Some((target_index, next_page))
        }
        PageTurnDirection::Prev => {
            if cur == 0 {
                return None;
            }
            let prev_page = cur - 1;
            let target_index = cur
                .saturating_mul(page_size)
                .saturating_sub(1)
                .min(visible_len.saturating_sub(1));
            Some((target_index, prev_page))
        }
    }
}

/// Moves `dragged_id` to `target_visible_index` inside the active category's ordered slice
/// (`visible_ids`), then maps the updated `visible_ids` order back into the exact slot positions
/// those IDs occupy in `global_order` (case-insensitive ID matching).
///
/// - Preserves the exact global slot positions and relative order of all games not in `visible_ids`
///   (other categories, hidden games, or offline entries in `games-order.txt`).
/// - Ensures every game in `visible_ids` appears in the returned global order even if it was not
///   previously listed in `global_order`.
/// - Returns `global_order` unchanged if `dragged_id` is empty, missing from `visible_ids`, or
///   already at the clamped `target_visible_index`.
pub fn reorder_games_within_visible_subset(
    global_order: &[String],
    visible_ids: &[String],
    dragged_id: &str,
    target_visible_index: usize,
) -> Vec<String> {
    let dragged_trimmed = dragged_id.trim();
    if dragged_trimmed.is_empty() || visible_ids.is_empty() {
        return global_order.to_vec();
    }

    let mut visible: Vec<String> = Vec::with_capacity(visible_ids.len());
    let mut visible_set: BTreeSet<String> = BTreeSet::new();
    for raw in visible_ids {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        if visible_set.insert(trimmed.to_ascii_lowercase()) {
            visible.push(trimmed.to_string());
        }
    }
    if visible.is_empty() {
        return global_order.to_vec();
    }

    let Some(from_vis) = visible
        .iter()
        .position(|id| id.eq_ignore_ascii_case(dragged_trimmed))
    else {
        return global_order.to_vec();
    };
    let clamped_target = target_visible_index.min(visible.len() - 1);
    if from_vis == clamped_target {
        return global_order.to_vec();
    }

    let mut merged: Vec<String> = Vec::with_capacity(global_order.len() + visible.len());
    let mut merged_seen: BTreeSet<String> = BTreeSet::new();
    for raw in global_order.iter().chain(visible.iter()) {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        if merged_seen.insert(trimmed.to_ascii_lowercase()) {
            merged.push(trimmed.to_string());
        }
    }

    let moved = visible.remove(from_vis);
    visible.insert(clamped_target, moved);

    let mut reordered_iter = visible.into_iter();
    for slot in &mut merged {
        if visible_set.contains(&slot.to_ascii_lowercase())
            && let Some(next_id) = reordered_iter.next()
        {
            *slot = next_id;
        }
    }
    merged
}

/// Case-insensitively reorders `favorites` (`GameRecord::id` and `PlatformEntry::id`)
/// by moving `from_id` to the slot of `to_id`. Returns `true` when order changed.
pub fn reorder_game_favorites(favorites: &mut Vec<String>, from_id: &str, to_id: &str) -> bool {
    let next = reorder_order_list(favorites, favorites, from_id, to_id, true);
    if next == *favorites {
        return false;
    }
    *favorites = next;
    true
}

/// Serializes `games-catalog.json` to pretty-printed UTF-8 JSON bytes.
pub fn serialize_game_catalog_json(catalog: &GameCatalog) -> Result<Vec<u8>> {
    serde_json::to_vec_pretty(catalog).context("serializing games-catalog.json")
}

pub fn save_game_catalog(path: &Path, catalog: &GameCatalog) -> Result<()> {
    let bytes = serialize_game_catalog_json(catalog)?;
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
            is_manual: false,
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
            is_manual: false,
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
            is_manual: false,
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

    #[test]
    fn override_rule_formatter_sanitizes_pipes_and_newlines() {
        let line = format_game_override_rule(
            "steam:12345",
            "Cyber | Special\r\nEdition | Deluxe",
            GameCategory::Action,
            r"D:\Games\Cyber\game.exe",
            "",
            r"D:\Games\Cyber",
        );
        assert_eq!(line.split('|').count(), 6);
        assert!(!line.contains('\r') && !line.contains('\n'));

        let rules = parse_game_overrides_rules(&line).unwrap();
        assert_eq!(rules.len(), 1);
        let applied = apply_game_override(
            &rules,
            "steam:12345",
            "Cyber | Special Edition",
            "Cyber | Special Edition",
            "steam://rungameid/12345",
        );
        assert!(applied.applied);
        assert!(applied.matched_exact_id);
        assert_eq!(applied.title, "Cyber - SpecialEdition - Deluxe");
        assert_eq!(applied.category, Some(GameCategory::Action));
        assert_eq!(applied.path, r"D:\Games\Cyber\game.exe");
        assert_eq!(applied.working_dir, r"D:\Games\Cyber");
    }

    #[test]
    fn manual_game_json_round_trip_dedup_merge_and_removal() {
        let dir = std::env::temp_dir().join(format!(
            "slatehud_manual_games_test_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let json_path = dir.join("games-manual.json");

        let mut entries = Vec::new();
        let e1 = ManualGameEntry::from_path(PathBuf::from(r"D:\Games\Cool Indie (Portable)\CoolIndie.exe"));
        let e1_dup = ManualGameEntry::from_path(PathBuf::from(r"d:/games/cool indie (portable)/coolindie.exe"));
        let e2 = ManualGameEntry::from_path(PathBuf::from(r"E:\Retro\Chrono.lnk"));
        assert!(upsert_manual_game(&mut entries, e1.clone()));
        assert!(!upsert_manual_game(&mut entries, e1_dup));
        assert!(upsert_manual_game(&mut entries, e2.clone()));
        assert_eq!(entries.len(), 2);

        save_manual_games(&json_path, &entries).unwrap();
        let loaded = load_manual_games(&json_path).unwrap();
        assert_eq!(loaded, entries);
        assert!(loaded[0].id.starts_with("manual:"));
        assert_eq!(loaded[0].title, "CoolIndie");

        // Merging deduplicates against already-scanned games by normalized path and alias.
        let mut catalog_games = vec![GameRecord {
            id: "gog:42".to_string(),
            title: "Cool Indie".to_string(),
            path: r"D:\Games\Cool Indie (Portable)\CoolIndie.exe".to_string(),
            source: "gog:hklm_wow6432".to_string(),
            source_kind: GameSourceKind::Gog,
            folder: r"D:\Games\Cool Indie (Portable)".to_string(),
            category: GameCategory::Rpg,
            arguments: String::new(),
            working_directory: r"D:\Games\Cool Indie (Portable)".to_string(),
            confidence: "platform".to_string(),
            available: true,
            aliases: Vec::new(),
            override_applied: false,
            steam_install_missing: false,
            presentation_override: false,
            hidden: false,
            favorite: false,
            is_manual: false,
            icon_path: None,
            icon_is_fallback: true,
        }];
        let manual_recs = vec![
            GameRecord {
                id: e1.id.clone(),
                title: e1.title.clone(),
                path: e1.path.to_string_lossy().into_owned(),
                source: "manual:games-manual.json".to_string(),
                source_kind: GameSourceKind::Manual,
                folder: r"D:\Games\Cool Indie (Portable)".to_string(),
                category: GameCategory::Other,
                arguments: String::new(),
                working_directory: r"D:\Games\Cool Indie (Portable)".to_string(),
                confidence: "manual".to_string(),
                available: true,
                aliases: Vec::new(),
                override_applied: false,
                steam_install_missing: false,
                presentation_override: false,
                hidden: false,
                favorite: false,
                is_manual: false,
                icon_path: None,
                icon_is_fallback: true,
            },
            GameRecord {
                id: e2.id.clone(),
                title: e2.title.clone(),
                path: e2.path.to_string_lossy().into_owned(),
                source: "manual:games-manual.json".to_string(),
                source_kind: GameSourceKind::Manual,
                folder: r"E:\Retro".to_string(),
                category: GameCategory::Other,
                arguments: String::new(),
                working_directory: r"E:\Retro".to_string(),
                confidence: "manual".to_string(),
                available: true,
                aliases: Vec::new(),
                override_applied: false,
                steam_install_missing: false,
                presentation_override: false,
                hidden: false,
                favorite: false,
                is_manual: false,
                icon_path: None,
                icon_is_fallback: true,
            },
        ];
        merge_manual_game_entries(&mut catalog_games, manual_recs);
        assert_eq!(catalog_games.len(), 2);
        let chrono = catalog_games.iter().find(|g| g.id == e2.id).unwrap();
        assert!(chrono.is_manual);

        // Case-insensitive removal.
        assert!(remove_manual_game(&mut entries, &e1.id.to_ascii_uppercase()));
        assert!(!remove_manual_game(&mut entries, "manual:missing"));
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].id, e2.id);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn riot_installs_and_uninstall_product_parsing() {
        let json = br#"{
            "associated_client": {
                "C:/Riot Games/VALORANT/live/": "C:/Riot Games/Riot Client/RiotClientServices.exe"
            },
            "rc_default": "C:/Riot Games/Riot Client/RiotClientServices.exe",
            "rc_live": "C:/Riot Games/Riot Client/RiotClientServices.exe"
        }"#;
        let parsed = parse_riot_client_installs_json(json).unwrap();
        assert_eq!(
            parsed.preferred_client_exe(),
            Some("C:/Riot Games/Riot Client/RiotClientServices.exe")
        );
        assert_eq!(parsed.associated_clients.len(), 1);

        let val = parse_riot_uninstall_product(
            "Riot Game valorant.live",
            r#""C:\Riot Games\Riot Client\RiotClientServices.exe" --uninstall-product=valorant --uninstall-patchline=live"#,
        )
        .unwrap();
        assert_eq!(val.id, "riot:valorant");
        assert_eq!(val.product, "valorant");
        assert_eq!(val.patchline.as_deref(), Some("live"));
        assert_eq!(
            format_riot_launch_args(&val.product, val.patchline.as_deref()),
            "--launch-product=valorant --launch-patchline=live"
        );

        let lol = parse_riot_uninstall_product("Riot Game league_of_legends.live", "").unwrap();
        assert_eq!(lol.id, "riot:league_of_legends");
        assert_eq!(lol.patchline.as_deref(), Some("live"));

        // Unknown patchline falls back to empty args (launch RiotClientServices.exe directly).
        let no_pl = parse_riot_uninstall_product("Riot Game bacon", "").unwrap();
        assert_eq!(no_pl.id, "riot:bacon");
        assert_eq!(no_pl.patchline, None);
        assert_eq!(format_riot_launch_args(&no_pl.product, None), "");

        // Riot Client itself must be excluded.
        assert!(parse_riot_uninstall_product("Riot Game riot_client.live", "").is_none());

        // Fallback to rc_live when rc_default is empty.
        let fallback = parse_riot_client_installs_json(br#"{"rc_default":"","rc_live":"D:/Riot/RiotClientServices.exe"}"#).unwrap();
        assert_eq!(fallback.preferred_client_exe(), Some("D:/Riot/RiotClientServices.exe"));
    }

    #[test]
    fn battlenet_uid_extraction_and_product_mapping() {
        let cmd = r#""C:\ProgramData\Battle.net\Agent\Blizzard Uninstaller.exe" --lang=enUS --uid=prometheus --displayname="Overwatch""#;
        assert!(is_battlenet_uninstall_string(cmd));
        let uid = extract_battlenet_uid(cmd).unwrap();
        assert_eq!(uid, "prometheus");
        assert_eq!(map_battlenet_product_code(&uid, "Overwatch"), Some("Pro"));
        assert_eq!(map_battlenet_product_code("wow", "World of Warcraft"), Some("WoW"));
        assert_eq!(map_battlenet_product_code("fenris", "Diablo IV"), Some("Fen"));
        assert_eq!(map_battlenet_product_code("s2", "StarCraft II"), Some("S2"));
        assert_eq!(map_battlenet_product_code("wtcg", "Hearthstone"), Some("WTCG"));
        assert_eq!(map_battlenet_product_code("VIPR", "Black Ops 4"), Some("VIPR"));
        assert_eq!(map_battlenet_product_code("ODIN", "Modern Warfare"), Some("ODIN"));
        assert_eq!(map_battlenet_product_code("LAZR", "MW2CR"), Some("LAZR"));
        assert_eq!(map_battlenet_product_code("ZEUS", "Cold War"), Some("ZEUS"));
        assert_eq!(map_battlenet_product_code("FORE", "Vanguard"), Some("FORE"));
        assert_eq!(map_battlenet_product_code("AUKS", "Call of Duty"), Some("AUKS"));
        assert_eq!(map_battlenet_product_code("unknown_uid", "Indie Title"), None);

        assert!(is_battlenet_client_entry("Battle.net", "Battle.net", Some("bna")));
        assert!(!is_battlenet_client_entry("Overwatch", "Overwatch", Some("prometheus")));
        assert_eq!(battlenet_slug(Some("wow_classic"), "World of Warcraft Classic"), "wow_classic");
        assert_eq!(battlenet_slug(None, "Call of Duty: HQ"), "call_of_duty_hq");
        assert!(!is_battlenet_uninstall_string(r#"C:\Program Files\Other\uninstall.exe --uid=foo"#));
    }

    #[test]
    fn xbox_microsoft_game_config_and_pfn_matching() {
        let xml = r#"<?xml version="1.0" encoding="utf-8"?>
<Game configVersion="1">
  <!-- <ShellVisuals DefaultDisplayName="Commented Out" /> -->
  <Identity Name="Microsoft.SeaofThieves" Publisher="CN=Microsoft Corporation" Version="2.120.1.0" />
  <ExecutableList>
    <Executable Name="Athena\Binaries\WinGDK\SoTGame.exe" Id="AppAthenaShipping" />
  </ExecutableList>
  <ShellVisuals DefaultDisplayName="Sea of Thieves"
                Square150x150Logo="Assets\Logo150.png"
                StoreLogo="Assets\Store.png" />
</Game>"#;
        let cfg = parse_microsoft_game_config(xml, "Sea of Thieves (PC)").unwrap();
        assert_eq!(cfg.identity_name, "Microsoft.SeaofThieves");
        assert_eq!(cfg.default_display_name.as_deref(), Some("Sea of Thieves"));
        assert_eq!(
            cfg.executable_name.as_deref(),
            Some(r"Athena\Binaries\WinGDK\SoTGame.exe")
        );
        assert_eq!(cfg.executable_id.as_deref(), Some("AppAthenaShipping"));
        assert_eq!(cfg.logo_rel_path.as_deref(), Some(r"Assets\Logo150.png"));
        assert_eq!(xbox_game_display_title(&cfg, "Sea of Thieves"), "Sea of Thieves");
        assert_eq!(xbox_game_id(&cfg, "Sea of Thieves"), "xbox:microsoft.seaofthieves");

        let packages = vec![
            "Microsoft.GamingApp_2401.1001.1.0_x64__8wekyb3d8bbwe".to_string(),
            "Microsoft.SeaofThieves_2.120.1.0_x64__8wekyb3d8bbwe".to_string(),
        ];
        assert_eq!(
            match_xbox_package_family_name(&cfg.identity_name, &packages).as_deref(),
            Some("Microsoft.SeaofThieves_8wekyb3d8bbwe")
        );

        // `ms-resource:` token falls back cleanly to cleaned folder name.
        let xml_res = r#"<Game configVersion="1">
  <Identity Name="BethesdaSoftworks.ProjectGold" Version="1.0.0.0" />
  <ExecutableList>
    <Executable Name="Starfield.exe" Id="Game" />
  </ExecutableList>
  <ShellVisuals DefaultDisplayName="ms-resource:DisplayName" Square150x150Logo="ms-resource:Logo" />
</Game>"#;
        let cfg_res = parse_microsoft_game_config(xml_res, "Starfield (Xbox)").unwrap();
        assert_eq!(cfg_res.default_display_name, None);
        assert_eq!(cfg_res.logo_rel_path, None);
        assert_eq!(xbox_game_display_title(&cfg_res, "Starfield (Xbox)"), "Starfield");
        assert!(is_shell_apps_folder(r"shell:AppsFolder\Microsoft.SeaofThieves_8wekyb3d8bbwe!AppAthenaShipping"));
    }

    #[test]
    fn merge_deduplicates_standalone_against_launcher_managed_folder() {
        let gog = GameRecord {
            id: "gog:1207664643".to_string(),
            title: "The Witcher 3".to_string(),
            path: r"C:\Games\Witcher 3\bin\x64\witcher3.exe".to_string(),
            source: "gog:hklm_wow6432".to_string(),
            source_kind: GameSourceKind::Gog,
            folder: r"C:\Games\Witcher 3".to_string(),
            category: GameCategory::Rpg,
            arguments: String::new(),
            working_directory: r"C:\Games\Witcher 3\bin\x64".to_string(),
            confidence: "platform".to_string(),
            available: true,
            aliases: Vec::new(),
            override_applied: false,
            steam_install_missing: false,
            presentation_override: false,
            hidden: false,
            favorite: false,
            is_manual: false,
            icon_path: None,
            icon_is_fallback: true,
        };
        let standalone_dup = GameRecord {
            id: "folder:w3hash".to_string(),
            source: "standalone:c:\\games".to_string(),
            source_kind: GameSourceKind::Standalone,
            confidence: "heuristic".to_string(),
            ..gog.clone()
        };
        let merged = merge_game_sources(
            &[],
            &[
                SourceScanResult {
                    source: "gog:hklm_wow6432".to_string(),
                    kind: GameSourceKind::Gog,
                    success: true,
                    games: vec![gog],
                },
                SourceScanResult {
                    source: "standalone:c:\\games".to_string(),
                    kind: GameSourceKind::Standalone,
                    success: true,
                    games: vec![standalone_dup],
                },
            ],
            &[],
        );
        assert_eq!(merged.len(), 1);
        assert_eq!(merged[0].id, "gog:1207664643");
        assert!(merged[0].aliases.contains(&"folder:w3hash".to_string()));
    }

    #[test]
    fn filter_available_platforms_hides_uninstalled_launchers() {
        let mk = |id: &str, title: &str, available: bool| PlatformEntry {
            id: id.to_string(),
            title: title.to_string(),
            path: String::new(),
            icon_source: String::new(),
            icon_index: 0,
            icon_path: None,
            icon_is_fallback: true,
            available,
        };
        let filtered = filter_available_platforms(vec![
            mk("platform:steam", "Steam", true),
            mk("platform:hoyoplay", "HoYoPlay", false),
            mk("platform:xxmi", "XXMI Launcher", false),
            mk("platform:riot", "Riot Client", true),
            mk("platform:games_folder", "Open Games Folder", true),
        ]);
        let ids: Vec<&str> = filtered.iter().map(|p| p.id.as_str()).collect();
        assert_eq!(ids, vec!["platform:steam", "platform:riot", "platform:games_folder"]);
    }

    #[test]
    fn steam_vdf_parses_trailing_escaped_backslash_paths() {
        let vdf = r#"
"libraryfolders"
{
    "0"
    {
        "path" "E:\\"
    }
    "1"
    {
        "path" "D:\\SteamLibrary\\"
    }
}
"#;
        let libs = parse_steam_library_folders_vdf(vdf);
        assert_eq!(libs, vec![r"E:\", r"D:\SteamLibrary\"]);

        let acf = r#"
"AppState"
{
    "appid" "524220"
    "name" "NieR:Automata \"YoRHa\"\\"
    "installdir" "NieRAutomata\\"
}
"#;
        let parsed = parse_steam_appmanifest_acf(acf).unwrap();
        assert_eq!(parsed.app_id, "524220");
        assert_eq!(parsed.name, r#"NieR:Automata "YoRHa"\\"#);
        assert_eq!(parsed.install_dir, r"NieRAutomata\\");
    }

    #[test]
    fn xml_and_launcher_ini_parsers_handle_non_ascii_utf8_boundaries() {
        // Multi-byte `™` inside an unrelated XML tag crossing `tag_name.len()` must not panic.
        let xml = r#"<Game><NieR™Tag foo="bar"/><Identity Name="NieR.Automata" /><ShellVisuals DefaultDisplayName="NieR:Automata™" /><Executable Name="NieRAutomata.exe" Id="Game" /></Game>"#;
        let cfg = parse_microsoft_game_config(xml, "NieRAutomata").unwrap();
        assert_eq!(cfg.identity_name, "NieR.Automata");
        assert_eq!(cfg.default_display_name.as_deref(), Some("NieR:Automata™"));
        assert_eq!(cfg.executable_name.as_deref(), Some("NieRAutomata.exe"));

        // Non-ASCII `Button.Launch` path crossing byte index 11 must not panic.
        let ini_non_ascii = "Button.Launch=中文游戏目录\\Game.exe\n";
        assert_eq!(parse_launcher_ini_target(ini_non_ascii), None);
        let ini_ok = "Button.Launch=<APP_PATH>\\NieR™\\Game.exe\n";
        assert_eq!(
            parse_launcher_ini_target(ini_ok).as_deref(),
            Some("NieR™\\Game.exe")
        );
    }

    #[test]
    fn riot_live_and_pbe_patchlines_produce_distinct_ids() {
        let live = parse_riot_uninstall_product("Riot Game league_of_legends.live", "").unwrap();
        let pbe = parse_riot_uninstall_product("Riot Game league_of_legends.pbe", "").unwrap();
        let unknown = parse_riot_uninstall_product("Riot Game league_of_legends", "").unwrap();

        assert_eq!(live.id, "riot:league_of_legends");
        assert_eq!(pbe.id, "riot:league_of_legends:pbe");
        assert_eq!(unknown.id, "riot:league_of_legends");
        assert_ne!(live.id, pbe.id);
    }

    #[test]
    fn epic_v2_skips_malformed_and_tombstone_lines_and_matches_platform_case_insensitively() {
        let mut titles = BTreeMap::new();
        titles.insert("item1".to_string(), "Hades II".to_string());
        let jsonl = r#"{"entries":[]}
{truncated corrupted json line
[1, 2, 3]
{"tombstone":true}
{"installationId":"bad_complete","namespace":"ns","itemId":"x","artifactId":"A","complete":true}
{"installationId":"i1","namespace":"ns1","itemId":"item1","artifactId":"HadesII","dir":"D:\\Games\\HadesII","complete":true,"platform":"windows"}
{"installationId":"i2","namespace":"ns2","itemId":"item2","artifactId":"MacGame","dir":"D:\\Games\\Mac","complete":true,"platform":"Mac"}
{"installationId":"i3","namespace":"ns3","itemId":"item3","artifactId":"RemovedGame","dir":"D:\\Games\\Rem","complete":true,"platform":"WINDOWS"}
{"installationId":"i3","removed":true}
"#;
        let manifests = parse_epic_v2_installations_jsonl(jsonl, &titles).unwrap();
        assert_eq!(manifests.len(), 1);
        assert_eq!(manifests[0].title, "Hades II");
        assert_eq!(manifests[0].install_dir, r"D:\Games\HadesII");
    }

    #[test]
    fn categorize_game_by_title_matches_gta_and_respects_word_boundaries() {
        assert_eq!(categorize_game_by_title("Grand Theft Auto VI"), GameCategory::Action);
        assert_eq!(categorize_game_by_title("GTA V"), GameCategory::Action);
        assert_eq!(
            categorize_game_by_title("ACE COMBAT 8 WINGS OF THEVE"),
            GameCategory::Action
        );
        assert_eq!(categorize_game_by_title("ragtag"), GameCategory::Other);
    }

    #[test]
    fn apply_custom_game_order_and_reorder_game_favorites_case_insensitive() {
        let mk_game = |id: &str, title: &str, cat: GameCategory| GameRecord {
            id: id.to_string(),
            title: title.to_string(),
            path: format!("steam://rungameid/{id}"),
            source: "steam:c".to_string(),
            source_kind: GameSourceKind::Steam,
            folder: r"C:\Steam".to_string(),
            category: cat,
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
            is_manual: false,
            icon_path: None,
            icon_is_fallback: true,
        };

        let mut games = vec![
            mk_game("steam:20", "Zeta", GameCategory::Action),
            mk_game("steam:10", "Alpha", GameCategory::Rpg),
            mk_game("hoyo:genshin", "Genshin Impact", GameCategory::Rpg),
            mk_game("steam:30", "Beta", GameCategory::Action),
        ];

        // Case-insensitive custom order places listed IDs first, then unlisted in default (category, title, id) order.
        let custom = vec!["STEAM:30".to_string(), "HOYO:GENSHIN".to_string()];
        apply_custom_game_order(&mut games, &custom);
        let ids: Vec<&str> = games.iter().map(|g| g.id.as_str()).collect();
        assert_eq!(ids, vec!["steam:30", "hoyo:genshin", "steam:10", "steam:20"]);

        // Empty custom order restores default (category, title, id) order.
        apply_custom_game_order(&mut games, &[]);
        let default_ids: Vec<&str> = games.iter().map(|g| g.id.as_str()).collect();
        assert_eq!(
            default_ids,
            vec!["steam:10", "hoyo:genshin", "steam:30", "steam:20"]
        );

        // Reorder favorites with both GameRecord::id and PlatformEntry::id case-insensitively.
        let mut favs = vec![
            "steam:10".to_string(),
            "platform:steam".to_string(),
            "hoyo:genshin".to_string(),
        ];
        assert!(reorder_game_favorites(&mut favs, "HOYO:GENSHIN", "STEAM:10"));
        assert_eq!(favs, vec!["hoyo:genshin", "steam:10", "platform:steam"]);
        assert!(reorder_game_favorites(&mut favs, "hoyo:genshin", "PLATFORM:STEAM"));
        assert_eq!(favs, vec!["steam:10", "platform:steam", "hoyo:genshin"]);
        assert!(!reorder_game_favorites(&mut favs, "steam:10", "STEAM:10"));
        assert!(!reorder_game_favorites(&mut favs, "steam:10", "steam:999"));
    }

    #[test]
    fn reorder_games_within_visible_subset_handles_all_tab_cross_page_moves() {
        let all: Vec<String> = vec![
            "steam:0",
            "steam:1",
            "steam:2",
            "steam:3",
            "steam:palworld", // index 4 (page 1, slot 4)
            "steam:5",
            "steam:6",
            "steam:7",
            "steam:8",        // index 8 (page 2, slot 0)
            "steam:9",
            "steam:10",
            "steam:11",       // index 11 (page 2, slot 3)
        ]
        .into_iter()
        .map(String::from)
        .collect();

        // Forward: index 4 (Palworld, page 1) -> index 8 (page 2, slot 0).
        let to_p2_slot0 =
            reorder_games_within_visible_subset(&all, &all, "STEAM:PALWORLD", 8);
        assert_eq!(to_p2_slot0.len(), 12);
        assert_eq!(to_p2_slot0[8], "steam:palworld");
        assert_eq!(to_p2_slot0[7], "steam:8");
        assert_eq!(to_p2_slot0[9], "steam:9");

        // Forward: index 4 (Palworld, page 1) -> index 11 (page 2, slot 3).
        let to_p2_slot3 =
            reorder_games_within_visible_subset(&all, &all, "steam:palworld", 11);
        assert_eq!(to_p2_slot3.len(), 12);
        assert_eq!(to_p2_slot3[11], "steam:palworld");
        assert_eq!(to_p2_slot3[10], "steam:11");

        // Backward: index 11 (page 2, slot 3) -> index 7 (page 1, last slot) & index 2 (page 1, slot 2).
        let back_to_p1_end =
            reorder_games_within_visible_subset(&to_p2_slot3, &to_p2_slot3, "steam:palworld", 7);
        assert_eq!(back_to_p1_end[7], "steam:palworld");
        assert_eq!(back_to_p1_end[8], "steam:8");
        assert_eq!(back_to_p1_end[9], "steam:9");

        let back_to_p1_mid =
            reorder_games_within_visible_subset(&all, &all, "steam:10", 2);
        assert_eq!(back_to_p1_mid[2], "steam:10");
        assert_eq!(back_to_p1_mid[3], "steam:2");
        assert_eq!(back_to_p1_mid[10], "steam:9");
        assert_eq!(back_to_p1_mid[11], "steam:11");

        // Out-of-bounds target clamps cleanly to last slot; missing/no-op returns unchanged.
        let clamped = reorder_games_within_visible_subset(&all, &all, "steam:0", 999);
        assert_eq!(clamped.last().map(String::as_str), Some("steam:0"));
        assert_eq!(
            reorder_games_within_visible_subset(&all, &all, "steam:404", 0),
            all
        );
        assert_eq!(
            reorder_games_within_visible_subset(&all, &all, "steam:4", 4),
            all
        );
    }

    #[test]
    fn reorder_games_within_visible_subset_preserves_other_categories_exact_global_slots() {
        // Interleaved global order containing 10 RPG games (spanning 2 pages of 8) plus
        // Action, Strategy, and Other games at fixed positions.
        let global: Vec<String> = vec![
            "rpg:0", "act:0", "rpg:1", "strat:0", "rpg:2", "other:0",
            "rpg:3", "rpg:4", "act:1", "rpg:5", "rpg:6", "strat:1",
            "rpg:7", "other:1", "rpg:8", "act:2", "rpg:9",
        ]
        .into_iter()
        .map(String::from)
        .collect();
        let rpg_visible: Vec<String> = global
            .iter()
            .filter(|id| id.starts_with("rpg:"))
            .cloned()
            .collect();
        assert_eq!(rpg_visible.len(), 10);

        // Move RPG page 1 item `rpg:2` (visible index 2) -> RPG page 2 slot 0 (visible index 8).
        let updated = reorder_games_within_visible_subset(&global, &rpg_visible, "RPG:2", 8);
        assert_eq!(updated.len(), global.len());

        // Every unrelated Action / Strategy / Other game MUST stay at its exact original global index!
        for (idx, orig) in global.iter().enumerate() {
            if !orig.starts_with("rpg:") {
                assert_eq!(
                    &updated[idx], orig,
                    "unrelated category item moved at global index {idx}"
                );
            }
        }

        // Filtered RPG view now shows `rpg:2` at visible index 8 (page 2, slot 0).
        let rpg_after: Vec<&str> = updated
            .iter()
            .filter(|id| id.starts_with("rpg:"))
            .map(String::as_str)
            .collect();
        assert_eq!(
            rpg_after,
            vec![
                "rpg:0", "rpg:1", "rpg:3", "rpg:4", "rpg:5", "rpg:6", "rpg:7", "rpg:8",
                "rpg:2", "rpg:9",
            ]
        );

        // Partial global order (some category items not yet in games-order.txt): ensures all
        // visible_ids appear in persisted global order while preserving unrelated entries.
        let partial_global = vec![
            "act:0".to_string(),
            "rpg:0".to_string(),
            "strat:0".to_string(),
        ];
        let small_rpg = vec!["rpg:0".to_string(), "rpg:1".to_string(), "rpg:2".to_string()];
        let appended =
            reorder_games_within_visible_subset(&partial_global, &small_rpg, "rpg:2", 0);
        assert_eq!(appended, vec!["act:0", "rpg:2", "strat:0", "rpg:0", "rpg:1"]);
    }

    #[test]
    fn pagination_drop_target_computes_exact_boundaries_without_panicking() {
        // 3 pages of 8 (20 items: p0 = 0..8, p1 = 8..16, p2 = 16..20).
        assert_eq!(pagination_drop_target(PageTurnDirection::Prev, 0, 8, 20), None);
        assert_eq!(
            pagination_drop_target(PageTurnDirection::Next, 0, 8, 20),
            Some((8, 1))
        );
        assert_eq!(
            pagination_drop_target(PageTurnDirection::Prev, 1, 8, 20),
            Some((7, 0))
        );
        assert_eq!(
            pagination_drop_target(PageTurnDirection::Next, 1, 8, 20),
            Some((16, 2))
        );
        assert_eq!(
            pagination_drop_target(PageTurnDirection::Prev, 2, 8, 20),
            Some((15, 1))
        );
        assert_eq!(pagination_drop_target(PageTurnDirection::Next, 2, 8, 20), None);

        // Partial 2nd page with only 1 item (9 items total, page_size 8).
        assert_eq!(
            pagination_drop_target(PageTurnDirection::Next, 0, 8, 9),
            Some((8, 1))
        );
        assert_eq!(
            pagination_drop_target(PageTurnDirection::Prev, 1, 8, 9),
            Some((7, 0))
        );

        // Single-page, empty, zero page_size, and out-of-range page inputs never panic.
        assert_eq!(pagination_drop_target(PageTurnDirection::Next, 0, 8, 8), None);
        assert_eq!(pagination_drop_target(PageTurnDirection::Prev, 0, 8, 8), None);
        assert_eq!(pagination_drop_target(PageTurnDirection::Next, 0, 8, 0), None);
        assert_eq!(pagination_drop_target(PageTurnDirection::Prev, 0, 0, 12), None);
        assert_eq!(
            pagination_drop_target(PageTurnDirection::Prev, 99, 8, 20),
            Some((15, 1))
        );
    }

    #[test]
    fn game_launch_args_normalization_validation_and_map_mutations() {
        assert_eq!(
            normalize_game_launch_args("  -use-d3d12  ").unwrap(),
            Some("-use-d3d12".to_string())
        );
        assert_eq!(
            normalize_game_launch_args("  -dx12 -windowed  ").unwrap(),
            Some("-dx12 -windowed".to_string())
        );
        assert_eq!(normalize_game_launch_args("").unwrap(), None);
        assert_eq!(normalize_game_launch_args("    ").unwrap(), None);

        // Control chars (\0, \r, \n, \x1b) are rejected cleanly.
        assert!(normalize_game_launch_args("-use-d3d12\0").is_err());
        assert!(normalize_game_launch_args("-use-d3d12\r\n-windowed").is_err());
        assert!(normalize_game_launch_args("-dx12\n-novid").is_err());
        assert!(normalize_game_launch_args("-dx12\x1b").is_err());

        // Length cap at GAME_LAUNCH_ARGS_MAX_LEN (512 chars).
        let exact_max = "a".repeat(GAME_LAUNCH_ARGS_MAX_LEN);
        assert_eq!(
            normalize_game_launch_args(&exact_max).unwrap(),
            Some(exact_max)
        );
        let over_max = "a".repeat(GAME_LAUNCH_ARGS_MAX_LEN + 1);
        assert!(normalize_game_launch_args(&over_max).is_err());

        // Map mutations normalize keys case-insensitively and delete entries when blank.
        let mut map = BTreeMap::new();
        assert!(set_game_launch_args(&mut map, "HOYO:Zenless", "  -use-d3d12  ").unwrap());
        assert_eq!(
            lookup_game_launch_args(&map, "hoyo:zenless"),
            Some("-use-d3d12")
        );
        assert!(!set_game_launch_args(&mut map, "hoyo:zenless", "-use-d3d12").unwrap());
        assert!(set_game_launch_args(&mut map, "HOYO:ZENLESS", "   ").unwrap());
        assert!(map.is_empty());
        assert_eq!(lookup_game_launch_args(&map, "hoyo:zenless"), None);
        assert!(!set_game_launch_args(&mut map, "hoyo:zenless", "").unwrap());
        assert!(set_game_launch_args(&mut map, "", "-dx12").is_err());
    }

    #[test]
    fn game_launch_args_json_round_trip_and_missing_file_default() {
        let dir = std::env::temp_dir().join(format!(
            "slatehud_games_args_test_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("games-args.json");

        // Backward-compatible empty default when games-args.json is absent.
        assert!(load_game_args(&path).unwrap().is_empty());

        let mut map = BTreeMap::new();
        set_game_launch_args(&mut map, "hoyo:zenless", "  -use-d3d12  ").unwrap();
        set_game_launch_args(&mut map, "gog:1207664643", "-dx12 -skipIntro").unwrap();
        save_game_args(&path, &map).unwrap();

        let loaded = load_game_args(&path).unwrap();
        assert_eq!(loaded, map);
        assert_eq!(
            lookup_game_launch_args(&loaded, "HOYO:ZENLESS"),
            Some("-use-d3d12")
        );
        assert_eq!(
            lookup_game_launch_args(&loaded, "gog:1207664643"),
            Some("-dx12 -skipIntro")
        );

        // Clearing an entry persists cleanly without stale keys.
        set_game_launch_args(&mut map, "hoyo:zenless", "").unwrap();
        save_game_args(&path, &map).unwrap();
        let reloaded = load_game_args(&path).unwrap();
        assert_eq!(reloaded.len(), 1);
        assert_eq!(lookup_game_launch_args(&reloaded, "hoyo:zenless"), None);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn game_launch_target_classification_and_spec_resolution() {
        assert_eq!(
            classify_game_launch_target(r"D:\Games\HoYoPlay\games\ZenlessZoneZero Game\ZenlessZoneZero.exe"),
            GameLaunchTargetKind::Executable
        );
        assert_eq!(
            classify_game_launch_target("steam://rungameid/730"),
            GameLaunchTargetKind::SteamUri
        );
        assert_eq!(
            classify_game_launch_target("com.epicgames.launcher://apps/Fortnite?action=launch"),
            GameLaunchTargetKind::OtherUri
        );
        assert_eq!(
            classify_game_launch_target(r"shell:AppsFolder\Microsoft.SeaofThieves_8wekyb3d8bbwe!AppAthenaShipping"),
            GameLaunchTargetKind::AppsFolder
        );
        assert_eq!(
            classify_game_launch_target("appsfolder|Microsoft.SeaofThieves_8wekyb3d8bbwe!App"),
            GameLaunchTargetKind::AppsFolder
        );
        assert!(should_default_parent_working_dir(r"D:\Games\ZZZ\ZenlessZoneZero.exe"));
        assert!(!should_default_parent_working_dir(r"C:\Users\Me\Desktop\Games\ZZZ.lnk"));
        assert!(!should_default_parent_working_dir("steam://rungameid/730"));

        let mk_game = |path: &str, args: &str, wd: &str| GameRecord {
            id: "hoyo:zenless".to_string(),
            title: "Zenless Zone Zero".to_string(),
            path: path.to_string(),
            source: "hoyo:d".to_string(),
            source_kind: GameSourceKind::HoYo,
            folder: r"D:\Games\HoYoPlay\games\ZenlessZoneZero Game".to_string(),
            category: GameCategory::Rpg,
            arguments: args.to_string(),
            working_directory: wd.to_string(),
            confidence: "known".to_string(),
            available: true,
            aliases: Vec::new(),
            override_applied: false,
            steam_install_missing: false,
            presentation_override: false,
            hidden: false,
            favorite: false,
            is_manual: false,
            icon_path: None,
            icon_is_fallback: true,
        };

        // Direct .exe passes custom args and defaults working_directory to exe parent folder.
        let zzz = mk_game(
            r"D:\Games\HoYoPlay\games\ZenlessZoneZero Game\ZenlessZoneZero.exe",
            "",
            "",
        );
        let spec = resolve_game_launch_spec(&zzz, Some("  -use-d3d12  "));
        assert_eq!(spec.target_kind, GameLaunchTargetKind::Executable);
        assert_eq!(spec.arguments, "-use-d3d12");
        assert_eq!(
            spec.working_directory,
            r"D:\Games\HoYoPlay\games\ZenlessZoneZero Game"
        );

        // Existing launcher flags (e.g. Riot) are preserved and combined with custom args.
        let riot = mk_game(
            r"C:\Riot Games\Riot Client\RiotClientServices.exe",
            "--launch-product=valorant --launch-patchline=live",
            "",
        );
        let riot_spec = resolve_game_launch_spec(&riot, Some("-windowed"));
        assert_eq!(
            riot_spec.arguments,
            "--launch-product=valorant --launch-patchline=live -windowed"
        );

        // AppsFolder & Steam URI ignore raw CLI args cleanly.
        let xbox = mk_game(
            r"shell:AppsFolder\Microsoft.SeaofThieves_8wekyb3d8bbwe!AppAthenaShipping",
            "",
            "",
        );
        let xbox_spec = resolve_game_launch_spec(&xbox, Some("-use-d3d12"));
        assert_eq!(xbox_spec.target_kind, GameLaunchTargetKind::AppsFolder);
        assert!(xbox_spec.arguments.is_empty());
        assert!(xbox_spec.working_directory.is_empty());

        let steam = mk_game("steam://rungameid/730", "", "");
        let steam_spec = resolve_game_launch_spec(&steam, Some("-dx12"));
        assert_eq!(steam_spec.target_kind, GameLaunchTargetKind::SteamUri);
        assert!(steam_spec.arguments.is_empty());
        assert!(steam_spec.working_directory.is_empty());
    }
}

//! Native Game Hub scanner replacing `ScanGames.ps1`, `GameDiscovery.ps1`, and `GameIcons.ps1`.
//! Discovers Steam (registry + VDF/ACF), Epic v1/v2, HoYoPlay, Standalone BFS (depth 4),
//! and `Desktop\Games`. Resolves optional SteamSpy/Steam Store genres via `slate-win32::http`
//! (2 s timeout, 2-failure circuit breaker per provider, 40 s budget), and extracts 128 px PNG
//! icons locally — including **Discord** (fixing the legacy missing-Discord icon bug).

use std::collections::{BTreeMap, HashSet, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::Result;
use slate_core::{
    CandidateExe, EPIC_CATALOG_CACHE_MAX_BYTES, EXCLUDED_INSTALL_DIRS,
    EXCLUDED_TOP_LEVEL_GAME_FOLDERS, GAME_CATALOG_VERSION, GAME_DEFAULT_FAVORITE_LIMIT,
    GameCatalog, GameCategory,
    GameOverrideRule, GameRecord, GameSourceKind, GenreCache, PlatformEntry, SourceScanResult,
    apply_game_override, categorize_game_by_title, choose_game_target, clamp_favorite_limit,
    clean_game_title, clean_steam_title, default_cache_dir, default_data_dir, expand_env_vars,
    game_icon_cache_hash, game_id, is_excluded_game_exe, is_excluded_game_source,
    is_excluded_icon_exe, is_excluded_steam_title, is_game_uri, is_platform_shortcut,
    is_play_script, load_game_catalog, load_recent_games, match_hoyo_exe, match_hoyo_folder,
    merge_game_sources, parse_epic_catalog_cache_json, parse_epic_launch_url_identity,
    parse_epic_v1_item_json, parse_epic_v2_installations_jsonl, parse_game_favorites,
    parse_game_overrides_rules, parse_game_preferences, parse_icon_location,
    parse_launcher_ini_target, parse_steam_appmanifest_acf, parse_steam_library_folders_vdf,
    parse_steam_store_category_json, parse_steamspy_category_json, parse_url_shortcut_ini,
    save_game_catalog, source_id,
};
use windows::Win32::System::Registry::{HKEY_CLASSES_ROOT, HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE};

use crate::http::http_get_bytes;
use crate::icons::{
    ICON_CACHE_GC_MAX_AGE_SECS, ensure_fallback_icon, extract_icon_png_atomic, gc_icon_cache,
};
use crate::scanners::{
    default_desktop_dir, file_mtime_dotnet_ticks, read_lnk_shortcut, read_reg_string,
};

const GENRE_HTTP_TIMEOUT_MS: i32 = 2_000;
const GENRE_HTTP_MAX_BYTES: usize = 512 * 1024;
const GENRE_LOOKUP_BUDGET_SECS: u64 = 40;
const MAX_PROVIDER_FAIL_STREAK: u32 = 2;
const BFS_MAX_DEPTH: usize = 4;

/// Configuration for `scan_games`.
#[derive(Debug, Clone)]
pub struct GameScanOptions {
    pub games_root: PathBuf,
    pub extra_game_roots: Vec<PathBuf>,
    pub excluded_drives: Vec<String>,
    pub xxmi_launcher: Option<PathBuf>,
    pub desktop_games_dir: Option<PathBuf>,
    pub icon_cache_dir: PathBuf,
    pub data_dir: PathBuf,
    pub cache_dir: PathBuf,
    pub overrides_path: Option<PathBuf>,
    pub favorites_path: Option<PathBuf>,
    pub preferences_path: Option<PathBuf>,
    pub recent_path: Option<PathBuf>,
    pub favorite_limit: usize,
    pub no_network: bool,
    pub extract_icons: bool,
}

impl Default for GameScanOptions {
    fn default() -> Self {
        let cache_dir = default_cache_dir();
        let data_dir = default_data_dir();
        let desktop_games_dir = default_desktop_dir().map(|d| d.join("Games"));
        Self {
            games_root: PathBuf::from(r"C:\Games"),
            extra_game_roots: Vec::new(),
            excluded_drives: Vec::new(),
            xxmi_launcher: None,
            desktop_games_dir,
            icon_cache_dir: cache_dir.join("GameIcons"),
            data_dir,
            cache_dir,
            overrides_path: None,
            favorites_path: None,
            preferences_path: None,
            recent_path: None,
            favorite_limit: GAME_DEFAULT_FAVORITE_LIMIT,
            no_network: false,
            extract_icons: true,
        }
    }
}

/// Summary returned by `scan_games`.
#[derive(Debug, Clone)]
pub struct GameScanReport {
    pub games: Vec<GameRecord>,
    pub platforms: Vec<PlatformEntry>,
    pub favorites: Vec<String>,
    pub recents: Vec<String>,
    pub counts_by_source: BTreeMap<GameSourceKind, usize>,
    pub counts_by_category: BTreeMap<GameCategory, usize>,
    pub overrides_applied: usize,
    pub icon_hits: usize,
    pub icon_fallbacks: usize,
    pub icon_cache_dir: PathBuf,
    pub warnings: Vec<String>,
    pub elapsed_ms: u128,
}

struct GenreLookupCtx {
    cache: GenreCache,
    no_network: bool,
    deadline: Instant,
    now_unix: i64,
    spy_fail_streak: u32,
    store_fail_streak: u32,
    failed_app_ids: HashSet<String>,
}

impl GenreLookupCtx {
    fn new(cache_path: &Path, no_network: bool) -> Self {
        let now_unix = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);
        Self {
            cache: GenreCache::load(cache_path),
            no_network,
            deadline: Instant::now() + Duration::from_secs(GENRE_LOOKUP_BUDGET_SECS),
            now_unix,
            spy_fail_streak: 0,
            store_fail_streak: 0,
            failed_app_ids: HashSet::new(),
        }
    }

    fn steam_category(&mut self, app_id: &str) -> Option<GameCategory> {
        if app_id.is_empty() || !app_id.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        let (fresh, last_known) = self.cache.lookup(app_id, self.now_unix);
        if fresh {
            return last_known;
        }
        if self.no_network
            || Instant::now() >= self.deadline
            || self.failed_app_ids.contains(app_id)
        {
            return last_known;
        }

        let mut resolved: Option<GameCategory> = None;
        let mut source_label = "";
        let mut spy_ok = false;
        let mut store_ok = false;

        if self.spy_fail_streak < MAX_PROVIDER_FAIL_STREAK {
            let url = format!("https://steamspy.com/api.php?request=appdetails&appid={app_id}");
            match http_get_bytes(&url, GENRE_HTTP_TIMEOUT_MS, GENRE_HTTP_MAX_BYTES) {
                Ok(bytes) => {
                    if let Some((ok, cat)) = parse_steamspy_category_json(&bytes) {
                        spy_ok = ok;
                        self.spy_fail_streak = 0;
                        if cat.is_some() {
                            resolved = cat;
                            source_label = "SteamSpy";
                        }
                    } else {
                        self.spy_fail_streak += 1;
                    }
                }
                Err(_) => {
                    self.spy_fail_streak += 1;
                }
            }
        }

        if resolved.is_none()
            && Instant::now() < self.deadline
            && self.store_fail_streak < MAX_PROVIDER_FAIL_STREAK
        {
            let url = format!(
                "https://store.steampowered.com/api/appdetails?appids={app_id}&filters=genres"
            );
            match http_get_bytes(&url, GENRE_HTTP_TIMEOUT_MS, GENRE_HTTP_MAX_BYTES) {
                Ok(bytes) => {
                    if let Some((ok, cat)) = parse_steam_store_category_json(&bytes, app_id) {
                        store_ok = ok;
                        self.store_fail_streak = 0;
                        if cat.is_some() {
                            resolved = cat;
                            source_label = "SteamStore";
                        }
                    } else {
                        self.store_fail_streak += 1;
                    }
                }
                Err(_) => {
                    self.store_fail_streak += 1;
                }
            }
        }

        if self.cache.record_outcome(
            app_id,
            resolved,
            source_label,
            spy_ok,
            store_ok,
            self.now_unix,
        ) {
            return resolved;
        }
        self.failed_app_ids.insert(app_id.to_string());
        last_known
    }
}

/// Runs the native Game Hub scan, merges sources, resolves local 128 px icons (including Discord),
/// writes `games-catalog.json` and `steam_genres.json`, and runs icon cache GC.
pub fn scan_games(opts: &GameScanOptions) -> Result<GameScanReport> {
    let start = Instant::now();
    let mut warnings = Vec::new();
    let fav_limit = clamp_favorite_limit(opts.favorite_limit);

    let catalog_path = opts.data_dir.join("games-catalog.json");
    let previous = load_game_catalog(&catalog_path)
        .ok()
        .flatten()
        .map(|c| c.games)
        .unwrap_or_default();

    let override_rules: Vec<GameOverrideRule> = if let Some(ref p) = opts.overrides_path
        && p.is_file()
    {
        match fs::read_to_string(p)
            .map_err(anyhow::Error::from)
            .and_then(|t| parse_game_overrides_rules(&t))
        {
            Ok(rules) => rules,
            Err(err) => {
                warnings.push(format!("Overrides.txt error: {err:#}"));
                Vec::new()
            }
        }
    } else {
        Vec::new()
    };

    let mut game_roots: Vec<PathBuf> = vec![opts.games_root.clone()];
    for extra in &opts.extra_game_roots {
        if !game_roots
            .iter()
            .any(|g| g.to_string_lossy().eq_ignore_ascii_case(&extra.to_string_lossy()))
        {
            game_roots.push(extra.clone());
        }
    }

    let desktop_games = opts
        .desktop_games_dir
        .clone()
        .or_else(|| default_desktop_dir().map(|d| d.join("Games")));

    let steam_libs = discover_steam_libraries(&opts.excluded_drives, &mut warnings);
    let mut platforms = build_platform_entries(opts, &steam_libs, desktop_games.as_deref());

    let genre_cache_path = opts.cache_dir.join("steam_genres.json");
    let mut genres = GenreLookupCtx::new(&genre_cache_path, opts.no_network);
    let mut discovered_icon_exes: BTreeMap<String, PathBuf> = BTreeMap::new();
    let mut results: Vec<SourceScanResult> = Vec::new();

    // 1. Steam libraries
    for lib in &steam_libs {
        let src_id = source_id("steam", lib);
        match find_steam_games(lib, &src_id, &override_rules, &mut genres) {
            Ok(games) => results.push(SourceScanResult {
                source: src_id,
                kind: GameSourceKind::Steam,
                success: true,
                games,
            }),
            Err(err) => {
                warnings.push(format!("Steam library {}: {err:#}", lib.display()));
                results.push(SourceScanResult {
                    source: src_id,
                    kind: GameSourceKind::Steam,
                    success: false,
                    games: Vec::new(),
                });
            }
        }
    }

    // 2. Standalone roots
    for root in &game_roots {
        if is_excluded_game_source(root, &opts.excluded_drives) {
            continue;
        }
        let src_id = source_id("standalone", root);
        if !root.is_dir() {
            warnings.push(format!("Games folder unavailable: {}", root.display()));
            results.push(SourceScanResult {
                source: src_id,
                kind: GameSourceKind::Standalone,
                success: false,
                games: Vec::new(),
            });
            continue;
        }
        match find_folder_games(
            root,
            &src_id,
            GameSourceKind::Standalone,
            &override_rules,
            &mut genres,
            &mut discovered_icon_exes,
        ) {
            Ok(games) => results.push(SourceScanResult {
                source: src_id,
                kind: GameSourceKind::Standalone,
                success: true,
                games,
            }),
            Err(err) => {
                warnings.push(format!("Standalone root {}: {err:#}", root.display()));
                results.push(SourceScanResult {
                    source: src_id,
                    kind: GameSourceKind::Standalone,
                    success: false,
                    games: Vec::new(),
                });
            }
        }
    }

    // 3. HoYoPlay roots
    let mut hoyo_roots: Vec<PathBuf> = game_roots
        .iter()
        .map(|r| r.join("HoYoPlay").join("games"))
        .collect();
    let default_hoyo = PathBuf::from(r"C:\Program Files\HoYoPlay\games");
    if !hoyo_roots
        .iter()
        .any(|p| p.to_string_lossy().eq_ignore_ascii_case(&default_hoyo.to_string_lossy()))
    {
        hoyo_roots.push(default_hoyo);
    }
    for root in hoyo_roots {
        if is_excluded_game_source(&root, &opts.excluded_drives) || !root.is_dir() {
            continue;
        }
        let src_id = source_id("hoyo", &root);
        match find_folder_games(
            &root,
            &src_id,
            GameSourceKind::HoYo,
            &override_rules,
            &mut genres,
            &mut discovered_icon_exes,
        ) {
            Ok(games) => results.push(SourceScanResult {
                source: src_id,
                kind: GameSourceKind::HoYo,
                success: true,
                games,
            }),
            Err(err) => warnings.push(format!("HoYoPlay root {}: {err:#}", root.display())),
        }
    }

    // 4. Epic v2 (`%LOCALAPPDATA%\com.epicgames.eglv2`) & v1 (`%ProgramData%\Epic\...`)
    if let Some(local_app_data) = std::env::var_os("LOCALAPPDATA") {
        let epic_v2 = PathBuf::from(local_app_data).join("com.epicgames.eglv2");
        if epic_v2.is_dir() && !is_excluded_game_source(&epic_v2, &opts.excluded_drives) {
            let src_id = source_id("epic", &epic_v2);
            match find_epic_v2_games(&epic_v2, &src_id, &opts.excluded_drives, &override_rules) {
                Ok(games) => results.push(SourceScanResult {
                    source: src_id,
                    kind: GameSourceKind::Epic,
                    success: true,
                    games,
                }),
                Err(err) => warnings.push(format!("Epic v2: {err:#}")),
            }
        }
    }
    if let Some(prog_data) = std::env::var_os("ProgramData") {
        let epic_v1 = PathBuf::from(prog_data).join(r"Epic\EpicGamesLauncher\Data\Manifests");
        if epic_v1.is_dir() && !is_excluded_game_source(&epic_v1, &opts.excluded_drives) {
            let src_id = source_id("epic", &epic_v1);
            match find_epic_v1_games(&epic_v1, &src_id, &opts.excluded_drives, &override_rules) {
                Ok(games) => results.push(SourceScanResult {
                    source: src_id,
                    kind: GameSourceKind::Epic,
                    success: true,
                    games,
                }),
                Err(err) => warnings.push(format!("Epic v1: {err:#}")),
            }
        }
    }

    // 5. Desktop\Games (shortcuts + standalone folders)
    if let Some(ref desk_games) = desktop_games
        && desk_games.is_dir()
        && !is_excluded_game_source(desk_games, &opts.excluded_drives)
    {
        let src_id = source_id("desktop", desk_games);
        let mut items = Vec::new();
        match find_shortcut_games(desk_games, &src_id, &platforms, &override_rules, &mut genres) {
            Ok(mut sc) => items.append(&mut sc),
            Err(err) => warnings.push(format!("Desktop\\Games shortcuts: {err:#}")),
        }
        if let Ok(mut folders) = find_folder_games(
            desk_games,
            &src_id,
            GameSourceKind::Desktop,
            &override_rules,
            &mut genres,
            &mut discovered_icon_exes,
        ) {
            items.append(&mut folders);
        }
        results.push(SourceScanResult {
            source: src_id,
            kind: GameSourceKind::Desktop,
            success: true,
            games: items,
        });
    }

    if genres.cache.dirty {
        let _ = genres.cache.save_atomic(&genre_cache_path);
    }

    let mut games = merge_game_sources(&previous, &results, &platforms);
    games.retain(|g| g.folder.is_empty() || !is_excluded_game_source(Path::new(&g.folder), &opts.excluded_drives));

    // Apply fallback title categorization for anything still `OTHER` without an override.
    for game in &mut games {
        if !game.override_applied && game.category == GameCategory::Other {
            game.category = categorize_game_by_title(&game.title);
        }
    }

    // Re-apply Overrides.txt exact-ID rules post-merge (ensures rewritten IDs like Fortnite still match).
    for game in &mut games {
        let ov = apply_game_override(&override_rules, &game.id, "", &game.title, &game.path);
        if ov.matched_exact_id {
            game.title = ov.title;
            if let Some(cat) = ov.category {
                game.category = cat;
            }
            game.path = ov.path;
            if !ov.arguments.is_empty() {
                game.arguments = ov.arguments;
            }
            if !ov.working_dir.is_empty() {
                game.working_directory = ov.working_dir;
            }
            game.override_applied = true;
        }
    }
    games.retain(|g| g.category != GameCategory::Hide);

    // Preferences.txt (hidden & category overrides).
    if let Some(ref p) = opts.preferences_path
        && p.is_file()
        && let Ok(text) = fs::read_to_string(p)
    {
        let prefs = parse_game_preferences(&text);
        let pref_map: BTreeMap<String, _> = prefs
            .into_iter()
            .map(|e| (e.id.to_ascii_lowercase(), e))
            .collect();
        for game in &mut games {
            if let Some(pref) = pref_map.get(&game.id.to_ascii_lowercase()) {
                game.hidden = pref.hidden;
                if let Some(ref cat_raw) = pref.category
                    && let Some(cat) = GameCategory::parse(cat_raw)
                    && cat != GameCategory::Hide
                {
                    game.category = cat;
                }
            }
        }
    }

    // Favorites.txt (capped 1..=12, default 8).
    let favorites: Vec<String> = if let Some(ref p) = opts.favorites_path
        && p.is_file()
        && let Ok(text) = fs::read_to_string(p)
    {
        parse_game_favorites(&text)
            .into_iter()
            .take(fav_limit)
            .map(|f| f.id)
            .collect()
    } else {
        Vec::new()
    };
    let fav_set: HashSet<String> = favorites.iter().map(|s| s.to_ascii_lowercase()).collect();
    for game in &mut games {
        game.favorite = fav_set.contains(&game.id.to_ascii_lowercase());
    }

    let recents = opts
        .recent_path
        .as_deref()
        .map(load_recent_games)
        .unwrap_or_default();

    // 100% local icon extraction (including Discord in `platforms`!).
    let mut icon_hits = 0usize;
    let mut icon_fallbacks = 0usize;
    let mut active_icons: HashSet<String> = HashSet::new();

    if opts.extract_icons {
        let fallback = match ensure_fallback_icon(&opts.icon_cache_dir) {
            Ok(p) => Some(p),
            Err(err) => {
                warnings.push(format!("game fallback icon failed: {err:#}"));
                None
            }
        };

        for game in &mut games {
            let (path, is_fb) = resolve_and_cache_game_icon(
                game,
                &discovered_icon_exes,
                &opts.icon_cache_dir,
                fallback.as_deref(),
            );
            if let Some(ref p) = path
                && !is_fb
                && let Some(name) = p.file_name().and_then(|n| n.to_str())
            {
                active_icons.insert(name.to_ascii_lowercase());
            }
            if is_fb {
                icon_fallbacks += 1;
            } else {
                icon_hits += 1;
            }
            game.icon_path = path;
            game.icon_is_fallback = is_fb;
        }

        for plat in &mut platforms {
            let (path, is_fb) = resolve_and_cache_platform_icon(
                plat,
                &opts.icon_cache_dir,
                fallback.as_deref(),
            );
            if let Some(ref p) = path
                && !is_fb
                && let Some(name) = p.file_name().and_then(|n| n.to_str())
            {
                active_icons.insert(name.to_ascii_lowercase());
            }
            if is_fb {
                icon_fallbacks += 1;
            } else {
                icon_hits += 1;
            }
            plat.icon_path = path;
            plat.icon_is_fallback = is_fb;
        }

        let _ = gc_icon_cache(
            &opts.icon_cache_dir,
            &active_icons,
            Duration::from_secs(ICON_CACHE_GC_MAX_AGE_SECS),
        );
    }

    let catalog = GameCatalog {
        version: GAME_CATALOG_VERSION,
        games: games.clone(),
        platforms: platforms.clone(),
        favorites: favorites.clone(),
        recents: recents.clone(),
        warnings: warnings.clone(),
    };
    if let Err(err) = save_game_catalog(&catalog_path, &catalog) {
        warnings.push(format!("saving games-catalog.json failed: {err:#}"));
    }

    let mut counts_by_source: BTreeMap<GameSourceKind, usize> = BTreeMap::new();
    let mut counts_by_category: BTreeMap<GameCategory, usize> = BTreeMap::new();
    let mut overrides_applied = 0usize;
    for g in &games {
        *counts_by_source.entry(g.source_kind).or_insert(0) += 1;
        *counts_by_category.entry(g.category).or_insert(0) += 1;
        if g.override_applied {
            overrides_applied += 1;
        }
    }

    Ok(GameScanReport {
        games,
        platforms,
        favorites,
        recents,
        counts_by_source,
        counts_by_category,
        overrides_applied,
        icon_hits,
        icon_fallbacks,
        icon_cache_dir: opts.icon_cache_dir.clone(),
        warnings,
        elapsed_ms: start.elapsed().as_millis(),
    })
}

fn discover_steam_libraries(excluded: &[String], warnings: &mut Vec<String>) -> Vec<PathBuf> {
    let mut seen: HashSet<String> = HashSet::new();
    let mut libs: Vec<PathBuf> = Vec::new();
    let mut push_lib = |p: PathBuf| {
        if is_excluded_game_source(&p, excluded) {
            return;
        }
        let key = p
            .to_string_lossy()
            .replace('/', "\\")
            .trim_end_matches('\\')
            .to_ascii_lowercase();
        if !key.is_empty() && seen.insert(key) {
            libs.push(p);
        }
    };

    let reg_steam = read_reg_string(HKEY_CURRENT_USER, r"Software\Valve\Steam", Some("SteamPath"))
        .or_else(|| {
            read_reg_string(
                HKEY_LOCAL_MACHINE,
                r"SOFTWARE\WOW6432Node\Valve\Steam",
                Some("InstallPath"),
            )
        });

    if let Some(steam_root) = reg_steam {
        let root_path = PathBuf::from(steam_root.replace('/', "\\"));
        if !is_excluded_game_source(&root_path, excluded) {
            push_lib(root_path.clone());
            let vdf_path = root_path.join(r"steamapps\libraryfolders.vdf");
            match fs::read_to_string(&vdf_path) {
                Ok(text) => {
                    for p in parse_steam_library_folders_vdf(&text) {
                        push_lib(PathBuf::from(p));
                    }
                }
                Err(_) => warnings.push("Steam libraryfolders.vdf could not be read.".to_string()),
            }
        }
    }

    for default_root in [
        r"C:\Program Files (x86)\Steam",
        r"C:\SteamLibrary",
        r"D:\SteamLibrary",
        r"E:\SteamLibrary",
    ] {
        let p = PathBuf::from(default_root);
        if !is_excluded_game_source(&p, excluded) && p.is_dir() {
            push_lib(p);
        }
    }

    libs
}

fn find_steam_games(
    library: &Path,
    src_id: &str,
    overrides: &[GameOverrideRule],
    genres: &mut GenreLookupCtx,
) -> Result<Vec<GameRecord>> {
    let steamapps = library.join("steamapps");
    if !steamapps.is_dir() {
        anyhow::bail!("missing steamapps folder in {}", library.display());
    }
    let mut manifests: Vec<PathBuf> = fs::read_dir(&steamapps)?
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.is_file()
                && p.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| {
                        let l = n.to_ascii_lowercase();
                        l.starts_with("appmanifest_") && l.ends_with(".acf")
                    })
        })
        .collect();
    manifests.sort();

    let mut games = Vec::new();
    for mf in manifests {
        let text = fs::read_to_string(&mf)?;
        let parsed = parse_steam_appmanifest_acf(&text)?;
        if is_excluded_steam_title(&parsed.name) {
            continue;
        }
        let folder = steamapps.join("common").join(&parsed.install_dir);
        if !folder.is_dir() {
            continue;
        }
        let clean = clean_steam_title(&parsed.name);
        let id = format!("steam:{}", parsed.app_id);
        let default_uri = format!("steam://rungameid/{}", parsed.app_id);
        let ov = apply_game_override(overrides, &id, &parsed.name, &clean, &default_uri);
        if ov.category == Some(GameCategory::Hide) {
            continue;
        }
        let category = ov
            .category
            .or_else(|| genres.steam_category(&parsed.app_id))
            .unwrap_or(GameCategory::Other);
        games.push(build_game_record(
            id,
            ov.title,
            ov.path,
            src_id.to_string(),
            GameSourceKind::Steam,
            folder.to_string_lossy().into_owned(),
            category,
            ov.arguments,
            ov.working_dir,
            "platform".to_string(),
            ov.applied,
            Vec::new(),
            false,
            false,
        ));
    }
    Ok(games)
}

fn find_epic_v2_games(
    root: &Path,
    src_id: &str,
    excluded: &[String],
    overrides: &[GameOverrideRule],
) -> Result<Vec<GameRecord>> {
    let journal_path = root.join("installations.jsonl");
    if !journal_path.is_file() {
        return Ok(Vec::new());
    }
    let cache_path = root.join(r"cache\prod\catalog-cache.json");
    let catalog_titles = if cache_path.is_file()
        && fs::metadata(&cache_path)
            .map(|m| m.len() <= EPIC_CATALOG_CACHE_MAX_BYTES)
            .unwrap_or(false)
        && let Ok(bytes) = fs::read(&cache_path)
    {
        parse_epic_catalog_cache_json(&bytes).unwrap_or_default()
    } else {
        BTreeMap::new()
    };

    let journal_text = fs::read_to_string(&journal_path)?;
    let manifests = parse_epic_v2_installations_jsonl(&journal_text, &catalog_titles)?;
    let mut games = Vec::new();
    for m in manifests {
        let folder = PathBuf::from(expand_env_vars(&m.install_dir));
        if is_excluded_game_source(&folder, excluded) || !folder.is_dir() {
            continue;
        }
        let ov = apply_game_override(overrides, &m.id, &m.title, &m.title, &m.launch_uri);
        if ov.category == Some(GameCategory::Hide) {
            continue;
        }
        games.push(build_game_record(
            m.id,
            ov.title,
            ov.path,
            src_id.to_string(),
            GameSourceKind::Epic,
            folder.to_string_lossy().into_owned(),
            ov.category.unwrap_or(GameCategory::Other),
            ov.arguments,
            ov.working_dir,
            "platform".to_string(),
            ov.applied,
            Vec::new(),
            false,
            false,
        ));
    }
    Ok(games)
}

fn find_epic_v1_games(
    manifests_dir: &Path,
    src_id: &str,
    excluded: &[String],
    overrides: &[GameOverrideRule],
) -> Result<Vec<GameRecord>> {
    let mut files: Vec<PathBuf> = fs::read_dir(manifests_dir)?
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.is_file()
                && p.extension()
                    .and_then(|e| e.to_str())
                    .is_some_and(|e| e.eq_ignore_ascii_case("item"))
        })
        .collect();
    files.sort();
    let mut games = Vec::new();
    for f in files {
        let Ok(text) = fs::read_to_string(&f) else {
            continue;
        };
        let Ok(Some(m)) = parse_epic_v1_item_json(&text) else {
            continue;
        };
        let folder = PathBuf::from(expand_env_vars(&m.install_dir));
        if is_excluded_game_source(&folder, excluded) || !folder.is_dir() {
            continue;
        }
        let ov = apply_game_override(overrides, &m.id, &m.title, &m.title, &m.launch_uri);
        if ov.category == Some(GameCategory::Hide) {
            continue;
        }
        games.push(build_game_record(
            m.id,
            ov.title,
            ov.path,
            src_id.to_string(),
            GameSourceKind::Epic,
            folder.to_string_lossy().into_owned(),
            ov.category.unwrap_or(GameCategory::Other),
            ov.arguments,
            ov.working_dir,
            "platform".to_string(),
            ov.applied,
            Vec::new(),
            false,
            false,
        ));
    }
    Ok(games)
}

struct InstallScanResult {
    exes: Vec<CandidateExe>,
    scripts: Vec<String>,
    steam_appid_path: Option<PathBuf>,
    best_icon_exe: Option<PathBuf>,
}

fn scan_install_files_bfs(root: &Path, max_depth: usize) -> InstallScanResult {
    let mut exes = Vec::new();
    let mut scripts = Vec::new();
    let mut steam_appid_path = None;
    let mut best_icon_exe: Option<PathBuf> = None;
    let mut best_icon_len = 0u64;

    let excluded_dirs: HashSet<&'static str> = EXCLUDED_INSTALL_DIRS.iter().copied().collect();
    let mut queue: VecDeque<(PathBuf, usize)> = VecDeque::new();
    queue.push_back((root.to_path_buf(), 0));

    while let Some((dir, depth)) = queue.pop_front() {
        let Ok(rd) = fs::read_dir(&dir) else {
            continue;
        };
        let mut subdirs = Vec::new();
        for entry in rd.flatten() {
            let path = entry.path();
            let file_name = entry.file_name().to_string_lossy().into_owned();
            let lower = file_name.to_ascii_lowercase();
            let Ok(ft) = entry.file_type() else {
                continue;
            };
            if ft.is_file() {
                if steam_appid_path.is_none() && lower == "steam_appid.txt" {
                    steam_appid_path = Some(path);
                } else if lower.ends_with(".exe") {
                    if !is_excluded_game_exe(&file_name) {
                        let size_bytes = entry.metadata().map(|m| m.len()).unwrap_or(0);
                        let base_name = path
                            .file_stem()
                            .map(|s| s.to_string_lossy().into_owned())
                            .unwrap_or_default();
                        let has_unity_data = dir.join(format!("{base_name}_Data")).is_dir();
                        if !is_excluded_icon_exe(&file_name) && size_bytes >= best_icon_len {
                            best_icon_len = size_bytes;
                            best_icon_exe = Some(path.clone());
                        }
                        exes.push(CandidateExe {
                            path: path.to_string_lossy().into_owned(),
                            file_name,
                            base_name,
                            dir: dir.to_string_lossy().into_owned(),
                            size_bytes,
                            has_unity_data,
                        });
                    }
                } else if depth <= 1 && is_play_script(&file_name) {
                    scripts.push(path.to_string_lossy().into_owned());
                }
            } else if ft.is_dir() && depth < max_depth {
                if !excluded_dirs
                    .iter()
                    .any(|d| d.eq_ignore_ascii_case(&file_name))
                {
                    subdirs.push(path);
                }
            }
        }
        subdirs.sort();
        for sd in subdirs {
            queue.push_back((sd, depth + 1));
        }
    }

    InstallScanResult {
        exes,
        scripts,
        steam_appid_path,
        best_icon_exe,
    }
}

fn find_folder_games(
    root: &Path,
    src_id: &str,
    kind: GameSourceKind,
    overrides: &[GameOverrideRule],
    genres: &mut GenreLookupCtx,
    discovered_icon_exes: &mut BTreeMap<String, PathBuf>,
) -> Result<Vec<GameRecord>> {
    let mut folders: Vec<PathBuf> = fs::read_dir(root)?
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.is_dir())
        .collect();
    folders.sort();

    let mut games = Vec::new();
    for folder in folders {
        let Some(folder_name) = folder.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if EXCLUDED_TOP_LEVEL_GAME_FOLDERS
            .iter()
            .any(|ex| ex.eq_ignore_ascii_case(folder_name))
        {
            continue;
        }
        let hoyo = if kind == GameSourceKind::HoYo {
            match_hoyo_folder(folder_name)
        } else {
            None
        };
        let default_title = hoyo
            .map(|h| h.title.to_string())
            .unwrap_or_else(|| clean_game_title(folder_name));
        let folder_str = folder.to_string_lossy().into_owned();
        let id = hoyo
            .map(|h| h.id.to_string())
            .unwrap_or_else(|| game_id("folder", &folder_str));

        let ov = apply_game_override(overrides, &id, folder_name, &default_title, "");
        if ov.category == Some(GameCategory::Hide) {
            continue;
        }

        let scan = scan_install_files_bfs(&folder, BFS_MAX_DEPTH);
        if let Some(best_ico) = scan.best_icon_exe {
            discovered_icon_exes.insert(folder_str.to_ascii_lowercase(), best_ico);
        }

        let (resolved_path, confidence) = if !ov.path.is_empty() {
            (ov.path, "override".to_string())
        } else {
            let meta_rel = fs::read_to_string(folder.join("Launcher.ini"))
                .ok()
                .and_then(|ini| parse_launcher_ini_target(&ini))
                .filter(|rel| folder.join(rel).is_file());
            let Some(choice) = choose_game_target(
                &folder_str,
                &ov.title,
                hoyo.map(|h| h.exe),
                meta_rel.as_deref(),
                &scan.exes,
                &scan.scripts,
            ) else {
                continue;
            };
            (choice.path, choice.confidence)
        };

        let mut category = ov.category;
        if category.is_none() && kind == GameSourceKind::HoYo {
            category = Some(GameCategory::Rpg);
        }
        if category.is_none()
            && let Some(ref appid_path) = scan.steam_appid_path
            && let Ok(raw_id) = fs::read_to_string(appid_path)
        {
            let trimmed = raw_id.trim();
            if !trimmed.is_empty() && trimmed.bytes().all(|b| b.is_ascii_digit()) {
                category = genres.steam_category(trimmed);
            }
        }

        games.push(build_game_record(
            id,
            ov.title,
            resolved_path,
            src_id.to_string(),
            kind,
            folder_str,
            category.unwrap_or(GameCategory::Other),
            ov.arguments,
            ov.working_dir,
            confidence,
            ov.applied,
            Vec::new(),
            false,
            false,
        ));
    }
    Ok(games)
}

fn find_shortcut_games(
    dir: &Path,
    src_id: &str,
    platforms: &[PlatformEntry],
    overrides: &[GameOverrideRule],
    genres: &mut GenreLookupCtx,
) -> Result<Vec<GameRecord>> {
    let mut files: Vec<PathBuf> = fs::read_dir(dir)?
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.is_file()
                && p.extension()
                    .and_then(|e| e.to_str())
                    .is_some_and(|e| e.eq_ignore_ascii_case("lnk") || e.eq_ignore_ascii_case("url"))
        })
        .collect();
    files.sort();

    let mut games = Vec::new();
    for file in files {
        let Some(base_name) = file.file_stem().and_then(|s| s.to_str()) else {
            continue;
        };
        if is_shortcut_noise(base_name) {
            continue;
        }
        let ext = file
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| e.to_ascii_lowercase())
            .unwrap_or_default();
        let file_str = file.to_string_lossy().into_owned();
        let title = clean_game_title(base_name);

        if ext == "url" {
            let text = fs::read_to_string(&file).unwrap_or_default();
            let parsed = parse_url_shortcut_ini(&text);
            let url = parsed.url.trim();
            let sc_id = game_id("shortcut", &file_str);
            let pre_ov = apply_game_override(overrides, &sc_id, base_name, &title, "");
            let url_lower = url.to_ascii_lowercase();
            if (url.is_empty() || url_lower.starts_with("http://") || url_lower.starts_with("https://"))
                && pre_ov.path.is_empty()
            {
                continue;
            }
            let steam_app_id = url_lower.strip_prefix("steam://rungameid/").filter(|s| {
                !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())
            });
            let epic_identity = parse_epic_launch_url_identity(url);
            if steam_app_id.is_none()
                && epic_identity.is_none()
                && pre_ov.category.is_none()
                && is_platform_shortcut(&title, "", url, platforms)
            {
                continue;
            }

            if let Some(app_id) = steam_app_id {
                let clean = clean_steam_title(&title);
                let canonical_id = format!("steam:{app_id}");
                let ov = apply_game_override(overrides, &canonical_id, base_name, &clean, url);
                if ov.category == Some(GameCategory::Hide) {
                    continue;
                }
                let category = ov
                    .category
                    .or_else(|| genres.steam_category(app_id))
                    .unwrap_or(GameCategory::Other);
                let id = if ov.path != url
                    || !ov.arguments.is_empty()
                    || !ov.working_dir.is_empty()
                    || pre_ov.category.is_some()
                    || ov.title != clean
                {
                    sc_id
                } else {
                    canonical_id
                };
                let mut steam_missing = false;
                if pre_ov.path.is_empty() && !parsed.icon_file.is_empty() {
                    let ip = Path::new(&parsed.icon_file);
                    if ip.is_absolute()
                        && ip
                            .extension()
                            .and_then(|e| e.to_str())
                            .is_some_and(|e| e.eq_ignore_ascii_case("exe"))
                        && ip.components().next().is_some_and(|c| Path::new(c.as_os_str()).exists())
                        && !ip.is_file()
                    {
                        steam_missing = true;
                    }
                }
                let mut rec = build_game_record(
                    id,
                    ov.title,
                    ov.path,
                    src_id.to_string(),
                    GameSourceKind::Desktop,
                    dir.to_string_lossy().into_owned(),
                    category,
                    ov.arguments,
                    ov.working_dir,
                    "shortcut".to_string(),
                    ov.applied,
                    vec![file_str],
                    steam_missing,
                    false,
                );
                // Keep Steam URI shortcuts without a forced local working dir.
                if is_game_uri(&rec.path) && rec.working_directory.eq_ignore_ascii_case(&rec.folder) {
                    rec.working_directory.clear();
                }
                games.push(rec);
            } else {
                let default_target = if is_game_uri(url) { url } else { file_str.as_str() };
                let id = if let Some(ref ei) = epic_identity {
                    game_id("epic", ei)
                } else {
                    sc_id.clone()
                };
                let ov = apply_game_override(overrides, &id, base_name, &title, default_target);
                if ov.category == Some(GameCategory::Hide) {
                    continue;
                }
                let conf = if ov.path != default_target {
                    "override"
                } else {
                    "shortcut"
                };
                let final_id = if epic_identity.is_some()
                    && conf == "shortcut"
                    && ov.arguments.is_empty()
                    && ov.working_dir.is_empty()
                    && pre_ov.category.is_none()
                    && ov.title == title
                {
                    id
                } else {
                    sc_id
                };
                let aliases = if ov.path != file_str {
                    vec![file_str]
                } else {
                    Vec::new()
                };
                games.push(build_game_record(
                    final_id,
                    ov.title,
                    ov.path,
                    src_id.to_string(),
                    GameSourceKind::Desktop,
                    dir.to_string_lossy().into_owned(),
                    ov.category.unwrap_or(GameCategory::Other),
                    ov.arguments,
                    ov.working_dir,
                    conf.to_string(),
                    ov.applied,
                    aliases,
                    false,
                    false,
                ));
            }
        } else {
            let Ok(info) = read_lnk_shortcut(&file) else {
                continue;
            };
            let target_path = info.target_path.trim().trim_matches('"').to_string();
            let work_dir = info.working_dir.trim().trim_matches('"').to_string();
            let sc_id = game_id("shortcut", &file_str);
            let pre_ov = apply_game_override(overrides, &sc_id, base_name, &title, "");
            if !target_path.is_empty() {
                let leaf = Path::new(&target_path)
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("")
                    .to_ascii_lowercase();
                if (leaf.starts_with("unins")
                    || leaf.contains("setup")
                    || leaf.contains("installer")
                    || leaf.contains("wizard"))
                    && pre_ov.path.is_empty()
                {
                    continue;
                }
            }
            if pre_ov.category.is_none()
                && is_platform_shortcut(&title, &target_path, "", platforms)
            {
                continue;
            }
            let hoyo = match_hoyo_folder(base_name).or_else(|| {
                Path::new(&target_path)
                    .file_name()
                    .and_then(|n| n.to_str())
                    .and_then(match_hoyo_exe)
            });
            let eff_title = hoyo.map(|h| h.title.to_string()).unwrap_or(title.clone());
            let ov = apply_game_override(overrides, &sc_id, base_name, &eff_title, &file_str);
            if ov.category == Some(GameCategory::Hide) {
                continue;
            }
            let mut folder = dir.to_path_buf();
            if !target_path.is_empty()
                && let Some(parent) = Path::new(&target_path).parent()
                && parent.is_dir()
            {
                folder = parent.to_path_buf();
            } else if !work_dir.is_empty() && Path::new(&work_dir).is_dir() {
                folder = PathBuf::from(&work_dir);
            }

            let mut category = ov.category;
            if category.is_none() && hoyo.is_some() {
                category = Some(GameCategory::Rpg);
            }
            if category.is_none()
                && folder != dir
                && let Ok(raw_id) = fs::read_to_string(folder.join("steam_appid.txt"))
            {
                let t = raw_id.trim();
                if !t.is_empty() && t.bytes().all(|b| b.is_ascii_digit()) {
                    category = genres.steam_category(t);
                }
            }

            let mut confidence = if ov.path != file_str {
                "override".to_string()
            } else {
                "shortcut".to_string()
            };
            let target_parent = Path::new(&target_path)
                .parent()
                .map(|p| p.to_string_lossy().trim_end_matches('\\').to_ascii_lowercase())
                .unwrap_or_default();
            let wd_norm = work_dir.trim_end_matches('\\').to_ascii_lowercase();
            if !info.arguments.trim().is_empty() || (!wd_norm.is_empty() && wd_norm != target_parent)
            {
                confidence = "shortcut-custom".to_string();
            }

            let mut aliases = Vec::new();
            if !target_path.is_empty() {
                aliases.push(target_path.clone());
            }
            if ov.path != file_str {
                aliases.push(file_str.clone());
            }

            let mut rec = build_game_record(
                sc_id,
                ov.title,
                ov.path,
                src_id.to_string(),
                GameSourceKind::Desktop,
                folder.to_string_lossy().into_owned(),
                category.unwrap_or(GameCategory::Other),
                ov.arguments.clone(),
                ov.working_dir.clone(),
                confidence,
                ov.applied,
                aliases,
                false,
                pre_ov.category.is_some() || ov.applied,
            );
            if rec.path == file_str {
                if ov.working_dir.is_empty() {
                    rec.working_directory.clear();
                }
                if !target_path.is_empty()
                    && Path::new(&target_path).is_absolute()
                    && !Path::new(&target_path).is_file()
                {
                    rec.available = false;
                }
            }
            games.push(rec);
        }
    }
    Ok(games)
}

#[allow(clippy::too_many_arguments)]
fn build_game_record(
    id: String,
    title: String,
    raw_path: String,
    source: String,
    source_kind: GameSourceKind,
    folder: String,
    category: GameCategory,
    arguments: String,
    raw_work_dir: String,
    confidence: String,
    override_applied: bool,
    aliases: Vec<String>,
    steam_install_missing: bool,
    presentation_override: bool,
) -> GameRecord {
    let uri = is_game_uri(&raw_path);
    let path = if uri {
        raw_path
    } else {
        let exp = expand_env_vars(&raw_path);
        let p = Path::new(&exp);
        if p.is_absolute() {
            exp
        } else {
            Path::new(&folder).join(p).to_string_lossy().into_owned()
        }
    };
    let working_directory = if !raw_work_dir.trim().is_empty() {
        let exp = expand_env_vars(&raw_work_dir);
        let p = Path::new(&exp);
        if p.is_absolute() {
            exp
        } else {
            Path::new(&folder).join(p).to_string_lossy().into_owned()
        }
    } else if !uri {
        Path::new(&path)
            .parent()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_default()
    } else {
        String::new()
    };

    let mut available = uri || Path::new(&path).is_file();
    if !working_directory.is_empty() && !Path::new(&working_directory).is_dir() {
        available = false;
    }

    GameRecord {
        id,
        title,
        path,
        source,
        source_kind,
        folder,
        category,
        arguments,
        working_directory,
        confidence,
        available,
        aliases,
        override_applied,
        steam_install_missing,
        presentation_override,
        hidden: false,
        favorite: false,
        icon_path: None,
        icon_is_fallback: true,
    }
}

fn is_shortcut_noise(base_name: &str) -> bool {
    let lower = base_name.trim_start().to_ascii_lowercase();
    if let Some(rest) = lower.strip_prefix("unins") {
        let after = rest.trim_start_matches(|c: char| c.is_ascii_digit());
        if after.is_empty() || !after.chars().next().is_some_and(|c| c.is_alphanumeric()) {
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
        "manual",
        "website",
        "register",
        "config",
        "settings",
        "diagnostic",
        "crash reporter",
        "crashreporter",
    ];
    PREFIXES.iter().any(|p| {
        lower.strip_prefix(p).is_some_and(|rest| {
            rest.is_empty() || !rest.chars().next().is_some_and(|c| c.is_alphanumeric())
        })
    })
}

fn build_platform_entries(
    opts: &GameScanOptions,
    steam_libs: &[PathBuf],
    desktop_games: Option<&Path>,
) -> Vec<PlatformEntry> {
    let mut platforms = Vec::new();

    // 1. Steam
    let steam_exe = read_reg_string(HKEY_CURRENT_USER, r"Software\Valve\Steam", Some("SteamExe"))
        .map(|s| s.replace('/', "\\"))
        .filter(|s| Path::new(s).is_file())
        .or_else(|| {
            let p = Path::new(r"C:\Program Files (x86)\Steam\steam.exe");
            p.is_file().then(|| p.to_string_lossy().into_owned())
        });
    let steam_available = !steam_libs.is_empty()
        || steam_exe.is_some()
        || desktop_games.is_some_and(|d| d.join("Steam.lnk").is_file());
    platforms.push(PlatformEntry {
        id: "platform:steam".to_string(),
        title: "Steam".to_string(),
        path: "steam://open/main".to_string(),
        icon_source: steam_exe.unwrap_or_default(),
        icon_index: 0,
        icon_path: None,
        icon_is_fallback: true,
        available: steam_available,
    });

    // 2. Epic Games
    let epic_exe = find_epic_launcher_exe();
    let epic_start_menu = std::env::var_os("APPDATA")
        .map(|a| PathBuf::from(a).join(r"Microsoft\Windows\Start Menu\Programs\Epic Games Launcher.lnk"));
    let epic_available = epic_exe.is_some()
        || epic_start_menu.as_ref().is_some_and(|p| p.is_file())
        || Path::new(r"C:\ProgramData\Microsoft\Windows\Start Menu\Programs\Epic Games Launcher.lnk")
            .is_file()
        || desktop_games.is_some_and(|d| {
            d.join("Epic Games Launcher.lnk").is_file() || d.join("Epic Games.lnk").is_file()
        });
    platforms.push(PlatformEntry {
        id: "platform:epic".to_string(),
        title: "Epic Games".to_string(),
        path: "com.epicgames.launcher://".to_string(),
        icon_source: epic_exe.unwrap_or_default(),
        icon_index: 0,
        icon_path: None,
        icon_is_fallback: true,
        available: epic_available,
    });

    // 3. HoYoPlay
    let hoyo_default = opts.games_root.join(r"HoYoPlay\launcher.exe");
    let hoyo_lnk = desktop_games.map(|d| d.join("HoYoPlay.lnk"));
    let (hoyo_path, hoyo_avail) = if hoyo_default.is_file() {
        (hoyo_default.to_string_lossy().into_owned(), true)
    } else if let Some(lnk) = hoyo_lnk.filter(|p| p.is_file()) {
        (lnk.to_string_lossy().into_owned(), true)
    } else {
        (String::new(), false)
    };
    platforms.push(PlatformEntry {
        id: "platform:hoyoplay".to_string(),
        title: "HoYoPlay".to_string(),
        path: hoyo_path.clone(),
        icon_source: hoyo_path,
        icon_index: 0,
        icon_path: None,
        icon_is_fallback: true,
        available: hoyo_avail,
    });

    // 4. XXMI Launcher
    let xxmi_lnk = desktop_games.map(|d| d.join("XXMI Launcher.lnk"));
    let (xxmi_path, xxmi_avail) = if let Some(ref p) = opts.xxmi_launcher
        && p.is_file()
    {
        (p.to_string_lossy().into_owned(), true)
    } else if let Some(lnk) = xxmi_lnk.filter(|p| p.is_file()) {
        (lnk.to_string_lossy().into_owned(), true)
    } else {
        (String::new(), false)
    };
    platforms.push(PlatformEntry {
        id: "platform:xxmi".to_string(),
        title: "XXMI Launcher".to_string(),
        path: xxmi_path.clone(),
        icon_source: xxmi_path,
        icon_index: 0,
        icon_path: None,
        icon_is_fallback: true,
        available: xxmi_avail,
    });

    // 5. Discord (fixes legacy missing-Discord icon extraction bug in Game Hub!)
    let discord_exe = find_newest_discord_exe();
    platforms.push(PlatformEntry {
        id: "platform:discord".to_string(),
        title: "Discord".to_string(),
        path: discord_exe.clone().unwrap_or_default(),
        icon_source: discord_exe.clone().unwrap_or_default(),
        icon_index: 0,
        icon_path: None,
        icon_is_fallback: true,
        available: discord_exe.is_some(),
    });

    // 6. Open Games Folder
    let shell32 = std::env::var_os("WINDIR")
        .map(|w| PathBuf::from(w).join(r"System32\shell32.dll"))
        .unwrap_or_else(|| PathBuf::from(r"C:\Windows\System32\shell32.dll"));
    platforms.push(PlatformEntry {
        id: "platform:games_folder".to_string(),
        title: "Open Games Folder".to_string(),
        path: opts.games_root.to_string_lossy().into_owned(),
        icon_source: shell32.to_string_lossy().into_owned(),
        icon_index: 3,
        icon_path: None,
        icon_is_fallback: true,
        available: opts.games_root.is_dir(),
    });

    platforms
}

fn find_epic_launcher_exe() -> Option<String> {
    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Some(local) = std::env::var_os("LOCALAPPDATA") {
        candidates.push(PathBuf::from(local).join(r"Epic Games\Launcher\EpicGamesLauncher.exe"));
    }
    for (root, subkey) in [
        (
            HKEY_CURRENT_USER,
            r"Software\Classes\com.epicgames.launcher\shell\open\command",
        ),
        (
            HKEY_CLASSES_ROOT,
            r"com.epicgames.launcher\shell\open\command",
        ),
    ] {
        if let Some(cmd) = read_reg_string(root, subkey, None)
            && let Some(exe) = extract_exe_from_command(&cmd)
        {
            candidates.push(PathBuf::from(exe));
        }
    }
    candidates.push(PathBuf::from(
        r"C:\Program Files (x86)\Epic Games\Launcher\Portal\Binaries\Win64\EpicGamesLauncher.exe",
    ));
    candidates.push(PathBuf::from(
        r"C:\Program Files\Epic Games\Launcher\Portal\Binaries\Win64\EpicGamesLauncher.exe",
    ));
    candidates
        .into_iter()
        .find(|p| p.is_file())
        .map(|p| p.to_string_lossy().into_owned())
}

fn extract_exe_from_command(cmd: &str) -> Option<String> {
    let trimmed = cmd.trim();
    if let Some(rest) = trimmed.strip_prefix('"') {
        let exe = rest.split_once('"')?.0;
        return exe.to_ascii_lowercase().ends_with(".exe").then(|| exe.to_string());
    }
    let first = trimmed.split_whitespace().next()?;
    first
        .to_ascii_lowercase()
        .ends_with(".exe")
        .then(|| first.to_string())
}

fn find_newest_discord_exe() -> Option<String> {
    let local = std::env::var_os("LOCALAPPDATA")?;
    let discord_root = PathBuf::from(local).join("Discord");
    let rd = fs::read_dir(&discord_root).ok()?;
    let mut best: Option<(SystemTime, PathBuf)> = None;
    for entry in rd.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if !name.to_ascii_lowercase().starts_with("app-") {
            continue;
        }
        let exe = entry.path().join("Discord.exe");
        if !exe.is_file() {
            continue;
        }
        let mtime = fs::metadata(&exe)
            .and_then(|m| m.modified())
            .unwrap_or(UNIX_EPOCH);
        if best.as_ref().is_none_or(|(bt, _)| mtime > *bt) {
            best = Some((mtime, exe));
        }
    }
    best.map(|(_, p)| p.to_string_lossy().into_owned())
}

fn read_steam_uninstall_display_icon(app_id: &str) -> Option<(String, i32)> {
    for root in [
        r"SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall",
        r"SOFTWARE\WOW6432Node\Microsoft\Windows\CurrentVersion\Uninstall",
    ] {
        let subkey = format!(r"{root}\Steam App {app_id}");
        if let Some(raw) = read_reg_string(HKEY_LOCAL_MACHINE, &subkey, Some("DisplayIcon")) {
            let (src, idx) = parse_icon_location(&raw);
            if !src.is_empty() && Path::new(&src).is_file() {
                return Some((src, idx));
            }
        }
    }
    None
}

/// 100% local icon priority resolution matching `GameIcons.ps1`:
/// `.lnk`/`.url` -> Steam Uninstall `DisplayIcon` -> direct target -> platform fallback ->
/// aliases -> `<Folder>\icon.ico` -> largest non-excluded exe.
fn resolve_and_cache_game_icon(
    game: &GameRecord,
    discovered_icon_exes: &BTreeMap<String, PathBuf>,
    icon_cache_dir: &Path,
    fallback: Option<&Path>,
) -> (Option<PathBuf>, bool) {
    let mut shortcut_path: Option<PathBuf> = None;
    let mut source = String::new();
    let mut index = 0i32;

    let target_p = Path::new(&game.path);
    let target_ext = target_p
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase())
        .unwrap_or_default();

    if target_ext == "lnk" && target_p.is_file() {
        shortcut_path = Some(target_p.to_path_buf());
        if let Ok(info) = read_lnk_shortcut(target_p) {
            if !info.icon_location.is_empty() {
                source = info.icon_location;
                index = info.icon_index;
            } else if !info.target_path.is_empty() {
                source = info.target_path;
                index = info.icon_index;
            } else if !info.target_parsing_path.is_empty() {
                source = if info
                    .target_parsing_path
                    .get(..17)
                    .is_some_and(|p| p.eq_ignore_ascii_case("shell:AppsFolder\\"))
                {
                    info.target_parsing_path
                } else {
                    format!("shell:AppsFolder\\{}", info.target_parsing_path)
                };
            }
        }
    } else if target_ext == "url" && target_p.is_file() {
        shortcut_path = Some(target_p.to_path_buf());
        let text = fs::read_to_string(target_p).unwrap_or_default();
        let parsed = parse_url_shortcut_ini(&text);
        source = parsed.icon_file;
        index = parsed.icon_index;
        if source.is_empty()
            && let Some(app_id) = parsed
                .url
                .to_ascii_lowercase()
                .strip_prefix("steam://rungameid/")
                .filter(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()))
            && let Some((src, idx)) = read_steam_uninstall_display_icon(app_id)
        {
            source = src;
            index = idx;
        }
    } else if let Some(app_id) = game
        .path
        .to_ascii_lowercase()
        .strip_prefix("steam://rungameid/")
        .filter(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()))
        && let Some((src, idx)) = read_steam_uninstall_display_icon(app_id)
    {
        source = src;
        index = idx;
    } else if !game.path.is_empty() && target_p.is_file() {
        source = game.path.clone();
    }

    // Ignore launch scripts (`.bat`/`.cmd`) as artwork sources.
    let src_ext = Path::new(&source)
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase())
        .unwrap_or_default();
    if matches!(src_ext.as_str(), "bat" | "cmd") {
        source.clear();
    }

    // Fallback: aliases (`.url` / `.lnk` icon sources).
    let source_usable = !source.is_empty()
        && (Path::new(&source).is_file()
            || source
                .get(..17)
                .is_some_and(|p| p.eq_ignore_ascii_case("shell:AppsFolder\\")));
    if !source_usable {
        for alias in &game.aliases {
            let ap = Path::new(alias);
            if !ap.is_file() {
                continue;
            }
            let aext = ap
                .extension()
                .and_then(|e| e.to_str())
                .map(|e| e.to_ascii_lowercase())
                .unwrap_or_default();
            if aext == "url" {
                let text = fs::read_to_string(ap).unwrap_or_default();
                let parsed = parse_url_shortcut_ini(&text);
                if !parsed.icon_file.is_empty() && Path::new(&parsed.icon_file).is_file() {
                    source = parsed.icon_file;
                    index = parsed.icon_index;
                    break;
                }
            } else if aext == "lnk"
                && let Ok(info) = read_lnk_shortcut(ap)
            {
                let cand = if !info.icon_location.is_empty() {
                    info.icon_location
                } else {
                    info.target_path
                };
                if !cand.is_empty() && Path::new(&cand).is_file() {
                    source = cand;
                    index = info.icon_index;
                    break;
                }
            }
        }
    }

    // Fallback: `<GameFolder>\icon.ico`.
    if (source.is_empty() || !Path::new(&source).is_file())
        && !game.folder.is_empty()
        && !source
            .get(..17)
            .is_some_and(|p| p.eq_ignore_ascii_case("shell:AppsFolder\\"))
    {
        let local_ico = Path::new(&game.folder).join("icon.ico");
        if local_ico.is_file() {
            source = local_ico.to_string_lossy().into_owned();
            index = 0;
        }
    }

    // Fallback: largest non-excluded exe inside `<GameFolder>`.
    if (source.is_empty() || !Path::new(&source).is_file())
        && !game.folder.is_empty()
        && !source
            .get(..17)
            .is_some_and(|p| p.eq_ignore_ascii_case("shell:AppsFolder\\"))
    {
        let key = game.folder.to_ascii_lowercase();
        if let Some(exe) = discovered_icon_exes.get(&key)
            && exe.is_file()
        {
            source = exe.to_string_lossy().into_owned();
            index = 0;
        } else {
            let folder_p = Path::new(&game.folder);
            if folder_p.is_dir() {
                let scan = scan_install_files_bfs(folder_p, BFS_MAX_DEPTH);
                if let Some(exe) = scan.best_icon_exe {
                    source = exe.to_string_lossy().into_owned();
                    index = 0;
                }
            }
        }
    }

    cache_extracted_icon(shortcut_path.as_deref(), &source, index, icon_cache_dir, fallback)
}

fn resolve_and_cache_platform_icon(
    plat: &PlatformEntry,
    icon_cache_dir: &Path,
    fallback: Option<&Path>,
) -> (Option<PathBuf>, bool) {
    let sc = Path::new(&plat.icon_source);
    let is_lnk = sc
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("lnk"));
    if is_lnk && sc.is_file() {
        if let Ok(info) = read_lnk_shortcut(sc) {
            let (src, idx) = if !info.icon_location.is_empty() {
                (info.icon_location, info.icon_index)
            } else if !info.target_path.is_empty() {
                (info.target_path, info.icon_index)
            } else {
                (plat.icon_source.clone(), plat.icon_index)
            };
            return cache_extracted_icon(Some(sc), &src, idx, icon_cache_dir, fallback);
        }
        return cache_extracted_icon(Some(sc), &plat.icon_source, plat.icon_index, icon_cache_dir, fallback);
    }
    cache_extracted_icon(None, &plat.icon_source, plat.icon_index, icon_cache_dir, fallback)
}

fn cache_extracted_icon(
    shortcut_path: Option<&Path>,
    source: &str,
    index: i32,
    icon_cache_dir: &Path,
    fallback: Option<&Path>,
) -> (Option<PathBuf>, bool) {
    let is_apps_folder = source
        .get(..17)
        .is_some_and(|p| p.eq_ignore_ascii_case("shell:AppsFolder\\"));
    let can_extract = is_apps_folder
        || (!source.is_empty() && Path::new(source).is_file())
        || shortcut_path.is_some_and(|p| p.is_file());
    if !can_extract {
        return (fallback.map(Path::to_path_buf), true);
    }

    let stamp = if !source.is_empty() && Path::new(source).is_file() {
        file_mtime_dotnet_ticks(Path::new(source))
    } else if let Some(sc) = shortcut_path {
        file_mtime_dotnet_ticks(sc)
    } else {
        0
    };
    let sc_str = shortcut_path
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_default();
    let hash = game_icon_cache_hash(&sc_str, source, index, stamp);
    let candidate = icon_cache_dir.join(format!("{hash}.png"));
    if candidate.is_file() {
        return (Some(candidate), false);
    }
    match extract_icon_png_atomic(shortcut_path, source, index, &candidate) {
        Ok(true) if candidate.is_file() => (Some(candidate), false),
        _ => (fallback.map(Path::to_path_buf), true),
    }
}

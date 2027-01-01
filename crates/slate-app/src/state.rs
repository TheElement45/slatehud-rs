//! Shared UI-thread runtime state and background worker orchestration for all 9 cards.

use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use crossbeam_channel::Sender;
use gpui::{AnyWindowHandle, App, AsyncApp, Entity, EntityId, WindowHandle};
use slate_core::{
    APP_CATALOG_VERSION, APP_MAX_FAVORITES, AppCatalog, AppCategory, AppEntry, AppPrefEntry,
    AudioEndpointState, BatterySnapshot, CardId, CardVisibility, CardVisibilityMask, Config,
    CpuSnapshot, DiskIoSnapshot, FullscreenState, GAME_CATALOG_VERSION, GAME_MAX_RECENT,
    GameCatalog, GameCategory, GameFavoriteEntry, GamePrefEntry, GameRecord, GpuSnapshot,
    HOTKEY_ACTION_COUNT, HistoryRing, HotkeyAction, HotkeyRegState, HotkeySpec, LayoutInput,
    LayoutPlacement, LayoutPlan, MEDIA_COMPACT_IDLE_H, ManualAppEntry, ManualGameEntry,
    MediaCommand, MediaSnapshot, MonitorInfo, NetworkSnapshot, NotesStore, PagefileSnapshot,
    PixelRect, PlatformEntry, PlaybackState, RamSnapshot, ThemeId, UsageResetKind, UsageScope,
    UsageSnapshot, VisualizerMode, VisualizerStyle, apply_custom_app_order,
    apply_custom_game_order, categorize_game_by_title, clamp_favorite_limit,
    classify_monitor_roles, default_hotkey_states, enforce_app_favorite_cap,
    format_apps_preferences, format_game_favorites, format_game_override_rule,
    format_game_preferences, is_target_monitor_fullscreen_covered, load_manual_apps,
    load_manual_games, lookup_game_launch_args, monitor_dpi_scale, ordered_app_favorites,
    parse_hotkey, parse_order_file, push_recent_game, remove_manual_app as remove_manual_entry,
    remove_manual_game as remove_manual_game_entry, reorder_app_favorites, reorder_game_favorites,
    reorder_games_within_visible_subset, reorder_order_list, resolve_monitor_layout,
    save_manual_apps, save_manual_games, select_target_monitor, serialize_app_catalog_json,
    serialize_game_args_json, serialize_game_catalog_json, serialize_order_file,
    set_game_launch_args, should_relocate_for_fullscreen, upsert_manual_app, upsert_manual_game,
    write_bytes_atomic,
};
use slate_win32::{
    AppScanOptions, AppScanReport, AudioController, DesktopWidgetPin, DisplayProbe,
    GameScanOptions, GameScanReport, MediaEngine, PingWorker, SystemTray, VisualizerEngine,
    VisualizerSnapshot, WindowIconGuard, apply_desktop_tidy, apply_dns_command,
    default_desktop_dir, install_start_menu_shortcut, is_start_menu_shortcut_installed,
    launch_app_or_uri, pick_app_target, pick_config_export_json, pick_config_import_json,
    pick_game_target_exe, pick_manual_game_target, read_legacy_scan_settings,
    remove_start_menu_shortcut, repin_all_widgets, scan_apps, scan_games,
};

use crate::menu::{ContextMenuController, MenuItem, suite_menu_prefix};
use crate::quick_note::{QuickNoteView, notify_quick_note};
use crate::settings::{
    SettingsController, notify_settings, open_settings_window, refresh_all_settings_inputs,
};
use crate::theme::ThemeColors;
use crate::updater::UpdaterState;
use crate::widgets::{
    AppsCardView, BatteryCardView, DisksCardView, GamesCardView, NetworkCardView, NotesCardView,
    NowPlayingCardView, SystemCardView, VisualizerCardView,
};

/// Commands sent from the `gpui` UI thread to the 1 Hz background telemetry worker.
pub enum WorkerCommand {
    UpdateConfig(Box<Config>),
    RefreshWan,
    ResetUsage(UsageScope, UsageResetKind),
    FlushAndOpenCsv(PathBuf),
    CyclePowerMode,
    Shutdown,
}

/// Identifies whether an off-thread config backup dialog is exporting or importing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConfigDialogKind {
    Export,
    Import,
}

/// Completed outcome of an off-thread JSON config export or import dialog and file I/O.
pub enum ConfigDialogOutcome {
    Cancelled,
    Exported(PathBuf),
    Imported { path: PathBuf, config: Box<Config> },
}

/// Result delivered through `slate-event-bridge` when a native JSON file dialog and its
/// associated disk I/O finish on a background thread.
pub struct ConfigDialogResult {
    pub kind: ConfigDialogKind,
    pub outcome: Result<ConfigDialogOutcome, String>,
}

/// Result delivered when a Game Hub native file picker finishes on a background STA thread.
pub enum GamePickResult {
    Manual(Result<Option<PathBuf>, String>),
    OverrideTarget {
        game: Box<GameRecord>,
        result: Result<Option<PathBuf>, String>,
    },
}

/// Result delivered when background Start Menu `.lnk` creation/removal completes.
pub struct ShortcutTaskResult {
    pub installed: bool,
    pub message: String,
    pub is_error: bool,
}

const CONFIG_SAVE_DEBOUNCE: Duration = Duration::from_millis(250);

/// Serialized, latest-wins off-thread atomic file saver for tile ordering, favorites,
/// preferences, and catalog snapshots. Never blocks the GPUI UI thread, coalesces rapid
/// consecutive drops per path, and flushes deterministically on `cx.on_app_quit`.
#[derive(Clone, Default)]
pub struct AsyncFileSaver {
    pending: Arc<Mutex<BTreeMap<PathBuf, Option<Vec<u8>>>>>,
    io_lock: Arc<Mutex<()>>,
}

impl AsyncFileSaver {
    fn drain_pending(
        pending: &Mutex<BTreeMap<PathBuf, Option<Vec<u8>>>>,
        io_lock: &Mutex<()>,
    ) {
        let _io_guard = io_lock.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            let batch = {
                let mut map = pending.lock().unwrap_or_else(|e| e.into_inner());
                if map.is_empty() {
                    break;
                }
                std::mem::take(&mut *map)
            };
            for (path, payload) in batch {
                match payload {
                    Some(bytes) => {
                        if let Err(err) = write_bytes_atomic(&path, &bytes) {
                            eprintln!("[persist] failed to write {}: {err:#}", path.display());
                        }
                    }
                    None => {
                        if path.is_file()
                            && let Err(err) = fs::remove_file(&path)
                        {
                            eprintln!("[persist] failed to remove {}: {err:#}", path.display());
                        }
                    }
                }
            }
        }
    }

    pub fn enqueue_batch_only(&self, items: Vec<(PathBuf, Option<Vec<u8>>)>) {
        if items.is_empty() {
            return;
        }
        let mut map = self.pending.lock().unwrap_or_else(|e| e.into_inner());
        for (path, payload) in items {
            map.insert(path, payload);
        }
    }

    pub fn enqueue_and_spawn(&self, items: Vec<(PathBuf, Option<Vec<u8>>)>, cx: &App) {
        if items.is_empty() {
            return;
        }
        self.enqueue_batch_only(items);
        let pending = Arc::clone(&self.pending);
        let io_lock = Arc::clone(&self.io_lock);
        cx.background_executor()
            .spawn(async move {
                Self::drain_pending(&pending, &io_lock);
            })
            .detach();
    }

    pub fn write_sync_batch(&self, items: Vec<(PathBuf, Option<Vec<u8>>)>) {
        self.enqueue_batch_only(items);
        self.flush_sync();
    }

    pub fn flush_sync(&self) {
        Self::drain_pending(&self.pending, &self.io_lock);
    }
}

/// Reads a line-based custom tile order file (`apps-order.txt` / `games-order.txt`),
/// gracefully returning an empty list if missing or unreadable.
pub fn load_order_file(path: &Path) -> Vec<String> {
    fs::read_to_string(path)
        .map(|text| parse_order_file(&text))
        .unwrap_or_default()
}

pub(crate) fn sort_apps_default_order(apps: &mut [AppEntry]) {
    apps.sort_by_cached_key(|a| {
        (
            a.label.to_ascii_lowercase(),
            a.name.to_ascii_lowercase(),
            a.key.clone(),
        )
    });
    for (idx, entry) in apps.iter_mut().enumerate() {
        entry.catalog_index = idx;
    }
}

pub(crate) fn apply_apps_scan_entries(
    catalog: &mut AppCatalog,
    custom_order: &[String],
    shortcut_folder: PathBuf,
    apps: Vec<AppEntry>,
    warning_count: usize,
) {
    catalog.version = APP_CATALOG_VERSION;
    catalog.shortcut_folder = shortcut_folder;
    catalog.apps = apps;
    catalog.warnings = warning_count;
    if !custom_order.is_empty() {
        apply_custom_app_order(&mut catalog.apps, custom_order);
    }
}

pub(crate) fn apply_games_scan_entries(
    catalog: &mut GameCatalog,
    custom_order: &[String],
    games: Vec<GameRecord>,
    platforms: Vec<PlatformEntry>,
    favorites: Vec<String>,
    recents: Vec<String>,
    warnings: Vec<String>,
) {
    catalog.version = GAME_CATALOG_VERSION;
    catalog.games = games;
    catalog.platforms = platforms;
    catalog.favorites = favorites;
    catalog.recents = recents;
    catalog.warnings = warnings;
    if !custom_order.is_empty() {
        apply_custom_game_order(&mut catalog.games, custom_order);
    }
}

pub(crate) fn apply_app_tile_reorder(
    catalog: &mut AppCatalog,
    custom_order: &mut Vec<String>,
    is_pinned: bool,
    visible_keys: &[String],
    from_key: &str,
    to_key: &str,
) -> bool {
    if is_pinned {
        reorder_app_favorites(&mut catalog.apps, from_key, to_key)
    } else {
        let next = reorder_order_list(visible_keys, custom_order, from_key, to_key, false);
        if next == *custom_order {
            return false;
        }
        *custom_order = next;
        apply_custom_app_order(&mut catalog.apps, custom_order);
        true
    }
}

fn seed_game_global_order(catalog: &GameCatalog, custom_order: &[String]) -> Vec<String> {
    let mut base = Vec::with_capacity(custom_order.len() + catalog.games.len());
    let mut seen: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
    for raw in custom_order {
        let trimmed = raw.trim();
        if !trimmed.is_empty() && seen.insert(trimmed.to_ascii_lowercase()) {
            base.push(trimmed.to_string());
        }
    }
    for game in &catalog.games {
        if !game.hidden && game.category != GameCategory::Hide {
            let trimmed = game.id.trim();
            if !trimmed.is_empty() && seen.insert(trimmed.to_ascii_lowercase()) {
                base.push(trimmed.to_string());
            }
        }
    }
    base
}

pub(crate) fn apply_game_tile_reorder_to_index(
    catalog: &mut GameCatalog,
    custom_order: &mut Vec<String>,
    visible_ids: &[String],
    from_id: &str,
    target_visible_index: usize,
) -> bool {
    let base_order = seed_game_global_order(catalog, custom_order);
    let next = reorder_games_within_visible_subset(
        &base_order,
        visible_ids,
        from_id,
        target_visible_index,
    );
    if next == base_order || next == *custom_order {
        return false;
    }
    *custom_order = next;
    apply_custom_game_order(&mut catalog.games, custom_order);
    true
}

pub(crate) fn apply_game_tile_reorder(
    catalog: &mut GameCatalog,
    custom_order: &mut Vec<String>,
    is_pinned: bool,
    visible_ids: &[String],
    from_id: &str,
    to_id: &str,
) -> bool {
    if is_pinned {
        reorder_game_favorites(&mut catalog.favorites, from_id, to_id)
    } else {
        let Some(target_idx) = visible_ids
            .iter()
            .position(|id| id.trim().eq_ignore_ascii_case(to_id.trim()))
        else {
            return false;
        };
        apply_game_tile_reorder_to_index(catalog, custom_order, visible_ids, from_id, target_idx)
    }
}

pub(crate) fn clear_apps_custom_order(
    catalog: &mut AppCatalog,
    custom_order: &mut Vec<String>,
) -> bool {
    if custom_order.is_empty() {
        return false;
    }
    custom_order.clear();
    sort_apps_default_order(&mut catalog.apps);
    true
}

pub(crate) fn clear_games_custom_order(
    catalog: &mut GameCatalog,
    custom_order: &mut Vec<String>,
) -> bool {
    if custom_order.is_empty() {
        return false;
    }
    custom_order.clear();
    apply_custom_game_order(&mut catalog.games, &[]);
    true
}

struct DialogOpenGuard<F: FnOnce()> {
    flag: Arc<AtomicBool>,
    on_abort: Option<F>,
}

impl<F: FnOnce()> DialogOpenGuard<F> {
    fn new(flag: Arc<AtomicBool>, on_abort: F) -> Self {
        Self {
            flag,
            on_abort: Some(on_abort),
        }
    }

    fn disarm(&mut self) {
        self.on_abort = None;
    }
}

impl<F: FnOnce()> Drop for DialogOpenGuard<F> {
    fn drop(&mut self) {
        self.flag.store(false, Ordering::Release);
        if let Some(on_abort) = self.on_abort.take() {
            on_abort();
        }
    }
}

struct AppsScanGuard {
    tx: Option<Sender<AppScanReport>>,
    shortcut_folder: PathBuf,
    icon_cache_dir: PathBuf,
}

impl Drop for AppsScanGuard {
    fn drop(&mut self) {
        if let Some(tx) = self.tx.take() {
            let _ = tx.send(AppScanReport {
                apps: Vec::new(),
                shortcut_folder: std::mem::take(&mut self.shortcut_folder),
                favorite_keys: Vec::new(),
                counts_by_category: BTreeMap::new(),
                imported_count: 0,
                rolled_back: false,
                icon_hits: 0,
                icon_fallbacks: 0,
                icon_cache_dir: std::mem::take(&mut self.icon_cache_dir),
                warnings: vec!["Apps scan worker terminated unexpectedly".to_string()],
                elapsed_ms: 0,
            });
        }
    }
}

struct GamesScanGuard {
    tx: Option<Sender<GameScanReport>>,
    icon_cache_dir: PathBuf,
}

impl Drop for GamesScanGuard {
    fn drop(&mut self) {
        if let Some(tx) = self.tx.take() {
            let _ = tx.send(GameScanReport {
                games: Vec::new(),
                platforms: Vec::new(),
                favorites: Vec::new(),
                recents: Vec::new(),
                counts_by_source: BTreeMap::new(),
                counts_by_category: BTreeMap::new(),
                overrides_applied: 0,
                icon_hits: 0,
                icon_fallbacks: 0,
                icon_cache_dir: std::mem::take(&mut self.icon_cache_dir),
                warnings: vec!["Games scan worker terminated unexpectedly".to_string()],
                elapsed_ms: 0,
            });
        }
    }
}

/// Snapshot emitted at the configured cadence by the background telemetry worker.
#[derive(Clone)]
pub struct TelemetryTick {
    pub cpu: CpuSnapshot,
    pub gpu: Option<GpuSnapshot>,
    pub ram: RamSnapshot,
    pub pagefile: Option<PagefileSnapshot>,
    pub disks: DiskIoSnapshot,
    pub network: NetworkSnapshot,
    pub battery: BatterySnapshot,
    pub usage: UsageSnapshot,
    pub wan_v4_updated: Option<String>,
    pub wan_v6_updated: Option<String>,
}

/// DNS preset entries matching legacy `Network.lua`.
pub struct DnsPreset {
    pub name: &'static str,
    pub mode: &'static str,
    pub primary: Option<&'static str>,
    pub secondary: Option<&'static str>,
}

pub const DNS_PRESETS: &[DnsPreset] = &[
    DnsPreset {
        name: "Automatic (DHCP)",
        mode: "dhcp",
        primary: None,
        secondary: None,
    },
    DnsPreset {
        name: "Cloudflare",
        mode: "static",
        primary: Some("1.1.1.1"),
        secondary: Some("1.0.0.1"),
    },
    DnsPreset {
        name: "Google",
        mode: "static",
        primary: Some("8.8.8.8"),
        secondary: Some("8.8.4.4"),
    },
    DnsPreset {
        name: "Quad9",
        mode: "static",
        primary: Some("9.9.9.9"),
        secondary: Some("149.112.112.112"),
    },
    DnsPreset {
        name: "AdGuard",
        mode: "static",
        primary: Some("94.140.14.14"),
        secondary: Some("94.140.15.15"),
    },
    DnsPreset {
        name: "OpenDNS",
        mode: "static",
        primary: Some("208.67.222.222"),
        secondary: Some("208.67.220.220"),
    },
    DnsPreset {
        name: "Control D",
        mode: "static",
        primary: Some("76.76.2.0"),
        secondary: Some("76.76.10.0"),
    },
];

pub fn legacy_rainmeter_skin_dir() -> Option<PathBuf> {
    let profile = std::env::var_os("USERPROFILE")?;
    let p = PathBuf::from(profile).join(r"Documents\Rainmeter\Skins\SlateHUD");
    p.is_dir().then_some(p)
}

/// Copies a legacy Rainmeter data file read-only into `dest` once if `dest` does not exist yet.
pub fn seed_file_from_legacy_once(legacy_path: &Path, dest: &Path) {
    if dest.is_file() || !legacy_path.is_file() {
        return;
    }
    if let Ok(bytes) = fs::read(legacy_path) {
        let _ = write_bytes_atomic(dest, &bytes);
    }
}

/// Returns a stable identifier for `monitor`: its non-empty `device_path` (preferred across
/// reboots / GPU re-enumeration), falling back to GDI `device_name` (`\\.\DISPLAYx`).
pub(crate) fn monitor_stable_id(monitor: &MonitorInfo) -> &str {
    let path = monitor.device_path.trim();
    if !path.is_empty() {
        path
    } else {
        monitor.device_name.as_str()
    }
}

/// Resolves the HUD's currently active target monitor using the exact same role/fullscreen/
/// placement rules as `resolve_monitor_layout`.
pub(crate) fn resolve_active_monitor<'a>(
    monitors: &'a [MonitorInfo],
    cfg: &Config,
    fullscreen: &FullscreenState,
) -> Option<&'a MonitorInfo> {
    let (external, _laptop, _primary) =
        classify_monitor_roles(monitors, &cfg.layout_external_id, &cfg.layout_laptop_id);
    let relocate =
        should_relocate_for_fullscreen(fullscreen, external, cfg.layout_move_on_maximized);
    select_target_monitor(
        monitors,
        cfg.layout_placement,
        relocate,
        &cfg.layout_external_id,
        &cfg.layout_laptop_id,
        &cfg.layout_target_id,
    )
}

/// Computes the effective shared visibility bitmask: zeroes all card & accent bits
/// when the master `hud_hidden` toggle is active so telemetry, media, and visualizer park at 0%.
pub(crate) fn effective_visibility_mask(cfg: &Config, hud_hidden: bool) -> CardVisibilityMask {
    if hud_hidden {
        CardVisibilityMask::from_bits(0)
    } else {
        CardVisibilityMask::from_config(cfg)
    }
}

/// Parses all configured global hotkey bindings into the payload expected by `SystemTray::set_hotkeys`.
pub fn build_hotkey_bindings(
    cfg: &Config,
) -> Vec<(HotkeyAction, Result<Option<HotkeySpec>, String>)> {
    HotkeyAction::ALL
        .iter()
        .map(|&action| (action, parse_hotkey(cfg.hotkey_binding(action))))
        .collect()
}

/// Builds the dynamic system-tray `Profiles` submenu entries `(name, is_active)`.
pub fn build_tray_profiles(cfg: &Config) -> Vec<(String, bool)> {
    let active = cfg.active_profile.trim();
    cfg.profiles
        .iter()
        .map(|p| {
            let is_active = !active.is_empty() && p.name.eq_ignore_ascii_case(active);
            (p.name.clone(), is_active)
        })
        .collect()
}

fn profile_bundled_fields_changed(before: &Config, after: &Config) -> bool {
    before.show_system != after.show_system
        || before.show_disks != after.show_disks
        || before.show_network != after.show_network
        || before.show_battery != after.show_battery
        || before.show_now_playing != after.show_now_playing
        || before.show_visualizer != after.show_visualizer
        || before.show_apps != after.show_apps
        || before.show_games != after.show_games
        || before.show_notes != after.show_notes
        || before.visualizer_auto_hide != after.visualizer_auto_hide
        || before.theme != after.theme
        || before.custom_accent_hex != after.custom_accent_hex
        || before.card_corner_radius != after.card_corner_radius
        || before.opacity_preset != after.opacity_preset
        || before.card_opacity_override != after.card_opacity_override
        || before.layout_placement != after.layout_placement
        || before.layout_target_id != after.layout_target_id
        || before.layout_external_id != after.layout_external_id
        || before.layout_laptop_id != after.layout_laptop_id
}

/// Outcome of reconciling a newly computed layout snapshot against the previous applied state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct LayoutTransitionOutcome {
    pub geometry_changed: bool,
    pub uncovered: bool,
    pub state_updated: bool,
}

/// Computes the next `AppliedLayoutSnapshot` for the supplied monitor/config/runtime inputs,
/// returning `None` when `monitors` is empty (headless / RDP disconnect / GPU driver TDR).
pub(crate) fn compute_layout_snapshot_for(
    monitors: &[MonitorInfo],
    cfg: &Config,
    fullscreen: &FullscreenState,
    has_battery: bool,
    media_is_idle: bool,
    vis_captures_loopback: bool,
    vis_caps_active: bool,
) -> Option<AppliedLayoutSnapshot> {
    let compact_idle = cfg.media_compact_idle && media_is_idle;
    let probe_input = LayoutInput {
        preferred_scale: cfg.ui_scale,
        force_wrap: cfg.layout_wrap,
        net_history: cfg.net_history,
        sys_history: cfg.sys_history,
        net_ping_enabled: cfg.net_ping_enabled,
        disk_count: cfg.disk_drives.len(),
        stat_card_style: cfg.stat_card_style,
        media_height_override: compact_idle.then_some(MEDIA_COMPACT_IDLE_H),
        card_visibility: CardVisibility::from_config(
            cfg,
            has_battery,
            cfg.show_visualizer
                && (!cfg.visualizer_auto_hide || vis_captures_loopback || vis_caps_active),
        ),
        ..Default::default()
    };

    let (target, _, fs_vis_hidden) = resolve_monitor_layout(
        monitors,
        cfg.layout_placement,
        fullscreen,
        cfg.layout_move_on_maximized,
        &cfg.layout_external_id,
        &cfg.layout_laptop_id,
        &cfg.layout_target_id,
        probe_input.clone(),
    )?;

    let vis_effective = if !cfg.show_visualizer || fs_vis_hidden {
        false
    } else if cfg.visualizer_auto_hide {
        vis_captures_loopback || vis_caps_active
    } else {
        true
    };
    let final_vis = CardVisibility::from_config(cfg, has_battery, vis_effective);
    let mut final_input = probe_input;
    final_input.card_visibility = final_vis;

    let (_, plan, _) = resolve_monitor_layout(
        monitors,
        cfg.layout_placement,
        fullscreen,
        cfg.layout_move_on_maximized,
        &cfg.layout_external_id,
        &cfg.layout_laptop_id,
        &cfg.layout_target_id,
        final_input,
    )?;

    let dpi_scale = monitor_dpi_scale(target);
    let hud_covered = is_target_monitor_fullscreen_covered(fullscreen, &target.device_name);

    Some(AppliedLayoutSnapshot {
        target_device: target.device_name.clone(),
        work_area: target.work_area,
        dpi_scale,
        plan,
        visibility: final_vis,
        visualizer_hidden: fs_vis_hidden,
        hud_covered,
    })
}

/// Applies a layout snapshot transition (including master `hud_hidden` and 0-monitor headless hide),
/// invoking `apply_pin(card_id, bounds_if_visible, visible)` only for cards whose bounds or
/// visibility actually changed.
#[allow(clippy::too_many_arguments)]
pub(crate) fn apply_layout_snapshot_transition(
    applied_layout: &mut Option<AppliedLayoutSnapshot>,
    headless_hidden: &mut bool,
    hud_hidden: bool,
    visualizer_hidden: &mut bool,
    hud_covered_by_fullscreen: &mut bool,
    vis_caps_active: &mut bool,
    layout_plan: &mut LayoutPlan,
    next: Option<AppliedLayoutSnapshot>,
    show_visualizer: bool,
    force: bool,
    mut apply_pin: impl FnMut(CardId, Option<PixelRect>, bool),
) -> LayoutTransitionOutcome {
    if hud_hidden {
        let next_headless = next.is_none();
        let was_active = applied_layout.is_some() || !*visualizer_hidden;
        *headless_hidden = next_headless;
        if !force && !was_active {
            return LayoutTransitionOutcome {
                geometry_changed: false,
                uncovered: false,
                state_updated: false,
            };
        }
        for card_id in CardId::ALL {
            apply_pin(card_id, None, false);
        }
        *applied_layout = None;
        *visualizer_hidden = true;
        *vis_caps_active = false;
        *hud_covered_by_fullscreen = false;
        return LayoutTransitionOutcome {
            geometry_changed: was_active || force,
            uncovered: false,
            state_updated: true,
        };
    }

    let Some(next) = next else {
        let was_active = !*headless_hidden || applied_layout.is_some();
        if !force && !was_active {
            return LayoutTransitionOutcome {
                geometry_changed: false,
                uncovered: false,
                state_updated: false,
            };
        }
        for card_id in CardId::ALL {
            apply_pin(card_id, None, false);
        }
        *applied_layout = None;
        *headless_hidden = true;
        *visualizer_hidden = true;
        *vis_caps_active = false;
        *hud_covered_by_fullscreen = false;
        return LayoutTransitionOutcome {
            geometry_changed: was_active,
            uncovered: false,
            state_updated: true,
        };
    };

    let prev_covered = *hud_covered_by_fullscreen;
    let was_headless = *headless_hidden;
    let uncovered = (prev_covered || was_headless) && !next.hud_covered;

    if !force && !was_headless && applied_layout.as_ref() == Some(&next) {
        return LayoutTransitionOutcome {
            geometry_changed: false,
            uncovered: false,
            state_updated: false,
        };
    }

    let prev_applied = applied_layout.as_ref();
    let mut geometry_changed = force
        || was_headless
        || prev_applied.is_none_or(|p| {
            p.target_device != next.target_device
                || p.work_area != next.work_area
                || (p.dpi_scale - next.dpi_scale).abs() > 1e-4
        });
    for card_id in CardId::ALL {
        let visible = next.visibility.get(card_id);
        let phys = next
            .plan
            .physical_rect(card_id, next.work_area, next.dpi_scale);
        let prev_same = !force
            && !was_headless
            && prev_applied.is_some_and(|p| {
                p.visibility.get(card_id) == visible
                    && (!visible
                        || p.plan.physical_rect(card_id, p.work_area, p.dpi_scale) == phys)
            });
        if !prev_same {
            geometry_changed = true;
            apply_pin(card_id, visible.then_some(phys), visible);
        }
    }

    *headless_hidden = false;
    *visualizer_hidden = next.visualizer_hidden;
    if *visualizer_hidden || !show_visualizer {
        *vis_caps_active = false;
    }
    *hud_covered_by_fullscreen = next.hud_covered;
    *layout_plan = next.plan.clone();
    *applied_layout = Some(next);

    LayoutTransitionOutcome {
        geometry_changed,
        uncovered,
        state_updated: true,
    }
}

/// Last layout snapshot applied to desktop HWNDs, used to suppress no-op
/// `FullscreenStableChanged` relayout and 9-card repaint storms.
#[derive(Debug, Clone, PartialEq)]
pub struct AppliedLayoutSnapshot {
    pub target_device: String,
    pub work_area: PixelRect,
    pub dpi_scale: f32,
    pub plan: LayoutPlan,
    pub visibility: CardVisibility,
    pub visualizer_hidden: bool,
    pub hud_covered: bool,
}

/// Owns all live state, config, snapshots, pins, popup menu, and all 9 card entity handles
/// strictly on the `gpui` UI thread.
pub struct AppState {
    pub cfg: Config,
    pub cfg_path: PathBuf,
    pub cache_dir: PathBuf,
    pub data_dir: PathBuf,
    pub windows_accent: (u8, u8, u8),
    pub monitors: Vec<MonitorInfo>,
    pub fullscreen: FullscreenState,
    pub layout_plan: LayoutPlan,
    pub visualizer_hidden: bool,
    pub hud_covered_by_fullscreen: bool,
    pub headless_hidden: bool,
    pub hud_hidden: bool,
    pub hud_hidden_atomic: Arc<AtomicBool>,
    pub hotkey_states: [(HotkeyAction, HotkeyRegState); HOTKEY_ACTION_COUNT],
    pub applied_layout: Option<AppliedLayoutSnapshot>,
    pub vis_caps_active: bool,

    // Latest telemetry snapshots
    pub cpu: CpuSnapshot,
    pub gpu: Option<GpuSnapshot>,
    pub ram: RamSnapshot,
    pub pagefile: Option<PagefileSnapshot>,
    pub disks: DiskIoSnapshot,
    pub network: NetworkSnapshot,
    pub battery: BatterySnapshot,
    pub usage: UsageSnapshot,
    pub visualizer: VisualizerSnapshot,
    pub last_wan_v4_at: String,
    pub last_wan_v6_at: String,
    pub last_manual_refresh: Option<Instant>,
    pub dns_status_note: Option<String>,
    pub dns_applying: Arc<AtomicBool>,
    pub shortcut_busy: Arc<AtomicBool>,
    pub config_backup_status: Option<(String, bool)>,
    pub config_dialog_open: Arc<AtomicBool>,
    pub app_dialog_open: Arc<AtomicBool>,
    pub game_dialog_open: Arc<AtomicBool>,
    pub config_save_gen: Arc<AtomicU64>,
    pub config_written_gen: Arc<AtomicU64>,
    pub config_save_pending: bool,
    pub config_save_lock: Arc<Mutex<()>>,
    pub tile_saver: AsyncFileSaver,
    pub telemetry_poll_ms_atomic: Arc<AtomicU32>,
    pub slow_poll_on_battery_atomic: Arc<AtomicBool>,
    pub visibility_mask: Arc<AtomicU32>,

    // Phase 5 interactive card state
    pub media: MediaSnapshot,
    pub media_cover_exists: bool,
    pub audio: AudioEndpointState,
    pub notes_store: NotesStore,
    pub apps_catalog: AppCatalog,
    pub apps_custom_order: Vec<String>,
    pub apps_scanning: bool,
    pub apps_rescan_pending: bool,
    pub games_catalog: GameCatalog,
    pub games_custom_order: Vec<String>,
    pub games_launch_args: BTreeMap<String, String>,
    pub games_scanning: bool,
    pub games_rescan_pending: bool,

    // History rings & decaying auto-peaks
    pub cpu_history: HistoryRing,
    pub gpu_history: HistoryRing,
    pub net_down_history: HistoryRing,
    pub net_up_history: HistoryRing,
    pub net_down_peak: f64,
    pub net_up_peak: f64,

    // Owned native handles & UI entities
    pub pins: BTreeMap<CardId, DesktopWidgetPin>,
    pub windows: BTreeMap<CardId, AnyWindowHandle>,
    pub menu: ContextMenuController,
    pub settings: SettingsController,
    pub quick_note_window: Option<WindowHandle<QuickNoteView>>,
    pub quick_note_entity_id: Option<EntityId>,
    pub quick_note_hwnd: Option<isize>,
    pub quick_note_last_is_dark: bool,
    pub quick_note_icon_guard: Option<WindowIconGuard>,
    pub quick_note_opening: Rc<Cell<bool>>,
    pub worker_tx: Sender<WorkerCommand>,
    pub dns_feedback_tx: Sender<String>,
    pub shortcut_tx: Sender<ShortcutTaskResult>,
    pub config_dialog_tx: Sender<ConfigDialogResult>,
    pub app_pick_tx: Sender<Result<Option<PathBuf>, String>>,
    pub game_pick_tx: Sender<GamePickResult>,
    pub apps_scan_tx: Sender<AppScanReport>,
    pub games_scan_tx: Sender<GameScanReport>,
    pub tray: Rc<SystemTray>,
    pub probe: Rc<DisplayProbe>,
    pub vis_engine: Rc<VisualizerEngine>,
    pub media_engine: Rc<MediaEngine>,
    pub audio_ctrl: Option<Arc<AudioController>>,
    pub ping_worker: Arc<PingWorker>,
    pub updater: UpdaterState,

    pub system_view: Option<Entity<SystemCardView>>,
    pub disks_view: Option<Entity<DisksCardView>>,
    pub network_view: Option<Entity<NetworkCardView>>,
    pub battery_view: Option<Entity<BatteryCardView>>,
    pub visualizer_view: Option<Entity<VisualizerCardView>>,
    pub now_playing_view: Option<Entity<NowPlayingCardView>>,
    pub notes_view: Option<Entity<NotesCardView>>,
    pub apps_view: Option<Entity<AppsCardView>>,
    pub games_view: Option<Entity<GamesCardView>>,
}

impl AppState {
    pub fn colors(&self) -> ThemeColors {
        ThemeColors::from_palette_with_options(
            self.cfg.resolved_palette(Some(self.windows_accent)),
            self.cfg.secondary_contrast,
            self.cfg.card_opacity_override,
            f32::from(self.cfg.card_corner_radius),
        )
    }

    pub fn ui_scale(&self) -> f32 {
        self.layout_plan.scale
    }

    pub fn text_scale(&self) -> f32 {
        self.cfg.text_scale.clamp(0.90, 1.20)
    }

    /// Returns whether the Visualizer card should currently be visible (config + fullscreen + auto-hide).
    pub fn visualizer_effective_visible(&self) -> bool {
        if self.headless_hidden
            || self.hud_hidden
            || !self.cfg.show_visualizer
            || self.visualizer_hidden
        {
            return false;
        }
        if self.cfg.visualizer_auto_hide {
            self.visualizer.mode.captures_loopback() || self.vis_caps_active
        } else {
            true
        }
    }

    /// Returns the HUD's currently resolved active target monitor, if any display is connected.
    pub fn active_target_monitor(&self) -> Option<&MonitorInfo> {
        resolve_active_monitor(&self.monitors, &self.cfg, &self.fullscreen)
    }

    /// Returns whether `id` is currently shown on the desktop.
    pub fn is_card_visible(&self, id: CardId) -> bool {
        if self.headless_hidden || self.hud_hidden {
            return false;
        }
        match id {
            CardId::NowPlaying => self.cfg.show_now_playing,
            CardId::Visualizer => self.visualizer_effective_visible(),
            CardId::Apps => self.cfg.show_apps,
            CardId::Disks => self.cfg.show_disks,
            CardId::Network => self.cfg.show_network,
            CardId::System => self.cfg.show_system,
            CardId::Battery => self.cfg.show_battery && self.battery.has_battery,
            CardId::Games => self.cfg.show_games,
            CardId::Notes => self.cfg.show_notes,
        }
    }

    pub fn disk_csv_path(&self) -> PathBuf {
        self.cache_dir.join("disk-history.csv")
    }

    pub fn net_csv_path(&self) -> PathBuf {
        self.cache_dir.join("net-history.csv")
    }

    pub fn apps_prefs_path(&self) -> PathBuf {
        self.data_dir.join("apps-preferences.txt")
    }

    pub fn apps_catalog_path(&self) -> PathBuf {
        self.data_dir.join("apps-catalog.json")
    }

    pub fn apps_manual_path(&self) -> PathBuf {
        self.data_dir.join("apps-manual.json")
    }

    pub fn apps_order_path(&self) -> PathBuf {
        self.data_dir.join("apps-order.txt")
    }

    pub fn games_prefs_path(&self) -> PathBuf {
        self.data_dir.join("games-preferences.txt")
    }

    pub fn games_favorites_path(&self) -> PathBuf {
        self.data_dir.join("games-favorites.txt")
    }

    pub fn games_recent_path(&self) -> PathBuf {
        self.data_dir.join("games-recent.txt")
    }

    pub fn games_overrides_path(&self) -> PathBuf {
        self.data_dir.join("games-overrides.txt")
    }

    pub fn games_catalog_path(&self) -> PathBuf {
        self.data_dir.join("games-catalog.json")
    }

    pub fn games_manual_path(&self) -> PathBuf {
        self.data_dir.join("games-manual.json")
    }

    pub fn games_order_path(&self) -> PathBuf {
        self.data_dir.join("games-order.txt")
    }

    pub fn games_args_path(&self) -> PathBuf {
        self.data_dir.join("games-args.json")
    }

    /// Returns any persisted custom CLI launch arguments for `game_id` (case-insensitive).
    pub fn game_launch_args(&self, game_id: &str) -> Option<&str> {
        lookup_game_launch_args(&self.games_launch_args, game_id)
    }

    /// Validates, updates (or clears when blank), and persists per-game launch arguments
    /// off-thread via `AsyncFileSaver` into `Data\games-args.json`.
    pub fn set_game_launch_args_for(
        &mut self,
        game_id: &str,
        raw_args: &str,
        cx: &App,
    ) -> Result<bool, String> {
        let changed = set_game_launch_args(&mut self.games_launch_args, game_id, raw_args)?;
        if changed && let Ok(bytes) = serialize_game_args_json(&self.games_launch_args) {
            self.tile_saver
                .enqueue_and_spawn(vec![(self.games_args_path(), Some(bytes))], cx);
        }
        Ok(changed)
    }

    pub fn effective_media_accent(&self) -> Option<[u8; 3]> {
        if self.cfg.media_cover_accent {
            self.media.cover_accent
        } else {
            None
        }
    }

    pub fn media_is_idle(&self) -> bool {
        self.media.state == PlaybackState::Stopped
            && (self.media.session_count == 0 || self.media.title == "No Track Playing")
    }

    pub fn resolved_games_folder(&self) -> PathBuf {
        if !self.cfg.games_folder.trim().is_empty() {
            return PathBuf::from(self.cfg.games_folder.trim());
        }
        if let Some(skin) = legacy_rainmeter_skin_dir() {
            let legacy = read_legacy_scan_settings(&skin.join("@Resources"));
            if let Some(gf) = legacy.games_folder {
                return gf;
            }
        }
        PathBuf::from(r"C:\Games")
    }

    /// Synchronizes the shared `AtomicU32` visibility bitmask with `self.cfg` and `self.hud_hidden`,
    /// waking `media_worker` and `PingWorker` immediately whenever their visibility gates flip
    /// (either to park at 0 wakeups/sec or to resume active polling).
    pub fn sync_visibility_mask(&self, prev_mask: CardVisibilityMask) {
        let next = effective_visibility_mask(&self.cfg, self.hud_hidden);
        let prev = CardVisibilityMask::from_bits(
            self.visibility_mask.swap(next.bits(), Ordering::AcqRel),
        );
        if prev.media_worker_active() != next.media_worker_active()
            || (!prev_mask.media_worker_active() && next.media_worker_active())
        {
            self.media_engine.wake();
        }
        if prev.show_network() != next.show_network()
            || (!prev_mask.show_network() && next.show_network())
        {
            self.ping_worker.wake();
        }
    }

    /// Pushes current ping configuration to `PingWorker` and clears any stale UI-side RTT
    /// immediately when ping is disabled or the effective ping target changes.
    pub fn sync_ping_worker(&mut self, prev_host: Option<&str>) {
        let on_battery = self.battery.has_battery && !self.battery.on_ac;
        let interval_ms = u64::from(self.cfg.effective_telemetry_poll_ms(on_battery));
        let host = self.cfg.effective_ping_host().to_string();
        if !self.cfg.net_ping_enabled
            || prev_host.is_some_and(|prev| !prev.eq_ignore_ascii_case(&host))
        {
            self.network.ping_ms = None;
        }
        self.ping_worker
            .update_config(self.cfg.net_ping_enabled, host, interval_ms);
    }

    /// Pushes all configured global hotkeys to the tray HWND thread for `RegisterHotKey` sync.
    pub fn sync_hotkeys(&self) {
        self.tray.set_hotkeys(build_hotkey_bindings(&self.cfg));
    }

    /// Pushes saved workspace profiles and active checkmark state to the system tray submenu.
    pub fn sync_tray_profiles(&self) {
        self.tray.set_profiles(build_tray_profiles(&self.cfg));
    }

    /// Updates cached Win32 hotkey registration states reported back from `SystemTray`.
    pub fn apply_hotkeys_synced(&mut self, report: &[(HotkeyAction, HotkeyRegState)]) {
        self.hotkey_states = default_hotkey_states();
        for (action, state) in report {
            self.hotkey_states[action.index()] = (*action, state.clone());
        }
    }

    /// Returns the latest reported registration status for `action`.
    pub fn hotkey_state(&self, action: HotkeyAction) -> &HotkeyRegState {
        &self.hotkey_states[action.index()].1
    }

    fn compute_layout_snapshot(&self) -> Option<AppliedLayoutSnapshot> {
        compute_layout_snapshot_for(
            &self.monitors,
            &self.cfg,
            &self.fullscreen,
            self.battery.has_battery,
            self.media_is_idle(),
            self.visualizer.mode.captures_loopback(),
            self.vis_caps_active,
        )
    }

    fn apply_layout_internal(&mut self, force: bool) -> (bool, bool) {
        let next = self.compute_layout_snapshot();
        let show_visualizer = self.cfg.show_visualizer;
        let hud_hidden = self.hud_hidden;
        let pins = &self.pins;
        let outcome = apply_layout_snapshot_transition(
            &mut self.applied_layout,
            &mut self.headless_hidden,
            hud_hidden,
            &mut self.visualizer_hidden,
            &mut self.hud_covered_by_fullscreen,
            &mut self.vis_caps_active,
            &mut self.layout_plan,
            next,
            show_visualizer,
            force,
            |card_id, phys_opt, visible| {
                if let Some(pin) = pins.get(&card_id) {
                    if let Some(phys) = phys_opt {
                        pin.set_bounds(phys);
                    }
                    pin.set_visible(visible);
                }
            },
        );

        if outcome.state_updated || self.hud_hidden {
            // Suspend WASAPI + meter polling completely when master-hidden, headless,
            // fullscreen-hidden, or user-disabled. Note: `visualizer_auto_hide` keeps
            // lightweight meter polling alive so it auto-wakes.
            self.vis_engine.set_fullscreen_hidden(
                self.hud_hidden || self.visualizer_hidden || !self.cfg.show_visualizer,
            );
            self.vis_engine.set_decay(self.cfg.visualizer_decay);
            let on_battery = self.battery.has_battery && !self.battery.on_ac;
            self.vis_engine
                .set_power_state(on_battery, self.cfg.visualizer_battery_saver);
        }
        (outcome.geometry_changed, outcome.uncovered)
    }

    /// Recomputes `layout_plan` and unconditionally applies bounds + visibility to all 9 card HWNDs.
    /// Returns `true` if the HUD transitioned from fullscreen-covered to uncovered.
    #[must_use]
    pub fn apply_layout(&mut self) -> bool {
        self.apply_layout_internal(true).1
    }

    /// Recomputes layout and applies only if target monitor, scale, visibility, card positions,
    /// `visualizer_hidden`, or `hud_covered_by_fullscreen` actually changed.
    /// Returns `(changed, uncovered_from_fullscreen)`.
    #[must_use]
    pub fn apply_layout_if_changed(&mut self) -> (bool, bool) {
        self.apply_layout_internal(false)
    }

    fn save_config_locked(
        cfg: &Config,
        cfg_path: &Path,
        lock: &Mutex<()>,
        latest_gen: &AtomicU64,
        written_gen: &AtomicU64,
        target_gen: u64,
    ) {
        let _guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        if latest_gen.load(Ordering::Acquire) != target_gen {
            return;
        }
        match cfg.save_atomic(cfg_path) {
            Ok(()) => {
                written_gen.store(target_gen, Ordering::Release);
            }
            Err(err) => {
                eprintln!("[config] failed to save {}: {err:#}", cfg_path.display());
            }
        }
    }

    /// Persists `self.cfg` off-thread on GPUI's background executor, serialized under
    /// `config_save_lock` so `sync_all()` never blocks the UI thread and stale snapshots
    /// never overwrite newer changes.
    pub fn spawn_save_config_async(&mut self, cx: &App) {
        self.config_save_pending = false;
        let target_gen = self.config_save_gen.fetch_add(1, Ordering::AcqRel) + 1;
        let cfg = self.cfg.clone();
        let cfg_path = self.cfg_path.clone();
        let lock = Arc::clone(&self.config_save_lock);
        let latest_gen = Arc::clone(&self.config_save_gen);
        let written_gen = Arc::clone(&self.config_written_gen);
        cx.background_executor()
            .spawn(async move {
                Self::save_config_locked(
                    &cfg,
                    &cfg_path,
                    &lock,
                    &latest_gen,
                    &written_gen,
                    target_gen,
                );
            })
            .detach();
    }

    /// Waits for any in-flight background save and synchronously flushes `self.cfg` when pending,
    /// unwritten, or (if `create_if_missing`) when `config.toml` does not yet exist on disk.
    pub fn flush_config_save_sync(&mut self, create_if_missing: bool) {
        let _guard = self
            .config_save_lock
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let current_gen = self.config_save_gen.load(Ordering::Acquire);
        let already_written = self.config_written_gen.load(Ordering::Acquire) == current_gen;
        if !self.config_save_pending
            && already_written
            && (!create_if_missing || self.cfg_path.exists())
        {
            return;
        }
        let next_gen = self.config_save_gen.fetch_add(1, Ordering::AcqRel) + 1;
        self.config_save_pending = false;
        match self.cfg.save_atomic(&self.cfg_path) {
            Ok(()) => {
                self.config_written_gen.store(next_gen, Ordering::Release);
            }
            Err(err) => {
                eprintln!(
                    "[config] failed to save {}: {err:#}",
                    self.cfg_path.display()
                );
            }
        }
    }

    /// Triggers a manual WAN IP refresh with a 2 s debounce.
    pub fn request_manual_wan_refresh(&mut self) -> bool {
        let now = Instant::now();
        if self
            .last_manual_refresh
            .is_some_and(|prev| now.duration_since(prev) < Duration::from_secs(2))
        {
            return false;
        }
        self.last_manual_refresh = Some(now);
        let _ = self.worker_tx.try_send(WorkerCommand::RefreshWan);
        true
    }

    pub fn spawn_dns_apply(&mut self, preset: &'static DnsPreset) {
        self.spawn_custom_dns_apply(preset.name, preset.mode, preset.primary, preset.secondary);
    }

    pub fn spawn_custom_dns_apply(
        &mut self,
        name: &str,
        mode: &str,
        primary: Option<&str>,
        secondary: Option<&str>,
    ) {
        let adapter = self.network.adapter_alias.trim().to_string();
        if adapter.is_empty() {
            self.dns_status_note = Some("No active adapter".to_string());
            return;
        }
        if self
            .dns_applying
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            self.dns_status_note = Some("DNS update already in progress...".to_string());
            return;
        }
        let mode = mode.to_string();
        let primary = primary.map(str::to_string);
        let secondary = secondary.map(str::to_string);
        let name = name.to_string();
        let flag = Arc::clone(&self.dns_applying);
        let feedback_tx = self.dns_feedback_tx.clone();
        let feedback_abort = self.dns_feedback_tx.clone();
        let worker_tx = self.worker_tx.clone();

        self.dns_status_note = Some(format!("Applying {name}..."));
        if let Err(err) = thread::Builder::new()
            .name("slate-dns-uac".to_string())
            .spawn(move || {
                let mut guard = DialogOpenGuard::new(flag, move || {
                    let _ = feedback_abort
                        .try_send("DNS update worker terminated unexpectedly".to_string());
                });
                let res =
                    apply_dns_command(&adapter, &mode, primary.as_deref(), secondary.as_deref());
                guard.disarm();
                drop(guard);
                match res {
                    Ok(()) => {
                        let _ = feedback_tx.try_send(format!("DNS set to {name}"));
                        let _ = worker_tx.try_send(WorkerCommand::RefreshWan);
                    }
                    Err(err) => {
                        let _ = feedback_tx.try_send(err.to_string());
                    }
                }
            })
        {
            self.dns_applying.store(false, Ordering::Release);
            self.dns_status_note = Some(format!("Failed to start DNS update: {err}"));
        }
    }

    /// Installs or removes the Start Menu `.lnk` shortcut off the GPUI UI thread on a dedicated
    /// STA COM thread, reporting status back over `slate-event-bridge`.
    pub fn spawn_toggle_start_menu_shortcut(&self) -> bool {
        if self
            .shortcut_busy
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return false;
        }
        let flag = Arc::clone(&self.shortcut_busy);
        let tx = self.shortcut_tx.clone();
        let tx_abort = self.shortcut_tx.clone();
        match thread::Builder::new()
            .name("slate-shortcut".to_string())
            .spawn(move || {
                let mut guard = DialogOpenGuard::new(flag, move || {
                    let _ = tx_abort.try_send(ShortcutTaskResult {
                        installed: is_start_menu_shortcut_installed(),
                        message: "Shortcut worker terminated unexpectedly".to_string(),
                        is_error: true,
                    });
                });
                let result = if is_start_menu_shortcut_installed() {
                    match remove_start_menu_shortcut() {
                        Ok(_) => ShortcutTaskResult {
                            installed: false,
                            message: "Start Menu shortcut removed.".to_string(),
                            is_error: false,
                        },
                        Err(err) => ShortcutTaskResult {
                            installed: is_start_menu_shortcut_installed(),
                            message: format!("Shortcut error: {err:#}"),
                            is_error: true,
                        },
                    }
                } else {
                    match install_start_menu_shortcut() {
                        Ok(path) => ShortcutTaskResult {
                            installed: true,
                            message: format!("Installed at {}", path.display()),
                            is_error: false,
                        },
                        Err(err) => ShortcutTaskResult {
                            installed: is_start_menu_shortcut_installed(),
                            message: format!("Shortcut error: {err:#}"),
                            is_error: true,
                        },
                    }
                };
                guard.disarm();
                drop(guard);
                let _ = tx.try_send(result);
            })
        {
            Ok(_) => true,
            Err(err) => {
                self.shortcut_busy.store(false, Ordering::Release);
                let _ = self.shortcut_tx.try_send(ShortcutTaskResult {
                    installed: is_start_menu_shortcut_installed(),
                    message: format!("Failed to start shortcut worker: {err}"),
                    is_error: true,
                });
                false
            }
        }
    }

    pub fn launch_music_app(&self) {
        let configured = self.cfg.media_launch_target.trim();
        if !configured.is_empty() {
            let _ = launch_app_or_uri(configured, None, None);
            return;
        }
        const NEEDLES: &[&str] = &[
            "youtube music",
            "pear desktop",
            "spotify",
            "apple music",
            "tidal",
            "musicbee",
            "foobar2000",
        ];
        if let Some(app) = NEEDLES.iter().find_map(|needle| {
            self.apps_catalog.apps.iter().find(|a| {
                !a.hidden
                    && (a.label.to_lowercase().contains(needle)
                        || a.name.to_lowercase().contains(needle))
            })
        }) {
            let _ = launch_app_or_uri(&app.path.to_string_lossy(), None, None);
        } else {
            let _ = launch_app_or_uri("ms-settings:sound", None, None);
        }
    }

    pub fn spawn_volume_delta(&self, delta: f32) {
        let Some(ctrl) = self.audio_ctrl.clone() else {
            return;
        };
        let _ = thread::Builder::new()
            .name("slate-audio-cmd".to_string())
            .spawn(move || {
                let _ = ctrl.change_volume(delta);
            });
    }

    pub fn spawn_toggle_mute(&self) {
        let Some(ctrl) = self.audio_ctrl.clone() else {
            return;
        };
        let _ = thread::Builder::new()
            .name("slate-audio-cmd".to_string())
            .spawn(move || {
                let _ = ctrl.toggle_mute();
            });
    }

    pub fn spawn_cycle_audio_device(&self) {
        let Some(ctrl) = self.audio_ctrl.clone() else {
            return;
        };
        let _ = thread::Builder::new()
            .name("slate-audio-cmd".to_string())
            .spawn(move || {
                let _ = ctrl.cycle_output_device();
            });
    }

    pub fn open_config_file(&mut self) {
        self.flush_config_save_sync(true);
        let _ = launch_app_or_uri(&self.cfg_path.to_string_lossy(), None, None);
    }

    /// Launches the native `IFileSaveDialog` and writes the JSON backup off-thread.
    /// Returns `false` if another export/import dialog is already open.
    pub fn spawn_config_export_dialog(&self) -> bool {
        let cfg_snapshot = self.cfg.clone();
        self.spawn_config_dialog(ConfigDialogKind::Export, move || {
            match pick_config_export_json("slatehud-config.json") {
                Ok(Some(path)) => cfg_snapshot
                    .export_json_atomic(&path)
                    .map(|()| ConfigDialogOutcome::Exported(path))
                    .map_err(|err| format!("Export failed: {err:#}")),
                Ok(None) => Ok(ConfigDialogOutcome::Cancelled),
                Err(err) => Err(format!("Export dialog failed: {err:#}")),
            }
        })
    }

    /// Launches the native `IFileOpenDialog` and reads/parses the JSON backup off-thread.
    /// Returns `false` if another export/import dialog is already open.
    pub fn spawn_config_import_dialog(&self) -> bool {
        self.spawn_config_dialog(ConfigDialogKind::Import, || {
            match pick_config_import_json() {
                Ok(Some(path)) => Config::import_json_file(&path)
                    .map(|cfg| ConfigDialogOutcome::Imported {
                        path,
                        config: Box::new(cfg),
                    })
                    .map_err(|err| format!("Import failed: {err:#}")),
                Ok(None) => Ok(ConfigDialogOutcome::Cancelled),
                Err(err) => Err(format!("Import dialog failed: {err:#}")),
            }
        })
    }

    fn spawn_config_dialog(
        &self,
        kind: ConfigDialogKind,
        run_dialog: impl FnOnce() -> Result<ConfigDialogOutcome, String> + Send + 'static,
    ) -> bool {
        if self
            .config_dialog_open
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return false;
        }
        let flag = Arc::clone(&self.config_dialog_open);
        let tx = self.config_dialog_tx.clone();
        let tx_abort = self.config_dialog_tx.clone();
        let name = match kind {
            ConfigDialogKind::Export => "slate-config-export",
            ConfigDialogKind::Import => "slate-config-import",
        };
        if let Err(err) = thread::Builder::new().name(name.to_string()).spawn(move || {
            let mut guard = DialogOpenGuard::new(flag, move || {
                let _ = tx_abort.try_send(ConfigDialogResult {
                    kind,
                    outcome: Err("Dialog worker terminated unexpectedly".to_string()),
                });
            });
            let outcome = run_dialog();
            guard.disarm();
            drop(guard);
            let _ = tx.try_send(ConfigDialogResult { kind, outcome });
        }) {
            self.config_dialog_open.store(false, Ordering::Release);
            let _ = self.config_dialog_tx.try_send(ConfigDialogResult {
                kind,
                outcome: Err(format!("Failed to start dialog thread: {err}")),
            });
            return false;
        }
        true
    }

    pub fn open_csv_log(&self, path: PathBuf) {
        if self
            .worker_tx
            .try_send(WorkerCommand::FlushAndOpenCsv(path.clone()))
            .is_err()
        {
            if let Some(parent) = path.parent() {
                let _ = fs::create_dir_all(parent);
            }
            if !path.exists() {
                let _ = fs::write(&path, b"");
            }
            let _ = launch_app_or_uri(&path.to_string_lossy(), None, None);
        }
    }

    /// Updates decaying auto-scale traffic peaks smoothly across ticks (0.94/s gentle decay).
    pub fn update_net_peaks(&mut self) {
        const FLOOR: f64 = 10_240.0;
        const DECAY_AUTO: f64 = 0.94;
        const DECAY_FIXED_FALLBACK: f64 = 0.92;
        match self.cfg.net_traffic_scale {
            slate_core::TrafficScale::Fixed => {
                self.net_down_peak = if self.cfg.net_max_download_bps > 0 {
                    self.cfg.net_max_download_bps as f64
                } else {
                    self.network
                        .down_rate_bps
                        .max(self.net_down_peak * DECAY_FIXED_FALLBACK)
                        .max(FLOOR)
                };
                self.net_up_peak = if self.cfg.net_max_upload_bps > 0 {
                    self.cfg.net_max_upload_bps as f64
                } else {
                    self.network
                        .up_rate_bps
                        .max(self.net_up_peak * DECAY_FIXED_FALLBACK)
                        .max(FLOOR)
                };
            }
            slate_core::TrafficScale::Auto => {
                self.net_down_peak = self
                    .network
                    .down_rate_bps
                    .max(self.net_down_peak * DECAY_AUTO)
                    .max(FLOOR);
                self.net_up_peak = self
                    .network
                    .up_rate_bps
                    .max(self.net_up_peak * DECAY_AUTO)
                    .max(FLOOR);
            }
        }
    }

    // -----------------------------------------------------------------------
    // Apps Hub mutations & async scan
    // -----------------------------------------------------------------------

    fn build_apps_prefs_bytes(&self) -> Vec<u8> {
        let prefs: Vec<AppPrefEntry> = self
            .apps_catalog
            .apps
            .iter()
            .map(|a| AppPrefEntry {
                key: a.key.clone(),
                favorite: a.favorite,
                category: a.category.as_str().to_string(),
                hidden: a.hidden,
                rank: a.rank,
            })
            .collect();
        format_apps_preferences(&prefs).into_bytes()
    }

    fn build_apps_catalog_bytes(&self) -> Option<Vec<u8>> {
        serialize_app_catalog_json(&self.apps_catalog).ok()
    }

    fn persist_apps_state(&self) {
        let mut batch = vec![(
            self.apps_prefs_path(),
            Some(self.build_apps_prefs_bytes()),
        )];
        if let Some(cat_bytes) = self.build_apps_catalog_bytes() {
            batch.push((self.apps_catalog_path(), Some(cat_bytes)));
        }
        self.tile_saver.write_sync_batch(batch);
    }

    /// Applies an `AppsScanned` background report while preserving `apps_custom_order`.
    pub fn apply_apps_scan_report(&mut self, report: AppScanReport) {
        self.apps_scanning = false;
        if !report.apps.is_empty() || report.warnings.is_empty() {
            apply_apps_scan_entries(
                &mut self.apps_catalog,
                &self.apps_custom_order,
                report.shortcut_folder,
                report.apps,
                report.warnings.len(),
            );
        }
        if self.apps_rescan_pending {
            self.spawn_apps_scan();
        }
    }

    pub fn toggle_app_favorite(&mut self, key: &str) {
        let max_rank = self
            .apps_catalog
            .apps
            .iter()
            .filter(|a| a.favorite)
            .map(|a| a.rank)
            .max()
            .unwrap_or(0);
        let fav_count = ordered_app_favorites(&self.apps_catalog.apps).len();
        if let Some(entry) = self.apps_catalog.apps.iter_mut().find(|a| a.key == key) {
            if entry.favorite {
                entry.favorite = false;
            } else if fav_count < APP_MAX_FAVORITES {
                entry.favorite = true;
                entry.rank = max_rank.saturating_add(1);
            }
            enforce_app_favorite_cap(&mut self.apps_catalog.apps, APP_MAX_FAVORITES);
            self.persist_apps_state();
        }
    }

    pub fn update_app_category(&mut self, key: &str, cat: AppCategory) {
        if let Some(entry) = self.apps_catalog.apps.iter_mut().find(|a| a.key == key) {
            entry.category = cat;
            self.persist_apps_state();
        }
    }

    pub fn update_app_hidden(&mut self, key: &str, hidden: bool) {
        if let Some(entry) = self.apps_catalog.apps.iter_mut().find(|a| a.key == key) {
            entry.hidden = hidden;
            if hidden {
                entry.favorite = false;
            }
            self.persist_apps_state();
        }
    }

    pub fn move_app_favorite(&mut self, key: &str, delta: i32) {
        let mut keys: Vec<String> = ordered_app_favorites(&self.apps_catalog.apps)
            .into_iter()
            .map(|a| a.key.clone())
            .collect();
        let Some(pos) = keys.iter().position(|k| k == key) else {
            return;
        };
        let target = if delta < 0 {
            pos.saturating_sub(1)
        } else {
            (pos + 1).min(keys.len().saturating_sub(1))
        };
        if target == pos {
            return;
        }
        keys.swap(pos, target);
        for (idx, k) in keys.iter().enumerate() {
            if let Some(entry) = self.apps_catalog.apps.iter_mut().find(|a| &a.key == k) {
                entry.rank = (idx + 1) as u32;
            }
        }
        self.persist_apps_state();
    }

    /// Launches the native `IFileOpenDialog` app picker (`.exe`, `.lnk`, `.url`) off-thread.
    /// Returns `false` if another app picker dialog is already open.
    pub fn spawn_pick_app(&self) -> bool {
        if self
            .app_dialog_open
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return false;
        }
        let flag = Arc::clone(&self.app_dialog_open);
        let tx = self.app_pick_tx.clone();
        let tx_abort = self.app_pick_tx.clone();
        if let Err(err) = thread::Builder::new()
            .name("slate-pick-app".to_string())
            .spawn(move || {
                let mut guard = DialogOpenGuard::new(flag, move || {
                    let _ = tx_abort
                        .try_send(Err("App picker worker terminated unexpectedly".to_string()));
                });
                let res = pick_app_target().map_err(|e| format!("{e:#}"));
                guard.disarm();
                drop(guard);
                let _ = tx.try_send(res);
            })
        {
            self.app_dialog_open.store(false, Ordering::Release);
            let _ = self
                .app_pick_tx
                .try_send(Err(format!("Failed to start app picker thread: {err}")));
            return false;
        }
        true
    }

    pub fn add_manual_app_from_path(&mut self, path: PathBuf) {
        let manual_path = self.apps_manual_path();
        let mut entries = load_manual_apps(&manual_path).unwrap_or_default();
        let entry = ManualAppEntry::from_path(path);
        if upsert_manual_app(&mut entries, entry) {
            if let Err(err) = save_manual_apps(&manual_path, &entries) {
                eprintln!("[apps] failed to save {}: {err:#}", manual_path.display());
            } else {
                self.spawn_apps_scan();
            }
        }
    }

    pub fn remove_manual_app(&mut self, key: &str) {
        let manual_path = self.apps_manual_path();
        let mut entries = load_manual_apps(&manual_path).unwrap_or_default();
        if remove_manual_entry(&mut entries, key)
            && let Err(err) = save_manual_apps(&manual_path, &entries)
        {
            eprintln!("[apps] failed to save {}: {err:#}", manual_path.display());
        }
        self.apps_catalog.apps.retain(|a| a.key != key);
        self.persist_apps_state();
    }

    pub fn spawn_apps_scan(&mut self) {
        if self.apps_scanning {
            self.apps_rescan_pending = true;
            return;
        }
        self.apps_scanning = true;
        self.apps_rescan_pending = false;

        let prefs_path = self.apps_prefs_path();
        let manual_path = self.apps_manual_path();
        let mut opts = AppScanOptions {
            source_mode: self.cfg.apps_source_mode,
            include_store: self.cfg.apps_include_store,
            auto_import: self.cfg.apps_auto_import,
            desktop_tidy: self.cfg.desktop_tidy,
            data_dir: self.data_dir.clone(),
            cache_dir: self.cache_dir.clone(),
            icon_cache_dir: self.cache_dir.join("AppIcons"),
            ledger_path: self.cache_dir.join("apps-import.txt"),
            preferences_path: Some(prefs_path.clone()),
            manual_apps_path: Some(manual_path),
            ..Default::default()
        };

        if let Some(skin_dir) = legacy_rainmeter_skin_dir() {
            let legacy = read_legacy_scan_settings(&skin_dir.join("@Resources"));
            if self.cfg.games_folder.is_empty()
                && let Some(gf) = legacy.games_folder
            {
                opts.games_folder = gf;
            } else if !self.cfg.games_folder.is_empty() {
                opts.games_folder = PathBuf::from(&self.cfg.games_folder);
            }
            opts.extra_game_folders = if self.cfg.extra_games_folders.is_empty() {
                legacy.extra_games_folders
            } else {
                self.cfg
                    .extra_games_folders
                    .iter()
                    .map(PathBuf::from)
                    .collect()
            };
            opts.excluded_drives = if self.cfg.games_excluded_drives.is_empty() {
                legacy.excluded_drives
            } else {
                self.cfg.games_excluded_drives.clone()
            };
            opts.xxmi_launcher = if self.cfg.xxmi_launcher.is_empty() {
                legacy.xxmi_launcher
            } else {
                Some(PathBuf::from(&self.cfg.xxmi_launcher))
            };
            let csv = skin_dir.join(r"Apps\Shortcuts.csv");
            if csv.is_file() {
                opts.shortcuts_csv_path = Some(csv);
            }
            seed_file_from_legacy_once(&skin_dir.join(r"Apps\Preferences.txt"), &prefs_path);
        } else {
            if !self.cfg.games_folder.is_empty() {
                opts.games_folder = PathBuf::from(&self.cfg.games_folder);
            }
            if !self.cfg.extra_games_folders.is_empty() {
                opts.extra_game_folders = self
                    .cfg
                    .extra_games_folders
                    .iter()
                    .map(PathBuf::from)
                    .collect();
            }
            if !self.cfg.games_excluded_drives.is_empty() {
                opts.excluded_drives = self.cfg.games_excluded_drives.clone();
            }
            if !self.cfg.xxmi_launcher.is_empty() {
                opts.xxmi_launcher = Some(PathBuf::from(&self.cfg.xxmi_launcher));
            }
        }

        let tx = self.apps_scan_tx.clone();
        let saver = self.tile_saver.clone();
        if let Err(err) = thread::Builder::new()
            .name("slate-apps-scan".to_string())
            .spawn(move || {
                saver.flush_sync();
                let mut guard = AppsScanGuard {
                    tx: Some(tx),
                    shortcut_folder: opts.apps_folder.clone().unwrap_or_default(),
                    icon_cache_dir: opts.icon_cache_dir.clone(),
                };
                let report = scan_apps(&opts).unwrap_or_else(|err| {
                    eprintln!("[apps] scan failed: {err:#}");
                    AppScanReport {
                        apps: Vec::new(),
                        shortcut_folder: opts.apps_folder.unwrap_or_default(),
                        favorite_keys: Vec::new(),
                        counts_by_category: BTreeMap::new(),
                        imported_count: 0,
                        rolled_back: false,
                        icon_hits: 0,
                        icon_fallbacks: 0,
                        icon_cache_dir: opts.icon_cache_dir,
                        warnings: vec![format!("{err:#}")],
                        elapsed_ms: 0,
                    }
                });
                if let Some(tx) = guard.tx.take() {
                    let _ = tx.send(report);
                }
            })
        {
            self.apps_scanning = false;
            eprintln!("[apps] failed to spawn scan thread: {err}");
        }
    }

    // -----------------------------------------------------------------------
    // Game Hub mutations & async scan
    // -----------------------------------------------------------------------

    fn build_games_favorites_bytes(&self) -> Vec<u8> {
        let limit = clamp_favorite_limit(self.cfg.game_favorite_limit);
        let fav_entries: Vec<GameFavoriteEntry> = self
            .games_catalog
            .favorites
            .iter()
            .filter_map(|id| {
                self.games_catalog
                    .games
                    .iter()
                    .find(|g| g.id.eq_ignore_ascii_case(id))
                    .map(|g| GameFavoriteEntry {
                        id: g.id.clone(),
                        title: g.title.clone(),
                        path: g.path.clone(),
                        legacy_format: false,
                    })
                    .or_else(|| {
                        self.games_catalog
                            .platforms
                            .iter()
                            .find(|p| p.id.eq_ignore_ascii_case(id))
                            .map(|p| GameFavoriteEntry {
                                id: p.id.clone(),
                                title: p.title.clone(),
                                path: p.path.clone(),
                                legacy_format: false,
                            })
                    })
            })
            .take(limit)
            .collect();
        format_game_favorites(&fav_entries).into_bytes()
    }

    fn build_games_prefs_bytes(&self) -> Vec<u8> {
        let prefs: Vec<GamePrefEntry> = self
            .games_catalog
            .games
            .iter()
            .filter(|g| g.hidden || g.presentation_override)
            .map(|g| GamePrefEntry {
                id: g.id.clone(),
                hidden: g.hidden,
                category: g
                    .presentation_override
                    .then(|| g.category.as_str().to_string()),
            })
            .collect();
        format_game_preferences(&prefs).into_bytes()
    }

    fn build_games_recent_bytes(&self) -> Vec<u8> {
        let capped: Vec<&str> = self
            .games_catalog
            .recents
            .iter()
            .map(String::as_str)
            .take(GAME_MAX_RECENT)
            .collect();
        let mut out = capped.join("\n");
        if !out.is_empty() {
            out.push('\n');
        }
        out.into_bytes()
    }

    fn build_games_catalog_bytes(&self) -> Option<Vec<u8>> {
        serialize_game_catalog_json(&self.games_catalog).ok()
    }

    fn persist_games_state(&self) {
        let mut batch = vec![
            (
                self.games_favorites_path(),
                Some(self.build_games_favorites_bytes()),
            ),
            (
                self.games_prefs_path(),
                Some(self.build_games_prefs_bytes()),
            ),
            (
                self.games_recent_path(),
                Some(self.build_games_recent_bytes()),
            ),
        ];
        if let Some(cat_bytes) = self.build_games_catalog_bytes() {
            batch.push((self.games_catalog_path(), Some(cat_bytes)));
        }
        self.tile_saver.write_sync_batch(batch);
    }

    /// Applies a `GamesScanned` background report while preserving `games_custom_order`.
    pub fn apply_games_scan_report(&mut self, report: GameScanReport) {
        self.games_scanning = false;
        if !report.games.is_empty() || !report.platforms.is_empty() || report.warnings.is_empty() {
            apply_games_scan_entries(
                &mut self.games_catalog,
                &self.games_custom_order,
                report.games,
                report.platforms,
                report.favorites,
                report.recents,
                report.warnings,
            );
        }
        if self.games_rescan_pending {
            self.spawn_games_scan();
        }
    }

    pub fn record_recent_game(&mut self, id: &str, cx: &App) {
        push_recent_game(&mut self.games_catalog.recents, id);
        let mut batch = vec![(
            self.games_recent_path(),
            Some(self.build_games_recent_bytes()),
        )];
        if let Some(cat_bytes) = self.build_games_catalog_bytes() {
            batch.push((self.games_catalog_path(), Some(cat_bytes)));
        }
        self.tile_saver.enqueue_and_spawn(batch, cx);
    }

    pub fn toggle_game_favorite(&mut self, id: &str) {
        let limit = clamp_favorite_limit(self.cfg.game_favorite_limit);
        if let Some(pos) = self
            .games_catalog
            .favorites
            .iter()
            .position(|f| f.eq_ignore_ascii_case(id))
        {
            self.games_catalog.favorites.remove(pos);
        } else if self.games_catalog.favorites.len() < limit {
            self.games_catalog.favorites.push(id.to_string());
        }
        for g in &mut self.games_catalog.games {
            g.favorite = self
                .games_catalog
                .favorites
                .iter()
                .any(|f| f.eq_ignore_ascii_case(&g.id));
        }
        self.persist_games_state();
    }

    pub fn update_game_hidden(&mut self, id: &str, hidden: bool) {
        if let Some(g) = self
            .games_catalog
            .games
            .iter_mut()
            .find(|g| g.id.eq_ignore_ascii_case(id))
        {
            g.hidden = hidden;
            if hidden {
                g.favorite = false;
                self.games_catalog
                    .favorites
                    .retain(|f| !f.eq_ignore_ascii_case(id));
            }
            self.persist_games_state();
        }
    }

    pub fn update_game_category(&mut self, id: &str, cat: Option<GameCategory>) {
        if let Some(g) = self
            .games_catalog
            .games
            .iter_mut()
            .find(|g| g.id.eq_ignore_ascii_case(id))
        {
            match cat {
                Some(c) => {
                    g.category = c;
                    g.presentation_override = true;
                }
                None => {
                    g.category = categorize_game_by_title(&g.title);
                    g.presentation_override = false;
                }
            }
            self.persist_games_state();
        }
    }

    pub fn move_game_favorite(&mut self, id: &str, delta: i32) {
        let Some(pos) = self
            .games_catalog
            .favorites
            .iter()
            .position(|f| f.eq_ignore_ascii_case(id))
        else {
            return;
        };
        let len = self.games_catalog.favorites.len();
        let target = if delta < 0 {
            pos.saturating_sub(1)
        } else {
            (pos + 1).min(len.saturating_sub(1))
        };
        if target == pos {
            return;
        }
        self.games_catalog.favorites.swap(pos, target);
        self.persist_games_state();
    }

    /// Launches the native `IFileOpenDialog` manual game picker (`.exe`, `.lnk`, `.url`) off-thread.
    /// Returns `false` if another game picker dialog is already open.
    pub fn spawn_pick_manual_game(&self) -> bool {
        if self
            .game_dialog_open
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return false;
        }
        let flag = Arc::clone(&self.game_dialog_open);
        let tx = self.game_pick_tx.clone();
        let tx_abort = self.game_pick_tx.clone();
        if let Err(err) = thread::Builder::new()
            .name("slate-pick-manual-game".to_string())
            .spawn(move || {
                let mut guard = DialogOpenGuard::new(flag, move || {
                    let _ = tx_abort.try_send(GamePickResult::Manual(Err(
                        "Game picker worker terminated unexpectedly".to_string(),
                    )));
                });
                let res = pick_manual_game_target().map_err(|e| format!("{e:#}"));
                guard.disarm();
                drop(guard);
                let _ = tx.try_send(GamePickResult::Manual(res));
            })
        {
            self.game_dialog_open.store(false, Ordering::Release);
            let _ = self.game_pick_tx.try_send(GamePickResult::Manual(Err(format!(
                "Failed to start game picker thread: {err}"
            ))));
            return false;
        }
        true
    }

    pub fn add_manual_game_from_path(&mut self, path: PathBuf) {
        let manual_path = self.games_manual_path();
        let mut entries = load_manual_games(&manual_path).unwrap_or_default();
        let entry = ManualGameEntry::from_path(path);
        if upsert_manual_game(&mut entries, entry) {
            if let Err(err) = save_manual_games(&manual_path, &entries) {
                eprintln!("[games] failed to save {}: {err:#}", manual_path.display());
            } else {
                self.spawn_games_scan();
            }
        }
    }

    pub fn remove_manual_game(&mut self, id: &str) {
        let manual_path = self.games_manual_path();
        let mut entries = load_manual_games(&manual_path).unwrap_or_default();
        if remove_manual_game_entry(&mut entries, id)
            && let Err(err) = save_manual_games(&manual_path, &entries)
        {
            eprintln!("[games] failed to save {}: {err:#}", manual_path.display());
        }
        self.games_catalog
            .games
            .retain(|g| !g.id.eq_ignore_ascii_case(id));
        self.games_catalog
            .favorites
            .retain(|f| !f.eq_ignore_ascii_case(id));
        self.games_catalog
            .recents
            .retain(|r| !r.eq_ignore_ascii_case(id));
        if set_game_launch_args(&mut self.games_launch_args, id, "").unwrap_or(false)
            && let Ok(bytes) = serialize_game_args_json(&self.games_launch_args)
        {
            self.tile_saver
                .write_sync_batch(vec![(self.games_args_path(), Some(bytes))]);
        }
        self.persist_games_state();
    }

    /// Launches the native `IFileOpenDialog` EXE picker guarded by `game_dialog_open`,
    /// returning the selected path to the UI thread to write `games-overrides.txt` and
    /// trigger `spawn_games_scan()` cleanly.
    pub fn spawn_pick_game_target(&self, game: GameRecord) -> bool {
        if self
            .game_dialog_open
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return false;
        }
        let init_dir = {
            let f = PathBuf::from(&game.folder);
            if f.is_dir() {
                Some(f)
            } else {
                PathBuf::from(&game.path).parent().map(Path::to_path_buf)
            }
        };
        let flag = Arc::clone(&self.game_dialog_open);
        let tx = self.game_pick_tx.clone();
        let tx_abort = self.game_pick_tx.clone();
        let game_abort = Box::new(game.clone());
        if let Err(err) = thread::Builder::new()
            .name("slate-pick-game".to_string())
            .spawn(move || {
                let mut guard = DialogOpenGuard::new(flag, move || {
                    let _ = tx_abort.try_send(GamePickResult::OverrideTarget {
                        game: game_abort,
                        result: Err("Game target picker terminated unexpectedly".to_string()),
                    });
                });
                let title = format!("Select executable for {}", game.title);
                let result = pick_game_target_exe(init_dir.as_deref(), Some(&title))
                    .map_err(|e| format!("{e:#}"));
                guard.disarm();
                drop(guard);
                let _ = tx.try_send(GamePickResult::OverrideTarget {
                    game: Box::new(game),
                    result,
                });
            })
        {
            self.game_dialog_open.store(false, Ordering::Release);
            eprintln!("[games] failed to spawn target picker thread: {err}");
            return false;
        }
        true
    }

    /// Persists an exact-ID target executable override into `games-overrides.txt` on the UI
    /// thread and kicks off a single serialized `spawn_games_scan()`.
    pub fn apply_game_target_override(&mut self, game: &GameRecord, chosen: PathBuf) {
        let overrides_path = self.games_overrides_path();
        let work_dir = chosen
            .parent()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_default();
        let new_rule = format_game_override_rule(
            &game.id,
            &game.title,
            game.category,
            &chosen.to_string_lossy(),
            "",
            &work_dir,
        );
        let exact_prefix = format!("id:{} ", game.id).to_ascii_lowercase();
        let exact_prefix_pipe = format!("id:{}|", game.id).to_ascii_lowercase();
        let existing = fs::read_to_string(&overrides_path).unwrap_or_default();
        let mut lines: Vec<String> = existing
            .lines()
            .filter(|l| {
                let lower = l.trim().to_ascii_lowercase();
                !lower.starts_with(&exact_prefix) && !lower.starts_with(&exact_prefix_pipe)
            })
            .map(ToOwned::to_owned)
            .collect();
        lines.push(new_rule);
        let body = format!("{}\n", lines.join("\n"));
        match write_bytes_atomic(&overrides_path, body.as_bytes()) {
            Ok(()) => self.spawn_games_scan(),
            Err(err) => eprintln!(
                "[games] failed to write {}: {err:#}",
                overrides_path.display()
            ),
        }
    }

    fn build_game_scan_options(&self) -> GameScanOptions {
        let overrides_path = self.games_overrides_path();
        let favorites_path = self.games_favorites_path();
        let preferences_path = self.games_prefs_path();
        let recent_path = self.games_recent_path();

        let mut opts = GameScanOptions {
            data_dir: self.data_dir.clone(),
            cache_dir: self.cache_dir.clone(),
            icon_cache_dir: self.cache_dir.join("GameIcons"),
            overrides_path: Some(overrides_path.clone()),
            favorites_path: Some(favorites_path.clone()),
            preferences_path: Some(preferences_path.clone()),
            recent_path: Some(recent_path.clone()),
            manual_games_path: Some(self.games_manual_path()),
            favorite_limit: clamp_favorite_limit(self.cfg.game_favorite_limit),
            no_network: false,
            extract_icons: true,
            ..Default::default()
        };

        if let Some(skin_dir) = legacy_rainmeter_skin_dir() {
            let legacy = read_legacy_scan_settings(&skin_dir.join("@Resources"));
            if self.cfg.games_folder.is_empty()
                && let Some(gf) = legacy.games_folder
            {
                opts.games_root = gf;
            } else if !self.cfg.games_folder.is_empty() {
                opts.games_root = PathBuf::from(&self.cfg.games_folder);
            }
            opts.extra_game_roots = if self.cfg.extra_games_folders.is_empty() {
                legacy.extra_games_folders
            } else {
                self.cfg
                    .extra_games_folders
                    .iter()
                    .map(PathBuf::from)
                    .collect()
            };
            opts.excluded_drives = if self.cfg.games_excluded_drives.is_empty() {
                legacy.excluded_drives
            } else {
                self.cfg.games_excluded_drives.clone()
            };
            opts.xxmi_launcher = if self.cfg.xxmi_launcher.is_empty() {
                legacy.xxmi_launcher
            } else {
                Some(PathBuf::from(&self.cfg.xxmi_launcher))
            };
            seed_file_from_legacy_once(&skin_dir.join(r"Games\Overrides.txt"), &overrides_path);
            seed_file_from_legacy_once(&skin_dir.join(r"Games\Favorites.txt"), &favorites_path);
            seed_file_from_legacy_once(&skin_dir.join(r"Games\Preferences.txt"), &preferences_path);
            seed_file_from_legacy_once(&skin_dir.join(r"Games\Recent.txt"), &recent_path);
        } else {
            if !self.cfg.games_folder.is_empty() {
                opts.games_root = PathBuf::from(&self.cfg.games_folder);
            }
            if !self.cfg.extra_games_folders.is_empty() {
                opts.extra_game_roots = self
                    .cfg
                    .extra_games_folders
                    .iter()
                    .map(PathBuf::from)
                    .collect();
            }
            if !self.cfg.games_excluded_drives.is_empty() {
                opts.excluded_drives = self.cfg.games_excluded_drives.clone();
            }
            if !self.cfg.xxmi_launcher.is_empty() {
                opts.xxmi_launcher = Some(PathBuf::from(&self.cfg.xxmi_launcher));
            }
        }
        opts
    }

    pub fn spawn_games_scan(&mut self) {
        if self.games_scanning {
            self.games_rescan_pending = true;
            return;
        }
        self.games_scanning = true;
        self.games_rescan_pending = false;
        let opts = self.build_game_scan_options();
        let tx = self.games_scan_tx.clone();
        let saver = self.tile_saver.clone();
        if let Err(err) = thread::Builder::new()
            .name("slate-games-scan".to_string())
            .spawn(move || {
                saver.flush_sync();
                let mut guard = GamesScanGuard {
                    tx: Some(tx),
                    icon_cache_dir: opts.icon_cache_dir.clone(),
                };
                let report = scan_games(&opts).unwrap_or_else(|err| {
                    eprintln!("[games] scan failed: {err:#}");
                    GameScanReport {
                        games: Vec::new(),
                        platforms: Vec::new(),
                        favorites: Vec::new(),
                        recents: Vec::new(),
                        counts_by_source: BTreeMap::new(),
                        counts_by_category: BTreeMap::new(),
                        overrides_applied: 0,
                        icon_hits: 0,
                        icon_fallbacks: 0,
                        icon_cache_dir: opts.icon_cache_dir,
                        warnings: vec![format!("{err:#}")],
                        elapsed_ms: 0,
                    }
                });
                if let Some(tx) = guard.tx.take() {
                    let _ = tx.send(report);
                }
            })
        {
            self.games_scanning = false;
            eprintln!("[games] failed to spawn scan thread: {err}");
        }
    }
}

/// Reorders an Apps Hub tile (either pinned bar favorite rank or custom grid order),
/// persists off-thread via `AsyncFileSaver`, and notifies `CardId::Apps`.
pub fn reorder_app_tile(
    state: &Rc<RefCell<AppState>>,
    cx: &mut App,
    is_pinned: bool,
    visible_keys: &[String],
    from_key: &str,
    to_key: &str,
) {
    let changed = {
        let mut st = state.borrow_mut();
        let AppState {
            apps_catalog,
            apps_custom_order,
            ..
        } = &mut *st;
        let ok = apply_app_tile_reorder(
            apps_catalog,
            apps_custom_order,
            is_pinned,
            visible_keys,
            from_key,
            to_key,
        );
        if ok {
            let mut batch = Vec::with_capacity(2);
            if is_pinned {
                batch.push((st.apps_prefs_path(), Some(st.build_apps_prefs_bytes())));
            } else {
                batch.push((
                    st.apps_order_path(),
                    Some(serialize_order_file(&st.apps_custom_order).into_bytes()),
                ));
            }
            if let Some(cat_bytes) = st.build_apps_catalog_bytes() {
                batch.push((st.apps_catalog_path(), Some(cat_bytes)));
            }
            st.tile_saver.enqueue_and_spawn(batch, cx);
        }
        ok
    };
    if changed {
        notify_card(state, CardId::Apps, cx);
    }
}

/// Reorders a Game Hub tile (either pinned bar favorite IDs or custom grid order),
/// persists off-thread via `AsyncFileSaver`, and notifies `CardId::Games`.
pub fn reorder_game_tile(
    state: &Rc<RefCell<AppState>>,
    cx: &mut App,
    is_pinned: bool,
    visible_ids: &[String],
    from_id: &str,
    to_id: &str,
) {
    let changed = {
        let mut st = state.borrow_mut();
        let AppState {
            games_catalog,
            games_custom_order,
            ..
        } = &mut *st;
        let ok = apply_game_tile_reorder(
            games_catalog,
            games_custom_order,
            is_pinned,
            visible_ids,
            from_id,
            to_id,
        );
        if ok {
            let mut batch = Vec::with_capacity(2);
            if is_pinned {
                batch.push((
                    st.games_favorites_path(),
                    Some(st.build_games_favorites_bytes()),
                ));
            } else {
                batch.push((
                    st.games_order_path(),
                    Some(serialize_order_file(&st.games_custom_order).into_bytes()),
                ));
            }
            if let Some(cat_bytes) = st.build_games_catalog_bytes() {
                batch.push((st.games_catalog_path(), Some(cat_bytes)));
            }
            st.tile_saver.enqueue_and_spawn(batch, cx);
        }
        ok
    };
    if changed {
        notify_card(state, CardId::Games, cx);
    }
}

/// Reorders a Game Hub grid tile directly to `target_visible_index` inside the active
/// category/search `visible_ids` (used for cross-page drops onto `<` / `>` pagination controls),
/// persists off-thread via `AsyncFileSaver`, and notifies `CardId::Games`.
pub fn reorder_game_tile_to_index(
    state: &Rc<RefCell<AppState>>,
    cx: &mut App,
    visible_ids: &[String],
    from_id: &str,
    target_visible_index: usize,
) {
    let changed = {
        let mut st = state.borrow_mut();
        let AppState {
            games_catalog,
            games_custom_order,
            ..
        } = &mut *st;
        let ok = apply_game_tile_reorder_to_index(
            games_catalog,
            games_custom_order,
            visible_ids,
            from_id,
            target_visible_index,
        );
        if ok {
            let mut batch = Vec::with_capacity(2);
            batch.push((
                st.games_order_path(),
                Some(serialize_order_file(&st.games_custom_order).into_bytes()),
            ));
            if let Some(cat_bytes) = st.build_games_catalog_bytes() {
                batch.push((st.games_catalog_path(), Some(cat_bytes)));
            }
            st.tile_saver.enqueue_and_spawn(batch, cx);
        }
        ok
    };
    if changed {
        notify_card(state, CardId::Games, cx);
    }
}

/// Clears custom Apps Hub tile ordering, removes `Data\apps-order.txt` off-thread,
/// restores default ordering, and notifies `CardId::Apps`.
pub fn reset_apps_custom_order(state: &Rc<RefCell<AppState>>, cx: &mut App) {
    let changed = {
        let mut st = state.borrow_mut();
        let AppState {
            apps_catalog,
            apps_custom_order,
            ..
        } = &mut *st;
        let ok = clear_apps_custom_order(apps_catalog, apps_custom_order);
        if ok {
            let mut batch = vec![(st.apps_order_path(), None)];
            if let Some(cat_bytes) = st.build_apps_catalog_bytes() {
                batch.push((st.apps_catalog_path(), Some(cat_bytes)));
            }
            st.tile_saver.enqueue_and_spawn(batch, cx);
        }
        ok
    };
    if changed {
        notify_card(state, CardId::Apps, cx);
    }
}

/// Clears custom Game Hub tile ordering, removes `Data\games-order.txt` off-thread,
/// restores default `(category, title, id)` ordering, and notifies `CardId::Games`.
pub fn reset_games_custom_order(state: &Rc<RefCell<AppState>>, cx: &mut App) {
    let changed = {
        let mut st = state.borrow_mut();
        let AppState {
            games_catalog,
            games_custom_order,
            ..
        } = &mut *st;
        let ok = clear_games_custom_order(games_catalog, games_custom_order);
        if ok {
            let mut batch = vec![(st.games_order_path(), None)];
            if let Some(cat_bytes) = st.build_games_catalog_bytes() {
                batch.push((st.games_catalog_path(), Some(cat_bytes)));
            }
            st.tile_saver.enqueue_and_spawn(batch, cx);
        }
        ok
    };
    if changed {
        notify_card(state, CardId::Games, cx);
    }
}

/// Temporarily enables or disables keyboard focus (`WS_EX_NOACTIVATE`) on a card HWND.
pub fn set_card_keyboard_focus(state: &Rc<RefCell<AppState>>, card: CardId, enabled: bool) {
    let st = state.borrow();
    if let Some(pin) = st.pins.get(&card) {
        pin.set_keyboard_focus_enabled(enabled);
    }
}

/// Dismisses any open popup context menu without holding a `RefCell<AppState>` borrow.
pub fn dismiss_menu(state: &Rc<RefCell<AppState>>, cx: &mut App) {
    let menu = state.borrow().menu.clone();
    menu.dismiss(cx);
}

/// Syncs visible card windows' cached `gpui` `viewport_size` and `scale_factor` with their
/// actual Win32 HWND client rect. MUST be called outside any `RefCell<AppState>` borrow.
pub fn sync_all_viewports(state: &Rc<RefCell<AppState>>, cx: &mut App) {
    let handles: Vec<AnyWindowHandle> = {
        let st = state.borrow();
        st.windows
            .iter()
            .filter(|(id, _)| st.is_card_visible(**id))
            .map(|(_, h)| *h)
            .collect()
    };
    for handle in handles {
        let _ = handle.update(cx, |_, window, cx| {
            window.bounds_changed(cx);
        });
    }
}

/// Notifies all visible cards without holding a `RefCell<AppState>` borrow during updates.
pub fn notify_all_cards(state: &Rc<RefCell<AppState>>, cx: &mut App) {
    let ids: Vec<_> = {
        let st = state.borrow();
        let vis = |id: CardId, id_opt: Option<gpui::EntityId>| st.is_card_visible(id).then_some(id_opt).flatten();
        vec![
            vis(CardId::System, st.system_view.as_ref().map(|e| e.entity_id())),
            vis(CardId::Disks, st.disks_view.as_ref().map(|e| e.entity_id())),
            vis(CardId::Network, st.network_view.as_ref().map(|e| e.entity_id())),
            vis(CardId::Battery, st.battery_view.as_ref().map(|e| e.entity_id())),
            vis(CardId::Visualizer, st.visualizer_view.as_ref().map(|e| e.entity_id())),
            vis(CardId::NowPlaying, st.now_playing_view.as_ref().map(|e| e.entity_id())),
            vis(CardId::Notes, st.notes_view.as_ref().map(|e| e.entity_id())),
            vis(CardId::Apps, st.apps_view.as_ref().map(|e| e.entity_id())),
            vis(CardId::Games, st.games_view.as_ref().map(|e| e.entity_id())),
        ]
    };
    for id in ids.into_iter().flatten() {
        cx.notify(id);
    }
}

/// Notifies a single visible card without holding a `RefCell<AppState>` borrow during the update.
pub fn notify_card(state: &Rc<RefCell<AppState>>, card: CardId, cx: &mut App) {
    let entity_opt = {
        let st = state.borrow();
        if !st.is_card_visible(card) {
            return;
        }
        match card {
            CardId::System => st.system_view.as_ref().map(|e| e.entity_id()),
            CardId::Disks => st.disks_view.as_ref().map(|e| e.entity_id()),
            CardId::Network => st.network_view.as_ref().map(|e| e.entity_id()),
            CardId::Battery => st.battery_view.as_ref().map(|e| e.entity_id()),
            CardId::Visualizer => st.visualizer_view.as_ref().map(|e| e.entity_id()),
            CardId::NowPlaying => st.now_playing_view.as_ref().map(|e| e.entity_id()),
            CardId::Notes => st.notes_view.as_ref().map(|e| e.entity_id()),
            CardId::Apps => st.apps_view.as_ref().map(|e| e.entity_id()),
            CardId::Games => st.games_view.as_ref().map(|e| e.entity_id()),
        }
    };
    if let Some(entity_id) = entity_opt {
        cx.notify(entity_id);
    }
}

/// Refreshes all visible cards cleanly when uncovering from single-monitor fullscreen:
/// snaps stat card bars to current live telemetry (no stale tweens) and repaints all visible cards.
pub fn refresh_cards_after_uncover(state: &Rc<RefCell<AppState>>, cx: &mut App) {
    let (sys_v, disks_v, net_v, batt_v, other_ids) = {
        let st = state.borrow();
        let vis = |id: CardId, id_opt: Option<gpui::EntityId>| {
            st.is_card_visible(id).then_some(id_opt).flatten()
        };
        (
            st.is_card_visible(CardId::System)
                .then(|| st.system_view.clone())
                .flatten(),
            st.is_card_visible(CardId::Disks)
                .then(|| st.disks_view.clone())
                .flatten(),
            st.is_card_visible(CardId::Network)
                .then(|| st.network_view.clone())
                .flatten(),
            st.is_card_visible(CardId::Battery)
                .then(|| st.battery_view.clone())
                .flatten(),
            vec![
                vis(CardId::Visualizer, st.visualizer_view.as_ref().map(|e| e.entity_id())),
                vis(CardId::NowPlaying, st.now_playing_view.as_ref().map(|e| e.entity_id())),
                vis(CardId::Notes, st.notes_view.as_ref().map(|e| e.entity_id())),
                vis(CardId::Apps, st.apps_view.as_ref().map(|e| e.entity_id())),
                vis(CardId::Games, st.games_view.as_ref().map(|e| e.entity_id())),
            ],
        )
    };
    if let Some(v) = sys_v {
        v.update(cx, |view, cx| view.refresh_after_uncover(cx));
    }
    if let Some(v) = disks_v {
        v.update(cx, |view, cx| view.refresh_after_uncover(cx));
    }
    if let Some(v) = net_v {
        v.update(cx, |view, cx| view.refresh_after_uncover(cx));
    }
    if let Some(v) = batt_v {
        v.update(cx, |view, cx| view.refresh_after_uncover(cx));
    }
    for id in other_ids.into_iter().flatten() {
        cx.notify(id);
    }
}

/// Narrow notification targets computed when diffing two `Config` values in `mutate_config`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigChangeTargets {
    pub layout_changed: bool,
    pub global_changed: bool,
    pub hotkeys_changed: bool,
    pub profiles_changed: bool,
    pub cards: Vec<CardId>,
}

/// Computes the minimal set of cards (or global/layout refresh) required for a `Config` mutation.
pub fn config_change_targets(before: &Config, after: &Config) -> ConfigChangeTargets {
    let hotkeys_changed = before.hotkey_toggle_hud != after.hotkey_toggle_hud
        || before.hotkey_toggle_privacy != after.hotkey_toggle_privacy
        || before.hotkey_reload_layout != after.hotkey_reload_layout
        || before.hotkey_open_settings != after.hotkey_open_settings
        || before.hotkey_quick_note != after.hotkey_quick_note
        || before.hotkey_cycle_profile != after.hotkey_cycle_profile;

    let profiles_changed =
        before.profiles != after.profiles || before.active_profile != after.active_profile;

    let layout_changed = before.ui_scale != after.ui_scale
        || before.layout_placement != after.layout_placement
        || before.layout_wrap != after.layout_wrap
        || before.layout_move_on_maximized != after.layout_move_on_maximized
        || before.layout_external_id != after.layout_external_id
        || before.layout_laptop_id != after.layout_laptop_id
        || before.layout_target_id != after.layout_target_id
        || before.sys_history != after.sys_history
        || before.net_history != after.net_history
        || before.net_ping_enabled != after.net_ping_enabled
        || before.disk_drives != after.disk_drives
        || before.stat_card_style != after.stat_card_style
        || before.media_compact_idle != after.media_compact_idle
        || before.show_system != after.show_system
        || before.show_disks != after.show_disks
        || before.show_network != after.show_network
        || before.show_battery != after.show_battery
        || before.show_now_playing != after.show_now_playing
        || before.show_visualizer != after.show_visualizer
        || before.show_apps != after.show_apps
        || before.show_games != after.show_games
        || before.show_notes != after.show_notes
        || before.visualizer_auto_hide != after.visualizer_auto_hide;

    let global_changed = before.theme != after.theme
        || before.opacity_preset != after.opacity_preset
        || before.custom_accent_hex != after.custom_accent_hex
        || before.card_opacity_override != after.card_opacity_override
        || before.card_corner_radius != after.card_corner_radius
        || (before.text_scale - after.text_scale).abs() > 1e-4
        || before.secondary_contrast != after.secondary_contrast
        || before.tabular_numbers != after.tabular_numbers
        || before.ui_animations != after.ui_animations
        || before.privacy_mode != after.privacy_mode;

    let mut cards = Vec::new();
    if !layout_changed && !global_changed {
        let sys_changed = before.sys_sensor_provider != after.sys_sensor_provider
            || before.sys_external_sensors_enabled != after.sys_external_sensors_enabled
            || before.sys_lhm_enabled != after.sys_lhm_enabled
            || before.sys_gpu_battery_saver != after.sys_gpu_battery_saver
            || before.lhm_endpoint != after.lhm_endpoint
            || before.warning_colors_enabled != after.warning_colors_enabled
            || before.temp_warn_c != after.temp_warn_c
            || before.temp_crit_c != after.temp_crit_c;
        if sys_changed {
            cards.push(CardId::System);
        }

        let disks_changed = before.disk_display_mode != after.disk_display_mode
            || before.disk_binary_units != after.disk_binary_units
            || before.disk_io_scale != after.disk_io_scale
            || before.disk_activity_max_bps != after.disk_activity_max_bps
            || before.warning_colors_enabled != after.warning_colors_enabled
            || before.disk_warn_pct != after.disk_warn_pct
            || before.disk_crit_pct != after.disk_crit_pct;
        if disks_changed {
            cards.push(CardId::Disks);
        }

        let net_changed = before.disk_binary_units != after.disk_binary_units
            || before.net_traffic_scale != after.net_traffic_scale
            || before.net_max_download_bps != after.net_max_download_bps
            || before.net_max_upload_bps != after.net_max_upload_bps
            || before.net_ping_host != after.net_ping_host
            || before.net_ping_custom_host != after.net_ping_custom_host
            || before.net_custom_dns != after.net_custom_dns;
        if net_changed {
            cards.push(CardId::Network);
        }

        let np_changed = before.media_cover_accent != after.media_cover_accent
            || before.media_launch_target != after.media_launch_target;
        if np_changed {
            cards.push(CardId::NowPlaying);
        }

        let vis_changed = before.media_cover_accent != after.media_cover_accent
            || before.visualizer_style != after.visualizer_style
            || before.visualizer_bar_count != after.visualizer_bar_count
            || (before.visualizer_sensitivity - after.visualizer_sensitivity).abs() > 1e-4
            || before.visualizer_decay != after.visualizer_decay;
        if vis_changed {
            cards.push(CardId::Visualizer);
        }

        let apps_changed = before.apps_source_mode != after.apps_source_mode
            || before.apps_include_store != after.apps_include_store
            || before.apps_auto_import != after.apps_auto_import
            || before.desktop_tidy != after.desktop_tidy;
        if apps_changed {
            cards.push(CardId::Apps);
        }

        let games_changed = before.game_favorite_limit != after.game_favorite_limit
            || before.games_folder != after.games_folder
            || before.extra_games_folders != after.extra_games_folders
            || before.games_excluded_drives != after.games_excluded_drives
            || before.xxmi_launcher != after.xxmi_launcher;
        if games_changed {
            cards.push(CardId::Games);
        }

        if before.daily_reset_hour != after.daily_reset_hour {
            cards.push(CardId::Notes);
        }
    }

    ConfigChangeTargets {
        layout_changed,
        global_changed,
        hotkeys_changed,
        profiles_changed,
        cards,
    }
}

/// Triggers a Win32 global hotkey registration sync for the current `Config`.
pub fn sync_hotkeys(state: &Rc<RefCell<AppState>>) {
    state.borrow().sync_hotkeys();
}

/// Sets the master `hud_hidden` state, cleanly parking all 9 cards + background telemetry/media/
/// visualizer workers at 0% idle when hidden and restoring/re-pinning everything when shown.
pub fn set_hud_hidden(state: &Rc<RefCell<AppState>>, hidden: bool, cx: &mut App) {
    if state.borrow().hud_hidden == hidden {
        return;
    }

    if hidden {
        dismiss_menu(state, cx);
        let (worker_tx, worker_cfg) = {
            let mut st = state.borrow_mut();
            let prev_mask = effective_visibility_mask(&st.cfg, st.hud_hidden);
            st.hud_hidden = true;
            st.hud_hidden_atomic.store(true, Ordering::Release);
            let _ = st.apply_layout();
            st.sync_visibility_mask(prev_mask);
            st.tray.set_hud_hidden(true);
            (st.worker_tx.clone(), st.cfg.clone())
        };
        let _ = worker_tx.try_send(WorkerCommand::UpdateConfig(Box::new(worker_cfg)));
        reset_visualizer_if_hidden(state, cx);
        notify_settings(state, cx);
    } else {
        let (has_monitors, worker_tx, worker_cfg) = {
            let mut st = state.borrow_mut();
            st.hud_hidden = false;
            st.hud_hidden_atomic.store(false, Ordering::Release);
            st.tray.set_hud_hidden(false);
            st.sync_visibility_mask(CardVisibilityMask::from_bits(0));
            st.sync_ping_worker(None);
            let _ = st.apply_layout();
            (!st.monitors.is_empty(), st.worker_tx.clone(), st.cfg.clone())
        };
        let _ = worker_tx.try_send(WorkerCommand::UpdateConfig(Box::new(worker_cfg)));
        if has_monitors {
            let _ = repin_all_widgets("hud_shown");
        }
        sync_all_viewports(state, cx);
        refresh_cards_after_uncover(state, cx);
        notify_settings(state, cx);
    }
}

/// Toggles master HUD visibility (used by both the tray menu item and `HotkeyAction::ToggleHud`).
pub fn toggle_hud_visibility(state: &Rc<RefCell<AppState>>, cx: &mut App) {
    let next = !state.borrow().hud_hidden;
    set_hud_hidden(state, next, cx);
}

/// Shared Reload Layout path reused by Tray, Global Hotkey, and Settings.
pub fn reload_layout_shell(state: &Rc<RefCell<AppState>>, reason: &str, cx: &mut App) {
    let hud_hidden = state.borrow().hud_hidden;
    if !hud_hidden {
        let _ = repin_all_widgets(reason);
    }
    state.borrow().probe.request_refresh();
    let uncovered = state.borrow_mut().apply_layout();
    if !hud_hidden {
        sync_all_viewports(state, cx);
        if uncovered {
            refresh_cards_after_uncover(state, cx);
        } else {
            notify_all_cards(state, cx);
        }
    }
    notify_settings(state, cx);
}

/// Flushes any debounced `config.toml` write off-thread (e.g., on slider release or Settings close).
pub fn flush_pending_config_save(state: &Rc<RefCell<AppState>>, cx: &mut App) {
    let mut st = state.borrow_mut();
    if st.config_save_pending {
        st.spawn_save_config_async(cx);
    }
}

/// Applies a config mutation, persists atomically off-thread, notifies worker, updates tray/layout,
/// syncs viewports, and repaints only the affected card(s) (or all 9 for global/layout edits).
pub fn mutate_config(
    state: &Rc<RefCell<AppState>>,
    cx: &mut App,
    mutate: impl FnOnce(&mut Config),
) {
    mutate_config_impl(state, cx, false, mutate);
}

/// Like `mutate_config`, but debounces `config.toml` persistence (250 ms or pointer release via
/// `flush_pending_config_save`) so continuous slider drags keep live UI preview smooth with zero
/// synchronous `sync_all()` stalls on the GPUI UI thread.
pub fn mutate_config_deferred_save(
    state: &Rc<RefCell<AppState>>,
    cx: &mut App,
    mutate: impl FnOnce(&mut Config),
) {
    mutate_config_impl(state, cx, true, mutate);
}

/// Resets `VisualizerCardView`'s peaks/levels/caps whenever Visualizer is hidden or suspended
/// (or when style leaves `PeakCaps`), without holding a `RefCell<AppState>` borrow across update.
pub fn reset_visualizer_if_hidden(state: &Rc<RefCell<AppState>>, cx: &mut App) {
    let (vis_v, full_hidden, clear_peaks) = {
        let mut st = state.borrow_mut();
        let hidden = st.hud_hidden
            || st.headless_hidden
            || !st.cfg.show_visualizer
            || st.visualizer_hidden
            || st.visualizer.mode == VisualizerMode::Suspended;
        let no_caps = st.cfg.visualizer_style != VisualizerStyle::PeakCaps;
        if hidden || no_caps {
            st.vis_caps_active = false;
            (st.visualizer_view.clone(), hidden, !hidden && no_caps)
        } else {
            (None, false, false)
        }
    };
    if let Some(v) = vis_v {
        v.update(cx, |view, _| {
            if full_hidden {
                view.reset_hidden_state();
            } else if clear_peaks {
                view.reset_peaks();
            }
        });
    }
}

fn apps_scan_config_changed(before: &Config, after: &Config) -> bool {
    before.apps_source_mode != after.apps_source_mode
        || before.apps_include_store != after.apps_include_store
        || (!before.apps_auto_import && after.apps_auto_import)
}

fn games_scan_config_changed(before: &Config, after: &Config) -> bool {
    before.games_folder != after.games_folder
        || before.extra_games_folders != after.extra_games_folders
        || before.games_excluded_drives != after.games_excluded_drives
        || before.xxmi_launcher != after.xxmi_launcher
}

fn retarget_stat_bars(
    state: &Rc<RefCell<AppState>>,
    disks_retarget: bool,
    net_retarget: bool,
    cx: &mut App,
) {
    let (disks_v, net_v) = {
        let st = state.borrow();
        (
            (disks_retarget && st.is_card_visible(CardId::Disks))
                .then(|| st.disks_view.clone())
                .flatten(),
            (net_retarget && st.is_card_visible(CardId::Network))
                .then(|| st.network_view.clone())
                .flatten(),
        )
    };
    if let Some(v) = disks_v {
        v.update(cx, |view, cx| view.on_scale_config_changed(cx));
    }
    if let Some(v) = net_v {
        v.update(cx, |view, cx| view.on_scale_config_changed(cx));
    }
}

fn mutate_config_impl(
    state: &Rc<RefCell<AppState>>,
    cx: &mut App,
    defer_save: bool,
    mutate: impl FnOnce(&mut Config),
) {
    let Some((
        targets,
        worker_cfg,
        uncovered,
        deferred_gen,
        disks_retarget,
        net_retarget,
        vis_reset_needed,
    )) = ({
        let mut st = state.borrow_mut();
        let before = st.cfg.clone();
        mutate(&mut st.cfg);
        st.cfg = st.cfg.clone().normalized();
        if profile_bundled_fields_changed(&before, &st.cfg) || before.profiles != st.cfg.profiles {
            st.cfg.sync_active_profile_match();
        }
        if st.cfg == before {
            None
        } else {
            let prev_mask = effective_visibility_mask(&before, st.hud_hidden);
            if before.daily_reset_hour != st.cfg.daily_reset_hour {
                let hour = st.cfg.daily_reset_hour;
                st.notes_store.set_reset_hour(hour);
            }
            let deferred_gen = if defer_save {
                st.config_save_pending = true;
                Some(st.config_save_gen.fetch_add(1, Ordering::AcqRel) + 1)
            } else {
                st.spawn_save_config_async(cx);
                None
            };

            let mut targets = config_change_targets(&before, &st.cfg);

            if before.privacy_mode != st.cfg.privacy_mode {
                st.tray.set_privacy_mode(st.cfg.privacy_mode);
            }
            if targets.hotkeys_changed {
                st.sync_hotkeys();
            }
            if targets.profiles_changed {
                st.sync_tray_profiles();
            }
            if before.visualizer_decay != st.cfg.visualizer_decay {
                st.vis_engine.set_decay(st.cfg.visualizer_decay);
            }
            if before.visualizer_battery_saver != st.cfg.visualizer_battery_saver {
                let on_battery = st.battery.has_battery && !st.battery.on_ac;
                st.vis_engine
                    .set_power_state(on_battery, st.cfg.visualizer_battery_saver);
            }
            if before.telemetry_poll_ms != st.cfg.telemetry_poll_ms {
                st.telemetry_poll_ms_atomic
                    .store(st.cfg.telemetry_poll_ms, Ordering::Release);
            }
            if before.slow_poll_on_battery != st.cfg.slow_poll_on_battery {
                st.slow_poll_on_battery_atomic
                    .store(st.cfg.slow_poll_on_battery, Ordering::Release);
            }
            let next_channel = st.cfg.update_channel;
            if before.update_channel != next_channel
                && st
                    .updater
                    .on_channel_changed(before.update_channel, next_channel)
                && let Some(item) = st.updater.cache_save_entry()
            {
                st.tile_saver.enqueue_and_spawn(vec![item], cx);
            }
            st.sync_visibility_mask(prev_mask);
            st.sync_ping_worker(Some(before.effective_ping_host()));

            let vis_style_left_peaks = before.visualizer_style == VisualizerStyle::PeakCaps
                && st.cfg.visualizer_style != VisualizerStyle::PeakCaps;
            if vis_style_left_peaks && st.vis_caps_active {
                st.vis_caps_active = false;
                if st.cfg.visualizer_auto_hide {
                    targets.layout_changed = true;
                }
            }

            if apps_scan_config_changed(&before, &st.cfg) {
                st.spawn_apps_scan();
            }
            if games_scan_config_changed(&before, &st.cfg) {
                st.spawn_games_scan();
            }

            let disks_retarget = before.disk_io_scale != st.cfg.disk_io_scale
                || before.disk_activity_max_bps != st.cfg.disk_activity_max_bps;
            let net_retarget = before.net_traffic_scale != st.cfg.net_traffic_scale
                || before.net_max_download_bps != st.cfg.net_max_download_bps
                || before.net_max_upload_bps != st.cfg.net_max_upload_bps;

            let uncovered = if targets.layout_changed {
                st.apply_layout()
            } else {
                false
            };
            st.update_net_peaks();
            let vis_reset_needed =
                vis_style_left_peaks || !st.cfg.show_visualizer || st.visualizer_hidden;
            Some((
                targets,
                st.cfg.clone(),
                uncovered,
                deferred_gen,
                disks_retarget,
                net_retarget,
                vis_reset_needed,
            ))
        }
    }) else {
        return;
    };

    if let Some(target_gen) = deferred_gen {
        let st_save = Rc::clone(state);
        cx.spawn(async move |cx: &mut AsyncApp| {
            cx.background_executor()
                .timer(CONFIG_SAVE_DEBOUNCE)
                .await;
            cx.update(|cx| {
                let mut st = st_save.borrow_mut();
                if st.config_save_pending
                    && st.config_save_gen.load(Ordering::Acquire) == target_gen
                {
                    st.spawn_save_config_async(cx);
                }
            });
        })
        .detach();
    }

    let worker_tx = state.borrow().worker_tx.clone();
    let _ = worker_tx.try_send(WorkerCommand::UpdateConfig(Box::new(worker_cfg)));

    if vis_reset_needed {
        reset_visualizer_if_hidden(state, cx);
    }

    if targets.layout_changed {
        sync_all_viewports(state, cx);
        if uncovered {
            refresh_cards_after_uncover(state, cx);
        } else {
            retarget_stat_bars(state, disks_retarget, net_retarget, cx);
            notify_all_cards(state, cx);
        }
    } else if targets.global_changed {
        retarget_stat_bars(state, disks_retarget, net_retarget, cx);
        notify_all_cards(state, cx);
    } else {
        retarget_stat_bars(state, disks_retarget, net_retarget, cx);
        for card in targets.cards {
            if (card == CardId::Disks && disks_retarget)
                || (card == CardId::Network && net_retarget)
            {
                continue;
            }
            notify_card(state, card, cx);
        }
    }
    notify_settings(state, cx);
    notify_quick_note(state, cx);
}

pub fn apply_desktop_tidy_async(enabled: bool) {
    let _ = thread::Builder::new()
        .name("slate-desktop-tidy".to_string())
        .spawn(move || {
            if let Err(err) =
                apply_desktop_tidy(enabled, default_desktop_dir().as_deref(), None, true)
            {
                eprintln!("[desktop-tidy] apply({enabled}) failed: {err:#}");
            }
        });
}

fn apply_config_replacement_internal(
    state: &Rc<RefCell<AppState>>,
    next_cfg: Config,
    persist_and_notify_worker: bool,
    cx: &mut App,
) {
    let (worker_cfg, tidy_changed, tidy_next, uncovered, disks_retarget, net_retarget) = {
        let mut st = state.borrow_mut();
        let before = st.cfg.clone();
        let prev_mask = effective_visibility_mask(&before, st.hud_hidden);
        st.cfg = next_cfg.normalized();
        st.cfg.sync_active_profile_match();
        let reset_hour = st.cfg.daily_reset_hour;
        let privacy = st.cfg.privacy_mode;
        let decay = st.cfg.visualizer_decay;
        st.telemetry_poll_ms_atomic
            .store(st.cfg.telemetry_poll_ms, Ordering::Release);
        st.slow_poll_on_battery_atomic
            .store(st.cfg.slow_poll_on_battery, Ordering::Release);
        let next_channel = st.cfg.update_channel;
        if before.update_channel != next_channel
            && st
                .updater
                .on_channel_changed(before.update_channel, next_channel)
            && let Some(item) = st.updater.cache_save_entry()
        {
            st.tile_saver.enqueue_and_spawn(vec![item], cx);
        }
        st.sync_visibility_mask(prev_mask);
        st.sync_ping_worker(Some(before.effective_ping_host()));
        st.notes_store.set_reset_hour(reset_hour);
        if persist_and_notify_worker {
            st.spawn_save_config_async(cx);
        }
        st.tray.set_privacy_mode(privacy);
        st.sync_tray_profiles();
        st.sync_hotkeys();
        st.vis_engine.set_decay(decay);
        let on_battery = st.battery.has_battery && !st.battery.on_ac;
        st.vis_engine
            .set_power_state(on_battery, st.cfg.visualizer_battery_saver);
        if st.cfg.visualizer_style != VisualizerStyle::PeakCaps {
            st.vis_caps_active = false;
        }
        if apps_scan_config_changed(&before, &st.cfg) {
            st.spawn_apps_scan();
        }
        if games_scan_config_changed(&before, &st.cfg) {
            st.spawn_games_scan();
        }
        let uncovered = st.apply_layout();
        st.update_net_peaks();
        let disks_retarget = before.disk_io_scale != st.cfg.disk_io_scale
            || before.disk_activity_max_bps != st.cfg.disk_activity_max_bps;
        let net_retarget = before.net_traffic_scale != st.cfg.net_traffic_scale
            || before.net_max_download_bps != st.cfg.net_max_download_bps
            || before.net_max_upload_bps != st.cfg.net_max_upload_bps;
        (
            st.cfg.clone(),
            before.desktop_tidy != st.cfg.desktop_tidy,
            st.cfg.desktop_tidy,
            uncovered,
            disks_retarget,
            net_retarget,
        )
    };

    if persist_and_notify_worker {
        let worker_tx = state.borrow().worker_tx.clone();
        let _ = worker_tx.try_send(WorkerCommand::UpdateConfig(Box::new(worker_cfg)));
    }

    if tidy_changed {
        apply_desktop_tidy_async(tidy_next);
    }
    reset_visualizer_if_hidden(state, cx);
    sync_all_viewports(state, cx);
    if uncovered {
        refresh_cards_after_uncover(state, cx);
    } else {
        retarget_stat_bars(state, disks_retarget, net_retarget, cx);
        notify_all_cards(state, cx);
    }
    refresh_all_settings_inputs(state, cx);
    notify_settings(state, cx);
    notify_quick_note(state, cx);
}

/// Replaces live `AppState` config with a normalized `Config` (used by Factory Reset
/// and JSON import), persists atomically off-thread, syncs tray/audio/notes/polling/layout,
/// and repaints all 9 cards live.
pub fn apply_config_replacement(
    state: &Rc<RefCell<AppState>>,
    next_cfg: Config,
    cx: &mut App,
) {
    apply_config_replacement_internal(state, next_cfg, true, cx);
}

/// Applies an externally hot-reloaded `config.toml` snapshot through the shared replacement
/// pipeline while skipping disk save and worker echo.
pub fn apply_hot_reloaded_config(
    state: &Rc<RefCell<AppState>>,
    next_cfg: Config,
    cx: &mut App,
) {
    apply_config_replacement_internal(state, next_cfg, false, cx);
}

/// Resets `config.toml` to `Config::default()`, syncs tray/audio/notes/layout, and repaints
/// all 9 cards live while preserving Tasks, pinned Apps/Games, and icon caches.
pub fn reset_config_to_defaults(state: &Rc<RefCell<AppState>>, cx: &mut App) {
    apply_config_replacement(state, Config::default(), cx);
}

pub fn toggle_desktop_tidy(state: &Rc<RefCell<AppState>>, cx: &mut App) {
    let next = !state.borrow().cfg.desktop_tidy;
    mutate_config(state, cx, |c| c.desktop_tidy = next);
    apply_desktop_tidy_async(next);
}

pub fn toggle_apps_auto_import(state: &Rc<RefCell<AppState>>, cx: &mut App) {
    let next = !state.borrow().cfg.apps_auto_import;
    mutate_config(state, cx, |c| c.apps_auto_import = next);
}

/// Opens the standard shared suite context menu + card-specific extras.
pub fn open_suite_menu(state: &Rc<RefCell<AppState>>, extras: Vec<MenuItem>, cx: &mut App) {
    let (ui_scale, active_opacity, placement, target_id, monitors, colors, scale, menu) = {
        let st = state.borrow();
        (
            st.cfg.ui_scale,
            st.cfg
                .card_opacity_override
                .is_none()
                .then_some(st.cfg.opacity_preset),
            st.cfg.layout_placement,
            st.cfg.layout_target_id.clone(),
            st.monitors.clone(),
            st.colors(),
            st.ui_scale(),
            st.menu.clone(),
        )
    };

    let st_s = Rc::clone(state);
    let st_o = Rc::clone(state);
    let st_p = Rc::clone(state);
    let st_spec = Rc::clone(state);
    let mut items = suite_menu_prefix(
        ui_scale,
        active_opacity,
        placement,
        &monitors,
        &target_id,
        move |next_scale, cx| mutate_config(&st_s, cx, |c| c.ui_scale = next_scale),
        move |next_op, cx| {
            mutate_config(&st_o, cx, |c| {
                c.opacity_preset = next_op;
                c.card_opacity_override = None;
            })
        },
        move |next_pl, cx| mutate_config(&st_p, cx, |c| c.layout_placement = next_pl),
        move |next_target_id, cx| {
            mutate_config(&st_spec, cx, |c| {
                c.layout_placement = LayoutPlacement::Specific;
                c.layout_target_id = next_target_id;
            });
        },
    );
    if !extras.is_empty() {
        items.push(MenuItem::separator());
        items.extend(extras);
    }
    let st_settings = Rc::clone(state);
    items.push(MenuItem::separator());
    items.push(MenuItem::action("Open Settings...", false, move |cx| {
        open_settings_window(&st_settings, cx);
    }));
    menu.open(items, colors, scale, cx);
}

/// Opens the 9-theme picker menu via the shared popup window.
pub fn open_theme_picker(state: &Rc<RefCell<AppState>>, cx: &mut App) {
    let (current, colors, scale, menu) = {
        let st = state.borrow();
        (st.cfg.theme, st.colors(), st.ui_scale(), st.menu.clone())
    };
    let items: Vec<MenuItem> = ThemeId::ALL
        .iter()
        .map(|&id| {
            let st = Rc::clone(state);
            MenuItem::action(id.display_name(), id == current, move |cx| {
                mutate_config(&st, cx, |c| c.theme = id);
            })
        })
        .collect();
    menu.open(items, colors, scale, cx);
}

fn truncate_chars(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        let mut out: String = s.chars().take(max.saturating_sub(1)).collect();
        out.push('\u{2026}');
        out
    }
}

/// Opens the Player Picker popup listing active SMTC sessions truncated to 30 chars,
/// `* ` active, `[Locked]`, `Lock`/`Unlock`, and `Automatic (reset)`.
pub fn open_player_picker(state: &Rc<RefCell<AppState>>, cx: &mut App) {
    let (sessions, locked, colors, scale, menu) = {
        let st = state.borrow();
        (
            st.media.sessions.clone(),
            st.media.locked,
            st.colors(),
            st.ui_scale(),
            st.menu.clone(),
        )
    };

    let mut items = Vec::new();
    for sess in &sessions {
        let prefix = if sess.is_current { "* " } else { "  " };
        let lock_tag = if sess.is_current && locked {
            " [Locked]"
        } else {
            ""
        };
        let label = format!("{prefix}{}{lock_tag}", truncate_chars(&sess.friendly_name, 30));
        let st = Rc::clone(state);
        let id = sess.id.clone();
        items.push(MenuItem::action(label, sess.is_current, move |_| {
            st.borrow()
                .media_engine
                .send_command(MediaCommand::SelectPlayer(id.clone()));
        }));
    }
    if !items.is_empty() {
        items.push(MenuItem::separator());
    }
    {
        let st = Rc::clone(state);
        items.push(MenuItem::action(
            if locked { "Unlock player" } else { "Lock player" },
            locked,
            move |_| {
                st.borrow()
                    .media_engine
                    .send_command(MediaCommand::ToggleLockPlayer);
            },
        ));
    }
    {
        let st = Rc::clone(state);
        items.push(MenuItem::action("Automatic (reset)", false, move |_| {
            st.borrow()
                .media_engine
                .send_command(MediaCommand::ResetPlayer);
        }));
    }

    menu.open(items, colors, scale, cx);
}

/// Opens the DNS preset + custom DNS picker popup (`Automatic DHCP`, presets, custom entries, `Add custom DNS...`).
pub fn open_dns_picker(state: &Rc<RefCell<AppState>>, cx: &mut App) {
    let (dns_mode, dns_servers, custom_dns, colors, scale, menu, net_view) = {
        let st = state.borrow();
        (
            st.network.dns.mode,
            st.network.dns.servers.clone(),
            st.cfg.net_custom_dns.clone(),
            st.colors(),
            st.ui_scale(),
            st.menu.clone(),
            st.network_view.clone(),
        )
    };
    let mut items: Vec<MenuItem> = DNS_PRESETS
        .iter()
        .map(|preset| {
            let label = match preset.primary {
                Some(ip) => format!("{} ({ip})", preset.name),
                None => preset.name.to_string(),
            };
            let active = if preset.mode == "dhcp" {
                dns_mode == slate_core::DnsMode::Dhcp
            } else {
                dns_servers.iter().any(|s| {
                    preset.primary.is_some_and(|p| s.eq_ignore_ascii_case(p))
                        || preset.secondary.is_some_and(|p| s.eq_ignore_ascii_case(p))
                })
            };
            let st = Rc::clone(state);
            MenuItem::action(label, active, move |cx| {
                st.borrow_mut().spawn_dns_apply(preset);
                notify_card(&st, CardId::Network, cx);
            })
        })
        .collect();

    if !custom_dns.is_empty() {
        items.push(MenuItem::separator());
        for entry in &custom_dns {
            let active = dns_servers.iter().any(|s| {
                s.eq_ignore_ascii_case(&entry.primary)
                    || entry
                        .secondary
                        .as_deref()
                        .is_some_and(|sec| s.eq_ignore_ascii_case(sec))
            });
            let st_apply = Rc::clone(state);
            let e_apply = entry.clone();
            items.push(MenuItem::action(
                format!("{} ({})", entry.name, entry.primary),
                active,
                move |cx| {
                    st_apply.borrow_mut().spawn_custom_dns_apply(
                        &e_apply.name,
                        "static",
                        Some(e_apply.primary.as_str()),
                        e_apply.secondary.as_deref(),
                    );
                    notify_card(&st_apply, CardId::Network, cx);
                },
            ));
        }
        for entry in &custom_dns {
            let st_rm = Rc::clone(state);
            let name_rm = entry.name.clone();
            items.push(MenuItem::action(
                format!("Remove: {}", entry.name),
                false,
                move |cx| {
                    mutate_config(&st_rm, cx, |c| {
                        c.net_custom_dns
                            .retain(|x| !x.name.eq_ignore_ascii_case(&name_rm));
                    });
                },
            ));
        }
    }

    items.push(MenuItem::separator());
    items.push(MenuItem::action("Add custom DNS...", false, move |cx| {
        if let Some(v) = &net_view {
            v.update(cx, |view, cx| {
                view.open_custom_dns_input(cx);
            });
        }
    }));

    menu.open(items, colors, scale, cx);
}

/// Opens the reset / open-log popup menu for Disks or Network `S/D` counters.
pub fn open_usage_menu(state: &Rc<RefCell<AppState>>, scope: UsageScope, cx: &mut App) {
    let (colors, scale, menu, tx1, tx2, csv_path) = {
        let st = state.borrow();
        let path = match scope {
            UsageScope::Disk => st.disk_csv_path(),
            UsageScope::Net => st.net_csv_path(),
        };
        (
            st.colors(),
            st.ui_scale(),
            st.menu.clone(),
            st.worker_tx.clone(),
            st.worker_tx.clone(),
            path,
        )
    };
    let (sess_lbl, day_lbl, log_lbl) = match scope {
        UsageScope::Disk => (
            "Reset session disk I/O",
            "Reset today's disk I/O",
            "Open disk usage log",
        ),
        UsageScope::Net => (
            "Reset session data",
            "Reset today's data",
            "Open network usage log",
        ),
    };

    let st_open = Rc::clone(state);
    let items = vec![
        MenuItem::action(sess_lbl, false, move |_| {
            let _ = tx1.try_send(WorkerCommand::ResetUsage(scope, UsageResetKind::Session));
        }),
        MenuItem::action(day_lbl, false, move |_| {
            let _ = tx2.try_send(WorkerCommand::ResetUsage(scope, UsageResetKind::Daily));
        }),
        MenuItem::action(log_lbl, false, move |_| {
            st_open.borrow().open_csv_log(csv_path.clone());
        }),
    ];
    menu.open(items, colors, scale, cx);
}

#[cfg(test)]
mod tests {
    use super::*;
    use slate_core::{DiskIoScale, TrafficScale, VisualizerStyle};

    #[test]
    fn config_change_targets_narrows_card_specific_settings() {
        let base = Config::default();

        // System-only setting notifies only System.
        let mut sys_cfg = base.clone();
        sys_cfg.temp_warn_c = 82;
        let t_sys = config_change_targets(&base, &sys_cfg);
        assert!(!t_sys.layout_changed && !t_sys.global_changed);
        assert_eq!(t_sys.cards, vec![CardId::System]);

        // Disk-only setting notifies only Disks.
        let mut disk_cfg = base.clone();
        disk_cfg.disk_io_scale = DiskIoScale::Linear;
        let t_disk = config_change_targets(&base, &disk_cfg);
        assert!(!t_disk.layout_changed && !t_disk.global_changed);
        assert_eq!(t_disk.cards, vec![CardId::Disks]);

        // Binary units affect Disks and Network (not all 9 cards).
        let mut unit_cfg = base.clone();
        unit_cfg.disk_binary_units = !base.disk_binary_units;
        let t_unit = config_change_targets(&base, &unit_cfg);
        assert!(!t_unit.layout_changed && !t_unit.global_changed);
        assert_eq!(t_unit.cards, vec![CardId::Disks, CardId::Network]);

        // Network-only setting notifies only Network.
        let mut net_cfg = base.clone();
        net_cfg.net_traffic_scale = TrafficScale::Fixed;
        let t_net = config_change_targets(&base, &net_cfg);
        assert!(!t_net.layout_changed && !t_net.global_changed);
        assert_eq!(t_net.cards, vec![CardId::Network]);

        // media_cover_accent affects only NowPlaying + Visualizer (not all 9 cards).
        let mut accent_cfg = base.clone();
        accent_cfg.media_cover_accent = !base.media_cover_accent;
        let t_accent = config_change_targets(&base, &accent_cfg);
        assert!(!t_accent.layout_changed && !t_accent.global_changed);
        assert_eq!(t_accent.cards, vec![CardId::NowPlaying, CardId::Visualizer]);

        // Visualizer style affects only Visualizer.
        let mut vis_cfg = base.clone();
        vis_cfg.visualizer_style = VisualizerStyle::PeakCaps;
        let t_vis = config_change_targets(&base, &vis_cfg);
        assert!(!t_vis.layout_changed && !t_vis.global_changed);
        assert_eq!(t_vis.cards, vec![CardId::Visualizer]);

        // apps_include_store notifies only Apps and triggers an Apps rescan.
        let mut store_cfg = base.clone();
        store_cfg.apps_include_store = !base.apps_include_store;
        let t_store = config_change_targets(&base, &store_cfg);
        assert!(!t_store.layout_changed && !t_store.global_changed);
        assert_eq!(t_store.cards, vec![CardId::Apps]);
        assert!(apps_scan_config_changed(&base, &store_cfg));
        assert!(apps_scan_config_changed(&store_cfg, &base));

        // visualizer_battery_saver does not trigger a 9-card relayout.
        let mut vbs_cfg = base.clone();
        vbs_cfg.visualizer_battery_saver = !base.visualizer_battery_saver;
        let t_vbs = config_change_targets(&base, &vbs_cfg);
        assert!(!t_vbs.layout_changed && !t_vbs.global_changed && t_vbs.cards.is_empty());

        // Global theme & privacy edits still notify all cards.
        let mut theme_cfg = base.clone();
        theme_cfg.theme = ThemeId::NordFrost;
        assert!(config_change_targets(&base, &theme_cfg).global_changed);

        let mut priv_cfg = base.clone();
        priv_cfg.privacy_mode = !base.privacy_mode;
        assert!(config_change_targets(&base, &priv_cfg).global_changed);

        // layout_target_id and LayoutPlacement::Specific changes trigger layout_changed.
        let mut target_cfg = base.clone();
        target_cfg.layout_target_id = r"\\?\DISPLAY#DEL422B#0".to_string();
        assert!(config_change_targets(&base, &target_cfg).layout_changed);

        let mut spec_cfg = base.clone();
        spec_cfg.layout_placement = slate_core::LayoutPlacement::Specific;
        assert!(config_change_targets(&base, &spec_cfg).layout_changed);

        // Hotkey changes set hotkeys_changed only (no card repaints or relayout).
        for action in HotkeyAction::ALL {
            let mut hk_cfg = base.clone();
            hk_cfg.set_hotkey_binding(action, "Ctrl+Shift+H".to_string());
            let t_hk = config_change_targets(&base, &hk_cfg);
            assert!(t_hk.hotkeys_changed, "expected hotkeys_changed for {action:?}");
            assert!(!t_hk.layout_changed);
            assert!(!t_hk.global_changed);
            assert!(!t_hk.profiles_changed);
            assert!(t_hk.cards.is_empty());
        }
        assert!(!config_change_targets(&base, &theme_cfg).hotkeys_changed);

        // Explicit check for `hotkey_cycle_profile`.
        let mut cyc_cfg = base.clone();
        cyc_cfg.hotkey_cycle_profile = "Ctrl+Alt+P".to_string();
        assert!(config_change_targets(&base, &cyc_cfg).hotkeys_changed);

        // Profile list / active_profile changes set `profiles_changed` only.
        let mut prof_cfg = base.clone();
        prof_cfg.active_profile = "Dev".to_string();
        let t_prof = config_change_targets(&base, &prof_cfg);
        assert!(t_prof.profiles_changed);
        assert!(!t_prof.layout_changed && !t_prof.global_changed && !t_prof.hotkeys_changed);
        assert!(t_prof.cards.is_empty());
    }

    fn test_monitor(
        dev: &str,
        path: &str,
        friendly: &str,
        kind: slate_core::MonitorKind,
        primary: bool,
        work_area: PixelRect,
        dpi: u32,
    ) -> MonitorInfo {
        MonitorInfo {
            device_name: dev.to_string(),
            device_path: path.to_string(),
            friendly_name: friendly.to_string(),
            kind,
            is_primary: primary,
            bounds: PixelRect::new(
                work_area.left,
                work_area.top,
                work_area.right,
                work_area.bottom + 40,
            ),
            work_area,
            dpi_x: dpi,
            dpi_y: dpi,
            scale_factor_pct: ((dpi.max(96) * 100) + 48) / 96,
        }
    }

    #[test]
    fn monitor_stable_id_prefers_device_path_and_falls_back_to_device_name() {
        let with_path = test_monitor(
            r"\\.\DISPLAY1",
            r"\\?\DISPLAY#DEL422B#5&1234&0&UID1",
            "Dell U2723QE",
            slate_core::MonitorKind::External,
            true,
            PixelRect::new(0, 0, 2560, 1400),
            120,
        );
        assert_eq!(
            monitor_stable_id(&with_path),
            r"\\?\DISPLAY#DEL422B#5&1234&0&UID1"
        );

        let empty_path = test_monitor(
            r"\\.\DISPLAY2",
            "",
            "Built-in Display",
            slate_core::MonitorKind::Laptop,
            false,
            PixelRect::new(2560, 0, 4480, 1040),
            96,
        );
        assert_eq!(monitor_stable_id(&empty_path), r"\\.\DISPLAY2");

        let whitespace_path = test_monitor(
            r"\\.\DISPLAY3",
            "   ",
            "Side Monitor",
            slate_core::MonitorKind::External,
            false,
            PixelRect::new(-1920, 0, 0, 1040),
            96,
        );
        assert_eq!(monitor_stable_id(&whitespace_path), r"\\.\DISPLAY3");
    }

    #[test]
    fn headless_empty_monitors_hides_cards_clears_snapshot_and_restores_cleanly() {
        let cfg = Config::default();
        let fs = FullscreenState::default();
        let mon = test_monitor(
            r"\\.\DISPLAY1",
            r"\\?\DISPLAY#TEST#1",
            "Primary Monitor",
            slate_core::MonitorKind::External,
            true,
            PixelRect::new(0, 0, 1920, 1040),
            96,
        );

        let mut applied_layout: Option<AppliedLayoutSnapshot> = None;
        let mut headless_hidden = false;
        let mut visualizer_hidden = false;
        let mut hud_covered = false;
        let mut vis_caps_active = true;
        let mut layout_plan = slate_core::plan_layout(&LayoutInput::default());

        // 1. Apply initial active monitor layout.
        let initial_snap = compute_layout_snapshot_for(
            std::slice::from_ref(&mon),
            &cfg,
            &fs,
            false,
            true,
            false,
            vis_caps_active,
        );
        assert!(initial_snap.is_some());
        let mut ops = Vec::new();
        let init_out = apply_layout_snapshot_transition(
            &mut applied_layout,
            &mut headless_hidden,
            false,
            &mut visualizer_hidden,
            &mut hud_covered,
            &mut vis_caps_active,
            &mut layout_plan,
            initial_snap,
            cfg.show_visualizer,
            true,
            |id, bounds, vis| ops.push((id, bounds.is_some(), vis)),
        );
        assert!(init_out.geometry_changed);
        assert!(init_out.state_updated);
        assert!(!headless_hidden);
        assert!(applied_layout.is_some());
        assert!(ops.iter().any(|(_, has_b, vis)| *has_b && *vis));

        // 2. Monitors drop to empty (RDP disconnect / GPU TDR): hide all 9 cards, clear snapshot.
        let empty_snap = compute_layout_snapshot_for(
            &[],
            &cfg,
            &fs,
            false,
            true,
            false,
            vis_caps_active,
        );
        assert!(empty_snap.is_none());
        let mut hide_ops = Vec::new();
        let hide_out = apply_layout_snapshot_transition(
            &mut applied_layout,
            &mut headless_hidden,
            false,
            &mut visualizer_hidden,
            &mut hud_covered,
            &mut vis_caps_active,
            &mut layout_plan,
            empty_snap,
            cfg.show_visualizer,
            false,
            |id, bounds, vis| hide_ops.push((id, bounds.is_some(), vis)),
        );
        assert!(hide_out.geometry_changed);
        assert!(hide_out.state_updated);
        assert!(!hide_out.uncovered);
        assert!(headless_hidden);
        assert!(visualizer_hidden);
        assert!(!vis_caps_active);
        assert!(!hud_covered);
        assert!(applied_layout.is_none());
        assert_eq!(hide_ops.len(), CardId::ALL.len());
        assert!(hide_ops.iter().all(|(_, has_b, vis)| !has_b && !vis));

        // 3. Repeated empty-monitor update while already headless is a clean no-op.
        let mut repeat_ops = Vec::new();
        let repeat_out = apply_layout_snapshot_transition(
            &mut applied_layout,
            &mut headless_hidden,
            false,
            &mut visualizer_hidden,
            &mut hud_covered,
            &mut vis_caps_active,
            &mut layout_plan,
            None,
            cfg.show_visualizer,
            false,
            |id, bounds, vis| repeat_ops.push((id, bounds.is_some(), vis)),
        );
        assert!(!repeat_out.geometry_changed);
        assert!(!repeat_out.state_updated);
        assert!(repeat_ops.is_empty());

        // 4. Monitors return: clears headless flag, restores applied snapshot and visible cards.
        let restored_snap = compute_layout_snapshot_for(
            std::slice::from_ref(&mon),
            &cfg,
            &fs,
            false,
            true,
            false,
            vis_caps_active,
        );
        assert!(restored_snap.is_some());
        let mut restore_ops = Vec::new();
        let restore_out = apply_layout_snapshot_transition(
            &mut applied_layout,
            &mut headless_hidden,
            false,
            &mut visualizer_hidden,
            &mut hud_covered,
            &mut vis_caps_active,
            &mut layout_plan,
            restored_snap,
            cfg.show_visualizer,
            false,
            |id, bounds, vis| restore_ops.push((id, bounds.is_some(), vis)),
        );
        assert!(restore_out.geometry_changed);
        assert!(restore_out.state_updated);
        assert!(restore_out.uncovered);
        assert!(!headless_hidden);
        assert!(!visualizer_hidden);
        assert!(applied_layout.is_some());
        assert_eq!(restore_ops.len(), CardId::ALL.len());
        assert!(restore_ops.iter().any(|(_, has_b, vis)| *has_b && *vis));
    }

    #[test]
    fn hud_hidden_hides_all_cards_parks_visibility_mask_and_restores_cleanly() {
        let cfg = Config::default();
        let fs = FullscreenState::default();
        let mon = test_monitor(
            r"\\.\DISPLAY1",
            r"\\?\DISPLAY#TEST#1",
            "Primary Monitor",
            slate_core::MonitorKind::External,
            true,
            PixelRect::new(0, 0, 1920, 1040),
            96,
        );

        // Visibility mask zeroes completely when `hud_hidden == true` and restores when `false`.
        let active_mask = effective_visibility_mask(&cfg, false);
        assert!(active_mask.show_system());
        assert!(active_mask.media_worker_active());
        assert!(active_mask.battery_poll_needed(false, true, true));

        let parked_mask = effective_visibility_mask(&cfg, true);
        assert_eq!(parked_mask.bits(), 0);
        assert!(!parked_mask.show_system());
        assert!(!parked_mask.show_disks());
        assert!(!parked_mask.show_network());
        assert!(!parked_mask.show_battery());
        assert!(!parked_mask.media_worker_active());
        assert!(!parked_mask.battery_poll_needed(true, true, true));

        let mut applied_layout: Option<AppliedLayoutSnapshot> = None;
        let mut headless_hidden = false;
        let mut visualizer_hidden = false;
        let mut hud_covered = false;
        let mut vis_caps_active = true;
        let mut layout_plan = slate_core::plan_layout(&LayoutInput::default());

        // 1. Initial visible layout.
        let snap = compute_layout_snapshot_for(
            std::slice::from_ref(&mon),
            &cfg,
            &fs,
            true,
            false,
            true,
            vis_caps_active,
        );
        let _ = apply_layout_snapshot_transition(
            &mut applied_layout,
            &mut headless_hidden,
            false,
            &mut visualizer_hidden,
            &mut hud_covered,
            &mut vis_caps_active,
            &mut layout_plan,
            snap.clone(),
            cfg.show_visualizer,
            true,
            |_, _, _| {},
        );
        assert!(applied_layout.is_some());
        assert!(!headless_hidden);
        assert!(!visualizer_hidden);

        // 2. Flip `hud_hidden = true`: hides all 9 cards, clears snapshot, suspends visualizer.
        let mut hide_ops = Vec::new();
        let hide_out = apply_layout_snapshot_transition(
            &mut applied_layout,
            &mut headless_hidden,
            true,
            &mut visualizer_hidden,
            &mut hud_covered,
            &mut vis_caps_active,
            &mut layout_plan,
            snap.clone(),
            cfg.show_visualizer,
            true,
            |id, bounds, vis| hide_ops.push((id, bounds.is_some(), vis)),
        );
        assert!(hide_out.geometry_changed);
        assert!(hide_out.state_updated);
        assert!(!headless_hidden);
        assert!(visualizer_hidden);
        assert!(!vis_caps_active);
        assert!(applied_layout.is_none());
        assert_eq!(hide_ops.len(), CardId::ALL.len());
        assert!(hide_ops.iter().all(|(_, has_b, vis)| !has_b && !vis));

        // 3. Subsequent display event while still `hud_hidden` is a no-op (keeps cards hidden).
        let mut noop_ops = Vec::new();
        let noop_out = apply_layout_snapshot_transition(
            &mut applied_layout,
            &mut headless_hidden,
            true,
            &mut visualizer_hidden,
            &mut hud_covered,
            &mut vis_caps_active,
            &mut layout_plan,
            snap.clone(),
            cfg.show_visualizer,
            false,
            |id, bounds, vis| noop_ops.push((id, bounds.is_some(), vis)),
        );
        assert!(!noop_out.geometry_changed);
        assert!(!noop_out.state_updated);
        assert!(noop_ops.is_empty());

        // 4. Flip `hud_hidden = false`: restores all 9 visible cards and applied snapshot.
        let mut restore_ops = Vec::new();
        let restore_out = apply_layout_snapshot_transition(
            &mut applied_layout,
            &mut headless_hidden,
            false,
            &mut visualizer_hidden,
            &mut hud_covered,
            &mut vis_caps_active,
            &mut layout_plan,
            snap,
            cfg.show_visualizer,
            true,
            |id, bounds, vis| restore_ops.push((id, bounds.is_some(), vis)),
        );
        assert!(restore_out.geometry_changed);
        assert!(restore_out.state_updated);
        assert!(!visualizer_hidden);
        assert!(applied_layout.is_some());
        assert_eq!(restore_ops.len(), CardId::ALL.len());
        assert!(restore_ops.iter().all(|(_, has_b, vis)| *has_b && *vis));
    }

    #[test]
    fn duplicate_hotkey_chord_deduplication_and_binding_builder() {
        let mut cfg = Config::default();
        cfg.assign_hotkey_dedup(HotkeyAction::ToggleHud, "Ctrl+Shift+H".to_string());
        cfg.assign_hotkey_dedup(HotkeyAction::OpenSettings, "Ctrl+Alt+S".to_string());
        assert_eq!(cfg.hotkey_toggle_hud, "Ctrl+Shift+H");
        assert_eq!(cfg.hotkey_open_settings, "Ctrl+Alt+S");

        // Assigning the same chord (even different modifier order/case) to another action clears the old owner.
        cfg.assign_hotkey_dedup(HotkeyAction::TogglePrivacy, "shift+ctrl+h".to_string());
        assert_eq!(cfg.hotkey_toggle_hud, "");
        assert_eq!(cfg.hotkey_toggle_privacy, "Ctrl+Shift+H");
        assert_eq!(cfg.hotkey_open_settings, "Ctrl+Alt+S");

        // `build_hotkey_bindings` preserves all 6 slots in `HotkeyAction::ALL` order.
        let built = build_hotkey_bindings(&cfg);
        assert_eq!(built.len(), HOTKEY_ACTION_COUNT);
        assert_eq!(built[0].0, HotkeyAction::ToggleHud);
        assert_eq!(built[0].1, Ok(None));
        assert_eq!(built[1].0, HotkeyAction::TogglePrivacy);
        assert!(built[1].1.as_ref().unwrap().is_some());
        assert_eq!(built[2].0, HotkeyAction::ReloadLayout);
        assert_eq!(built[2].1, Ok(None));
        assert_eq!(built[3].0, HotkeyAction::OpenSettings);
        assert!(built[3].1.as_ref().unwrap().is_some());
        assert_eq!(built[4].0, HotkeyAction::QuickNote);
        assert_eq!(built[4].1, Ok(None));
        assert_eq!(built[5].0, HotkeyAction::CycleProfile);
        assert_eq!(built[5].1, Ok(None));

        // Legacy v1.5.1 TOML without `hotkey_quick_note` loads with empty QuickNote binding.
        let legacy_cfg = Config::from_toml_str(
            r#"
theme = "Default"
hotkey_toggle_hud = "Ctrl+Shift+H"
"#,
        )
        .unwrap();
        assert!(legacy_cfg.hotkey_quick_note.is_empty());
        assert_eq!(legacy_cfg.hotkey_binding(HotkeyAction::QuickNote), "");

        // Reassigning QuickNote clears any duplicate chord and updates `build_hotkey_bindings`.
        let mut qn_cfg = legacy_cfg;
        qn_cfg.assign_hotkey_dedup(HotkeyAction::QuickNote, "shift+ctrl+h".to_string());
        assert!(qn_cfg.hotkey_toggle_hud.is_empty());
        assert_eq!(qn_cfg.hotkey_quick_note, "Ctrl+Shift+H");
        let built_qn = build_hotkey_bindings(&qn_cfg);
        assert_eq!(built_qn[0].1, Ok(None));
        assert!(built_qn[4].1.as_ref().unwrap().is_some());
    }

    fn test_app_entry(name: &str, cat: AppCategory, favorite: bool, rank: u32, idx: usize) -> AppEntry {
        AppEntry {
            id: format!("App{:02}", idx + 1),
            key: slate_core::app_shortcut_key(name),
            name: name.to_string(),
            label: name.to_string(),
            path: PathBuf::from(format!(r"C:\Apps\{name}.lnk")),
            category: cat,
            favorite,
            rank,
            hidden: false,
            catalog_index: idx,
            icon_path: None,
            icon_is_fallback: true,
            secondary_path: None,
            secondary_label: String::new(),
            is_manual: false,
        }
    }

    fn test_game_record(id: &str, title: &str, cat: GameCategory) -> GameRecord {
        GameRecord {
            id: id.to_string(),
            title: title.to_string(),
            path: format!("steam://rungameid/{id}"),
            source: "steam:c".to_string(),
            source_kind: slate_core::GameSourceKind::Steam,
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
        }
    }

    #[test]
    fn apps_state_reorder_reset_and_rescan_preservation() {
        let mut catalog = AppCatalog {
            version: APP_CATALOG_VERSION,
            shortcut_folder: PathBuf::from(r"C:\Apps"),
            warnings: 0,
            apps: vec![
                test_app_entry("Alpha", AppCategory::Utilities, true, 1, 0),
                test_app_entry("Beta", AppCategory::Utilities, true, 2, 1),
                test_app_entry("Gamma", AppCategory::Utilities, true, 3, 2),
                test_app_entry("Discord", AppCategory::Communication, false, 0, 3),
            ],
        };
        let mut custom_order = Vec::new();

        // 1. Grid drag in Utilities category (Gamma onto Alpha -> [Gamma, Alpha, Beta]).
        let util_keys: Vec<String> = catalog
            .apps
            .iter()
            .filter(|a| a.category == AppCategory::Utilities)
            .map(|a| a.key.clone())
            .collect();
        assert!(apply_app_tile_reorder(
            &mut catalog,
            &mut custom_order,
            false,
            &util_keys,
            &slate_core::app_shortcut_key("Gamma"),
            &slate_core::app_shortcut_key("Alpha"),
        ));
        let util_names: Vec<&str> = catalog
            .apps
            .iter()
            .filter(|a| a.category == AppCategory::Utilities)
            .map(|a| a.name.as_str())
            .collect();
        assert_eq!(util_names, vec!["Gamma", "Alpha", "Beta"]);

        // 2. Pinned bar reorder updates favorite ranks deterministically without altering grid order.
        let fav_keys: Vec<String> = ordered_app_favorites(&catalog.apps)
            .into_iter()
            .map(|a| a.key.clone())
            .collect();
        assert!(apply_app_tile_reorder(
            &mut catalog,
            &mut custom_order,
            true,
            &fav_keys,
            &slate_core::app_shortcut_key("Alpha"),
            &slate_core::app_shortcut_key("Gamma"),
        ));
        let fav_names: Vec<&str> = ordered_app_favorites(&catalog.apps)
            .into_iter()
            .map(|a| a.name.as_str())
            .collect();
        assert_eq!(fav_names, vec!["Beta", "Gamma", "Alpha"]);

        // 3. Simulated AppsScanned replacement preserves custom grid order and appends new apps.
        let rescanned = vec![
            test_app_entry("Alpha", AppCategory::Utilities, true, 2, 0),
            test_app_entry("Beta", AppCategory::Utilities, true, 0, 1),
            test_app_entry("Discord", AppCategory::Communication, false, 0, 2),
            test_app_entry("Gamma", AppCategory::Utilities, true, 1, 3),
            test_app_entry("ZetaNew", AppCategory::Utilities, false, 0, 4),
        ];
        apply_apps_scan_entries(
            &mut catalog,
            &custom_order,
            PathBuf::from(r"C:\Apps"),
            rescanned,
            0,
        );
        let after_scan: Vec<&str> = catalog
            .apps
            .iter()
            .filter(|a| a.category == AppCategory::Utilities)
            .map(|a| a.name.as_str())
            .collect();
        assert_eq!(after_scan, vec!["Gamma", "Alpha", "Beta", "ZetaNew"]);
        assert_eq!(
            catalog
                .apps
                .iter()
                .map(|a| a.catalog_index)
                .collect::<Vec<_>>(),
            vec![0, 1, 2, 3, 4]
        );

        // 4. Reset clears custom order and restores default alphabetical ordering.
        assert!(clear_apps_custom_order(&mut catalog, &mut custom_order));
        assert!(custom_order.is_empty());
        assert!(!clear_apps_custom_order(&mut catalog, &mut custom_order));
        let reset_names: Vec<&str> = catalog.apps.iter().map(|a| a.name.as_str()).collect();
        assert_eq!(
            reset_names,
            vec!["Alpha", "Beta", "Discord", "Gamma", "ZetaNew"]
        );
    }

    #[test]
    fn games_state_reorder_reset_and_rescan_preservation() {
        let mut catalog = GameCatalog {
            version: GAME_CATALOG_VERSION,
            games: vec![
                test_game_record("steam:10", "Alpha RPG", GameCategory::Rpg),
                test_game_record("steam:20", "Beta RPG", GameCategory::Rpg),
                test_game_record("steam:30", "Delta Action", GameCategory::Action),
                test_game_record("steam:40", "Echo Action", GameCategory::Action),
            ],
            platforms: vec![PlatformEntry {
                id: "platform:steam".to_string(),
                title: "Steam".to_string(),
                path: "steam://open/main".to_string(),
                icon_source: String::new(),
                icon_index: 0,
                icon_path: None,
                icon_is_fallback: true,
                available: true,
            }],
            favorites: vec![
                "steam:10".to_string(),
                "platform:steam".to_string(),
                "steam:30".to_string(),
            ],
            recents: vec!["steam:40".to_string(), "steam:10".to_string()],
            warnings: Vec::new(),
        };
        let mut custom_order = Vec::new();

        // 1. Grid drag in All tab (Echo Action onto Alpha RPG).
        let all_ids: Vec<String> = catalog.games.iter().map(|g| g.id.clone()).collect();
        assert!(apply_game_tile_reorder(
            &mut catalog,
            &mut custom_order,
            false,
            &all_ids,
            "STEAM:40",
            "steam:10",
        ));
        let after_drag: Vec<&str> = catalog.games.iter().map(|g| g.id.as_str()).collect();
        assert_eq!(
            after_drag,
            vec!["steam:40", "steam:10", "steam:20", "steam:30"]
        );

        // 2. Pinned bar drag supports both GameRecord::id and PlatformEntry::id case-insensitively.
        let pin_ids = catalog.favorites.clone();
        assert!(apply_game_tile_reorder(
            &mut catalog,
            &mut custom_order,
            true,
            &pin_ids,
            "STEAM:30",
            "STEAM:10",
        ));
        assert_eq!(
            catalog.favorites,
            vec!["steam:30", "steam:10", "platform:steam"]
        );

        // 3. Simulated GamesScanned replacement preserves custom grid order and appends new games in default order.
        let rescanned_games = vec![
            test_game_record("steam:10", "Alpha RPG", GameCategory::Rpg),
            test_game_record("steam:20", "Beta RPG", GameCategory::Rpg),
            test_game_record("steam:50", "Aardvark Strategy", GameCategory::Strategy),
            test_game_record("steam:30", "Delta Action", GameCategory::Action),
            test_game_record("steam:40", "Echo Action", GameCategory::Action),
        ];
        let prev_platforms = catalog.platforms.clone();
        let prev_favorites = catalog.favorites.clone();
        let prev_recents = catalog.recents.clone();
        apply_games_scan_entries(
            &mut catalog,
            &custom_order,
            rescanned_games,
            prev_platforms,
            prev_favorites,
            prev_recents,
            Vec::new(),
        );
        let after_scan: Vec<&str> = catalog.games.iter().map(|g| g.id.as_str()).collect();
        assert_eq!(
            after_scan,
            vec!["steam:40", "steam:10", "steam:20", "steam:30", "steam:50"]
        );

        // 4. Reset clears custom order and restores default (category, title, id) ordering.
        assert!(clear_games_custom_order(&mut catalog, &mut custom_order));
        assert!(custom_order.is_empty());
        assert!(!clear_games_custom_order(&mut catalog, &mut custom_order));
        let reset_ids: Vec<&str> = catalog.games.iter().map(|g| g.id.as_str()).collect();
        assert_eq!(
            reset_ids,
            vec!["steam:10", "steam:20", "steam:30", "steam:40", "steam:50"]
        );

        // 5. Filtered category drag when custom_order is empty preserves unrelated categories in All.
        let action_ids: Vec<String> = catalog
            .games
            .iter()
            .filter(|g| g.category == GameCategory::Action)
            .map(|g| g.id.clone())
            .collect();
        assert_eq!(action_ids, vec!["steam:30", "steam:40"]);
        assert!(apply_game_tile_reorder_to_index(
            &mut catalog,
            &mut custom_order,
            &action_ids,
            "steam:40",
            0,
        ));
        let all_after_cat_drag: Vec<&str> = catalog.games.iter().map(|g| g.id.as_str()).collect();
        assert_eq!(
            all_after_cat_drag,
            vec!["steam:10", "steam:20", "steam:40", "steam:30", "steam:50"]
        );
    }

    #[test]
    fn async_file_saver_coalesces_writes_flushes_atomically_and_removes_on_reset() {
        let dir = std::env::temp_dir().join(format!(
            "slatehud_tile_saver_test_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let order_path = dir.join("apps-order.txt");

        let saver = AsyncFileSaver::default();
        // Rapid consecutive enqueues coalesce per path (latest wins).
        saver.enqueue_batch_only(vec![(
            order_path.clone(),
            Some(serialize_order_file(&["k1".to_string(), "k2".to_string()]).into_bytes()),
        )]);
        saver.enqueue_batch_only(vec![(
            order_path.clone(),
            Some(serialize_order_file(&["k2".to_string(), "k1".to_string()]).into_bytes()),
        )]);
        saver.flush_sync();
        assert_eq!(load_order_file(&order_path), vec!["k2", "k1"]);

        // Enqueuing `None` removes the order file cleanly on flush.
        saver.enqueue_batch_only(vec![(order_path.clone(), None)]);
        saver.flush_sync();
        assert!(!order_path.exists());
        assert!(load_order_file(&order_path).is_empty());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn workspace_profiles_switching_updates_visibility_mask_and_tray_entries() {
        let mut cfg = Config::default();
        assert_eq!(build_tray_profiles(&cfg).len(), 3);
        assert!(build_tray_profiles(&cfg).iter().all(|(_, active)| !active));

        // Dev profile: System, Disks, Network, Battery, Apps, Notes on; NowPlaying, Visualizer, Games off.
        assert!(cfg.apply_profile("Dev"));
        let dev_mask = CardVisibilityMask::from_config(&cfg);
        assert!(dev_mask.show_system());
        assert!(dev_mask.show_disks());
        assert!(dev_mask.show_network());
        assert!(dev_mask.show_battery());
        assert!(!dev_mask.show_now_playing());
        assert!(!dev_mask.show_visualizer());
        assert!(dev_mask.has_card(CardId::Apps));
        assert!(!dev_mask.has_card(CardId::Games));
        assert!(dev_mask.has_card(CardId::Notes));
        assert_eq!(
            build_tray_profiles(&cfg),
            vec![
                ("Dev".to_string(), true),
                ("Gaming".to_string(), false),
                ("Minimal".to_string(), false),
            ]
        );

        // Gaming profile: System, Network, NowPlaying, Games on; Disks, Battery, Visualizer, Apps, Notes parked to 0.
        assert_eq!(cfg.cycle_next_profile().as_deref(), Some("Gaming"));
        let gaming_mask = CardVisibilityMask::from_config(&cfg);
        assert!(gaming_mask.show_system());
        assert!(!gaming_mask.show_disks());
        assert!(gaming_mask.show_network());
        assert!(!gaming_mask.show_battery());
        assert!(gaming_mask.show_now_playing());
        assert!(!gaming_mask.show_visualizer());
        assert!(!gaming_mask.has_card(CardId::Apps));
        assert!(gaming_mask.has_card(CardId::Games));
        assert!(!gaming_mask.has_card(CardId::Notes));
        assert_eq!(
            build_tray_profiles(&cfg),
            vec![
                ("Dev".to_string(), false),
                ("Gaming".to_string(), true),
                ("Minimal".to_string(), false),
            ]
        );

        // Minimal profile: System, NowPlaying, Notes on; all other cards parked to 0.
        assert_eq!(cfg.cycle_next_profile().as_deref(), Some("Minimal"));
        let min_mask = CardVisibilityMask::from_config(&cfg);
        assert!(min_mask.show_system());
        assert!(!min_mask.show_disks());
        assert!(!min_mask.show_network());
        assert!(!min_mask.show_battery());
        assert!(min_mask.show_now_playing());
        assert!(!min_mask.show_visualizer());
        assert!(!min_mask.has_card(CardId::Apps));
        assert!(!min_mask.has_card(CardId::Games));
        assert!(min_mask.has_card(CardId::Notes));
        assert_eq!(
            build_tray_profiles(&cfg),
            vec![
                ("Dev".to_string(), false),
                ("Gaming".to_string(), false),
                ("Minimal".to_string(), true),
            ]
        );

        // Manual edit to a profile-bundled field clears the active tray checkmark.
        cfg.show_disks = true;
        cfg.sync_active_profile_match();
        assert!(build_tray_profiles(&cfg).iter().all(|(_, active)| !active));
    }

    #[test]
    fn games_rescan_and_reorder_preserve_custom_launch_args_by_id() {
        let dir = std::env::temp_dir().join(format!(
            "slatehud_games_args_state_test_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let args_path = dir.join("games-args.json");

        let mut zzz = test_game_record("hoyo:zenless", "Zenless Zone Zero", GameCategory::Rpg);
        zzz.path = r"D:\Games\HoYoPlay\games\ZenlessZoneZero Game\ZenlessZoneZero.exe".to_string();
        zzz.source_kind = slate_core::GameSourceKind::HoYo;
        zzz.folder = r"D:\Games\HoYoPlay\games\ZenlessZoneZero Game".to_string();
        zzz.working_directory = r"D:\Games\HoYoPlay\games\ZenlessZoneZero Game".to_string();

        let mut catalog = GameCatalog {
            version: GAME_CATALOG_VERSION,
            games: vec![
                test_game_record("steam:10", "Alpha RPG", GameCategory::Rpg),
                zzz.clone(),
            ],
            platforms: Vec::new(),
            favorites: vec!["hoyo:zenless".to_string()],
            recents: vec!["hoyo:zenless".to_string()],
            warnings: Vec::new(),
        };
        let mut custom_order = Vec::new();
        let mut launch_args: BTreeMap<String, String> = BTreeMap::new();

        // Save custom launch args and persist via AsyncFileSaver (matching AppState).
        assert!(set_game_launch_args(&mut launch_args, "hoyo:zenless", "  -use-d3d12  ").unwrap());
        let saver = AsyncFileSaver::default();
        saver.enqueue_batch_only(vec![(
            args_path.clone(),
            Some(serialize_game_args_json(&launch_args).unwrap()),
        )]);
        saver.flush_sync();

        // Reorder tiles and simulate a full GamesScanned catalog replacement.
        let visible: Vec<String> = catalog.games.iter().map(|g| g.id.clone()).collect();
        assert!(apply_game_tile_reorder(
            &mut catalog,
            &mut custom_order,
            false,
            &visible,
            "hoyo:zenless",
            "steam:10",
        ));

        let mut zzz_rescanned = zzz.clone();
        zzz_rescanned.arguments.clear();
        apply_games_scan_entries(
            &mut catalog,
            &custom_order,
            vec![
                test_game_record("steam:10", "Alpha RPG", GameCategory::Rpg),
                zzz_rescanned,
            ],
            Vec::new(),
            vec!["hoyo:zenless".to_string()],
            vec!["hoyo:zenless".to_string()],
            Vec::new(),
        );

        // Reload from disk and resolve launch spec after rescan + reorder: args preserved by ID!
        let reloaded_args = slate_core::load_game_args(&args_path).unwrap();
        let found = catalog
            .games
            .iter()
            .find(|g| g.id.eq_ignore_ascii_case("hoyo:zenless"))
            .unwrap();
        let spec = slate_core::resolve_game_launch_spec(
            found,
            lookup_game_launch_args(&reloaded_args, &found.id),
        );
        assert_eq!(spec.arguments, "-use-d3d12");
        assert_eq!(
            spec.working_directory,
            r"D:\Games\HoYoPlay\games\ZenlessZoneZero Game"
        );

        let _ = fs::remove_dir_all(&dir);
    }
}

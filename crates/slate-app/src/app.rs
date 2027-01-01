//! Phase 5 `gpui` desktop shell runtime for all 9 SlateHUD widget cards:
//! - Hot-reloadable `config.toml` + startup `DesktopTidy` re-apply
//! - Deadline-based configurable telemetry worker (`TelemetryEngine`, `BatteryMonitor`, `NetworkMonitor`, `UsageTracker`)
//! - Event-driven bridge across `DisplayProbe`, `SystemTray`, `AccentWatcher`, `VisualizerEngine`,
//!   `MediaEngine`, `AudioController`, async `scan_apps`, and async `scan_games`
//! - 1 frameless transparent desktop-pinned `gpui` HWND per card (`System`, `Disks`, `Network`,
//!   `Battery`, `Visualizer`, `NowPlaying`, `Notes`, `Apps`, `Games`)
//! - Zero `unsafe` code; zero idle repaint loops.

use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crossbeam_channel::{Receiver, RecvTimeoutError, Sender, bounded, never, select};
use gpui::{
    App, AsyncApp, Bounds, QuitMode, Window, WindowBackgroundAppearance, WindowBounds, WindowKind,
    WindowOptions, point, prelude::*, px, size,
};
use jiff::Zoned;
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use slate_core::{
    APP_CATALOG_VERSION, AppCatalog, AudioEndpointState, BatterySnapshot, CardId, CardVisibility,
    CardVisibilityMask, Config, ConfigLoader, DisplayEvent, GAME_CATALOG_VERSION, GameCatalog,
    HotkeyAction, LayoutInput, MEDIA_COMPACT_IDLE_H, MediaSnapshot, NetworkSnapshot, NotesStore,
    PlaybackState, ThemeId, UsageTracker, VIS_BAND_COUNT, VisualizerMode, apply_custom_app_order,
    apply_custom_game_order, default_cache_dir, default_config_path, default_data_dir,
    default_hotkey_states, default_notes_path, default_update_state_path, default_updates_dir,
    load_app_catalog, load_game_args, load_game_catalog, plan_layout,
};
use slate_win32::{
    AccentWatcher, AppScanReport, AudioController, BatteryMonitor, DesktopWidgetPin, DisplayProbe,
    GameScanReport, MediaEngine, NetworkMonitor, PingWorker, SingleInstanceGuard, SystemTray,
    TelemetryEngine, TelemetryPollOptions, TrayEvent, VisualizerEngine, VisualizerSnapshot,
    cycle_power_mode, default_desktop_dir, detect_install_kind, ensure_per_monitor_dpi_v2,
    is_autostart_enabled, reapply_desktop_tidy_on_startup, repin_all_widgets,
    set_autostart_enabled, system_boot_unix_secs, telemetry::disk_raw_map,
};

use crate::menu::ContextMenuController;
use crate::quick_note::{
    close_quick_note_window, notify_quick_note, open_or_focus_quick_note_window,
};
use crate::settings::{
    SettingsController, apply_shortcut_result, close_settings_window, notify_settings,
    open_settings_window, refresh_all_settings_inputs,
};
use crate::state::{
    AppState, AsyncFileSaver, ConfigDialogOutcome, ConfigDialogResult, GamePickResult,
    ShortcutTaskResult, TelemetryTick, WorkerCommand, apply_config_replacement,
    apply_hot_reloaded_config, build_tray_profiles, dismiss_menu, legacy_rainmeter_skin_dir,
    load_order_file, mutate_config, notify_all_cards, notify_card, refresh_cards_after_uncover,
    reload_layout_shell, reset_visualizer_if_hidden, seed_file_from_legacy_once, sync_all_viewports,
    sync_hotkeys, toggle_hud_visibility,
};
use crate::updater::{
    QuitTrigger, UpdaterEvent, UpdaterState, current_app_version, execute_update_handoff,
};
use crate::widgets::{
    AppsCardView, BatteryCardView, DisksCardView, GamesCardView, NetworkCardView, NotesCardView,
    NowPlayingCardView, SystemCardView, VisualizerCardView, compute_battery_render_sig,
};

enum ShellEvent {
    Display(Box<DisplayEvent>),
    Tray(TrayEvent),
    Accent((u8, u8, u8)),
    Visualizer(VisualizerSnapshot),
    Media(Box<MediaSnapshot>),
    Audio(AudioEndpointState),
    AppsScanned(Box<AppScanReport>),
    GamesScanned(Box<GameScanReport>),
    Telemetry(Box<TelemetryTick>),
    ConfigReloaded(Box<Config>),
    DnsFeedback(String),
    ShortcutUpdated(ShortcutTaskResult),
    ConfigDialog(ConfigDialogResult),
    AppPicked(Result<Option<std::path::PathBuf>, String>),
    GamePicked(GamePickResult),
    Updater(Box<UpdaterEvent>),
}

fn extract_win32_hwnd(window: &Window) -> Option<isize> {
    let handle = HasWindowHandle::window_handle(window).ok()?;
    match handle.as_raw() {
        RawWindowHandle::Win32(win32) => Some(win32.hwnd.get()),
        _ => None,
    }
}

fn widget_window_options(w: f32, h: f32) -> WindowOptions {
    WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(Bounds::new(
            point(px(0.0), px(0.0)),
            size(px(w), px(h)),
        ))),
        titlebar: None,
        focus: false,
        show: false,
        kind: WindowKind::PopUp,
        is_movable: false,
        is_resizable: false,
        is_minimizable: false,
        window_background: WindowBackgroundAppearance::Transparent,
        ..Default::default()
    }
}

fn format_local_hms() -> String {
    let now = Zoned::now();
    format!("{:02}:{:02}:{:02}", now.hour(), now.minute(), now.second())
}

fn now_unix_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

#[allow(clippy::too_many_arguments)]
fn run_telemetry_worker(
    initial_cfg: Config,
    cfg_path: std::path::PathBuf,
    cache_dir: std::path::PathBuf,
    cmd_rx: Receiver<WorkerCommand>,
    tick_tx: Sender<Box<TelemetryTick>>,
    cfg_tx: Sender<Config>,
    initial_poll: BatteryMonitor,
    initial_batt: BatterySnapshot,
    poll_ms_atomic: Arc<AtomicU32>,
    slow_batt_atomic: Arc<AtomicBool>,
    visibility_mask: Arc<AtomicU32>,
    hud_hidden_atomic: Arc<AtomicBool>,
    on_battery_atomic: Arc<AtomicBool>,
    ping_worker: Arc<PingWorker>,
    worker_stop: Arc<AtomicBool>,
) {
    let mut cfg = initial_cfg;
    let mut cfg_loader = ConfigLoader::new(cfg_path).ok();
    let mut engine = TelemetryEngine::new();
    let mut battery_mon = initial_poll;
    let mut net_mon = NetworkMonitor::new();
    let mut usage = UsageTracker::new(cache_dir, cfg.daily_reset_hour);

    let mut last_batt = initial_batt;
    let mut last_net = NetworkSnapshot::default();
    let mut last_vis_bits = visibility_mask.load(Ordering::Acquire);
    let mut last_wan_v4: Option<String> = None;
    let mut last_wan_v6: Option<String> = None;
    let mut last_usage_tick: Option<Instant> = None;
    let mut last_wan_check = Instant::now();

    let effective_interval = |poll_a: &AtomicU32, slow_a: &AtomicBool, on_batt: bool| -> Duration {
        let probe = Config {
            telemetry_poll_ms: poll_a.load(Ordering::Acquire),
            slow_poll_on_battery: slow_a.load(Ordering::Acquire),
            ..Config::default()
        };
        Duration::from_millis(u64::from(probe.effective_telemetry_poll_ms(on_batt)))
    };

    #[allow(clippy::too_many_arguments)]
    let poll_once = |cfg: &Config,
                         fetch_wan: bool,
                         mask: CardVisibilityMask,
                         slow_poll_on_battery: bool,
                         engine: &mut TelemetryEngine,
                         battery_mon: &mut BatteryMonitor,
                         net_mon: &mut NetworkMonitor,
                         ping_worker: &PingWorker,
                         usage: &mut UsageTracker,
                         last_batt: &mut BatterySnapshot,
                         last_net: &mut NetworkSnapshot,
                         last_usage_tick: &mut Option<Instant>,
                         last_wan_v4: &mut Option<String>,
                         last_wan_v6: &mut Option<String>,
                         on_battery_atomic: &AtomicBool|
     -> bool {
        let poll_now = Instant::now();
        let dt = last_usage_tick
            .map(|prev| poll_now.saturating_duration_since(prev).as_secs_f64().max(0.25))
            .unwrap_or(1.0);
        *last_usage_tick = Some(poll_now);

        let poll_battery = mask.battery_poll_needed(
            slow_poll_on_battery,
            cfg.sys_gpu_battery_saver,
            cfg.visualizer_battery_saver,
        );
        let batt = if poll_battery {
            let b = battery_mon.poll();
            *last_batt = b.clone();
            b
        } else {
            last_batt.clone()
        };
        let on_battery = batt.has_battery && !batt.on_ac;
        if on_battery_atomic.load(Ordering::Relaxed) != on_battery {
            on_battery_atomic.store(on_battery, Ordering::Release);
        }

        let reading = engine.poll_with_options(
            cfg,
            on_battery,
            TelemetryPollOptions {
                poll_system: mask.show_system(),
                poll_disks: mask.show_disks(),
                collect_diag: false,
            },
        );

        let (net, net_raw) = if mask.show_network() {
            let cached_ping = if cfg.net_ping_enabled {
                ping_worker.latest_rtt_for(cfg.effective_ping_host())
            } else {
                None
            };
            let (n, raw) = net_mon.poll(fetch_wan, cached_ping);
            *last_net = n.clone();
            (n, raw)
        } else {
            let mut cached = last_net.clone();
            cached.down_rate_bps = 0.0;
            cached.up_rate_bps = 0.0;
            (cached, BTreeMap::new())
        };

        let u = if mask.show_disks() || mask.show_network() {
            let now_unix = now_unix_secs();
            let boot_unix = system_boot_unix_secs();
            let local_now = Zoned::now();
            let disk_raw = if mask.show_disks() {
                disk_raw_map(&reading.disks.drives)
            } else {
                BTreeMap::new()
            };
            usage.step(now_unix, boot_unix, &local_now, &disk_raw, &net_raw, dt)
        } else {
            usage.snapshot()
        };

        let mut wan_v4_updated = None;
        if mask.show_network() && net.wan.ipv4.is_some() && net.wan.ipv4 != *last_wan_v4 {
            *last_wan_v4 = net.wan.ipv4.clone();
            wan_v4_updated = Some(format_local_hms());
        }
        let mut wan_v6_updated = None;
        if mask.show_network() && net.wan.ipv6.is_some() && net.wan.ipv6 != *last_wan_v6 {
            *last_wan_v6 = net.wan.ipv6.clone();
            wan_v6_updated = Some(format_local_hms());
        }

        let _ = tick_tx.try_send(Box::new(TelemetryTick {
            cpu: reading.cpu,
            gpu: reading.gpu,
            ram: reading.ram,
            pagefile: reading.pagefile,
            disks: reading.disks,
            network: net,
            battery: batt,
            usage: u,
            wan_v4_updated,
            wan_v6_updated,
        }));
        on_battery
    };

    // Prime baseline & initial WAN lookup immediately so visible cards render real data on open.
    let init_mask = CardVisibilityMask::from_bits(last_vis_bits);
    let mut on_battery = poll_once(
        &cfg,
        true,
        init_mask,
        slow_batt_atomic.load(Ordering::Acquire),
        &mut engine,
        &mut battery_mon,
        &mut net_mon,
        &ping_worker,
        &mut usage,
        &mut last_batt,
        &mut last_net,
        &mut last_usage_tick,
        &mut last_wan_v4,
        &mut last_wan_v6,
        &on_battery_atomic,
    );

    // Steady deadline-based cadence driven by `telemetry_poll_ms` & `slow_poll_on_battery`
    // (clamped if behind after sleep/wake).
    let mut last_interval = effective_interval(&poll_ms_atomic, &slow_batt_atomic, on_battery);
    let mut next_tick = Instant::now() + last_interval;

    loop {
        if worker_stop.load(Ordering::SeqCst) {
            let _ = usage.flush(true, now_unix_secs());
            break;
        }
        let now = Instant::now();
        let timeout = next_tick.saturating_duration_since(now);
        let mut force_wan = false;

        match cmd_rx.recv_timeout(timeout) {
            Ok(WorkerCommand::Shutdown) | Err(RecvTimeoutError::Disconnected) => {
                let _ = usage.flush(true, now_unix_secs());
                break;
            }
            _ if worker_stop.load(Ordering::SeqCst) => {
                let _ = usage.flush(true, now_unix_secs());
                break;
            }
            Ok(WorkerCommand::UpdateConfig(next)) => {
                cfg = *next;
                poll_ms_atomic.store(cfg.telemetry_poll_ms, Ordering::Release);
                slow_batt_atomic.store(cfg.slow_poll_on_battery, Ordering::Release);
                usage.set_reset_hour(cfg.daily_reset_hour);
                let cur_bits = visibility_mask.load(Ordering::Acquire);
                let revealed_telemetry =
                    ((cur_bits & !last_vis_bits) & CardVisibilityMask::TELEMETRY_BITS) != 0;
                last_vis_bits = cur_bits;
                let next_interval =
                    effective_interval(&poll_ms_atomic, &slow_batt_atomic, on_battery);
                ping_worker.update_config(
                    cfg.net_ping_enabled,
                    cfg.effective_ping_host().to_string(),
                    next_interval.as_millis() as u64,
                );
                if revealed_telemetry {
                    last_interval = next_interval;
                    next_tick = Instant::now();
                } else if next_interval != last_interval {
                    last_interval = next_interval;
                    let anchor = last_usage_tick.unwrap_or_else(Instant::now);
                    let target = anchor + next_interval;
                    let cur = Instant::now();
                    next_tick = if target <= cur { cur } else { target };
                }
                continue;
            }
            Ok(WorkerCommand::RefreshWan) => {
                force_wan = true;
            }
            Ok(WorkerCommand::ResetUsage(scope, kind)) => {
                let now_unix = now_unix_secs();
                let local_now = Zoned::now();
                let _ = usage.reset(scope, kind, now_unix, &local_now);
                continue;
            }
            Ok(WorkerCommand::FlushAndOpenCsv(path)) => {
                let _ = usage.flush(true, now_unix_secs());
                if let Some(parent) = path.parent() {
                    let _ = std::fs::create_dir_all(parent);
                }
                if !path.exists() {
                    let _ = std::fs::write(&path, b"");
                }
                let _ = slate_win32::launch_app_or_uri(&path.to_string_lossy(), None, None);
                continue;
            }
            Ok(WorkerCommand::CyclePowerMode) => {
                let _ = cycle_power_mode();
                continue;
            }
            Err(RecvTimeoutError::Timeout) => {
                let interval =
                    effective_interval(&poll_ms_atomic, &slow_batt_atomic, on_battery);
                last_interval = interval;
                next_tick += interval;
                let after = Instant::now();
                if next_tick < after {
                    next_tick = after + interval;
                }

                // Hot-reload config.toml if edited externally.
                if let Some(ref mut loader) = cfg_loader
                    && let Ok(true) = loader.reload_if_changed()
                {
                    let reloaded = loader.config().clone();
                    if reloaded != cfg {
                        cfg = reloaded;
                        poll_ms_atomic.store(cfg.telemetry_poll_ms, Ordering::Release);
                        slow_batt_atomic.store(cfg.slow_poll_on_battery, Ordering::Release);
                        let new_bits = if hud_hidden_atomic.load(Ordering::Acquire) {
                            0
                        } else {
                            CardVisibilityMask::from_config(&cfg).bits()
                        };
                        let prev_bits = visibility_mask.swap(new_bits, Ordering::AcqRel);
                        usage.set_reset_hour(cfg.daily_reset_hour);
                        let reloaded_interval =
                            effective_interval(&poll_ms_atomic, &slow_batt_atomic, on_battery);
                        ping_worker.update_config(
                            cfg.net_ping_enabled,
                            cfg.effective_ping_host().to_string(),
                            reloaded_interval.as_millis() as u64,
                        );
                        if (prev_bits & CardVisibilityMask::NETWORK)
                            != (new_bits & CardVisibilityMask::NETWORK)
                        {
                            ping_worker.wake();
                        }
                        let _ = cfg_tx.try_send(cfg.clone());
                    }
                }
            }
        }

        let cur_mask = CardVisibilityMask::from_bits(visibility_mask.load(Ordering::Acquire));
        last_vis_bits = cur_mask.bits();
        if cur_mask.bits() == 0 && !force_wan {
            continue;
        }
        let check_wan = force_wan || last_wan_check.elapsed() >= Duration::from_secs(15);
        if check_wan {
            last_wan_check = Instant::now();
        }
        on_battery = poll_once(
            &cfg,
            check_wan,
            cur_mask,
            slow_batt_atomic.load(Ordering::Acquire),
            &mut engine,
            &mut battery_mon,
            &mut net_mon,
            &ping_worker,
            &mut usage,
            &mut last_batt,
            &mut last_net,
            &mut last_usage_tick,
            &mut last_wan_v4,
            &mut last_wan_v6,
            &on_battery_atomic,
        );
        let next_interval = effective_interval(&poll_ms_atomic, &slow_batt_atomic, on_battery);
        if next_interval != last_interval {
            last_interval = next_interval;
            next_tick = Instant::now() + next_interval;
            ping_worker.update_config(
                cfg.net_ping_enabled,
                cfg.effective_ping_host().to_string(),
                next_interval.as_millis() as u64,
            );
        }
    }
}

fn dispatch_hotkey_action(state: &Rc<RefCell<AppState>>, action: HotkeyAction, cx: &mut App) {
    match action {
        HotkeyAction::ToggleHud => toggle_hud_visibility(state, cx),
        HotkeyAction::TogglePrivacy => {
            mutate_config(state, cx, |c| {
                c.privacy_mode = !c.privacy_mode;
            });
        }
        HotkeyAction::ReloadLayout => reload_layout_shell(state, "hotkey_reload", cx),
        HotkeyAction::OpenSettings => open_settings_window(state, cx),
        HotkeyAction::QuickNote => open_or_focus_quick_note_window(state, cx),
        HotkeyAction::CycleProfile => {
            mutate_config(state, cx, |c| {
                let _ = c.cycle_next_profile();
            });
            refresh_all_settings_inputs(state, cx);
        }
    }
}

pub fn run_shell(debug_desktop: bool, instance_guard: Option<SingleInstanceGuard>) {
    ensure_per_monitor_dpi_v2();

    let cfg_path = default_config_path();
    let cache_dir = default_cache_dir();
    let data_dir = default_data_dir();
    let notes_path = default_notes_path();
    let mut cfg = Config::load_or_default(&cfg_path).unwrap_or_else(|err| {
        eprintln!(
            "[config] failed to load {}: {err:#}; using defaults",
            cfg_path.display()
        );
        Config::default()
    });
    cfg.sync_active_profile_match();

    if cfg.desktop_tidy
        && let Err(err) = reapply_desktop_tidy_on_startup(true)
    {
        eprintln!("[desktop-tidy] startup re-apply failed: {err:#}");
    }

    // Read-only legacy seeding for first-run interactive stores (never modifies legacy files).
    let legacy_skin = legacy_rainmeter_skin_dir();
    if let Some(ref skin_dir) = legacy_skin {
        seed_file_from_legacy_once(
            &skin_dir.join(r"Apps\Preferences.txt"),
            &data_dir.join("apps-preferences.txt"),
        );
        seed_file_from_legacy_once(
            &skin_dir.join(r"Games\Overrides.txt"),
            &data_dir.join("games-overrides.txt"),
        );
        seed_file_from_legacy_once(
            &skin_dir.join(r"Games\Favorites.txt"),
            &data_dir.join("games-favorites.txt"),
        );
        seed_file_from_legacy_once(
            &skin_dir.join(r"Games\Preferences.txt"),
            &data_dir.join("games-preferences.txt"),
        );
        seed_file_from_legacy_once(
            &skin_dir.join(r"Games\Recent.txt"),
            &data_dir.join("games-recent.txt"),
        );
    }
    let legacy_notes_dir = legacy_skin.as_ref().map(|d| d.join(r"Notes\Data"));
    let notes_store = NotesStore::load_or_import(
        notes_path.clone(),
        legacy_notes_dir.as_deref(),
        cfg.daily_reset_hour,
        &Zoned::now(),
    )
    .unwrap_or_else(|err| {
        eprintln!("[notes] load/import failed ({}): {err:#}; using empty store", notes_path.display());
        NotesStore::load_or_import(notes_path, None, cfg.daily_reset_hour, &Zoned::now())
            .expect("empty NotesStore initialization failed")
    });

    let apps_catalog_path = data_dir.join("apps-catalog.json");
    let apps_custom_order = load_order_file(&data_dir.join("apps-order.txt"));
    let mut apps_catalog = load_app_catalog(&apps_catalog_path)
        .ok()
        .flatten()
        .unwrap_or_else(|| AppCatalog {
            version: APP_CATALOG_VERSION,
            shortcut_folder: default_desktop_dir()
                .map(|d| d.join("Apps"))
                .unwrap_or_default(),
            warnings: 0,
            apps: Vec::new(),
        });
    if !apps_custom_order.is_empty() {
        apply_custom_app_order(&mut apps_catalog.apps, &apps_custom_order);
    }
    let apps_needs_scan =
        !apps_catalog_path.is_file() || apps_catalog.version != APP_CATALOG_VERSION;

    let games_catalog_path = data_dir.join("games-catalog.json");
    let games_custom_order = load_order_file(&data_dir.join("games-order.txt"));
    let games_launch_args = load_game_args(&data_dir.join("games-args.json")).unwrap_or_else(|err| {
        eprintln!("[games] failed to load games-args.json: {err:#}");
        BTreeMap::new()
    });
    let mut games_catalog = load_game_catalog(&games_catalog_path)
        .ok()
        .flatten()
        .unwrap_or_else(|| GameCatalog {
            version: GAME_CATALOG_VERSION,
            games: Vec::new(),
            platforms: Vec::new(),
            favorites: Vec::new(),
            recents: Vec::new(),
            warnings: Vec::new(),
        });
    if !games_custom_order.is_empty() {
        apply_custom_game_order(&mut games_catalog.games, &games_custom_order);
    }
    let games_needs_scan =
        !games_catalog_path.is_file() || games_catalog.version != GAME_CATALOG_VERSION;

    if debug_desktop {
        eprintln!(
            "[slate-app] Phase 5 shell starting (all 9 cards) | theme={} opacity={:?} scale={:?} placement={:?}",
            cfg.theme.display_name(),
            cfg.opacity_preset,
            cfg.ui_scale,
            cfg.layout_placement
        );
    }

    let mut initial_batt_mon = BatteryMonitor::new();
    let initial_batt = initial_batt_mon.poll();
    let initial_on_battery = initial_batt.has_battery && !initial_batt.on_ac;

    let on_battery_atomic = Arc::new(AtomicBool::new(initial_on_battery));
    let visibility_mask = Arc::new(AtomicU32::new(CardVisibilityMask::from_config(&cfg).bits()));
    let hud_hidden_atomic = Arc::new(AtomicBool::new(false));

    let probe = Rc::new(DisplayProbe::start(
        debug_desktop,
        Arc::clone(&on_battery_atomic),
    ));
    let tray = Rc::new(SystemTray::start("SlateHUD"));
    tray.set_autostart_enabled(is_autostart_enabled());
    tray.set_privacy_mode(cfg.privacy_mode);
    tray.set_hud_hidden(false);
    tray.set_profiles(build_tray_profiles(&cfg));
    let accent_watcher = Rc::new(AccentWatcher::start());

    let vis_engine = Rc::new(VisualizerEngine::start(
        initial_on_battery,
        cfg.visualizer_battery_saver,
    ));
    vis_engine.set_decay(cfg.visualizer_decay);
    let media_engine = Rc::new(MediaEngine::start_with_visibility(
        cache_dir.clone(),
        Arc::clone(&visibility_mask),
    ));
    let audio_ctrl = AudioController::start()
        .map_err(|err| eprintln!("[audio] Core Audio unavailable: {err:#}"))
        .ok()
        .map(Arc::new);

    let initial_display = probe.snapshot();
    let initial_accent = accent_watcher.current();
    let initial_media = media_engine.snapshot();
    let initial_media_cover_exists = initial_media
        .cover_path
        .as_ref()
        .is_some_and(|p| p.is_file());
    let initial_audio = audio_ctrl
        .as_ref()
        .map(|c| c.state())
        .unwrap_or_default();

    let (worker_tx, worker_rx) = bounded::<WorkerCommand>(32);
    let (tick_tx, tick_rx) = bounded::<Box<TelemetryTick>>(8);
    let (cfg_tx, cfg_rx) = bounded::<Config>(8);
    let (dns_fb_tx, dns_fb_rx) = bounded::<String>(8);
    let (shortcut_tx, shortcut_rx) = bounded::<ShortcutTaskResult>(4);
    let (config_dialog_tx, config_dialog_rx) = bounded::<ConfigDialogResult>(4);
    let (app_pick_tx, app_pick_rx) = bounded::<Result<Option<std::path::PathBuf>, String>>(4);
    let (game_pick_tx, game_pick_rx) = bounded::<GamePickResult>(4);
    let (apps_scan_tx, apps_scan_rx) = bounded::<AppScanReport>(4);
    let (games_scan_tx, games_scan_rx) = bounded::<GameScanReport>(4);
    let (updater_tx, updater_rx) = bounded::<UpdaterEvent>(32);

    let updater_state = UpdaterState::load_and_reconcile(
        detect_install_kind(),
        current_app_version(),
        default_update_state_path(),
        default_updates_dir(),
        cfg.update_channel,
        updater_tx,
    );

    let telemetry_poll_ms_atomic = Arc::new(AtomicU32::new(cfg.telemetry_poll_ms));
    let slow_poll_on_battery_atomic = Arc::new(AtomicBool::new(cfg.slow_poll_on_battery));
    let dns_applying = Arc::new(AtomicBool::new(false));
    let shortcut_busy = Arc::new(AtomicBool::new(false));
    let config_dialog_open = Arc::new(AtomicBool::new(false));
    let app_dialog_open = Arc::new(AtomicBool::new(false));
    let game_dialog_open = Arc::new(AtomicBool::new(false));
    let worker_stop = Arc::new(AtomicBool::new(false));

    let initial_ping_interval_ms = u64::from(cfg.effective_telemetry_poll_ms(initial_on_battery));
    let ping_worker = Arc::new(PingWorker::start(
        cfg.net_ping_enabled,
        cfg.effective_ping_host().to_string(),
        initial_ping_interval_ms,
        Arc::clone(&visibility_mask),
    ));

    let worker_handle = {
        let cfg_clone = cfg.clone();
        let cfg_path_clone = cfg_path.clone();
        let cache_dir_clone = cache_dir.clone();
        let initial_batt_worker = initial_batt.clone();
        let poll_ms_worker = Arc::clone(&telemetry_poll_ms_atomic);
        let slow_batt_worker = Arc::clone(&slow_poll_on_battery_atomic);
        let vis_mask_worker = Arc::clone(&visibility_mask);
        let hud_hidden_worker = Arc::clone(&hud_hidden_atomic);
        let on_batt_worker = Arc::clone(&on_battery_atomic);
        let ping_worker_bg = Arc::clone(&ping_worker);
        let stop_worker = Arc::clone(&worker_stop);
        thread::Builder::new()
            .name("slate-telemetry-worker".to_string())
            .spawn(move || {
                run_telemetry_worker(
                    cfg_clone,
                    cfg_path_clone,
                    cache_dir_clone,
                    worker_rx,
                    tick_tx,
                    cfg_tx,
                    initial_batt_mon,
                    initial_batt_worker,
                    poll_ms_worker,
                    slow_batt_worker,
                    vis_mask_worker,
                    hud_hidden_worker,
                    on_batt_worker,
                    ping_worker_bg,
                    stop_worker,
                );
            })
            .expect("failed to spawn slate-telemetry-worker thread")
    };
    let worker_handle = Rc::new(RefCell::new(Some(worker_handle)));

    // Single bridge thread multiplexing all background crossbeam channels onto gpui's async channel.
    // Crucially drops redundant Visualizer snapshots while Idle or Suspended so the UI thread sleeps 0% CPU.
    let (bridge_tx, bridge_rx) = async_channel::bounded::<ShellEvent>(64);
    let display_rx = probe.events().clone();
    let tray_rx = tray.events().clone();
    let accent_rx = accent_watcher.events().clone();
    let vis_rx = vis_engine.events().clone();
    let mut media_rx = media_engine.events().clone();
    let mut audio_rx = audio_ctrl
        .as_ref()
        .map(|c| c.events().clone())
        .unwrap_or_else(never);

    thread::Builder::new()
        .name("slate-event-bridge".to_string())
        .spawn(move || {
            let mut last_vis_mode: Option<VisualizerMode> = None;
            let mut last_vis_bands: [f32; VIS_BAND_COUNT] = [0.0; VIS_BAND_COUNT];
            let mut last_vis_loopback = false;

            loop {
                let ev = select! {
                    recv(display_rx) -> msg => match msg {
                        Ok(ev) => ShellEvent::Display(Box::new(ev)),
                        Err(_) => break,
                    },
                    recv(tray_rx) -> msg => match msg {
                        Ok(ev) => ShellEvent::Tray(ev),
                        Err(_) => break,
                    },
                    recv(accent_rx) -> msg => match msg {
                        Ok(rgb) => ShellEvent::Accent(rgb),
                        Err(_) => break,
                    },
                    recv(vis_rx) -> msg => match msg {
                        Ok(snap) => {
                            let mode_changed = last_vis_mode != Some(snap.mode);
                            let loopback_changed = last_vis_loopback != snap.loopback_active;
                            let bands_changed = snap.mode.captures_loopback() && snap.bands != last_vis_bands;
                            if !mode_changed && !loopback_changed && !bands_changed {
                                continue;
                            }
                            last_vis_mode = Some(snap.mode);
                            last_vis_loopback = snap.loopback_active;
                            last_vis_bands = snap.bands;
                            ShellEvent::Visualizer(snap)
                        }
                        Err(_) => break,
                    },
                    recv(media_rx) -> msg => match msg {
                        Ok(snap) => ShellEvent::Media(Box::new(snap)),
                        Err(_) => {
                            media_rx = never();
                            continue;
                        }
                    },
                    recv(audio_rx) -> msg => match msg {
                        Ok(ep) => ShellEvent::Audio(ep),
                        Err(_) => {
                            audio_rx = never();
                            continue;
                        }
                    },
                    recv(apps_scan_rx) -> msg => match msg {
                        Ok(rep) => ShellEvent::AppsScanned(Box::new(rep)),
                        Err(_) => break,
                    },
                    recv(games_scan_rx) -> msg => match msg {
                        Ok(rep) => ShellEvent::GamesScanned(Box::new(rep)),
                        Err(_) => break,
                    },
                    recv(tick_rx) -> msg => match msg {
                        Ok(tick) => ShellEvent::Telemetry(tick),
                        Err(_) => break,
                    },
                    recv(cfg_rx) -> msg => match msg {
                        Ok(c) => ShellEvent::ConfigReloaded(Box::new(c)),
                        Err(_) => break,
                    },
                    recv(dns_fb_rx) -> msg => match msg {
                        Ok(s) => ShellEvent::DnsFeedback(s),
                        Err(_) => break,
                    },
                    recv(shortcut_rx) -> msg => match msg {
                        Ok(r) => ShellEvent::ShortcutUpdated(r),
                        Err(_) => break,
                    },
                    recv(config_dialog_rx) -> msg => match msg {
                        Ok(r) => ShellEvent::ConfigDialog(r),
                        Err(_) => break,
                    },
                    recv(app_pick_rx) -> msg => match msg {
                        Ok(r) => ShellEvent::AppPicked(r),
                        Err(_) => break,
                    },
                    recv(game_pick_rx) -> msg => match msg {
                        Ok(r) => ShellEvent::GamePicked(r),
                        Err(_) => break,
                    },
                    recv(updater_rx) -> msg => match msg {
                        Ok(ev) => ShellEvent::Updater(Box::new(ev)),
                        Err(_) => break,
                    },
                };
                if bridge_tx.send_blocking(ev).is_err() {
                    break;
                }
            }
        })
        .expect("failed to spawn slate-event-bridge thread");

    let init_media_idle = initial_media.state == PlaybackState::Stopped
        && (initial_media.session_count == 0 || initial_media.title == "No Track Playing");
    let initial_plan = plan_layout(&LayoutInput {
        preferred_scale: cfg.ui_scale,
        force_wrap: cfg.layout_wrap,
        net_history: cfg.net_history,
        sys_history: cfg.sys_history,
        net_ping_enabled: cfg.net_ping_enabled,
        disk_count: cfg.disk_drives.len(),
        stat_card_style: cfg.stat_card_style,
        media_height_override: (cfg.media_compact_idle && init_media_idle)
            .then_some(MEDIA_COMPACT_IDLE_H),
        card_visibility: CardVisibility::from_config(
            &cfg,
            initial_batt.has_battery,
            cfg.show_visualizer && !cfg.visualizer_auto_hide,
        ),
        ..Default::default()
    });

    gpui_platform::application()
        .with_quit_mode(QuitMode::Explicit)
        .run(move |cx: &mut App| {
            let instance_guard = Rc::new(RefCell::new(instance_guard));
            let state = Rc::new(RefCell::new(AppState {
                cfg,
                cfg_path,
                cache_dir,
                data_dir,
                windows_accent: initial_accent,
                monitors: initial_display.monitors,
                fullscreen: initial_display.fullscreen,
                layout_plan: initial_plan,
                visualizer_hidden: false,
                hud_covered_by_fullscreen: false,
                headless_hidden: false,
                hud_hidden: false,
                hud_hidden_atomic: Arc::clone(&hud_hidden_atomic),
                hotkey_states: default_hotkey_states(),
                applied_layout: None,
                vis_caps_active: false,
                cpu: Default::default(),
                gpu: None,
                ram: Default::default(),
                pagefile: None,
                disks: Default::default(),
                network: Default::default(),
                battery: initial_batt,
                usage: Default::default(),
                visualizer: VisualizerSnapshot::default(),
                last_wan_v4_at: "Never".to_string(),
                last_wan_v6_at: "Never".to_string(),
                last_manual_refresh: None,
                dns_status_note: None,
                dns_applying: Arc::clone(&dns_applying),
                shortcut_busy: Arc::clone(&shortcut_busy),
                config_backup_status: None,
                config_dialog_open: Arc::clone(&config_dialog_open),
                app_dialog_open: Arc::clone(&app_dialog_open),
                game_dialog_open: Arc::clone(&game_dialog_open),
                config_save_gen: Arc::new(AtomicU64::new(0)),
                config_written_gen: Arc::new(AtomicU64::new(0)),
                config_save_pending: false,
                config_save_lock: Arc::new(Mutex::new(())),
                tile_saver: AsyncFileSaver::default(),
                telemetry_poll_ms_atomic: Arc::clone(&telemetry_poll_ms_atomic),
                slow_poll_on_battery_atomic: Arc::clone(&slow_poll_on_battery_atomic),
                visibility_mask: Arc::clone(&visibility_mask),
                media: initial_media,
                media_cover_exists: initial_media_cover_exists,
                audio: initial_audio,
                notes_store,
                apps_catalog,
                apps_custom_order,
                apps_scanning: false,
                apps_rescan_pending: false,
                games_catalog,
                games_custom_order,
                games_launch_args,
                games_scanning: false,
                games_rescan_pending: false,
                cpu_history: Default::default(),
                gpu_history: Default::default(),
                net_down_history: Default::default(),
                net_up_history: Default::default(),
                net_down_peak: 10_240.0,
                net_up_peak: 10_240.0,
                pins: BTreeMap::new(),
                windows: BTreeMap::new(),
                menu: ContextMenuController::default(),
                settings: SettingsController::default(),
                quick_note_window: None,
                quick_note_entity_id: None,
                quick_note_hwnd: None,
                quick_note_last_is_dark: false,
                quick_note_icon_guard: None,
                quick_note_opening: Rc::new(Cell::new(false)),
                worker_tx: worker_tx.clone(),
                dns_feedback_tx: dns_fb_tx.clone(),
                shortcut_tx: shortcut_tx.clone(),
                config_dialog_tx: config_dialog_tx.clone(),
                app_pick_tx: app_pick_tx.clone(),
                game_pick_tx: game_pick_tx.clone(),
                apps_scan_tx: apps_scan_tx.clone(),
                games_scan_tx: games_scan_tx.clone(),
                tray: Rc::clone(&tray),
                probe: Rc::clone(&probe),
                vis_engine: Rc::clone(&vis_engine),
                media_engine: Rc::clone(&media_engine),
                audio_ctrl: audio_ctrl.clone(),
                ping_worker: Arc::clone(&ping_worker),
                updater: updater_state,
                system_view: None,
                disks_view: None,
                network_view: None,
                battery_view: None,
                visualizer_view: None,
                now_playing_view: None,
                notes_view: None,
                apps_view: None,
                games_view: None,
            }));

            // Sync configured global hotkeys on startup.
            sync_hotkeys(&state);

            // Wire tooltip suppression notifications across all 9 cards whenever menu visibility flips.
            {
                let st_vis = Rc::clone(&state);
                let menu_ctrl = state.borrow().menu.clone();
                menu_ctrl.set_visibility_callback(move |_open, cx| {
                    notify_all_cards(&st_vis, cx);
                });
            }

            // Cleanly stop updater, flush config + UsageTracker, stop workers, dismiss menu,
            // tear down tray, release SingleInstanceGuard, and run verified update handoff.
            let state_quit = Rc::clone(&state);
            let worker_tx_quit = worker_tx.clone();
            let worker_stop_quit = Arc::clone(&worker_stop);
            let worker_handle_quit = Rc::clone(&worker_handle);
            let ping_worker_quit = Arc::clone(&ping_worker);
            let tray_quit = Rc::clone(&tray);
            let instance_guard_quit = Rc::clone(&instance_guard);
            let accent_keep = Rc::clone(&accent_watcher);
            cx.on_app_quit(move |cx| {
                let _ = &accent_keep;
                let updater_worker = state_quit.borrow_mut().updater.cancel_and_take_worker();
                if let Some(h) = updater_worker {
                    let _ = h.join();
                }
                close_quick_note_window(&state_quit, cx);
                close_settings_window(&state_quit, cx);
                dismiss_menu(&state_quit, cx);
                state_quit.borrow_mut().flush_config_save_sync(false);
                state_quit.borrow().tile_saver.flush_sync();
                worker_stop_quit.store(true, Ordering::SeqCst);
                let _ = worker_tx_quit.send(WorkerCommand::Shutdown);
                ping_worker_quit.shutdown();
                if let Some(h) = worker_handle_quit.borrow_mut().take() {
                    let _ = h.join();
                }
                let drained_pins = std::mem::take(&mut state_quit.borrow_mut().pins);
                drop(drained_pins);
                tray_quit.shutdown();
                drop(instance_guard_quit.borrow_mut().take());

                let handoff = {
                    let mut st = state_quit.borrow_mut();
                    let auto_enabled = st.cfg.auto_update_enabled;
                    let channel = st.cfg.update_channel;
                    st.updater.take_quit_handoff(auto_enabled, channel)
                };
                if let Some(handoff) = handoff {
                    let current_exe = std::env::current_exe().ok();
                    if let Err(err) = execute_update_handoff(&handoff, current_exe.as_deref()) {
                        eprintln!("[updater] handoff failed: {err:#}");
                    }
                }
                async {}
            })
            .detach();

            let open_card = |card: CardId| {
                let r = state.borrow().layout_plan.rect(card);
                (r.width, r.height)
            };

            let (sys_w, sys_h) = open_card(CardId::System);
            let (disk_w, disk_h) = open_card(CardId::Disks);
            let (net_w, net_h) = open_card(CardId::Network);
            let (batt_w, batt_h) = open_card(CardId::Battery);
            let (vis_w, vis_h) = open_card(CardId::Visualizer);
            let (np_w, np_h) = open_card(CardId::NowPlaying);
            let (notes_w, notes_h) = open_card(CardId::Notes);
            let (apps_w, apps_h) = open_card(CardId::Apps);
            let (games_w, games_h) = open_card(CardId::Games);

            let open_sys = {
                let st = Rc::clone(&state);
                cx.open_window(widget_window_options(sys_w, sys_h), move |window, cx| {
                    if let Some(hwnd) = extract_win32_hwnd(window)
                        && let Ok(pin) = DesktopWidgetPin::attach(hwnd, "System", debug_desktop)
                    {
                        st.borrow_mut().pins.insert(CardId::System, pin);
                    }
                    let v = cx.new(|_| SystemCardView::new(Rc::clone(&st)));
                    st.borrow_mut().system_view = Some(v.clone());
                    v
                })
            };
            let open_disks = {
                let st = Rc::clone(&state);
                cx.open_window(widget_window_options(disk_w, disk_h), move |window, cx| {
                    if let Some(hwnd) = extract_win32_hwnd(window)
                        && let Ok(pin) = DesktopWidgetPin::attach(hwnd, "Disks", debug_desktop)
                    {
                        st.borrow_mut().pins.insert(CardId::Disks, pin);
                    }
                    let v = cx.new(|_| DisksCardView::new(Rc::clone(&st)));
                    st.borrow_mut().disks_view = Some(v.clone());
                    v
                })
            };
            let open_net = {
                let st = Rc::clone(&state);
                cx.open_window(widget_window_options(net_w, net_h), move |window, cx| {
                    if let Some(hwnd) = extract_win32_hwnd(window)
                        && let Ok(pin) = DesktopWidgetPin::attach(hwnd, "Network", debug_desktop)
                    {
                        st.borrow_mut().pins.insert(CardId::Network, pin);
                    }
                    let v = cx.new(|cx| NetworkCardView::new(Rc::clone(&st), cx));
                    st.borrow_mut().network_view = Some(v.clone());
                    v
                })
            };
            let open_batt = {
                let st = Rc::clone(&state);
                cx.open_window(widget_window_options(batt_w, batt_h), move |window, cx| {
                    if let Some(hwnd) = extract_win32_hwnd(window)
                        && let Ok(pin) = DesktopWidgetPin::attach(hwnd, "Battery", debug_desktop)
                    {
                        st.borrow_mut().pins.insert(CardId::Battery, pin);
                    }
                    let v = cx.new(|_| BatteryCardView::new(Rc::clone(&st)));
                    st.borrow_mut().battery_view = Some(v.clone());
                    v
                })
            };
            let open_vis = {
                let st = Rc::clone(&state);
                cx.open_window(widget_window_options(vis_w, vis_h), move |window, cx| {
                    if let Some(hwnd) = extract_win32_hwnd(window)
                        && let Ok(pin) =
                            DesktopWidgetPin::attach(hwnd, "Visualizer", debug_desktop)
                    {
                        st.borrow_mut().pins.insert(CardId::Visualizer, pin);
                    }
                    let v = cx.new(|_| VisualizerCardView::new(Rc::clone(&st)));
                    st.borrow_mut().visualizer_view = Some(v.clone());
                    v
                })
            };
            let open_np = {
                let st = Rc::clone(&state);
                cx.open_window(widget_window_options(np_w, np_h), move |window, cx| {
                    if let Some(hwnd) = extract_win32_hwnd(window)
                        && let Ok(pin) =
                            DesktopWidgetPin::attach(hwnd, "NowPlaying", debug_desktop)
                    {
                        st.borrow_mut().pins.insert(CardId::NowPlaying, pin);
                    }
                    let v = cx.new(|_| NowPlayingCardView::new(Rc::clone(&st)));
                    st.borrow_mut().now_playing_view = Some(v.clone());
                    v
                })
            };
            let open_notes = {
                let st = Rc::clone(&state);
                cx.open_window(
                    widget_window_options(notes_w, notes_h),
                    move |window, cx| {
                        if let Some(hwnd) = extract_win32_hwnd(window)
                            && let Ok(pin) = DesktopWidgetPin::attach(hwnd, "Notes", debug_desktop)
                        {
                            st.borrow_mut().pins.insert(CardId::Notes, pin);
                        }
                        let v = cx.new(|cx| NotesCardView::new(Rc::clone(&st), cx));
                        st.borrow_mut().notes_view = Some(v.clone());
                        v
                    },
                )
            };
            let open_apps = {
                let st = Rc::clone(&state);
                cx.open_window(widget_window_options(apps_w, apps_h), move |window, cx| {
                    if let Some(hwnd) = extract_win32_hwnd(window)
                        && let Ok(pin) = DesktopWidgetPin::attach(hwnd, "Apps", debug_desktop)
                    {
                        st.borrow_mut().pins.insert(CardId::Apps, pin);
                    }
                    let v = cx.new(|cx| AppsCardView::new(Rc::clone(&st), cx));
                    st.borrow_mut().apps_view = Some(v.clone());
                    v
                })
            };
            let open_games = {
                let st = Rc::clone(&state);
                cx.open_window(
                    widget_window_options(games_w, games_h),
                    move |window, cx| {
                        if let Some(hwnd) = extract_win32_hwnd(window)
                            && let Ok(pin) = DesktopWidgetPin::attach(hwnd, "Games", debug_desktop)
                        {
                            st.borrow_mut().pins.insert(CardId::Games, pin);
                        }
                        let v = cx.new(|cx| GamesCardView::new(Rc::clone(&st), cx));
                        st.borrow_mut().games_view = Some(v.clone());
                        v
                    },
                )
            };

            let state_after_open = Rc::clone(&state);
            cx.spawn(async move |cx: &mut AsyncApp| {
                let mut opened = Vec::with_capacity(9);
                for (id, fut_res) in [
                    (CardId::System, open_sys.await.map(Into::into)),
                    (CardId::Disks, open_disks.await.map(Into::into)),
                    (CardId::Network, open_net.await.map(Into::into)),
                    (CardId::Battery, open_batt.await.map(Into::into)),
                    (CardId::Visualizer, open_vis.await.map(Into::into)),
                    (CardId::NowPlaying, open_np.await.map(Into::into)),
                    (CardId::Notes, open_notes.await.map(Into::into)),
                    (CardId::Apps, open_apps.await.map(Into::into)),
                    (CardId::Games, open_games.await.map(Into::into)),
                ] {
                    match fut_res {
                        Ok(h) => opened.push((id, h)),
                        Err(err) => {
                            eprintln!("[slate-app] failed to open {}: {err:#}", id.as_str());
                            cx.update(|cx| cx.quit());
                            return;
                        }
                    }
                }

                cx.update(|cx| {
                    let uncovered = {
                        let mut st = state_after_open.borrow_mut();
                        for (id, h) in opened {
                            st.windows.insert(id, h);
                        }
                        let uncovered = st.apply_layout();
                        // Trigger initial async scans when no cached catalog exists or cache version bumped.
                        if apps_needs_scan {
                            st.spawn_apps_scan();
                        }
                        if games_needs_scan {
                            st.spawn_games_scan();
                        }
                        uncovered
                    };
                    sync_all_viewports(&state_after_open, cx);
                    if uncovered {
                        refresh_cards_after_uncover(&state_after_open, cx);
                    } else {
                        notify_all_cards(&state_after_open, cx);
                    }
                });
                if debug_desktop {
                    eprintln!("[slate-app] all 9 SlateHUD cards opened, sized, and pinned");
                }
            })
            .detach();

            // One-shot 15 s startup auto-update check (exits immediately after checking throttle — 0% idle).
            let state_auto_update = Rc::clone(&state);
            cx.spawn(async move |cx: &mut AsyncApp| {
                cx.background_executor()
                    .timer(Duration::from_secs(15))
                    .await;
                cx.update(|cx| {
                    let started = {
                        let mut st = state_auto_update.borrow_mut();
                        let enabled = st.cfg.auto_update_enabled;
                        let channel = st.cfg.update_channel;
                        if st
                            .updater
                            .should_run_startup_auto_check(now_unix_secs(), enabled)
                        {
                            st.updater.start_check(channel, true)
                        } else {
                            false
                        }
                    };
                    if started {
                        notify_settings(&state_auto_update, cx);
                    }
                });
            })
            .detach();

            // Periodic 30 s Notes rollover check (04:00 daily reset; zero repaints unless changed).
            let state_rollover = Rc::clone(&state);
            cx.spawn(async move |cx: &mut AsyncApp| {
                loop {
                    cx.background_executor()
                        .timer(Duration::from_secs(30))
                        .await;
                    let changed = {
                        let mut st = state_rollover.borrow_mut();
                        let hour = st.cfg.daily_reset_hour;
                        st.notes_store.set_reset_hour(hour);
                        st.notes_store
                            .rollover_if_needed(&Zoned::now())
                            .map(|r| r.changed())
                            .unwrap_or(false)
                    };
                    if changed {
                        cx.update(|cx| notify_card(&state_rollover, CardId::Notes, cx));
                    }
                }
            })
            .detach();

            // Event-driven UI loop: completely idle until a real event arrives.
            let state_ev = Rc::clone(&state);
            let dns_clear_gen = Rc::new(Cell::new(0u64));
            cx.spawn(async move |cx: &mut AsyncApp| {
                while let Ok(ev) = bridge_rx.recv().await {
                    match ev {
                        ShellEvent::Display(display_ev) => {
                            let st = Rc::clone(&state_ev);
                            cx.update(|cx| {
                                let monitors_changed =
                                    matches!(*display_ev, DisplayEvent::MonitorsChanged(_));
                                let (
                                    changed,
                                    uncovered,
                                    hud_covered,
                                    vis_hidden,
                                    has_monitors,
                                    hud_hidden,
                                ) = {
                                    let mut s = st.borrow_mut();
                                    match *display_ev {
                                        DisplayEvent::MonitorsChanged(monitors) => {
                                            s.monitors = monitors;
                                            let (chg, unc) = s.apply_layout_if_changed();
                                            (
                                                chg,
                                                unc,
                                                s.hud_covered_by_fullscreen,
                                                s.hud_hidden
                                                    || s.visualizer_hidden
                                                    || !s.cfg.show_visualizer,
                                                !s.monitors.is_empty(),
                                                s.hud_hidden,
                                            )
                                        }
                                        DisplayEvent::FullscreenStableChanged(fs) => {
                                            s.fullscreen = fs;
                                            let (chg, unc) = s.apply_layout_if_changed();
                                            (
                                                chg,
                                                unc,
                                                s.hud_covered_by_fullscreen,
                                                s.hud_hidden
                                                    || s.visualizer_hidden
                                                    || !s.cfg.show_visualizer,
                                                !s.monitors.is_empty(),
                                                s.hud_hidden,
                                            )
                                        }
                                        DisplayEvent::FullscreenRawChanged(fs) => {
                                            s.fullscreen = fs;
                                            (
                                                false,
                                                false,
                                                s.hud_covered_by_fullscreen,
                                                s.hud_hidden
                                                    || s.visualizer_hidden
                                                    || !s.cfg.show_visualizer,
                                                !s.monitors.is_empty(),
                                                s.hud_hidden,
                                            )
                                        }
                                    }
                                };
                                if monitors_changed && has_monitors && !hud_hidden {
                                    let _ = repin_all_widgets("monitors_changed");
                                }
                                if vis_hidden {
                                    reset_visualizer_if_hidden(&st, cx);
                                }
                                if changed {
                                    sync_all_viewports(&st, cx);
                                    if uncovered {
                                        refresh_cards_after_uncover(&st, cx);
                                    } else if !hud_covered {
                                        notify_all_cards(&st, cx);
                                    }
                                } else if uncovered {
                                    refresh_cards_after_uncover(&st, cx);
                                }
                                if monitors_changed {
                                    notify_settings(&st, cx);
                                }
                            });
                        }
                        ShellEvent::Tray(tray_ev) => {
                            let st = Rc::clone(&state_ev);
                            match tray_ev {
                                TrayEvent::OpenSettings => {
                                    cx.update(|cx| open_settings_window(&st, cx));
                                }
                                TrayEvent::SelectProfile(name) => {
                                    cx.update(|cx| {
                                        mutate_config(&st, cx, |c| {
                                            let _ = c.apply_profile(&name);
                                        });
                                        refresh_all_settings_inputs(&st, cx);
                                    });
                                }
                                TrayEvent::ToggleHudVisibility => {
                                    cx.update(|cx| toggle_hud_visibility(&st, cx));
                                }
                                TrayEvent::ReloadLayout => {
                                    cx.update(|cx| reload_layout_shell(&st, "tray_reload", cx));
                                }
                                TrayEvent::TogglePrivacyMode => {
                                    cx.update(|cx| {
                                        mutate_config(&st, cx, |c| {
                                            c.privacy_mode = !c.privacy_mode;
                                        });
                                    });
                                }
                                TrayEvent::ToggleAutostart => {
                                    let next = !is_autostart_enabled();
                                    match set_autostart_enabled(next) {
                                        Ok(()) => {
                                            st.borrow().tray.set_autostart_enabled(next);
                                            cx.update(|cx| notify_settings(&st, cx));
                                        }
                                        Err(err) => {
                                            eprintln!("[autostart] failed to update Run key: {err:#}");
                                        }
                                    }
                                }
                                TrayEvent::DisplayTopologyChanged => {
                                    st.borrow().probe.request_refresh();
                                }
                                TrayEvent::Hotkey(action) => {
                                    cx.update(|cx| dispatch_hotkey_action(&st, action, cx));
                                }
                                TrayEvent::HotkeysSynced(report) => {
                                    cx.update(|cx| {
                                        st.borrow_mut().apply_hotkeys_synced(&report);
                                        notify_settings(&st, cx);
                                    });
                                }
                                TrayEvent::Quit => {
                                    cx.update(|cx| {
                                        st.borrow_mut()
                                            .updater
                                            .set_quit_trigger(QuitTrigger::UserTrayQuit);
                                        cx.quit();
                                    });
                                    break;
                                }
                                TrayEvent::ExternalQuit => {
                                    cx.update(|cx| {
                                        st.borrow_mut()
                                            .updater
                                            .set_quit_trigger(QuitTrigger::ExternalQuit);
                                        cx.quit();
                                    });
                                    break;
                                }
                            }
                        }
                        ShellEvent::Accent(rgb) => {
                            let st = Rc::clone(&state_ev);
                            cx.update(|cx| {
                                let is_accent_theme = {
                                    let mut s = st.borrow_mut();
                                    s.windows_accent = rgb;
                                    s.cfg.theme == ThemeId::WindowsAccent
                                        && s.cfg.custom_accent_hex.is_none()
                                };
                                if is_accent_theme {
                                    notify_all_cards(&st, cx);
                                    notify_settings(&st, cx);
                                    notify_quick_note(&st, cx);
                                }
                            });
                        }
                        ShellEvent::Visualizer(snap) => {
                            let st = Rc::clone(&state_ev);
                            cx.update(|cx| {
                                let (vis_v, hidden_or_suspended, relayout, uncovered) = {
                                    let mut s = st.borrow_mut();
                                    let prev_vis = s.visualizer_effective_visible();
                                    let prev_caps = s.vis_caps_active;
                                    s.visualizer = snap;
                                    if s.hud_hidden
                                        || !s.cfg.show_visualizer
                                        || s.visualizer_hidden
                                        || s.visualizer.mode == VisualizerMode::Suspended
                                    {
                                        s.vis_caps_active = false;
                                        let next_vis = s.visualizer_effective_visible();
                                        let r = !s.hud_hidden
                                            && s.cfg.visualizer_auto_hide
                                            && (prev_vis != next_vis || prev_caps);
                                        let uncovered = if r { s.apply_layout() } else { false };
                                        (s.visualizer_view.clone(), true, r, uncovered)
                                    } else {
                                        let next_vis = s.visualizer_effective_visible();
                                        // If PeakCaps is still decaying when auto-hide would hide,
                                        // VisualizerCardView handles hiding after caps hit 0.
                                        let r = s.cfg.visualizer_auto_hide
                                            && prev_vis != next_vis
                                            && !s.vis_caps_active;
                                        let uncovered = if r { s.apply_layout() } else { false };
                                        (s.visualizer_view.clone(), false, r, uncovered)
                                    }
                                };
                                if let Some(v) = vis_v {
                                    if hidden_or_suspended {
                                        v.update(cx, |view, cx| {
                                            view.reset_hidden_state();
                                            cx.notify();
                                        });
                                    } else {
                                        v.update(cx, |view, cx| view.on_visualizer_snapshot(cx));
                                    }
                                }
                                if relayout {
                                    sync_all_viewports(&st, cx);
                                    if uncovered {
                                        refresh_cards_after_uncover(&st, cx);
                                    } else {
                                        notify_card(&st, CardId::Apps, cx);
                                        notify_card(&st, CardId::Visualizer, cx);
                                    }
                                }
                            });
                        }
                        ShellEvent::Media(snap) => {
                            let st = Rc::clone(&state_ev);
                            cx.update(|cx| {
                                let (relayout, uncovered, accent_changed, covered) = {
                                    let mut s = st.borrow_mut();
                                    let prev_idle = s.media_is_idle();
                                    let prev_accent = s.effective_media_accent();
                                    if snap.cover_path != s.media.cover_path
                                        || (!s.media_cover_exists && snap.cover_path.is_some())
                                    {
                                        s.media_cover_exists = snap
                                            .cover_path
                                            .as_ref()
                                            .is_some_and(|p| p.is_file());
                                    }
                                    s.media = *snap;
                                    if s.hud_covered_by_fullscreen || s.hud_hidden {
                                        (false, false, false, true)
                                    } else {
                                        let next_idle = s.media_is_idle();
                                        let next_accent = s.effective_media_accent();
                                        let r = s.cfg.show_now_playing
                                            && s.cfg.media_compact_idle
                                            && prev_idle != next_idle;
                                        let uncovered = if r { s.apply_layout() } else { false };
                                        (r, uncovered, prev_accent != next_accent, false)
                                    }
                                };
                                if !covered {
                                    if relayout {
                                        sync_all_viewports(&st, cx);
                                        if uncovered {
                                            refresh_cards_after_uncover(&st, cx);
                                        } else {
                                            notify_card(&st, CardId::Apps, cx);
                                            notify_card(&st, CardId::Visualizer, cx);
                                        }
                                    }
                                    if !uncovered {
                                        notify_card(&st, CardId::NowPlaying, cx);
                                        if accent_changed && !relayout {
                                            notify_card(&st, CardId::Visualizer, cx);
                                        }
                                    }
                                }
                            });
                        }
                        ShellEvent::Audio(ep) => {
                            let st = Rc::clone(&state_ev);
                            cx.update(|cx| {
                                let should_notify = {
                                    let mut s = st.borrow_mut();
                                    let same = (s.audio.volume - ep.volume).abs() <= 1e-4
                                        && s.audio.muted == ep.muted
                                        && s.audio.device_name == ep.device_name
                                        && s.audio.device_id == ep.device_id;
                                    if same {
                                        false
                                    } else {
                                        s.audio = ep;
                                        !s.hud_covered_by_fullscreen && !s.hud_hidden
                                    }
                                };
                                if should_notify {
                                    notify_card(&st, CardId::NowPlaying, cx);
                                }
                            });
                        }
                        ShellEvent::AppsScanned(report) => {
                            let st = Rc::clone(&state_ev);
                            cx.update(|cx| {
                                let apps_v = {
                                    let mut s = st.borrow_mut();
                                    s.apply_apps_scan_report(*report);
                                    s.apps_view.clone()
                                };
                                if let Some(v) = apps_v {
                                    v.update(cx, |view, _| view.clear_drag());
                                }
                                notify_card(&st, CardId::Apps, cx);
                                notify_settings(&st, cx);
                            });
                        }
                        ShellEvent::GamesScanned(report) => {
                            let st = Rc::clone(&state_ev);
                            cx.update(|cx| {
                                let games_v = {
                                    let mut s = st.borrow_mut();
                                    s.apply_games_scan_report(*report);
                                    s.games_view.clone()
                                };
                                if let Some(v) = games_v {
                                    v.update(cx, |view, _| view.clear_drag());
                                }
                                notify_card(&st, CardId::Games, cx);
                                notify_settings(&st, cx);
                            });
                        }
                        ShellEvent::Telemetry(tick) => {
                            let st = Rc::clone(&state_ev);
                            cx.update(|cx| {
                                let (
                                    batt_vis_changed,
                                    uncovered,
                                    batt_changed,
                                    power_changed,
                                    on_battery,
                                    saver,
                                    sys_v,
                                    disks_v,
                                    net_v,
                                    batt_v,
                                ) = {
                                    let mut s = st.borrow_mut();
                                    let prev_has_batt = s.battery.has_battery;
                                    let prev_on_ac = s.battery.on_ac;
                                    let prev_batt_sig = compute_battery_render_sig(&s.battery);

                                    s.cpu = tick.cpu;
                                    s.gpu = tick.gpu;
                                    s.ram = tick.ram;
                                    s.pagefile = tick.pagefile;
                                    s.disks = tick.disks;
                                    s.network = tick.network;
                                    s.battery = tick.battery;
                                    s.usage = tick.usage;
                                    if let Some(ts) = tick.wan_v4_updated {
                                        s.last_wan_v4_at = ts;
                                    }
                                    if let Some(ts) = tick.wan_v6_updated {
                                        s.last_wan_v6_at = ts;
                                    }

                                    if s.cfg.show_system {
                                        let cpu_val = s.cpu.usage_pct as f32;
                                        let gpu_val = s
                                            .gpu
                                            .as_ref()
                                            .filter(|g| !g.paused_on_battery)
                                            .map(|g| g.usage_pct as f32)
                                            .unwrap_or(0.0);
                                        s.cpu_history.push(cpu_val);
                                        s.gpu_history.push(gpu_val);
                                    }
                                    if s.cfg.show_network {
                                        let down_val = s.network.down_rate_bps as f32;
                                        let up_val = s.network.up_rate_bps as f32;
                                        s.net_down_history.push(down_val);
                                        s.net_up_history.push(up_val);
                                        s.update_net_peaks();
                                    }

                                    let next_batt_sig = compute_battery_render_sig(&s.battery);
                                    let covered = s.hud_covered_by_fullscreen || s.hud_hidden;
                                    let batt_vis =
                                        prev_has_batt != s.battery.has_battery && s.cfg.show_battery;
                                    let uncovered = if batt_vis && !covered {
                                        s.apply_layout()
                                    } else {
                                        false
                                    };
                                    (
                                        batt_vis && !covered,
                                        uncovered,
                                        prev_batt_sig != next_batt_sig,
                                        prev_on_ac != s.battery.on_ac,
                                        s.battery.has_battery && !s.battery.on_ac,
                                        s.cfg.visualizer_battery_saver,
                                        (!covered && s.is_card_visible(CardId::System))
                                            .then(|| s.system_view.clone())
                                            .flatten(),
                                        (!covered && s.is_card_visible(CardId::Disks))
                                            .then(|| s.disks_view.clone())
                                            .flatten(),
                                        (!covered && s.is_card_visible(CardId::Network))
                                            .then(|| s.network_view.clone())
                                            .flatten(),
                                        (!covered && s.is_card_visible(CardId::Battery))
                                            .then(|| s.battery_view.clone())
                                            .flatten(),
                                    )
                                };

                                if batt_vis_changed {
                                    sync_all_viewports(&st, cx);
                                }
                                if power_changed || batt_vis_changed {
                                    let vis_engine = Rc::clone(&st.borrow().vis_engine);
                                    vis_engine.set_power_state(on_battery, saver);
                                    notify_settings(&st, cx);
                                }
                                if uncovered {
                                    refresh_cards_after_uncover(&st, cx);
                                } else {
                                    if let Some(v) = sys_v {
                                        v.update(cx, |view, cx| view.on_telemetry_tick(cx));
                                    }
                                    if let Some(v) = disks_v {
                                        v.update(cx, |view, cx| view.on_telemetry_tick(cx));
                                    }
                                    if let Some(v) = net_v {
                                        v.update(cx, |view, cx| view.on_telemetry_tick(cx));
                                    }
                                    if (batt_changed || batt_vis_changed)
                                        && let Some(v) = batt_v
                                    {
                                        v.update(cx, |view, cx| view.on_telemetry_tick(cx));
                                    }
                                }
                            });
                        }
                        ShellEvent::ConfigReloaded(next_cfg) => {
                            let st = Rc::clone(&state_ev);
                            cx.update(|cx| {
                                apply_hot_reloaded_config(&st, *next_cfg, cx);
                            });
                        }
                        ShellEvent::ShortcutUpdated(res) => {
                            let st = Rc::clone(&state_ev);
                            cx.update(|cx| {
                                apply_shortcut_result(&st, res, cx);
                            });
                        }
                        ShellEvent::ConfigDialog(result) => {
                            let st = Rc::clone(&state_ev);
                            cx.update(|cx| match result.outcome {
                                Ok(ConfigDialogOutcome::Cancelled) => {
                                    notify_settings(&st, cx);
                                }
                                Ok(ConfigDialogOutcome::Exported(path)) => {
                                    st.borrow_mut().config_backup_status = Some((
                                        format!("Exported backup to {}", path.display()),
                                        false,
                                    ));
                                    notify_settings(&st, cx);
                                }
                                Ok(ConfigDialogOutcome::Imported { path, config }) => {
                                    apply_config_replacement(&st, *config, cx);
                                    st.borrow_mut().config_backup_status = Some((
                                        format!("Imported backup from {}", path.display()),
                                        false,
                                    ));
                                    notify_settings(&st, cx);
                                }
                                Err(err) => {
                                    let _ = result.kind;
                                    st.borrow_mut().config_backup_status = Some((err, true));
                                    notify_settings(&st, cx);
                                }
                            });
                        }
                        ShellEvent::AppPicked(res) => {
                            let st = Rc::clone(&state_ev);
                            cx.update(|cx| {
                                match res {
                                    Ok(Some(path)) => {
                                        st.borrow_mut().add_manual_app_from_path(path);
                                    }
                                    Ok(None) => {}
                                    Err(err) => {
                                        eprintln!("[apps] app picker failed: {err}");
                                    }
                                }
                                notify_card(&st, CardId::Apps, cx);
                            });
                        }
                        ShellEvent::GamePicked(pick) => {
                            let st = Rc::clone(&state_ev);
                            cx.update(|cx| {
                                match pick {
                                    GamePickResult::Manual(Ok(Some(path))) => {
                                        st.borrow_mut().add_manual_game_from_path(path);
                                    }
                                    GamePickResult::Manual(Ok(None)) => {}
                                    GamePickResult::Manual(Err(err)) => {
                                        eprintln!("[games] game picker failed: {err}");
                                    }
                                    GamePickResult::OverrideTarget {
                                        game,
                                        result: Ok(Some(chosen)),
                                    } => {
                                        st.borrow_mut().apply_game_target_override(&game, chosen);
                                    }
                                    GamePickResult::OverrideTarget {
                                        result: Ok(None), ..
                                    } => {}
                                    GamePickResult::OverrideTarget {
                                        result: Err(err), ..
                                    } => {
                                        eprintln!("[games] target picker failed: {err}");
                                    }
                                }
                                notify_card(&st, CardId::Games, cx);
                            });
                        }
                        ShellEvent::Updater(updater_ev) => {
                            let st = Rc::clone(&state_ev);
                            cx.update(|cx| {
                                {
                                    let mut s = st.borrow_mut();
                                    let channel = s.cfg.update_channel;
                                    if s.updater.apply_event(*updater_ev, channel)
                                        && let Some(item) = s.updater.cache_save_entry()
                                    {
                                        s.tile_saver.enqueue_and_spawn(vec![item], cx);
                                    }
                                }
                                notify_settings(&st, cx);
                            });
                        }
                        ShellEvent::DnsFeedback(msg) => {
                            let st = Rc::clone(&state_ev);
                            let gen_slot = Rc::clone(&dns_clear_gen);
                            let generation = gen_slot.get().wrapping_add(1);
                            gen_slot.set(generation);
                            cx.update(|cx| {
                                st.borrow_mut().dns_status_note = Some(msg);
                                notify_card(&st, CardId::Network, cx);
                                notify_settings(&st, cx);
                            });
                            let st_clr = Rc::clone(&state_ev);
                            let gen_clr = Rc::clone(&dns_clear_gen);
                            cx.spawn(async move |cx: &mut AsyncApp| {
                                cx.background_executor()
                                    .timer(Duration::from_secs(4))
                                    .await;
                                if gen_clr.get() == generation {
                                    cx.update(|cx| {
                                        st_clr.borrow_mut().dns_status_note = None;
                                        notify_card(&st_clr, CardId::Network, cx);
                                        notify_settings(&st_clr, cx);
                                    });
                                }
                            })
                            .detach();
                        }
                    }
                }
            })
            .detach();
        });
}

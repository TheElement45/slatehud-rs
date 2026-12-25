# SlateHUD (`slatehud-rs` v1.1.2) — Architecture Reference

Deep structural map for AI coding agents. Read [AGENTS.md](../AGENTS.md) first for build commands, guardrails, and task routing. All references use **exact file path + Rust symbol name** (no line numbers).

---

## 1. Workspace Dependency Graph & Crate Responsibilities

```mermaid
flowchart LR
    app["slate-app (#![forbid(unsafe_code)])"]
    win32["slate-win32 (#![deny(unsafe_op_in_unsafe_fn)])"]
    core["slate-core (#![forbid(unsafe_code)])"]
    gpui["gpui 0.3.0 / gpui_platform 0.3.0"]
    winapi["windows 0.62 / WinRT / COM / libloading"]

    app --> core
    app --> win32
    app --> gpui
    win32 --> core
    win32 --> winapi
```

- `crates/slate-core`: Pure domain types, parsers, math/DSP, persistence helpers, and layout solver. Zero Win32 or `gpui` dependencies.
- `crates/slate-win32`: Windows-only (`#![cfg(windows)]`) safe facade over all OS APIs. Depends on `slate-core` for shared domain structs/enums, config, parsers, and `write_bytes_atomic`.
- `crates/slate-app`: Single binary (`slate-app.exe`, deployed as `%LOCALAPPDATA%\SlateHUD\SlateHUD.exe`) hosting the `gpui` shell, 9 widget cards, popup context menu, on-demand Settings window, and CLI subcommands. Zero `unsafe` code.
- Workspace settings (`Cargo.toml`): Rust edition `2024`, version `1.1.2`, release profile `opt-level = 3`, `lto = "thin"`, `codegen-units = 1`, `strip = "symbols"`. Channels use `crossbeam-channel` and `async-channel` (no `tokio`).

---

## 2. Complete File Inventory

### `crates/slate-core/src/` (12 files — `#![forbid(unsafe_code)]`)

| File | Responsibility | Key Symbols |
|---|---|---|
| `crates/slate-core/src/lib.rs` | Crate root enforcing `#![forbid(unsafe_code)]` and re-exporting public APIs. | Re-exports from all 11 submodules |
| `crates/slate-core/src/config.rs` | Hot-reloadable `config.toml` schema, serde defaults, clamping, quick presets, per-section resets, 9 theme palettes, custom DNS parser, and atomic file writer. | `Config`, `ConfigLoader`, `HistoryRing`, `Rgba`, `GradientStop`, `UiScale`, `OpacityPreset`, `LayoutPlacement`, `StatCardStyle`, `SensorProvider`, `TrafficScale`, `DiskDisplayMode`, `DiskIoScale`, `SecondaryContrast`, `VisualizerStyle`, `VisualizerDecay`, `QuickPreset`, `ThemeId`, `ThemePalette`, `CustomDnsEntry`, `parse_custom_dns_input`, `default_config_path`, `default_cache_dir`, `write_bytes_atomic` |
| `crates/slate-core/src/layout.rs` | Pure 3-pass multi-monitor matcher and zero-padding logical layout solver with visibility-driven reflow. | `CardId`, `LogicalRect`, `WorkArea`, `CardVisibility`, `LayoutInput`, `LayoutPlan`, `STAT_CARD_W`, `STAT_CARD_H`, `WIDE_CARD_W`, `MEDIA_CARD_H`, `MEDIA_COMPACT_IDLE_H`, `VISUALIZER_CARD_H`, `BATTERY_CARD_H`, `RESERVED_APPS_CARD_H`, `RESERVED_GAMES_CARD_H`, `RESERVED_NOTES_CARD_H`, `DEFAULT_LAPTOP_SCALE`, `monitor_dpi_scale`, `match_monitor_areas`, `classify_monitor_roles`, `should_relocate_for_fullscreen`, `select_target_monitor`, `suite_row_width`, `fit_scale`, `card_base_height`, `plan_layout`, `resolve_monitor_layout` |
| `crates/slate-core/src/display.rs` | Physical rect math, display snapshot/event types, screenshot-overlay exclusion tokens, and symmetric 2 s fullscreen debouncer. | `PixelRect`, `MonitorKind`, `MonitorInfo`, `CaptureOverlayInfo`, `FullscreenReason`, `FullscreenState`, `DisplaySnapshot`, `DisplayEvent`, `IGNORED_CAPTURE_TOKENS`, `is_ignored_capture_overlay`, `pick_monitor_for_rect`, `frame_covers_monitor`, `FullscreenDebouncer` |
| `crates/slate-core/src/telemetry.rs` | Pure telemetry structs, loopback validator (IPv4/hostname/IPv6 `[::1]`), IP masking, DNS/VPN classification, battery health math, and LHM/HWiNFO/Afterburner parsers. | `SensorSource`, `CpuSnapshot`, `GpuSnapshot`, `RamSnapshot`, `PagefileSnapshot`, `DiskDriveSnapshot`, `DiskIoSnapshot`, `PowerMode`, `BatterySnapshot`, `DnsMode`, `DnsInfo`, `WanIpInfo`, `NetworkSnapshot`, `TelemetrySample`, `ExternalSensorSample`, `ExternalTelemetry`, `ShmParseDiag`, `is_loopback_endpoint`, `mask_ipv4`, `mask_ipv4_tail`, `classify_dns_server`, `detect_vpn_label`, `is_virtual_or_tunnel_nic`, `compute_battery_health`, `next_power_mode`, `resolve_external_telemetry`, `parse_lhm_json`, `select_lhm_telemetry`, `parse_hwinfo_buffer`, `parse_hwinfo_buffer_diag`, `parse_afterburner_buffer`, `parse_afterburner_buffer_diag` |
| `crates/slate-core/src/usage.rs` | Session/Daily (`S/D`) disk and network accumulators, DST-safe logical day calculation, reboot detection, sanity caps, rolling 7d/30d sums, and JSON/CSV persistence. | `UsageScope`, `UsageResetKind`, `UsageState`, `UsageSnapshot`, `UsageTracker`, `HISTORY_DISK_HEADER`, `HISTORY_NET_HEADER`, `civil_day_index`, `compute_usage_day`, `format_history_csv`, `load_csv_into` |
| `crates/slate-core/src/media.rs` | Media playback/audio types, session selection & focus-window scoring, image magic-byte sniffing, 12-bin HSL dominant accent extraction, iTunes query/matching, and cover cache GC. | `PlaybackState`, `RepeatMode`, `MediaControlsCaps`, `MediaSessionInfo`, `MediaSnapshot`, `MediaCommand`, `AudioEndpointState`, `PlayerPreference`, `CoverImageFormat`, `CoverCacheEntry`, `CoverSchedule`, `clean_media_text`, `format_duration_ms`, `interpolate_position_ms`, `calculate_seek_ticks`, `is_music_app`, `is_browser_player`, `friendly_player_name`, `choose_session_index`, `candidate_process_names`, `score_focus_window`, `is_safe_uwp_aumid`, `sniff_image_format`, `cover_filename`, `select_covers_to_delete`, `gc_cover_cache`, `rgb_to_hsl`, `hsl_to_rgb`, `clamp_accent_luminance`, `extract_dominant_accent_rgb`, `extract_dominant_accent_rgba`, `build_itunes_queries`, `percent_encode_query`, `match_itunes_artwork_url` |
| `crates/slate-core/src/visualizer.rs` | 1024-pt radix-2 FFT 36-band logarithmic spectrum analyzer, zero-idle mode state machine, spectrum resampler (`24`/`36`/`48`), and peak-cap tracker. | `VIS_BAND_COUNT`, `VIS_MAX_BAR_COUNT`, `VIS_FFT_SIZE`, `VIS_HOP_SIZE`, `VIS_PEAK_THRESHOLD`, `VIS_SILENCE_TIMEOUT_SECS`, `VIS_ACTIVE_FPS`, `VIS_ECONOMY_FPS`, `VisualizerMode`, `VisualizerStateMachine`, `FrequencyBand`, `SpectrumAnalyzer`, `VisualizerPeakState`, `compute_band_bin_ranges`, `fft_radix2_in_place`, `resample_spectrum`, `render_ascii_bars` |
| `crates/slate-core/src/notes.rs` | 3-page × 5-row Tasks/Notes document model, DST-safe daily rollover, single-step `.undo` snapshot swap, JSON store, and legacy `Page{1..3}.inc` importer. | `NoteItem`, `NotePage`, `NotesDocument`, `NotesRolloverReport`, `NotesSource`, `NotesStore`, `NOTES_PAGE_COUNT`, `NOTES_ROWS_PER_PAGE`, `notes_day`, `default_data_dir`, `default_notes_path`, `notes_undo_path`, `parse_legacy_notes_page_bytes`, `import_legacy_notes_dir`, `load_notes_readonly` |
| `crates/slate-core/src/apps.rs` | Apps Hub models, SHA-256 identity keys, 6 categories, noise/launcher filters, `Shortcuts.csv`/`Preferences.txt` codecs, auto-import ledger, and catalog persistence. | `APP_MAX_FAVORITES`, `APP_CATALOG_VERSION`, `APP_ICON_CACHE_VERSION`, `AppCategory`, `AppShortcutRow`, `AppEntry`, `AppCatalog`, `UrlShortcutInfo`, `ImportLedger`, `sha256_hex`, `app_shortcut_key`, `app_icon_cache_hash`, `categorize_app`, `is_app_noise_name`, `is_app_game_launcher_name`, `is_excluded_app_target_exe`, `is_allowed_app_target_ext`, `is_eligible_app_url_target`, `is_uwp_appsfolder_target`, `expand_env_vars`, `parse_icon_location`, `parse_url_shortcut_ini`, `parse_shortcuts_csv`, `format_shortcuts_csv`, `format_apps_preferences`, `save_apps_preferences`, `build_app_entries`, `enforce_app_favorite_cap`, `ordered_app_favorites`, `save_app_catalog`, `load_app_catalog` |
| `crates/slate-core/src/games.rs` | Game Hub models, Steam VDF/ACF parsers, Epic v1/v2 (16 MiB cap) parsers, HoYoPlay 4-game matcher, standalone exe scorer, exact-ID + substring `Overrides.txt`, merge/dedup, genre cache v3, and Favorites/Prefs/Recent persistence. | `GameCategory`, `GameSourceKind`, `GameRecord`, `PlatformEntry`, `SourceScanResult`, `PinnedGameItem`, `GameCatalog`, `HoyoGameInfo`, `GameOverrideRule`, `ResolvedOverride`, `SteamManifest`, `EpicManifest`, `CandidateExe`, `GenreCache`, `GenreCacheEntry`, `clamp_favorite_limit`, `resolve_pinned_favorites`, `game_id`, `source_id`, `game_icon_cache_hash`, `parse_excluded_drives`, `match_hoyo_folder`, `match_hoyo_exe`, `parse_game_overrides_rules`, `apply_game_override`, `parse_steam_library_folders_vdf`, `parse_steam_appmanifest_acf`, `parse_epic_catalog_cache_json`, `parse_epic_v2_installations_jsonl`, `parse_epic_v1_item_json`, `score_game_exe`, `choose_game_target`, `merge_game_sources`, `categorize_game_by_title`, `resolve_metadata_category`, `save_game_catalog`, `load_game_catalog`, `save_game_favorites`, `save_game_preferences`, `push_recent_game`, `save_recent_games`, `load_recent_games` |
| `crates/slate-core/src/migrate.rs` | Strictly read-only validator and BOM/UTF-16/UTF-8 decoder for legacy Rainmeter SlateHUD skin directories. | `HistoryCsvSummary`, `NotesPageSummary`, `AppPrefEntry`, `GameFavoriteEntry`, `GamePrefEntry`, `GameOverrideEntry`, `MigrationReport`, `decode_text_bytes` (`pub(crate)`), `parse_history_csv`, `merge_history_csv_max`, `parse_notes_page_bytes`, `parse_apps_preferences`, `parse_game_favorites`, `parse_game_preferences`, `parse_game_overrides`, `inspect_rainmeter_dir` |

### `crates/slate-win32/src/` (23 files — `#![cfg(windows)]` `#![deny(unsafe_op_in_unsafe_fn)]`)

| File | Responsibility | Key Symbols |
|---|---|---|
| `crates/slate-win32/src/lib.rs` | Crate root, re-exports, shared RAII kernel/COM/WinRT guards, and UTF-16/window-query helpers. | `OwnedHandle`, `OwnedCoTaskMem`, `ComInitGuard`, `RoInitGuard`, `utf16_nul_to_string`, `pwstr_to_string`, `window_class_name`, `window_title` |
| `crates/slate-win32/src/accent.rs` | Live HKCU Windows accent color reader and `RegNotifyChangeKeyValue` watcher thread (30 s fallback). | `AccentWatcher`, `read_windows_accent_color` |
| `crates/slate-win32/src/audio.rs` | Native Core Audio worker (`IMMDeviceEnumerator`, `IAudioEndpointVolume`, COM notify callbacks, `IPolicyConfig` output switching). | `AudioController`, `EnumeratorNotifyGuard`, `RenderDeviceNotify`, `device_id_string`, `read_device_friendly_name` |
| `crates/slate-win32/src/audio_fft.rs` | Zero-idle WASAPI loopback capture thread feeding `SpectrumAnalyzer`; drops `IAudioClient` on `Idle`/`Suspended`. | `VisualizerEngine`, `VisualizerSnapshot`, `ActiveLoopback` |
| `crates/slate-win32/src/battery.rs` | `GetSystemPowerStatus`, `setupapi` `GUID_DEVCLASS_BATTERY` IOCTLs for health/wear/rate, and `powrprof.dll` power-mode read/set/cycle. | `BatteryMonitor`, `read_power_mode`, `set_power_mode`, `cycle_power_mode` |
| `crates/slate-win32/src/clipboard.rs` | RAII Win32 UTF-16 (`CF_UNICODETEXT`) clipboard writer. | `set_clipboard_text` |
| `crates/slate-win32/src/desktop.rs` | Desktop-layer HWND pinning (`WorkerW`/`Progman` z-order), `SetWindowSubclass` guard, `Win + D` recovery timers, temporary keyboard-focus toggle, popup positioning, and popup dismissal (`WM_ACTIVATE` + short-lived `WH_MOUSE_LL`). | `DesktopDebugStats`, `DesktopWidgetPin`, `PopupDismissGuard`, `PopupOutsideClickGuard`, `repin_all_widgets`, `get_cursor_pos`, `monitor_scale_at_point`, `position_popup_window` |
| `crates/slate-win32/src/display.rs` | Per-Monitor DPI v2 setup, `QueryDisplayConfig` laptop/external monitor enumeration, DWM fullscreen + auto-hide-taskbar probe, and capture-overlay exclusion emitter. | `DisplayProbe`, `ensure_per_monitor_dpi_v2` |
| `crates/slate-win32/src/elevated.rs` | Single-UAC `ShellExecuteExW("runas")` self-elevation for `--apply-dns` and elevated `netsh.exe`/`ipconfig.exe` runner. | `DnsApplyError`, `is_process_elevated`, `apply_dns_direct`, `apply_dns_command` |
| `crates/slate-win32/src/http.rs` | Internal RAII WinHTTP client (no proxy, manual redirect limit, no HTTPS→HTTP downgrade, IPv6 literal handling, byte cap). | `http_get_bytes`, `http_get_bytes_with_redirects` |
| `crates/slate-win32/src/icons.rs` | Embedded `IDI_APP_ICON` loader, window icon/dark-titlebar helpers, 128 px ARGB PNG extractor (`IShellItemImageFactory` for `shell:AppsFolder\`, `SHDefExtractIconW`, `SHGetFileInfoW`), and icon cache GC. | `OwnedHIcon`, `WindowIconGuard`, `ICON_SIZE_PX`, `APP_ICON_RESOURCE_ID`, `load_embedded_icon`, `apply_window_icon`, `set_window_immersive_dark_mode`, `bring_window_to_foreground`, `ensure_fallback_icon`, `extract_icon_png_atomic`, `gc_icon_cache` |
| `crates/slate-win32/src/instance.rs` | Single-instance named mutex, `SlateHUD.OpenSettings` second-launch IPC, COM Start Menu `.lnk` installer, `HKCU\...\Run` autostart toggle, and release console attachment. | `SINGLE_INSTANCE_MUTEX_NAME`, `TRAY_WINDOW_CLASS`, `OPEN_SETTINGS_MESSAGE_NAME`, `SingleInstanceGuard`, `register_open_settings_message`, `notify_running_instance_open_settings`, `start_menu_shortcut_path`, `is_start_menu_shortcut_installed`, `install_start_menu_shortcut`, `remove_start_menu_shortcut`, `is_autostart_enabled`, `set_autostart_enabled`, `attach_parent_console` |
| `crates/slate-win32/src/launcher.rs` | Non-blocking background-STA `ShellExecuteW("open")` launcher/folder opener/Explorer reveal, and native `IFileOpenDialog` EXE picker. | `launch_app_or_uri`, `open_folder`, `reveal_in_explorer`, `pick_game_target_exe` |
| `crates/slate-win32/src/media.rs` | WinRT SMTC event-driven worker thread, shuffle/repeat/seek/transport commands, magic-byte cover caching, HSL accent extraction, iTunes fallback, window-scoring focus, and cover cache GC. | `MediaEngine` |
| `crates/slate-win32/src/network.rs` | `GetIfTable2` counters, `GetAdaptersAddresses` summary, HKLM DNS mode, opt-in ICMPv4 ping, and cached HTTPS WAN IPv4/IPv6 polling (900 s cadence, exponential backoff). | `NetworkMonitor`, `read_physical_nic_counters`, `icmp_ping_ipv4` |
| `crates/slate-win32/src/tray.rs` | Dedicated Win32 message-only thread owning tray icon (`TaskbarCreated` recovery), `SlateHUD.OpenSettings` receiver, and menu (`Open Settings`, `Reload Layout`, `Privacy Mode`, `Start with Windows`, `Quit`). | `SystemTray`, `TrayEvent` |
| `crates/slate-win32/src/scanners/mod.rs` | Scanner module root, COM `.lnk` reader (`IShellLinkW` + `IPropertyStore`), known folders, .NET tick helper, Registry helpers, and read-only legacy `.inc` settings reader. | `LnkShortcutInfo`, `LegacyScanSettings`, `OwnedHKey`, `read_lnk_shortcut`, `default_desktop_dir`, `default_public_desktop_dir`, `file_mtime_dotnet_ticks`, `read_legacy_scan_settings` |
| `crates/slate-win32/src/scanners/apps.rs` | Apps Hub scanner, transactional auto-import with rollback, `DesktopTidy` registry/folder toggle + startup re-apply, and 128 px icon extraction/GC. | `AppScanOptions`, `AppScanReport`, `scan_apps`, `rollback_copied_shortcuts`, `apply_desktop_tidy`, `reapply_desktop_tidy_on_startup` |
| `crates/slate-win32/src/scanners/games.rs` | Game Hub scanner (Steam, Epic v1/v2, HoYoPlay, standalone depth-4 BFS, `Desktop\Games`), optional SteamSpy/Steam Store genre lookups, and local 128 px icon extraction including `Discord`. | `GameScanOptions`, `GameScanReport`, `scan_games` |
| `crates/slate-win32/src/telemetry/mod.rs` | Telemetry orchestrator combining CPU (`GetSystemTimes`), RAM, Pagefile, fixed drives + `IOCTL_DISK_PERFORMANCE`, NVML, SHM, and optional LHM HTTP. | `TelemetryEngine`, `TelemetryReading`, `TelemetryDiagnostics`, `system_boot_unix_secs`, `read_fixed_drives_raw`, `disk_raw_map` |
| `crates/slate-win32/src/telemetry/nvml.rs` | Dynamic `nvml.dll` loader (GPU 0) with RAII `nvmlShutdown` and 30 s retry backoff. | `NvmlClient` (`pub(crate)`) |
| `crates/slate-win32/src/telemetry/shm.rs` | RAII `MapViewOfFile` readers for HWiNFO (`HWiNFO_SENS_SM2`) and MSI Afterburner (`MAHMSharedMemory`) with 4 MiB cap and 15 s retry backoff. | `SharedMemorySensors` (`pub(crate)`) |
| `crates/slate-win32/src/telemetry/lhm.rs` | Opt-in loopback-only LibreHardwareMonitor HTTP client (500 ms timeout, 16 MiB cap, 30 s backoff). | `LhmHttpClient` (`pub(crate)`) |

### `crates/slate-app/` (19 `.rs` files — `#![forbid(unsafe_code)]`)

| File | Responsibility | Key Symbols |
|---|---|---|
| `crates/slate-app/build.rs` | Generates multi-res `assets/slatehud.ico` and `OUT_DIR/app_icon_64.png` from `assets/icon.png` when stale, then compiles `assets/slatehud.rc` with Windows SDK `rc.exe`. | `main`, `prepare_squircle_icon`, `encode_ico`, `find_rc_exe` |
| `crates/slate-app/src/main.rs` | Entrypoint enforcing `#![forbid(unsafe_code)]`, parsing CLI actions, acquiring `SingleInstanceGuard` (or forwarding `OpenSettings` to running instance), and launching `app::run_shell`. | `main` |
| `crates/slate-app/src/cli.rs` | Argument parser and headless diagnostic/maintenance subcommands (`--dump-telemetry`, `--dump-media`, `--dump-visualizer`, `--scan-apps`, `--scan-games`, `--dump-notes`, `--dry-run-migrate`, `--install-shortcut`, `--uninstall-shortcut`, `--apply-dns`). | `CliAction`, `parse_cli`, `run_dump_telemetry`, `run_dump_media`, `run_dump_visualizer`, `run_scan_apps`, `run_scan_games`, `run_dump_notes`, `run_dry_run_migrate`, `run_install_shortcut`, `run_uninstall_shortcut`, `run_apply_dns` |
| `crates/slate-app/src/app.rs` | Shell bootstrap, 1 Hz deadline telemetry worker, single `slate-event-bridge` multiplexer thread, opening/pinning all 9 HWNDs, 30 s Notes rollover task, and event-driven `gpui` dispatch loop. | `run_shell`, `run_telemetry_worker`, `ShellEvent`, `widget_window_options`, `extract_win32_hwnd` |
| `crates/slate-app/src/state.rs` | UI-thread `AppState`, config mutation/reset live-apply pipeline, async scans/DNS/audio/DesktopTidy dispatch, card viewport/notify helpers, and shared popup menu builders. | `AppState`, `WorkerCommand`, `TelemetryTick`, `DnsPreset`, `DNS_PRESETS`, `mutate_config`, `reset_config_to_defaults`, `set_card_keyboard_focus`, `dismiss_menu`, `sync_all_viewports`, `notify_all_cards`, `notify_card`, `toggle_desktop_tidy`, `toggle_apps_auto_import`, `open_suite_menu`, `open_theme_picker`, `open_player_picker`, `open_dns_picker`, `open_usage_menu`, `apply_desktop_tidy_async`, `seed_file_from_legacy_once`, `legacy_rainmeter_skin_dir` |
| `crates/slate-app/src/theme.rs` | `ThemePalette` → `gpui::Hsla` conversion (light-theme opacity floor + `SecondaryContrast`), OpenType `tnum`, `SmoothBarState` tweener, formatting helpers, shared card/bar/sparkline/pill primitives, and pre-wrapped `TextTooltip`. | `ThemeColors`, `SmoothBarState`, `TextTooltip`, `FONT_TEXT`, `FONT_ICON`, `TOOLTIP_MAX_LINE_CHARS`, `BAR_TWEEN_DURATION`, `tabular_features`, `set_popup_menu_open`, `is_popup_menu_open`, `wrap_tooltip_lines`, `card_container`, `progress_bar`, `dual_sparkline`, `pill_badge`, `disk_io_bar_pct`, `format_disk_size`, `format_usage_bytes`, `format_rate_bps`, `format_duration_hm`, `format_watts_signed` |
| `crates/slate-app/src/menu.rs` | Single reusable topmost borderless popup menu HWND with `PopupDismissGuard` + `PopupOutsideClickGuard` and `cx.defer` re-entrancy-safe dismissal/actions. | `MenuAction`, `MenuItem`, `ContextMenuController`, `open_context_menu`, `suite_menu_prefix` |
| `crates/slate-app/src/text_input.rs` | Lightweight reusable single-line `gpui` text input (selection, clipboard, Enter/Esc, clear button, focus/blur callbacks for `WS_EX_NOACTIVATE`). | `InlineTextInput`, `TextInputOptions`, `ChangeCallback`, `SubmitCallback`, `CancelCallback`, `FocusChangeCallback` |
| `crates/slate-app/src/settings.rs` | Single-instance on-demand `780×560` `WindowKind::Normal` Settings window with 7 sidebar sections, instant live-apply, per-section resets, 2-step Factory Reset, and full destruction on close. | `SettingsSection`, `SettingsController`, `SettingsView`, `SettingsPalette`, `open_settings_window`, `close_settings_window`, `notify_settings`, `section_card`, `setting_row`, `info_row`, `toggle_switch`, `segmented_control`, `action_button`, `stepper_control` |
| `crates/slate-app/src/widgets/mod.rs` | Re-exports all 9 widget card views. | `AppsCardView`, `BatteryCardView`, `DisksCardView`, `GamesCardView`, `NetworkCardView`, `NotesCardView`, `NowPlayingCardView`, `SystemCardView`, `VisualizerCardView` |
| `crates/slate-app/src/widgets/system.rs` | `CPU`, `GPU`, `VRAM`, `RAM`, `Pagefile`, optional dual sparkline, warning colors, and bar tweening. | `SystemCardView` |
| `crates/slate-app/src/widgets/disks.rs` | Configured drives, Read/Write throughput (`Log`/`Linear`), `S/D` usage, warning colors, and bar tweening. | `DisksCardView` |
| `crates/slate-app/src/widgets/network.rs` | Up/Down throughput, WAN hover-unmask + copy flash, LAN/IPv6, DNS picker + inline custom DNS input, opt-in Ping, `S/D`, sparkline, and `privacy_mode` masking. | `NetworkCardView` |
| `crates/slate-app/src/widgets/battery.rs` | Charge %, AC/charging status, health/wear, signed wattage, power-mode pill; auto-hides when `!has_battery`. | `BatteryCardView` |
| `crates/slate-app/src/widgets/visualizer.rs` | `ClassicBars`/`PeakCaps`/`Mirrored`/`MinimalDots` spectrum (`24`/`36`/`48` bars), album-art tinting, auto-hide after caps settle to `0.0`. | `VisualizerCardView` |
| `crates/slate-app/src/widgets/now_playing.rs` | SMTC controls (prev/play-pause/next/shuffle/repeat/seek), Core Audio volume wheel + device switch flash, cover art, player picker, and compact idle collapse. | `NowPlayingCardView` |
| `crates/slate-app/src/widgets/notes.rs` | 3 pages × 5 rows, inline title/row editing, daily badges, `.undo` swap, inline clear confirmation, and `privacy_mode` masking. | `NotesCardView` |
| `crates/slate-app/src/widgets/apps.rs` | Live search, 8-slot pinned bar, 6 category tabs, `Shelf`/`Classic` views, dynamic row pagination, secondary links, and async scan/tidy/import toggles. | `AppsCardView` |
| `crates/slate-app/src/widgets/games.rs` | Live search, 1–12 pinned bar, `Recent`/`All`/`RPG`/`Action`/`Strategy`/`Other` tabs, `Shelf`/`Classic` views, dynamic row pagination, EXE override picker, and Platform Rail (including `Discord`). | `GamesCardView` |

---

## 3. Runtime, Threading & Idle Architecture

### Startup Flow
1. `main` (`crates/slate-app/src/main.rs`) parses CLI flags via `cli::parse_cli`.
2. For `CliAction::RunGui`, acquires `SingleInstanceGuard` (`Local\SlateHUD.SingleInstance`). If another instance owns it, calls `notify_running_instance_open_settings` (posts registered message `SlateHUD.OpenSettings` to `SlateHudTrayMessageWindow`) and exits immediately.
3. `app::run_shell` enables Per-Monitor DPI v2 (`ensure_per_monitor_dpi_v2`), loads `config.toml`, optionally calls `reapply_desktop_tidy_on_startup`, seeds missing interactive files read-only from legacy Rainmeter `Documents\Rainmeter\Skins\SlateHUD` (never mutating legacy files), opens `NotesStore`, loads cached `apps-catalog.json` / `games-catalog.json`, and spawns background services:
   - `DisplayProbe` (`slate-display-probe`): 250 ms foreground check, 2 s monitor refresh, 2 s symmetric `FullscreenDebouncer`, capture-overlay filter (`SnipperCaptureForm`, `ScreenClippingHost`, `SnippingTool`).
   - `SystemTray` (`slate-tray`): dedicated Win32 message loop owning tray icon, `TaskbarCreated` recovery, and `SlateHUD.OpenSettings` IPC.
   - `AccentWatcher` (`slate-accent-watch`): `RegNotifyChangeKeyValue` on HKCU Accent/DWM keys (30 s fallback timeout).
   - `VisualizerEngine` (`slate-wasapi-fft`): WASAPI loopback + `SpectrumAnalyzer` thread.
   - `MediaEngine`: WinRT MTA thread listening to SMTC callbacks + artwork fetching/caching.
   - `AudioController` (`slate-core-audio`): MTA COM thread for `IAudioEndpointVolume` + `IPolicyConfig`.
   - `run_telemetry_worker` (`slate-telemetry-worker`): deadline-based 1 Hz loop polling `TelemetryEngine`, `BatteryMonitor`, `NetworkMonitor`, `UsageTracker`, and hot-reloading `config.toml` via `ConfigLoader::reload_if_changed`.
   - `slate-event-bridge`: single thread using `crossbeam_channel::select!` to multiplex all worker channels into one bounded `async_channel` (`ShellEvent`) consumed by `gpui`.
4. Opens 9 hidden `WindowKind::PopUp` transparent `gpui` windows, attaches `DesktopWidgetPin` (styles `WS_POPUP | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE`, DWM frameless attributes, `SetWindowSubclass` clamping z-order directly above `WorkerW`/`Progman` hosting `SHELLDLL_DefView`, `SetWinEventHook` + 60/240 ms one-shot `Win + D` recovery timers), calls `apply_layout`, `sync_all_viewports`, and triggers initial async `spawn_apps_scan` / `spawn_games_scan` if catalogs are missing or outdated.
5. `SettingsView` is **not** created at startup; `open_settings_window` creates it on demand (`WindowKind::Normal`, `780×560` logical px, single-instance) and `on_window_should_close` / `close_settings_window` destroys it completely.

### Exact Zero-Idle (0 FPS / 0% CPU) Mechanism
- **Event-driven UI loop:** `run_shell` blocks on `bridge_rx.recv().await`; no unconditional frame timer runs anywhere.
- **Bridge deduplication:** `slate-event-bridge` drops redundant `VisualizerSnapshot` messages when `mode`, `loopback_active`, and (while capturing) `bands` are unchanged.
- **WASAPI teardown:** `VisualizerStateMachine` transitions `Active` (25 FPS / 40 ms) or `Economy` (15 FPS / ~67 ms on battery) → `Idle` after `2.0 s` of `peak < 0.002`, or immediately → `Suspended` on fullscreen hide. Both `Idle` and `Suspended` stop and drop `ActiveLoopback` (`IAudioClient` + `IAudioCaptureClient`). `Idle` polls only `IAudioMeterInformation::GetPeakValue` at 250 ms; `Suspended` skips even meter polling.
- **Peak-cap decay termination:** `VisualizerCardView::on_visualizer_snapshot` spawns a temporary step timer only while `PeakCaps` is still falling after entering `Idle`; once `VisualizerPeakState::decay_only` returns `false` (all caps strictly `0.0`), the loop exits, clears `vis_caps_active`, and (if `visualizer_auto_hide`) triggers layout reflow.
- **Bar tween termination:** `SystemCardView`, `DisksCardView`, `NetworkCardView`, and `BatteryCardView` use `SmoothBarState` (240 ms ease-out cubic). Their 16 ms `cx.spawn` task runs only while `anim_running` is true and exits immediately when `bars.tick(...)` returns `false` (or when `ui_animations` is `false`).
- **Telemetry filtering:** `BatteryCardView` skips repaint unless `next_batt_sig != prev_batt_sig`; hidden cards are skipped by `on_telemetry_tick` and `notify_card`; `NotesCardView` rolls over on a 30 s timer and repaints only when `rollover_if_needed` reports changes.
- **Static interactive cards:** `AppsCardView`, `GamesCardView`, and `NotesCardView` repaint strictly on user input, scan completion, config change, or rollover.

### Safe UI-to-Win32 & Re-Entrancy Patterns
- **Off-thread shell launches:** `launch_app_or_uri`, `open_folder`, and `reveal_in_explorer` spawn a short-lived STA thread (`slate-shell-launch`) so `ShellExecuteW` never pumps a nested Win32 message loop inside `gpui`.
- **Off-thread blocking actions:** DNS UAC (`slate-dns-uac`), EXE picker (`slate-pick-game`), app/game scans (`slate-apps-scan`, `slate-games-scan`), `DesktopTidy` (`slate-desktop-tidy`), and Core Audio mutations (`slate-audio-cmd`) run off the UI thread.
- **Borrow & re-entrancy safety:** `ContextMenuController` uses `Rc<Cell<u64>>` / `Rc<Cell<bool>>` for sequence/flags, drops `PopupOutsideClickGuard` and `PopupDismissGuard` before removing the popup HWND, and executes `window.remove_window()` + menu action callbacks on nested `cx.defer(...)` turns so neither `RefCell<AppState>` nor `window_procedure` is re-entered synchronously.
- **Tooltip height safety:** `TextTooltip::factory` pre-wraps text with `wrap_tooltip_lines` (`TOOLTIP_MAX_LINE_CHARS = 42`) and renders each line with `whitespace_nowrap()` and explicit `line_height`/`min_h` to prevent Taffy `MinContent` single-line height collisions.
- **Inline typing on non-activating cards:** `InlineTextInput` notifies `set_card_keyboard_focus` on focus/blur to temporarily clear `WS_EX_NOACTIVATE` via `DesktopWidgetPin::set_keyboard_focus_enabled`, while keeping `WS_EX_TOOLWINDOW` and desktop z-order clamping intact; blur restores `WS_EX_NOACTIVATE`.
- **Popup outside-click dismissal:** `PopupOutsideClickGuard` installs `WH_MOUSE_LL` **only** while the context menu popup is open and unhooks immediately on `Drop`.

---

## 4. Config, Layout & Styling Pipeline

### Persistence, Defaults, Presets & Resets
- Path: `%LOCALAPPDATA%\SlateHUD\config.toml` (`default_config_path`), written atomically via sibling `.tmp` + `sync_all` + `rename` (`write_bytes_atomic`).
- Backward compatibility: `Config` uses `#[serde(default)]` plus per-field default helpers (`default_true`, `default_text_scale`, `default_temp_warn_c`, etc.) and `Config::normalized` clamps all numeric ranges, snaps `visualizer_bar_count` to `{24, 36, 48}`, snaps `text_scale` to `0.05` steps in `0.90..=1.20`, snaps `visualizer_sensitivity` to `0.25` steps in `0.5..=2.0`, and normalizes drive letters.
- Hot reload: `run_telemetry_worker` calls `ConfigLoader::reload_if_changed` (mtime + byte length) every second and emits `ShellEvent::ConfigReloaded`.
- `QuickPreset`: `SlateDefault` (Amber, Translucent, Readable, Modern, 100% text, Standard contrast, animations + `tnum` on, ClassicBars), `Minimal` (Monochrome, Glass, Compact, Modern, 95% text, Standard contrast, MinimalDots, auto-hide), `HighReadability` (preserves current `theme`; Dark, Readable, Modern, 115% text, Max contrast, `tnum` + warning colors on).
- Per-section resets: `Config::reset_appearance`, `reset_layout`, `reset_system_disks`, `reset_network`, `reset_media_visualizer`, `reset_apps_games_notes` (invoked by `SettingsView::reset_section`, which also refreshes that section's text inputs and async-applies `DesktopTidy` if changed).
- 2-step Factory Reset: In `App & Startup`, clicking resets `reset_confirm_pending` to `true` and requires explicit confirmation calling `SettingsView::confirm_reset_all` → `reset_config_to_defaults` (resets `config.toml` only; preserves Notes, pinned Apps/Games, and icon caches).

### Layout Solver, Scaling & Reflow (`crates/slate-core/src/layout.rs`)
- `match_monitor_areas` implements a 3-pass matcher (exact origin → nearby `<= 64 px` Manhattan → primary-anchored relative-side + DPI-scaled size within `0.25` error).
- `resolve_monitor_layout` picks target monitor (`Auto` / `External` / `Laptop`, relocating off external on stabilized `CoversMonitor` or, when `layout_move_on_maximized` is enabled, `MaximizedAutoHideTaskbar`), runs `plan_layout`, and sets `visualizer_hidden` when fullscreen covers the target monitor.
- `fit_scale` clamps to `DEFAULT_LAPTOP_SCALE` (`1.03`) only when `work_width_logical < 1700.0`, so `1920×1080` displays retain full `UiScale::Readable` (`1.125`) even on laptops.
- Zero blur-frame offset padding (`ICON_RAIL_W = 0.0`).
- Visibility reflow: `CardVisibility::from_config` omits hidden cards (including `Battery` on desktops and auto-hidden `Visualizer`). `plan_layout` closes vertical gaps in left column (`NowPlaying → Visualizer → Apps`) and right column (`Games → Notes`; hiding `Games` docks `Notes` at top-right), docks `Battery` into `System`'s slot if `System` is hidden, and symmetrically re-centers remaining stat cards in the middle corridor.

### Typography, Themes & Privacy Synchronization
- `text_scale` (`0.90..=1.20`) and `secondary_contrast` (`Standard` / `High` / `Max`) flow through `AppState::colors` → `ThemeColors::from_palette_with_contrast`.
- OpenType `tnum`: `tabular_features()` applied on numeric card readouts when `cfg.tabular_numbers` is enabled.
- 9 themes in `ThemeId::ALL`: `Default` (Amber), `CatppuccinMocha`, `Cyberpunk`, `Daylight`, `GruvboxDark`, `Monochrome`, `NordFrost`, `TokyoNight`, `WindowsAccent`.
  - `Daylight`: `ThemeColors::from_palette_with_contrast` enforces light-theme opacity floors (`0.96` Dark, `0.86` Translucent, `0.76` Glass) and soft cool-tinted `input_fill` plus accessible amber/red text colors (`alert_warn_text` / `alert_crit_text`). `notify_settings` toggles `set_window_immersive_dark_mode` when switching to/from `Daylight`.
  - `WindowsAccent`: live-updated from `AccentWatcher` when `cfg.theme == ThemeId::WindowsAccent`.
  - Album-art sync: when `cfg.media_cover_accent` is enabled, `AppState::effective_media_accent` supplies `MediaSnapshot::cover_accent` (12-bin HSL dominant color) to `VisualizerCardView`.
- `privacy_mode` synchronization: Single source of truth is `cfg.privacy_mode`. Toggling via `SettingsView` or `TrayEvent::TogglePrivacyMode` routes through `mutate_config`, which calls `tray.set_privacy_mode(...)`, notifies `NetworkCardView` (masks WAN/LAN/IPv6/DNS + tooltips + disables copy) and `NotesCardView` (masks task text/tooltips/menus), and refreshes `SettingsView`.

---

## 5. Change Playbooks

### Playbook 1: Add a New Config Option + Live-Apply Settings Control
1. `crates/slate-core/src/config.rs`: Add field to `Config` with `#[serde(default)]` or `#[serde(default = "default_...")]`, set initial value in `Config::default()`, clamp/sanitize in `Config::normalized`, and update relevant `reset_*` method (and `QuickPreset` `apply_preset`/`matches_preset` if preset-controlled).
2. `crates/slate-core/src/config.rs` (`mod tests`): Add/extend backward-compatible serde test verifying old TOML parses cleanly and `normalized` clamps bounds.
3. `crates/slate-app/src/state.rs`: Update `mutate_config` so changes flip `c_chg` (repaint) and/or `l_chg` (relayout + viewport sync), and handle any side-effect sync (e.g., `tray`, `vis_engine`, `notes_store`).
4. `crates/slate-app/src/settings.rs`: Add control inside the matching `SettingsView::render_*` method using `setting_row` + `toggle_switch` / `segmented_control` / `stepper_control` / `InlineTextInput`, mutating via `mutate_config(&self.state, cx, |c| ...)`. If adding a text input, wire it in `SettingsView::new`, `sync_input_themes`, and `refresh_section_inputs`.
5. Target consumer(s): Read `st.cfg.<field>` inside the card view / worker / `apply_layout` and run `cargo test --offline`.

### Playbook 2: Modify or Add a Desktop Card
1. View module: Edit existing file under `crates/slate-app/src/widgets/` or create `<card>.rs` and re-export from `crates/slate-app/src/widgets/mod.rs`. Use `card_container`, `ThemeColors`, `text_scale`, `tabular_features` (for live numbers), `TextTooltip::factory`, and `open_suite_menu`. Keep `privacy_mode` masking if showing sensitive data. Never add unconditional loops.
2. Core layout (if adding a card): Add variant to `CardId` (`ALL`, `as_str`), `CardVisibility`, `Config` (`show_<card>`), `card_base_height`, and reflow placement in `plan_layout` (`crates/slate-core/src/layout.rs`). Add overlap tests in `layout.rs`.
3. Shell & state wiring: Add view handle + visibility check in `AppState` (`is_card_visible`, `notify_all_cards`, `notify_card`), open/pin window in `app::run_shell`, and wire `ShellEvent` updates in `crates/slate-app/src/app.rs`.
4. Settings toggle: Add card visibility toggle in `SettingsView::render_layout` (`crates/slate-app/src/settings.rs`).
5. Update `AGENTS.md` routing table and this file's inventory.

### Playbook 3: Add a New Win32 Integration
1. `crates/slate-win32/src/`: Add module (or extend existing) respecting `#![deny(unsafe_op_in_unsafe_fn)]`. Wrap every OS handle, COM registration, GDI object, mapped view, and hook in a `Drop` guard (`OwnedHandle`, `OwnedCoTaskMem`, `ComInitGuard`, `RoInitGuard`, etc.). Do not spawn `powershell.exe`/`cmd.exe`/`wmic.exe`. Never overwrite `GWLP_WNDPROC`.
2. `crates/slate-win32/src/lib.rs`: Re-export the safe public API.
3. Non-blocking boundary: If the call blocks, shows a modal dialog, runs COM/WinRT I/O, or invokes `ShellExecuteW`, run it on a dedicated background thread and push updates over a bounded `crossbeam_channel` into `slate-event-bridge` (`crates/slate-app/src/app.rs`), or trigger off-thread from `AppState`.
4. IPC / tray (if needed): Extend `TrayEvent` in `crates/slate-win32/src/tray.rs` and handle in `app::run_shell`; for second-launch IPC follow `instance.rs` (`register_open_settings_message`).
5. Update `AGENTS.md` and `docs/ARCHITECTURE.md`.

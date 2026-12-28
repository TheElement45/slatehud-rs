# SlateHUD (`slatehud-rs` v1.4.0) — Agent Entrypoint

Native Windows Rust desktop suite (9 frameless transparent `gpui` widget cards, 1 HWND per card, plus an on-demand `780×560` Settings window and system tray). Read this file first; consult [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md) before crawling source directories.

## Crate Boundaries & Safety
| Crate | Safety | Role |
|---|---|---|
| `crates/slate-core` | `#![forbid(unsafe_code)]` | Pure domain logic: `config.toml` schema/presets/resets, 9 themes, monitor selection & responsive layout solver, display/fullscreen logic, S/D usage, Notes store, media/visualizer DSP, Apps/Games models, legacy migrator. Zero Win32 or `gpui` deps. |
| `crates/slate-win32` | `#![cfg(windows)]` `#![deny(unsafe_op_in_unsafe_fn)]` | All `unsafe` Win32/COM/WinRT/IOCTL/NVML/SHM/WASAPI/Registry code behind RAII `Drop` wrappers and safe Rust APIs. Depends on `slate-core`. |
| `crates/slate-app` | `#![forbid(unsafe_code)]` | `gpui` UI shell, 9 card views, shared popup menu, `InlineTextInput`, `SettingsView`, CLI diagnostics, and `--apply-dns` entrypoint. Depends on `slate-core` + `slate-win32`. |

## Build, Test & Deploy (Offline MSVC)
Run inside a Visual Studio MSVC Developer Prompt (x64, so the MSVC linker and Windows SDK `rc.exe` are available; `crates/slate-app/build.rs` checks `PATH`, `WindowsSdkDir`/`WindowsSDKVersion`, and installed Windows Kits `10.*\x64\rc.exe`):

```powershell
# 1. Run unit tests (current baseline: 128 tests, 0 warnings)
cargo test --offline

# 2. Build optimized release binary (target\release\slate-app.exe)
cargo build --workspace --release --offline

# 3. Deploy prebuilt release binary (stops running instance, waits for unlock, copies, relaunches)
.\deploy.ps1

# 4. Build + deploy in one step
.\deploy.ps1 -Build
```

- Installed binary: `%LOCALAPPDATA%\SlateHUD\SlateHUD.exe` (copied from `target\release\slate-app.exe`).
- Release builds use `windows_subsystem = "windows"` and call `attach_parent_console` for CLI flags (`--dump-telemetry`, `--dump-media`, `--dump-visualizer`, `--scan-apps`, `--scan-games`, `--dump-notes`, `--dry-run-migrate`, `--install-shortcut`, `--uninstall-shortcut`, `--apply-dns`, `--debug-desktop`).
- Key runtime paths: `%LOCALAPPDATA%\SlateHUD\config.toml`, `%LOCALAPPDATA%\SlateHUD\Data\notes.json`, `%LOCALAPPDATA%\SlateHUD\Data\{apps,games}-catalog.json`, `%LOCALAPPDATA%\SlateHUD\Data\{apps,games}-manual.json`, `%LOCALAPPDATA%\SlateHUD\Cache\{usage-state.json,disk-history.csv,net-history.csv,AppIcons\,GameIcons\,Covers\}`.
- Baseline tests: `128` total (`92` `slate-core`, `17` `slate-win32`, `19` `slate-app`), `0` warnings.

## Non-Negotiable Engineering Guardrails
1. **Strict `unsafe` isolation:** Keep `#![forbid(unsafe_code)]` in `slate-core` and `slate-app` (including `build.rs`). Isolate all Win32/COM/WinRT `unsafe` inside `slate-win32` with RAII `Drop` guards (`OwnedHandle`, `OwnedCoTaskMem`, `OwnedHIcon`, `OwnedBitmap`, `OwnedDc`, `OwnedPidl`, `OwnedHKey`, `ComInitGuard`, `RoInitGuard`). Never overwrite `gpui`'s `GWLP_WNDPROC`; use `SetWindowSubclass` / `DefSubclassProc`.
2. **0 FPS / 0% idle overhead:** Never add unconditional repaint or animation loops. Cards repaint only on events/input (with rendered-state signature diffing on `System`/`Disks`/`Network`/`Battery`, `0.5%` `BAR_START_DEADBAND` in `SmoothBarState`, and single-monitor fullscreen frame suppression via `hud_covered_by_fullscreen`); `VisualizerEngine` drops `IAudioClient`/`IAudioCaptureClient` after `2.0 s` silence (`peak < 0.002`) and parks at `0 wakeups/sec` in `Suspended`; `media_worker` parks when `!show_now_playing && !media_cover_accent`; `VisualizerCardView` stops decaying once peak caps hit `0.0`; `SettingsView` is destroyed completely on close.
3. **Zero DWM acrylic / blur:** Do not use Acrylic/Mica/`FrostBehind` or legacy `BlurTightFrame` offsets. `OpacityPreset` (`Dark`, `Translucent`, `Glass`) uses pure `gpui` alpha-blended rounded surfaces; `set_window_immersive_dark_mode` sets titlebar chrome only.
4. **Zero shell spawns inside Rust crates:** Never spawn `powershell.exe`, `cmd.exe`, or `wmic.exe`. Only permitted process invocations: user-triggered launches/Explorer via `ShellExecuteW` (`launcher.rs`), and `netsh.exe` / `ipconfig.exe` strictly inside self-elevated `--apply-dns` (`elevated.rs`).
5. **Never block the GPUI UI thread:** Offload blocking Win32 shell/modal/COM calls (`ShellExecuteW`, `IFileOpenDialog`, Start Menu shortcut toggle, DNS UAC, scans, `DesktopTidy`, Core Audio commands) and disk `sync_all()` writes (`spawn_save_config_async`, `mutate_config_deferred_save`, off-thread JSON export/import in `spawn_config_dialog`) to background threads. Never hold a `RefCell<AppState>` borrow across `open_window`, `update`, or `remove_window`. Defer popup menu closes, `InlineTextInput` submit/cancel callbacks (`window.defer`), and callback mutations via `cx.defer(...)` to avoid `RefCell already borrowed`, entity double-lease, and `window_procedure` re-entrancy panics.

## Task → File Routing Table
| Task | Open First |
|---|---|
| Add/edit a config field, default, or clamp | `crates/slate-core/src/config.rs` (`Config`, `normalized`, `resolved_palette`, `effective_telemetry_poll_ms`, `parse_accent_hex`, `normalize_accent_hex`, `to_json_string`, `from_json_bytes`, `export_json_atomic`, `import_json_file`), then `crates/slate-app/src/state.rs` (`mutate_config`, `mutate_config_deferred_save`, `flush_pending_config_save`, `config_change_targets`, `apply_config_replacement`, `reset_config_to_defaults`) |
| Edit quick presets or per-section/factory resets | `crates/slate-core/src/config.rs` (`QuickPreset`, `apply_preset`, `reset_*`, `reset_app`), `crates/slate-app/src/settings.rs` (`reset_section`, `confirm_reset_all`, `refresh_all_settings_inputs`) |
| Add/edit a Settings tab or live-apply control | `crates/slate-app/src/settings.rs` (`SettingsSection`, `render_*`, `build_monitor_picker_model`, `open_settings_window`, `toggle_switch`, `segmented_control`, `stepper_control`) |
| Change layout, reflow, scale tiers, or monitor matching | `crates/slate-core/src/layout.rs` (`plan_layout`, `fit_scale`, `find_monitor_by_id`, `select_target_monitor`, `CardVisibility`, `CardVisibilityMask`, `resolve_monitor_layout`, `is_target_monitor_fullscreen_covered`, `WRAP_TWO_ROW_W`) |
| Modify theme palettes, contrast, `tnum`, tooltips, or bar tweens | `crates/slate-core/src/config.rs` (`ThemeId`, `ThemePalette`, `with_accent_rgb`), `crates/slate-app/src/theme.rs` (`ThemeColors`, `from_palette_with_options`, `inner_radius`, `SmoothBarState`, `BAR_START_DEADBAND`, `TextTooltip`, `wrap_tooltip_lines`, `tabular_features`, `quantize_disk_size`, `quantize_usage_bytes`, `quantize_rate_bps`) |
| Edit `System` card | `crates/slate-app/src/widgets/system.rs` (`SystemCardView`) |
| Edit `Disks` card | `crates/slate-app/src/widgets/disks.rs` (`DisksCardView`) |
| Edit `Network` card, DNS picker, or privacy masking | `crates/slate-app/src/widgets/network.rs` (`NetworkCardView`), `crates/slate-app/src/state.rs` (`open_dns_picker`, `DNS_PRESETS`), `crates/slate-win32/src/elevated.rs` |
| Edit `Battery` card or power-mode cycling | `crates/slate-app/src/widgets/battery.rs` (`BatteryCardView`), `crates/slate-win32/src/battery.rs` (`BatteryMonitor`, `cycle_power_mode`) |
| Edit `Visualizer` card styles, decay, or resampling | `crates/slate-app/src/widgets/visualizer.rs` (`VisualizerCardView`), `crates/slate-core/src/visualizer.rs` (`resample_spectrum`, `VisualizerPeakState`) |
| Edit `NowPlaying` card or volume/seek controls | `crates/slate-app/src/widgets/now_playing.rs` (`NowPlayingCardView`), `crates/slate-app/src/state.rs` (`open_player_picker`) |
| Edit `Notes` card, pages, rollover, or `.undo` | `crates/slate-app/src/widgets/notes.rs` (`NotesCardView`), `crates/slate-core/src/notes.rs` (`NotesStore`, `NotesDocument`) |
| Edit `Apps` card, scanner, Start Menu, manual apps, auto-import, or `DesktopTidy` | `crates/slate-app/src/widgets/apps.rs` (`AppsCardView`), `crates/slate-win32/src/scanners/apps.rs` (`scan_apps`, `apply_desktop_tidy`, `extract_uwp_appsfolder_arg`, `resolve_lnk_icon_source`), `crates/slate-core/src/apps.rs` (`ManualAppEntry`, `load_manual_apps`, `save_manual_apps`, `merge_extra_app_entries`, `is_start_menu_noise_name`), `crates/slate-core/src/config.rs` (`AppsSourceMode`) |
| Edit `Games` card, scanners, manual games, overrides, or dynamic rail | `crates/slate-app/src/widgets/games.rs` (`GamesCardView`), `crates/slate-win32/src/scanners/games.rs` (`scan_games`, `find_steam_games`, `find_riot_games`, `find_gog_games`, `find_ubisoft_games`, `find_battlenet_games`, `find_xbox_games`, `build_platform_entries`, `find_newest_discord_exe`), `crates/slate-core/src/games.rs` (`ManualGameEntry`, `load_manual_games`, `save_manual_games`, `merge_manual_game_entries`, `parse_riot_client_installs_json`, `parse_riot_uninstall_product`, `extract_battlenet_uid`, `map_battlenet_product_code`, `parse_microsoft_game_config`, `filter_available_platforms`, `format_game_override_rule`, `sanitize_override_field`) |
| Change shared popup menu or inline text input | `crates/slate-app/src/menu.rs` (`ContextMenuController`, `open_context_menu`, `build_display_monitor_menu_entries`, `suite_menu_prefix`), `crates/slate-app/src/text_input.rs` (`InlineTextInput`) |
| Change app bootstrap, event bridge, or idle wake/sleep | `crates/slate-app/src/app.rs` (`run_shell`, `run_telemetry_worker`, `ShellEvent`), `crates/slate-app/src/state.rs` (`AppState`, `AppliedLayoutSnapshot`, `apply_layout_snapshot_transition`, `monitor_stable_id`, `resolve_active_monitor`, `ConfigChangeTargets`, `refresh_cards_after_uncover`, `ConfigDialogKind`, `ConfigDialogOutcome`, `ConfigDialogResult`) |
| Change telemetry sensors (CPU/RAM/Disk/NVML/SHM/LHM) | `crates/slate-win32/src/telemetry/{mod,nvml,shm,lhm}.rs` (`TelemetryPollOptions`), `crates/slate-core/src/telemetry.rs` (`peek_hwinfo_timestamp`, `peek_afterburner_timestamp`, `is_shm_timestamp_fresh`), `crates/slate-core/src/usage.rs` |
| Change SMTC media, artwork, or Core Audio volume/device | `crates/slate-win32/src/media.rs` (`MediaEngine`, `start_with_visibility`, `wake`), `crates/slate-win32/src/audio.rs` (`AudioController`), `crates/slate-core/src/media.rs` |
| Change WASAPI loopback capture or FFT engine | `crates/slate-win32/src/audio_fft.rs` (`VisualizerEngine`, `ActiveLoopback`), `crates/slate-core/src/visualizer.rs` (`SpectrumAnalyzer`, `VisualizerStateMachine`) |
| Change desktop pinning, `Win + D`, or popup outside-click | `crates/slate-win32/src/desktop.rs` (`DesktopWidgetPin`, `repin_all_widgets`, `center_window_on_work_area`, `PopupDismissGuard`, `PopupOutsideClickGuard`) |
| Change tray icon, single-instance IPC, or autostart/shortcut | `crates/slate-win32/src/tray.rs` (`SystemTray`, `TrayEvent`), `crates/slate-win32/src/instance.rs` (`SingleInstanceGuard`, `notify_running_instance_open_settings`, `set_autostart_enabled`) |
| Change display/fullscreen probe or capture-overlay filter | `crates/slate-win32/src/display.rs` (`DisplayProbe`, `scan_monitor_coverage`, `query_display_config_metadata`, `aggregate_target_metadata`), `crates/slate-core/src/display.rs` (`MonitorInfo`, `FullscreenDebouncer`, `FullscreenState`, `window_covers_monitor`, `frame_coverage_ratio`, `is_ignored_capture_overlay`) |
| Change app launcher, Explorer reveal, or file pickers | `crates/slate-win32/src/launcher.rs` (`launch_app_or_uri`, `open_folder`, `reveal_in_explorer`, `pick_app_target`, `pick_manual_game_target`, `pick_game_target_exe`, `pick_config_export_json`, `pick_config_import_json`) |
| Change icon extraction, window icon, or embedded `.ico`/`.rc` | `crates/slate-win32/src/icons.rs`, `crates/slate-app/build.rs`, `assets/slatehud.rc` |
| Change CLI flags or diagnostic dump commands | `crates/slate-app/src/main.rs`, `crates/slate-app/src/cli.rs` (`CliAction`, `parse_cli`, `run_*`) |
| Change Rainmeter read-only data migrator | `crates/slate-core/src/migrate.rs` (`inspect_rainmeter_dir`) |

## CLI & Diagnostic Flags (`crates/slate-app/src/cli.rs`)
| Flag | Purpose |
|---|---|
| *(none)* / `--debug-desktop` | Launch GUI shell (single-instance); `--debug-desktop` logs z-order, `Win + D`, and fullscreen probe events. |
| `--dump-telemetry [ticks] [--provider <p>] [--debug-sensors]` | Poll CPU/GPU/RAM/Pagefile/Disks/Net/Battery at 1 Hz; `<p>` ∈ `auto\|hwinfo\|afterburner\|lhm\|nvml`. |
| `--dump-media [ticks]` | Dump WinRT SMTC sessions, capabilities, shuffle/repeat, cover path/accent, and Core Audio volume. |
| `--dump-visualizer [seconds]` | Live ASCII spectrum meter verifying `Active`/`Economy`/`Idle`/`Suspended` loopback teardown. |
| `--scan-apps [--import \| --no-import]` | Run Apps Hub scanner (icon cache hit rate, categories, favorites, rollback stats). |
| `--scan-games [--no-network]` | Run Game Hub scanner (Steam/Epic/Riot/GOG/Ubisoft/Battle.net/Xbox/HoYo/BFS/Desktop/Manual, overrides, dynamic rail). |
| `--dump-notes` | Read-only dump of `notes.json` (or legacy `Page{1..3}.inc`) + isolated temp round-trip self-test. |
| `--dry-run-migrate <rainmeter_skin_dir>` | Strictly read-only inspection of legacy Rainmeter CSV/Notes/Prefs/Overrides files. |
| `--install-shortcut` / `--uninstall-shortcut` | Create or remove `%APPDATA%\Microsoft\Windows\Start Menu\Programs\SlateHUD.lnk`. |
| `--apply-dns <adapter> <mode> [primary] [secondary]` | Internal single-UAC elevated DNS target (`dhcp\|auto\|static`); runs `netsh.exe` + `ipconfig.exe /flushdns`. |

## UI Map (9 Cards & 7 Settings Tabs)
- **Left column:** `NowPlaying` (`WIDE_CARD_W × MEDIA_CARD_H`, collapses to `MEDIA_COMPACT_IDLE_H`) → `Visualizer` (`WIDE_CARD_W × VISUALIZER_CARD_H`) → `Apps` (`WIDE_CARD_W × RESERVED_APPS_CARD_H`).
- **Center corridor (re-centers when cards hide):** `Disks` (`STAT_CARD_W`), `Network` (`STAT_CARD_W`), `System` (`STAT_CARD_W`) → `Battery` (`STAT_CARD_W`, auto-hidden when `!has_battery`).
- **Right column:** `Games` (`WIDE_CARD_W × RESERVED_GAMES_CARD_H`) → `Notes` (`STAT_CARD_W × RESERVED_NOTES_CARD_H`; docks top-right if `Games` hidden).
- **Settings tabs (`SettingsSection` in `crates/slate-app/src/settings.rs`):** `Appearance` (`render_appearance`), `LayoutDisplay` (`render_layout`), `SystemDisks` (`render_system_disks`), `NetworkDns` (`render_network_dns`), `MediaVisualizer` (`render_media_visualizer`), `AppsGamesNotes` (`render_apps_games_notes`), `AppStartup` (`render_app_startup`, no section reset; hosts 2-step Factory Reset).

## Known Non-Obvious Defaults & Quirks
- `net_ping_enabled` defaults to `false`; `sys_lhm_enabled` defaults to `false`; `sys_external_sensors_enabled` defaults to `true` (HWiNFO/Afterburner SHM run out of the box in `Auto`).
- `Config::default()` sets `opacity_preset = OpacityPreset::Dark`, `card_opacity_override = None`, `card_corner_radius = 10`, `custom_accent_hex = None`, and `ui_animations = false`; `QuickPreset::SlateDefault` sets `Translucent`, `10 px` corners, and `ui_animations = true` (all presets clear `custom_accent_hex` and `card_opacity_override`; `Minimal` sets `8 px` corners).
- `custom_accent_hex` (`#RRGGBB`) overrides both the base theme accent and `WindowsAccent` sync via `Config::resolved_palette`; `card_opacity_override` (`40..=100`) overrides `OpacityPreset` until a preset pill is clicked (with a smooth `0.72..=1.00` readability floor on `Daylight`).
- `DisplayProbe` uses `EnumWindows` (filtering `GWL_EXSTYLE`, own-PID, stack UTF-16 shell classes/monitor names, `per_monitor` fast-skip, and non-maximized outer-rect coverage before calling `DWMWA_CLOAKED`) with `window_covers_monitor` inspecting `GWL_STYLE` (`WS_CAPTION`) and `monitor.work_area` so borderless `WS_MAXIMIZE` games covering all 4 edges trigger `CoversMonitor` while normal maximized captioned windows stay `MaximizedAutoHideTaskbar`; `query_display_config_metadata` extracts stable `MonitorInfo::device_path`, aggregates cloned targets deterministically (`"Built-in Display + ..."`), and uses exact desktop DPI percentages (`((dpi_x.max(96) * 100) + 48) / 96`); `SystemTray` forwards `WM_DISPLAYCHANGE` and `WM_SETTINGCHANGE(SPI_SETWORKAREA)` as `TrayEvent::DisplayTopologyChanged` into a 250 ms coalesced refresh window alongside a 15 s background safety-net refresh and 250/500 ms adaptive scan cadence.
- `LayoutPlacement::Specific` (`"specific"` in TOML) + `layout_target_id` target a monitor via `find_monitor_by_id` (`device_path`-first, legacy `\\.\DISPLAYx` fallback), falling back cleanly to primary on disconnect without mutating config so reconnecting auto-returns; Settings → Layout & Display exposes a detected-monitors picker + offline notice (and `open_settings_window` centers on the active target monitor via `center_window_on_work_area`), card right-click menus append per-monitor `Display: <name>` entries when `>= 2` monitors are connected, `MonitorsChanged` runs `repin_all_widgets("monitors_changed")` after applying layout and hides all cards cleanly when `monitors` is empty (`headless_hidden`), and stat-card bar tweens gate solely on `!hud_covered_by_fullscreen` (decoupled from `visualizer_hidden`); `plan_layout` wraps top telemetry into 2 rows on portrait/narrow monitors (`WRAP_TWO_ROW_W`) before crushing scale toward `0.75` and switches to a stacked fallback below the 2-column `MIN_UI_SCALE` width (`< 498` logical px for full suite).
- `telemetry_poll_ms` (`500..=5000`, default `1000`) and `slow_poll_on_battery` (default `false`; doubles and clamps to `3000..=5000` ms when unplugged via `Config::effective_telemetry_poll_ms`) sync live via lock-free atomics alongside `CardVisibilityMask` (`Arc<AtomicU32>`) gating `System`/`Disks`/`Network`/`Battery` polling (including `visualizer_battery_saver`) and `media_worker` parking; disk/net/`UsageTracker` rates divide by actual elapsed `Instant` `dt`. Visual `QuickPreset`s preserve both polling fields.
- Off-thread JSON backup, Start Menu shortcut toggle, and pickers use `IFileSaveDialog` / `IFileOpenDialog` (`FOS_NOCHANGEDIR`, null owner; plus `FOS_NODEREFERENCELINKS` in `pick_app_target` / `pick_manual_game_target`) on background STA threads guarded by `config_dialog_open` / `app_dialog_open` / `game_dialog_open: Arc<AtomicBool>` (`DialogOpenGuard`) delivering `ConfigDialogResult` / `ShellEvent::AppPicked` / `GamePickResult` / `ShortcutTaskResult` over `slate-event-bridge`.
- `apps_source_mode` defaults to `AppsSourceMode::Auto` (uses `Desktop\Apps` when populated or `Shortcuts.csv` exists, else falls back to recursive Start Menu Programs discovery). Manual entries live in `Data\apps-manual.json` and merge cleanly during `scan_apps` with `AppEntry::is_manual`.
- `privacy_mode` masks IPs/DNS on `NetworkCardView`, masks task text/menus on `NotesCardView`, and syncs checkmarks across `SettingsView` and `SystemTray`.
- `media_cover_accent` extracts a 12-bin HSL accent from sniffed JPEG/PNG/WebP artwork (magic bytes, never trusting extension) and drives `VisualizerCardView` colors when enabled.
- `crates/slate-win32/src/scanners/games.rs` scans Steam, Epic v1/v2, Riot Games, GOG Galaxy, Ubisoft Connect, Battle.net, Xbox/Microsoft Store, HoYoPlay, standalone BFS, `Desktop\Games`, and `Data\games-manual.json` (`GameRecord::is_manual`, `GAME_CATALOG_VERSION = 3`). `build_platform_entries` filters the 11-launcher rail via `filter_available_platforms` so only installed/available launchers appear (wrapping past 8 icons in `GamesCardView`). `merge_game_sources` deduplicates `Standalone` installs against launcher-managed folders; `overrides` support exact `id:` / full-ID rules ahead of substring matching with `sanitize_override_field` / `format_game_override_rule`. `scan_games` restores `presentation_override = true` for saved category overrides and skips/warns individual malformed Steam `.acf` manifests.
- `crates/slate-app/build.rs` enforces `#![forbid(unsafe_code)]`, generates `OUT_DIR/slatehud.ico` and `OUT_DIR/app_icon_64.png` from `assets/icon.png` only when stale (never mutating tracked `assets/slatehud.ico`), then compiles `assets/slatehud.rc` with `/i <out_dir>` via `rc.exe`.

## Documentation Maintenance Rule
Update `AGENTS.md` and `docs/ARCHITECTURE.md` **in the same commit/change** whenever:
- A `.rs` file or module is added, removed, or renamed.
- `Config` fields, `QuickPreset`, or reset methods change.
- A widget card or `SettingsSection` tab is added/removed.
- Threading, idle wake/sleep, IPC, or safety guardrail patterns change.
Keep `AGENTS.md` within 100–150 lines; put deep detail in `docs/ARCHITECTURE.md`. Reference code strictly by **file path + Rust symbol name** (no line numbers).

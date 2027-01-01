# Changelog

All notable changes to **SlateHUD (`slatehud-rs`)** are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [1.6.1] - 2027-01-01

### Added
- **Game Hub Per-Game Launch Options (`slate-core`, `slate-win32`, `slate-app`):**
  - Added per-game custom CLI launch arguments (e.g., `-use-d3d12`, `-dx12 -windowed`) persisted off-thread in `Data\games-args.json` via `AsyncFileSaver`, keyed by stable `GameRecord::id` and preserved across rescans and tile reordering.
  - Added `launch_executable_with_args` / `launch_executable_with_args_in_dir` in `slate-win32` passing `lpParameters` and defaulting `lpDirectory` to the executable's parent directory via `ShellExecuteW` (ignoring raw CLI args on `shell:AppsFolder\` / `appsfolder|` and launcher URIs).
  - Added **`Launch Options...`** to the Game Hub tile right-click menu opening a compact inline `InlineTextInput` editor row (`Enter` saves & closes, `Esc` cancels, plus **`Save`** and **`Clear`** buttons).

### Fixed
- **DISKS Binary Unit Consistency (`slate-app`, `slate-win32`):**
  - Unified `format_disk_size` and `format_usage_bytes` to follow Windows Explorer convention when `disk_binary_units == true` (`1024^n` divisors with `GB`/`TB`/`MB`/`KB` labels matching `This PC` identically across free space, throughput, and `Written S/D`) and SI decimal (`1000^n`) when `false`, using `GetDiskFreeSpaceExW`'s caller-available free bytes and syncing `--dump-telemetry` `S/D` formatting to `disk_binary_units`.

## [1.6.0] - 2026-12-31

### Added
- **In-App Auto-Updater, `/RELAUNCH` & Portable Swap (`slate-core`, `slate-win32`, `slate-app`, `installer/slatehud.iss`):**
  - Added SemVer-based GitHub Releases update checking (`Stable` / `PreRelease` channels) with 24-hour clock-skew-safe throttling, persisted `Cache\update-state.json`, HTTPS allowlist enforcement, streaming SHA-256 verification against `SHA256SUMS.txt`, expandable release notes in **Settings → App & Startup**, silent installer handoff with `/RELAUNCH`, and atomic portable `SlateHUD.exe` self-swap.
- **Quick-Capture Notes Hotkey (`slate-core`, `slate-app`):**
  - Added an on-demand `460×164` Quick-Capture Notes popup (`QuickNoteView`) bound to `hotkey_quick_note` that appends directly to the active or first available slot in `notes.json` without waking hidden desktop cards or touching `CardVisibilityMask`.
- **Workspace Profile Presets, Tray Submenu & `CycleProfile` (`slate-core`, `slate-win32`, `slate-app`):**
  - Added switchable workspace profile presets (`[[profiles]]`, `active_profile`, starter presets, max 8) with a system tray profiles submenu and global `hotkey_cycle_profile` (`CycleProfile`) binding.
- **Settings Window Size Persistence (`slate-core`, `slate-app`):**
  - Persisted Settings window width, height, and maximized state (`settings_window_width`, `settings_window_height`, `settings_window_maximized`) in `config.toml` via `resolve_settings_window_size`.
- **Cross-Page Game Hub Drag-and-Drop (`slate-core`, `slate-app`):**
  - Added edge-hover cross-page reordering for Game Hub (`pagination_drop_target`, `reorder_games_within_visible_subset`) across paginated grids.

### Fixed
- **Network ~6× NDIS LWF over-reporting (`slate-win32`, `slate-core`):**
  - Filtered virtual/tunnel and NDIS lightweight filter interfaces to eliminate ~6× throughput and usage over-reporting on Windows adapters.

### Changed
- **Strict zero-warning Clippy CI gate (`.github/workflows/`):**
  - Enforced `cargo clippy --workspace --all-targets --locked -- -D warnings` in CI and release workflows.

## [1.5.1] - 2026-12-29

### Fixed
- **Borderless fullscreen detection on maximized custom-chrome desktop apps (`slate-win32`):**
  - Tightened `is_borderless` in `crates/slate-win32/src/display.rs` (`is_borderless_window_style`) to require both `WS_CAPTION` and `WS_THICKFRAME` to be absent, preventing maximized frameless resizable desktop apps (e.g., `egui`/`winit` apps like Aeri) from triggering automatic monitor switches on auto-hide taskbar setups while preserving detection for borderless fullscreen games (including `WS_MAXIMIZE` games) and browser F11.

## [1.5.0] - 2026-12-29

### Added
- **Global Hotkeys & Master Show/Hide HUD (`slate-core`, `slate-win32`, `slate-app`):**
  - Added Win32 `RegisterHotKey` / `WM_HOTKEY` bindings on the existing tray HWND (`0` extra threads, `0%` idle cost) for **Show / Hide HUD**, **Toggle Privacy Mode**, **Reload Layout**, and **Open Settings** (all unset by default, persisted in `config.toml`), with an interactive chord recorder in **Settings → App & Startup** showing live `Active` / `Conflict` / `Invalid` status and automatic suspend/resume safety.
  - Added master **Hide HUD / Show HUD** toggle (tray menu + hotkey) that hides all 9 card HWNDs, zeroes `CardVisibilityMask`, and parks background workers at `0%` idle while keeping Settings accessible.
- **Native `FOLDERID_AppsFolder` Store / MSIX Discovery (`slate-core`, `slate-win32`, `slate-app`):**
  - Added off-thread STA COM enumeration of `FOLDERID_AppsFolder` (`SHGetKnownFolderItem` / `IEnumShellItems` / `IShellItem2::GetString(&PKEY_APP_USER_MODEL_ID)`) with packaged MSIX/UWP filtering, Windows system-host noise suppression, Start Menu `.lnk` + cached Game Hub deduplication, stable AUMID keys (`appsfolder|<aumid>`), 128×128 `IShellItemImageFactory` icon caching, **"Include Store / MSIX apps"** Settings toggle (`apps_include_store`, default `true`), and clean omission of `"Open shortcut location"` on virtual Store entries.
- **Drag-and-Drop Tile Reordering (`slate-core`, `slate-app`):**
  - Added custom pointer drag-and-drop (`6.0 px` threshold, launch-on-release, `WS_EX_NOACTIVATE` capture-loss safety, Dark & Daylight accent drop indicators, mid-drag tooltip suppression) for Pinned bars and Classic/Shelf grids across both Apps Hub and Game Hub (keeping Game Hub `Recent` strict MRU).
  - Persists custom order in `Data\apps-order.txt` and `Data\games-order.txt` keyed by stable `AppEntry::key` / `GameRecord::id` via an off-thread serialized `AsyncFileSaver` (surviving background rescans and Store AUMIDs), plus `"Reset custom tile order"` in both card menus.
- **Per-User Windows Installer, Dual-Asset Releases & Graceful Shutdown IPC (`installer/slatehud.iss`, `.github/workflows/release.yml`, `slate-win32`, `slate-app`):**
  - Added a zero-UAC per-user Inno Setup 6 installer (`SlateHUD-Setup-1.5.0-x64.exe`, installing to `%LOCALAPPDATA%\Programs\SlateHUD`) with Start Menu and optional `HKCU\...\Run` autostart alignment, graceful upgrade/uninstall shutdown, and an interactive keep-or-remove `%LOCALAPPDATA%\SlateHUD` uninstall prompt (defaulting to keep; skipped on silent uninstalls).
  - Updated `.github/workflows/release.yml` to build and publish both `SlateHUD-Setup-<ver>-x64.exe` and the standalone portable `SlateHUD.exe` with a combined lowercase `SHA256SUMS.txt`.
  - Added graceful shutdown IPC (`SlateHUD.Quit` / `QUIT_MESSAGE_NAME`), `--quit` and `--help` CLI flags, and an external `WM_CLOSE` fix on `SlateHudTrayMessageWindow` (distinguishing internal `WM_APP_SHUTDOWN_TRAY` teardown so Restart Manager / external closes cleanly exit GPUI instead of stranding it).

### Changed
- **Async ICMP Ping Worker (`slate-win32`, `slate-app`):**
  - Moved ICMP latency probes off the 1 Hz telemetry loop onto a dedicated `slate-ping-worker` using a persistent `OwnedIcmpHandle`, event-driven `IcmpSendEcho2` + `IcmpParseReplies`, and `CancelIoEx` + completion wait for instant non-blocking shutdown.
  - Parks at `0 wakeups/sec` when the Network card is hidden or ping is disabled, uses a zero-DNS IPv4 literal fast path with a 5-minute TTL hostname cache, and clears stale RTT immediately on host switch.

### Fixed
- **Settings window top-left `(0, 0)` placement (`slate-app`, `slate-win32`):**
  - Matched the HUD's active target monitor to GPUI's `DisplayId` and opened the Settings window with `show: true` + `WindowBounds::centered` so `gpui_platform_windows` never stashes a deferred `(0, 0)` `initial_placement` that `window.activate_window()` later re-applies via `SetWindowPlacement`, followed by exact mixed-DPI physical-pixel centering via `center_window_on_work_area` (`AdjustWindowRectExForDpi` + live non-client frame delta) and `window.bounds_changed`.
- **Standalone `slate-win32` offline feature declarations (`slate-win32`):**
  - Declared pre-existing `Win32_Security` and `Win32_System_Variant` features in `crates/slate-win32/Cargo.toml` so standalone `-p slate-win32` builds pass cleanly offline.

## [1.4.0] - 2026-12-28

### Added
- **Multi-Monitor & Display Overhaul (`slate-core`, `slate-win32`, `slate-app`):**
  - **Sticky monitor identity & `Specific` placement:** Captured stable `DISPLAYCONFIG` `monitorDevicePath` (`MonitorInfo::device_path`) with case-insensitive `find_monitor_by_id` matching and legacy `\\.\DISPLAYx` fallback; added `LayoutPlacement::Specific` (`"specific"`) and `Config::layout_target_id` so pinned displays fall back cleanly to the primary monitor when disconnected and auto-return on reconnect.
  - **Detected-monitors picker & multi-monitor context menu:** Added a live detected-monitors picker with an offline target notice in **Settings → Layout & Display**, plus per-monitor `Display: <name>` entries in card right-click menus when 2 or more monitors are connected.
  - **Event-driven hot-plug, z-order repin & headless hide/restore:** Forwarded `WM_DISPLAYCHANGE` and `WM_SETTINGCHANGE` (`SPI_SETWORKAREA`) from `SystemTray` (`TrayEvent::DisplayTopologyChanged`) into `DisplayProbe`'s 250 ms coalesced refresh window (15 s background fallback), triggered `WorkerW`/`Progman` z-order repin (`repin_all_widgets`) and live Settings sync on `MonitorsChanged`, and cleanly hid/restored all cards on headless 0-monitor transitions (`headless_hidden`).
  - **Portrait & narrow monitor reflow:** Updated `plan_layout` to wrap top telemetry into 2 rows against `WRAP_TWO_ROW_W` on portrait/narrow monitors (`1080×1920`) before scaling down, with a non-overlapping single-column stacked fallback (`plan_narrow_stacked_layout`) below the 2-column minimum width (`< 498` logical px).

### Changed
- **Display metadata & Settings centering (`slate-win32`, `slate-app`):** Aggregated cloned/duplicated `QueryDisplayConfig` display paths per GDI monitor deterministically with a `"Built-in Display"` fallback for internal panels, computed exact desktop DPI percentages (`((dpi_x * 100) + 48) / 96` via `desktop_dpi_scale_pct`), and centered the on-demand Settings window on the HUD's active monitor work area via `center_window_on_work_area`.
- **Performance & Channel Cleanup (`slate-core`, `slate-win32`, `slate-app`):**
  - Boxed `ShellEvent::ConfigReloaded`, `ShellEvent::Display`, and `WorkerCommand::UpdateConfig` to shrink hot-path channel payload copies.
  - Converted icon BGRA/RGBA and alpha-mask loops in `crates/slate-win32/src/icons.rs` to fixed-width `as_chunks::<4>()` / `as_chunks_mut::<4>()`.
  - Switched app catalog sorting in `build_app_entries` and `merge_extra_app_entries` to `sort_by_cached_key`.
  - Removed dead display and layout helpers (`frame_covers_monitor`, `match_monitor_areas`, and the unused 5 s `SHAppBarMessage` taskbar auto-hide poll).
- **Game Hub Updates (`slate-core`, `slate-win32`):**
  - Added `"grand theft auto"` and `"gta"` Action keywords to `categorize_game_by_title` (respecting word boundaries).
  - Replaced hardcoded `GameCategory::Other` fallbacks with `categorize_game_by_title` across all Game Hub scanners (Steam, Epic v1/v2, Riot, GOG, Ubisoft, Battle.net, Xbox, standalone folders, desktop shortcuts, and blank-category overrides in `scan_games`) while preserving explicit `OTHER` overrides.

### Fixed
- **Borderless `WS_MAXIMIZE` fullscreen detection (`slate-core`, `slate-win32`):** Inspected `GWL_STYLE` (`WS_CAPTION`) and `monitor.work_area` in `window_covers_monitor` so borderless `WS_MAXIMIZE` games covering all 4 edges classify as `CoversMonitor` while normal maximized captioned windows stay `MaximizedAutoHideTaskbar`.
- **Stat-card bar tween decoupling (`slate-app`):** Gated `System`, `Disks`, `Network`, and `Battery` smooth bar animations strictly on `!hud_covered_by_fullscreen` instead of `visualizer_hidden`, keeping stat-card bar tweens active when `Move on maximized` hides only the visualizer.

## [1.3.2] - 2026-12-26

### Fixed
- **Hardening Pass 1 — Safety, Concurrency, Shutdown & UTF-8 Boundaries (`C1–C5`, `H1–H9`):**
  - **System tray re-entrancy (`slate-win32`):** Stored `NotifyIconGuard` in `RefCell` and cloned handles before entering `TrackPopupMenu`'s nested message loop so `tray_wnd_proc` never creates aliasing `&mut TrayContext` references.
  - **UI entity double-lease prevention (`slate-app`):** Deferred `InlineTextInput` `on_submit`/`on_cancel` callbacks via `window.defer` ahead of `blur_now` to avoid GPUI entity double-lease panics while preserving FIFO ordering before `on_focus_change(false)`.
  - **Lock-free visualizer control & deadlock-free shutdown (`slate-win32`, `slate-app`):** Replaced bounded `VisCmd` channel state with lock-free `VisControlState` atomics + a coalesced wake signal in `VisualizerEngine`, and paired `Arc<AtomicBool>` stop flags with channel wake/drop in `DisplayProbe`, `VisualizerEngine`, and `run_telemetry_worker` so full queues cannot deadlock app exit.
  - **Atomic file write safety (`slate-core`):** Updated `write_bytes_atomic` to write unique per-call `.{pid}.{counter}.tmp` sibling files, handle bare relative paths safely, and clean up temp files on error.
  - **UTF-8 char-boundary safety (`slate-core`, `slate-win32`):** Replaced raw byte slicing with char-boundary-safe slicing/prefix helpers in `is_uwp_appsfolder_target`, `friendly_player_name`, `candidate_process_names`, `PlayerPreference::parse`, `is_sha256_png_name`, `is_riot_uninstall_key`, Steam VDF trailing escaped-backslash parsing, and XML/INI launcher parsers.
  - **Zero-idle render signatures & smooth bar accuracy (`slate-app`):** Added `BatteryRenderSig`, threshold-crossing & >8-drive hashing in `DisksRenderSig`, sensor/threshold tracking in `SystemRenderSig`, `rate_mw.unsigned_abs()` overflow safety in `format_watts_signed`, and exact `0.0%`/`100.0%` endpoint snapping within `BAR_START_DEADBAND` in `SmoothBarState`.
- **Hardening Pass 2 — Correctness, Resilience & Resource Guards (`M1–M16`, `L1–L9`):**
  - **Battery & SHM sensor resilience (`slate-win32`):** Gated `BatteryFlag` bitmask checks against `UNKNOWN` (`255`) so transient readings do not latch `desktop_no_battery` or `charging`, restricted `IOCTL_BATTERY_QUERY_INFORMATION` cache fallback to matching battery tags, verified `MEM_COMMIT` and non-guarded/readable page protection in `MappedView::open_any`, and added post-copy header timestamp verification with single retry in `CachedShm::read` so torn SHM reads are never cached.
  - **Usage, loopback, DNS & registry hardening (`slate-core`, `slate-win32`):** Zeroed disk/net rate spikes on reboot ticks in `UsageTracker::step` with `abs_diff > 120`, tightened `is_loopback_endpoint` to reject spoofed `[::1].evil.com` tails and invalid ports, doubled trailing backslashes before closing quotes in `elevated.rs` (`CommandLineToArgvW`) while appending validated IP args only in `static` mode, tightened `read_reg_string` type/length bounds (`REG_SZ`/`REG_EXPAND_SZ`, `<= 64 KiB`, expanding env vars only for `REG_EXPAND_SZ`), and raised `pwstr_to_string` cap to `32_768`.
  - **Game scanner parsers & config validation (`slate-core`):** Distinguished non-live Riot patchlines (`riot:{prod}:{patchline}` vs `riot:{prod}`), skipped malformed/tombstone Epic v2 JSONL lines with case-insensitive `Windows` platform matching, fixed `cycle_ping_host` / `effective_ping_host` rotation (`1.1.1.1 → 8.8.8.8 → custom → 1.1.1.1`), restored all 7 previously omitted fields across section resets, validated `net_custom_dns` entries in `Config::normalized`, and capped `Config::import_json_file` reads at `1 MiB` (`MAX_CONFIG_IMPORT_BYTES`).
  - **UI state, hot-reload, concurrency & non-blocking COM (`slate-app`, `slate-win32`):** Cleared `card_opacity_override` and hid active dots properly in `open_suite_menu`; deferred layout reflow on `vis_caps_active` `true → false` under `visualizer_auto_hide` and reset peaks when hidden/suspended; retargeted `SmoothBarState` immediately on Disk/Network scale changes; unified `ShellEvent::ConfigReloaded` and `apply_config_replacement` (syncing inputs, `DesktopTidy`, and app/game rescans); guarded scans, DNS UAC, and `spawn_pick_game_target` against thread-spawn errors, panics, and overlap; added `SettingsController` double-open and handle-matching close guards; offloaded Start Menu shortcut COM calls to a background STA thread (`spawn_toggle_start_menu_shortcut`); replaced 16 `Ref<AppState>`-holding card view updates in `AppsCardView`/`GamesCardView` with `notify_card`; made `DialogOpenGuard` release disabled UI state on panic; replaced direct `ShellExecuteW` in `focus_player_window` with `launcher::launch_app_or_uri`.
  - **Win32 DLL loading, retry bounds & DSP/geometry guards (`slate-core`, `slate-win32`):** Switched `icons.rs` and `scanners/mod.rs` to `ComInitGuard::init_sta()`, hardened `powrprof.dll` and `nvml.dll` loading with `LOAD_LIBRARY_SEARCH_SYSTEM32` (+ explicit NVSMI fallback), returned early on exhausted 4-iteration retry loops in `display.rs` and `network.rs`, included `visualizer_battery_saver` in `CardVisibilityMask::battery_poll_needed`, and guarded non-finite inputs, `i64` intersection overflow, disjoint intersections, and `stable_fullscreen` checks in `visualizer.rs` / `display.rs`.
  - **Build, CI & deployment (`build.rs`, `.github/workflows/`, `deploy.ps1`):** Enforced `#![forbid(unsafe_code)]` in `crates/slate-app/build.rs`, generated `slatehud.ico` strictly inside `OUT_DIR` (`/i <out_dir>`, never mutating tracked `assets/slatehud.ico`), sorted Windows SDK versions numerically, failed fast if `assets/slatehud.rc` is missing, added `permissions: { contents: read }` and `--locked` to CI/release workflows plus tag-vs-`Cargo.toml`/`slatehud.rc` version verification and `prerelease` detection, and fixed `$forceSent` escalation in `deploy.ps1`.

## [1.3.1] - 2026-12-26

### Changed
- **Win32 Polling & Wakeup Diet (`slate-win32`, `slate-core`):**
  - Cached `powrprof.dll` and its overlay power-mode function pointers once in a `OnceLock`, cached static battery capacity fields (`IOCTL_BATTERY_QUERY_INFORMATION`) on a `60 s` cadence, and added a desktop no-battery fast-path skipping `SetupDi*` / `CreateFileW` / `DeviceIoControl`.
  - Resolved and cached all 5 NVML polling symbols once during `NvmlClient::try_init` instead of calling `GetProcAddress` per tick.
  - Added a 24-byte mapped-view header timestamp fast-path (`peek_hwinfo_timestamp`, `peek_afterburner_timestamp`, `is_shm_timestamp_fresh`) in `SharedMemorySensors` to return cached readings with zero buffer copy and zero re-parsing when the producer timestamp is unchanged and fresh.
  - Gated diagnostic string formatting in `parse_hwinfo_buffer_diag`, `parse_afterburner_buffer_diag`, `SharedMemorySensors`, `LhmHttpClient`, and `TelemetryEngine::poll_with_options` behind `collect_diag: bool` so normal polling allocates zero discarded diagnostic strings while `--debug-sensors` retains full output.
  - Parked `visualizer_worker` on blocking `cmd_rx.recv()` (`0 wakeups/sec`) while `VisualizerMode::Suspended`, and suppressed redundant `publish_snapshot` / `device_name` clones while `VisualizerMode::Idle` unless state, device, or sample rate changes.
  - Reordered `DisplayProbe` `scan_monitor_coverage` filters to check `GWL_EXSTYLE`, PID, stack UTF-16 shell class names (`[u16; 256]`), stack UTF-16 monitor matching, `per_monitor` fast-skip, and non-maximized outer-rect coverage before calling `DwmGetWindowAttribute(DWMWA_CLOAKED)`; increased `enumerate_monitors` (`QueryDisplayConfig`) cadence from `2 s` → `5 s`; relaxed coverage scanning from `250 ms` → `500 ms` on battery or when fullscreen coverage is stably unchanged.
  - Extended `media_worker` zero-session idle fallback wait from `2 s` → `10 s` (relying on SMTC callbacks for instant wake), skipped `gc_cover_cache` when no covers exist or nothing was written since last GC, and ignored self-originated `SLATE_AUDIO_EVENT_CTX` / duplicate `VolumeCallback::OnNotify` events in `AudioController`.
  - Shared an `Arc<AtomicU32>` `CardVisibilityMask` from `AppState` to `run_telemetry_worker` and `media_worker` to skip disabled `Disks`, `Network`, `Battery`, and `System` polling and park `media_worker` at `0 wakeups/sec` when both `NowPlaying` and `media_cover_accent` are disabled.
- **GPUI Repaint & Render Diet (`slate-app`, `slate-core`):**
  - Added zero-allocation rendered-state signatures (`SystemRenderSig`, `DisksRenderSig`, `NetworkRenderSig`) to skip `cx.notify()` and bar tweens on unchanged telemetry ticks, added a `0.5%` (`BAR_START_DEADBAND`) deadband in `SmoothBarState::set_target`, and deduplicated `ShellEvent::Audio` against `AppState::audio`.
  - Suppressed `cx.notify()` and bar tweens behind single-monitor/non-relocated fullscreen games (`CoversMonitor` on the HUD's active monitor via `is_target_monitor_fullscreen_covered`) while keeping dual-monitor relocation live, refreshing cleanly via `refresh_cards_after_uncover` when uncovered.
  - Added `AppliedLayoutSnapshot` diffing (`AppState::apply_layout_if_changed`) to skip no-op `FullscreenStableChanged` relayouts and 9-card repaint storms, narrowed `mutate_config` notifications via `config_change_targets` to card-owning `CardId`s, and removed the redundant `notify_all_cards` call when toggling `media_cover_accent` in `NowPlayingCardView::open_menu`.
  - Guarded sparkline history `Vec` collection behind `sys_history` / `net_history`, removed unused `per_drive_today` cloning from `UsageSnapshot`, deduplicated `p.is_file()` in `GamesCardView` `platform_button`, cached `AppState::media_cover_exists` across `NowPlayingCardView` renders, and reused already-resampled `VisualizerCardView::levels` during active playback.

## [1.3.0] - 2026-12-25

### Added
- **Apps Hub `Auto` Start Menu discovery & `AppsSourceMode`:** Automatically falls back to recursive Start Menu Programs discovery (`Auto`) when `Desktop\Apps` is empty and no `Shortcuts.csv` exists, plus explicit `AppsFolder` / `Both` modes and noise filtering.
- **Native `+ Add App` & `apps-manual.json`:** Off-thread `IFileOpenDialog` picker (`pick_app_target` with `FOS_NODEREFERENCELINKS`), `%LOCALAPPDATA%\SlateHUD\Data\apps-manual.json` persistence, header `+ Add` button, and right-click **Remove app** (`cx.defer`-safe).
- **Native `+ Add Game` & `games-manual.json`:** Off-thread `IFileOpenDialog` picker (`pick_manual_game_target` with `FOS_NODEREFERENCELINKS`), `%LOCALAPPDATA%\SlateHUD\Data\games-manual.json` persistence, `GameRecord::is_manual`, header `+ Add` button beside `SCAN`, and right-click **Remove game** (`cx.defer`-safe).
- **Native scanners for 5 major game launchers** (zero new crates, pure-Rust parsers, fault-isolated per source):
  - **Riot Games (`riot:<product>`):** `RiotClientInstalls.json` + `HKCU\...\Uninstall\Riot Game *` launching via `RiotClientServices.exe --launch-product=<p> --launch-patchline=<pl>` (or direct client exe if patchline is unknown).
  - **GOG Galaxy (`gog:<id>`):** `HKLM\SOFTWARE\WOW6432Node\GOG.com\Games\*` with exe/path validation.
  - **Ubisoft Connect (`ubisoft:<id>`):** `HKLM\SOFTWARE\WOW6432Node\Ubisoft\Launcher\Installs\*` paired with `Uplay Install <id>` metadata and `uplay://launch/<id>/0`.
  - **Battle.net (`battlenet:<slug>`):** Blizzard uninstall `--uid` scanning (excluding the Battle.net client) with `battlenet://<product_code>` URI mapping and client/exe fallback.
  - **Xbox / Microsoft Store (`xbox:<id>`):** Pure-Rust `Content\MicrosoftGame.config` parser (with `ms-resource:` folder-name fallback) across non-excluded fixed drives, resolving `shell:AppsFolder\<PFN>!<ExecId>` via AppModel Repository packages or falling back to the direct exe.
- **Dynamic Platform Rail:** Expands launcher detection to Steam, Epic, Riot, GOG, Ubisoft, Battle.net, Xbox, HoYoPlay, XXMI, Discord, and Open Games Folder, showing **only** installed/available launchers and wrapping cleanly beyond 8 icons.

### Changed
- Bumped `GAME_CATALOG_VERSION` to `3` so existing installs automatically discover newly supported launchers and refresh the dynamic platform rail on first launch.
- `merge_game_sources` deduplicates `Standalone` folder installs against available launcher-managed installs (keeping launcher records canonical) and merges `games-manual.json` without duplicates.
- Updated `run_scan_games` (`--scan-games`) to report counts across all new `GameSourceKind` variants.

### Fixed
- Extracted UWP `explorer.exe shell:AppsFolder\...` icon arguments for Start Menu app shortcuts.
- Preserved `presentation_override = true` for saved game category overrides across rescans and unrelated preference edits.
- Isolated individual malformed Steam `appmanifest_*.acf` files so healthy Steam games continue scanning.
- Added `DiscordPTB` / `DiscordCanary` fallbacks for Discord icon discovery and checked `C:\Program Files\HoYoPlay\launcher.exe` plus extra game roots.
- Sanitized embedded pipes and newlines in `format_game_override_rule` so `Games/Overrides.txt` rules remain valid.

## [1.2.0] - 2026-12-25

### Added
- Custom `#RRGGBB` accent hex override (`Config::custom_accent_hex`) that overrides both the base theme accent and `Windows Accent Sync`.
- Continuous card opacity override slider (`40%–100%`) with a smooth readability floor (`0.72–1.00`) on `Daylight`.
- Continuous card corner radius slider (`0–24 px`) threaded consistently across all 9 widget cards, the popup menu, and inline inputs.
- Configurable telemetry polling rate (`500–5000 ms`) synced live via lock-free atomics, plus optional **Slow poll on battery** (`3000–5000 ms` when unplugged).
- Off-thread native JSON config Export/Import (`IFileSaveDialog` / `IFileOpenDialog` with `FOS_NOCHANGEDIR`) in **Settings → App & Startup**, guarded against overlapping dialogs.
- `Config::reset_app` for resetting App & Startup polling preferences.

### Changed
- `DisplayProbe` now performs multi-window `EnumWindows` coverage scans with per-monitor 2 s debouncing (`FullscreenState::covered_monitors`), preventing simultaneous maximized windows on secondary monitors from masking the target monitor.
- Telemetry, disk, network, and `UsageTracker` rate calculations divide by actual elapsed `Instant` duration (`dt`) to stay accurate under custom and battery-saver polling intervals.
- Visual quick presets preserve `telemetry_poll_ms` and `slow_poll_on_battery` and clear custom accent/opacity overrides.

### Fixed
- Checked `IsZoomed` first in `window_covers_monitor` so maximized windows with an auto-hide taskbar classify as `MaximizedAutoHideTaskbar` rather than `CoversMonitor` (fixing `Move on maximized` behavior).

## [1.1.2] - 2026-12-25

### Added
- WinRT SMTC shuffle and repeat controls in `MediaEngine` and the **Now Playing** card.

### Fixed
- Pre-wrapped tooltips (`wrap_tooltip_lines`) to prevent single-line Taffy `MinContent` height collisions.
- Moved `ShellExecuteW` launches, folder opens, and Explorer reveals onto a background STA thread (`slate-shell-launch`) so launches never block or re-enter the `gpui` UI thread.

## [1.1.1] - 2026-12-25

> **Note:** No separate `v1.1.0` Git tag exists; the `v1.1.0` features listed below shipped together in the `v1.1.1` release tag.

### Added
- `deploy.ps1` release deployment helper (graceful close, unlock wait, binary copy, and relaunch).
- Per-section `Config::reset_*` methods and section **Reset** headers in Settings.
- One-click **Quick Presets** (`Slate Default`, `Minimal`, `High Readability`) in **Settings → Appearance**.
- Two-step **Factory Reset** in **Settings → App & Startup**.

## [1.1.0] - 2026-12-25

*(Bundled in the `v1.1.1` Git tag.)*

### Added
- Text scale (`0.90–1.20`), secondary contrast boost (`Standard` / `High` / `Max`), and OpenType `tnum` tabular figures.
- Thermal and disk warning colors and configurable thresholds.
- Per-card visibility toggles with automatic layout reflow (including docking `Notes` top-right when `Games` is hidden and `Battery` into `System`'s slot when `System` is hidden).
- Streamer / **Privacy Mode** synced between the system tray menu and Settings, masking IPs/DNS on **Network** and task text/menus on **Notes**.
- Visualizer rendering styles (`Classic`, `Peak Caps`, `Mirrored`, `Dots`), selectable bar counts (`24`/`36`/`48`), sensitivity (`0.5–2.0`), decay speed (`Fast`/`Balanced`/`Smooth`), and self-terminating floating peak caps.

### Changed
- Polished `Daylight` light-mode theme contrast, surfaces, and alert colors.

## [1.0.0] - 2026-12-25

### Added
- Initial three-crate Rust workspace (`slate-core` and `slate-app` with `#![forbid(unsafe_code)]`; `slate-win32` with `#![deny(unsafe_op_in_unsafe_fn)]` and RAII `Drop` guards).
- Desktop-layer pinning (`WorkerW`/`Progman` z-order via `SetWindowSubclass`, `Win + D` recovery timers), Per-Monitor DPI v2 `DisplayProbe` with 2 s fullscreen debouncing and capture-overlay exclusion, single-instance named mutex + `SlateHUD.OpenSettings` IPC, system tray (`TaskbarCreated` recovery), Start Menu shortcut installer, and `HKCU\...\Run` autostart toggle.
- 9 frameless transparent `gpui` desktop widget cards (`System`, `Disks`, `Network`, `Battery`, `Now Playing`, `Visualizer`, `Apps`, `Game Hub`, and `Notes`) with zero DWM acrylic/blur and zero background shell spawns (`powershell`/`cmd`/`wmic`).
- Native telemetry backends: CPU, RAM, Pagefile, fixed drives + `IOCTL_DISK_PERFORMANCE`, NVML (`nvml.dll`), HWiNFO (`HWiNFO_SENS_SM2`), MSI Afterburner (`MAHMSharedMemory`), opt-in loopback-only LibreHardwareMonitor HTTP, battery IOCTLs + power-mode cycling, network counters, opt-in ICMPv4 ping, cached HTTPS WAN IPv4/IPv6, elevated `--apply-dns` switcher, and `S/D` usage persistence (`usage-state.json` + CSV history).
- WinRT SMTC media backend, Core Audio volume and output-device switching, magic-byte cover caching, 12-bin HSL dominant accent extraction, iTunes artwork fallback, and zero-idle WASAPI loopback FFT visualizer (`2.0 s` silence teardown).
- Native Apps & Game Hub scanners (Steam, Epic v1/v2, HoYoPlay, standalone BFS, `Desktop\Games`), 128 px ARGB PNG icon extraction and cache GC, `DesktopTidy`, auto-import with rollback, native `IFileOpenDialog` EXE override picker, 3-page × 5-row Notes store with daily rollover and `.undo`, and read-only Rainmeter data migrator (`--dry-run-migrate`).
- 9 themes (including `Daylight` and `Windows Accent Sync`), on-demand `780×560` Settings window (7 tabs, destroyed on close), multi-resolution icon + Windows `VERSIONINFO` build script, and CLI diagnostic flags (`--dump-telemetry`, `--dump-media`, `--dump-visualizer`, `--scan-apps`, `--scan-games`, `--dump-notes`, `--dry-run-migrate`, `--install-shortcut`, `--uninstall-shortcut`, `--debug-desktop`).

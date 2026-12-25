# Changelog

All notable changes to **SlateHUD (`slatehud-rs`)** are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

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

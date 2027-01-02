<div align="center">

<img src="docs/logo.png" alt="SlateHUD logo" width="88" height="88">

# SlateHUD

**Native Windows 10/11 desktop telemetry, media, launcher, and tasks HUD — built in Rust + [`gpui`](https://www.gpui.rs/) with zero idle overhead.**

[![Release](https://img.shields.io/github/v/release/TheElement45/slatehud-rs?label=release&style=flat-square)](https://github.com/TheElement45/slatehud-rs/releases)
[![CI](https://img.shields.io/github/actions/workflow/status/TheElement45/slatehud-rs/ci.yml?branch=main&label=CI&style=flat-square)](https://github.com/TheElement45/slatehud-rs/actions/workflows/ci.yml)
![Platform](https://img.shields.io/badge/platform-Windows%2010%2F11%20x64-0078D4?style=flat-square)
![Rust](https://img.shields.io/badge/Rust-edition%202024-DEA584?style=flat-square&logo=rust&logoColor=white)
[![License: MIT](https://img.shields.io/github/license/TheElement45/slatehud-rs?style=flat-square)](LICENSE)

[Download](#download) · [Desktop Cards](#the-9-desktop-cards) · [Customization](#customization) · [Migration](#rainmeter-migration) · [Build](#building-from-source) · [Architecture](#architecture)

</div>

![SlateHUD Desktop (Dark)](docs/screenshots/desktop-dark.png)

<p align="center">
  <em>9 frameless transparent desktop widget cards pinned beneath your windows — surviving <code>Win + D</code> and adapting cleanly across multi-monitor and fullscreen setups.</em>
</p>

| At a Glance | How SlateHUD Achieves It |
| :--- | :--- |
| **~25 MB single executable** | Standalone native binary (`SlateHUD.exe`) — no Electron, WebView2, or external runtime. |
| **0 FPS / 0% idle CPU** | Event-driven `gpui` UI with state-diffed repaints; WASAPI loopback tears down after `2 s` of silence or fullscreen hide; **Hide HUD** parks workers at `0%` idle; Settings and Quick-Capture windows are destroyed completely on close. |
| **Zero DWM blur / acrylic tax** | Pure `gpui` alpha-blended rounded surfaces instead of Acrylic/Mica compositor overhead. |
| **Zero background shell spawns** | Never spawns `powershell.exe`, `cmd.exe`, or `wmic.exe` — only user-triggered `ShellExecuteW` launches and self-elevated `--apply-dns` (`netsh.exe` / `ipconfig.exe`). |
| **Strict safety boundaries** | `#![forbid(unsafe_code)]` in `slate-core` and `slate-app`; all Win32/COM/WinRT `unsafe` isolated behind RAII `Drop` guards in `slate-win32` (`#![deny(unsafe_op_in_unsafe_fn)]`). |

---

## Download

Grab the latest release and `SHA256SUMS.txt` from [GitHub Releases](https://github.com/TheElement45/slatehud-rs/releases).

| Distribution | File | Best For | Details |
| :--- | :--- | :--- | :--- |
| **Windows Installer** *(Recommended)* | `SlateHUD-Setup-<version>-x64.exe` | Everyday desktop use | Zero-UAC per-user install to `%LOCALAPPDATA%\Programs\SlateHUD`, Start Menu shortcut, optional **Start with Windows** and Desktop shortcut, graceful IPC shutdown on upgrade/uninstall, silent `/RELAUNCH` in-app updates, and optional data cleanup prompt on uninstall (defaults to keeping data). |
| **Portable Executable** | `SlateHUD.exe` | USB / zero-install setups | Single `~25 MB` binary runnable from any folder, with atomic self-swap in-app updates and no installation required. |

1. Run the installer or launch `SlateHUD.exe`. Config, notes, catalogs, and caches are stored under `%LOCALAPPDATA%\SlateHUD\`.
2. Right-click any card or use the **system tray icon** to open **Settings**, switch **Profiles**, **Hide / Show HUD**, toggle **Privacy Mode**, toggle **Start with Windows**, or **Quit**.
3. Optionally bind global hotkeys or manage the Start Menu shortcut from **Settings → App & Startup**.

<details>
<summary>SHA-256 verification & SmartScreen note</summary>

Verify downloaded binaries against `SHA256SUMS.txt` in PowerShell:

```powershell
Get-FileHash .\SlateHUD-Setup-*-x64.exe, .\SlateHUD.exe -Algorithm SHA256
```

**Windows SmartScreen:** Release binaries are currently unsigned, so Windows Defender SmartScreen may display *"Windows protected your PC"* on first launch. Click **More info → Run anyway** after verifying the checksum from this repository's official Releases page, or build directly from source below.

</details>

---

## The 9 Desktop Cards

Each card runs as its own frameless transparent HWND pinned to the desktop layer, with automatic layout reflow when cards are hidden.

### Telemetry

| Card | Core Features | Standout Touches |
| :--- | :--- | :--- |
| **System** | `CPU`, `GPU`, `VRAM`, `RAM`, and `Pagefile` utilization | Optional dual sparklines, smooth bar tweening, thermal warning colors/thresholds, HWiNFO / MSI Afterburner / NVML / opt-in loopback-only LibreHardwareMonitor sensors |
| **Disks** | Configured fixed drives (`Free` / `% + Free`), Read/Write throughput, `S/D` written counters | `Log` or `Linear` I/O scale, 7d/30d history, warning colors, Explorer-matched binary units (`1024^n` with `GB`/`TB`/`MB`/`KB` labels, or SI `1000^n`) |
| **Network** | Up/Down throughput with sparkline, WAN/LAN/IPv6, DNS status, `S/D` usage | WAN IP hover-unmask + click-to-copy, single-UAC DNS switcher (`--apply-dns` presets + inline custom DNS), opt-in zero-wakeup async ICMPv4 ping worker, virtual/NDIS LWF filtering, Privacy Mode masking |
| **Battery** | Charge %, AC/charging state, health/wear (IOCTLs), signed wattage | Power-mode cycling pill; automatically hides on desktops without a battery |

### Media & Audio

| Card | Core Features | Standout Touches |
| :--- | :--- | :--- |
| **Now Playing** | WinRT SMTC transport controls (prev, play/pause, next, shuffle, repeat, seek) | Core Audio scroll-wheel volume + output device switcher, album art with iTunes fallback, player picker, compact idle collapse |
| **Visualizer** | Zero-idle WASAPI loopback FFT spectrum | 4 styles (`Classic`, `Peak Caps`, `Mirrored`, `Dots`), `24`/`36`/`48` bars, sensitivity & decay controls, album-art accent tinting, optional auto-hide after peak caps settle |

### Launchers & Tasks

| Card | Core Features | Standout Touches |
| :--- | :--- | :--- |
| **Apps** | `Auto` Start Menu + Store / MSIX (`FOLDERID_AppsFolder`) discovery, or curated `Desktop\Apps` / `Both` | Native **`+ Add`** picker (`apps-manual.json`), live search, 8-slot pinned bar, 6 category tabs, `Shelf`/`Classic` views, drag-and-drop reorder (`apps-order.txt`), 128 px cached PNG icons, auto-import with rollback, `DesktopTidy` toggle |
| **Game Hub** | Auto-discovers Steam, Epic (v1/v2), Riot, GOG, Ubisoft, Battle.net, Xbox / Store, HoYoPlay, standalone folders, and `Desktop\Games` | Native **`+ Add`** picker (`games-manual.json`), 1–12 pinned slots, genre tabs (`Recent` strict MRU + `All`/`RPG`/`Action`/`Strategy`/`Other`), `Shelf`/`Classic` views, **cross-page drag-and-drop** (`games-order.txt`), EXE override picker, per-game **`Launch Options...`** (`games-args.json`), **dynamic Platform Rail** (installed launchers only) |
| **Notes (`TASKS`)** | 3 pages × 5 rows with inline title & row editing | Daily rollover badges, single-step `.undo` swap, inline clear confirmation, Privacy Mode masking, and an on-demand **`460×164` Quick-Capture popup** hotkey that appends to `notes.json` without waking hidden cards |

---

## Customization

Open the single-instance **Settings** window (default `780×560`, size & maximized state persisted across sessions) from the system tray or any card's context menu. Every change applies live across 7 tabs: **Appearance**, **Layout & Display**, **System & Disks**, **Network & DNS**, **Media & Visualizer**, **Apps, Games & Notes**, and **App & Startup**. Closing the window destroys it completely.

- **Themes & Surface Styling:** 9 built-in themes (`Amber (Default)`, `Catppuccin Mocha`, `Cyberpunk`, `Daylight`, `Gruvbox Dark`, `Monochrome Stealth`, `Nord Frost`, `Tokyo Night`, and `Windows Accent Sync`), custom `#RRGGBB` accent override, continuous card opacity (`40%–100%` with light-theme readability floors), and corner radius (`0–24 px`).
- **Typography & Legibility:** `Readable` (`1.125×`) and `Compact` (`1.0×`) UI scaling, `90%–120%` text scale, `Standard` / `High` / `Max` secondary contrast, and OpenType `tnum` tabular figures.
- **Workspace Profiles & Backups:** Switch between `Dev`, `Gaming`, and `Minimal` starter profiles — or save up to **8 custom profiles** (`[[profiles]]`) — from **Settings → Layout & Display**, the system tray **Profiles** submenu, or the `Cycle profile` hotkey. Also includes one-click Quick Presets (`Slate Default`, `Minimal`, `High Readability`), per-section resets, 2-step Factory Reset, and off-thread native JSON **Export / Import** backups.
- **Multi-Monitor & Fullscreen:** `Auto` / `External` / `Laptop` / `Specific` sticky monitor placement (detected-monitors picker & multi-monitor right-click menu), portrait 2-row wrapping & narrow stacked reflow, screenshot-overlay exclusion, and **`Move on maximized`** (auto-hide taskbar and borderless fullscreen aware with per-monitor `2 s` debouncing).
- **Polling, Power & Privacy:** Live atomic telemetry refresh rate (`0.5s–5s`), optional **Slow poll on battery** (`3s–5s` when unplugged), master **Hide HUD / Show HUD** (`0%` idle), and **Streamer / Privacy Mode** masking IPs/DNS on **Network** and tasks/menus on **Notes**.
- **In-App Auto-Updater:** Opt-in `Stable` / `Pre-release` GitHub Releases checking (`24 h` clock-skew-safe throttle), HTTPS host allowlist, streaming SHA-256 verification against `SHA256SUMS.txt`, expandable release notes in **Settings → App & Startup**, silent installer handoff with `/RELAUNCH`, and atomic portable self-swap.

### Global Hotkeys

All 6 Win32 hotkeys are **unset by default** and configured via an interactive chord recorder in **Settings → App & Startup** (showing live `Active` / `Conflict` / `Invalid` status on the existing tray HWND with zero extra threads):

| Action | Behavior |
| :--- | :--- |
| **Show / Hide HUD** | Hides all 9 cards and parks background workers at `0%` idle while keeping Settings accessible |
| **Toggle Privacy Mode** | Masks Network IPs/DNS and Notes task text/menus (synced with tray & Settings) |
| **Reload Layout** | Re-probes displays, re-pins desktop HWNDs, and recalculates layout |
| **Open Settings** | Opens or focuses the Settings window on the active target monitor |
| **Quick-capture note** | Opens the `460×164` Quick-Capture Notes popup without waking hidden desktop cards |
| **Cycle profile** | Cycles to the next configured Workspace Profile preset |

<details>
<summary>Preview all 7 Settings tabs</summary>

<table>
  <tr>
    <td align="center" width="50%">
      <strong>Appearance</strong><br>
      <img src="docs/screenshots/settings-appearance.png" alt="Settings — Appearance" width="100%">
    </td>
    <td align="center" width="50%">
      <strong>Layout &amp; Display</strong><br>
      <img src="docs/screenshots/settings-layout.png" alt="Settings — Layout & Display" width="100%">
    </td>
  </tr>
  <tr>
    <td align="center" width="50%">
      <strong>System &amp; Disks</strong><br>
      <img src="docs/screenshots/settings-system.png" alt="Settings — System & Disks" width="100%">
    </td>
    <td align="center" width="50%">
      <strong>Network &amp; DNS</strong><br>
      <img src="docs/screenshots/settings-network.png" alt="Settings — Network & DNS" width="100%">
    </td>
  </tr>
  <tr>
    <td align="center" width="50%">
      <strong>Media &amp; Visualizer</strong><br>
      <img src="docs/screenshots/settings-media.png" alt="Settings — Media & Visualizer" width="100%">
    </td>
    <td align="center" width="50%">
      <strong>Apps, Games &amp; Notes</strong><br>
      <img src="docs/screenshots/settings-apps-games.png" alt="Settings — Apps, Games & Notes" width="100%">
    </td>
  </tr>
  <tr>
    <td align="center" width="50%">
      <strong>App &amp; Startup</strong><br>
      <img src="docs/screenshots/settings-app-startup.png" alt="Settings — App & Startup" width="100%">
    </td>
    <td align="center" width="50%"></td>
  </tr>
</table>

</details>

---

## Rainmeter Migration

`slatehud-rs` succeeds the archived Rainmeter suite ([`TheElement45/SlateHUD`](https://github.com/TheElement45/SlateHUD)) as a standalone native Windows app (no Rainmeter required).

- **Automatic read-only seeding:** On first launch, if `%USERPROFILE%\Documents\Rainmeter\Skins\SlateHUD` exists, `slatehud-rs` copies `Apps\Preferences.txt`, `Games\{Overrides,Favorites,Preferences,Recent}.txt`, and `Notes\Data\Page1..3.inc` into `%LOCALAPPDATA%\SlateHUD\Data\` without modifying legacy files.
- **Dry-run inspection:** Preview readable legacy data (including `disk-history.csv` and `net-history.csv`) before removing your Rainmeter skin folder:
  ```powershell
  .\SlateHUD.exe --dry-run-migrate "$env:USERPROFILE\Documents\Rainmeter\Skins\SlateHUD"
  ```

<details>
<summary>Diagnostic &amp; Maintenance CLI Flags</summary>

Release builds keep a clean GUI subsystem (`windows_subsystem = "windows"`) and attach to the parent console when invoked with CLI flags:

| Flag | Purpose |
| :--- | :--- |
| `(none)` | Launch the desktop HUD (focuses Settings if already running) |
| `-h`, `--help` | Print all CLI flags and usage |
| `--quit` | Gracefully shut down a running SlateHUD instance and wait for exit |
| `--debug-desktop` | Launch GUI with desktop z-order, `Win + D`, and fullscreen probe logs |
| `--dump-telemetry [ticks] [--provider <p>] [--debug-sensors]` | Poll CPU/GPU/RAM/Pagefile/Disks/Net/Battery at `1 Hz` (`<p>` = `auto\|hwinfo\|afterburner\|lhm\|nvml`) |
| `--dump-media [ticks]` | Dump WinRT SMTC sessions, cover art, and Core Audio volume |
| `--dump-visualizer [seconds]` | Live ASCII WASAPI loopback visualizer probe |
| `--scan-apps [--import \| --no-import]` | Run Apps Hub scanner |
| `--scan-games [--no-network]` | Run Game Hub scanner |
| `--dump-notes` | Read-only Notes dump + isolated temp round-trip self-test |
| `--dry-run-migrate <rainmeter_skin_dir>` | Read-only inspection of legacy Rainmeter SlateHUD data |
| `--install-shortcut` / `--uninstall-shortcut` | Install or remove the Start Menu shortcut (`SlateHUD.lnk`) |
| `--apply-dns <adapter> <mode> [primary] [secondary]` | Internal single-UAC elevated DNS update helper |

</details>

---

## Building from Source

### Prerequisites

- Windows 10 or Windows 11 (x64)
- [Rust](https://rustup.rs/) stable toolchain (`x86_64-pc-windows-msvc`)
- Visual Studio Build Tools (or Visual Studio) with **Desktop development with C++** and a **Windows 10/11 SDK** (providing `link.exe` and `rc.exe`)

### Build, Lint & Test

Run from a Visual Studio x64 Developer Prompt (so MSVC and `rc.exe` are on `PATH`):

```powershell
# Strict Clippy lint check (matches CI)
cargo clippy --workspace --all-targets --locked -- -D warnings

# Run unit tests
cargo test --workspace

# Build optimized release binary (target\release\slate-app.exe)
cargo build --release --workspace
```

For local deployment to `%LOCALAPPDATA%\SlateHUD\SlateHUD.exe`, use [`deploy.ps1`](deploy.ps1) (`-Build` supports offline builds once crates are cached).

---

## Architecture

The workspace is split into three crates with strict safety boundaries:

| Crate | Safety Attribute | Responsibility |
| :--- | :--- | :--- |
| `crates/slate-core` | `#![forbid(unsafe_code)]` | Pure domain logic: config, profiles, presets, resets, hotkey parser, 9 themes, monitor selection & responsive layout solver, display/fullscreen math, `S/D` usage, Notes store, media/visualizer DSP, Apps/Games models, updater SemVer/selection, and Rainmeter migrator. Zero Win32 or `gpui` deps. |
| `crates/slate-win32` | `#![deny(unsafe_op_in_unsafe_fn)]` | All Win32/COM/WinRT/IOCTL/NVML/SHM/WASAPI/Registry/WinHTTP code wrapped in RAII `Drop` guards and safe Rust APIs. |
| `crates/slate-app` | `#![forbid(unsafe_code)]` | `gpui` shell, 9 card views, shared popup menu, `InlineTextInput`, `SettingsView`, `QuickNoteView`, auto-updater controller, CLI diagnostics, and `--apply-dns` entrypoint. |

- **Documentation:** [`AGENTS.md`](AGENTS.md) (engineering guardrails & file routing) · [`docs/ARCHITECTURE.md`](docs/ARCHITECTURE.md) (module map, threading & idle teardown) · [`CHANGELOG.md`](CHANGELOG.md)
- **Contributing:** Bug reports, feature requests, and pull requests are welcome via `.github/ISSUE_TEMPLATE/`.

---

## AI-Assisted Development

SlateHUD was designed, directed, reviewed, and live-tested by the author with extensive AI assistance for architecture planning, Rust/Win32 implementation, and iteration.

Quality and safety are kept concrete and verifiable:
- Core domain and UI crates enforce `#![forbid(unsafe_code)]`; Win32/COM/WinRT `unsafe` is isolated in `crates/slate-win32` under `#![deny(unsafe_op_in_unsafe_fn)]` with RAII `Drop` guards.
- CI enforces `cargo clippy --workspace --all-targets --locked -- -D warnings`, `cargo test --workspace --locked` (`200` baseline tests documented across `slate-core` `124`, `slate-win32` `35`, `slate-app` `41`), and a clean `--release` workspace build on Windows.
- Changes are hands-on tested on Windows 11 before release.

---

## License

Licensed under the [MIT License](LICENSE) (`Copyright (c) 2026 Element45`).

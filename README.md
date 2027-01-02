# SlateHUD (`slatehud-rs`)

Native Windows 10/11 desktop telemetry, media, launcher, and tasks HUD built in **Rust + [`gpui`](https://www.gpui.rs/)** as a zero-idle-cost replacement for Rainmeter.

- **Single ~22 MB native executable** (`SlateHUD.exe`) — portable, no runtime installer, no Electron/WebView2.
- **0 FPS / 0% idle CPU** — event-driven UI loop; no unconditional animation timers; WASAPI loopback capture tears down after 2 seconds of silence or fullscreen hide; master **Hide HUD** parks background workers at `0%` idle; the Settings window is completely destroyed on close.
- **Zero DWM blur/acrylic tax** — crisp pure `gpui` alpha-blended rounded surfaces instead of Acrylic/Mica compositor overhead.
- **Zero background shell spawns** — no `powershell.exe`, `cmd.exe`, or `wmic.exe` spawned by the app (only user-triggered `ShellExecuteW` launches and self-elevated `--apply-dns` running `netsh.exe`/`ipconfig.exe`).
- **Strict safety boundaries** — `#![forbid(unsafe_code)]` in `slate-core` and `slate-app`; all Win32/COM/WinRT `unsafe` isolated behind RAII `Drop` guards in `slate-win32` (`#![deny(unsafe_op_in_unsafe_fn)]`).

---

## Screenshots

![SlateHUD Desktop (Dark)](docs/screenshots/desktop-dark.png)

<details>
<summary>View all 7 Settings tabs</summary>

<table>
  <tr>
    <td align="center" width="50%">
      <strong>Appearance</strong><br>
      <img src="docs/screenshots/settings-appearance.png" alt="Settings — Appearance" width="100%">
    </td>
    <td align="center" width="50%">
      <strong>Layout &amp; Display</strong><br>
      <img src="docs/screenshots/settings-layout.png" alt="Settings — Layout &amp; Display" width="100%">
    </td>
  </tr>
  <tr>
    <td align="center" width="50%">
      <strong>System &amp; Disks</strong><br>
      <img src="docs/screenshots/settings-system.png" alt="Settings — System &amp; Disks" width="100%">
    </td>
    <td align="center" width="50%">
      <strong>Network &amp; DNS</strong><br>
      <img src="docs/screenshots/settings-network.png" alt="Settings — Network &amp; DNS" width="100%">
    </td>
  </tr>
  <tr>
    <td align="center" width="50%">
      <strong>Media &amp; Visualizer</strong><br>
      <img src="docs/screenshots/settings-media.png" alt="Settings — Media &amp; Visualizer" width="100%">
    </td>
    <td align="center" width="50%">
      <strong>Apps, Games &amp; Notes</strong><br>
      <img src="docs/screenshots/settings-apps-games.png" alt="Settings — Apps, Games &amp; Notes" width="100%">
    </td>
  </tr>
  <tr>
    <td align="center" width="50%">
      <strong>App &amp; Startup</strong><br>
      <img src="docs/screenshots/settings-app-startup.png" alt="Settings — App &amp; Startup" width="100%">
    </td>
    <td align="center" width="50%"></td>
  </tr>
</table>

</details>

---

## The 9 Desktop Cards

All cards run as independent frameless transparent HWNDs pinned to the desktop layer (surviving `Win + D` and respecting multi-monitor fullscreen / maximized windows):

- **System** — `CPU`, `GPU`, `VRAM`, `RAM`, and `Pagefile` utilization with optional dual sparklines, thermal warning colors/thresholds, smooth bar tweening, and HWiNFO / MSI Afterburner / NVML / opt-in loopback-only LibreHardwareMonitor sensor support.
- **Disks** — Configured fixed drives (`Free` / `% + Free`), Read/Write throughput (`Log` or `Linear` scale), `S/D` (Session/Daily) written counters with 7d/30d history, and warning colors.
- **Network** — Up/Down throughput with sparkline, WAN IP hover-unmask + click-to-copy, LAN/IPv6, DNS switcher (`--apply-dns` single-UAC preset picker + inline custom DNS), opt-in async ICMPv4 ping worker (zero-wakeup parking when hidden/disabled), `S/D` usage, and Streamer/Privacy masking.
- **Battery** — Charge %, AC/charging state, health/wear via battery IOCTLs, signed wattage, and power-mode cycling; automatically hides on desktops without a battery.
- **Now Playing** — WinRT SMTC transport controls (previous, play/pause, next, shuffle, repeat, seek), Core Audio volume wheel + output device switcher, album art, player picker, and compact idle collapse.
- **Visualizer** — Zero-idle WASAPI loopback FFT spectrum with 4 styles (`Classic`, `Peak Caps`, `Mirrored`, `Dots`), `24`/`36`/`48` bars, sensitivity & decay controls, album-art accent tinting, and optional auto-hide after peak caps settle.
- **Apps** — Out-of-the-box `Auto` Start Menu + native Store / MSIX (`FOLDERID_AppsFolder`) discovery (or curated `Desktop\Apps` / `Both`), native **`+ Add`** picker (`apps-manual.json`), live search, 8-slot pinned bar, 6 category tabs, `Shelf`/`Classic` views, drag-and-drop tile reordering (`apps-order.txt`), dynamic pagination, 128 px cached PNG icons, optional auto-import with rollback, and `DesktopTidy` toggle.
- **Game Hub** — Auto-discovers Steam, Epic (v1/v2), Riot Games, GOG Galaxy, Ubisoft Connect, Battle.net, Xbox / Microsoft Store, HoYoPlay, standalone folders, and `Desktop\Games`; native **`+ Add`** picker (`games-manual.json`), 1–12 pinned slots, genre tabs (`Recent`/`All`/`RPG`/`Action`/`Strategy`/`Other`), `Shelf`/`Classic` views, drag-and-drop tile reordering (`games-order.txt`, keeping `Recent` strict MRU), EXE override picker, and a **dynamic Platform Rail** showing only installed launchers.
- **Notes (`TASKS`)** — 3 pages × 5 rows with inline title/row editing, daily rollover badges, single-step `.undo` swap, inline clear confirmation, and Streamer/Privacy masking.

---

## Settings & Customization

Open the single-instance **`780×560` live-apply Settings window** from the system tray or any card's context menu (7 tabs: **Appearance**, **Layout & Display**, **System & Disks**, **Network & DNS**, **Media & Visualizer**, **Apps, Games & Notes**, **App & Startup**). Closing the window destroys it completely.

- **9 built-in themes:** `Amber (Default)`, `Catppuccin Mocha`, `Cyberpunk`, `Daylight` (light mode with readability floors), `Gruvbox Dark`, `Monochrome Stealth`, `Nord Frost`, `Tokyo Night`, and `Windows Accent Sync`.
- **Deep styling controls:** Custom `#RRGGBB` accent hex override, continuous card opacity slider (`40%–100%`), and continuous corner radius (`0–24 px`).
- **Typography & legibility:** `Readable` (`1.125×`) and `Compact` (`1.0×`) UI scaling, `90%–120%` text scale, `Standard` / `High` / `Max` secondary contrast, and OpenType `tnum` tabular figures.
- **Multi-monitor & fullscreen:** `Auto` / `External` / `Laptop` / `Specific` sticky monitor placement (detected-monitors picker & multi-monitor right-click menu), per-card visibility & portrait/narrow reflow, screenshot-overlay exclusion, and **`Move on maximized`** (auto-hide taskbar and borderless fullscreen aware via per-monitor 2 s debouncing).
- **Polling & battery saver:** Configurable telemetry refresh rate (`0.5s–5s`) with lock-free atomic live sync and optional **Slow poll on battery** (`3s–5s` when unplugged).
- **Streamer / Privacy Mode:** Masks IPs/DNS on **Network** and task text/menus on **Notes**, synced between Settings and the system tray menu.
- **Global Hotkeys & Master Show/Hide HUD:** Optional Win32 global hotkeys (**Show / Hide HUD**, **Toggle Privacy Mode**, **Reload Layout**, **Open Settings** — all unset by default) configured via an interactive chord recorder in **Settings → App & Startup**, plus a tray/hotkey **Hide HUD / Show HUD** toggle that hides all cards and parks background workers at `0%` idle while keeping Settings accessible.
- **Presets, resets & backups:** One-click Quick Presets (`Slate Default`, `Minimal`, `High Readability`), per-section resets, 2-step Factory Reset, and off-thread native JSON **Export / Import** backups.

---

## Download & Quick Start

Download either the per-user installer or the standalone portable binary alongside **`SHA256SUMS.txt`** from [GitHub Releases](https://github.com/TheElement45/slatehud-rs/releases):

- **Windows Installer (Recommended):** **`SlateHUD-Setup-<version>-x64.exe`** — zero-UAC per-user install to `%LOCALAPPDATA%\Programs\SlateHUD`, Start Menu shortcut (kept in sync with **Settings → App & Startup**), optional **Start with Windows** and Desktop shortcut, graceful IPC shutdown on upgrade/uninstall, and optional config/cache cleanup on uninstall.
- **Standalone Portable Executable:** **`SlateHUD.exe`** — single ~22 MB portable binary you can run from any folder with no installation required.

1. *(Optional)* Verify the SHA-256 checksum against `SHA256SUMS.txt` in PowerShell:
   ```powershell
   Get-FileHash .\SlateHUD-Setup-*-x64.exe, .\SlateHUD.exe -Algorithm SHA256
   ```
2. Run the installer (or launch portable `SlateHUD.exe` directly). Config, notes, catalogs, and caches are stored under `%LOCALAPPDATA%\SlateHUD\`.
3. Use the system tray icon (or right-click any card) to open **Settings**, **Hide / Show HUD**, toggle **Privacy Mode**, toggle **Start with Windows**, or **Quit**. You can also bind optional global hotkeys or create/remove a Start Menu shortcut from **Settings → App & Startup** (or with `--install-shortcut` / `--uninstall-shortcut`).

> **Windows SmartScreen note:** Release binaries are currently unsigned. On first launch, Windows Defender SmartScreen may display *"Windows protected your PC"*. Click **More info → Run anyway** if you verified the checksum from this repository's official Releases page, or build directly from source below.

### Migrating from Rainmeter SlateHUD (Archived)

`slatehud-rs` succeeds the archived Rainmeter suite ([`TheElement45/SlateHUD`](https://github.com/TheElement45/SlateHUD)) with more refined features and matching or better runtime performance as a standalone native Windows app (no Rainmeter required).

- **Automatic read-only seeding:** On first launch, if `%USERPROFILE%\Documents\Rainmeter\Skins\SlateHUD` exists, `slatehud-rs` copies `Apps\Preferences.txt`, `Games\{Overrides,Favorites,Preferences,Recent}.txt`, and `Notes\Data\Page1..3.inc` into `%LOCALAPPDATA%\SlateHUD\Data\` without modifying any legacy Rainmeter files.
- **Dry-run inspection:** Run the following command to preview readable legacy data (including `disk-history.csv` and `net-history.csv`) before removing your Rainmeter skin folder:
  ```powershell
  .\SlateHUD.exe --dry-run-migrate "$env:USERPROFILE\Documents\Rainmeter\Skins\SlateHUD"
  ```

### Diagnostic CLI Flags

Release builds keep a clean GUI subsystem (`windows_subsystem = "windows"`) and attach to the parent console when invoked with diagnostic flags:

- `-h`, `--help` — Print all CLI flags and usage
- `--quit` — Gracefully shut down a running SlateHUD instance and wait for exit
- `--debug-desktop` — Log desktop z-order, `Win + D`, and fullscreen probe events
- `--dump-telemetry [ticks] [--provider <p>] [--debug-sensors]`
- `--dump-media [ticks]` / `--dump-visualizer [seconds]`
- `--scan-apps [--import | --no-import]` / `--scan-games [--no-network]`
- `--dump-notes` / `--dry-run-migrate <rainmeter_skin_dir>`
- `--install-shortcut` / `--uninstall-shortcut`

---

## Building from Source

### Prerequisites
- Windows 10 or Windows 11 (x64)
- [Rust](https://rustup.rs/) stable toolchain (`x86_64-pc-windows-msvc`)
- Visual Studio Build Tools (or Visual Studio) with **Desktop development with C++** and a **Windows 10/11 SDK** (providing `link.exe` and `rc.exe`)

### Build & Test

Run from a Visual Studio x64 Developer Prompt (so MSVC and `rc.exe` are on `PATH`):

```powershell
# Run the test suite
cargo test --workspace

# Build the optimized release binary (target\release\slate-app.exe)
cargo build --release --workspace
```

For local deployment to `%LOCALAPPDATA%\SlateHUD\SlateHUD.exe`, you can also use [`deploy.ps1`](deploy.ps1) (supports `-Build` for offline builds once crates are cached).

---

## Architecture & Contributing

The workspace is split into three crates:

| Crate | Safety Attribute | Responsibility |
|---|---|---|
| `crates/slate-core` | `#![forbid(unsafe_code)]` | Pure domain logic: config/presets/resets, global hotkey parser, 9 themes, monitor selection & responsive layout solver, display/fullscreen math, `S/D` usage, Notes store, media/visualizer DSP, Apps/Games models, legacy Rainmeter migrator. Zero Win32 or `gpui` deps. |
| `crates/slate-win32` | `#![deny(unsafe_op_in_unsafe_fn)]` | All Win32/COM/WinRT/IOCTL/NVML/SHM/WASAPI/Registry code wrapped in RAII `Drop` guards and safe Rust APIs. |
| `crates/slate-app` | `#![forbid(unsafe_code)]` | `gpui` shell, 9 card views, shared popup menu, `InlineTextInput`, `SettingsView`, CLI diagnostics, and `--apply-dns` entrypoint. |

See [`AGENTS.md`](AGENTS.md) for engineering guardrails and task routing, and [`docs/ARCHITECTURE.md`](docs/ARCHITECTURE.md) for the full module map, threading model, and idle teardown design.

Bug reports, feature requests, and pull requests are welcome — please use the templates under `.github/ISSUE_TEMPLATE/`.

---

## AI-Assisted Development

SlateHUD was designed, directed, reviewed, and live-tested by the author with extensive AI assistance for architecture planning, Rust/Win32 implementation, and iteration.

To keep quality and safety concrete and verifiable:
- Core domain and UI crates enforce `#![forbid(unsafe_code)]`; Win32/COM/WinRT `unsafe` is isolated in `crates/slate-win32` under `#![deny(unsafe_op_in_unsafe_fn)]` with RAII `Drop` guards.
- Automated unit tests cover core logic, layout/display math, config codecs, hotkey parsing, launcher parsers, and Windows helpers (`162/162` passing: `106` `slate-core`, `27` `slate-win32`, `29` `slate-app`).
- Changes are hands-on tested on Windows 11 before release.

Pull requests, bug reports, and code reviews are always welcome.

---

## License

Licensed under the [MIT License](LICENSE) (`Copyright (c) 2026 Element45`).

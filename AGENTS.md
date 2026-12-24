# SlateHUD Rust Rewrite — Architecture & Agent Guardrails

## Mission
Rewrite the Rainmeter-based SlateHUD desktop suite (9 widgets: NowPlaying, System, Network, Disks, Battery, Visualizer, Notes, Apps, Games) into a single native Windows Rust application using `gpui` with **1 frameless transparent HWND per widget card**.

## Explicitly Removed Features (Do NOT Implement)
- **No DWM Acrylic / Blur:** Do not implement `FrostBehind`, `FrostedGlass`, `DwmSetWindowAttribute` Acrylic/Mica blur, or the legacy `BlurTightFrame` `(16, 24)` frame-offset workaround.
- Opacity presets (`Dark`, `Translucent`, `Glass`) are rendered purely via `gpui` alpha-blended rounded card surfaces on transparent windows.
- **No Rainmeter IPC plumbing:** No DLL plugins, no shared-memory seqlocks, no named pipes, no `.ini`/Lua parsers, no background C# helper process. Use in-process Rust channels (`crossbeam` / `tokio` / `gpui` async).

## Cargo Workspace Boundaries (Strict)
1. `crates/slate-core`: Pure domain logic, config (`config.toml`), 9 theme palettes, 3-pass layout solver, S/D usage accumulators (04:00 daily rollover, reboot detection, sanity caps, CSV I/O), Notes engine (3 pages, 04:00 daily reset, `.undo` swap), App/Game catalog dedup & `Overrides.txt` matching, and one-time Rainmeter data migrator. **ZERO Win32 or `gpui` dependencies.**
2. `crates/slate-win32`: ALL `unsafe`, Win32, WinRT, COM, IOCTL, NVML, SMEM, WASAPI, and Registry code lives here behind safe Rust traits/types.
3. `crates/slate-app`: `gpui` UI shell, 9 card views, shared context menu, system tray, and `--apply-dns` elevated CLI subcommand. **NO `unsafe` code allowed in `slate-app`.**

## Hard Engineering Guardrails
1. **Zero Shelling Out:** NEVER spawn `powershell.exe`, `cmd.exe`, or `wmic.exe`. The ONLY permitted external process spawns are:
   - Launching user-selected apps/games/Explorer (`ShellExecuteW`).
   - Running `netsh.exe` / `ipconfig.exe` strictly inside the self-elevated `--apply-dns` subcommand (`ShellExecuteExW` with `"runas"`).
2. **RAII Everything in `slate-win32`:** Every `HICON`, `HANDLE`, `HDEVINFO`, `HMODULE`, mapped view, and COM resource MUST be wrapped in a `Drop` struct. Never rely on manual cleanup calls.
3. **Win32 Subclassing Safety:** NEVER overwrite `gpui`'s `GWLP_WNDPROC` directly. Use `SetWindowSubclass` / `DefSubclassProc` for custom window message interception (`WM_WINDOWPOSCHANGING`, etc.) so `gpui` input and rendering remain intact.
4. **Event-Driven Rendering (Zero Idle Tax):**
   - No unconditional 60 FPS animation/redraw loops.
   - Static/interactive cards (`Apps`, `Games`, `Notes`) repaint only on user input or state change.
   - Telemetry cards repaint only when values actually change (1–2 Hz).
   - `Visualizer` caps at 25 FPS (15 FPS on battery) and **completely stops/drops the WASAPI loopback client** after 2 s of silence (`peak < 0.002`) or when fullscreen-hidden.
5. **Single-Step Verification:** Never implement multiple phases in one go. Complete and verify the current phase's exit criteria before starting the next.

## Mandatory Legacy Bug Fixes (Do NOT Port These Bugs)
- **No `setdns` double-UAC:** Direct `ShellExecuteExW("runas")` to self with `--apply-dns` (eliminates the old 2 s named-pipe timeout race).
- **True cover-art format detection:** Sniff image magic bytes (JPEG/PNG/WebP) instead of saving JPEGs with a `.png` extension.
- **LHM IPv6 loopback:** Accept `127.0.0.1`, `localhost`, and `[::1]` for LibreHardwareMonitor HTTP.
- **Game Hub Discord icon:** Include `Discord` in the icon extraction pass.
- **Consistent defaults & state:** `net_ping_enabled` defaults to `false`; re-apply `DesktopTidy` on startup when enabled; roll back copied auto-import shortcuts if catalog write fails; support exact-ID + substring matching in `Overrides.txt`.
- **Native UTF-8/UTF-16 everywhere:** Zero Win-1252 / BOM mojibake workarounds.

## Roadmap Phases
- **Phase 0:** Workspace scaffold + Win32 desktop-layer HWND spike (2 dummy cards, `Win + D` survival, Per-Monitor DPI v2, `DisplayProbe` fullscreen/SnippingTool filter).
- **Phase 1:** `slate-core` + Telemetry/Usage/Battery/Network engine + `--dump-telemetry` CLI + Rainmeter CSV/Notes/Prefs migrator.
- **Phase 2:** Media (WinRT SMTC + Core Audio + HSL accent/iTunes fallback) + zero-idle WASAPI FFT Visualizer backend.
- **Phase 3:** Native Apps & Games scanners (`.lnk`/AUMID COM, Steam/Epic/HoYo/BFS, `IFileOpenDialog`, `DesktopTidy`, native 128px PNG icon cache).
- **Phase 4:** `gpui` shell, 9 themes + Windows accent watcher, layout engine, system tray, shared context menu, and 5 stat/visual cards.
- **Phase 5:** Interactive cards (`NowPlaying`, `Notes`, `Apps`, `Games` with live-as-you-type search).
- **Phase 6:** Soak test (handle/memory/GPU idle profiling) & polish.
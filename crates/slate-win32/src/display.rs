//! Native `DisplayProbe` backend: Per-Monitor DPI v2 enumeration, `QueryDisplayConfig`
//! stable `device_path` & cloned-target aggregation, DWM borderless/maximized fullscreen
//! detection, 250 ms hot-plug refresh coalescing, screenshot/capture-overlay exclusion,
//! and 2 s debounce channel emitter.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crossbeam_channel::{Receiver, Sender, bounded};
use slate_core::{
    CaptureOverlayInfo, DisplayEvent, DisplaySnapshot, FullscreenDebouncer, FullscreenReason,
    FullscreenState, MonitorInfo, MonitorKind, PixelRect, frame_coverage_ratio,
    is_ignored_capture_overlay, window_covers_monitor,
};
use windows::Win32::Devices::Display::{
    DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME, DISPLAYCONFIG_DEVICE_INFO_GET_TARGET_NAME,
    DISPLAYCONFIG_DEVICE_INFO_HEADER, DISPLAYCONFIG_MODE_INFO,
    DISPLAYCONFIG_OUTPUT_TECHNOLOGY_DISPLAYPORT_EMBEDDED, DISPLAYCONFIG_OUTPUT_TECHNOLOGY_INTERNAL,
    DISPLAYCONFIG_OUTPUT_TECHNOLOGY_LVDS, DISPLAYCONFIG_OUTPUT_TECHNOLOGY_UDI_EMBEDDED,
    DISPLAYCONFIG_PATH_INFO, DISPLAYCONFIG_SOURCE_DEVICE_NAME, DISPLAYCONFIG_TARGET_DEVICE_NAME,
    DisplayConfigGetDeviceInfo, GetDisplayConfigBufferSizes, QDC_ONLY_ACTIVE_PATHS,
    QueryDisplayConfig,
};
use windows::Win32::Foundation::{
    CloseHandle, ERROR_INSUFFICIENT_BUFFER, HANDLE, HWND, LPARAM, RECT, WIN32_ERROR,
};
use windows::Win32::Graphics::Dwm::{DWMWA_CLOAKED, DWMWA_EXTENDED_FRAME_BOUNDS, DwmGetWindowAttribute};
use windows::Win32::Graphics::Gdi::{
    EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR, MONITOR_DEFAULTTONEAREST, MONITORINFO,
    MONITORINFOEXW, MonitorFromWindow,
};
use windows::Win32::System::Threading::{
    OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
};
use windows::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, GetDpiForMonitor, MDT_EFFECTIVE_DPI,
    SetProcessDpiAwarenessContext,
};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GWL_EXSTYLE, GWL_STYLE, GetClassNameW, GetForegroundWindow, GetWindowLongW,
    GetWindowRect, GetWindowThreadProcessId, IsIconic, IsWindow, IsWindowVisible, IsZoomed,
    MONITORINFOF_PRIMARY, WS_CAPTION, WS_EX_TOOLWINDOW, WS_THICKFRAME,
};
use windows::core::{BOOL, PWSTR};

use crate::{utf16_nul_to_string, window_title};

const PROBE_TICK_ACTIVE: Duration = Duration::from_millis(250);
const PROBE_TICK_RELAXED: Duration = Duration::from_millis(500);
const MONITOR_REFRESH_INTERVAL: Duration = Duration::from_secs(15);
const REFRESH_COALESCE_WINDOW: Duration = Duration::from_millis(250);
const MAX_REFRESH_COALESCE: Duration = Duration::from_millis(750);
const PRECHECK_NON_MAX_COVERAGE_MIN: f64 = 0.80;

/// Trailing-edge debouncer coalescing rapid `request_refresh()` bursts (e.g.
/// `WM_DISPLAYCHANGE` + `WM_SETTINGCHANGE`) into a single monitor scan.
struct RefreshCoalescer {
    window: Duration,
    max_delay: Duration,
    first_request: Option<Instant>,
    due: Option<Instant>,
}

impl RefreshCoalescer {
    fn new(window: Duration, max_delay: Duration) -> Self {
        Self {
            window,
            max_delay,
            first_request: None,
            due: None,
        }
    }

    fn record(&mut self, now: Instant) {
        let first = *self.first_request.get_or_insert(now);
        let capped_due = (now + self.window).min(first + self.max_delay);
        self.due = Some(capped_due);
    }

    fn next_deadline(&self) -> Option<Instant> {
        self.due
    }

    fn take_if_due(&mut self, now: Instant) -> bool {
        if self.due.is_some_and(|d| now >= d) {
            self.first_request = None;
            self.due = None;
            true
        } else {
            false
        }
    }
}

struct OwnedHandle(HANDLE);

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        if !self.0.is_invalid() && !self.0.0.is_null() {
            // SAFETY: `self.0` is an owned Win32 kernel handle.
            let _ = unsafe { CloseHandle(self.0) };
        }
    }
}

/// Ensures Per-Monitor DPI v2 awareness (safe if already declared by the app manifest).
pub fn ensure_per_monitor_dpi_v2() {
    // SAFETY: process-global awareness setting; returns benign error if manifest already set it.
    let _ = unsafe { SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
}

enum ProbeCommand {
    Refresh,
    Shutdown,
}

/// Background display and fullscreen probe with RAII thread shutdown.
pub struct DisplayProbe {
    cmd_tx: Option<Sender<ProbeCommand>>,
    stop: Arc<AtomicBool>,
    events_rx: Receiver<DisplayEvent>,
    snapshot: Arc<Mutex<DisplaySnapshot>>,
    thread: Option<JoinHandle<()>>,
}

impl DisplayProbe {
    pub fn start(debug_desktop: bool, on_battery: Arc<AtomicBool>) -> Self {
        ensure_per_monitor_dpi_v2();

        let (cmd_tx, cmd_rx) = bounded::<ProbeCommand>(8);
        let (events_tx, events_rx) = bounded::<DisplayEvent>(64);
        let stop = Arc::new(AtomicBool::new(false));

        let initial_monitors = enumerate_monitors();
        let initial_snapshot = DisplaySnapshot {
            monitors: initial_monitors.clone(),
            fullscreen: FullscreenState::default(),
        };
        let snapshot = Arc::new(Mutex::new(initial_snapshot));
        let thread_snapshot = Arc::clone(&snapshot);
        let thread_stop = Arc::clone(&stop);

        let thread = thread::Builder::new()
            .name("slate-display-probe".to_string())
            .spawn(move || {
                probe_loop(
                    cmd_rx,
                    thread_stop,
                    events_tx,
                    thread_snapshot,
                    initial_monitors,
                    on_battery,
                    debug_desktop,
                );
            })
            .expect("failed to spawn slate-display-probe thread");

        Self {
            cmd_tx: Some(cmd_tx),
            stop,
            events_rx,
            snapshot,
            thread: Some(thread),
        }
    }

    pub fn events(&self) -> &Receiver<DisplayEvent> {
        &self.events_rx
    }

    pub fn snapshot(&self) -> DisplaySnapshot {
        self.snapshot
            .lock()
            .map(|s| s.clone())
            .unwrap_or_default()
    }

    /// Forces an immediate monitor re-enumeration and fullscreen check.
    pub fn request_refresh(&self) {
        if let Some(ref tx) = self.cmd_tx {
            let _ = tx.try_send(ProbeCommand::Refresh);
        }
    }
}

impl Drop for DisplayProbe {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(tx) = self.cmd_tx.take() {
            let _ = tx.try_send(ProbeCommand::Shutdown);
            drop(tx);
        }
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

fn probe_loop(
    cmd_rx: Receiver<ProbeCommand>,
    stop: Arc<AtomicBool>,
    events_tx: Sender<DisplayEvent>,
    shared_snapshot: Arc<Mutex<DisplaySnapshot>>,
    mut monitors: Vec<MonitorInfo>,
    on_battery: Arc<AtomicBool>,
    debug_desktop: bool,
) {
    let current_pid = std::process::id();
    let mut debouncers: HashMap<String, FullscreenDebouncer> = HashMap::new();
    let mut last_stable_reasons: HashMap<String, FullscreenReason> = HashMap::new();
    let mut last_fs = FullscreenState::default();
    let mut last_monitor_scan = Instant::now();
    let mut refresh_coalescer = RefreshCoalescer::new(REFRESH_COALESCE_WINDOW, MAX_REFRESH_COALESCE);

    loop {
        if stop.load(Ordering::SeqCst) {
            break;
        }
        let now_before_wait = Instant::now();
        let base_tick =
            if on_battery.load(Ordering::Acquire) || last_fs.pending_transition.is_none() {
                PROBE_TICK_RELAXED
            } else {
                PROBE_TICK_ACTIVE
            };
        let tick_interval = match refresh_coalescer.next_deadline() {
            Some(due) => due.saturating_duration_since(now_before_wait).min(base_tick),
            None => base_tick,
        };
        let mut got_refresh_cmd = false;
        match cmd_rx.recv_timeout(tick_interval) {
            Ok(ProbeCommand::Shutdown) | Err(crossbeam_channel::RecvTimeoutError::Disconnected) => {
                break;
            }
            Ok(ProbeCommand::Refresh) => {
                got_refresh_cmd = true;
            }
            Err(crossbeam_channel::RecvTimeoutError::Timeout) => {}
        }
        if stop.load(Ordering::SeqCst) {
            break;
        }
        // Drain any additional queued commands without blocking.
        while let Ok(cmd) = cmd_rx.try_recv() {
            match cmd {
                ProbeCommand::Shutdown => return,
                ProbeCommand::Refresh => got_refresh_cmd = true,
            }
        }
        if stop.load(Ordering::SeqCst) {
            break;
        }

        let now = Instant::now();
        if got_refresh_cmd {
            refresh_coalescer.record(now);
        }
        let coalesced_refresh_ready = refresh_coalescer.take_if_due(now);
        if got_refresh_cmd && !coalesced_refresh_ready {
            // Let rapid WM_DISPLAYCHANGE / WM_SETTINGCHANGE bursts settle before scanning.
            continue;
        }

        if coalesced_refresh_ready
            || now.duration_since(last_monitor_scan) >= MONITOR_REFRESH_INTERVAL
        {
            last_monitor_scan = now;
            let scanned = enumerate_monitors();
            if scanned != monitors {
                monitors = scanned;
                debouncers.retain(|dev, _| {
                    monitors
                        .iter()
                        .any(|m| m.device_name.eq_ignore_ascii_case(dev))
                });
                last_stable_reasons.retain(|dev, _| {
                    monitors
                        .iter()
                        .any(|m| m.device_name.eq_ignore_ascii_case(dev))
                });
                if let Ok(mut snap) = shared_snapshot.lock() {
                    snap.monitors = monitors.clone();
                }
                if debug_desktop {
                    eprintln!("[display] monitors changed: {} active", monitors.len());
                }
                let _ = events_tx.try_send(DisplayEvent::MonitorsChanged(monitors.clone()));
            }
        }

        let scan = scan_monitor_coverage(&monitors, current_pid);
        let mut any_stable_flipped = false;
        let mut covered_monitors: Vec<(String, FullscreenReason)> = Vec::new();
        let mut pending_transition: Option<bool> = None;

        for (idx, mon) in monitors.iter().enumerate() {
            let live_hit = scan.per_monitor.get(idx).and_then(|e| e.as_ref());
            let raw = live_hit.is_some();
            let deb = debouncers
                .entry(mon.device_name.clone())
                .or_insert_with(|| FullscreenDebouncer::new(FullscreenDebouncer::DEFAULT_DEBOUNCE));
            if let Some(flipped) = deb.update(raw, now) {
                any_stable_flipped = true;
                if !flipped {
                    last_stable_reasons.remove(&mon.device_name);
                }
            }
            if pending_transition.is_none() {
                pending_transition = deb.pending_target();
            }
            if deb.stable() {
                let reason = live_hit
                    .map(|entry| entry.reason)
                    .or_else(|| last_stable_reasons.get(&mon.device_name).copied())
                    .unwrap_or(FullscreenReason::MaximizedAutoHideTaskbar);
                last_stable_reasons.insert(mon.device_name.clone(), reason);
                covered_monitors.push((mon.device_name.clone(), reason));
            }
        }
        covered_monitors.sort_by(|a, b| a.0.cmp(&b.0));

        // Choose the most relevant representative monitor/window for scalar fields & debug logs.
        let representative = scan
            .per_monitor
            .iter()
            .enumerate()
            .filter_map(|(idx, slot)| slot.as_ref().map(|entry| (idx, entry)))
            .max_by_key(|(idx, entry)| {
                let is_covers = entry.reason == FullscreenReason::CoversMonitor;
                let is_fg_mon = scan.foreground_monitor == Some(*idx);
                (is_covers, is_fg_mon)
            });

        let (monitor_device, reason, fg_class, fg_proc, fg_title) =
            if let Some((idx, entry)) = representative {
                (
                    Some(monitors[idx].device_name.clone()),
                    Some(entry.reason),
                    entry.class_name.clone(),
                    entry.process_name.clone(),
                    entry.title.clone(),
                )
            } else if let Some((dev, r)) = covered_monitors.first() {
                (Some(dev.clone()), Some(*r), String::new(), String::new(), String::new())
            } else {
                (None, None, String::new(), String::new(), String::new())
            };

        let any_raw = scan.per_monitor.iter().any(Option::is_some);
        let next_fs = FullscreenState {
            raw_fullscreen: any_raw,
            stable_fullscreen: !covered_monitors.is_empty(),
            pending_transition,
            reason,
            monitor_device,
            covered_monitors,
            foreground_class: fg_class,
            foreground_process: fg_proc,
            foreground_title: fg_title,
            ignored_overlay: scan.ignored_overlay,
        };

        let stable_changed = any_stable_flipped
            || next_fs.stable_fullscreen != last_fs.stable_fullscreen
            || next_fs.covered_monitors != last_fs.covered_monitors;
        let raw_changed = next_fs.raw_fullscreen != last_fs.raw_fullscreen
            || next_fs.pending_transition != last_fs.pending_transition
            || next_fs.reason != last_fs.reason
            || next_fs.monitor_device != last_fs.monitor_device
            || next_fs.foreground_class != last_fs.foreground_class
            || next_fs.foreground_process != last_fs.foreground_process
            || next_fs.ignored_overlay != last_fs.ignored_overlay;

        if raw_changed || stable_changed {
            if let Ok(mut snap) = shared_snapshot.lock() {
                snap.fullscreen = next_fs.clone();
            }
            last_fs = next_fs.clone();

            if raw_changed {
                if debug_desktop {
                    if let Some(overlay) = &next_fs.ignored_overlay {
                        eprintln!(
                            "[display] IGNORED capture overlay token={} proc={:?} class={:?}",
                            overlay.matched_token, overlay.process_name, overlay.class_name
                        );
                    } else {
                        eprintln!(
                            "[display] raw_fullscreen={} pending={:?} mon={:?} reason={:?} proc={:?} class={:?}",
                            next_fs.raw_fullscreen,
                            next_fs.pending_transition,
                            next_fs.monitor_device,
                            next_fs.reason.map(|r| r.as_str()),
                            next_fs.foreground_process,
                            next_fs.foreground_class
                        );
                    }
                }
                let _ = events_tx.try_send(DisplayEvent::FullscreenRawChanged(next_fs.clone()));
            }

            if stable_changed {
                if debug_desktop {
                    eprintln!(
                        "[display] STABLE fullscreen={} covered={:?} proc={:?} class={:?}",
                        next_fs.stable_fullscreen,
                        next_fs.covered_monitors,
                        next_fs.foreground_process,
                        next_fs.foreground_class
                    );
                }
                let _ = events_tx.try_send(DisplayEvent::FullscreenStableChanged(next_fs));
            }
        }
    }
}

struct CoveringWindowEntry {
    reason: FullscreenReason,
    class_name: String,
    process_name: String,
    title: String,
}

struct WindowCoverageScan {
    per_monitor: Vec<Option<CoveringWindowEntry>>,
    foreground_monitor: Option<usize>,
    ignored_overlay: Option<CaptureOverlayInfo>,
}

struct EnumWindowsCtx<'a> {
    monitors: &'a [MonitorInfo],
    current_pid: u32,
    fg_hwnd: HWND,
    class_buf: [u16; 256],
    per_monitor: Vec<Option<CoveringWindowEntry>>,
    ignored_overlay: Option<CaptureOverlayInfo>,
}

fn utf16_eq_ascii(buf: &[u16], ascii: &str) -> bool {
    buf.len() == ascii.len()
        && buf
            .iter()
            .zip(ascii.bytes())
            .all(|(&u, b)| u == u16::from(b))
}

fn utf16_nul_eq_ignore_ascii_case(buf: &[u16], s: &str) -> bool {
    let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    if len != s.len() {
        return false;
    }
    buf[..len]
        .iter()
        .zip(s.bytes())
        .all(|(&u, b)| u <= 0x7F && (u as u8).eq_ignore_ascii_case(&b))
}

fn is_shell_class_utf16(buf: &[u16]) -> bool {
    utf16_eq_ascii(buf, "Progman")
        || utf16_eq_ascii(buf, "WorkerW")
        || utf16_eq_ascii(buf, "Shell_TrayWnd")
        || utf16_eq_ascii(buf, "Shell_SecondaryTrayWnd")
}

fn is_borderless_window_style(style: u32) -> bool {
    (style & WS_CAPTION.0) != WS_CAPTION.0 && (style & WS_THICKFRAME.0) == 0
}

fn monitor_index_for_hwnd(hwnd: HWND, monitors: &[MonitorInfo]) -> Option<usize> {
    // SAFETY: read-only monitor lookup for a validated `HWND`.
    let hmon = unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST) };
    if hmon.0.is_null() {
        return None;
    }
    let mut info = MONITORINFOEXW::default();
    info.monitorInfo.cbSize = std::mem::size_of::<MONITORINFOEXW>() as u32;
    // SAFETY: `cbSize` is initialized to `MONITORINFOEXW` size.
    if !unsafe { GetMonitorInfoW(hmon, (&raw mut info).cast::<MONITORINFO>()) }.as_bool() {
        return None;
    }
    if let Some(idx) = monitors
        .iter()
        .position(|m| utf16_nul_eq_ignore_ascii_case(&info.szDevice, &m.device_name))
    {
        return Some(idx);
    }
    // Non-ASCII fallback (defensive only; Windows GDI device names are ASCII `\\.\DISPLAYn`).
    if info.szDevice.iter().take_while(|&&c| c != 0).any(|&c| c > 0x7F) {
        let dev = utf16_nul_to_string(&info.szDevice);
        return monitors
            .iter()
            .position(|m| m.device_name.eq_ignore_ascii_case(&dev));
    }
    None
}

fn scan_monitor_coverage(monitors: &[MonitorInfo], current_pid: u32) -> WindowCoverageScan {
    // SAFETY: read-only foreground window query used solely for tie-breaking & debug overlay tracking.
    let fg_hwnd = unsafe { GetForegroundWindow() };
    let foreground_monitor = if !fg_hwnd.0.is_null() {
        monitor_index_for_hwnd(fg_hwnd, monitors)
    } else {
        None
    };

    let mut per_monitor = Vec::with_capacity(monitors.len());
    per_monitor.resize_with(monitors.len(), || None);

    let mut ctx = EnumWindowsCtx {
        monitors,
        current_pid,
        fg_hwnd,
        class_buf: [0u16; 256],
        per_monitor,
        ignored_overlay: None,
    };

    unsafe extern "system" fn enum_windows_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
        if hwnd.0.is_null() {
            return BOOL(1);
        }
        // SAFETY: `ctx` outlives the synchronous `EnumWindows` call.
        let ctx = unsafe { &mut *(lparam.0 as *mut EnumWindowsCtx<'_>) };

        // 1. Cheapest in-kernel window validity/visibility/minimized checks first.
        if !unsafe { IsWindow(Some(hwnd)) }.as_bool()
            || !unsafe { IsWindowVisible(hwnd) }.as_bool()
            || unsafe { IsIconic(hwnd) }.as_bool()
        {
            return BOOL(1);
        }

        // 2. Ignore tool windows (floating overlays, popups, tooltips) before DWM RPCs.
        // SAFETY: read-only extended style query on a valid `HWND`.
        let ex_style = unsafe { GetWindowLongW(hwnd, GWL_EXSTYLE) } as u32;
        if (ex_style & WS_EX_TOOLWINDOW.0) != 0 {
            return BOOL(1);
        }

        // 3. Ignore SlateHUD's own windows before DWM RPCs.
        let mut pid = 0u32;
        // SAFETY: querying owning PID into stack variable.
        unsafe {
            GetWindowThreadProcessId(hwnd, Some(&mut pid));
        }
        if pid == 0 || pid == ctx.current_pid {
            return BOOL(1);
        }

        // 4. Ignore Windows desktop & taskbar shell classes using reusable stack UTF-16 buffer.
        // SAFETY: `ctx.class_buf` is a valid stack buffer of 256 UTF-16 code units.
        let class_len = unsafe { GetClassNameW(hwnd, &mut ctx.class_buf) }.max(0) as usize;
        if is_shell_class_utf16(&ctx.class_buf[..class_len]) {
            return BOOL(1);
        }

        // 5. Resolve owning monitor (stack UTF-16 comparison, zero heap allocation) & fast-skip.
        let Some(mon_idx) = monitor_index_for_hwnd(hwnd, ctx.monitors) else {
            return BOOL(1);
        };
        if ctx.per_monitor[mon_idx]
            .as_ref()
            .is_some_and(|e| e.reason == FullscreenReason::CoversMonitor)
            && hwnd != ctx.fg_hwnd
        {
            return BOOL(1);
        }
        let monitor = &ctx.monitors[mon_idx];

        // 6. Cheap geometry pre-filter: non-maximized windows whose outer `GetWindowRect` covers
        // < 80% of the monitor cannot cover >= 95% via `DWMWA_EXTENDED_FRAME_BOUNDS`, letting us
        // skip both `DWMWA_CLOAKED` and `DWMWA_EXTENDED_FRAME_BOUNDS` DWM IPCs on idle desktops.
        // SAFETY: read-only maximized state check.
        let is_maximized = unsafe { IsZoomed(hwnd) }.as_bool();
        if !is_maximized {
            let mut raw_rect = RECT::default();
            if unsafe { GetWindowRect(hwnd, &mut raw_rect) }.is_ok() {
                let raw_px = PixelRect::new(
                    raw_rect.left,
                    raw_rect.top,
                    raw_rect.right,
                    raw_rect.bottom,
                );
                if frame_coverage_ratio(&raw_px, &monitor.bounds) < PRECHECK_NON_MAX_COVERAGE_MIN {
                    return BOOL(1);
                }
            }
        }

        // 7. Only now pay for DWM cloaked + extended frame bounds checks.
        if is_window_cloaked(hwnd) {
            return BOOL(1);
        }
        let Some(frame) = extended_frame_bounds(hwnd) else {
            return BOOL(1);
        };
        // SAFETY: read-only style query on a valid `HWND`.
        let style = unsafe { GetWindowLongW(hwnd, GWL_STYLE) } as u32;
        let is_borderless = is_borderless_window_style(style);
        let Some(reason) = window_covers_monitor(&frame, monitor, is_maximized, is_borderless)
        else {
            return BOOL(1);
        };

        // 8. Only allocate strings and query process/title for windows actually covering a monitor.
        let class_name = String::from_utf16_lossy(&ctx.class_buf[..class_len]);
        let process_name = process_basename(pid);
        let title = window_title(hwnd);
        if let Some(token) = is_ignored_capture_overlay(&class_name, &process_name, &title) {
            if ctx.ignored_overlay.is_none() || hwnd == ctx.fg_hwnd {
                ctx.ignored_overlay = Some(CaptureOverlayInfo {
                    class_name,
                    process_name,
                    title,
                    matched_token: token,
                });
            }
            return BOOL(1);
        }

        let should_replace = match &ctx.per_monitor[mon_idx] {
            None => true,
            Some(existing) => {
                existing.reason == FullscreenReason::MaximizedAutoHideTaskbar
                    && reason == FullscreenReason::CoversMonitor
            }
        };
        if should_replace {
            ctx.per_monitor[mon_idx] = Some(CoveringWindowEntry {
                reason,
                class_name,
                process_name,
                title,
            });
        }

        BOOL(1)
    }

    // SAFETY: `ctx` lives on the stack for the entire synchronous `EnumWindows` traversal.
    unsafe {
        let _ = EnumWindows(Some(enum_windows_proc), LPARAM((&raw mut ctx) as isize));
    }

    WindowCoverageScan {
        per_monitor: ctx.per_monitor,
        foreground_monitor,
        ignored_overlay: ctx.ignored_overlay,
    }
}

fn is_window_cloaked(hwnd: HWND) -> bool {
    let mut cloaked = 0u32;
    // SAFETY: `cloaked` is a valid `u32` matching `DWMWA_CLOAKED`.
    let res = unsafe {
        DwmGetWindowAttribute(
            hwnd,
            DWMWA_CLOAKED,
            (&raw mut cloaked).cast(),
            std::mem::size_of::<u32>() as u32,
        )
    };
    res.is_ok() && cloaked != 0
}

fn extended_frame_bounds(hwnd: HWND) -> Option<PixelRect> {
    let mut rect = RECT::default();
    // SAFETY: `rect` matches the `RECT` size expected by `DWMWA_EXTENDED_FRAME_BOUNDS`.
    let dwm_ok = unsafe {
        DwmGetWindowAttribute(
            hwnd,
            DWMWA_EXTENDED_FRAME_BOUNDS,
            (&raw mut rect).cast(),
            std::mem::size_of::<RECT>() as u32,
        )
    }
    .is_ok();

    if !dwm_ok {
        // SAFETY: fallback to classic window bounds if DWM attribute fails.
        if unsafe { GetWindowRect(hwnd, &mut rect) }.is_err() {
            return None;
        }
    }

    Some(PixelRect::new(rect.left, rect.top, rect.right, rect.bottom))
}

fn process_basename(pid: u32) -> String {
    if pid == 0 {
        return String::new();
    }
    // SAFETY: request minimal query-limited handle wrapped in RAII `OwnedHandle`.
    let Ok(handle) = (unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) }) else {
        return String::new();
    };
    let handle = OwnedHandle(handle);
    let mut buf = [0u16; 512];
    let mut len = buf.len() as u32;
    // SAFETY: `buf` is valid for `len` UTF-16 code units.
    if unsafe { QueryFullProcessImageNameW(handle.0, Default::default(), PWSTR(buf.as_mut_ptr()), &mut len) }.is_err() {
        return String::new();
    }
    let full = String::from_utf16_lossy(&buf[..len as usize]);
    full.rsplit(['\\', '/']).next().unwrap_or(&full).to_string()
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct RawTargetInfo {
    friendly_name: String,
    device_path: String,
    kind: MonitorKind,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct TargetMetadata {
    friendly_name: String,
    device_path: String,
    kind: MonitorKind,
}

fn desktop_dpi_scale_pct(dpi_x: u32) -> u32 {
    dpi_x.max(96).saturating_mul(100).saturating_add(48) / 96
}

fn aggregate_target_metadata(gdi_name: &str, mut targets: Vec<RawTargetInfo>) -> TargetMetadata {
    // Sort deterministically: internal/laptop panel first, then non-empty device_path,
    // then lexicographically by device_path and friendly_name.
    targets.sort_by(|a, b| {
        (a.kind != MonitorKind::Laptop)
            .cmp(&(b.kind != MonitorKind::Laptop))
            .then_with(|| a.device_path.is_empty().cmp(&b.device_path.is_empty()))
            .then_with(|| {
                a.device_path
                    .to_ascii_lowercase()
                    .cmp(&b.device_path.to_ascii_lowercase())
            })
            .then_with(|| {
                a.friendly_name
                    .to_ascii_lowercase()
                    .cmp(&b.friendly_name.to_ascii_lowercase())
            })
    });

    // Deduplicate identical active paths (same non-empty device_path).
    let mut deduped: Vec<RawTargetInfo> = Vec::with_capacity(targets.len());
    for target in targets {
        if !target.device_path.is_empty()
            && deduped
                .iter()
                .any(|existing| existing.device_path.eq_ignore_ascii_case(&target.device_path))
        {
            continue;
        }
        deduped.push(target);
    }

    let kind = if deduped.iter().any(|t| t.kind == MonitorKind::Laptop) {
        MonitorKind::Laptop
    } else {
        MonitorKind::External
    };

    let device_path = deduped
        .iter()
        .find(|t| !t.device_path.is_empty())
        .map(|t| t.device_path.clone())
        .unwrap_or_default();

    let mut labels: Vec<String> = Vec::new();
    for target in &deduped {
        let trimmed = target.friendly_name.trim();
        let label = if !trimmed.is_empty() {
            trimmed.to_string()
        } else if target.kind == MonitorKind::Laptop {
            "Built-in Display".to_string()
        } else {
            continue;
        };
        if !labels.iter().any(|existing| existing.eq_ignore_ascii_case(&label)) {
            labels.push(label);
        }
    }

    let friendly_name = if !labels.is_empty() {
        labels.join(" + ")
    } else if kind == MonitorKind::Laptop {
        "Built-in Display".to_string()
    } else {
        gdi_name.to_string()
    };

    TargetMetadata {
        friendly_name,
        device_path,
        kind,
    }
}

fn query_display_config_metadata() -> HashMap<String, TargetMetadata> {
    let mut grouped: HashMap<String, Vec<RawTargetInfo>> = HashMap::new();

    let mut paths: Vec<DISPLAYCONFIG_PATH_INFO> = Vec::new();
    let mut modes: Vec<DISPLAYCONFIG_MODE_INFO> = Vec::new();

    let mut query_ok = false;
    for _ in 0..4 {
        let mut path_count = 0u32;
        let mut mode_count = 0u32;
        // SAFETY: querying buffer sizes for active display paths.
        let err = unsafe {
            GetDisplayConfigBufferSizes(QDC_ONLY_ACTIVE_PATHS, &mut path_count, &mut mode_count)
        };
        if err != WIN32_ERROR(0) {
            return HashMap::new();
        }
        paths.resize(path_count as usize, DISPLAYCONFIG_PATH_INFO::default());
        modes.resize(mode_count as usize, DISPLAYCONFIG_MODE_INFO::default());

        // SAFETY: `paths` and `modes` match `path_count` and `mode_count`.
        let err = unsafe {
            QueryDisplayConfig(
                QDC_ONLY_ACTIVE_PATHS,
                &mut path_count,
                paths.as_mut_ptr(),
                &mut mode_count,
                modes.as_mut_ptr(),
                None,
            )
        };
        if err == WIN32_ERROR(0) {
            paths.truncate(path_count as usize);
            query_ok = true;
            break;
        }
        if err != ERROR_INSUFFICIENT_BUFFER {
            return HashMap::new();
        }
    }
    if !query_ok {
        return HashMap::new();
    }

    for path in &paths {
        let mut source_name = DISPLAYCONFIG_SOURCE_DEVICE_NAME {
            header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
                r#type: DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME,
                size: std::mem::size_of::<DISPLAYCONFIG_SOURCE_DEVICE_NAME>() as u32,
                adapterId: path.sourceInfo.adapterId,
                id: path.sourceInfo.id,
            },
            ..Default::default()
        };
        // SAFETY: header type/size/id match `DISPLAYCONFIG_SOURCE_DEVICE_NAME`.
        if unsafe { DisplayConfigGetDeviceInfo(&mut source_name.header) } != 0 {
            continue;
        }
        let gdi_name = utf16_nul_to_string(&source_name.viewGdiDeviceName);
        if gdi_name.is_empty() {
            continue;
        }

        let mut target_name = DISPLAYCONFIG_TARGET_DEVICE_NAME {
            header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
                r#type: DISPLAYCONFIG_DEVICE_INFO_GET_TARGET_NAME,
                size: std::mem::size_of::<DISPLAYCONFIG_TARGET_DEVICE_NAME>() as u32,
                adapterId: path.targetInfo.adapterId,
                id: path.targetInfo.id,
            },
            ..Default::default()
        };
        // SAFETY: header type/size/id match `DISPLAYCONFIG_TARGET_DEVICE_NAME`.
        let target_ok = unsafe { DisplayConfigGetDeviceInfo(&mut target_name.header) } == 0;
        let output_tech = if target_ok {
            target_name.outputTechnology
        } else {
            path.targetInfo.outputTechnology
        };
        let kind = if matches!(
            output_tech,
            DISPLAYCONFIG_OUTPUT_TECHNOLOGY_INTERNAL
                | DISPLAYCONFIG_OUTPUT_TECHNOLOGY_DISPLAYPORT_EMBEDDED
                | DISPLAYCONFIG_OUTPUT_TECHNOLOGY_UDI_EMBEDDED
                | DISPLAYCONFIG_OUTPUT_TECHNOLOGY_LVDS
        ) {
            MonitorKind::Laptop
        } else {
            MonitorKind::External
        };
        let (friendly_name, device_path) = if target_ok {
            (
                utf16_nul_to_string(&target_name.monitorFriendlyDeviceName)
                    .trim()
                    .to_string(),
                utf16_nul_to_string(&target_name.monitorDevicePath)
                    .trim()
                    .to_string(),
            )
        } else {
            (String::new(), String::new())
        };

        grouped.entry(gdi_name).or_default().push(RawTargetInfo {
            friendly_name,
            device_path,
            kind,
        });
    }

    grouped
        .into_iter()
        .map(|(gdi_name, targets)| {
            let meta = aggregate_target_metadata(&gdi_name, targets);
            (gdi_name, meta)
        })
        .collect()
}

fn enumerate_monitors() -> Vec<MonitorInfo> {
    let metadata = query_display_config_metadata();
    let mut handles: Vec<HMONITOR> = Vec::new();

    unsafe extern "system" fn enum_proc(
        hmonitor: HMONITOR,
        _hdc: HDC,
        _rect: *mut RECT,
        lparam: LPARAM,
    ) -> BOOL {
        let list = unsafe { &mut *(lparam.0 as *mut Vec<HMONITOR>) };
        list.push(hmonitor);
        BOOL(1)
    }

    // SAFETY: `handles` outlives synchronous `EnumDisplayMonitors`.
    unsafe {
        let _ = EnumDisplayMonitors(
            None,
            None,
            Some(enum_proc),
            LPARAM((&raw mut handles) as isize),
        );
    }

    let mut monitors = Vec::with_capacity(handles.len());
    for hmon in handles {
        let mut info = MONITORINFOEXW::default();
        info.monitorInfo.cbSize = std::mem::size_of::<MONITORINFOEXW>() as u32;
        // SAFETY: `cbSize` is set to `MONITORINFOEXW` size.
        if !unsafe { GetMonitorInfoW(hmon, (&raw mut info).cast::<MONITORINFO>()) }.as_bool() {
            continue;
        }
        let device_name = utf16_nul_to_string(&info.szDevice);
        let rc_mon = info.monitorInfo.rcMonitor;
        let rc_work = info.monitorInfo.rcWork;
        let is_primary = (info.monitorInfo.dwFlags & MONITORINFOF_PRIMARY) != 0;

        let mut dpi_x = 96u32;
        let mut dpi_y = 96u32;
        // SAFETY: querying effective DPI for valid `HMONITOR`.
        let _ = unsafe { GetDpiForMonitor(hmon, MDT_EFFECTIVE_DPI, &mut dpi_x, &mut dpi_y) };
        let scale_factor_pct = desktop_dpi_scale_pct(dpi_x);

        let (friendly_name, device_path, kind) = match metadata.get(&device_name) {
            Some(meta) => (
                meta.friendly_name.clone(),
                meta.device_path.clone(),
                meta.kind,
            ),
            None => (device_name.clone(), String::new(), MonitorKind::External),
        };

        monitors.push(MonitorInfo {
            device_name,
            device_path,
            friendly_name,
            kind,
            is_primary,
            bounds: PixelRect::new(rc_mon.left, rc_mon.top, rc_mon.right, rc_mon.bottom),
            work_area: PixelRect::new(rc_work.left, rc_work.top, rc_work.right, rc_work.bottom),
            dpi_x,
            dpi_y,
            scale_factor_pct,
        });
    }

    monitors.sort_by(|a, b| b.is_primary.cmp(&a.is_primary).then_with(|| a.device_name.cmp(&b.device_name)));
    monitors
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn borderless_window_style_distinguishes_frameless_resizable_apps_from_fullscreen() {
        // Maximized frameless resizable egui/winit app (e.g. Aeri): WS_THICKFRAME set, WS_CAPTION absent.
        assert!(!is_borderless_window_style(0x170F_0000));
        // Maximized Chromium/Electron/Explorer with WS_CAPTION + WS_THICKFRAME.
        assert!(!is_borderless_window_style(0x17CF_0000));
        // Maximized borderless game with both WS_CAPTION and WS_THICKFRAME stripped.
        assert!(is_borderless_window_style(0x1700_0000));
        // WS_POPUP borderless fullscreen game.
        assert!(is_borderless_window_style(0x9600_0000));
        // Maximized browser F11 (strips WS_CAPTION | WS_THICKFRAME).
        let browser_f11 = 0x17CF_0000 & !(WS_CAPTION.0 | WS_THICKFRAME.0);
        assert!(is_borderless_window_style(browser_f11));
    }

    #[test]
    fn desktop_dpi_scale_pct_matches_standard_steps_without_uwp_plateaus() {
        assert_eq!(desktop_dpi_scale_pct(0), 100);
        assert_eq!(desktop_dpi_scale_pct(96), 100);
        assert_eq!(desktop_dpi_scale_pct(120), 125);
        assert_eq!(desktop_dpi_scale_pct(144), 150);
        assert_eq!(desktop_dpi_scale_pct(168), 175);
        assert_eq!(desktop_dpi_scale_pct(192), 200);
        assert_eq!(desktop_dpi_scale_pct(216), 225);
        assert_eq!(desktop_dpi_scale_pct(240), 250);
    }

    #[test]
    fn aggregate_target_metadata_combines_cloned_displays_deterministically() {
        let laptop = RawTargetInfo {
            friendly_name: String::new(),
            device_path: r"\\?\DISPLAY#BOE0A1F#4&1&0&UID1#{e6f07b5f}".to_string(),
            kind: MonitorKind::Laptop,
        };
        let ext = RawTargetInfo {
            friendly_name: "GS24F14".to_string(),
            device_path: r"\\?\DISPLAY#GIG2414#4&1&0&UID2#{e6f07b5f}".to_string(),
            kind: MonitorKind::External,
        };

        // Regardless of QueryDisplayConfig path order, output is identical.
        let m1 = aggregate_target_metadata(r"\\.\DISPLAY1", vec![laptop.clone(), ext.clone()]);
        let m2 = aggregate_target_metadata(r"\\.\DISPLAY1", vec![ext, laptop]);
        assert_eq!(m1, m2);
        assert_eq!(m1.kind, MonitorKind::Laptop);
        assert_eq!(m1.friendly_name, "Built-in Display + GS24F14");
        assert_eq!(m1.device_path, r"\\?\DISPLAY#BOE0A1F#4&1&0&UID1#{e6f07b5f}");

        // Empty laptop friendly name alone falls back to "Built-in Display".
        let solo_laptop = aggregate_target_metadata(
            r"\\.\DISPLAY1",
            vec![RawTargetInfo {
                friendly_name: "  ".to_string(),
                device_path: r"\\?\DISPLAY#LGD06A1#0".to_string(),
                kind: MonitorKind::Laptop,
            }],
        );
        assert_eq!(solo_laptop.friendly_name, "Built-in Display");
        assert_eq!(solo_laptop.kind, MonitorKind::Laptop);

        // Empty external friendly name alone falls back to GDI name.
        let virtual_ext = aggregate_target_metadata(
            r"\\.\DISPLAY3",
            vec![RawTargetInfo {
                friendly_name: String::new(),
                device_path: String::new(),
                kind: MonitorKind::External,
            }],
        );
        assert_eq!(virtual_ext.friendly_name, r"\\.\DISPLAY3");
        assert_eq!(virtual_ext.device_path, "");
        assert_eq!(virtual_ext.kind, MonitorKind::External);
    }

    #[test]
    fn refresh_coalescer_debounces_bursts_and_respects_max_cap() {
        let mut c = RefreshCoalescer::new(Duration::from_millis(250), Duration::from_millis(750));
        let t0 = Instant::now();
        assert_eq!(c.next_deadline(), None);
        assert!(!c.take_if_due(t0));

        // Burst of 3 events at t=0, t=50, t=120 -> coalesces into single trigger at t=370.
        c.record(t0);
        c.record(t0 + Duration::from_millis(50));
        c.record(t0 + Duration::from_millis(120));
        assert!(!c.take_if_due(t0 + Duration::from_millis(300)));
        assert!(!c.take_if_due(t0 + Duration::from_millis(369)));
        assert!(c.take_if_due(t0 + Duration::from_millis(370)));
        assert_eq!(c.next_deadline(), None);

        // Continuous events still fire by the 750 ms max cap.
        let t1 = t0 + Duration::from_secs(2);
        for step in 0..8 {
            c.record(t1 + Duration::from_millis(step * 100));
        }
        assert!(c.take_if_due(t1 + Duration::from_millis(750)));
    }
}

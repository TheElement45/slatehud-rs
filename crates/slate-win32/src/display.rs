//! Native `DisplayProbe` backend: Per-Monitor DPI v2 enumeration, `QueryDisplayConfig`
//! laptop-vs-external classification, DWM fullscreen + auto-hide-taskbar detection,
//! screenshot/capture-overlay exclusion, and 2 s debounce channel emitter.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crossbeam_channel::{Receiver, Sender, bounded};
use slate_core::{
    CaptureOverlayInfo, DisplayEvent, DisplaySnapshot, FullscreenDebouncer, FullscreenState,
    MonitorInfo, MonitorKind, PixelRect, frame_covers_monitor, is_ignored_capture_overlay,
    pick_monitor_for_rect,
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
    EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR, MONITORINFO, MONITORINFOEXW,
};
use windows::Win32::System::Threading::{
    OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
};
use windows::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, GetDpiForMonitor, MDT_EFFECTIVE_DPI,
    SetProcessDpiAwarenessContext,
};
use windows::Win32::UI::Shell::{ABM_GETSTATE, ABS_AUTOHIDE, APPBARDATA, GetScaleFactorForMonitor, SHAppBarMessage};
use windows::Win32::UI::WindowsAndMessaging::{
    GetForegroundWindow, GetWindowRect, GetWindowThreadProcessId, IsIconic, IsWindow,
    IsWindowVisible, IsZoomed, MONITORINFOF_PRIMARY,
};
use windows::core::{BOOL, PWSTR};

use crate::{utf16_nul_to_string, window_class_name, window_title};

const PROBE_TICK_INTERVAL: Duration = Duration::from_millis(250);
const MONITOR_REFRESH_INTERVAL: Duration = Duration::from_secs(2);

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
    cmd_tx: Sender<ProbeCommand>,
    events_rx: Receiver<DisplayEvent>,
    snapshot: Arc<Mutex<DisplaySnapshot>>,
    thread: Option<JoinHandle<()>>,
}

impl DisplayProbe {
    pub fn start(debug_desktop: bool) -> Self {
        ensure_per_monitor_dpi_v2();

        let (cmd_tx, cmd_rx) = bounded::<ProbeCommand>(8);
        let (events_tx, events_rx) = bounded::<DisplayEvent>(64);

        let initial_monitors = enumerate_monitors();
        let initial_snapshot = DisplaySnapshot {
            monitors: initial_monitors.clone(),
            fullscreen: FullscreenState::default(),
        };
        let snapshot = Arc::new(Mutex::new(initial_snapshot));
        let thread_snapshot = Arc::clone(&snapshot);

        let thread = thread::Builder::new()
            .name("slate-display-probe".to_string())
            .spawn(move || {
                probe_loop(
                    cmd_rx,
                    events_tx,
                    thread_snapshot,
                    initial_monitors,
                    debug_desktop,
                );
            })
            .expect("failed to spawn slate-display-probe thread");

        Self {
            cmd_tx,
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
        let _ = self.cmd_tx.try_send(ProbeCommand::Refresh);
    }
}

impl Drop for DisplayProbe {
    fn drop(&mut self) {
        let _ = self.cmd_tx.try_send(ProbeCommand::Shutdown);
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

fn probe_loop(
    cmd_rx: Receiver<ProbeCommand>,
    events_tx: Sender<DisplayEvent>,
    shared_snapshot: Arc<Mutex<DisplaySnapshot>>,
    mut monitors: Vec<MonitorInfo>,
    debug_desktop: bool,
) {
    let current_pid = std::process::id();
    let mut debouncer = FullscreenDebouncer::new(FullscreenDebouncer::DEFAULT_DEBOUNCE);
    let mut last_fs = FullscreenState::default();
    let mut last_monitor_scan = Instant::now();

    loop {
        let mut force_monitor_scan = false;
        match cmd_rx.recv_timeout(PROBE_TICK_INTERVAL) {
            Ok(ProbeCommand::Shutdown) | Err(crossbeam_channel::RecvTimeoutError::Disconnected) => {
                break;
            }
            Ok(ProbeCommand::Refresh) => {
                force_monitor_scan = true;
            }
            Err(crossbeam_channel::RecvTimeoutError::Timeout) => {}
        }

        let now = Instant::now();
        if force_monitor_scan || now.duration_since(last_monitor_scan) >= MONITOR_REFRESH_INTERVAL {
            last_monitor_scan = now;
            let scanned = enumerate_monitors();
            if scanned != monitors {
                monitors = scanned;
                if let Ok(mut snap) = shared_snapshot.lock() {
                    snap.monitors = monitors.clone();
                }
                if debug_desktop {
                    eprintln!("[display] monitors changed: {} active", monitors.len());
                }
                let _ = events_tx.try_send(DisplayEvent::MonitorsChanged(monitors.clone()));
            }
        }

        let mut next_fs = inspect_foreground_fullscreen(&monitors, current_pid);
        let stable_flipped = debouncer.update(next_fs.raw_fullscreen, now);
        next_fs.stable_fullscreen = debouncer.stable();
        next_fs.pending_transition = debouncer.pending_target();

        let raw_changed = next_fs.raw_fullscreen != last_fs.raw_fullscreen
            || next_fs.pending_transition != last_fs.pending_transition
            || next_fs.reason != last_fs.reason
            || next_fs.monitor_device != last_fs.monitor_device
            || next_fs.foreground_class != last_fs.foreground_class
            || next_fs.foreground_process != last_fs.foreground_process
            || next_fs.ignored_overlay != last_fs.ignored_overlay;

        if raw_changed || stable_flipped.is_some() {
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
                            "[display] raw_fullscreen={} pending={:?} reason={:?} proc={:?} class={:?}",
                            next_fs.raw_fullscreen,
                            next_fs.pending_transition,
                            next_fs.reason.map(|r| r.as_str()),
                            next_fs.foreground_process,
                            next_fs.foreground_class
                        );
                    }
                }
                let _ = events_tx.try_send(DisplayEvent::FullscreenRawChanged(next_fs.clone()));
            }

            if let Some(stable) = stable_flipped {
                if debug_desktop {
                    eprintln!(
                        "[display] STABLE fullscreen={stable} proc={:?} class={:?}",
                        next_fs.foreground_process, next_fs.foreground_class
                    );
                }
                let _ = events_tx.try_send(DisplayEvent::FullscreenStableChanged(next_fs));
            }
        }
    }
}

fn inspect_foreground_fullscreen(monitors: &[MonitorInfo], current_pid: u32) -> FullscreenState {
    // SAFETY: reading current foreground window handle.
    let hwnd = unsafe { GetForegroundWindow() };
    if hwnd.0.is_null() {
        return FullscreenState::default();
    }
    // SAFETY: basic window validity/visibility queries.
    if !unsafe { IsWindow(Some(hwnd)) }.as_bool()
        || !unsafe { IsWindowVisible(hwnd) }.as_bool()
        || unsafe { IsIconic(hwnd) }.as_bool()
    {
        return FullscreenState::default();
    }
    if is_window_cloaked(hwnd) {
        return FullscreenState::default();
    }

    let mut pid = 0u32;
    // SAFETY: querying owning PID into stack variable.
    unsafe {
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
    }
    if pid == current_pid {
        return FullscreenState::default();
    }

    let class_name = window_class_name(hwnd);
    if matches!(
        class_name.as_str(),
        "Progman" | "WorkerW" | "Shell_TrayWnd" | "Shell_SecondaryTrayWnd"
    ) {
        return FullscreenState::default();
    }

    let process_name = process_basename(pid);
    let title = window_title(hwnd);

    if let Some(token) = is_ignored_capture_overlay(&class_name, &process_name, &title) {
        return FullscreenState {
            raw_fullscreen: false,
            foreground_class: class_name.clone(),
            foreground_process: process_name.clone(),
            foreground_title: title.clone(),
            ignored_overlay: Some(CaptureOverlayInfo {
                class_name,
                process_name,
                title,
                matched_token: token,
            }),
            ..FullscreenState::default()
        };
    }

    let Some(frame) = extended_frame_bounds(hwnd) else {
        return FullscreenState {
            foreground_class: class_name,
            foreground_process: process_name,
            foreground_title: title,
            ..FullscreenState::default()
        };
    };

    let Some(monitor) = pick_monitor_for_rect(monitors, &frame) else {
        return FullscreenState {
            foreground_class: class_name,
            foreground_process: process_name,
            foreground_title: title,
            ..FullscreenState::default()
        };
    };

    // SAFETY: read-only maximized state check.
    let is_maximized = unsafe { IsZoomed(hwnd) }.as_bool();
    let autohide = is_taskbar_autohide();
    let reason = frame_covers_monitor(&frame, monitor, is_maximized, autohide);

    FullscreenState {
        raw_fullscreen: reason.is_some(),
        reason,
        monitor_device: Some(monitor.device_name.clone()),
        foreground_class: class_name,
        foreground_process: process_name,
        foreground_title: title,
        ..FullscreenState::default()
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

fn is_taskbar_autohide() -> bool {
    let mut data = APPBARDATA {
        cbSize: std::mem::size_of::<APPBARDATA>() as u32,
        ..Default::default()
    };
    // SAFETY: `cbSize` is initialized as required by `SHAppBarMessage`.
    let state = unsafe { SHAppBarMessage(ABM_GETSTATE, &mut data) } as u32;
    (state & ABS_AUTOHIDE) != 0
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

struct TargetMetadata {
    friendly_name: String,
    kind: MonitorKind,
}

fn query_display_config_metadata() -> HashMap<String, TargetMetadata> {
    let mut map = HashMap::new();

    let mut paths: Vec<DISPLAYCONFIG_PATH_INFO> = Vec::new();
    let mut modes: Vec<DISPLAYCONFIG_MODE_INFO> = Vec::new();

    for _ in 0..4 {
        let mut path_count = 0u32;
        let mut mode_count = 0u32;
        // SAFETY: querying buffer sizes for active display paths.
        let err = unsafe {
            GetDisplayConfigBufferSizes(QDC_ONLY_ACTIVE_PATHS, &mut path_count, &mut mode_count)
        };
        if err != WIN32_ERROR(0) {
            return map;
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
            break;
        }
        if err != ERROR_INSUFFICIENT_BUFFER {
            return map;
        }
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
        let friendly_name = if target_ok {
            let name = utf16_nul_to_string(&target_name.monitorFriendlyDeviceName);
            if name.is_empty() {
                gdi_name.clone()
            } else {
                name
            }
        } else {
            gdi_name.clone()
        };

        map.insert(gdi_name, TargetMetadata { friendly_name, kind });
    }

    map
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

        // SAFETY: querying shell scale factor enum for valid `HMONITOR`.
        let scale_factor_pct = unsafe { GetScaleFactorForMonitor(hmon) }
            .ok()
            .map(|s| s.0)
            .filter(|&v| v > 0)
            .map(|v| v as u32)
            .unwrap_or_else(|| (dpi_x.saturating_mul(100)) / 96);

        let (friendly_name, kind) = match metadata.get(&device_name) {
            Some(meta) => (meta.friendly_name.clone(), meta.kind),
            None => (device_name.clone(), MonitorKind::External),
        };

        monitors.push(MonitorInfo {
            device_name,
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

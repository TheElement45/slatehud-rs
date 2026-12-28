use std::time::{Duration, Instant};

/// Physical pixel rectangle in virtual-screen coordinates.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct PixelRect {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

impl PixelRect {
    pub const fn new(left: i32, top: i32, right: i32, bottom: i32) -> Self {
        Self {
            left,
            top,
            right,
            bottom,
        }
    }

    pub const fn width(&self) -> i32 {
        self.right.saturating_sub(self.left)
    }

    pub const fn height(&self) -> i32 {
        self.bottom.saturating_sub(self.top)
    }

    pub fn intersection_area(&self, other: &PixelRect) -> i64 {
        let left = i64::from(self.left.max(other.left));
        let top = i64::from(self.top.max(other.top));
        let right = i64::from(self.right.min(other.right));
        let bottom = i64::from(self.bottom.min(other.bottom));
        if right <= left || bottom <= top {
            0
        } else {
            (right - left).saturating_mul(bottom - top)
        }
    }
}

/// Whether a display target is an embedded laptop panel or an external monitor.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MonitorKind {
    Laptop,
    External,
}

impl MonitorKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Laptop => "Laptop",
            Self::External => "External",
        }
    }
}

/// Normalized snapshot of an active display monitor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MonitorInfo {
    pub device_name: String,
    pub device_path: String,
    pub friendly_name: String,
    pub kind: MonitorKind,
    pub is_primary: bool,
    pub bounds: PixelRect,
    pub work_area: PixelRect,
    pub dpi_x: u32,
    pub dpi_y: u32,
    pub scale_factor_pct: u32,
}

/// Details about a screenshot/capture overlay that was intentionally ignored.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CaptureOverlayInfo {
    pub class_name: String,
    pub process_name: String,
    pub title: String,
    pub matched_token: &'static str,
}

/// Why a foreground window was classified as fullscreen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FullscreenReason {
    CoversMonitor,
    MaximizedAutoHideTaskbar,
}

impl FullscreenReason {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::CoversMonitor => "covers_monitor",
            Self::MaximizedAutoHideTaskbar => "maximized_autohide_taskbar",
        }
    }
}

/// Live fullscreen and capture-overlay state emitted by `DisplayProbe`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct FullscreenState {
    pub raw_fullscreen: bool,
    pub stable_fullscreen: bool,
    pub pending_transition: Option<bool>,
    pub reason: Option<FullscreenReason>,
    pub monitor_device: Option<String>,
    /// Per-monitor debounced coverage entries `(device_name, strongest_reason)`.
    /// Populated by `DisplayProbe` via `EnumWindows` so simultaneous maximized
    /// windows on multiple monitors never mask the home monitor.
    pub covered_monitors: Vec<(String, FullscreenReason)>,
    pub foreground_class: String,
    pub foreground_process: String,
    pub foreground_title: String,
    pub ignored_overlay: Option<CaptureOverlayInfo>,
}

impl FullscreenState {
    /// Returns the stabilized fullscreen/maximized reason covering `device_name`, if any.
    /// Falls back to `(monitor_device, reason)` when `covered_monitors` is empty.
    pub fn reason_for_monitor(&self, device_name: &str) -> Option<FullscreenReason> {
        if !self.stable_fullscreen {
            return None;
        }
        if !self.covered_monitors.is_empty() {
            return self
                .covered_monitors
                .iter()
                .find(|(dev, _)| dev.eq_ignore_ascii_case(device_name))
                .map(|(_, reason)| *reason);
        }
        if self
            .monitor_device
            .as_deref()
            .is_some_and(|dev| dev.eq_ignore_ascii_case(device_name))
        {
            return self.reason;
        }
        None
    }
}

/// Combined state snapshot used by `Card B`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct DisplaySnapshot {
    pub monitors: Vec<MonitorInfo>,
    pub fullscreen: FullscreenState,
}

/// Typed events emitted over a channel by `DisplayProbe`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DisplayEvent {
    MonitorsChanged(Vec<MonitorInfo>),
    FullscreenRawChanged(FullscreenState),
    FullscreenStableChanged(FullscreenState),
}

/// Tokens identifying screenshot / screen-clipping overlays that must never
/// trigger fullscreen hide.
pub const IGNORED_CAPTURE_TOKENS: &[&str] = &[
    "SnipperCaptureForm",
    "ScreenClippingHost",
    "SnippingTool",
];

/// Returns the matching capture-overlay token if `class_name`, `process_name`,
/// or `title` identifies a screenshot/capture overlay.
pub fn is_ignored_capture_overlay(
    class_name: &str,
    process_name: &str,
    title: &str,
) -> Option<&'static str> {
    let class_lower = class_name.to_ascii_lowercase();
    let proc_lower = process_name.to_ascii_lowercase();
    let title_lower = title.to_ascii_lowercase();

    for &token in IGNORED_CAPTURE_TOKENS {
        let needle = token.to_ascii_lowercase();
        if class_lower.contains(&needle)
            || proc_lower.contains(&needle)
            || title_lower.contains(&needle)
        {
            return Some(token);
        }
    }
    None
}

/// Returns the monitor with the largest intersection area against `rect`.
pub fn pick_monitor_for_rect<'a>(monitors: &'a [MonitorInfo], rect: &PixelRect) -> Option<&'a MonitorInfo> {
    monitors
        .iter()
        .map(|m| (m.bounds.intersection_area(rect), m))
        .filter(|(area, _)| *area > 0)
        .max_by_key(|(area, _)| *area)
        .map(|(_, m)| m)
}

/// Fraction (`0.0..=1.0`) of `monitor_bounds` covered by `frame`.
pub fn frame_coverage_ratio(frame: &PixelRect, monitor_bounds: &PixelRect) -> f64 {
    let mw = i64::from(monitor_bounds.width());
    let mh = i64::from(monitor_bounds.height());
    if mw <= 0 || mh <= 0 || frame.width() <= 0 || frame.height() <= 0 {
        return 0.0;
    }
    let inter = frame.intersection_area(monitor_bounds);
    inter as f64 / (mw as f64 * mh as f64)
}

/// Minimum visible-bounds area ratio treated as borderless fullscreen coverage.
pub const FULLSCREEN_COVERAGE_THRESHOLD: f64 = 0.95;

/// Multi-window monitor coverage classifier used by `DisplayProbe`'s `EnumWindows` scan.
///
/// - Maximized (`IsZoomed`) windows classify as `FullscreenReason::CoversMonitor` ONLY when
///   their frame covers all 4 edges of `monitor.bounds` (within 2 px tolerance) AND either
///   `monitor.work_area != monitor.bounds` (covering over a visible taskbar) or `is_borderless`
///   (lacking `WS_CAPTION`, distinguishing borderless `WS_MAXIMIZE` games from normal captioned
///   maximized browsers on an auto-hide taskbar). Otherwise they classify as
///   `FullscreenReason::MaximizedAutoHideTaskbar`.
/// - Non-maximized windows covering `>= 95%` of `monitor.bounds` classify as
///   `FullscreenReason::CoversMonitor`.
pub fn window_covers_monitor(
    frame: &PixelRect,
    monitor: &MonitorInfo,
    is_maximized: bool,
    is_borderless: bool,
) -> Option<FullscreenReason> {
    if frame.width() <= 0 || frame.height() <= 0 || frame.intersection_area(&monitor.bounds) <= 0 {
        return None;
    }
    if is_maximized {
        const COVER_TOLERANCE_PX: i32 = 2;
        let covers_all_edges = frame.left <= monitor.bounds.left + COVER_TOLERANCE_PX
            && frame.top <= monitor.bounds.top + COVER_TOLERANCE_PX
            && frame.right >= monitor.bounds.right - COVER_TOLERANCE_PX
            && frame.bottom >= monitor.bounds.bottom - COVER_TOLERANCE_PX;
        if covers_all_edges && (monitor.work_area != monitor.bounds || is_borderless) {
            return Some(FullscreenReason::CoversMonitor);
        }
        return Some(FullscreenReason::MaximizedAutoHideTaskbar);
    }
    if frame_coverage_ratio(frame, &monitor.bounds) >= FULLSCREEN_COVERAGE_THRESHOLD {
        return Some(FullscreenReason::CoversMonitor);
    }
    None
}

/// Symmetric debounce state machine for stabilizing fullscreen transitions.
#[derive(Debug, Clone)]
pub struct FullscreenDebouncer {
    debounce_duration: Duration,
    stable: bool,
    pending_target: Option<(bool, Instant)>,
}

impl FullscreenDebouncer {
    pub const DEFAULT_DEBOUNCE: Duration = Duration::from_secs(2);

    pub fn new(debounce_duration: Duration) -> Self {
        Self {
            debounce_duration,
            stable: false,
            pending_target: None,
        }
    }

    pub fn stable(&self) -> bool {
        self.stable
    }

    pub fn pending_target(&self) -> Option<bool> {
        self.pending_target.map(|(target, _)| target)
    }

    /// Feeds the latest `raw` fullscreen observation at timestamp `now`.
    /// Returns `Some(new_stable)` when the debounced value flips.
    pub fn update(&mut self, raw: bool, now: Instant) -> Option<bool> {
        if raw == self.stable {
            self.pending_target = None;
            return None;
        }

        match self.pending_target {
            Some((target, since)) if target == raw => {
                if now.saturating_duration_since(since) >= self.debounce_duration {
                    self.stable = raw;
                    self.pending_target = None;
                    Some(raw)
                } else {
                    None
                }
            }
            _ => {
                if self.debounce_duration.is_zero() {
                    self.stable = raw;
                    self.pending_target = None;
                    Some(raw)
                } else {
                    self.pending_target = Some((raw, now));
                    None
                }
            }
        }
    }
}

impl Default for FullscreenDebouncer {
    fn default() -> Self {
        Self::new(Self::DEFAULT_DEBOUNCE)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_monitor(bounds: PixelRect, work_area: PixelRect) -> MonitorInfo {
        MonitorInfo {
            device_name: r"\\.\DISPLAY1".to_string(),
            device_path: r"\\?\DISPLAY#TEST001#5&1234&0&UID1#{e6f07b5f-ee97-4a90-b076-33f57bf4eaa7}"
                .to_string(),
            friendly_name: "Built-in Display".to_string(),
            kind: MonitorKind::Laptop,
            is_primary: true,
            bounds,
            work_area,
            dpi_x: 120,
            dpi_y: 120,
            scale_factor_pct: 125,
        }
    }

    #[test]
    fn capture_overlay_filter_matches_expected_tokens() {
        assert_eq!(
            is_ignored_capture_overlay("SnipperCaptureForm", "app.exe", ""),
            Some("SnipperCaptureForm")
        );
        assert_eq!(
            is_ignored_capture_overlay("Windows.UI.Core.CoreWindow", "ScreenClippingHost.exe", ""),
            Some("ScreenClippingHost")
        );
        assert_eq!(
            is_ignored_capture_overlay("XamlExplorerHostIslandWindow", "SnippingTool.exe", "Snipping Tool"),
            Some("SnippingTool")
        );
        assert_eq!(
            is_ignored_capture_overlay("Chrome_WidgetWin_1", "chrome.exe", "YouTube"),
            None
        );
    }

    #[test]
    fn pick_monitor_selects_largest_overlap() {
        let m1 = sample_monitor(
            PixelRect::new(0, 0, 1920, 1080),
            PixelRect::new(0, 0, 1920, 1032),
        );
        let mut m2 = sample_monitor(
            PixelRect::new(1920, 0, 4480, 1440),
            PixelRect::new(1920, 0, 4480, 1392),
        );
        m2.device_name = r"\\.\DISPLAY2".to_string();
        m2.kind = MonitorKind::External;
        m2.is_primary = false;

        let monitors = [m1, m2];
        let mostly_m2 = PixelRect::new(1800, 100, 3200, 1200);
        assert_eq!(
            pick_monitor_for_rect(&monitors, &mostly_m2).map(|m| m.device_name.as_str()),
            Some(r"\\.\DISPLAY2")
        );
    }

    #[test]
    fn window_covers_monitor_handles_maximized_and_95_pct_borderless() {
        let visible_tb = sample_monitor(
            PixelRect::new(0, 0, 1920, 1080),
            PixelRect::new(0, 0, 1920, 1032),
        );
        let autohide_tb = sample_monitor(
            PixelRect::new(0, 0, 1920, 1080),
            PixelRect::new(0, 0, 1920, 1080),
        );

        // 1. Normal maximized window on 1080p with 48 px taskbar (~95.6% area) stays MaximizedAutoHideTaskbar.
        let work_maximized = PixelRect::new(0, 0, 1920, 1032);
        assert!(frame_coverage_ratio(&work_maximized, &visible_tb.bounds) >= 0.95);
        assert_eq!(
            window_covers_monitor(&work_maximized, &visible_tb, true, false),
            Some(FullscreenReason::MaximizedAutoHideTaskbar)
        );

        // 2. Borderless WS_MAXIMIZE covering full 1920x1080 over visible taskbar -> CoversMonitor.
        let full = PixelRect::new(0, 0, 1920, 1080);
        assert_eq!(
            window_covers_monitor(&full, &visible_tb, true, true),
            Some(FullscreenReason::CoversMonitor)
        );
        // Even with 2 px tolerance on edges over visible taskbar -> CoversMonitor.
        let full_tol = PixelRect::new(2, 2, 1918, 1078);
        assert_eq!(
            window_covers_monitor(&full_tol, &visible_tb, true, true),
            Some(FullscreenReason::CoversMonitor)
        );

        // 3. Borderless WS_MAXIMIZE on auto-hide taskbar -> CoversMonitor.
        assert_eq!(
            window_covers_monitor(&full, &autohide_tb, true, true),
            Some(FullscreenReason::CoversMonitor)
        );

        // 4. Normal maximized captioned browser on auto-hide taskbar -> MaximizedAutoHideTaskbar.
        assert_eq!(
            window_covers_monitor(&full, &autohide_tb, true, false),
            Some(FullscreenReason::MaximizedAutoHideTaskbar)
        );
        let autohide_max = PixelRect::new(0, 0, 1920, 1078);
        assert_eq!(
            window_covers_monitor(&autohide_max, &autohide_tb, true, false),
            Some(FullscreenReason::MaximizedAutoHideTaskbar)
        );

        // Non-maximized borderless fullscreen covering 100% triggers CoversMonitor.
        assert_eq!(
            window_covers_monitor(&full, &visible_tb, false, true),
            Some(FullscreenReason::CoversMonitor)
        );

        // Small floating window does not cover monitor.
        let floating = PixelRect::new(100, 100, 1100, 800);
        assert_eq!(window_covers_monitor(&floating, &visible_tb, false, false), None);

        // Non-maximized borderless window covering ~96% of monitor triggers CoversMonitor.
        let borderless_96 = PixelRect::new(10, 10, 1900, 1056);
        assert!(frame_coverage_ratio(&borderless_96, &visible_tb.bounds) >= 0.95);
        assert_eq!(
            window_covers_monitor(&borderless_96, &visible_tb, false, true),
            Some(FullscreenReason::CoversMonitor)
        );

        // Non-maximized window covering 90% does not trigger.
        let large_window_90 = PixelRect::new(0, 0, 1920, 972);
        assert!(frame_coverage_ratio(&large_window_90, &visible_tb.bounds) < 0.95);
        assert_eq!(
            window_covers_monitor(&large_window_90, &visible_tb, false, false),
            None
        );
    }

    #[test]
    fn debouncer_waits_full_two_seconds_and_cancels_transient_spikes() {
        let t0 = Instant::now();
        let mut d = FullscreenDebouncer::new(Duration::from_secs(2));

        assert_eq!(d.update(true, t0), None);
        assert!(!d.stable());
        assert_eq!(d.pending_target(), Some(true));

        assert_eq!(d.update(true, t0 + Duration::from_millis(1999)), None);
        assert!(!d.stable());

        // Transient drop resets timer.
        assert_eq!(d.update(false, t0 + Duration::from_millis(1999)), None);
        assert_eq!(d.pending_target(), None);

        // Must stay true for a fresh 2 s interval.
        let t1 = t0 + Duration::from_secs(3);
        assert_eq!(d.update(true, t1), None);
        assert_eq!(d.update(true, t1 + Duration::from_secs(2)), Some(true));
        assert!(d.stable());
        assert_eq!(d.pending_target(), None);

        // Exit also debounces 2 s.
        let t2 = t1 + Duration::from_secs(5);
        assert_eq!(d.update(false, t2), None);
        assert!(d.stable());
        assert_eq!(d.update(false, t2 + Duration::from_secs(2)), Some(false));
        assert!(!d.stable());
    }

    #[test]
    fn display_geometry_and_fullscreen_guards_handle_extremes_and_disjoint_windows() {
        // Extreme i32 span widens to i64 before subtracting (never overflows i32).
        let huge = PixelRect::new(-100, -50, i32::MAX, 50);
        assert_eq!(huge.intersection_area(&huge), (i64::from(i32::MAX) + 100) * 100);

        // Maximized window on another monitor (zero intersection) does not cover this monitor.
        let monitor = sample_monitor(
            PixelRect::new(0, 0, 1920, 1080),
            PixelRect::new(0, 0, 1920, 1032),
        );
        let disjoint = PixelRect::new(1920, 0, 3840, 1080);
        assert_eq!(window_covers_monitor(&disjoint, &monitor, true, false), None);

        // Unstable FullscreenState returns None even if covered_monitors is non-empty.
        let unstable = FullscreenState {
            stable_fullscreen: false,
            covered_monitors: vec![(
                r"\\.\DISPLAY1".to_string(),
                FullscreenReason::CoversMonitor,
            )],
            ..Default::default()
        };
        assert_eq!(unstable.reason_for_monitor(r"\\.\DISPLAY1"), None);
    }
}

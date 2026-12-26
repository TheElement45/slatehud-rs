//! Pure 3-pass multi-monitor matcher and logical card layout solver ported cleanly
//! from legacy `Layout.lua` with ZERO DWM/acrylic frame-padding offsets.

use std::collections::BTreeMap;

use crate::config::{Config, LayoutPlacement, StatCardStyle, UiScale};
use crate::display::{FullscreenReason, FullscreenState, MonitorInfo, MonitorKind, PixelRect};

// Exact logical card dimensions (no 16/24 BlurTightFrame padding).
pub const STAT_CARD_W: f32 = 222.0;
pub const STAT_CARD_H: f32 = 168.0;
pub const DISK_EXTRA_H: f32 = 22.0;
pub const NET_BASE_EXTRA_H: f32 = 30.0;
pub const NET_PING_EXTRA_H: f32 = 15.0;
pub const HISTORY_STRIP_H: f32 = 40.0;
pub const BATTERY_CARD_H: f32 = 126.0;
pub const WIDE_CARD_W: f32 = 320.0;
pub const MEDIA_CARD_H: f32 = 140.0;
pub const MEDIA_COMPACT_IDLE_H: f32 = 68.0;
pub const VISUALIZER_CARD_H: f32 = 44.0;
pub const CARD_GAP: f32 = 8.0;
pub const ICON_RAIL_W: f32 = 0.0;
pub const NOTES_GAP: f32 = 24.0;
pub const DEFAULT_LAPTOP_SCALE: f32 = 1.03;

// Fixed generous heights for Phase 5 interactive cards (4×2 pinned + 4×2 large-icon grid).
pub const RESERVED_APPS_CARD_H: f32 = 520.0;
pub const RESERVED_GAMES_CARD_H: f32 = 536.0;
pub const RESERVED_NOTES_CARD_H: f32 = 245.0;

// Minimum fallback heights when short work areas clamp the side-column cards.
pub const MIN_APPS_CARD_H: f32 = 280.0;
pub const MIN_GAMES_CARD_H: f32 = 320.0;

pub const MIN_UI_SCALE: f32 = 0.75;
pub const MAX_UI_SCALE: f32 = 2.0;
pub const NEARBY_ORIGIN_TOLERANCE_PX: i32 = 64;

/// All 9 SlateHUD widget cards.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum CardId {
    NowPlaying,
    Visualizer,
    Apps,
    Disks,
    Network,
    System,
    Battery,
    Games,
    Notes,
}

impl CardId {
    pub const ALL: [CardId; 9] = [
        Self::NowPlaying,
        Self::Visualizer,
        Self::Apps,
        Self::Disks,
        Self::Network,
        Self::System,
        Self::Battery,
        Self::Games,
        Self::Notes,
    ];

    /// The 5 telemetry/visual cards implemented in Phase 4.
    pub const PHASE4_ACTIVE: [CardId; 5] = [
        Self::System,
        Self::Disks,
        Self::Network,
        Self::Battery,
        Self::Visualizer,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::NowPlaying => "NowPlaying",
            Self::Visualizer => "Visualizer",
            Self::Apps => "Apps",
            Self::Disks => "Disks",
            Self::Network => "Network",
            Self::System => "System",
            Self::Battery => "Battery",
            Self::Games => "Games",
            Self::Notes => "Notes",
        }
    }
}

/// Rectangle in logical DIP pixels relative to a monitor work area's origin.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LogicalRect {
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
}

impl LogicalRect {
    pub const fn new(x: f32, y: f32, width: f32, height: f32) -> Self {
        Self {
            x,
            y,
            width,
            height,
        }
    }

    pub fn right(&self) -> f32 {
        self.x + self.width
    }

    pub fn bottom(&self) -> f32 {
        self.y + self.height
    }

    pub fn intersects(&self, other: &Self) -> bool {
        self.x < other.right() - 0.5
            && self.right() > other.x + 0.5
            && self.y < other.bottom() - 0.5
            && self.bottom() > other.y + 0.5
    }

    /// Converts a logical rect relative to `work_area` into physical virtual-screen pixels.
    pub fn to_physical_rect(&self, work_area: PixelRect, dpi_scale: f32) -> PixelRect {
        let s = dpi_scale.max(0.5);
        let left = work_area.left + (self.x * s).round() as i32;
        let top = work_area.top + (self.y * s).round() as i32;
        let width = (self.width * s).round().max(1.0) as i32;
        let height = (self.height * s).round().max(1.0) as i32;
        PixelRect::new(left, top, left + width, top + height)
    }
}

/// Work area rectangle used by the 3-pass monitor matcher.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WorkArea {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
    pub is_primary: bool,
}

impl WorkArea {
    pub const fn new(x: i32, y: i32, w: i32, h: i32, is_primary: bool) -> Self {
        Self {
            x,
            y,
            w,
            h,
            is_primary,
        }
    }

    pub const fn from_pixel_rect(rect: PixelRect, is_primary: bool) -> Self {
        Self {
            x: rect.left,
            y: rect.top,
            w: rect.width(),
            h: rect.height(),
            is_primary,
        }
    }

    pub const fn to_pixel_rect(self) -> PixelRect {
        PixelRect::new(self.x, self.y, self.x + self.w, self.y + self.h)
    }
}

/// Effective DPI scale factor (`1.0` = 96 DPI, `1.25` = 120 DPI, `1.5` = 144 DPI).
pub fn monitor_dpi_scale(monitor: &MonitorInfo) -> f32 {
    if monitor.dpi_x > 0 {
        monitor.dpi_x as f32 / 96.0
    } else if monitor.scale_factor_pct > 0 {
        (monitor.scale_factor_pct as f32 / 100.0).max(0.5)
    } else {
        1.0
    }
}

fn side_of_xywh(ax: i32, ay: i32, aw: i32, ah: i32, rx: i32, ry: i32, rw: i32, rh: i32) -> (i32, i32) {
    let horiz = if (ax + aw - rx).abs() <= NEARBY_ORIGIN_TOLERANCE_PX || ax + aw <= rx + 16 {
        -1
    } else if (ax - (rx + rw)).abs() <= NEARBY_ORIGIN_TOLERANCE_PX || ax >= rx + rw - 16 {
        1
    } else {
        0
    };
    let vert = if (ay + ah - ry).abs() <= NEARBY_ORIGIN_TOLERANCE_PX || ay + ah <= ry + 16 {
        -1
    } else if (ay - (ry + rh)).abs() <= NEARBY_ORIGIN_TOLERANCE_PX || ay >= ry + rh - 16 {
        1
    } else {
        0
    };
    (horiz, vert)
}

fn size_error(area_w: f64, area_h: f64, target_w: f64, target_h: f64) -> f64 {
    (area_w - target_w).abs() / target_w.max(1.0)
        + (area_h - target_h).abs() / target_h.max(1.0)
}

/// 3-pass monitor matcher ported from `Layout.lua::matchMonitorAreas`.
///
/// Maps `DisplayProbe` physical `monitors` onto logical/host `areas`, handling
/// mixed-DPI virtual coordinate chains where origins drift past 64 px:
/// 1. Exact origin match.
/// 2. Nearby origin match (`|dx| <= 64 && |dy| <= 64`, smallest Manhattan distance).
/// 3. Primary-anchored relative-side + DPI-scaled dimension match (`err <= 0.25`).
pub fn match_monitor_areas(
    monitors: &[MonitorInfo],
    areas: &[WorkArea],
    is_stale: bool,
) -> Vec<Option<WorkArea>> {
    let mut matched: Vec<Option<WorkArea>> = vec![None; monitors.len()];
    let mut used: Vec<bool> = vec![false; areas.len()];
    if monitors.is_empty() || areas.is_empty() {
        return matched;
    }

    // Pass 1: exact origin match.
    for (i, m) in monitors.iter().enumerate() {
        for (j, r) in areas.iter().enumerate() {
            if !used[j] && r.x == m.work_area.left && r.y == m.work_area.top {
                matched[i] = Some(*r);
                used[j] = true;
                break;
            }
        }
    }

    // Pass 2: nearby origin match (<= 64 px handles small DPI / taskbar drift).
    for (i, m) in monitors.iter().enumerate() {
        if matched[i].is_some() {
            continue;
        }
        let mut best: Option<(usize, i32)> = None;
        for (j, r) in areas.iter().enumerate() {
            if used[j] {
                continue;
            }
            let dx = (r.x - m.work_area.left).abs();
            let dy = (r.y - m.work_area.top).abs();
            if dx <= NEARBY_ORIGIN_TOLERANCE_PX && dy <= NEARBY_ORIGIN_TOLERANCE_PX {
                let dist = dx + dy;
                if best.is_none_or(|(_, bd)| dist < bd) {
                    best = Some((j, dist));
                }
            }
        }
        if let Some((best_j, _)) = best {
            matched[i] = Some(areas[best_j]);
            used[best_j] = true;
        }
    }

    // Anchor primary monitor in fresh snapshots before relative matching.
    let primary_idx = monitors.iter().position(|m| m.is_primary);
    let mut primary_area: Option<WorkArea> = None;
    if let Some(pi) = primary_idx {
        if let Some(existing) = matched[pi] {
            primary_area = Some(existing);
        } else if !is_stale
            && let Some((aj, area)) = areas
                .iter()
                .enumerate()
                .find(|(j, a)| !used[*j] && a.is_primary)
                .or_else(|| {
                    if !used[0] {
                        Some((0, &areas[0]))
                    } else {
                        None
                    }
                })
        {
            matched[pi] = Some(*area);
            used[aj] = true;
            primary_area = Some(*area);
        }
    }

    let primary_mon = primary_idx.map(|pi| &monitors[pi]);
    let rm_ratio = match (primary_mon, primary_area) {
        (Some(pm), Some(pa)) if pm.work_area.width() > 0 => {
            f64::from(pa.w) / f64::from(pm.work_area.width())
        }
        _ => 1.0,
    };
    let primary_dpi = primary_mon
        .map(|pm| f64::from(pm.dpi_x.max(1)))
        .unwrap_or(96.0);

    // Pass 3: relative-side + DPI-scaled dimension match for remaining monitors.
    loop {
        let mut best: Option<(usize, usize, f64)> = None;
        for (i, m) in monitors.iter().enumerate() {
            if matched[i].is_some() {
                continue;
            }
            let m_dpi = f64::from(m.dpi_x.max(1));
            let mw = f64::from(m.work_area.width());
            let mh = f64::from(m.work_area.height());
            let exp_w = mw * rm_ratio * (primary_dpi / m_dpi);
            let exp_h = mh * rm_ratio * (primary_dpi / m_dpi);

            for (j, r) in areas.iter().enumerate() {
                if used[j] {
                    continue;
                }
                let side_ok = if let (Some(pm), Some(pa)) = (primary_mon, primary_area) {
                    if primary_idx == Some(i) {
                        true
                    } else {
                        let (mh_side, mv_side) = side_of_xywh(
                            m.work_area.left,
                            m.work_area.top,
                            m.work_area.width(),
                            m.work_area.height(),
                            pm.work_area.left,
                            pm.work_area.top,
                            pm.work_area.width(),
                            pm.work_area.height(),
                        );
                        let (rh_side, rv_side) =
                            side_of_xywh(r.x, r.y, r.w, r.h, pa.x, pa.y, pa.w, pa.h);
                        mh_side == rh_side && mv_side == rv_side
                    }
                } else {
                    true
                };
                if !side_ok {
                    continue;
                }

                let err = size_error(f64::from(r.w), f64::from(r.h), mw, mh)
                    .min(size_error(f64::from(r.w), f64::from(r.h), exp_w, exp_h));
                if err > 0.25 {
                    continue;
                }

                let pos_err = if let (Some(pm), Some(pa)) = (primary_mon, primary_area) {
                    if primary_idx == Some(i) {
                        0.0
                    } else {
                        (f64::from(r.x - pa.x) / f64::from(pa.w.max(1))
                            - f64::from(m.work_area.left - pm.work_area.left)
                                / f64::from(pm.work_area.width().max(1)))
                        .abs()
                            + (f64::from(r.y - pa.y) / f64::from(pa.h.max(1))
                                - f64::from(m.work_area.top - pm.work_area.top)
                                    / f64::from(pm.work_area.height().max(1)))
                            .abs()
                    }
                } else {
                    0.0
                };
                let score = err * 1000.0 + pos_err;
                if best.is_none_or(|(_, _, bs)| score < bs) {
                    best = Some((i, j, score));
                }
            }
        }
        let Some((bi, bj, _)) = best else {
            break;
        };
        matched[bi] = Some(areas[bj]);
        used[bj] = true;
    }

    matched
}

/// Identifies `(external, laptop, primary)` monitors with optional explicit device IDs.
pub fn classify_monitor_roles<'a>(
    monitors: &'a [MonitorInfo],
    external_id: &str,
    laptop_id: &str,
) -> (Option<&'a MonitorInfo>, Option<&'a MonitorInfo>, Option<&'a MonitorInfo>) {
    let ext_needle = external_id.trim().to_ascii_uppercase();
    let lap_needle = laptop_id.trim().to_ascii_uppercase();
    let mut external: Option<&MonitorInfo> = None;
    let mut laptop: Option<&MonitorInfo> = None;

    if !ext_needle.is_empty() {
        external = monitors
            .iter()
            .find(|m| m.device_name.to_ascii_uppercase() == ext_needle);
    }
    if !lap_needle.is_empty() {
        laptop = monitors
            .iter()
            .find(|m| m.device_name.to_ascii_uppercase() == lap_needle);
    }

    for m in monitors {
        if external.is_none()
            && m.kind == MonitorKind::External
            && !laptop.is_some_and(|l| l.device_name == m.device_name)
        {
            external = Some(m);
        }
        if laptop.is_none()
            && m.kind == MonitorKind::Laptop
            && !external.is_some_and(|e| e.device_name == m.device_name)
        {
            laptop = Some(m);
        }
    }

    let primary = monitors
        .iter()
        .find(|m| m.is_primary)
        .or_else(|| monitors.first());
    (external, laptop, primary)
}

/// Returns whether a stabilized fullscreen event occupies the external display
/// and should relocate cards (respecting `move_on_maximized`).
pub fn should_relocate_for_fullscreen(
    fs: &FullscreenState,
    external: Option<&MonitorInfo>,
    move_on_maximized: bool,
) -> bool {
    if !fs.stable_fullscreen {
        return false;
    }
    let Some(ext) = external else {
        return false;
    };
    let reason = if !fs.covered_monitors.is_empty() {
        match fs.reason_for_monitor(&ext.device_name) {
            Some(r) => Some(r),
            None => return false,
        }
    } else {
        match fs.monitor_device.as_deref() {
            Some(dev) if ext.device_name.eq_ignore_ascii_case(dev) => fs.reason,
            Some(_) => return false,
            None => fs.reason,
        }
    };
    match reason {
        Some(FullscreenReason::CoversMonitor) | None => true,
        Some(FullscreenReason::MaximizedAutoHideTaskbar) => move_on_maximized,
    }
}

/// Chooses the target monitor according to `Auto` / `External` / `Laptop` placement.
pub fn select_target_monitor<'a>(
    monitors: &'a [MonitorInfo],
    placement: LayoutPlacement,
    external_fullscreen: bool,
    external_id: &str,
    laptop_id: &str,
) -> Option<&'a MonitorInfo> {
    let (external, laptop, primary) = classify_monitor_roles(monitors, external_id, laptop_id);
    let chosen = match placement {
        LayoutPlacement::Laptop => laptop.or(external),
        LayoutPlacement::External => external.or(laptop),
        LayoutPlacement::Auto => {
            if external_fullscreen {
                laptop.or(external)
            } else {
                external.or(laptop)
            }
        }
    };
    chosen.or(primary)
}

/// Logical single-row suite width without legacy blur frame padding (`1354.0` px at defaults).
pub const fn suite_row_width() -> f32 {
    WIDE_CARD_W * 2.0 + STAT_CARD_W * 3.0 + CARD_GAP * 6.0 + ICON_RAIL_W
}

/// Computes the fitted UI scale matching `Layout.lua::FitScale`.
/// Clamps to `laptop_scale` only on narrow logical widths (`< 1700 px`), so
/// `1920x1080` panels keep the full `Readable` (`1.125`) scale even on laptops.
pub fn fit_scale(
    work_width_logical: f32,
    preferred: f32,
    force_wrap: bool,
    laptop_scale: f32,
    _is_laptop: bool,
) -> f32 {
    let mut scale = preferred.clamp(MIN_UI_SCALE, MAX_UI_SCALE);
    if force_wrap {
        return scale;
    }
    if work_width_logical < 1700.0 {
        scale = scale.min(laptop_scale.max(MIN_UI_SCALE));
    }
    let fitted = ((work_width_logical - 2.0) / suite_row_width() * 1000.0).floor() / 1000.0;
    scale.min(fitted.max(MIN_UI_SCALE))
}

/// Compact `u32` visibility bitmask shared via `AtomicU32` between `AppState`
/// and background workers (`run_telemetry_worker`, `media_worker`) so hidden cards
/// skip unnecessary Win32/SMTC polling completely.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct CardVisibilityMask(u32);

impl CardVisibilityMask {
    pub const NOW_PLAYING: u32 = 1 << 0;
    pub const VISUALIZER: u32 = 1 << 1;
    pub const APPS: u32 = 1 << 2;
    pub const DISKS: u32 = 1 << 3;
    pub const NETWORK: u32 = 1 << 4;
    pub const SYSTEM: u32 = 1 << 5;
    pub const BATTERY: u32 = 1 << 6;
    pub const GAMES: u32 = 1 << 7;
    pub const NOTES: u32 = 1 << 8;
    pub const MEDIA_COVER_ACCENT: u32 = 1 << 9;

    pub const TELEMETRY_BITS: u32 = Self::SYSTEM | Self::DISKS | Self::NETWORK | Self::BATTERY;
    pub const ALL_ACTIVE: u32 = Self::NOW_PLAYING
        | Self::VISUALIZER
        | Self::APPS
        | Self::DISKS
        | Self::NETWORK
        | Self::SYSTEM
        | Self::BATTERY
        | Self::GAMES
        | Self::NOTES
        | Self::MEDIA_COVER_ACCENT;

    pub const fn from_bits(bits: u32) -> Self {
        Self(bits)
    }

    pub const fn bits(self) -> u32 {
        self.0
    }

    pub fn from_config(cfg: &Config) -> Self {
        let mut bits = 0u32;
        if cfg.show_now_playing {
            bits |= Self::NOW_PLAYING;
        }
        if cfg.show_visualizer {
            bits |= Self::VISUALIZER;
        }
        if cfg.show_apps {
            bits |= Self::APPS;
        }
        if cfg.show_disks {
            bits |= Self::DISKS;
        }
        if cfg.show_network {
            bits |= Self::NETWORK;
        }
        if cfg.show_system {
            bits |= Self::SYSTEM;
        }
        if cfg.show_battery {
            bits |= Self::BATTERY;
        }
        if cfg.show_games {
            bits |= Self::GAMES;
        }
        if cfg.show_notes {
            bits |= Self::NOTES;
        }
        if cfg.media_cover_accent {
            bits |= Self::MEDIA_COVER_ACCENT;
        }
        Self(bits)
    }

    pub const fn has_card(self, id: CardId) -> bool {
        let bit = match id {
            CardId::NowPlaying => Self::NOW_PLAYING,
            CardId::Visualizer => Self::VISUALIZER,
            CardId::Apps => Self::APPS,
            CardId::Disks => Self::DISKS,
            CardId::Network => Self::NETWORK,
            CardId::System => Self::SYSTEM,
            CardId::Battery => Self::BATTERY,
            CardId::Games => Self::GAMES,
            CardId::Notes => Self::NOTES,
        };
        (self.0 & bit) != 0
    }

    pub const fn show_system(self) -> bool {
        (self.0 & Self::SYSTEM) != 0
    }

    pub const fn show_disks(self) -> bool {
        (self.0 & Self::DISKS) != 0
    }

    pub const fn show_network(self) -> bool {
        (self.0 & Self::NETWORK) != 0
    }

    pub const fn show_battery(self) -> bool {
        (self.0 & Self::BATTERY) != 0
    }

    pub const fn show_now_playing(self) -> bool {
        (self.0 & Self::NOW_PLAYING) != 0
    }

    pub const fn show_visualizer(self) -> bool {
        (self.0 & Self::VISUALIZER) != 0
    }

    pub const fn media_cover_accent(self) -> bool {
        (self.0 & Self::MEDIA_COVER_ACCENT) != 0
    }

    /// Returns `true` when `media_worker` must stay active (either `NowPlaying` is shown
    /// or `media_cover_accent` is enabled).
    pub const fn media_worker_active(self) -> bool {
        self.show_now_playing() || self.media_cover_accent()
    }

    /// Returns `true` when `BatteryMonitor::poll` is needed by `Battery` card or battery policies.
    pub const fn battery_poll_needed(
        self,
        slow_poll_on_battery: bool,
        sys_gpu_battery_saver: bool,
        visualizer_battery_saver: bool,
    ) -> bool {
        self.show_battery()
            || slow_poll_on_battery
            || sys_gpu_battery_saver
            || (self.show_visualizer() && visualizer_battery_saver)
    }
}

/// Per-card visibility flags driving layout reflow in `plan_layout`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CardVisibility {
    pub now_playing: bool,
    pub visualizer: bool,
    pub apps: bool,
    pub disks: bool,
    pub network: bool,
    pub system: bool,
    pub battery: bool,
    pub games: bool,
    pub notes: bool,
}

impl Default for CardVisibility {
    fn default() -> Self {
        Self {
            now_playing: true,
            visualizer: true,
            apps: true,
            disks: true,
            network: true,
            system: true,
            battery: true,
            games: true,
            notes: true,
        }
    }
}

impl CardVisibility {
    pub fn from_config(cfg: &Config, has_battery: bool, vis_effective_visible: bool) -> Self {
        Self {
            now_playing: cfg.show_now_playing,
            visualizer: vis_effective_visible,
            apps: cfg.show_apps,
            disks: cfg.show_disks,
            network: cfg.show_network,
            system: cfg.show_system,
            battery: cfg.show_battery && has_battery,
            games: cfg.show_games,
            notes: cfg.show_notes,
        }
    }

    pub const fn get(self, id: CardId) -> bool {
        match id {
            CardId::NowPlaying => self.now_playing,
            CardId::Visualizer => self.visualizer,
            CardId::Apps => self.apps,
            CardId::Disks => self.disks,
            CardId::Network => self.network,
            CardId::System => self.system,
            CardId::Battery => self.battery,
            CardId::Games => self.games,
            CardId::Notes => self.notes,
        }
    }

    pub fn set(&mut self, id: CardId, visible: bool) {
        match id {
            CardId::NowPlaying => self.now_playing = visible,
            CardId::Visualizer => self.visualizer = visible,
            CardId::Apps => self.apps = visible,
            CardId::Disks => self.disks = visible,
            CardId::Network => self.network = visible,
            CardId::System => self.system = visible,
            CardId::Battery => self.battery = visible,
            CardId::Games => self.games = visible,
            CardId::Notes => self.notes = visible,
        }
    }
}

/// Inputs to `plan_layout`.
#[derive(Debug, Clone)]
pub struct LayoutInput {
    pub work_width_logical: f32,
    pub work_height_logical: f32,
    pub preferred_scale: UiScale,
    pub laptop_scale: f32,
    pub is_laptop: bool,
    pub force_wrap: bool,
    pub net_history: bool,
    pub sys_history: bool,
    pub net_ping_enabled: bool,
    pub disk_count: usize,
    pub stat_card_style: StatCardStyle,
    pub media_height_override: Option<f32>,
    pub card_visibility: CardVisibility,
}

impl Default for LayoutInput {
    fn default() -> Self {
        Self {
            work_width_logical: 1920.0,
            work_height_logical: 1032.0,
            preferred_scale: UiScale::Readable,
            laptop_scale: DEFAULT_LAPTOP_SCALE,
            is_laptop: false,
            force_wrap: false,
            net_history: false,
            sys_history: false,
            net_ping_enabled: false,
            disk_count: 3,
            stat_card_style: StatCardStyle::Modern,
            media_height_override: None,
            card_visibility: CardVisibility::default(),
        }
    }
}

/// Solved logical layout for all 9 widget cards.
#[derive(Debug, Clone, PartialEq)]
pub struct LayoutPlan {
    pub scale: f32,
    pub wrap: bool,
    pub rects: BTreeMap<CardId, LogicalRect>,
}

impl LayoutPlan {
    pub fn rect(&self, id: CardId) -> LogicalRect {
        self.rects[&id]
    }

    pub fn physical_rect(&self, id: CardId, work_area: PixelRect, dpi_scale: f32) -> PixelRect {
        self.rect(id).to_physical_rect(work_area, dpi_scale)
    }
}

/// Returns unscaled logical card height for Disks, Network, System, etc.
pub fn card_base_height(id: CardId, input: &LayoutInput) -> f32 {
    match id {
        CardId::NowPlaying => input
            .media_height_override
            .map(|h| h.clamp(48.0, 300.0))
            .unwrap_or(MEDIA_CARD_H),
        CardId::Visualizer => VISUALIZER_CARD_H,
        CardId::Apps => RESERVED_APPS_CARD_H,
        CardId::Disks => {
            let extra_rows = input.disk_count.clamp(1, 8).saturating_sub(3) as f32;
            STAT_CARD_H + DISK_EXTRA_H + extra_rows * 22.0
        }
        CardId::Network => {
            STAT_CARD_H
                + NET_BASE_EXTRA_H
                + if input.net_ping_enabled {
                    NET_PING_EXTRA_H
                } else {
                    0.0
                }
                + if input.net_history {
                    HISTORY_STRIP_H
                } else {
                    0.0
                }
        }
        CardId::System => {
            STAT_CARD_H
                + if input.sys_history {
                    HISTORY_STRIP_H
                } else {
                    0.0
                }
        }
        CardId::Battery => BATTERY_CARD_H,
        CardId::Games => RESERVED_GAMES_CARD_H,
        CardId::Notes => RESERVED_NOTES_CARD_H,
    }
}

/// Computes exact logical rects for all 9 cards with zero frame-offset hacks.
/// Hidden cards (per `input.card_visibility`) are reflowed cleanly out of the layout so
/// adjacent cards close gaps without leaving holes.
pub fn plan_layout(input: &LayoutInput) -> LayoutPlan {
    let scale = fit_scale(
        input.work_width_logical,
        input.preferred_scale.factor(),
        input.force_wrap,
        input.laptop_scale,
        input.is_laptop,
    );
    let vis = input.card_visibility;
    let margin = CARD_GAP * scale;
    let gap = CARD_GAP * scale;
    let right = input.work_width_logical - margin;
    let games_w = WIDE_CARD_W * scale;
    let stat_w = STAT_CARD_W * scale;
    let wide_w = WIDE_CARD_W * scale;

    let show_np = vis.now_playing;
    let show_vis = vis.visualizer;
    let show_apps = vis.apps;
    let show_disks = vis.disks;
    let show_net = vis.network;
    let show_sys = vis.system;
    let show_batt = vis.battery;
    let show_games = vis.games;
    let show_notes = vis.notes;

    let media_h = card_base_height(CardId::NowPlaying, input);
    let vis_h = VISUALIZER_CARD_H;
    let media_cluster_h = if show_np && show_vis {
        media_h + CARD_GAP + vis_h
    } else if show_np {
        media_h
    } else if show_vis {
        vis_h
    } else {
        0.0
    };
    let disks_h = card_base_height(CardId::Disks, input);
    let net_h = card_base_height(CardId::Network, input);
    let sys_h = card_base_height(CardId::System, input);
    let batt_h = BATTERY_CARD_H;
    let sys_cluster_h = if show_sys && show_batt {
        sys_h + CARD_GAP + batt_h
    } else if show_sys {
        sys_h
    } else if show_batt {
        batt_h
    } else {
        0.0
    };
    let notes_h = card_base_height(CardId::Notes, input);
    let work_bottom = input.work_height_logical;
    let apps_min_h = MIN_APPS_CARD_H * scale;
    let games_min_h = MIN_GAMES_CARD_H * scale;
    let notes_h_scaled = notes_h * scale;

    let left_col_present = show_np || show_vis || show_apps;
    let right_col_w = if show_games {
        games_w
    } else if show_notes {
        stat_w
    } else {
        0.0
    };
    let shelf_right = if right_col_w > 0.0 {
        right - right_col_w - gap
    } else {
        right
    };

    #[derive(Clone, Copy)]
    enum RowCluster {
        Left,
        Disks,
        Network,
        System,
    }

    let mut row_cards: Vec<(RowCluster, f32, f32)> = Vec::with_capacity(4);
    if show_np || show_vis {
        row_cards.push((RowCluster::Left, WIDE_CARD_W, media_cluster_h));
    }
    if show_disks {
        row_cards.push((RowCluster::Disks, STAT_CARD_W, disks_h));
    }
    if show_net {
        row_cards.push((RowCluster::Network, STAT_CARD_W, net_h));
    }
    if show_sys || show_batt {
        row_cards.push((RowCluster::System, STAT_CARD_W, sys_cluster_h));
    }

    let mut total = if right_col_w > 0.0 {
        right_col_w + if !row_cards.is_empty() { gap } else { 0.0 }
    } else {
        0.0
    };
    for (idx, (_, cw, _)) in row_cards.iter().enumerate() {
        total += cw * scale + if idx > 0 { gap } else { 0.0 };
    }
    if left_col_present && !(show_np || show_vis) {
        total += wide_w + if right_col_w > 0.0 || !row_cards.is_empty() { gap } else { 0.0 };
    }
    let wrap = input.force_wrap || total + 2.0 * margin > input.work_width_logical;

    let mut pos: BTreeMap<CardId, (f32, f32)> = BTreeMap::new();
    let games_x = right - games_w;
    let games_y = margin;
    pos.insert(CardId::Games, (games_x, games_y));

    let notes_x = right - stat_w;
    let (games_h_scaled, notes_y) = if show_games && show_notes {
        let games_target_h = RESERVED_GAMES_CARD_H * scale;
        let max_games_h_above_notes = (work_bottom - margin) - notes_h_scaled - gap - games_y;
        let gh = games_target_h.min(max_games_h_above_notes.max(games_min_h));
        (gh, games_y + gh + gap)
    } else if show_games {
        let games_target_h = RESERVED_GAMES_CARD_H * scale;
        let max_games_h = (work_bottom - margin) - games_y;
        let gh = games_target_h.min(max_games_h.max(games_min_h));
        (gh, games_y + gh + gap)
    } else {
        // Games hidden -> Notes docks cleanly at top-right.
        (RESERVED_GAMES_CARD_H * scale, margin)
    };
    pos.insert(CardId::Notes, (notes_x, notes_y));

    let mut left_anchor = (margin, margin);
    let mut sys_anchor = (margin, margin);

    let mut x = if wrap { margin } else { right - total };
    let mut y = margin;
    let mut row_height = 0.0f32;
    for (cluster, cw, ch) in &row_cards {
        let scaled_w = cw * scale;
        if x + scaled_w > shelf_right + 0.5 && x > margin + 1.0 {
            x = margin;
            y += row_height + gap;
            row_height = 0.0;
        }
        match cluster {
            RowCluster::Left => left_anchor = (x, y),
            RowCluster::Disks => {
                pos.insert(CardId::Disks, (x, y));
            }
            RowCluster::Network => {
                pos.insert(CardId::Network, (x, y));
            }
            RowCluster::System => sys_anchor = (x, y),
        }
        row_height = row_height.max(ch * scale);
        x += scaled_w + gap;
    }

    if !wrap {
        let spare = (input.work_width_logical - total - 2.0 * margin).max(0.0);
        let media_x = margin + (ICON_RAIL_W * scale).min(spare);
        left_anchor = (media_x, margin);

        // Re-center visible stat cards within the corridor between left and right columns.
        let mut stat_cols: Vec<RowCluster> = Vec::with_capacity(3);
        if show_disks {
            stat_cols.push(RowCluster::Disks);
        }
        if show_net {
            stat_cols.push(RowCluster::Network);
        }
        if show_sys || show_batt {
            stat_cols.push(RowCluster::System);
        }

        if !stat_cols.is_empty() {
            let k = stat_cols.len() as f32;
            let cluster_w = (k * STAT_CARD_W + (k - 1.0) * CARD_GAP) * scale;
            let corridor_left = if left_col_present {
                media_x + wide_w
            } else {
                margin
            };
            let corridor_right = if show_games {
                games_x
            } else if show_notes {
                notes_x
            } else {
                right
            };
            let min_offset = if left_col_present { gap } else { 0.0 };
            let cluster_x =
                corridor_left + ((corridor_right - corridor_left - cluster_w) * 0.5).max(min_offset);
            for (i, col) in stat_cols.into_iter().enumerate() {
                let cx = cluster_x + i as f32 * (STAT_CARD_W + CARD_GAP) * scale;
                match col {
                    RowCluster::Disks => {
                        pos.insert(CardId::Disks, (cx, margin));
                    }
                    RowCluster::Network => {
                        pos.insert(CardId::Network, (cx, margin));
                    }
                    RowCluster::System => sys_anchor = (cx, margin),
                    RowCluster::Left => {}
                }
            }
        }
    }

    // Stack left column (NowPlaying -> Visualizer -> Apps) closing any hidden gap.
    let (media_x, media_y) = left_anchor;
    let mut left_cur_y = media_y;
    pos.insert(CardId::NowPlaying, (media_x, left_cur_y));
    if show_np {
        left_cur_y += (media_h + CARD_GAP) * scale;
    }
    pos.insert(CardId::Visualizer, (media_x, left_cur_y));
    if show_vis {
        left_cur_y += (vis_h + CARD_GAP) * scale;
    }
    let mut apps_y = left_cur_y;
    if wrap && !row_cards.is_empty() {
        apps_y = apps_y.max(y + row_height + gap);
    }
    let apps_target_h = RESERVED_APPS_CARD_H * scale;
    let apps_h_scaled = apps_target_h.min(((work_bottom - margin) - apps_y).max(apps_min_h));
    pos.insert(CardId::Apps, (media_x, apps_y));

    // Stack System -> Battery (if System hidden, Battery docks at top of System's slot).
    let (sys_x, sys_y) = sys_anchor;
    pos.insert(CardId::System, (sys_x, sys_y));
    let batt_y = if show_sys {
        sys_y + (sys_h + CARD_GAP) * scale
    } else {
        sys_y
    };
    pos.insert(CardId::Battery, (sys_x, batt_y));

    // Ensure every CardId has an entry even when hidden.
    pos.entry(CardId::Disks).or_insert((margin, margin));
    pos.entry(CardId::Network).or_insert((margin, margin));

    let mut rects = BTreeMap::new();
    for id in CardId::ALL {
        let (px, py) = pos[&id];
        let w = match id {
            CardId::NowPlaying | CardId::Visualizer | CardId::Apps | CardId::Games => wide_w,
            CardId::Disks | CardId::Network | CardId::System | CardId::Battery | CardId::Notes => {
                stat_w
            }
        };
        let h = match id {
            CardId::Apps => apps_h_scaled,
            CardId::Games => games_h_scaled,
            CardId::Notes => notes_h_scaled,
            other => card_base_height(other, input) * scale,
        };
        rects.insert(id, LogicalRect::new(px, py, w, h));
    }

    LayoutPlan { scale, wrap, rects }
}

/// Returns `true` when `FullscreenReason::CoversMonitor` is actively covering `target_device`
/// (i.e., cards on that monitor are buried behind a fullscreen app or game).
pub fn is_target_monitor_fullscreen_covered(
    fullscreen: &FullscreenState,
    target_device: &str,
) -> bool {
    if !fullscreen.stable_fullscreen {
        return false;
    }
    if !fullscreen.covered_monitors.is_empty() {
        matches!(
            fullscreen.reason_for_monitor(target_device),
            Some(FullscreenReason::CoversMonitor)
        )
    } else {
        fullscreen
            .monitor_device
            .as_deref()
            .is_some_and(|dev| dev.eq_ignore_ascii_case(target_device))
            && matches!(fullscreen.reason, Some(FullscreenReason::CoversMonitor) | None)
    }
}

/// High-level helper selecting the active monitor and computing its layout plan.
pub fn resolve_monitor_layout<'a>(
    monitors: &'a [MonitorInfo],
    placement: LayoutPlacement,
    fullscreen: &FullscreenState,
    move_on_maximized: bool,
    external_id: &str,
    laptop_id: &str,
    mut input: LayoutInput,
) -> Option<(&'a MonitorInfo, LayoutPlan, bool)> {
    let (external, _laptop, _primary) = classify_monitor_roles(monitors, external_id, laptop_id);
    let relocate = should_relocate_for_fullscreen(fullscreen, external, move_on_maximized);
    let target = select_target_monitor(monitors, placement, relocate, external_id, laptop_id)?;
    let dpi_scale = monitor_dpi_scale(target);
    input.work_width_logical = target.work_area.width() as f32 / dpi_scale;
    input.work_height_logical = target.work_area.height() as f32 / dpi_scale;
    input.is_laptop = target.kind == MonitorKind::Laptop;
    let plan = plan_layout(&input);
    let visualizer_hidden = if !fullscreen.stable_fullscreen {
        false
    } else if !fullscreen.covered_monitors.is_empty() {
        match fullscreen.reason_for_monitor(&target.device_name) {
            Some(FullscreenReason::CoversMonitor) => true,
            Some(FullscreenReason::MaximizedAutoHideTaskbar) => move_on_maximized,
            None => false,
        }
    } else {
        fullscreen
            .monitor_device
            .as_deref()
            .is_some_and(|dev| dev.eq_ignore_ascii_case(&target.device_name))
            && match fullscreen.reason {
                Some(FullscreenReason::CoversMonitor) | None => true,
                Some(FullscreenReason::MaximizedAutoHideTaskbar) => move_on_maximized,
            }
    };
    Some((target, plan, visualizer_hidden))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk_monitor(
        name: &str,
        kind: MonitorKind,
        primary: bool,
        work: PixelRect,
        dpi: u32,
    ) -> MonitorInfo {
        MonitorInfo {
            device_name: name.to_string(),
            friendly_name: name.to_string(),
            kind,
            is_primary: primary,
            bounds: work,
            work_area: work,
            dpi_x: dpi,
            dpi_y: dpi,
            scale_factor_pct: dpi * 100 / 96,
        }
    }

    #[test]
    fn three_pass_monitor_matching_handles_exact_drift_and_mixed_dpi() {
        let external = mk_monitor(
            r"\\.\DISPLAY2",
            MonitorKind::External,
            true,
            PixelRect::new(0, 0, 2560, 1400),
            96,
        );
        let laptop_drifted = mk_monitor(
            r"\\.\DISPLAY1",
            MonitorKind::Laptop,
            false,
            PixelRect::new(2560, 300, 4480, 1340),
            120,
        );
        let left_mixed_dpi = mk_monitor(
            r"\\.\DISPLAY3",
            MonitorKind::External,
            false,
            PixelRect::new(-2880, 0, 0, 1620),
            144,
        );
        let monitors = vec![external.clone(), laptop_drifted.clone(), left_mixed_dpi.clone()];

        // Host areas:
        // - Exact match for primary external (0, 0, 2560, 1400)
        // - Nearby drift (+20, -16) for laptop
        // - Left-of-primary DPI-scaled area (-1920, 0, 1920, 1080) -> exceeds 64px origin tolerance!
        let areas = vec![
            WorkArea::new(0, 0, 2560, 1400, true),
            WorkArea::new(2580, 284, 1920, 1040, false),
            WorkArea::new(-1920, 0, 1920, 1080, false),
        ];

        let matched = match_monitor_areas(&monitors, &areas, false);
        assert_eq!(matched[0], Some(areas[0])); // pass 1: exact
        assert_eq!(matched[1], Some(areas[1])); // pass 2: nearby <= 64px
        assert_eq!(matched[2], Some(areas[2])); // pass 3: relative side + DPI scale
    }

    #[test]
    fn placement_modes_auto_external_laptop_and_fullscreen_relocation() {
        let laptop = mk_monitor(
            r"\\.\DISPLAY1",
            MonitorKind::Laptop,
            true,
            PixelRect::new(0, 0, 1920, 1032),
            120,
        );
        let external = mk_monitor(
            r"\\.\DISPLAY2",
            MonitorKind::External,
            false,
            PixelRect::new(1920, 0, 4480, 1392),
            96,
        );
        let mons = vec![laptop, external];

        assert_eq!(
            select_target_monitor(&mons, LayoutPlacement::Auto, false, "", "")
                .map(|m| m.device_name.as_str()),
            Some(r"\\.\DISPLAY2")
        );
        assert_eq!(
            select_target_monitor(&mons, LayoutPlacement::Auto, true, "", "")
                .map(|m| m.device_name.as_str()),
            Some(r"\\.\DISPLAY1")
        );
        assert_eq!(
            select_target_monitor(&mons, LayoutPlacement::External, true, "", "")
                .map(|m| m.device_name.as_str()),
            Some(r"\\.\DISPLAY2")
        );
        assert_eq!(
            select_target_monitor(&mons, LayoutPlacement::Laptop, false, "", "")
                .map(|m| m.device_name.as_str()),
            Some(r"\\.\DISPLAY1")
        );

        let fs_max = FullscreenState {
            stable_fullscreen: true,
            reason: Some(FullscreenReason::MaximizedAutoHideTaskbar),
            monitor_device: Some(r"\\.\DISPLAY2".to_string()),
            ..Default::default()
        };
        assert!(!should_relocate_for_fullscreen(&fs_max, Some(&mons[1]), false));
        assert!(should_relocate_for_fullscreen(&fs_max, Some(&mons[1]), true));

        let fs_full = FullscreenState {
            stable_fullscreen: true,
            reason: Some(FullscreenReason::CoversMonitor),
            monitor_device: Some(r"\\.\DISPLAY2".to_string()),
            ..Default::default()
        };
        assert!(should_relocate_for_fullscreen(&fs_full, Some(&mons[1]), false));

        // Simultaneous maximized windows on BOTH monitors must still relocate off external
        // even when scalar `monitor_device` points to the laptop monitor.
        let fs_both = FullscreenState {
            stable_fullscreen: true,
            reason: Some(FullscreenReason::MaximizedAutoHideTaskbar),
            monitor_device: Some(r"\\.\DISPLAY1".to_string()),
            covered_monitors: vec![
                (r"\\.\DISPLAY1".to_string(), FullscreenReason::MaximizedAutoHideTaskbar),
                (r"\\.\DISPLAY2".to_string(), FullscreenReason::MaximizedAutoHideTaskbar),
            ],
            ..Default::default()
        };
        assert!(!should_relocate_for_fullscreen(&fs_both, Some(&mons[1]), false));
        assert!(should_relocate_for_fullscreen(&fs_both, Some(&mons[1]), true));

        // On Auto with fullscreen covering external, cards move to laptop and Visualizer stays visible there.
        let (target, _plan, vis_hidden) = resolve_monitor_layout(
            &mons,
            LayoutPlacement::Auto,
            &fs_full,
            false,
            "",
            "",
            LayoutInput::default(),
        )
        .unwrap();
        assert_eq!(target.device_name, r"\\.\DISPLAY1");
        assert!(!vis_hidden);

        // On External mode with fullscreen covering external, Visualizer hides on that monitor.
        let (target_ext, _plan_ext, vis_hidden_ext) = resolve_monitor_layout(
            &mons,
            LayoutPlacement::External,
            &fs_full,
            false,
            "",
            "",
            LayoutInput::default(),
        )
        .unwrap();
        assert_eq!(target_ext.device_name, r"\\.\DISPLAY2");
        assert!(vis_hidden_ext);
    }

    #[test]
    fn compact_vs_readable_and_single_row_vs_wrap_geometry() {
        let compact = plan_layout(&LayoutInput {
            work_width_logical: 1920.0,
            preferred_scale: UiScale::Compact,
            ..Default::default()
        });
        let readable = plan_layout(&LayoutInput {
            work_width_logical: 1920.0,
            preferred_scale: UiScale::Readable,
            ..Default::default()
        });

        assert!(!compact.wrap);
        assert!((compact.scale - 1.0).abs() < 1e-4);
        assert!(!readable.wrap);
        assert!((readable.scale - 1.125).abs() < 1e-4);

        // Verify tight no-padding dimensions (zero BlurTightFrame 16/24 offset).
        assert!((compact.rect(CardId::System).width - STAT_CARD_W).abs() < 1e-3);
        assert!((compact.rect(CardId::System).height - STAT_CARD_H).abs() < 1e-3);
        assert!((compact.rect(CardId::Disks).height - (STAT_CARD_H + DISK_EXTRA_H)).abs() < 1e-3);
        assert!((compact.rect(CardId::Network).height - (STAT_CARD_H + NET_BASE_EXTRA_H)).abs() < 1e-3);
        assert!((compact.rect(CardId::Battery).height - BATTERY_CARD_H).abs() < 1e-3);
        assert!((compact.rect(CardId::Visualizer).width - WIDE_CARD_W).abs() < 1e-3);
        assert!((compact.rect(CardId::Visualizer).height - VISUALIZER_CARD_H).abs() < 1e-3);

        // Verify no card overlaps any other card in single-row mode.
        for (i, &a) in CardId::ALL.iter().enumerate() {
            for &b in &CardId::ALL[i + 1..] {
                assert!(
                    !compact.rect(a).intersects(&compact.rect(b)),
                    "compact overlap: {a:?} {:?} vs {b:?} {:?}",
                    compact.rect(a),
                    compact.rect(b)
                );
                assert!(
                    !readable.rect(a).intersects(&readable.rect(b)),
                    "readable overlap: {a:?} {:?} vs {b:?} {:?}",
                    readable.rect(a),
                    readable.rect(b)
                );
            }
        }

        // Verify forced wrap keeps preferred scale and places wrapped cards without overlap.
        let wrapped = plan_layout(&LayoutInput {
            work_width_logical: 1200.0,
            preferred_scale: UiScale::Compact,
            force_wrap: true,
            sys_history: true,
            net_history: true,
            net_ping_enabled: true,
            ..Default::default()
        });
        assert!(wrapped.wrap);
        assert!((wrapped.scale - 1.0).abs() < 1e-4);
        assert!((wrapped.rect(CardId::System).height - (STAT_CARD_H + HISTORY_STRIP_H)).abs() < 1e-3);
        assert!(
            (wrapped.rect(CardId::Network).height
                - (STAT_CARD_H + NET_BASE_EXTRA_H + NET_PING_EXTRA_H + HISTORY_STRIP_H))
                .abs()
                < 1e-3
        );
        for (i, &a) in CardId::ALL.iter().enumerate() {
            for &b in &CardId::ALL[i + 1..] {
                assert!(
                    !wrapped.rect(a).intersects(&wrapped.rect(b)),
                    "wrapped overlap: {a:?} {:?} vs {b:?} {:?}",
                    wrapped.rect(a),
                    wrapped.rect(b)
                );
            }
        }

        // Verify 1920x1080 laptop keeps full Readable 1.125 scale (>= 1700 px logical width).
        let laptop_1080p = plan_layout(&LayoutInput {
            work_width_logical: 1920.0,
            work_height_logical: 1032.0,
            preferred_scale: UiScale::Readable,
            is_laptop: true,
            ..Default::default()
        });
        assert!(!laptop_1080p.wrap);
        assert!((laptop_1080p.scale - 1.125).abs() < 1e-4);

        // Verify narrow laptop clamping (< 1700 px logical width clamps to 1.03).
        let laptop = plan_layout(&LayoutInput {
            work_width_logical: 1536.0,
            preferred_scale: UiScale::Readable,
            is_laptop: true,
            ..Default::default()
        });
        assert!(!laptop.wrap);
        assert!((laptop.scale - DEFAULT_LAPTOP_SCALE).abs() < 1e-3);
    }

    #[test]
    fn logical_to_physical_preserves_negative_monitor_origins_and_dpi() {
        let rect = LogicalRect::new(8.0, 8.0, 222.0, 168.0);
        let work = PixelRect::new(-1920, 0, 0, 1040);
        let phys = rect.to_physical_rect(work, 1.25);
        assert_eq!(phys, PixelRect::new(-1910, 10, -1632, 220));
    }

    #[test]
    fn compact_idle_media_repositions_visualizer_and_apps_without_overlap() {
        let normal = plan_layout(&LayoutInput {
            preferred_scale: UiScale::Compact,
            ..Default::default()
        });
        let compact = plan_layout(&LayoutInput {
            preferred_scale: UiScale::Compact,
            media_height_override: Some(MEDIA_COMPACT_IDLE_H),
            ..Default::default()
        });
        assert!((compact.rect(CardId::NowPlaying).height - MEDIA_COMPACT_IDLE_H).abs() < 1e-3);
        assert!(compact.rect(CardId::Visualizer).y < normal.rect(CardId::Visualizer).y);
        assert!(compact.rect(CardId::Apps).y < normal.rect(CardId::Apps).y);
        assert!((compact.rect(CardId::Apps).height - normal.rect(CardId::Apps).height).abs() < 1e-3);
        assert!(compact.rect(CardId::Apps).bottom() < normal.rect(CardId::Apps).bottom());
        for (i, &a) in CardId::ALL.iter().enumerate() {
            for &b in &CardId::ALL[i + 1..] {
                assert!(
                    !compact.rect(a).intersects(&compact.rect(b)),
                    "compact-idle overlap: {a:?} vs {b:?}"
                );
            }
        }
    }

    fn assert_no_overlaps(plan: &LayoutPlan, label: &str) {
        for (i, &a) in CardId::ALL.iter().enumerate() {
            for &b in &CardId::ALL[i + 1..] {
                assert!(
                    !plan.rect(a).intersects(&plan.rect(b)),
                    "{label} overlap: {a:?} {:?} vs {b:?} {:?}",
                    plan.rect(a),
                    plan.rect(b)
                );
            }
        }
    }

    #[test]
    fn side_columns_use_fixed_proportions_at_1080p_100_and_clamp_cleanly_at_125_dpi() {
        // 1920x1080 @ 100% DPI (48px taskbar -> 1920x1032 work area):
        // APPS, GAME HUB, and NOTES keep their fixed generous base heights with NOTES docked directly below GAME HUB.
        for (is_laptop, preferred_scale) in [
            (false, UiScale::Compact),
            (false, UiScale::Readable),
            (true, UiScale::Readable),
        ] {
            let plan = plan_layout(&LayoutInput {
                work_width_logical: 1920.0,
                work_height_logical: 1032.0,
                preferred_scale,
                is_laptop,
                ..Default::default()
            });
            let margin = CARD_GAP * plan.scale;
            let gap = CARD_GAP * plan.scale;
            let target_bottom = 1032.0 - margin;

            assert!((plan.scale - preferred_scale.factor()).abs() < 1e-4);
            assert!(
                (plan.rect(CardId::Apps).height - RESERVED_APPS_CARD_H * plan.scale).abs() < 1e-3
            );
            assert!(
                (plan.rect(CardId::Games).height - RESERVED_GAMES_CARD_H * plan.scale).abs() < 1e-3
            );
            assert!(
                (plan.rect(CardId::Notes).height - RESERVED_NOTES_CARD_H * plan.scale).abs() < 1e-3
            );
            assert!(
                (plan.rect(CardId::Notes).y - (plan.rect(CardId::Games).bottom() + gap)).abs()
                    < 1e-3
            );
            assert!(plan.rect(CardId::Apps).bottom() < target_bottom);
            assert!(plan.rect(CardId::Notes).bottom() < target_bottom);
            assert_no_overlaps(&plan, "1080p-100");
        }

        // 1920x1080 @ 125% DPI (60px taskbar -> 1920x1020 physical work area = 1536x816 logical):
        // APPS fits cleanly un-clamped; GAME HUB clamps slightly so NOTES stays docked flush below GAME HUB inside the margin.
        let work_125 = PixelRect::new(0, 0, 1920, 1020);
        let mon_125 = mk_monitor(r"\\.\DISPLAY1", MonitorKind::External, true, work_125, 120);
        let (_, plan_125, _) = resolve_monitor_layout(
            &[mon_125],
            LayoutPlacement::Auto,
            &FullscreenState::default(),
            false,
            "",
            "",
            LayoutInput {
                preferred_scale: UiScale::Readable,
                ..Default::default()
            },
        )
        .unwrap();
        let dpi_125 = 1.25;
        let logical_h = 1020.0 / dpi_125;
        let margin_125 = CARD_GAP * plan_125.scale;
        let gap_125 = CARD_GAP * plan_125.scale;
        let target_bottom_125 = logical_h - margin_125;

        assert!((plan_125.scale - DEFAULT_LAPTOP_SCALE).abs() < 1e-3);
        assert!(
            (plan_125.rect(CardId::Apps).height - RESERVED_APPS_CARD_H * plan_125.scale).abs()
                < 1e-3
        );
        assert!(plan_125.rect(CardId::Apps).bottom() <= target_bottom_125 + 1e-3);
        assert!(plan_125.rect(CardId::Games).height <= RESERVED_GAMES_CARD_H * plan_125.scale + 1e-3);
        assert!(plan_125.rect(CardId::Games).height >= 520.0 * plan_125.scale);
        assert!(
            (plan_125.rect(CardId::Notes).height - RESERVED_NOTES_CARD_H * plan_125.scale).abs()
                < 1e-3
        );
        assert!(
            (plan_125.rect(CardId::Notes).y - (plan_125.rect(CardId::Games).bottom() + gap_125))
                .abs()
                < 1e-3
        );
        assert!((plan_125.rect(CardId::Notes).bottom() - target_bottom_125).abs() < 1e-3);
        let expected_phys_bottom = 1020 - (margin_125 * dpi_125).round() as i32;
        assert!(
            (plan_125.physical_rect(CardId::Notes, work_125, dpi_125).bottom - expected_phys_bottom)
                .abs()
                <= 1
        );
        assert_no_overlaps(&plan_125, "1080p-125");
    }

    #[test]
    fn side_columns_avoid_overlap_and_clipping_on_small_laptop_work_areas() {
        // Common smaller laptop logical work areas clamp cleanly to the bottom margin with zero clipping/overlap.
        for (label, w, h, is_laptop, force_wrap) in [
            ("1366x720-laptop", 1366.0, 720.0, true, false),
            ("1280x672-laptop", 1280.0, 672.0, true, false),
            ("1366x768-125dpi", 1092.8, 576.0, true, false),
            ("1200x600-wrap-right", 1200.0, 600.0, false, true),
        ] {
            let plan = plan_layout(&LayoutInput {
                work_width_logical: w,
                work_height_logical: h,
                preferred_scale: if force_wrap {
                    UiScale::Compact
                } else {
                    UiScale::Readable
                },
                is_laptop,
                force_wrap,
                ..Default::default()
            });
            let margin = CARD_GAP * plan.scale;
            let gap = CARD_GAP * plan.scale;
            let target_bottom = h - margin;

            assert_no_overlaps(&plan, label);
            assert!(
                plan.rect(CardId::Games).height >= MIN_GAMES_CARD_H * plan.scale - 1e-3,
                "{label}: games height below minimum"
            );
            assert!(
                plan.rect(CardId::Games).height <= RESERVED_GAMES_CARD_H * plan.scale + 1e-3,
                "{label}: games exceeded base height"
            );
            assert!(
                plan.rect(CardId::Apps).height <= RESERVED_APPS_CARD_H * plan.scale + 1e-3,
                "{label}: apps exceeded base height"
            );
            assert!(
                (plan.rect(CardId::Notes).y - (plan.rect(CardId::Games).bottom() + gap)).abs()
                    < 1e-3,
                "{label}: notes should dock directly below games"
            );
            assert!(
                plan.rect(CardId::Notes).bottom() <= target_bottom + 1e-3,
                "{label}: notes clipped past bottom margin"
            );
            if !force_wrap {
                assert!(
                    plan.rect(CardId::Apps).bottom() <= target_bottom + 1e-3,
                    "{label}: apps clipped past bottom margin"
                );
            }
        }

        // Extremely short screen: clamps both side columns to minimum heights and keeps NOTES below GAME HUB.
        let tiny = plan_layout(&LayoutInput {
            work_width_logical: 1280.0,
            work_height_logical: 420.0,
            preferred_scale: UiScale::Compact,
            ..Default::default()
        });
        assert!((tiny.rect(CardId::Apps).height - MIN_APPS_CARD_H * tiny.scale).abs() < 1e-3);
        assert!((tiny.rect(CardId::Games).height - MIN_GAMES_CARD_H * tiny.scale).abs() < 1e-3);
        assert!(
            tiny.rect(CardId::Notes).y
                >= tiny.rect(CardId::Games).bottom() + CARD_GAP * tiny.scale - 1e-3
        );
        assert_no_overlaps(&tiny, "tiny-420");
    }

    fn assert_no_visible_overlaps(plan: &LayoutPlan, vis: CardVisibility, label: &str) {
        let visible_cards: Vec<CardId> = CardId::ALL
            .into_iter()
            .filter(|id| vis.get(*id))
            .collect();
        for (i, &a) in visible_cards.iter().enumerate() {
            for &b in &visible_cards[i + 1..] {
                assert!(
                    !plan.rect(a).intersects(&plan.rect(b)),
                    "{label} overlap: {a:?} {:?} vs {b:?} {:?}",
                    plan.rect(a),
                    plan.rect(b)
                );
            }
        }
    }

    #[test]
    fn partial_card_visibility_reflows_columns_and_recenters_stats() {
        let base = plan_layout(&LayoutInput {
            preferred_scale: UiScale::Compact,
            ..Default::default()
        });

        // 1. Hide Visualizer -> APPS shifts up cleanly to sit directly below NowPlaying.
        let vis_no_vis = CardVisibility {
            visualizer: false,
            ..Default::default()
        };
        let p_no_vis = plan_layout(&LayoutInput {
            preferred_scale: UiScale::Compact,
            card_visibility: vis_no_vis,
            ..Default::default()
        });
        assert!(
            (p_no_vis.rect(CardId::Apps).y - (p_no_vis.rect(CardId::NowPlaying).bottom() + CARD_GAP))
                .abs()
                < 1e-3
        );
        assert!(p_no_vis.rect(CardId::Apps).y < base.rect(CardId::Apps).y);
        assert_no_visible_overlaps(&p_no_vis, vis_no_vis, "no-vis");

        // 2. Hide NowPlaying -> Visualizer shifts up to top-left, APPS follows below it.
        let vis_no_np = CardVisibility {
            now_playing: false,
            ..Default::default()
        };
        let p_no_np = plan_layout(&LayoutInput {
            preferred_scale: UiScale::Compact,
            card_visibility: vis_no_np,
            ..Default::default()
        });
        assert!((p_no_np.rect(CardId::Visualizer).y - CARD_GAP).abs() < 1e-3);
        assert!(
            (p_no_np.rect(CardId::Apps).y - (p_no_np.rect(CardId::Visualizer).bottom() + CARD_GAP))
                .abs()
                < 1e-3
        );
        assert_no_visible_overlaps(&p_no_np, vis_no_np, "no-np");

        // 3. Hide Games -> NOTES docks cleanly at top-right flush with margin.
        let vis_no_games = CardVisibility {
            games: false,
            ..Default::default()
        };
        let p_no_games = plan_layout(&LayoutInput {
            preferred_scale: UiScale::Compact,
            card_visibility: vis_no_games,
            ..Default::default()
        });
        assert!((p_no_games.rect(CardId::Notes).y - CARD_GAP).abs() < 1e-3);
        assert!((p_no_games.rect(CardId::Notes).right() - (1920.0 - CARD_GAP)).abs() < 1e-3);
        assert_no_visible_overlaps(&p_no_games, vis_no_games, "no-games");

        // 4. Hide Network -> Disks and System re-center symmetrically in the corridor.
        let vis_no_net = CardVisibility {
            network: false,
            ..Default::default()
        };
        let p_no_net = plan_layout(&LayoutInput {
            preferred_scale: UiScale::Compact,
            card_visibility: vis_no_net,
            ..Default::default()
        });
        let left_gap = p_no_net.rect(CardId::Disks).x - p_no_net.rect(CardId::NowPlaying).right();
        let right_gap = p_no_net.rect(CardId::Games).x - p_no_net.rect(CardId::System).right();
        assert!((left_gap - right_gap).abs() < 1e-2, "left={left_gap} right={right_gap}");
        assert_no_visible_overlaps(&p_no_net, vis_no_net, "no-net");

        // 5. Hide System -> Battery docks cleanly at the top of the System slot.
        let vis_no_sys = CardVisibility {
            system: false,
            ..Default::default()
        };
        let p_no_sys = plan_layout(&LayoutInput {
            preferred_scale: UiScale::Compact,
            card_visibility: vis_no_sys,
            ..Default::default()
        });
        assert!((p_no_sys.rect(CardId::Battery).y - CARD_GAP).abs() < 1e-3);
        assert_no_visible_overlaps(&p_no_sys, vis_no_sys, "no-sys");

        // 6. Hide everything except Network -> Network centers across the full screen width.
        let vis_only_net = CardVisibility {
            now_playing: false,
            visualizer: false,
            apps: false,
            disks: false,
            network: true,
            system: false,
            battery: false,
            games: false,
            notes: false,
        };
        let p_only_net = plan_layout(&LayoutInput {
            preferred_scale: UiScale::Compact,
            card_visibility: vis_only_net,
            ..Default::default()
        });
        let net_center = p_only_net.rect(CardId::Network).x + STAT_CARD_W * 0.5;
        assert!((net_center - 960.0).abs() < 1e-2, "net_center={net_center}");
        assert_no_visible_overlaps(&p_only_net, vis_only_net, "only-net");

        // 7. Wrapped layout with Visualizer and Games hidden still has zero visible overlaps.
        let vis_wrap = CardVisibility {
            visualizer: false,
            games: false,
            ..Default::default()
        };
        let p_wrap = plan_layout(&LayoutInput {
            work_width_logical: 1200.0,
            preferred_scale: UiScale::Compact,
            force_wrap: true,
            card_visibility: vis_wrap,
            ..Default::default()
        });
        assert!((p_wrap.rect(CardId::Notes).y - CARD_GAP).abs() < 1e-3);
        assert_no_visible_overlaps(&p_wrap, vis_wrap, "wrap-partial");
    }

    #[test]
    fn card_visibility_mask_tracks_cards_media_and_battery_policies() {
        let mut cfg = Config::default();
        let all = CardVisibilityMask::from_config(&cfg);
        assert!(all.show_system());
        assert!(all.show_disks());
        assert!(all.show_network());
        assert!(all.show_battery());
        assert!(all.show_now_playing());
        assert!(all.media_worker_active());
        assert!(all.battery_poll_needed(false, false, false));

        // Hiding NowPlaying while media_cover_accent is off parks media_worker.
        cfg.show_now_playing = false;
        cfg.media_cover_accent = false;
        let parked = CardVisibilityMask::from_config(&cfg);
        assert!(!parked.show_now_playing());
        assert!(!parked.media_cover_accent());
        assert!(!parked.media_worker_active());

        // Enabling media_cover_accent wakes media_worker even when NowPlaying is hidden.
        cfg.media_cover_accent = true;
        let accent_only = CardVisibilityMask::from_config(&cfg);
        assert!(accent_only.media_worker_active());

        // Battery poll is skipped only when Battery card, slow_poll_on_battery,
        // sys_gpu_battery_saver, and (show_visualizer && visualizer_battery_saver) are all disabled.
        cfg.show_battery = false;
        cfg.show_disks = false;
        cfg.show_network = false;
        cfg.show_system = false;
        cfg.show_visualizer = true;
        let vis_shown = CardVisibilityMask::from_config(&cfg);
        assert!(!vis_shown.show_system());
        assert!(!vis_shown.show_disks());
        assert!(!vis_shown.show_network());
        assert!(!vis_shown.show_battery());
        assert!(vis_shown.show_visualizer());
        assert!(!vis_shown.battery_poll_needed(false, false, false));
        assert!(vis_shown.battery_poll_needed(true, false, false));
        assert!(vis_shown.battery_poll_needed(false, true, false));
        assert!(vis_shown.battery_poll_needed(false, false, true));

        cfg.show_visualizer = false;
        let vis_hidden = CardVisibilityMask::from_config(&cfg);
        assert!(!vis_hidden.battery_poll_needed(false, false, true));
        assert_eq!(CardVisibilityMask::from_bits(vis_hidden.bits()), vis_hidden);
    }

    #[test]
    fn target_monitor_fullscreen_covered_distinguishes_covers_from_maximized() {
        let fs_max = FullscreenState {
            stable_fullscreen: true,
            covered_monitors: vec![(
                r"\\.\DISPLAY1".to_string(),
                FullscreenReason::MaximizedAutoHideTaskbar,
            )],
            ..Default::default()
        };
        assert!(!is_target_monitor_fullscreen_covered(&fs_max, r"\\.\DISPLAY1"));

        let fs_game = FullscreenState {
            stable_fullscreen: true,
            covered_monitors: vec![(
                r"\\.\DISPLAY2".to_string(),
                FullscreenReason::CoversMonitor,
            )],
            ..Default::default()
        };
        assert!(is_target_monitor_fullscreen_covered(&fs_game, r"\\.\DISPLAY2"));
        // Relocated cards on DISPLAY1 remain uncovered and keep updating live.
        assert!(!is_target_monitor_fullscreen_covered(&fs_game, r"\\.\DISPLAY1"));
    }

    #[test]
    fn plan_layout_wraps_cleanly_when_only_apps_in_left_column_on_narrow_width() {
        let vis = CardVisibility {
            now_playing: false,
            visualizer: false,
            apps: true,
            disks: true,
            network: true,
            system: true,
            battery: true,
            games: true,
            notes: true,
        };
        let plan = plan_layout(&LayoutInput {
            work_width_logical: 960.0,
            work_height_logical: 1032.0,
            card_visibility: vis,
            ..Default::default()
        });
        assert!(
            plan.wrap,
            "960 px logical width must wrap when Apps occupies the left column"
        );
        let visible_ids: Vec<CardId> = CardId::ALL
            .into_iter()
            .filter(|&id| vis.get(id))
            .collect();
        for (i, &a) in visible_ids.iter().enumerate() {
            for &b in &visible_ids[i + 1..] {
                assert!(
                    !plan.rect(a).intersects(&plan.rect(b)),
                    "visible cards {:?} ({:?}) and {:?} ({:?}) must not overlap",
                    a,
                    plan.rect(a),
                    b,
                    plan.rect(b),
                );
            }
        }

        // Wide 1920 px display still fits on a single row with zero overlap.
        let wide = plan_layout(&LayoutInput {
            work_width_logical: 1920.0,
            work_height_logical: 1032.0,
            card_visibility: vis,
            ..Default::default()
        });
        assert!(!wide.wrap);
        for (i, &a) in visible_ids.iter().enumerate() {
            for &b in &visible_ids[i + 1..] {
                assert!(
                    !wide.rect(a).intersects(&wide.rect(b)),
                    "wide visible cards {:?} and {:?} must not overlap",
                    a,
                    b
                );
            }
        }
    }
}

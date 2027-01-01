//! Active theme palette conversion, formatting utilities, and shared `gpui` card primitives.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use gpui::{
    AnyView, App, Background, Bounds, Context, FontFeatures, FontWeight, Hsla, PathBuilder,
    Render, Styled, Window, canvas, div, fill, linear_color_stop, linear_gradient, prelude::*, px,
};
use slate_core::{GradientStop, Rgba as CoreRgba, SecondaryContrast, ThemePalette};

/// Duration for smooth ease-out cubic progress bar tweening when `ui_animations` is enabled.
pub const BAR_TWEEN_DURATION: Duration = Duration::from_millis(240);
/// Minimum normalized delta (`0.5%`) required to start a 16 ms tween loop (prevents micro-jitter bursts).
pub const BAR_START_DEADBAND: f32 = 0.005;
const BAR_SETTLE_EPS: f32 = 0.002;

static POPUP_MENU_OPEN: AtomicBool = AtomicBool::new(false);

pub fn set_popup_menu_open(open: bool) {
    POPUP_MENU_OPEN.store(open, Ordering::Release);
}

pub fn is_popup_menu_open() -> bool {
    POPUP_MENU_OPEN.load(Ordering::Acquire)
}

#[derive(Debug, Clone, Copy)]
struct BarTween {
    from: f32,
    current: f32,
    target: f32,
    started_at: Instant,
    active: bool,
}

/// Self-terminating ease-out cubic progress bar animator (0 FPS when settled or disabled).
/// Tracks normalized `0.0..=1.0` values keyed by bar name.
#[derive(Debug, Clone, Default)]
pub struct SmoothBarState {
    bars: BTreeMap<String, BarTween>,
}

impl SmoothBarState {
    /// Updates the target percentage (`0.0..=100.0`).
    /// Returns `true` if a new tween became active (target shifted by `>= 0.5%` / `0.005` normalized).
    pub fn set_target(&mut self, key: &str, pct_0_100: f32, animate: bool, now: Instant) -> bool {
        let target = (pct_0_100 / 100.0).clamp(0.0, 1.0);
        if let Some(entry) = self.bars.get_mut(key) {
            if !animate {
                entry.from = target;
                entry.current = target;
                entry.target = target;
                entry.active = false;
                return false;
            }
            let is_endpoint = target == 0.0 || target == 1.0;
            if (target - entry.target).abs() < BAR_START_DEADBAND {
                if is_endpoint {
                    if entry.active {
                        entry.target = target;
                    } else {
                        entry.from = target;
                        entry.current = target;
                        entry.target = target;
                    }
                }
                return false;
            }
            if (target - entry.current).abs() < BAR_START_DEADBAND {
                entry.from = target;
                entry.current = target;
                entry.target = target;
                entry.active = false;
                return false;
            }
            entry.from = entry.current;
            entry.target = target;
            entry.started_at = now;
            entry.active = true;
            true
        } else {
            // First sight snaps immediately so cards open at their real values.
            self.bars.insert(
                key.to_string(),
                BarTween {
                    from: target,
                    current: target,
                    target,
                    started_at: now,
                    active: false,
                },
            );
            false
        }
    }

    /// Advances all active tweens with ease-out cubic interpolation.
    /// Returns `true` while at least one bar is still actively tweening.
    pub fn tick(&mut self, now: Instant) -> bool {
        let dur = BAR_TWEEN_DURATION.as_secs_f32();
        let mut any_active = false;
        for entry in self.bars.values_mut() {
            if !entry.active {
                continue;
            }
            let elapsed = now.saturating_duration_since(entry.started_at).as_secs_f32();
            let t = (elapsed / dur).clamp(0.0, 1.0);
            let eased = 1.0 - (1.0 - t).powi(3);
            entry.current = entry.from + (entry.target - entry.from) * eased;
            if t >= 1.0 || (entry.target - entry.current).abs() <= BAR_SETTLE_EPS {
                entry.current = entry.target;
                entry.from = entry.target;
                entry.active = false;
            } else {
                any_active = true;
            }
        }
        any_active
    }

    pub fn value_pct(&self, key: &str, fallback_pct: f32) -> f32 {
        self.bars
            .get(key)
            .map(|e| (e.current * 100.0).clamp(0.0, 100.0))
            .unwrap_or_else(|| fallback_pct.clamp(0.0, 100.0))
    }

    #[cfg(test)]
    pub fn is_animating(&self) -> bool {
        self.bars.values().any(|e| e.active)
    }

    pub fn snap_all(&mut self) {
        for entry in self.bars.values_mut() {
            entry.current = entry.target;
            entry.from = entry.target;
            entry.active = false;
        }
    }
}

pub const FONT_TEXT: &str = "Segoe UI";
pub const FONT_ICON: &str = "Segoe Fluent Icons";

/// Returns OpenType `tnum` (tabular lining figures) so live numeric readouts stay width-aligned.
pub fn tabular_features() -> FontFeatures {
    FontFeatures(Arc::new(vec![("tnum".to_string(), 1)]))
}

pub const ALERT_WARN_COLOR: CoreRgba = CoreRgba::new(245, 158, 11, 255); // #F59E0B warm amber
pub const ALERT_CRIT_COLOR: CoreRgba = CoreRgba::new(239, 68, 68, 255); // #EF4444 crisp red
const ALERT_WARN_LIGHT_TEXT: CoreRgba = CoreRgba::new(180, 83, 9, 255); // #B45309 accessible amber on light cards
const ALERT_CRIT_LIGHT_TEXT: CoreRgba = CoreRgba::new(220, 38, 38, 255); // #DC2626 accessible red on light cards

pub const WARN_USAGE_PCT: f64 = 80.0;
pub const CRIT_USAGE_PCT: f64 = 95.0;
pub const WARN_MEM_PCT: f64 = 80.0;
pub const CRIT_MEM_PCT: f64 = 92.0;
pub const WARN_PING_MS: u32 = 80;
pub const CRIT_PING_MS: u32 = 150;
pub const WARN_BATT_PCT: u8 = 30;
pub const CRIT_BATT_PCT: u8 = 15;
pub const WARN_BATT_WEAR_PCT: u8 = 25;
pub const CRIT_BATT_WEAR_PCT: u8 = 40;

pub fn to_hsla(c: CoreRgba) -> Hsla {
    gpui::Rgba {
        r: f32::from(c.r) / 255.0,
        g: f32::from(c.g) / 255.0,
        b: f32::from(c.b) / 255.0,
        a: f32::from(c.a) / 255.0,
    }
    .into()
}

pub fn with_alpha(c: Hsla, alpha: f32) -> Hsla {
    Hsla {
        a: alpha.clamp(0.0, 1.0),
        ..c
    }
}

/// Pre-converted `gpui::Hsla` theme colors matching `slate_core::ThemePalette`.
#[derive(Debug, Clone, Copy)]
pub struct ThemeColors {
    pub is_light: bool,
    pub card_radius: f32,
    pub accent: Hsla,
    pub warn: Hsla,
    pub crit: Hsla,
    pub primary: Hsla,
    pub secondary: Hsla,
    pub muted: Hsla,
    pub text: Hsla,
    pub card_fill: Hsla,
    pub card_stroke: Hsla,
    pub bar_back: Hsla,
    pub history2: Hsla,
    pub divider: Hsla,
    pub pill: Hsla,
    pub input_fill: Hsla,
    pub visualizer_gradient: [GradientStop; 3],
}

impl ThemeColors {
    #[allow(dead_code)]
    pub fn from_palette(p: ThemePalette) -> Self {
        Self::from_palette_with_options(p, SecondaryContrast::Standard, None, 10.0)
    }

    #[cfg(test)]
    pub fn from_palette_with_contrast(p: ThemePalette, contrast: SecondaryContrast) -> Self {
        Self::from_palette_with_options(p, contrast, None, 10.0)
    }

    pub fn from_palette_with_options(
        p: ThemePalette,
        contrast: SecondaryContrast,
        card_opacity_override: Option<u8>,
        card_corner_radius: f32,
    ) -> Self {
        let card_radius = card_corner_radius.clamp(0.0, 24.0);
        let luma = 0.2126 * f32::from(p.card_fill.r)
            + 0.7152 * f32::from(p.card_fill.g)
            + 0.0722 * f32::from(p.card_fill.b);
        let is_light = luma >= 128.0;

        if is_light {
            // Preserve v1.1.2 stepped opacity floors for presets; map custom 40%–100% smoothly
            // onto 72%–100% alpha so Daylight stays legible even over pure black wallpapers.
            let (card_fill, stroke_a, divider_a, lift_std_text) = match card_opacity_override {
                Some(pct) => {
                    let pct_c = pct.clamp(40, 100);
                    let t = f32::from(pct_c - 40) / 60.0;
                    let fill = Hsla {
                        a: 0.72 + t * 0.28,
                        ..to_hsla(p.card_fill)
                    };
                    (fill, 0.14 + (1.0 - t) * 0.08, 0.12 + (1.0 - t) * 0.06, pct_c < 75)
                }
                None => {
                    let raw_a = f32::from(p.card_fill.a) / 255.0;
                    let floor_a = if p.card_fill.a >= 160 {
                        0.96
                    } else if p.card_fill.a >= 100 {
                        0.86
                    } else {
                        0.76
                    };
                    let fill = Hsla {
                        a: raw_a.max(floor_a),
                        ..to_hsla(p.card_fill)
                    };
                    (fill, 0.14, 0.12, false)
                }
            };
            let (secondary, muted) = match contrast {
                SecondaryContrast::Standard => (
                    with_alpha(
                        to_hsla(CoreRgba::new(30, 41, 59, 255)),
                        if lift_std_text { 0.94 } else { 0.90 },
                    ), // #1E293B
                    with_alpha(
                        to_hsla(CoreRgba::new(51, 65, 85, 255)),
                        if lift_std_text { 0.88 } else { 0.80 },
                    ), // #334155
                ),
                SecondaryContrast::High => (
                    with_alpha(to_hsla(CoreRgba::new(15, 23, 42, 255)), 0.95), // #0F172A
                    with_alpha(to_hsla(CoreRgba::new(30, 41, 59, 255)), 0.90), // #1E293B
                ),
                SecondaryContrast::Max => (
                    to_hsla(CoreRgba::new(15, 23, 42, 255)),                   // #0F172A @ 1.0
                    with_alpha(to_hsla(CoreRgba::new(15, 23, 42, 255)), 0.95), // #0F172A @ 0.95
                ),
            };
            let dark_ink = CoreRgba::new(15, 23, 42, 255); // #0F172A
            Self {
                is_light: true,
                card_radius,
                accent: to_hsla(p.accent),
                warn: to_hsla(p.warn),
                crit: to_hsla(p.crit),
                primary: to_hsla(dark_ink),
                secondary,
                muted,
                text: with_alpha(to_hsla(dark_ink), 0.96),
                card_fill,
                card_stroke: with_alpha(to_hsla(dark_ink), stroke_a),
                bar_back: with_alpha(to_hsla(dark_ink), 0.14),
                history2: to_hsla(p.history2),
                divider: with_alpha(to_hsla(dark_ink), divider_a),
                pill: with_alpha(to_hsla(dark_ink), 0.06),
                // Soft cool-tinted light surface avoids glaring solid white boxes.
                input_fill: to_hsla(CoreRgba::new(233, 238, 246, 255)),
                visualizer_gradient: p.visualizer_gradient,
            }
        } else {
            let raw_secondary = to_hsla(p.secondary);
            let raw_muted = to_hsla(p.muted);
            let (secondary, muted) = match contrast {
                SecondaryContrast::Standard => (
                    Hsla {
                        a: raw_secondary.a.clamp(0.86, 0.92),
                        ..raw_secondary
                    },
                    Hsla {
                        a: (raw_muted.a + 0.10).clamp(0.76, 0.82),
                        ..raw_muted
                    },
                ),
                SecondaryContrast::High => (
                    Hsla {
                        l: (raw_secondary.l + 0.02).min(0.96),
                        a: raw_secondary.a.max(0.95),
                        ..raw_secondary
                    },
                    Hsla {
                        l: (raw_muted.l + 0.05).min(0.88),
                        a: (raw_muted.a + 0.18).clamp(0.88, 0.92),
                        ..raw_muted
                    },
                ),
                SecondaryContrast::Max => (
                    Hsla {
                        l: (raw_secondary.l + 0.05).min(0.98),
                        a: 1.0,
                        ..raw_secondary
                    },
                    Hsla {
                        l: (raw_muted.l + 0.09).min(0.92),
                        a: 0.96,
                        ..raw_muted
                    },
                ),
            };
            Self {
                is_light: false,
                card_radius,
                accent: to_hsla(p.accent),
                warn: to_hsla(p.warn),
                crit: to_hsla(p.crit),
                primary: to_hsla(p.primary),
                secondary,
                muted,
                text: to_hsla(p.text),
                card_fill: to_hsla(p.card_fill),
                card_stroke: to_hsla(p.card_stroke),
                bar_back: to_hsla(p.bar_back),
                history2: to_hsla(p.history2),
                divider: to_hsla(p.divider),
                pill: to_hsla(p.pill),
                input_fill: to_hsla(p.input_fill),
                visualizer_gradient: p.visualizer_gradient,
            }
        }
    }

    /// Derives a proportional, clamped inner element radius from `card_radius`
    /// so `0 px` cards look crisp and `24 px` cards never clip inner controls.
    pub fn inner_radius(&self, base_px: f32, max_px: f32) -> f32 {
        let ratio = (self.card_radius / 10.0).clamp(0.0, 2.4);
        (base_px * ratio).clamp(0.0, max_px)
    }

    pub fn alert_warn_bar(&self) -> Hsla {
        to_hsla(ALERT_WARN_COLOR)
    }

    pub fn alert_crit_bar(&self) -> Hsla {
        to_hsla(ALERT_CRIT_COLOR)
    }

    pub fn alert_warn_text(&self) -> Hsla {
        if self.is_light {
            to_hsla(ALERT_WARN_LIGHT_TEXT)
        } else {
            to_hsla(ALERT_WARN_COLOR)
        }
    }

    pub fn alert_crit_text(&self) -> Hsla {
        if self.is_light {
            to_hsla(ALERT_CRIT_LIGHT_TEXT)
        } else {
            to_hsla(ALERT_CRIT_COLOR)
        }
    }

    /// Returns `Some(true)` for critical, `Some(false)` for warning, `None` for normal.
    pub fn threshold_level(value: f64, enabled: bool, warn: f64, crit: f64) -> Option<bool> {
        if !enabled {
            return None;
        }
        if value >= crit {
            Some(true)
        } else if value >= warn {
            Some(false)
        } else {
            None
        }
    }

    pub fn severity_usage(&self, pct: f64) -> Hsla {
        if pct >= CRIT_USAGE_PCT {
            self.crit
        } else if pct >= WARN_USAGE_PCT {
            self.warn
        } else {
            self.text
        }
    }

    pub fn severity_mem(&self, pct: f64) -> Hsla {
        if pct >= CRIT_MEM_PCT {
            self.crit
        } else if pct >= WARN_MEM_PCT {
            self.warn
        } else {
            self.text
        }
    }

    pub fn severity_ping(&self, ms: u32) -> Hsla {
        if ms >= CRIT_PING_MS {
            self.crit
        } else if ms >= WARN_PING_MS {
            self.warn
        } else {
            self.text
        }
    }

    pub fn bar_color_for(&self, text_color: Hsla) -> Hsla {
        if text_color == self.crit {
            self.crit
        } else if text_color == self.warn {
            self.warn
        } else {
            self.accent
        }
    }

    /// Subtle translucent well for launcher/game tiles that adapts cleanly across all 9 themes.
    pub fn tile_surface(&self, dim: bool) -> Hsla {
        if dim {
            with_alpha(self.pill, (self.pill.a * 0.5).clamp(0.0, 1.0))
        } else {
            self.pill
        }
    }

    /// Crisp accent-tinted hover fill for interactive tiles and icon buttons.
    pub fn tile_hover_surface(&self) -> Hsla {
        with_alpha(self.accent, 0.14)
    }

    /// Subtle accent-tinted hover fill for full-width list rows (e.g. Notes).
    pub fn row_hover_surface(&self) -> Hsla {
        with_alpha(self.accent, 0.10)
    }

    pub fn visualizer_bar_background_with_accent(&self, override_rgb: Option<[u8; 3]>) -> Background {
        if let Some([r, g, b]) = override_rgb {
            let tint = |base: u8, mix: f32, target: u8| -> f32 {
                ((f32::from(base) * (1.0 - mix) + f32::from(target) * mix) / 255.0).clamp(0.0, 1.0)
            };
            let light: Hsla = gpui::Rgba {
                r: tint(r, 0.35, 255),
                g: tint(g, 0.35, 255),
                b: tint(b, 0.35, 255),
                a: 1.0,
            }
            .into();
            let deep: Hsla = gpui::Rgba {
                r: tint(r, 0.25, 0),
                g: tint(g, 0.25, 0),
                b: tint(b, 0.25, 0),
                a: 0.90,
            }
            .into();
            return linear_gradient(
                0.0,
                linear_color_stop(deep, 0.0),
                linear_color_stop(light, 1.0),
            );
        }
        let g = self.visualizer_gradient;
        // Stop 0 at bottom, stop 2 at top matching Rainmeter 270 deg.
        linear_gradient(
            0.0,
            linear_color_stop(to_hsla(g[2].color), 0.0),
            linear_color_stop(to_hsla(g[0].color), 1.0),
        )
    }
}

/// Formats disk capacity or free-space bytes honoring `disk_binary_units`:
/// - `binary == true` (Windows Explorer convention): divides by `1024^3` (`1_073_741_824.0`) for `GB`
///   and `1024^4` (`1_099_511_627_776.0`) for `TB`.
/// - `binary == false` (SI decimal): divides by `1000^3` (`1_000_000_000.0`) for `GB`
///   and `1000^4` (`1_000_000_000_000.0`) for `TB`.
pub fn format_disk_size(bytes: u64, binary: bool) -> String {
    let gb_base = if binary {
        1_073_741_824.0
    } else {
        1_000_000_000.0
    };
    let tb_base = if binary {
        1_099_511_627_776.0
    } else {
        1_000_000_000_000.0
    };
    let b = bytes as f64;
    if b >= tb_base {
        let tb = b / tb_base;
        if tb >= 10.0 {
            format!("{tb:.1} TB")
        } else {
            format!("{tb:.2} TB")
        }
    } else {
        let gb = b / gb_base;
        format!("{gb:.1} GB")
    }
}

/// Formats cumulative disk/network usage bytes honoring `disk_binary_units`:
/// - `binary == true` (Windows Explorer convention): divides by powers of `1024` (`KB`/`MB`/`GB`/`TB`).
/// - `binary == false` (SI decimal): divides by powers of `1000` (`KB`/`MB`/`GB`/`TB`).
pub fn format_usage_bytes(bytes: u64, binary: bool) -> String {
    let k = if binary { 1024.0 } else { 1000.0 };
    let m = k * k;
    let g = m * k;
    let t = g * k;
    let b = bytes as f64;
    if b >= t {
        format!("{:.2} TB", b / t)
    } else if b >= g {
        format!("{:.2} GB", b / g)
    } else if b >= m {
        format!("{:.1} MB", b / m)
    } else if b >= k {
        format!("{:.0} KB", b / k)
    } else if bytes > 0 {
        "< 1 KB".to_string()
    } else {
        "0.0 MB".to_string()
    }
}

pub fn format_rate_bps(bps: f64, binary: bool) -> String {
    let k = if binary { 1024.0 } else { 1000.0 };
    let m = k * k;
    let g = m * k;
    let v = bps.max(0.0);
    if v >= g {
        format!("{:.1} GB/s", v / g)
    } else if v >= m {
        format!("{:.1} MB/s", v / m)
    } else {
        format!("{:.1} {}", v / k, if binary { "KB/s" } else { "kB/s" })
    }
}

/// Zero-allocation quantization matching `format_disk_size` displayed unit & precision.
pub fn quantize_disk_size(bytes: u64, binary: bool) -> (u8, u32) {
    let gb_base = if binary {
        1_073_741_824.0
    } else {
        1_000_000_000.0
    };
    let tb_base = if binary {
        1_099_511_627_776.0
    } else {
        1_000_000_000_000.0
    };
    let b = bytes as f64;
    if b >= tb_base {
        let tb = b / tb_base;
        if tb >= 10.0 {
            (2, (tb * 10.0).round() as u32)
        } else {
            (1, (tb * 100.0).round() as u32)
        }
    } else {
        let gb = b / gb_base;
        (0, (gb * 10.0).round() as u32)
    }
}

/// Zero-allocation quantization matching `format_usage_bytes` displayed unit & precision.
pub fn quantize_usage_bytes(bytes: u64, binary: bool) -> (u8, u32) {
    let k = if binary { 1024.0 } else { 1000.0 };
    let m = k * k;
    let g = m * k;
    let t = g * k;
    let b = bytes as f64;
    if b >= t {
        (4, ((b / t) * 100.0).round() as u32)
    } else if b >= g {
        (3, ((b / g) * 100.0).round() as u32)
    } else if b >= m {
        (2, ((b / m) * 10.0).round() as u32)
    } else if b >= k {
        (1, (b / k).round() as u32)
    } else if bytes > 0 {
        (0, 1)
    } else {
        (0, 0)
    }
}

/// Zero-allocation quantization matching `format_rate_bps` displayed unit & precision.
pub fn quantize_rate_bps(bps: f64, binary: bool) -> (u8, u32) {
    let k = if binary { 1024.0 } else { 1000.0 };
    let m = k * k;
    let g = m * k;
    let v = bps.max(0.0);
    if v >= g {
        (2, ((v / g) * 10.0).round() as u32)
    } else if v >= m {
        (1, ((v / m) * 10.0).round() as u32)
    } else {
        (0, ((v / k) * 10.0).round() as u32)
    }
}

pub fn format_duration_hm(secs: u32) -> String {
    let hours = secs / 3600;
    let mins = (secs % 3600) / 60;
    format!("{hours}:{mins:02}")
}

pub fn format_watts_signed(rate_mw: i32) -> Option<String> {
    if rate_mw.unsigned_abs() < 100 {
        return None;
    }
    Some(format!("{:+.1} W", f64::from(rate_mw) / 1000.0))
}

/// Computes normalized progress percentage (`0.0..=100.0`) for disk throughput bar.
pub fn disk_io_bar_pct(rate_bps: f64, log_scale: bool, max_bps: u64) -> f32 {
    let max_f = (max_bps.max(16_384)) as f64;
    let r = rate_bps.max(0.0);
    if r <= 0.0 {
        return 0.0;
    }
    if log_scale {
        const FLOOR: f64 = 16_384.0;
        if r <= FLOOR {
            2.0
        } else {
            let ratio = (max_f / FLOOR).max(2.0);
            (((r / FLOOR).ln() / ratio.ln()) * 100.0).clamp(0.0, 100.0) as f32
        }
    } else {
        ((r / max_f) * 100.0).clamp(0.0, 100.0) as f32
    }
}

/// Pure alpha-blended rounded card shell (ZERO DWM acrylic/blur).
pub fn card_container(colors: ThemeColors, scale: f32) -> gpui::Div {
    div()
        .size_full()
        .rounded(px(colors.card_radius * scale))
        .bg(colors.card_fill)
        .border_1()
        .border_color(colors.card_stroke)
        .font_family(FONT_TEXT)
        .text_color(colors.text)
        .overflow_hidden()
        .flex()
        .flex_col()
}

/// Horizontal rounded progress bar matching legacy Rainmeter Shape bars.
pub fn progress_bar(
    pct: f32,
    height_px: f32,
    colors: ThemeColors,
    fill_color: Hsla,
    scale: f32,
) -> impl IntoElement {
    let clamped = pct.clamp(0.0, 100.0);
    let h = height_px * scale;
    let radius = (h * 0.5).min(colors.card_radius * scale);
    canvas(
        move |bounds, _, _| (bounds, clamped),
        move |bounds, (_, pct_val), window, _| {
            window.paint_quad(gpui::PaintQuad {
                bounds,
                corner_radii: gpui::Corners::all(px(radius)),
                background: colors.bar_back.into(),
                border_widths: gpui::Edges::default(),
                border_color: Hsla::transparent_black(),
                border_style: gpui::BorderStyle::Solid,
            });
            if pct_val > 0.0 {
                let raw_w = bounds.size.width.as_f32() * (pct_val / 100.0);
                let w = raw_w.max(h).min(bounds.size.width.as_f32());
                let fill_bounds = Bounds::new(
                    bounds.origin,
                    gpui::size(px(w), bounds.size.height),
                );
                window.paint_quad(fill(fill_bounds, fill_color).corner_radii(px(radius)));
            }
        },
    )
    .w_full()
    .h(px(h))
}

/// Parameters for [`dual_sparkline`].
pub struct DualSparklineSpec {
    pub series_a: Vec<f32>,
    pub series_b: Option<Vec<f32>>,
    pub fixed_max: Option<f32>,
    pub color_a: Hsla,
    pub color_b: Hsla,
    pub divider_color: Hsla,
    pub height_px: f32,
    pub scale: f32,
}

/// Lightweight dual-series sparkline canvas (zero allocations when empty).
pub fn dual_sparkline(spec: DualSparklineSpec) -> impl IntoElement {
    let DualSparklineSpec {
        series_a,
        series_b,
        fixed_max,
        color_a,
        color_b,
        divider_color,
        height_px,
        scale,
    } = spec;
    canvas(
        move |bounds, _, _| bounds,
        move |bounds, _, window, _| {
            let w = bounds.size.width.as_f32();
            let h = bounds.size.height.as_f32();
            if w <= 2.0 || h <= 2.0 {
                return;
            }
            // Subtle baseline rule.
            let line_bounds = Bounds::new(
                gpui::point(bounds.origin.x, bounds.origin.y + px(h - 1.0)),
                gpui::size(bounds.size.width, px(1.0)),
            );
            window.paint_quad(fill(line_bounds, divider_color));

            let max_val = match fixed_max {
                Some(m) => m.max(1.0),
                None => {
                    let ma = series_a.iter().copied().fold(0.0f32, f32::max);
                    let mb = series_b
                        .as_ref()
                        .map(|b| b.iter().copied().fold(0.0f32, f32::max))
                        .unwrap_or(0.0);
                    ma.max(mb).max(10_240.0)
                }
            };

            let paint_series = |data: &[f32], color: Hsla, win: &mut Window| {
                if data.len() < 2 {
                    return;
                }
                let mut builder = PathBuilder::stroke(px(1.25 * scale.max(0.9)));
                let step = w / (data.len().saturating_sub(1).max(1)) as f32;
                let usable_h = (h - 2.0).max(1.0);
                for (idx, &val) in data.iter().enumerate() {
                    let norm = (val / max_val).clamp(0.0, 1.0);
                    let x = bounds.origin.x + px(idx as f32 * step);
                    let y = bounds.origin.y + px(1.0 + usable_h * (1.0 - norm));
                    let pt = gpui::point(x, y);
                    if idx == 0 {
                        builder.move_to(pt);
                    } else {
                        builder.line_to(pt);
                    }
                }
                if let Ok(p) = builder.build() {
                    win.paint_path(p, color);
                }
            };

            if let Some(ref b) = series_b {
                paint_series(b, color_b, window);
            }
            paint_series(&series_a, color_a, window);
        },
    )
    .w_full()
    .h(px(height_px * scale))
}

/// Compact pill button matching `Log`/`Lin`, `Auto`/`Fixed`, and `Eff`/`Bal`/`Perf`.
pub fn pill_badge(
    label: impl Into<String>,
    colors: ThemeColors,
    scale: f32,
    width_px: f32,
    height_px: f32,
    font_px: f32,
) -> gpui::Div {
    div()
        .w(px(width_px * scale))
        .h(px(height_px * scale))
        .rounded(px(colors.inner_radius(4.5, 7.5) * scale))
        .bg(colors.pill)
        .border_1()
        .border_color(colors.divider)
        .flex()
        .items_center()
        .justify_center()
        .text_size(px(font_px * scale))
        .font_weight(FontWeight::MEDIUM)
        .text_color(colors.muted)
        .cursor_pointer()
        .hover(move |s| {
            s.bg(colors.tile_hover_surface())
                .border_color(colors.accent)
                .text_color(colors.text)
        })
        .child(label.into())
}

pub const TOOLTIP_MAX_LINE_CHARS: usize = 42;

fn push_wrapped_token(
    word: &str,
    limit: usize,
    indent: &str,
    current: &mut String,
    current_len: &mut usize,
    out: &mut Vec<String>,
) {
    let word_len = word.chars().count();
    let indent_chars = indent.chars().count();
    if current.is_empty() {
        if indent_chars > 0 && indent_chars + word_len <= limit {
            current.push_str(indent);
            current.push_str(word);
            *current_len = indent_chars + word_len;
            return;
        }
        if word_len <= limit {
            current.push_str(word);
            *current_len = word_len;
            return;
        }
        let chars: Vec<char> = word.chars().collect();
        let mut start = 0usize;
        if indent_chars > 0 && indent_chars < limit {
            let first_len = limit - indent_chars;
            let first: String = chars[..first_len.min(chars.len())].iter().collect();
            out.push(format!("{indent}{first}"));
            start = first_len.min(chars.len());
        }
        while start < chars.len() {
            let end = (start + limit).min(chars.len());
            let piece: String = chars[start..end].iter().collect();
            if end == chars.len() {
                *current = piece;
                *current_len = end - start;
            } else {
                out.push(piece);
            }
            start = end;
        }
        return;
    }

    if *current_len + 1 + word_len <= limit {
        current.push(' ');
        current.push_str(word);
        *current_len += 1 + word_len;
        return;
    }

    out.push(std::mem::take(current));
    *current_len = 0;
    if word_len <= limit {
        current.push_str(word);
        *current_len = word_len;
    } else {
        let chars: Vec<char> = word.chars().collect();
        let mut start = 0usize;
        while start < chars.len() {
            let end = (start + limit).min(chars.len());
            let piece: String = chars[start..end].iter().collect();
            if end == chars.len() {
                *current = piece;
                *current_len = end - start;
            } else {
                out.push(piece);
            }
            start = end;
        }
    }
}

/// Pre-wraps tooltip text so every visual line renders with `whitespace_nowrap()`
/// and explicit height, preventing Taffy `MinContent` single-line height collisions.
pub fn wrap_tooltip_lines(text: &str, max_chars: usize) -> Vec<String> {
    let limit = max_chars.max(1);
    let mut out = Vec::new();
    for raw_line in text.lines() {
        let line = raw_line.trim_end();
        if line.is_empty() {
            out.push(String::new());
            continue;
        }
        if line.chars().count() <= limit {
            out.push(line.to_string());
            continue;
        }

        let trimmed_start = line.trim_start();
        let indent_raw = &line[..line.len() - trimmed_start.len()];
        let indent = if indent_raw.chars().count() <= 6 {
            indent_raw
        } else {
            ""
        };

        let mut current = String::new();
        let mut current_len = 0usize;
        for (idx, word) in trimmed_start.split_whitespace().enumerate() {
            let word_indent = if idx == 0 { indent } else { "" };
            push_wrapped_token(word, limit, word_indent, &mut current, &mut current_len, &mut out);
        }
        if !current.is_empty() {
            out.push(current);
        }
    }
    out
}

/// Shared tooltip view styled to match the active SlateHUD theme.
pub struct TextTooltip {
    lines: Vec<String>,
    colors: ThemeColors,
}

impl TextTooltip {
    pub fn factory(text: impl Into<String>, colors: ThemeColors) -> impl Fn(&mut Window, &mut App) -> AnyView + 'static {
        let lines = wrap_tooltip_lines(&text.into(), TOOLTIP_MAX_LINE_CHARS);
        move |_window, cx| {
            let lines = lines.clone();
            cx.new(|_| Self { lines, colors }).into()
        }
    }
}

impl Render for TextTooltip {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        if is_popup_menu_open() {
            return div();
        }
        div()
            .px_2()
            .py_1()
            .rounded(px(6.0))
            .bg(with_alpha(self.colors.input_fill, 0.96))
            .border_1()
            .border_color(self.colors.card_stroke)
            .font_family(FONT_TEXT)
            .text_size(px(11.0))
            .line_height(px(16.0))
            .text_color(self.colors.text)
            .flex()
            .flex_col()
            .gap(px(2.0))
            .children(self.lines.iter().map(|line| {
                div()
                    .whitespace_nowrap()
                    .line_height(px(16.0))
                    .min_h(px(16.0))
                    .child(line.clone())
            }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn smooth_bar_tweens_ease_out_and_settles_to_idle() {
        let mut bars = SmoothBarState::default();
        let t0 = Instant::now();
        // First insert snaps immediately without starting a tween.
        assert!(!bars.set_target("cpu", 20.0, true, t0));
        assert!((bars.value_pct("cpu", 0.0) - 20.0).abs() < 1e-3);
        assert!(!bars.is_animating());

        // Tiny deltas below the 0.5% deadband (0.005 normalized) do not start a 60 FPS tween.
        assert!(!bars.set_target("cpu", 20.1, true, t0));
        assert!(!bars.set_target("cpu", 20.49, true, t0));
        assert!(!bars.is_animating());

        // Delta >= 0.5% starts tween cleanly.
        assert!(bars.set_target("cpu", 20.6, true, t0));
        assert!(bars.is_animating());
        assert!(!bars.tick(t0 + BAR_TWEEN_DURATION));
        assert!((bars.value_pct("cpu", 0.0) - 20.6).abs() < 1e-3);

        // Larger delta starts tween.
        assert!(bars.set_target("cpu", 80.0, true, t0));
        assert!(bars.is_animating());

        // Halfway (120 ms): ease-out cubic should be > 80% of the way there (1 - 0.5^3 = 0.875).
        assert!(bars.tick(t0 + Duration::from_millis(120)));
        let mid = bars.value_pct("cpu", 0.0);
        assert!(mid > 68.0 && mid < 79.0, "unexpected mid value {mid}");

        // At duration (240 ms): settles cleanly to target and stops ticking.
        assert!(!bars.tick(t0 + BAR_TWEEN_DURATION));
        assert!((bars.value_pct("cpu", 0.0) - 80.0).abs() < 1e-3);
        assert!(!bars.is_animating());

        // Disabled animations snap immediately.
        assert!(!bars.set_target("cpu", 10.0, false, t0));
        assert!((bars.value_pct("cpu", 0.0) - 10.0).abs() < 1e-3);
    }

    #[test]
    fn smooth_bar_deadband_suppresses_sub_half_percent_jitter() {
        let mut bars = SmoothBarState::default();
        let t0 = Instant::now();
        assert!(!bars.set_target("ram", 50.0, true, t0));
        // Repeated small sub-pixel float jitter within +/-0.49% never triggers a 16 ms tween loop.
        for pct in [50.1, 49.8, 50.3, 49.6, 50.45] {
            assert!(
                !bars.set_target("ram", pct, true, t0),
                "jitter {pct}% should stay inside deadband"
            );
            assert!(!bars.is_animating());
        }
        // Crossing >= 0.5% delta from the settled target starts a real tween.
        assert!(bars.set_target("ram", 50.55, true, t0));
        assert!(bars.is_animating());
    }

    #[test]
    fn smooth_bar_snaps_exact_zero_and_hundred_endpoints_within_deadband() {
        let mut bars = SmoothBarState::default();
        let t0 = Instant::now();

        // Settled at 0.4% -> exact 0.0% snaps cleanly without starting a tween (0 FPS).
        assert!(!bars.set_target("disk", 0.4, true, t0));
        assert!(!bars.set_target("disk", 0.0, true, t0));
        assert!(!bars.is_animating());
        assert_eq!(bars.value_pct("disk", 99.0), 0.0);

        // Settled at 99.6% -> exact 100.0% snaps cleanly without starting a tween (0 FPS).
        assert!(!bars.set_target("cpu", 99.6, true, t0));
        assert!(!bars.set_target("cpu", 100.0, true, t0));
        assert!(!bars.is_animating());
        assert_eq!(bars.value_pct("cpu", 0.0), 100.0);

        // While animating toward 0.3% from 50%, updating to exact 0.0% retargets to 0.0%.
        assert!(!bars.set_target("net", 50.0, true, t0));
        assert!(bars.set_target("net", 0.3, true, t0));
        assert!(bars.is_animating());
        assert!(!bars.set_target("net", 0.0, true, t0 + Duration::from_millis(50)));
        assert!(!bars.tick(t0 + BAR_TWEEN_DURATION));
        assert!(!bars.is_animating());
        assert_eq!(bars.value_pct("net", 99.0), 0.0);

        // While animating toward 99.7% from 50%, updating to exact 100.0% retargets to 100.0%.
        assert!(!bars.set_target("ram", 50.0, true, t0));
        assert!(bars.set_target("ram", 99.7, true, t0));
        assert!(bars.is_animating());
        assert!(!bars.set_target("ram", 100.0, true, t0 + Duration::from_millis(50)));
        assert!(!bars.tick(t0 + BAR_TWEEN_DURATION));
        assert!(!bars.is_animating());
        assert_eq!(bars.value_pct("ram", 0.0), 100.0);
    }

    #[test]
    fn daylight_theme_applies_opacity_floors_and_contrast_hierarchy() {
        use slate_core::{OpacityPreset, ThemeId};

        let dark_preset = ThemeColors::from_palette_with_contrast(
            ThemeId::Daylight.palette(OpacityPreset::Dark, None),
            SecondaryContrast::Standard,
        );
        let trans_preset = ThemeColors::from_palette_with_contrast(
            ThemeId::Daylight.palette(OpacityPreset::Translucent, None),
            SecondaryContrast::Standard,
        );
        let glass_preset = ThemeColors::from_palette_with_contrast(
            ThemeId::Daylight.palette(OpacityPreset::Glass, None),
            SecondaryContrast::Standard,
        );
        assert!(dark_preset.is_light);
        assert!((dark_preset.card_fill.a - 0.96).abs() < 0.01);
        assert!((trans_preset.card_fill.a - 0.86).abs() < 0.01);
        assert!((glass_preset.card_fill.a - 0.76).abs() < 0.01);
        assert!((trans_preset.card_stroke.a - 0.14).abs() < 0.01);
        assert!((trans_preset.primary.a - 1.0).abs() < 0.01);
        assert!((trans_preset.secondary.a - 0.90).abs() < 0.01);
        assert!((trans_preset.muted.a - 0.80).abs() < 0.01);

        let high = ThemeColors::from_palette_with_contrast(
            ThemeId::Daylight.palette(OpacityPreset::Glass, None),
            SecondaryContrast::High,
        );
        let max = ThemeColors::from_palette_with_contrast(
            ThemeId::Daylight.palette(OpacityPreset::Glass, None),
            SecondaryContrast::Max,
        );
        assert!(high.secondary.a >= glass_preset.secondary.a);
        assert!(max.secondary.a >= high.secondary.a);
        assert!(high.muted.a >= glass_preset.muted.a);
        assert!(max.muted.a >= high.muted.a);
        // Daylight input surface is soft cool tint, not solid pure white (1.0, 1.0, 1.0).
        assert!(glass_preset.input_fill.l < 0.96);

        // Continuous custom opacity maps smoothly across 40%–100% onto 0.72–1.00 on Daylight
        // and lifts borders & standard secondary/muted text below 75% to preserve legibility.
        let custom_40 = ThemeColors::from_palette_with_options(
            ThemeId::Daylight.palette(OpacityPreset::Dark, None),
            SecondaryContrast::Standard,
            Some(40),
            0.0,
        );
        let custom_70 = ThemeColors::from_palette_with_options(
            ThemeId::Daylight.palette(OpacityPreset::Dark, None),
            SecondaryContrast::Standard,
            Some(70),
            10.0,
        );
        let custom_100 = ThemeColors::from_palette_with_options(
            ThemeId::Daylight.palette(OpacityPreset::Dark, None),
            SecondaryContrast::Standard,
            Some(100),
            24.0,
        );
        assert!((custom_40.card_fill.a - 0.72).abs() < 0.01);
        assert!(custom_70.card_fill.a > custom_40.card_fill.a);
        assert!((custom_100.card_fill.a - 1.0).abs() < 0.01);
        assert!(custom_40.card_stroke.a > custom_100.card_stroke.a);
        assert!(custom_40.secondary.a > dark_preset.secondary.a);
        assert!(custom_40.muted.a > dark_preset.muted.a);
        assert_eq!(custom_40.inner_radius(8.0, 12.0), 0.0);
        assert!((custom_70.inner_radius(8.0, 12.0) - 8.0).abs() < 1e-4);
        assert!((custom_100.inner_radius(8.0, 12.0) - 12.0).abs() < 1e-4);
    }

    #[test]
    fn tooltip_wraps_long_lines_ipv6_and_keeps_short_lines() {
        let audio_tip = "Output: Headphones (CX31993+MAX97220 HiFiAudio)\nClick: switch output device\nMiddle-click: mute / unmute";
        let wrapped = wrap_tooltip_lines(audio_tip, TOOLTIP_MAX_LINE_CHARS);
        assert_eq!(
            wrapped,
            vec![
                "Output: Headphones (CX31993+MAX97220",
                "HiFiAudio)",
                "Click: switch output device",
                "Middle-click: mute / unmute",
            ]
        );
        assert!(wrapped.iter().all(|l| l.chars().count() <= TOOLTIP_MAX_LINE_CHARS));

        let ipv6_short_indented = "Active DNS:\n  2606:4700:4700::1111\n  2001:4860:4860:0000:0000:0000:0000:8888";
        let ipv6_wrapped = wrap_tooltip_lines(ipv6_short_indented, TOOLTIP_MAX_LINE_CHARS);
        assert_eq!(
            ipv6_wrapped,
            vec![
                "Active DNS:",
                "  2606:4700:4700::1111",
                "  2001:4860:4860:0000:0000:0000:0000:8888",
            ]
        );

        let ipv6_unbroken = "DNS: 2001:0db8:85a3:0000:0000:8a2e:0370:7334,2606:4700:4700:0000:0000:0000:0000:1111";
        let broken = wrap_tooltip_lines(ipv6_unbroken, TOOLTIP_MAX_LINE_CHARS);
        assert_eq!(broken.len(), 3);
        assert_eq!(broken[0], "DNS:");
        assert!(broken.iter().all(|l| l.chars().count() <= TOOLTIP_MAX_LINE_CHARS));
        assert_eq!(
            format!("{}{}", broken[1], broken[2]),
            "2001:0db8:85a3:0000:0000:8a2e:0370:7334,2606:4700:4700:0000:0000:0000:0000:1111"
        );

        assert_eq!(
            wrap_tooltip_lines("Open This PC", TOOLTIP_MAX_LINE_CHARS),
            vec!["Open This PC"]
        );
        assert_eq!(
            wrap_tooltip_lines("Line 1\n\nLine 3", TOOLTIP_MAX_LINE_CHARS),
            vec!["Line 1", "", "Line 3"]
        );
    }

    #[test]
    fn disk_size_usage_and_rate_honor_binary_vs_decimal_units() {
        // Windows Explorer convention (`binary = true`, 1024^n) vs SI decimal (`binary = false`, 1000^n).
        let free_bytes: u64 = 272_086_178_202; // ~253.4 GiB
        assert_eq!(format_disk_size(free_bytes, true), "253.4 GB");
        assert_eq!(format_disk_size(free_bytes, false), "272.1 GB");

        // TB boundaries (`1024^4` vs `1000^4`).
        assert_eq!(format_disk_size(1_099_511_627_776, true), "1.00 TB");
        assert_eq!(format_disk_size(1_099_511_627_776, false), "1.10 TB");
        assert_eq!(format_disk_size(1_000_000_000_000, true), "931.3 GB");
        assert_eq!(format_disk_size(1_000_000_000_000, false), "1.00 TB");

        // Quantization matches displayed tier & rounded digits.
        assert_eq!(quantize_disk_size(free_bytes, true), (0, 2534));
        assert_eq!(quantize_disk_size(free_bytes, false), (0, 2721));
        assert_eq!(quantize_disk_size(1_099_511_627_776, true), (1, 100));
        assert_eq!(quantize_disk_size(1_000_000_000_000, true), (0, 9313));
        assert_eq!(quantize_disk_size(1_000_000_000_000, false), (1, 100));

        // Written S/D & cumulative usage honor `binary` consistently.
        assert_eq!(format_usage_bytes(free_bytes, true), "253.40 GB");
        assert_eq!(format_usage_bytes(free_bytes, false), "272.09 GB");
        assert_eq!(format_usage_bytes(1_073_741_824, true), "1.00 GB");
        assert_eq!(format_usage_bytes(1_073_741_824, false), "1.07 GB");
        assert_eq!(format_usage_bytes(500 * 1_048_576, true), "500.0 MB");
        assert_eq!(format_usage_bytes(500 * 1_048_576, false), "524.3 MB");
        assert_eq!(format_usage_bytes(512, true), "< 1 KB");
        assert_eq!(format_usage_bytes(0, true), "0.0 MB");

        // Throughput rates honor `binary` (`1024^n` vs `1000^n`).
        assert_eq!(format_rate_bps(1_073_741_824.0, true), "1.0 GB/s");
        assert_eq!(format_rate_bps(1_073_741_824.0, false), "1.1 GB/s");
        assert_eq!(format_rate_bps(500.0 * 1_048_576.0, true), "500.0 MB/s");
        assert_eq!(format_rate_bps(500.0 * 1_048_576.0, false), "524.3 MB/s");
        assert_eq!(format_rate_bps(2048.0, true), "2.0 KB/s");
        assert_eq!(format_rate_bps(2048.0, false), "2.0 kB/s");
    }
}

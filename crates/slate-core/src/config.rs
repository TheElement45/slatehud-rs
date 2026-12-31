//! Hot-reloadable `config.toml` schema, defaults, and all 9 SlateHUD theme palettes.

use std::collections::VecDeque;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::SystemTime;

use anyhow::{Context as _, Result};
use serde::{Deserialize, Serialize};

use crate::hotkey::{HotkeyAction, normalize_hotkey_string, parse_hotkey};

/// Bounded ring buffer storing sparkline history samples (e.g. 60 samples for CPU/GPU/Net).
#[derive(Debug, Clone)]
pub struct HistoryRing {
    buf: VecDeque<f32>,
    capacity: usize,
}

impl HistoryRing {
    pub const DEFAULT_CAPACITY: usize = 60;

    pub fn new(capacity: usize) -> Self {
        let cap = capacity.max(2);
        Self {
            buf: VecDeque::with_capacity(cap),
            capacity: cap,
        }
    }

    pub fn push(&mut self, value: f32) {
        let sanitized = if value.is_finite() { value } else { 0.0 };
        if self.buf.len() >= self.capacity {
            self.buf.pop_front();
        }
        self.buf.push_back(sanitized);
    }

    pub fn len(&self) -> usize {
        self.buf.len()
    }

    pub fn is_empty(&self) -> bool {
        self.buf.is_empty()
    }

    pub fn capacity(&self) -> usize {
        self.capacity
    }

    pub fn iter(&self) -> impl Iterator<Item = f32> + '_ {
        self.buf.iter().copied()
    }

    pub fn max_value(&self) -> f32 {
        self.buf
            .iter()
            .copied()
            .fold(0.0f32, f32::max)
    }

    pub fn clear(&mut self) {
        self.buf.clear();
    }
}

impl Default for HistoryRing {
    fn default() -> Self {
        Self::new(Self::DEFAULT_CAPACITY)
    }
}

/// Pure RGBA color (0..=255 per channel).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Rgba {
    pub r: u8,
    pub g: u8,
    pub b: u8,
    pub a: u8,
}

impl Rgba {
    pub const fn new(r: u8, g: u8, b: u8, a: u8) -> Self {
        Self { r, g, b, a }
    }

    pub const fn with_alpha(self, a: u8) -> Self {
        Self { a, ..self }
    }
}

/// Visualizer gradient stop (`position` in `0.0..=1.0`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct GradientStop {
    pub position: f32,
    pub color: Rgba,
}

impl GradientStop {
    pub const fn new(position: f32, color: Rgba) -> Self {
        Self { position, color }
    }
}

/// Suite UI scale presets.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UiScale {
    Compact,
    #[default]
    Readable,
}

impl UiScale {
    pub const fn factor(self) -> f32 {
        match self {
            Self::Compact => 1.0,
            Self::Readable => 1.125,
        }
    }
}

/// Pure `gpui` surface alpha presets (no DWM acrylic/blur).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OpacityPreset {
    #[default]
    Dark,
    Translucent,
    Glass,
}

impl OpacityPreset {
    pub const fn card_alpha(self) -> u8 {
        match self {
            Self::Dark => 180,
            Self::Translucent => 110,
            Self::Glass => 85,
        }
    }
}

/// Multi-monitor placement mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LayoutPlacement {
    #[default]
    Auto,
    External,
    Laptop,
    Specific,
}

/// Telemetry stat card presentation style.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StatCardStyle {
    #[default]
    Modern,
    Classic,
}

/// Preferred external sensor provider resolution mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SensorProvider {
    #[default]
    Auto,
    #[serde(alias = "HWiNFO", alias = "hwinfo")]
    HwInfo,
    #[serde(alias = "Afterburner", alias = "ab", alias = "mahm")]
    Afterburner,
    #[serde(alias = "LHM", alias = "lhm")]
    Lhm,
    #[serde(alias = "NVML", alias = "nvml")]
    Nvml,
}

impl SensorProvider {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "Auto",
            Self::HwInfo => "HWiNFO",
            Self::Afterburner => "Afterburner",
            Self::Lhm => "LHM",
            Self::Nvml => "NVML",
        }
    }
}

/// Network throughput bar scaling mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TrafficScale {
    #[default]
    Auto,
    Fixed,
}

/// Disk capacity readout format.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DiskDisplayMode {
    #[default]
    PercentAndFree,
    FreeOnly,
}

/// Secondary/muted text contrast boost level for widget cards.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SecondaryContrast {
    #[default]
    Standard,
    High,
    Max,
}

impl SecondaryContrast {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Standard => "Standard",
            Self::High => "High",
            Self::Max => "Max",
        }
    }
}

/// Visualizer bar rendering style.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VisualizerStyle {
    #[default]
    ClassicBars,
    PeakCaps,
    Mirrored,
    MinimalDots,
}

impl VisualizerStyle {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ClassicBars => "Classic",
            Self::PeakCaps => "Peak Caps",
            Self::Mirrored => "Mirrored",
            Self::MinimalDots => "Dots",
        }
    }
}

/// Visualizer spectrum and peak-cap decay speed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VisualizerDecay {
    Fast,
    #[default]
    Balanced,
    Smooth,
}

impl VisualizerDecay {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Fast => "Fast",
            Self::Balanced => "Balanced",
            Self::Smooth => "Smooth",
        }
    }

    /// Smoothing factor used per FFT hop in `SpectrumAnalyzer`.
    pub const fn analyzer_decay(self) -> f32 {
        match self {
            Self::Fast => 0.38,
            Self::Balanced => 0.24,
            Self::Smooth => 0.14,
        }
    }

    /// Normalized height/sec falloff rate for floating peak caps.
    pub const fn peak_fall_per_sec(self) -> f32 {
        match self {
            Self::Fast => 1.35,
            Self::Balanced => 0.72,
            Self::Smooth => 0.38,
        }
    }

    /// Brief hold duration (seconds) before a peak cap begins falling.
    pub const fn peak_hold_secs(self) -> f32 {
        match self {
            Self::Fast => 0.08,
            Self::Balanced => 0.16,
            Self::Smooth => 0.26,
        }
    }
}

/// One-click starter presets offered at the top of Settings -> Appearance.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QuickPreset {
    SlateDefault,
    Minimal,
    HighReadability,
}

impl QuickPreset {
    pub const ALL: &[Self] = &[
        Self::SlateDefault,
        Self::Minimal,
        Self::HighReadability,
    ];

    pub const fn label(self) -> &'static str {
        match self {
            Self::SlateDefault => "Slate Default",
            Self::Minimal => "Minimal",
            Self::HighReadability => "High Readability",
        }
    }

    pub const fn tooltip(self) -> &'static str {
        match self {
            Self::SlateDefault => {
                "Amber theme, Translucent surface, 10 px corners, Readable scale, Modern style, 100% text, Standard contrast, animations & tabular numbers on, Classic visualizer."
            }
            Self::Minimal => {
                "Monochrome Stealth theme, Glass surface, 8 px corners, Compact scale, Modern style, 95% text, Standard contrast, Dots visualizer, auto-hide on silence."
            }
            Self::HighReadability => {
                "Keeps your current theme. Dark surface, 10 px corners, Readable scale, Modern style, 115% text, Max secondary contrast, tabular numbers & warning colors on."
            }
        }
    }
}

/// Disk throughput bar scale.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DiskIoScale {
    #[default]
    Log,
    Linear,
}

/// All 9 SlateHUD theme palettes matching `@Resources/Themes/*.inc`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum ThemeId {
    #[default]
    Default,
    CatppuccinMocha,
    Cyberpunk,
    Daylight,
    GruvboxDark,
    Monochrome,
    NordFrost,
    TokyoNight,
    WindowsAccent,
}

impl ThemeId {
    pub const ALL: &[ThemeId] = &[
        Self::Default,
        Self::CatppuccinMocha,
        Self::Cyberpunk,
        Self::Daylight,
        Self::GruvboxDark,
        Self::Monochrome,
        Self::NordFrost,
        Self::TokyoNight,
        Self::WindowsAccent,
    ];

    pub const fn display_name(self) -> &'static str {
        match self {
            Self::Default => "Amber (Default)",
            Self::CatppuccinMocha => "Catppuccin Mocha",
            Self::Cyberpunk => "Cyberpunk",
            Self::Daylight => "Daylight",
            Self::GruvboxDark => "Gruvbox Dark",
            Self::Monochrome => "Monochrome Stealth",
            Self::NordFrost => "Nord Frost",
            Self::TokyoNight => "Tokyo Night",
            Self::WindowsAccent => "Windows Accent Sync",
        }
    }

    pub fn palette(self, opacity: OpacityPreset, windows_accent: Option<(u8, u8, u8)>) -> ThemePalette {
        let a = opacity.card_alpha();
        match self {
            Self::Default => ThemePalette {
                name: self.display_name(),
                accent: Rgba::new(245, 190, 45, 255),
                warn: Rgba::new(255, 128, 28, 255),
                crit: Rgba::new(255, 82, 98, 255),
                primary: Rgba::new(255, 255, 255, 255),
                secondary: Rgba::new(255, 250, 238, 205),
                muted: Rgba::new(255, 252, 240, 165),
                text: Rgba::new(255, 252, 244, 240),
                card_fill: Rgba::new(16, 15, 13, a),
                card_stroke: Rgba::new(255, 225, 155, 44),
                bar_back: Rgba::new(255, 235, 180, 50),
                history2: Rgba::new(130, 170, 255, 235),
                divider: Rgba::new(255, 235, 180, 24),
                pill: Rgba::new(255, 245, 220, 12),
                switch_fill: Rgba::new(255, 240, 200, 16),
                input_fill: Rgba::new(24, 22, 19, 255),
                cover_fill: Rgba::new(32, 29, 24, a),
                cover_note: Rgba::new(255, 240, 200, 65),
                checkbox_empty: Rgba::new(255, 240, 200, 75),
                visualizer_gradient: [
                    GradientStop::new(0.0, Rgba::new(255, 220, 95, 255)),
                    GradientStop::new(0.55, Rgba::new(240, 175, 15, 255)),
                    GradientStop::new(1.0, Rgba::new(215, 110, 10, 220)),
                ],
            },
            Self::CatppuccinMocha => ThemePalette {
                name: self.display_name(),
                accent: Rgba::new(203, 166, 247, 255),
                warn: Rgba::new(249, 226, 175, 255),
                crit: Rgba::new(243, 139, 168, 255),
                primary: Rgba::new(205, 214, 244, 255),
                secondary: Rgba::new(186, 194, 222, 225),
                muted: Rgba::new(166, 173, 200, 190),
                text: Rgba::new(205, 214, 244, 240),
                card_fill: Rgba::new(30, 30, 46, a),
                card_stroke: Rgba::new(203, 166, 247, 55),
                bar_back: Rgba::new(186, 194, 222, 48),
                history2: Rgba::new(116, 199, 236, 235),
                divider: Rgba::new(186, 194, 222, 28),
                pill: Rgba::new(186, 194, 222, 16),
                switch_fill: Rgba::new(186, 194, 222, 22),
                input_fill: Rgba::new(24, 24, 37, 255),
                cover_fill: Rgba::new(49, 50, 68, a),
                cover_note: Rgba::new(186, 194, 222, 75),
                checkbox_empty: Rgba::new(186, 194, 222, 80),
                visualizer_gradient: [
                    GradientStop::new(0.0, Rgba::new(116, 199, 236, 255)),
                    GradientStop::new(0.55, Rgba::new(203, 166, 247, 255)),
                    GradientStop::new(1.0, Rgba::new(243, 139, 168, 225)),
                ],
            },
            Self::Cyberpunk => ThemePalette {
                name: self.display_name(),
                accent: Rgba::new(0, 240, 255, 255),
                warn: Rgba::new(255, 190, 40, 255),
                crit: Rgba::new(255, 95, 120, 255),
                primary: Rgba::new(255, 255, 255, 255),
                secondary: Rgba::new(215, 245, 255, 215),
                muted: Rgba::new(155, 208, 232, 185),
                text: Rgba::new(240, 250, 255, 240),
                card_fill: Rgba::new(10, 12, 24, a),
                card_stroke: Rgba::new(0, 240, 255, 65),
                bar_back: Rgba::new(0, 240, 255, 50),
                history2: Rgba::new(255, 90, 200, 245),
                divider: Rgba::new(0, 240, 255, 30),
                pill: Rgba::new(0, 240, 255, 14),
                switch_fill: Rgba::new(0, 240, 255, 18),
                input_fill: Rgba::new(14, 18, 36, 255),
                cover_fill: Rgba::new(18, 22, 42, a),
                cover_note: Rgba::new(0, 240, 255, 75),
                checkbox_empty: Rgba::new(210, 245, 255, 75),
                visualizer_gradient: [
                    GradientStop::new(0.0, Rgba::new(0, 240, 255, 255)),
                    GradientStop::new(0.55, Rgba::new(180, 80, 255, 255)),
                    GradientStop::new(1.0, Rgba::new(255, 45, 160, 220)),
                ],
            },
            Self::Daylight => ThemePalette {
                name: self.display_name(),
                accent: Rgba::new(10, 82, 224, 255),
                warn: Rgba::new(160, 70, 5, 255),
                crit: Rgba::new(190, 24, 48, 255),
                primary: Rgba::new(20, 24, 34, 255),
                secondary: Rgba::new(45, 53, 68, 230),
                muted: Rgba::new(64, 74, 94, 225),
                text: Rgba::new(24, 30, 42, 245),
                card_fill: Rgba::new(244, 246, 250, a),
                card_stroke: Rgba::new(20, 28, 45, 38),
                bar_back: Rgba::new(20, 28, 45, 38),
                history2: Rgba::new(109, 40, 217, 240),
                divider: Rgba::new(20, 28, 45, 28),
                pill: Rgba::new(20, 28, 45, 14),
                switch_fill: Rgba::new(20, 28, 45, 22),
                input_fill: Rgba::new(255, 255, 255, 255),
                cover_fill: Rgba::new(226, 232, 240, a),
                cover_note: Rgba::new(30, 41, 59, 85),
                checkbox_empty: Rgba::new(30, 41, 59, 105),
                visualizer_gradient: [
                    GradientStop::new(0.0, Rgba::new(14, 116, 144, 255)),
                    GradientStop::new(0.55, Rgba::new(10, 82, 224, 255)),
                    GradientStop::new(1.0, Rgba::new(109, 40, 217, 225)),
                ],
            },
            Self::GruvboxDark => ThemePalette {
                name: self.display_name(),
                accent: Rgba::new(250, 189, 47, 255),
                warn: Rgba::new(254, 142, 30, 255),
                crit: Rgba::new(251, 73, 78, 255),
                primary: Rgba::new(235, 219, 178, 255),
                secondary: Rgba::new(213, 196, 161, 225),
                muted: Rgba::new(189, 174, 147, 195),
                text: Rgba::new(235, 219, 178, 240),
                card_fill: Rgba::new(29, 32, 33, a),
                card_stroke: Rgba::new(250, 189, 47, 50),
                bar_back: Rgba::new(235, 219, 178, 48),
                history2: Rgba::new(131, 165, 152, 235),
                divider: Rgba::new(235, 219, 178, 26),
                pill: Rgba::new(235, 219, 178, 14),
                switch_fill: Rgba::new(235, 219, 178, 20),
                input_fill: Rgba::new(40, 40, 40, 255),
                cover_fill: Rgba::new(50, 48, 47, a),
                cover_note: Rgba::new(213, 196, 161, 72),
                checkbox_empty: Rgba::new(213, 196, 161, 80),
                visualizer_gradient: [
                    GradientStop::new(0.0, Rgba::new(184, 187, 38, 255)),
                    GradientStop::new(0.55, Rgba::new(250, 189, 47, 255)),
                    GradientStop::new(1.0, Rgba::new(254, 128, 25, 225)),
                ],
            },
            Self::Monochrome => ThemePalette {
                name: self.display_name(),
                accent: Rgba::new(255, 255, 255, 255),
                warn: Rgba::new(235, 186, 78, 255),
                crit: Rgba::new(255, 105, 105, 255),
                primary: Rgba::new(216, 216, 222, 255),
                secondary: Rgba::new(196, 196, 204, 210),
                muted: Rgba::new(176, 176, 184, 185),
                text: Rgba::new(206, 206, 212, 245),
                card_fill: Rgba::new(8, 8, 10, a),
                card_stroke: Rgba::new(255, 255, 255, 48),
                bar_back: Rgba::new(255, 255, 255, 44),
                history2: Rgba::new(168, 168, 176, 225),
                divider: Rgba::new(255, 255, 255, 24),
                pill: Rgba::new(255, 255, 255, 12),
                switch_fill: Rgba::new(255, 255, 255, 16),
                input_fill: Rgba::new(18, 18, 22, 255),
                cover_fill: Rgba::new(22, 22, 26, a),
                cover_note: Rgba::new(255, 255, 255, 70),
                checkbox_empty: Rgba::new(216, 216, 222, 75),
                visualizer_gradient: [
                    GradientStop::new(0.0, Rgba::new(255, 255, 255, 255)),
                    GradientStop::new(0.5, Rgba::new(205, 205, 210, 230)),
                    GradientStop::new(1.0, Rgba::new(150, 150, 158, 195)),
                ],
            },
            Self::NordFrost => ThemePalette {
                name: self.display_name(),
                accent: Rgba::new(136, 192, 208, 255),
                warn: Rgba::new(235, 203, 139, 255),
                crit: Rgba::new(229, 120, 128, 255),
                primary: Rgba::new(236, 239, 244, 255),
                secondary: Rgba::new(216, 222, 233, 225),
                muted: Rgba::new(216, 222, 233, 165),
                text: Rgba::new(236, 239, 244, 235),
                card_fill: Rgba::new(46, 52, 64, a),
                card_stroke: Rgba::new(136, 192, 208, 65),
                bar_back: Rgba::new(216, 222, 233, 54),
                history2: Rgba::new(180, 142, 173, 235),
                divider: Rgba::new(216, 222, 233, 36),
                pill: Rgba::new(216, 222, 233, 22),
                switch_fill: Rgba::new(216, 222, 233, 26),
                input_fill: Rgba::new(59, 66, 82, 255),
                cover_fill: Rgba::new(59, 66, 82, a),
                cover_note: Rgba::new(216, 222, 233, 80),
                checkbox_empty: Rgba::new(216, 222, 233, 85),
                visualizer_gradient: [
                    GradientStop::new(0.0, Rgba::new(143, 188, 187, 255)),
                    GradientStop::new(0.45, Rgba::new(136, 192, 208, 255)),
                    GradientStop::new(1.0, Rgba::new(236, 239, 244, 255)),
                ],
            },
            Self::TokyoNight => ThemePalette {
                name: self.display_name(),
                accent: Rgba::new(187, 154, 247, 255),
                warn: Rgba::new(224, 175, 104, 255),
                crit: Rgba::new(247, 118, 142, 255),
                primary: Rgba::new(240, 242, 250, 255),
                secondary: Rgba::new(192, 202, 245, 215),
                muted: Rgba::new(169, 177, 214, 185),
                text: Rgba::new(240, 242, 250, 235),
                card_fill: Rgba::new(22, 24, 36, a),
                card_stroke: Rgba::new(187, 154, 247, 58),
                bar_back: Rgba::new(187, 154, 247, 56),
                history2: Rgba::new(125, 207, 255, 240),
                divider: Rgba::new(192, 202, 245, 26),
                pill: Rgba::new(192, 202, 245, 14),
                switch_fill: Rgba::new(192, 202, 245, 18),
                input_fill: Rgba::new(36, 40, 59, 255),
                cover_fill: Rgba::new(36, 40, 59, a),
                cover_note: Rgba::new(192, 202, 245, 75),
                checkbox_empty: Rgba::new(169, 177, 214, 80),
                visualizer_gradient: [
                    GradientStop::new(0.0, Rgba::new(125, 207, 255, 255)),
                    GradientStop::new(0.55, Rgba::new(187, 154, 247, 255)),
                    GradientStop::new(1.0, Rgba::new(247, 118, 142, 220)),
                ],
            },
            Self::WindowsAccent => {
                let (r, g, b) = windows_accent.unwrap_or((22, 153, 255));
                let tint = |base: u8, mix: f32, target: u8| -> u8 {
                    ((f32::from(base) * (1.0 - mix) + f32::from(target) * mix).round())
                        .clamp(0.0, 255.0) as u8
                };
                let light = Rgba::new(tint(r, 0.35, 255), tint(g, 0.35, 255), tint(b, 0.35, 255), 255);
                let soft = Rgba::new(tint(r, 0.6, 255), tint(g, 0.6, 255), tint(b, 0.6, 255), 255);
                let deep = Rgba::new(tint(r, 0.14, 0), tint(g, 0.14, 0), tint(b, 0.14, 0), 230);
                ThemePalette {
                    name: self.display_name(),
                    accent: Rgba::new(r, g, b, 255),
                    warn: Rgba::new(255, 190, 40, 255),
                    crit: Rgba::new(255, 95, 105, 255),
                    primary: Rgba::new(255, 255, 255, 255),
                    secondary: Rgba::new(245, 245, 248, 210),
                    muted: Rgba::new(255, 255, 255, 130),
                    text: Rgba::new(250, 250, 252, 240),
                    card_fill: Rgba::new(12, 16, 21, a),
                    card_stroke: light.with_alpha(58),
                    bar_back: soft.with_alpha(48),
                    history2: Rgba::new(161, 130, 245, 235),
                    divider: soft.with_alpha(28),
                    pill: soft.with_alpha(16),
                    switch_fill: soft.with_alpha(20),
                    input_fill: Rgba::new(22, 26, 33, 255),
                    cover_fill: Rgba::new(26, 32, 39, a),
                    cover_note: soft.with_alpha(75),
                    checkbox_empty: soft.with_alpha(75),
                    visualizer_gradient: [
                        GradientStop::new(0.0, light),
                        GradientStop::new(0.5, Rgba::new(r, g, b, 255)),
                        GradientStop::new(1.0, deep),
                    ],
                }
            }
        }
    }
}

/// Complete resolved color palette for a theme.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ThemePalette {
    pub name: &'static str,
    pub accent: Rgba,
    pub warn: Rgba,
    pub crit: Rgba,
    pub primary: Rgba,
    pub secondary: Rgba,
    pub muted: Rgba,
    pub text: Rgba,
    pub card_fill: Rgba,
    pub card_stroke: Rgba,
    pub bar_back: Rgba,
    pub history2: Rgba,
    pub divider: Rgba,
    pub pill: Rgba,
    pub switch_fill: Rgba,
    pub input_fill: Rgba,
    pub cover_fill: Rgba,
    pub cover_note: Rgba,
    pub checkbox_empty: Rgba,
    pub visualizer_gradient: [GradientStop; 3],
}

impl ThemePalette {
    /// Overrides `accent` and regenerates `visualizer_gradient` from `rgb`.
    pub fn with_accent_rgb(mut self, rgb: (u8, u8, u8)) -> Self {
        let (r, g, b) = rgb;
        let tint = |base: u8, mix: f32, target: u8| -> u8 {
            ((f32::from(base) * (1.0 - mix) + f32::from(target) * mix).round())
                .clamp(0.0, 255.0) as u8
        };
        let light = Rgba::new(tint(r, 0.35, 255), tint(g, 0.35, 255), tint(b, 0.35, 255), 255);
        let deep = Rgba::new(tint(r, 0.14, 0), tint(g, 0.14, 0), tint(b, 0.14, 0), 230);
        self.accent = Rgba::new(r, g, b, 255);
        self.visualizer_gradient = [
            GradientStop::new(0.0, light),
            GradientStop::new(0.5, self.accent),
            GradientStop::new(1.0, deep),
        ];
        self
    }
}

/// Parses `#RRGGBB` or `RRGGBB` (trimmed, case-insensitive) into `(r, g, b)`.
pub fn parse_accent_hex(raw: &str) -> std::result::Result<(u8, u8, u8), String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("Enter #RRGGBB".to_string());
    }
    let hex = trimmed.strip_prefix('#').unwrap_or(trimmed);
    if hex.len() != 6 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err("Use 6 hex digits (#RRGGBB)".to_string());
    }
    let r = u8::from_str_radix(&hex[0..2], 16).map_err(|_| "Invalid hex color".to_string())?;
    let g = u8::from_str_radix(&hex[2..4], 16).map_err(|_| "Invalid hex color".to_string())?;
    let b = u8::from_str_radix(&hex[4..6], 16).map_err(|_| "Invalid hex color".to_string())?;
    Ok((r, g, b))
}

/// Validates and normalizes `#RRGGBB` or `RRGGBB` into uppercase `#RRGGBB`.
pub fn normalize_accent_hex(raw: &str) -> Option<String> {
    let (r, g, b) = parse_accent_hex(raw).ok()?;
    Some(format!("#{r:02X}{g:02X}{b:02X}"))
}

pub const DEFAULT_CARD_CORNER_RADIUS: u8 = 10;
pub const MIN_CARD_OPACITY_PCT: u8 = 40;
pub const MAX_CARD_OPACITY_PCT: u8 = 100;
pub const MAX_CARD_CORNER_RADIUS: u8 = 24;
pub const MAX_PROFILES: usize = 8;
pub const MAX_PROFILE_NAME_LEN: usize = 24;
pub const DEFAULT_TELEMETRY_POLL_MS: u32 = 1000;
pub const MIN_TELEMETRY_POLL_MS: u32 = 500;
pub const MAX_TELEMETRY_POLL_MS: u32 = 5000;
pub const MIN_BATTERY_SLOW_POLL_MS: u32 = 3000;
pub const MAX_CONFIG_IMPORT_BYTES: u64 = 1024 * 1024; // 1 MiB
pub const SETTINGS_DEFAULT_WIDTH: u32 = 780;
pub const SETTINGS_DEFAULT_HEIGHT: u32 = 560;
pub const SETTINGS_MIN_WIDTH: u32 = 640;
pub const SETTINGS_MIN_HEIGHT: u32 = 440;
pub const SETTINGS_MAX_WIDTH: u32 = 5120;
pub const SETTINGS_MAX_HEIGHT: u32 = 2880;
pub const SETTINGS_WORK_AREA_MARGIN_W: f32 = 24.0;
pub const SETTINGS_WORK_AREA_MARGIN_H: f32 = 48.0;

/// Resolves the Settings window's logical client `(width, height)` for a target monitor
/// work area: falls back to `(SETTINGS_DEFAULT_WIDTH, SETTINGS_DEFAULT_HEIGHT)` when unset
/// (or zero), enforces `(SETTINGS_MIN_WIDTH, SETTINGS_MIN_HEIGHT)` and sane upper caps, and
/// clamps oversized saved dimensions to fit comfortably inside the target monitor's logical
/// work area when valid positive dimensions are provided.
pub fn resolve_settings_window_size(
    saved_w: Option<u32>,
    saved_h: Option<u32>,
    work_area_logical_w: f32,
    work_area_logical_h: f32,
) -> (f32, f32) {
    let raw_w = saved_w
        .filter(|&w| w > 0)
        .unwrap_or(SETTINGS_DEFAULT_WIDTH)
        .clamp(SETTINGS_MIN_WIDTH, SETTINGS_MAX_WIDTH) as f32;
    let raw_h = saved_h
        .filter(|&h| h > 0)
        .unwrap_or(SETTINGS_DEFAULT_HEIGHT)
        .clamp(SETTINGS_MIN_HEIGHT, SETTINGS_MAX_HEIGHT) as f32;

    let max_w = if work_area_logical_w.is_finite() && work_area_logical_w > 0.0 {
        (work_area_logical_w - SETTINGS_WORK_AREA_MARGIN_W)
            .min(SETTINGS_MAX_WIDTH as f32)
            .max(SETTINGS_MIN_WIDTH as f32)
    } else {
        SETTINGS_MAX_WIDTH as f32
    };
    let max_h = if work_area_logical_h.is_finite() && work_area_logical_h > 0.0 {
        (work_area_logical_h - SETTINGS_WORK_AREA_MARGIN_H)
            .min(SETTINGS_MAX_HEIGHT as f32)
            .max(SETTINGS_MIN_HEIGHT as f32)
    } else {
        SETTINGS_MAX_HEIGHT as f32
    };

    (
        raw_w.clamp(SETTINGS_MIN_WIDTH as f32, max_w),
        raw_h.clamp(SETTINGS_MIN_HEIGHT as f32, max_h),
    )
}

fn default_card_corner_radius() -> u8 {
    DEFAULT_CARD_CORNER_RADIUS
}

fn default_telemetry_poll_ms() -> u32 {
    DEFAULT_TELEMETRY_POLL_MS
}

fn default_daily_reset_hour() -> u8 {
    4
}

fn default_ping_host() -> String {
    "1.1.1.1".to_string()
}

fn default_lhm_endpoint() -> String {
    "http://127.0.0.1:8085/data.json".to_string()
}

fn default_disk_drives() -> Vec<String> {
    vec!["C".to_string(), "D".to_string(), "E".to_string()]
}

fn default_net_max_bps() -> u64 {
    125_000_000
}

fn default_disk_activity_max_bps() -> u64 {
    4_294_967_296
}

fn default_true() -> bool {
    true
}

fn default_game_favorite_limit() -> usize {
    8
}

fn default_text_scale() -> f32 {
    1.0
}

fn default_temp_warn_c() -> u32 {
    75
}

fn default_temp_crit_c() -> u32 {
    85
}

fn default_disk_warn_pct() -> u32 {
    85
}

fn default_disk_crit_pct() -> u32 {
    92
}

fn default_visualizer_bar_count() -> usize {
    36
}

fn default_visualizer_sensitivity() -> f32 {
    1.0
}

/// User-defined custom DNS entry persisted in `config.toml`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CustomDnsEntry {
    pub name: String,
    pub primary: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub secondary: Option<String>,
}

/// Parses `[label=]ip[,secondary_ip]` into a validated `CustomDnsEntry`.
pub fn parse_custom_dns_input(raw: &str) -> std::result::Result<CustomDnsEntry, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("Enter [label=]ip[,secondary_ip]".to_string());
    }
    let (label_opt, ips_part) = match trimmed.split_once('=') {
        Some((label, rest)) => (Some(label.trim()), rest.trim()),
        None => (None, trimmed),
    };
    let mut parts = ips_part.split(',').map(str::trim).filter(|s| !s.is_empty());
    let Some(p_raw) = parts.next() else {
        return Err("Missing primary DNS IP".to_string());
    };
    if p_raw.contains('%') {
        return Err("Zone suffix (%) is not allowed".to_string());
    }
    let p_ip: std::net::IpAddr = p_raw
        .parse()
        .map_err(|_| format!("Invalid primary IP: {p_raw}"))?;
    let secondary = match parts.next() {
        Some(s_raw) => {
            if s_raw.contains('%') {
                return Err("Zone suffix (%) is not allowed".to_string());
            }
            let s_ip: std::net::IpAddr = s_raw
                .parse()
                .map_err(|_| format!("Invalid secondary IP: {s_raw}"))?;
            if s_ip.is_ipv4() != p_ip.is_ipv4() {
                return Err("Primary and secondary DNS must share IP family".to_string());
            }
            Some(s_ip.to_string())
        }
        None => None,
    };
    if parts.next().is_some() {
        return Err("Use at most two comma-separated IPs".to_string());
    }
    let name = label_opt
        .filter(|l| !l.is_empty())
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| p_ip.to_string());
    Ok(CustomDnsEntry {
        name,
        primary: p_ip.to_string(),
        secondary,
    })
}

/// Shortcut discovery source mode for Apps Hub.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AppsSourceMode {
    #[default]
    Auto,
    StartMenu,
    AppsFolder,
    Both,
}

impl AppsSourceMode {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "Auto",
            Self::StartMenu => "Start Menu",
            Self::AppsFolder => "Apps Folder",
            Self::Both => "Both",
        }
    }
}

/// Release channel for automatic update checks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum UpdateChannel {
    #[default]
    #[serde(rename = "stable")]
    Stable,
    #[serde(rename = "prerelease")]
    PreRelease,
}

impl UpdateChannel {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Stable => "Stable",
            Self::PreRelease => "Pre-release",
        }
    }
}

/// Switchable workspace profile preset bundling card visibility, visuals, and target monitor.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ProfilePreset {
    pub name: String,
    #[serde(default = "default_true")]
    pub show_system: bool,
    #[serde(default = "default_true")]
    pub show_disks: bool,
    #[serde(default = "default_true")]
    pub show_network: bool,
    #[serde(default = "default_true")]
    pub show_battery: bool,
    #[serde(default = "default_true")]
    pub show_now_playing: bool,
    #[serde(default = "default_true")]
    pub show_visualizer: bool,
    #[serde(default = "default_true")]
    pub show_apps: bool,
    #[serde(default = "default_true")]
    pub show_games: bool,
    #[serde(default = "default_true")]
    pub show_notes: bool,
    #[serde(default)]
    pub visualizer_auto_hide: bool,
    pub theme: ThemeId,
    #[serde(default)]
    pub custom_accent_hex: Option<String>,
    #[serde(default = "default_card_corner_radius")]
    pub card_corner_radius: u8,
    pub opacity_preset: OpacityPreset,
    #[serde(default)]
    pub card_opacity_override: Option<u8>,
    pub layout_placement: LayoutPlacement,
    #[serde(default)]
    pub layout_target_id: String,
    #[serde(default)]
    pub layout_external_id: String,
    #[serde(default)]
    pub layout_laptop_id: String,
}

impl Default for ProfilePreset {
    fn default() -> Self {
        Self {
            name: String::new(),
            show_system: true,
            show_disks: true,
            show_network: true,
            show_battery: true,
            show_now_playing: true,
            show_visualizer: true,
            show_apps: true,
            show_games: true,
            show_notes: true,
            visualizer_auto_hide: false,
            theme: ThemeId::Default,
            custom_accent_hex: None,
            card_corner_radius: default_card_corner_radius(),
            opacity_preset: OpacityPreset::Dark,
            card_opacity_override: None,
            layout_placement: LayoutPlacement::Auto,
            layout_target_id: String::new(),
            layout_external_id: String::new(),
            layout_laptop_id: String::new(),
        }
    }
}

fn normalize_profile_name(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let clamped: String = trimmed.chars().take(MAX_PROFILE_NAME_LEN).collect();
    let final_name = clamped.trim_end().to_string();
    (!final_name.is_empty()).then_some(final_name)
}

impl ProfilePreset {
    /// Normalizes name, embedded accent/opacity/corner values, and monitor IDs.
    /// Returns `None` if the trimmed name is empty.
    pub fn normalized(mut self) -> Option<Self> {
        self.name = normalize_profile_name(&self.name)?;
        self.custom_accent_hex = self
            .custom_accent_hex
            .as_deref()
            .and_then(normalize_accent_hex);
        self.card_opacity_override = self
            .card_opacity_override
            .map(|pct| pct.clamp(MIN_CARD_OPACITY_PCT, MAX_CARD_OPACITY_PCT));
        self.card_corner_radius = self.card_corner_radius.min(MAX_CARD_CORNER_RADIUS);
        self.layout_target_id = self.layout_target_id.trim().to_string();
        self.layout_external_id = self.layout_external_id.trim().to_string();
        self.layout_laptop_id = self.layout_laptop_id.trim().to_string();
        Some(self)
    }
}

/// Default 3 starter workspace profiles (`Dev`, `Gaming`, `Minimal`).
pub fn default_starter_profiles() -> Vec<ProfilePreset> {
    vec![
        ProfilePreset {
            name: "Dev".to_string(),
            show_system: true,
            show_disks: true,
            show_network: true,
            show_battery: true,
            show_now_playing: false,
            show_visualizer: false,
            show_apps: true,
            show_games: false,
            show_notes: true,
            visualizer_auto_hide: false,
            theme: ThemeId::Default,
            opacity_preset: OpacityPreset::Dark,
            card_corner_radius: DEFAULT_CARD_CORNER_RADIUS,
            custom_accent_hex: None,
            card_opacity_override: None,
            layout_placement: LayoutPlacement::Auto,
            ..ProfilePreset::default()
        },
        ProfilePreset {
            name: "Gaming".to_string(),
            show_system: true,
            show_disks: false,
            show_network: true,
            show_battery: false,
            show_now_playing: true,
            show_visualizer: false,
            show_apps: false,
            show_games: true,
            show_notes: false,
            visualizer_auto_hide: false,
            theme: ThemeId::TokyoNight,
            opacity_preset: OpacityPreset::Dark,
            card_corner_radius: DEFAULT_CARD_CORNER_RADIUS,
            custom_accent_hex: None,
            card_opacity_override: None,
            layout_placement: LayoutPlacement::Auto,
            ..ProfilePreset::default()
        },
        ProfilePreset {
            name: "Minimal".to_string(),
            show_system: true,
            show_disks: false,
            show_network: false,
            show_battery: false,
            show_now_playing: true,
            show_visualizer: false,
            show_apps: false,
            show_games: false,
            show_notes: true,
            visualizer_auto_hide: false,
            theme: ThemeId::Monochrome,
            opacity_preset: OpacityPreset::Translucent,
            card_corner_radius: DEFAULT_CARD_CORNER_RADIUS,
            custom_accent_hex: None,
            card_opacity_override: None,
            layout_placement: LayoutPlacement::Auto,
            ..ProfilePreset::default()
        },
    ]
}

/// Root `config.toml` configuration for SlateHUD.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    // --- Suite settings ---
    pub ui_scale: UiScale,
    pub opacity_preset: OpacityPreset,
    pub layout_placement: LayoutPlacement,
    pub layout_wrap: bool,
    pub layout_move_on_maximized: bool,
    pub layout_external_id: String,
    pub layout_laptop_id: String,
    pub layout_target_id: String,
    pub stat_card_style: StatCardStyle,
    pub theme: ThemeId,
    pub ui_animations: bool,
    pub desktop_tidy: bool,
    #[serde(default = "default_true")]
    pub visualizer_battery_saver: bool,
    #[serde(default = "default_daily_reset_hour")]
    pub daily_reset_hour: u8,

    // --- Typography & contrast (v1.1) ---
    #[serde(default = "default_text_scale")]
    pub text_scale: f32,
    #[serde(default)]
    pub secondary_contrast: SecondaryContrast,
    #[serde(default = "default_true")]
    pub tabular_numbers: bool,

    // --- Visual customization (v1.2 Part 1) ---
    #[serde(default)]
    pub custom_accent_hex: Option<String>,
    #[serde(default)]
    pub card_opacity_override: Option<u8>,
    #[serde(default = "default_card_corner_radius")]
    pub card_corner_radius: u8,

    // --- Performance & power (v1.2 Part 2) ---
    #[serde(default = "default_telemetry_poll_ms")]
    pub telemetry_poll_ms: u32,
    #[serde(default)]
    pub slow_poll_on_battery: bool,

    // --- Global hotkeys (empty by default) ---
    #[serde(default)]
    pub hotkey_toggle_hud: String,
    #[serde(default)]
    pub hotkey_toggle_privacy: String,
    #[serde(default)]
    pub hotkey_reload_layout: String,
    #[serde(default)]
    pub hotkey_open_settings: String,
    #[serde(default)]
    pub hotkey_quick_note: String,
    #[serde(default)]
    pub hotkey_cycle_profile: String,
    #[serde(default)]
    pub active_profile: String,

    // --- Auto-updater (v1.6) ---
    #[serde(default = "default_true")]
    pub auto_update_enabled: bool,
    #[serde(default)]
    pub update_channel: UpdateChannel,

    // --- Settings window persistence ---
    #[serde(default)]
    pub settings_window_width: Option<u32>,
    #[serde(default)]
    pub settings_window_height: Option<u32>,
    #[serde(default)]
    pub settings_window_maximized: bool,

    // --- Per-card visibility & auto-hide (v1.1) ---
    #[serde(default = "default_true")]
    pub show_system: bool,
    #[serde(default = "default_true")]
    pub show_disks: bool,
    #[serde(default = "default_true")]
    pub show_network: bool,
    #[serde(default = "default_true")]
    pub show_battery: bool,
    #[serde(default = "default_true")]
    pub show_now_playing: bool,
    #[serde(default = "default_true")]
    pub show_visualizer: bool,
    #[serde(default = "default_true")]
    pub show_apps: bool,
    #[serde(default = "default_true")]
    pub show_games: bool,
    #[serde(default = "default_true")]
    pub show_notes: bool,
    #[serde(default)]
    pub visualizer_auto_hide: bool,

    // --- Thermal & storage warning colors (v1.1) ---
    #[serde(default = "default_true")]
    pub warning_colors_enabled: bool,
    #[serde(default = "default_temp_warn_c")]
    pub temp_warn_c: u32,
    #[serde(default = "default_temp_crit_c")]
    pub temp_crit_c: u32,
    #[serde(default = "default_disk_warn_pct")]
    pub disk_warn_pct: u32,
    #[serde(default = "default_disk_crit_pct")]
    pub disk_crit_pct: u32,

    // --- Streamer / privacy mode (v1.1) ---
    #[serde(default)]
    pub privacy_mode: bool,

    // --- Visualizer styles & tuning (v1.1) ---
    #[serde(default)]
    pub visualizer_style: VisualizerStyle,
    #[serde(default = "default_visualizer_bar_count")]
    pub visualizer_bar_count: usize,
    #[serde(default = "default_visualizer_sensitivity")]
    pub visualizer_sensitivity: f32,
    #[serde(default)]
    pub visualizer_decay: VisualizerDecay,

    // --- Interactive cards (Phase 5) ---
    pub media_compact_idle: bool,
    pub media_cover_accent: bool,
    pub media_launch_target: String,
    #[serde(default)]
    pub apps_source_mode: AppsSourceMode,
    #[serde(default = "default_true")]
    pub apps_include_store: bool,
    pub apps_auto_import: bool,
    #[serde(default = "default_game_favorite_limit")]
    pub game_favorite_limit: usize,
    pub games_folder: String,
    pub extra_games_folders: Vec<String>,
    pub games_excluded_drives: Vec<String>,
    pub xxmi_launcher: String,
    pub net_custom_dns: Vec<CustomDnsEntry>,

    // --- System / Network / Disks settings ---
    pub sys_history: bool,
    #[serde(default = "default_true")]
    pub sys_external_sensors_enabled: bool,
    pub sys_lhm_enabled: bool,
    pub sys_sensor_provider: SensorProvider,
    #[serde(default = "default_true")]
    pub sys_gpu_battery_saver: bool,
    #[serde(default = "default_lhm_endpoint")]
    pub lhm_endpoint: String,
    pub net_history: bool,
    /// Mandatory default: `false` (opt-in ICMP ping only).
    pub net_ping_enabled: bool,
    #[serde(default = "default_ping_host")]
    pub net_ping_host: String,
    pub net_ping_custom_host: String,
    pub net_traffic_scale: TrafficScale,
    #[serde(default = "default_net_max_bps")]
    pub net_max_download_bps: u64,
    #[serde(default = "default_net_max_bps")]
    pub net_max_upload_bps: u64,
    #[serde(default = "default_disk_drives")]
    pub disk_drives: Vec<String>,
    pub disk_display_mode: DiskDisplayMode,
    #[serde(default = "default_true")]
    pub disk_binary_units: bool,
    pub disk_io_scale: DiskIoScale,
    #[serde(default = "default_disk_activity_max_bps")]
    pub disk_activity_max_bps: u64,

    // Keep table-array fields last so `toml::to_string_pretty` emits all scalars first.
    #[serde(default = "default_starter_profiles")]
    pub profiles: Vec<ProfilePreset>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            ui_scale: UiScale::Readable,
            opacity_preset: OpacityPreset::Dark,
            layout_placement: LayoutPlacement::Auto,
            layout_wrap: false,
            layout_move_on_maximized: false,
            layout_external_id: String::new(),
            layout_laptop_id: String::new(),
            layout_target_id: String::new(),
            stat_card_style: StatCardStyle::Modern,
            theme: ThemeId::Default,
            ui_animations: false,
            desktop_tidy: false,
            visualizer_battery_saver: true,
            daily_reset_hour: 4,
            text_scale: default_text_scale(),
            secondary_contrast: SecondaryContrast::Standard,
            tabular_numbers: true,
            custom_accent_hex: None,
            card_opacity_override: None,
            card_corner_radius: default_card_corner_radius(),
            telemetry_poll_ms: DEFAULT_TELEMETRY_POLL_MS,
            slow_poll_on_battery: false,
            hotkey_toggle_hud: String::new(),
            hotkey_toggle_privacy: String::new(),
            hotkey_reload_layout: String::new(),
            hotkey_open_settings: String::new(),
            hotkey_quick_note: String::new(),
            hotkey_cycle_profile: String::new(),
            active_profile: String::new(),
            auto_update_enabled: true,
            update_channel: UpdateChannel::Stable,
            settings_window_width: None,
            settings_window_height: None,
            settings_window_maximized: false,
            show_system: true,
            show_disks: true,
            show_network: true,
            show_battery: true,
            show_now_playing: true,
            show_visualizer: true,
            show_apps: true,
            show_games: true,
            show_notes: true,
            visualizer_auto_hide: false,
            warning_colors_enabled: true,
            temp_warn_c: default_temp_warn_c(),
            temp_crit_c: default_temp_crit_c(),
            disk_warn_pct: default_disk_warn_pct(),
            disk_crit_pct: default_disk_crit_pct(),
            privacy_mode: false,
            visualizer_style: VisualizerStyle::ClassicBars,
            visualizer_bar_count: default_visualizer_bar_count(),
            visualizer_sensitivity: default_visualizer_sensitivity(),
            visualizer_decay: VisualizerDecay::Balanced,
            media_compact_idle: false,
            media_cover_accent: false,
            media_launch_target: String::new(),
            apps_source_mode: AppsSourceMode::Auto,
            apps_include_store: true,
            apps_auto_import: false,
            game_favorite_limit: default_game_favorite_limit(),
            games_folder: String::new(),
            extra_games_folders: Vec::new(),
            games_excluded_drives: Vec::new(),
            xxmi_launcher: String::new(),
            net_custom_dns: Vec::new(),
            sys_history: false,
            sys_external_sensors_enabled: true,
            sys_lhm_enabled: false,
            sys_sensor_provider: SensorProvider::Auto,
            sys_gpu_battery_saver: true,
            lhm_endpoint: default_lhm_endpoint(),
            net_history: false,
            net_ping_enabled: false,
            net_ping_host: default_ping_host(),
            net_ping_custom_host: String::new(),
            net_traffic_scale: TrafficScale::Auto,
            net_max_download_bps: default_net_max_bps(),
            net_max_upload_bps: default_net_max_bps(),
            disk_drives: default_disk_drives(),
            disk_display_mode: DiskDisplayMode::PercentAndFree,
            disk_binary_units: true,
            disk_io_scale: DiskIoScale::Log,
            disk_activity_max_bps: default_disk_activity_max_bps(),
            profiles: default_starter_profiles(),
        }
    }
}

impl Config {
    /// Clamps numeric fields and normalizes optional endpoints/hosts/drives.
    pub fn normalized(mut self) -> Self {
        self.daily_reset_hour = self.daily_reset_hour.min(23);
        self.game_favorite_limit = self.game_favorite_limit.clamp(1, 12);
        let ts = if self.text_scale.is_finite() {
            self.text_scale
        } else {
            default_text_scale()
        };
        self.text_scale = ((ts.clamp(0.90, 1.20) * 20.0).round() / 20.0).clamp(0.90, 1.20);
        self.custom_accent_hex = self
            .custom_accent_hex
            .as_deref()
            .and_then(normalize_accent_hex);
        self.card_opacity_override = self
            .card_opacity_override
            .map(|pct| pct.clamp(MIN_CARD_OPACITY_PCT, MAX_CARD_OPACITY_PCT));
        self.card_corner_radius = self.card_corner_radius.min(MAX_CARD_CORNER_RADIUS);
        self.telemetry_poll_ms = self
            .telemetry_poll_ms
            .clamp(MIN_TELEMETRY_POLL_MS, MAX_TELEMETRY_POLL_MS);
        self.settings_window_width = self
            .settings_window_width
            .filter(|&w| w > 0)
            .map(|w| w.clamp(SETTINGS_MIN_WIDTH, SETTINGS_MAX_WIDTH));
        self.settings_window_height = self
            .settings_window_height
            .filter(|&h| h > 0)
            .map(|h| h.clamp(SETTINGS_MIN_HEIGHT, SETTINGS_MAX_HEIGHT));
        self.hotkey_toggle_hud = normalize_hotkey_string(&self.hotkey_toggle_hud);
        self.hotkey_toggle_privacy = normalize_hotkey_string(&self.hotkey_toggle_privacy);
        self.hotkey_reload_layout = normalize_hotkey_string(&self.hotkey_reload_layout);
        self.hotkey_open_settings = normalize_hotkey_string(&self.hotkey_open_settings);
        self.hotkey_quick_note = normalize_hotkey_string(&self.hotkey_quick_note);
        self.hotkey_cycle_profile = normalize_hotkey_string(&self.hotkey_cycle_profile);
        self.temp_warn_c = self.temp_warn_c.clamp(50, 95);
        self.temp_crit_c = self.temp_crit_c.clamp((self.temp_warn_c + 5).max(60), 105);
        self.disk_warn_pct = self.disk_warn_pct.clamp(60, 95);
        self.disk_crit_pct = self.disk_crit_pct.clamp((self.disk_warn_pct + 3).max(70), 99);
        self.visualizer_bar_count = match self.visualizer_bar_count {
            0..=30 => 24,
            31..=42 => 36,
            _ => 48,
        };
        let sens = if self.visualizer_sensitivity.is_finite() {
            self.visualizer_sensitivity
        } else {
            default_visualizer_sensitivity()
        };
        self.visualizer_sensitivity = ((sens.clamp(0.5, 2.0) * 4.0).round() / 4.0).clamp(0.5, 2.0);
        self.media_launch_target = self.media_launch_target.trim().to_string();
        self.games_folder = self.games_folder.trim().to_string();
        self.xxmi_launcher = self.xxmi_launcher.trim().to_string();
        self.net_custom_dns = self
            .net_custom_dns
            .into_iter()
            .filter_map(|entry| {
                let primary_raw = entry.primary.trim();
                if primary_raw.is_empty() || primary_raw.contains('%') {
                    return None;
                }
                let p_ip: std::net::IpAddr = primary_raw.parse().ok()?;
                let secondary = match entry
                    .secondary
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    Some(sec_raw) => {
                        if sec_raw.contains('%') {
                            return None;
                        }
                        let s_ip: std::net::IpAddr = sec_raw.parse().ok()?;
                        if s_ip.is_ipv4() != p_ip.is_ipv4() {
                            return None;
                        }
                        Some(s_ip.to_string())
                    }
                    None => None,
                };
                let name = {
                    let trimmed = entry.name.trim();
                    if trimmed.is_empty() {
                        p_ip.to_string()
                    } else {
                        trimmed.to_string()
                    }
                };
                Some(CustomDnsEntry {
                    name,
                    primary: p_ip.to_string(),
                    secondary,
                })
            })
            .collect();
        self.layout_external_id = self.layout_external_id.trim().to_string();
        self.layout_laptop_id = self.layout_laptop_id.trim().to_string();
        self.layout_target_id = self.layout_target_id.trim().to_string();
        self.net_ping_host = self.net_ping_host.trim().to_string();
        self.net_ping_custom_host = self.net_ping_custom_host.trim().to_string();
        if self.net_ping_host.is_empty()
            || (self.net_ping_host.eq_ignore_ascii_case("custom")
                && self.net_ping_custom_host.is_empty())
        {
            self.net_ping_host = default_ping_host();
        }
        self.lhm_endpoint = self.lhm_endpoint.trim().to_string();
        if self.lhm_endpoint.is_empty() {
            self.lhm_endpoint = default_lhm_endpoint();
        }
        if self.disk_activity_max_bps == 0 {
            self.disk_activity_max_bps = default_disk_activity_max_bps();
        }
        let mut normalized_drives = Vec::new();
        for raw in self.disk_drives {
            let trimmed = raw
                .trim()
                .trim_end_matches(['\\', '/'])
                .trim_end_matches(':')
                .to_ascii_uppercase();
            if trimmed.len() == 1
                && trimmed.as_bytes()[0].is_ascii_alphabetic()
                && !normalized_drives.iter().any(|d| d == &trimmed)
            {
                normalized_drives.push(trimmed);
            }
        }
        self.disk_drives = if normalized_drives.is_empty() {
            default_disk_drives()
        } else {
            normalized_drives
        };
        let mut seen_names: Vec<String> = Vec::with_capacity(MAX_PROFILES);
        let mut normalized_profiles: Vec<ProfilePreset> = Vec::with_capacity(MAX_PROFILES);
        for profile in self.profiles {
            if normalized_profiles.len() >= MAX_PROFILES {
                break;
            }
            let Some(norm) = profile.normalized() else {
                continue;
            };
            let lower = norm.name.to_ascii_lowercase();
            if seen_names.iter().any(|n| n == &lower) {
                continue;
            }
            seen_names.push(lower);
            normalized_profiles.push(norm);
        }
        self.profiles = normalized_profiles;
        let active_trimmed = self.active_profile.trim();
        if active_trimmed.is_empty() {
            self.active_profile.clear();
        } else if let Some(matched) = self
            .profiles
            .iter()
            .find(|p| p.name.eq_ignore_ascii_case(active_trimmed))
        {
            self.active_profile = matched.name.clone();
        } else {
            self.active_profile.clear();
        }
        self
    }

    /// Converts a clamped card opacity percentage (`40..=100`) to an alpha byte (`0..=255`).
    pub const fn opacity_pct_to_alpha(pct: u8) -> u8 {
        let clamped = if pct < MIN_CARD_OPACITY_PCT {
            MIN_CARD_OPACITY_PCT
        } else if pct > MAX_CARD_OPACITY_PCT {
            MAX_CARD_OPACITY_PCT
        } else {
            pct
        };
        ((clamped as u16 * 255 + 50) / 100) as u8
    }

    /// Parses `custom_accent_hex` if valid.
    pub fn custom_accent_rgb(&self) -> Option<(u8, u8, u8)> {
        self.custom_accent_hex
            .as_deref()
            .and_then(|s| parse_accent_hex(s).ok())
    }

    /// Effective card surface alpha (`0..=255`), honoring `card_opacity_override`
    /// or falling back to `opacity_preset.card_alpha()`.
    pub const fn effective_card_alpha(&self) -> u8 {
        match self.card_opacity_override {
            Some(pct) => Self::opacity_pct_to_alpha(pct),
            None => self.opacity_preset.card_alpha(),
        }
    }

    /// Effective card opacity percentage (`0..=100`) for display in Settings.
    pub const fn effective_card_opacity_pct(&self) -> u8 {
        match self.card_opacity_override {
            Some(pct) => {
                if pct < MIN_CARD_OPACITY_PCT {
                    MIN_CARD_OPACITY_PCT
                } else if pct > MAX_CARD_OPACITY_PCT {
                    MAX_CARD_OPACITY_PCT
                } else {
                    pct
                }
            }
            None => match self.opacity_preset {
                OpacityPreset::Dark => 71,
                OpacityPreset::Translucent => 43,
                OpacityPreset::Glass => 33,
            },
        }
    }

    /// Resolves the active `ThemePalette`, applying `card_opacity_override` and
    /// `custom_accent_hex` (which overrides both base theme accent and `windows_accent`).
    pub fn resolved_palette(&self, windows_accent: Option<(u8, u8, u8)>) -> ThemePalette {
        let custom_rgb = self.custom_accent_rgb();
        let mut pal = self
            .theme
            .palette(self.opacity_preset, custom_rgb.or(windows_accent));
        if let Some(pct) = self.card_opacity_override {
            let alpha = Self::opacity_pct_to_alpha(pct);
            pal.card_fill = pal.card_fill.with_alpha(alpha);
            pal.cover_fill = pal.cover_fill.with_alpha(alpha);
        }
        if let Some(rgb) = custom_rgb {
            pal = pal.with_accent_rgb(rgb);
        }
        pal
    }

    /// Effective telemetry polling interval in milliseconds.
    ///
    /// When `slow_poll_on_battery` is enabled and running on battery, doubles
    /// `telemetry_poll_ms` and clamps to `3000..=5000` ms; otherwise clamps to
    /// `500..=5000` ms.
    pub const fn effective_telemetry_poll_ms(&self, on_battery: bool) -> u32 {
        if self.slow_poll_on_battery && on_battery {
            let doubled = self.telemetry_poll_ms.saturating_mul(2);
            if doubled < MIN_BATTERY_SLOW_POLL_MS {
                MIN_BATTERY_SLOW_POLL_MS
            } else if doubled > MAX_TELEMETRY_POLL_MS {
                MAX_TELEMETRY_POLL_MS
            } else {
                doubled
            }
        } else if self.telemetry_poll_ms < MIN_TELEMETRY_POLL_MS {
            MIN_TELEMETRY_POLL_MS
        } else if self.telemetry_poll_ms > MAX_TELEMETRY_POLL_MS {
            MAX_TELEMETRY_POLL_MS
        } else {
            self.telemetry_poll_ms
        }
    }

    /// Restores only Appearance fields to `Config::default()`.
    pub fn reset_appearance(&mut self) {
        let d = Self::default();
        self.theme = d.theme;
        self.opacity_preset = d.opacity_preset;
        self.ui_scale = d.ui_scale;
        self.stat_card_style = d.stat_card_style;
        self.ui_animations = d.ui_animations;
        self.text_scale = d.text_scale;
        self.secondary_contrast = d.secondary_contrast;
        self.tabular_numbers = d.tabular_numbers;
        self.custom_accent_hex = d.custom_accent_hex;
        self.card_opacity_override = d.card_opacity_override;
        self.card_corner_radius = d.card_corner_radius;
    }

    /// Restores only Layout & Display fields to `Config::default()`.
    pub fn reset_layout(&mut self) {
        let d = Self::default();
        self.layout_placement = d.layout_placement;
        self.layout_wrap = d.layout_wrap;
        self.layout_move_on_maximized = d.layout_move_on_maximized;
        self.layout_external_id = d.layout_external_id;
        self.layout_laptop_id = d.layout_laptop_id;
        self.layout_target_id = d.layout_target_id;
        self.show_system = d.show_system;
        self.show_disks = d.show_disks;
        self.show_network = d.show_network;
        self.show_battery = d.show_battery;
        self.show_now_playing = d.show_now_playing;
        self.show_visualizer = d.show_visualizer;
        self.show_apps = d.show_apps;
        self.show_games = d.show_games;
        self.show_notes = d.show_notes;
        self.visualizer_auto_hide = d.visualizer_auto_hide;
    }

    /// Restores only System & Disks fields to `Config::default()`.
    pub fn reset_system_disks(&mut self) {
        let d = Self::default();
        self.sys_sensor_provider = d.sys_sensor_provider;
        self.sys_external_sensors_enabled = d.sys_external_sensors_enabled;
        self.sys_lhm_enabled = d.sys_lhm_enabled;
        self.sys_gpu_battery_saver = d.sys_gpu_battery_saver;
        self.lhm_endpoint = d.lhm_endpoint;
        self.sys_history = d.sys_history;
        self.disk_drives = d.disk_drives;
        self.disk_binary_units = d.disk_binary_units;
        self.disk_display_mode = d.disk_display_mode;
        self.disk_io_scale = d.disk_io_scale;
        self.disk_activity_max_bps = d.disk_activity_max_bps;
        self.warning_colors_enabled = d.warning_colors_enabled;
        self.temp_warn_c = d.temp_warn_c;
        self.temp_crit_c = d.temp_crit_c;
        self.disk_warn_pct = d.disk_warn_pct;
        self.disk_crit_pct = d.disk_crit_pct;
    }

    /// Restores only Network & DNS fields to `Config::default()`.
    pub fn reset_network(&mut self) {
        let d = Self::default();
        self.net_traffic_scale = d.net_traffic_scale;
        self.net_max_download_bps = d.net_max_download_bps;
        self.net_max_upload_bps = d.net_max_upload_bps;
        self.net_history = d.net_history;
        self.net_ping_enabled = d.net_ping_enabled;
        self.net_ping_host = d.net_ping_host;
        self.net_ping_custom_host = d.net_ping_custom_host;
        self.net_custom_dns = d.net_custom_dns;
        self.privacy_mode = d.privacy_mode;
    }

    /// Restores only Media & Visualizer fields to `Config::default()`.
    pub fn reset_media_visualizer(&mut self) {
        let d = Self::default();
        self.media_compact_idle = d.media_compact_idle;
        self.media_cover_accent = d.media_cover_accent;
        self.media_launch_target = d.media_launch_target;
        self.visualizer_battery_saver = d.visualizer_battery_saver;
        self.visualizer_style = d.visualizer_style;
        self.visualizer_bar_count = d.visualizer_bar_count;
        self.visualizer_sensitivity = d.visualizer_sensitivity;
        self.visualizer_decay = d.visualizer_decay;
    }

    /// Restores only Apps, Games & Notes fields to `Config::default()`.
    pub fn reset_apps_games_notes(&mut self) {
        let d = Self::default();
        self.desktop_tidy = d.desktop_tidy;
        self.apps_source_mode = d.apps_source_mode;
        self.apps_include_store = d.apps_include_store;
        self.apps_auto_import = d.apps_auto_import;
        self.game_favorite_limit = d.game_favorite_limit;
        self.games_folder = d.games_folder;
        self.extra_games_folders = d.extra_games_folders;
        self.games_excluded_drives = d.games_excluded_drives;
        self.xxmi_launcher = d.xxmi_launcher;
        self.daily_reset_hour = d.daily_reset_hour;
    }

    /// Snapshots only the bundled profile fields of the current `Config` under `name`.
    /// Returns `None` if the trimmed name is empty.
    pub fn snapshot_current_as_profile(&self, name: &str) -> Option<ProfilePreset> {
        ProfilePreset {
            name: name.to_string(),
            show_system: self.show_system,
            show_disks: self.show_disks,
            show_network: self.show_network,
            show_battery: self.show_battery,
            show_now_playing: self.show_now_playing,
            show_visualizer: self.show_visualizer,
            show_apps: self.show_apps,
            show_games: self.show_games,
            show_notes: self.show_notes,
            visualizer_auto_hide: self.visualizer_auto_hide,
            theme: self.theme,
            custom_accent_hex: self.custom_accent_hex.clone(),
            card_corner_radius: self.card_corner_radius,
            opacity_preset: self.opacity_preset,
            card_opacity_override: self.card_opacity_override,
            layout_placement: self.layout_placement,
            layout_target_id: self.layout_target_id.clone(),
            layout_external_id: self.layout_external_id.clone(),
            layout_laptop_id: self.layout_laptop_id.clone(),
        }
        .normalized()
    }

    /// Returns whether all bundled profile fields in `self` match `profile`.
    pub fn matches_profile(&self, profile: &ProfilePreset) -> bool {
        let norm_accent = profile
            .custom_accent_hex
            .as_deref()
            .and_then(normalize_accent_hex);
        let self_accent = self
            .custom_accent_hex
            .as_deref()
            .and_then(normalize_accent_hex);
        let norm_opacity = profile
            .card_opacity_override
            .map(|pct| pct.clamp(MIN_CARD_OPACITY_PCT, MAX_CARD_OPACITY_PCT));
        let self_opacity = self
            .card_opacity_override
            .map(|pct| pct.clamp(MIN_CARD_OPACITY_PCT, MAX_CARD_OPACITY_PCT));
        self.show_system == profile.show_system
            && self.show_disks == profile.show_disks
            && self.show_network == profile.show_network
            && self.show_battery == profile.show_battery
            && self.show_now_playing == profile.show_now_playing
            && self.show_visualizer == profile.show_visualizer
            && self.show_apps == profile.show_apps
            && self.show_games == profile.show_games
            && self.show_notes == profile.show_notes
            && self.visualizer_auto_hide == profile.visualizer_auto_hide
            && self.theme == profile.theme
            && self_accent == norm_accent
            && self.card_corner_radius.min(MAX_CARD_CORNER_RADIUS)
                == profile.card_corner_radius.min(MAX_CARD_CORNER_RADIUS)
            && self.opacity_preset == profile.opacity_preset
            && self_opacity == norm_opacity
            && self.layout_placement == profile.layout_placement
            && self.layout_target_id.trim() == profile.layout_target_id.trim()
            && self.layout_external_id.trim() == profile.layout_external_id.trim()
            && self.layout_laptop_id.trim() == profile.layout_laptop_id.trim()
    }

    /// Clears `active_profile` if it no longer matches the active profile's bundled fields.
    pub fn sync_active_profile_match(&mut self) {
        let active = self.active_profile.trim();
        if active.is_empty() {
            self.active_profile.clear();
            return;
        }
        if let Some(matched) = self
            .profiles
            .iter()
            .find(|p| p.name.eq_ignore_ascii_case(active))
            && self.matches_profile(matched)
        {
            self.active_profile = matched.name.clone();
        } else {
            self.active_profile.clear();
        }
    }

    /// Applies a saved profile by case-insensitive name, updating only bundled profile fields.
    pub fn apply_profile(&mut self, name: &str) -> bool {
        let needle = name.trim();
        if needle.is_empty() {
            return false;
        }
        let Some(profile) = self
            .profiles
            .iter()
            .find(|p| p.name.eq_ignore_ascii_case(needle))
            .cloned()
            .and_then(ProfilePreset::normalized)
        else {
            return false;
        };
        self.show_system = profile.show_system;
        self.show_disks = profile.show_disks;
        self.show_network = profile.show_network;
        self.show_battery = profile.show_battery;
        self.show_now_playing = profile.show_now_playing;
        self.show_visualizer = profile.show_visualizer;
        self.show_apps = profile.show_apps;
        self.show_games = profile.show_games;
        self.show_notes = profile.show_notes;
        self.visualizer_auto_hide = profile.visualizer_auto_hide;
        self.theme = profile.theme;
        self.custom_accent_hex = profile.custom_accent_hex;
        self.card_corner_radius = profile.card_corner_radius;
        self.opacity_preset = profile.opacity_preset;
        self.card_opacity_override = profile.card_opacity_override;
        self.layout_placement = profile.layout_placement;
        self.layout_target_id = profile.layout_target_id;
        self.layout_external_id = profile.layout_external_id;
        self.layout_laptop_id = profile.layout_laptop_id;
        self.active_profile = profile.name;
        true
    }

    /// Cycles to the next saved profile (wrapping around, starting at index `0` when unmatched).
    pub fn cycle_next_profile(&mut self) -> Option<String> {
        if self.profiles.is_empty() {
            return None;
        }
        let next_idx = match self
            .profiles
            .iter()
            .position(|p| p.name.eq_ignore_ascii_case(self.active_profile.trim()))
        {
            Some(cur) => (cur + 1) % self.profiles.len(),
            None => 0,
        };
        let target_name = self.profiles[next_idx].name.clone();
        if self.apply_profile(&target_name) {
            Some(self.active_profile.clone())
        } else {
            None
        }
    }

    /// Updates an existing profile by case-insensitive name, or appends if under `MAX_PROFILES`.
    pub fn upsert_profile(&mut self, profile: ProfilePreset) -> bool {
        let Some(norm) = profile.normalized() else {
            return false;
        };
        if let Some(existing) = self
            .profiles
            .iter_mut()
            .find(|p| p.name.eq_ignore_ascii_case(&norm.name))
        {
            if self.active_profile.eq_ignore_ascii_case(&existing.name) {
                self.active_profile = norm.name.clone();
            }
            *existing = norm;
            true
        } else if self.profiles.len() < MAX_PROFILES {
            self.profiles.push(norm);
            true
        } else {
            false
        }
    }

    /// Removes a saved profile by case-insensitive name and clears `active_profile` if matched.
    pub fn delete_profile(&mut self, name: &str) -> bool {
        let needle = name.trim();
        if needle.is_empty() {
            return false;
        }
        let Some(pos) = self
            .profiles
            .iter()
            .position(|p| p.name.eq_ignore_ascii_case(needle))
        else {
            return false;
        };
        let removed = self.profiles.remove(pos);
        if self.active_profile.eq_ignore_ascii_case(&removed.name) {
            self.active_profile.clear();
        }
        true
    }

    /// Restores starter workspace profiles and clears `active_profile`.
    pub fn reset_profiles_to_defaults(&mut self) {
        self.profiles = default_starter_profiles();
        self.active_profile.clear();
    }

    /// Returns the configured raw hotkey binding string for `action`.
    pub fn hotkey_binding(&self, action: HotkeyAction) -> &str {
        match action {
            HotkeyAction::ToggleHud => &self.hotkey_toggle_hud,
            HotkeyAction::TogglePrivacy => &self.hotkey_toggle_privacy,
            HotkeyAction::ReloadLayout => &self.hotkey_reload_layout,
            HotkeyAction::OpenSettings => &self.hotkey_open_settings,
            HotkeyAction::QuickNote => &self.hotkey_quick_note,
            HotkeyAction::CycleProfile => &self.hotkey_cycle_profile,
        }
    }

    /// Sets the configured hotkey binding string for `action`.
    pub fn set_hotkey_binding(&mut self, action: HotkeyAction, value: String) {
        match action {
            HotkeyAction::ToggleHud => self.hotkey_toggle_hud = value,
            HotkeyAction::TogglePrivacy => self.hotkey_toggle_privacy = value,
            HotkeyAction::ReloadLayout => self.hotkey_reload_layout = value,
            HotkeyAction::OpenSettings => self.hotkey_open_settings = value,
            HotkeyAction::QuickNote => self.hotkey_quick_note = value,
            HotkeyAction::CycleProfile => self.hotkey_cycle_profile = value,
        }
    }

    /// Assigns `chord` to `action` and clears any other SlateHUD action that holds the same parsed chord.
    pub fn assign_hotkey_dedup(&mut self, action: HotkeyAction, chord: String) {
        let normalized = normalize_hotkey_string(&chord);
        if let Ok(Some(target_spec)) = parse_hotkey(&normalized) {
            for other in HotkeyAction::ALL {
                if other != action
                    && let Ok(Some(other_spec)) = parse_hotkey(self.hotkey_binding(other))
                    && other_spec == target_spec
                {
                    self.set_hotkey_binding(other, String::new());
                }
            }
        }
        self.set_hotkey_binding(action, normalized);
    }

    /// Restores only App & Startup performance/power, hotkey, updater, and profile store fields to `Config::default()`.
    pub fn reset_app(&mut self) {
        let d = Self::default();
        self.telemetry_poll_ms = d.telemetry_poll_ms;
        self.slow_poll_on_battery = d.slow_poll_on_battery;
        self.hotkey_toggle_hud = d.hotkey_toggle_hud;
        self.hotkey_toggle_privacy = d.hotkey_toggle_privacy;
        self.hotkey_reload_layout = d.hotkey_reload_layout;
        self.hotkey_open_settings = d.hotkey_open_settings;
        self.hotkey_quick_note = d.hotkey_quick_note;
        self.hotkey_cycle_profile = d.hotkey_cycle_profile;
        self.active_profile = d.active_profile;
        self.profiles = d.profiles;
        self.auto_update_enabled = d.auto_update_enabled;
        self.update_channel = d.update_channel;
        self.settings_window_width = d.settings_window_width;
        self.settings_window_height = d.settings_window_height;
        self.settings_window_maximized = d.settings_window_maximized;
    }

    /// Applies one of the quick starter presets without resetting unrelated preferences.
    pub fn apply_preset(&mut self, preset: QuickPreset) {
        match preset {
            QuickPreset::SlateDefault => {
                self.theme = ThemeId::Default;
                self.opacity_preset = OpacityPreset::Translucent;
                self.ui_scale = UiScale::Readable;
                self.stat_card_style = StatCardStyle::Modern;
                self.text_scale = 1.00;
                self.secondary_contrast = SecondaryContrast::Standard;
                self.ui_animations = true;
                self.tabular_numbers = true;
                self.custom_accent_hex = None;
                self.card_opacity_override = None;
                self.card_corner_radius = 10;
                self.visualizer_style = VisualizerStyle::ClassicBars;
                self.visualizer_auto_hide = false;
            }
            QuickPreset::Minimal => {
                self.theme = ThemeId::Monochrome;
                self.opacity_preset = OpacityPreset::Glass;
                self.ui_scale = UiScale::Compact;
                self.stat_card_style = StatCardStyle::Modern;
                self.text_scale = 0.95;
                self.secondary_contrast = SecondaryContrast::Standard;
                self.custom_accent_hex = None;
                self.card_opacity_override = None;
                self.card_corner_radius = 8;
                self.visualizer_style = VisualizerStyle::MinimalDots;
                self.visualizer_auto_hide = true;
            }
            QuickPreset::HighReadability => {
                // Intentionally preserves `self.theme`.
                self.opacity_preset = OpacityPreset::Dark;
                self.ui_scale = UiScale::Readable;
                self.stat_card_style = StatCardStyle::Modern;
                self.text_scale = 1.15;
                self.secondary_contrast = SecondaryContrast::Max;
                self.tabular_numbers = true;
                self.warning_colors_enabled = true;
                self.custom_accent_hex = None;
                self.card_opacity_override = None;
                self.card_corner_radius = 10;
            }
        }
    }

    /// Returns whether the current config matches all fields controlled by `preset`.
    pub fn matches_preset(&self, preset: QuickPreset) -> bool {
        match preset {
            QuickPreset::SlateDefault => {
                self.theme == ThemeId::Default
                    && self.opacity_preset == OpacityPreset::Translucent
                    && self.ui_scale == UiScale::Readable
                    && self.stat_card_style == StatCardStyle::Modern
                    && (self.text_scale - 1.00).abs() < 1e-4
                    && self.secondary_contrast == SecondaryContrast::Standard
                    && self.ui_animations
                    && self.tabular_numbers
                    && self.custom_accent_hex.is_none()
                    && self.card_opacity_override.is_none()
                    && self.card_corner_radius == 10
                    && self.visualizer_style == VisualizerStyle::ClassicBars
                    && !self.visualizer_auto_hide
            }
            QuickPreset::Minimal => {
                self.theme == ThemeId::Monochrome
                    && self.opacity_preset == OpacityPreset::Glass
                    && self.ui_scale == UiScale::Compact
                    && self.stat_card_style == StatCardStyle::Modern
                    && (self.text_scale - 0.95).abs() < 1e-4
                    && self.secondary_contrast == SecondaryContrast::Standard
                    && self.custom_accent_hex.is_none()
                    && self.card_opacity_override.is_none()
                    && self.card_corner_radius == 8
                    && self.visualizer_style == VisualizerStyle::MinimalDots
                    && self.visualizer_auto_hide
            }
            QuickPreset::HighReadability => {
                self.opacity_preset == OpacityPreset::Dark
                    && self.ui_scale == UiScale::Readable
                    && self.stat_card_style == StatCardStyle::Modern
                    && (self.text_scale - 1.15).abs() < 1e-4
                    && self.secondary_contrast == SecondaryContrast::Max
                    && self.tabular_numbers
                    && self.warning_colors_enabled
                    && self.custom_accent_hex.is_none()
                    && self.card_opacity_override.is_none()
                    && self.card_corner_radius == 10
            }
        }
    }

    /// Returns the next theme in `ThemeId::ALL` cycle order.
    pub fn next_theme(self_theme: ThemeId) -> ThemeId {
        let idx = ThemeId::ALL
            .iter()
            .position(|&t| t == self_theme)
            .unwrap_or(0);
        ThemeId::ALL[(idx + 1) % ThemeId::ALL.len()]
    }

    /// Returns the next sensor provider in cycle order: `Auto -> HwInfo -> Afterburner -> Lhm -> Nvml`.
    pub fn next_sensor_provider(current: SensorProvider) -> SensorProvider {
        match current {
            SensorProvider::Auto => SensorProvider::HwInfo,
            SensorProvider::HwInfo => SensorProvider::Afterburner,
            SensorProvider::Afterburner => SensorProvider::Lhm,
            SensorProvider::Lhm => SensorProvider::Nvml,
            SensorProvider::Nvml => SensorProvider::Auto,
        }
    }

    /// Returns true when local shared-memory sensor backends (HWiNFO / Afterburner)
    /// should be probed. Defaults to `true` so they work out of the box with zero config.
    pub fn external_sensors_enabled(&self) -> bool {
        self.sys_external_sensors_enabled
            || matches!(
                self.sys_sensor_provider,
                SensorProvider::HwInfo | SensorProvider::Afterburner
            )
    }

    /// Returns true when optional LibreHardwareMonitor HTTP loopback polling is enabled.
    pub fn lhm_http_enabled(&self) -> bool {
        self.sys_lhm_enabled || self.sys_sensor_provider == SensorProvider::Lhm
    }

    /// Returns the active ping target host, honoring `"custom"` selection when a custom host
    /// is configured without overriding explicit `"1.1.1.1"` / `"8.8.8.8"` selection.
    pub fn effective_ping_host(&self) -> &str {
        let host = self.net_ping_host.trim();
        let custom = self.net_ping_custom_host.trim();
        if host.eq_ignore_ascii_case("custom") {
            if !custom.is_empty() {
                custom
            } else {
                "1.1.1.1"
            }
        } else if !host.is_empty() {
            host
        } else if !custom.is_empty() {
            custom
        } else {
            "1.1.1.1"
        }
    }

    /// Rotates the active ping host cleanly through `"1.1.1.1" -> "8.8.8.8" -> custom -> "1.1.1.1"`
    /// without clearing `net_ping_custom_host` or getting stuck on it.
    pub fn cycle_ping_host(&mut self) {
        let custom = self.net_ping_custom_host.trim().to_string();
        let active = self.effective_ping_host().to_string();
        if active == "1.1.1.1" {
            self.net_ping_host = "8.8.8.8".to_string();
        } else if active == "8.8.8.8"
            && !custom.is_empty()
            && custom != "1.1.1.1"
            && custom != "8.8.8.8"
        {
            self.net_ping_host = custom;
        } else {
            self.net_ping_host = "1.1.1.1".to_string();
        }
    }

    /// Parses TOML text into a normalized `Config`.
    pub fn from_toml_str(input: &str) -> Result<Self> {
        let cfg: Self = toml::from_str(input).context("parsing config.toml")?;
        Ok(cfg.normalized())
    }

    /// Serializes `Config` to formatted TOML text.
    pub fn to_toml_string(&self) -> Result<String> {
        toml::to_string_pretty(self).context("serializing config.toml")
    }

    /// Serializes a normalized `Config` to pretty-printed JSON.
    pub fn to_json_string(&self) -> Result<String> {
        serde_json::to_string_pretty(&self.clone().normalized()).context("serializing config JSON")
    }

    /// Deserializes JSON bytes into a normalized `Config` without mutating any caller state.
    pub fn from_json_bytes(bytes: &[u8]) -> Result<Self> {
        let cfg: Self = serde_json::from_slice(bytes).context("parsing config JSON")?;
        Ok(cfg.normalized())
    }

    /// Atomically exports a normalized JSON backup of `Config` to `path`.
    pub fn export_json_atomic(&self, path: &Path) -> Result<()> {
        let json = self.to_json_string()?;
        write_bytes_atomic(path, json.as_bytes())
    }

    /// Reads and validates a JSON backup file (capped at `MAX_CONFIG_IMPORT_BYTES`) into a normalized `Config`.
    pub fn import_json_file(path: &Path) -> Result<Self> {
        use std::io::Read;
        let file = fs::File::open(path)
            .with_context(|| format!("opening {}", path.display()))?;
        if let Ok(meta) = file.metadata()
            && meta.len() > MAX_CONFIG_IMPORT_BYTES
        {
            anyhow::bail!(
                "config backup exceeds {} byte limit ({} bytes)",
                MAX_CONFIG_IMPORT_BYTES,
                meta.len()
            );
        }
        let mut bytes = Vec::new();
        file.take(MAX_CONFIG_IMPORT_BYTES + 1)
            .read_to_end(&mut bytes)
            .with_context(|| format!("reading {}", path.display()))?;
        if bytes.len() as u64 > MAX_CONFIG_IMPORT_BYTES {
            anyhow::bail!(
                "config backup exceeds {} byte limit",
                MAX_CONFIG_IMPORT_BYTES
            );
        }
        Self::from_json_bytes(&bytes)
    }

    /// Loads `config.toml` from `path`, returning `Config::default()` if the file does not exist.
    pub fn load_or_default(path: &Path) -> Result<Self> {
        if !path.exists() {
            return Ok(Self::default());
        }
        let text = fs::read_to_string(path)
            .with_context(|| format!("reading {}", path.display()))?;
        Self::from_toml_str(&text)
    }

    /// Atomically writes `config.toml` via temp file + rename.
    pub fn save_atomic(&self, path: &Path) -> Result<()> {
        let text = self.to_toml_string()?;
        write_bytes_atomic(path, text.as_bytes())
    }
}

/// Default `%LOCALAPPDATA%\SlateHUD\config.toml` path.
pub fn default_config_path() -> PathBuf {
    let base = std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."));
    base.join("SlateHUD").join("config.toml")
}

/// Default `%LOCALAPPDATA%\SlateHUD\Cache` directory.
pub fn default_cache_dir() -> PathBuf {
    let base = std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."));
    base.join("SlateHUD").join("Cache")
}

static ATOMIC_TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

fn atomic_temp_path(path: &Path) -> Result<PathBuf> {
    let file_name = path
        .file_name()
        .with_context(|| format!("atomic target path has no file name: {}", path.display()))?;
    let pid = std::process::id();
    let seq = ATOMIC_TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let mut tmp_name = file_name.to_os_string();
    tmp_name.push(format!(".{pid}.{seq}.tmp"));
    Ok(match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.join(tmp_name),
        _ => PathBuf::from(tmp_name),
    })
}

/// Writes bytes atomically using a unique sibling `.tmp` file + flush + rename.
pub fn write_bytes_atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)
            .with_context(|| format!("creating directory {}", parent.display()))?;
    }
    let tmp_path = atomic_temp_path(path)?;
    let write_res = (|| -> Result<()> {
        use std::io::Write;
        let mut file = fs::File::create(&tmp_path)
            .with_context(|| format!("creating temp file {}", tmp_path.display()))?;
        file.write_all(bytes)
            .with_context(|| format!("writing temp file {}", tmp_path.display()))?;
        file.sync_all()
            .with_context(|| format!("syncing temp file {}", tmp_path.display()))?;
        Ok(())
    })();
    if let Err(err) = write_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }
    if let Err(err) = fs::rename(&tmp_path, path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(err).with_context(|| {
            format!("renaming {} -> {}", tmp_path.display(), path.display())
        });
    }
    Ok(())
}

/// Hot-reloadable `config.toml` wrapper tracking file mtime & byte length.
#[derive(Debug)]
pub struct ConfigLoader {
    path: PathBuf,
    current: Config,
    last_stamp: Option<(Option<SystemTime>, u64)>,
}

impl ConfigLoader {
    pub fn new(path: PathBuf) -> Result<Self> {
        let last_stamp = stat_stamp(&path);
        let current = Config::load_or_default(&path)?;
        Ok(Self {
            path,
            current,
            last_stamp,
        })
    }

    pub fn config(&self) -> &Config {
        &self.current
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Checks whether `config.toml` changed on disk and reloads it if valid.
    /// Returns `Ok(true)` when a new config was loaded.
    pub fn reload_if_changed(&mut self) -> Result<bool> {
        let stamp = stat_stamp(&self.path);
        if stamp == self.last_stamp {
            return Ok(false);
        }
        let next = Config::load_or_default(&self.path)?;
        self.last_stamp = stamp;
        self.current = next;
        Ok(true)
    }
}

fn stat_stamp(path: &Path) -> Option<(Option<SystemTime>, u64)> {
    let meta = fs::metadata(path).ok()?;
    Some((meta.modified().ok(), meta.len()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_match_spec_especially_ping_disabled() {
        let cfg = Config::default();
        assert!(!cfg.net_ping_enabled);
        assert_eq!(cfg.net_ping_host, "1.1.1.1");
        assert_eq!(cfg.daily_reset_hour, 4);
        assert_eq!(cfg.ui_scale.factor(), 1.125);
        assert_eq!(UiScale::Compact.factor(), 1.0);
        assert_eq!(cfg.opacity_preset, OpacityPreset::Dark);
        assert_eq!(cfg.opacity_preset.card_alpha(), 180);
        assert_eq!(OpacityPreset::Translucent.card_alpha(), 110);
        assert_eq!(OpacityPreset::Glass.card_alpha(), 85);
        assert_eq!(cfg.layout_placement, LayoutPlacement::Auto);
        assert_eq!(cfg.stat_card_style, StatCardStyle::Modern);
        assert_eq!(cfg.sys_sensor_provider, SensorProvider::Auto);
        assert!(cfg.sys_external_sensors_enabled);
        assert!(cfg.external_sensors_enabled());
        assert!(!cfg.sys_lhm_enabled);
        assert!(!cfg.lhm_http_enabled());
        assert_eq!(cfg.disk_display_mode, DiskDisplayMode::PercentAndFree);
        assert!(cfg.disk_binary_units);
        assert_eq!(cfg.disk_io_scale, DiskIoScale::Log);
    }

    #[test]
    fn all_nine_themes_produce_palettes() {
        assert_eq!(ThemeId::ALL.len(), 9);
        for &id in ThemeId::ALL {
            let p = id.palette(OpacityPreset::Translucent, Some((40, 180, 220)));
            assert_eq!(p.card_fill.a, 110);
            assert!(!p.name.is_empty());
        }
        let wa = ThemeId::WindowsAccent.palette(OpacityPreset::Glass, Some((12, 34, 56)));
        assert_eq!(wa.accent, Rgba::new(12, 34, 56, 255));
        assert_eq!(wa.card_fill.a, 85);
    }

    #[test]
    fn toml_round_trip_and_clamping() {
        let toml_in = r#"
ui_scale = "compact"
opacity_preset = "glass"
theme = "TokyoNight"
daily_reset_hour = 99
sys_sensor_provider = "HWiNFO"
net_ping_host = ""
"#;
        let cfg = Config::from_toml_str(toml_in).unwrap();
        assert_eq!(cfg.ui_scale, UiScale::Compact);
        assert_eq!(cfg.opacity_preset, OpacityPreset::Glass);
        assert_eq!(cfg.theme, ThemeId::TokyoNight);
        assert_eq!(cfg.daily_reset_hour, 23);
        assert_eq!(cfg.sys_sensor_provider, SensorProvider::HwInfo);
        assert!(cfg.external_sensors_enabled());
        assert!(!cfg.lhm_http_enabled());
        assert!(!cfg.net_ping_enabled);
        assert_eq!(cfg.net_ping_host, "1.1.1.1");

        let serialized = cfg.to_toml_string().unwrap();
        let reparsed = Config::from_toml_str(&serialized).unwrap();
        assert_eq!(cfg, reparsed);
    }

    #[test]
    fn disk_drives_normalization_and_history_ring() {
        let cfg = Config::from_toml_str(r#"disk_drives = ["c:\\", "D:", "e", "C", "invalid", "  "]"#)
            .unwrap();
        assert_eq!(cfg.disk_drives, vec!["C", "D", "E"]);

        let mut ring = HistoryRing::new(3);
        assert!(ring.is_empty());
        ring.push(10.0);
        ring.push(20.0);
        ring.push(30.0);
        ring.push(40.0);
        assert_eq!(ring.len(), 3);
        let vals: Vec<f32> = ring.iter().collect();
        assert_eq!(vals, vec![20.0, 30.0, 40.0]);
        assert_eq!(ring.max_value(), 40.0);
    }

    #[test]
    fn custom_dns_input_validation_and_parsing() {
        let labeled = parse_custom_dns_input("NextDNS=45.90.28.0, 45.90.30.0").unwrap();
        assert_eq!(labeled.name, "NextDNS");
        assert_eq!(labeled.primary, "45.90.28.0");
        assert_eq!(labeled.secondary.as_deref(), Some("45.90.30.0"));

        let bare = parse_custom_dns_input("1.1.1.1").unwrap();
        assert_eq!(bare.name, "1.1.1.1");
        assert_eq!(bare.secondary, None);

        let v6 = parse_custom_dns_input("CFv6=2606:4700:4700::1111,2606:4700:4700::1001").unwrap();
        assert_eq!(v6.name, "CFv6");
        assert_eq!(v6.primary, "2606:4700:4700::1111");

        assert!(parse_custom_dns_input("").is_err());
        assert!(parse_custom_dns_input("bad=not_an_ip").is_err());
        assert!(parse_custom_dns_input("mix=1.1.1.1,2606:4700:4700::1111").is_err());
        assert!(parse_custom_dns_input("extra=1.1.1.1,1.0.0.1,8.8.8.8").is_err());
        assert!(parse_custom_dns_input("fe80::1%12").is_err());
    }

    #[test]
    fn v11_fields_default_cleanly_from_v10_toml_and_clamp() {
        let v10 = r#"
theme = "Daylight"
opacity_preset = "translucent"
"#;
        let cfg = Config::from_toml_str(v10).unwrap();
        assert_eq!(cfg.theme, ThemeId::Daylight);
        assert!((cfg.text_scale - 1.0).abs() < 1e-4);
        assert_eq!(cfg.secondary_contrast, SecondaryContrast::Standard);
        assert!(cfg.tabular_numbers);
        assert!(cfg.show_system && cfg.show_disks && cfg.show_network && cfg.show_battery);
        assert!(cfg.show_now_playing && cfg.show_visualizer && cfg.show_apps && cfg.show_games && cfg.show_notes);
        assert!(!cfg.visualizer_auto_hide);
        assert!(cfg.warning_colors_enabled);
        assert_eq!(cfg.temp_warn_c, 75);
        assert_eq!(cfg.temp_crit_c, 85);
        assert_eq!(cfg.disk_warn_pct, 85);
        assert_eq!(cfg.disk_crit_pct, 92);
        assert!(!cfg.privacy_mode);
        assert_eq!(cfg.visualizer_style, VisualizerStyle::ClassicBars);
        assert_eq!(cfg.visualizer_bar_count, 36);
        assert!((cfg.visualizer_sensitivity - 1.0).abs() < 1e-4);
        assert_eq!(cfg.visualizer_decay, VisualizerDecay::Balanced);

        let clamped = Config::from_toml_str(
            r#"
text_scale = 1.99
secondary_contrast = "max"
temp_warn_c = 90
temp_crit_c = 65
disk_warn_pct = 94
disk_crit_pct = 70
visualizer_style = "peak_caps"
visualizer_bar_count = 40
visualizer_sensitivity = 3.5
visualizer_decay = "smooth"
privacy_mode = true
"#,
        )
        .unwrap();
        assert!((clamped.text_scale - 1.20).abs() < 1e-4);
        assert_eq!(clamped.secondary_contrast, SecondaryContrast::Max);
        assert_eq!(clamped.temp_warn_c, 90);
        assert_eq!(clamped.temp_crit_c, 95);
        assert_eq!(clamped.disk_warn_pct, 94);
        assert_eq!(clamped.disk_crit_pct, 97);
        assert_eq!(clamped.visualizer_style, VisualizerStyle::PeakCaps);
        assert_eq!(clamped.visualizer_bar_count, 36);
        assert!((clamped.visualizer_sensitivity - 2.0).abs() < 1e-4);
        assert_eq!(clamped.visualizer_decay, VisualizerDecay::Smooth);
        assert!(clamped.privacy_mode);

        let round = Config::from_toml_str(&clamped.to_toml_string().unwrap()).unwrap();
        assert_eq!(clamped, round);
    }

    fn heavily_modified_config() -> Config {
        Config {
            // Appearance
            theme: ThemeId::Cyberpunk,
            opacity_preset: OpacityPreset::Glass,
            ui_scale: UiScale::Compact,
            stat_card_style: StatCardStyle::Classic,
            ui_animations: true,
            text_scale: 1.15,
            secondary_contrast: SecondaryContrast::Max,
            tabular_numbers: false,
            custom_accent_hex: Some("#33AAFF".to_string()),
            card_opacity_override: Some(62),
            card_corner_radius: 18,
            // Layout
            layout_placement: LayoutPlacement::Specific,
            layout_wrap: true,
            layout_move_on_maximized: true,
            layout_target_id: r"\\?\DISPLAY#DEL422B#5&1234&0&UID1#{e6f07b5f}".to_string(),
            show_system: false,
            show_disks: false,
            show_network: false,
            show_battery: false,
            show_now_playing: false,
            show_visualizer: false,
            show_apps: false,
            show_games: false,
            show_notes: false,
            visualizer_auto_hide: true,
            // System & Disks
            sys_sensor_provider: SensorProvider::Lhm,
            sys_external_sensors_enabled: false,
            sys_lhm_enabled: true,
            sys_history: true,
            disk_drives: vec!["C".to_string(), "F".to_string()],
            disk_binary_units: false,
            disk_display_mode: DiskDisplayMode::FreeOnly,
            disk_io_scale: DiskIoScale::Linear,
            warning_colors_enabled: false,
            temp_warn_c: 68,
            temp_crit_c: 91,
            disk_warn_pct: 77,
            disk_crit_pct: 95,
            // Network
            net_traffic_scale: TrafficScale::Fixed,
            net_history: true,
            net_ping_enabled: true,
            net_ping_host: "8.8.8.8".to_string(),
            net_ping_custom_host: "9.9.9.9".to_string(),
            net_custom_dns: vec![CustomDnsEntry {
                name: "TestDNS".to_string(),
                primary: "9.9.9.9".to_string(),
                secondary: Some("149.112.112.112".to_string()),
            }],
            privacy_mode: true,
            // Media & Visualizer
            media_compact_idle: true,
            media_cover_accent: true,
            media_launch_target: r"C:\Music\player.exe".to_string(),
            visualizer_battery_saver: false,
            visualizer_style: VisualizerStyle::Mirrored,
            visualizer_bar_count: 48,
            visualizer_sensitivity: 1.75,
            visualizer_decay: VisualizerDecay::Fast,
            // Apps, Games & Notes
            desktop_tidy: true,
            apps_source_mode: AppsSourceMode::Both,
            apps_include_store: false,
            apps_auto_import: true,
            game_favorite_limit: 4,
            games_folder: r"D:\Games".to_string(),
            extra_games_folders: vec![r"E:\ExtraGames".to_string()],
            games_excluded_drives: vec!["Z".to_string()],
            xxmi_launcher: r"D:\Tools\XXMI\XXMI Launcher.exe".to_string(),
            daily_reset_hour: 6,
            ..Config::default()
        }
    }

    #[test]
    fn section_resets_only_restore_their_own_fields() {
        let d = Config::default();

        let mut c = heavily_modified_config();
        c.reset_appearance();
        assert_eq!(c.theme, d.theme);
        assert_eq!(c.opacity_preset, d.opacity_preset);
        assert_eq!(c.ui_scale, d.ui_scale);
        assert_eq!(c.stat_card_style, d.stat_card_style);
        assert_eq!(c.ui_animations, d.ui_animations);
        assert!((c.text_scale - d.text_scale).abs() < 1e-4);
        assert_eq!(c.secondary_contrast, d.secondary_contrast);
        assert_eq!(c.tabular_numbers, d.tabular_numbers);
        assert_eq!(c.custom_accent_hex, d.custom_accent_hex);
        assert_eq!(c.card_opacity_override, d.card_opacity_override);
        assert_eq!(c.card_corner_radius, d.card_corner_radius);
        assert_eq!(c.layout_placement, LayoutPlacement::Specific);
        assert!(c.privacy_mode);
        assert_eq!(c.daily_reset_hour, 6);

        let mut c = heavily_modified_config();
        c.reset_layout();
        assert_eq!(c.layout_placement, d.layout_placement);
        assert_eq!(c.layout_wrap, d.layout_wrap);
        assert_eq!(c.layout_move_on_maximized, d.layout_move_on_maximized);
        assert_eq!(c.layout_target_id, d.layout_target_id);
        assert!(c.show_system && c.show_disks && c.show_network && c.show_battery);
        assert!(
            c.show_now_playing
                && c.show_visualizer
                && c.show_apps
                && c.show_games
                && c.show_notes
        );
        assert_eq!(c.visualizer_auto_hide, d.visualizer_auto_hide);
        assert_eq!(c.theme, ThemeId::Cyberpunk);
        assert!(c.sys_history);
        assert_eq!(c.visualizer_style, VisualizerStyle::Mirrored);

        let mut c = heavily_modified_config();
        c.reset_system_disks();
        assert_eq!(c.sys_sensor_provider, d.sys_sensor_provider);
        assert_eq!(c.sys_external_sensors_enabled, d.sys_external_sensors_enabled);
        assert_eq!(c.sys_lhm_enabled, d.sys_lhm_enabled);
        assert_eq!(c.sys_history, d.sys_history);
        assert_eq!(c.disk_drives, d.disk_drives);
        assert_eq!(c.disk_binary_units, d.disk_binary_units);
        assert_eq!(c.disk_display_mode, d.disk_display_mode);
        assert_eq!(c.disk_io_scale, d.disk_io_scale);
        assert_eq!(c.warning_colors_enabled, d.warning_colors_enabled);
        assert_eq!(c.temp_warn_c, d.temp_warn_c);
        assert_eq!(c.temp_crit_c, d.temp_crit_c);
        assert_eq!(c.disk_warn_pct, d.disk_warn_pct);
        assert_eq!(c.disk_crit_pct, d.disk_crit_pct);
        assert_eq!(c.theme, ThemeId::Cyberpunk);
        assert!(!c.show_system);
        assert!(c.net_ping_enabled);

        let mut c = heavily_modified_config();
        c.reset_network();
        assert_eq!(c.net_traffic_scale, d.net_traffic_scale);
        assert_eq!(c.net_history, d.net_history);
        assert_eq!(c.net_ping_enabled, d.net_ping_enabled);
        assert_eq!(c.net_ping_host, d.net_ping_host);
        assert_eq!(c.net_ping_custom_host, d.net_ping_custom_host);
        assert_eq!(c.net_custom_dns, d.net_custom_dns);
        assert_eq!(c.privacy_mode, d.privacy_mode);
        assert_eq!(c.disk_drives, vec!["C", "F"]);
        assert!(c.media_compact_idle);
        assert!(c.desktop_tidy);

        let mut c = heavily_modified_config();
        c.reset_media_visualizer();
        assert_eq!(c.media_compact_idle, d.media_compact_idle);
        assert_eq!(c.media_cover_accent, d.media_cover_accent);
        assert_eq!(c.media_launch_target, d.media_launch_target);
        assert_eq!(c.visualizer_battery_saver, d.visualizer_battery_saver);
        assert_eq!(c.visualizer_style, d.visualizer_style);
        assert_eq!(c.visualizer_bar_count, d.visualizer_bar_count);
        assert!((c.visualizer_sensitivity - d.visualizer_sensitivity).abs() < 1e-4);
        assert_eq!(c.visualizer_decay, d.visualizer_decay);
        assert!(c.visualizer_auto_hide);
        assert_eq!(c.theme, ThemeId::Cyberpunk);
        assert_eq!(c.game_favorite_limit, 4);

        let mut c = heavily_modified_config();
        c.reset_apps_games_notes();
        assert_eq!(c.desktop_tidy, d.desktop_tidy);
        assert_eq!(c.apps_source_mode, AppsSourceMode::Auto);
        assert_eq!(c.apps_include_store, d.apps_include_store);
        assert!(c.apps_include_store);
        assert_eq!(c.apps_auto_import, d.apps_auto_import);
        assert_eq!(c.game_favorite_limit, d.game_favorite_limit);
        assert_eq!(c.games_folder, d.games_folder);
        assert_eq!(c.extra_games_folders, d.extra_games_folders);
        assert_eq!(c.games_excluded_drives, d.games_excluded_drives);
        assert_eq!(c.xxmi_launcher, d.xxmi_launcher);
        assert_eq!(c.daily_reset_hour, d.daily_reset_hour);
        assert_eq!(c.theme, ThemeId::Cyberpunk);
        assert!(c.privacy_mode);
        assert_eq!(c.media_launch_target, r"C:\Music\player.exe");
    }

    #[test]
    fn quick_presets_apply_expected_values_and_preserve_theme_for_high_readability() {
        let mut c = heavily_modified_config();
        c.apply_preset(QuickPreset::SlateDefault);
        assert_eq!(c.theme, ThemeId::Default);
        assert_eq!(c.opacity_preset, OpacityPreset::Translucent);
        assert_eq!(c.ui_scale, UiScale::Readable);
        assert_eq!(c.stat_card_style, StatCardStyle::Modern);
        assert!((c.text_scale - 1.00).abs() < 1e-4);
        assert_eq!(c.secondary_contrast, SecondaryContrast::Standard);
        assert!(c.ui_animations);
        assert!(c.tabular_numbers);
        assert_eq!(c.custom_accent_hex, None);
        assert_eq!(c.card_opacity_override, None);
        assert_eq!(c.card_corner_radius, 10);
        assert_eq!(c.visualizer_style, VisualizerStyle::ClassicBars);
        assert!(!c.visualizer_auto_hide);
        assert!(c.matches_preset(QuickPreset::SlateDefault));
        assert!(!c.matches_preset(QuickPreset::Minimal));
        assert!(!c.matches_preset(QuickPreset::HighReadability));
        // Unrelated field stays untouched.
        assert_eq!(c.daily_reset_hour, 6);

        c.custom_accent_hex = Some("#112233".to_string());
        assert!(!c.matches_preset(QuickPreset::SlateDefault));
        c.card_opacity_override = Some(80);
        c.card_corner_radius = 20;
        c.apply_preset(QuickPreset::Minimal);
        assert_eq!(c.theme, ThemeId::Monochrome);
        assert_eq!(c.opacity_preset, OpacityPreset::Glass);
        assert_eq!(c.ui_scale, UiScale::Compact);
        assert_eq!(c.stat_card_style, StatCardStyle::Modern);
        assert!((c.text_scale - 0.95).abs() < 1e-4);
        assert_eq!(c.secondary_contrast, SecondaryContrast::Standard);
        assert_eq!(c.custom_accent_hex, None);
        assert_eq!(c.card_opacity_override, None);
        assert_eq!(c.card_corner_radius, 8);
        assert_eq!(c.visualizer_style, VisualizerStyle::MinimalDots);
        assert!(c.visualizer_auto_hide);
        assert!(c.matches_preset(QuickPreset::Minimal));
        assert_eq!(c.games_folder, r"D:\Games");

        c.theme = ThemeId::NordFrost;
        c.tabular_numbers = false;
        c.warning_colors_enabled = false;
        c.custom_accent_hex = Some("#AA00FF".to_string());
        c.card_opacity_override = Some(55);
        c.card_corner_radius = 2;
        c.apply_preset(QuickPreset::HighReadability);
        assert_eq!(c.theme, ThemeId::NordFrost);
        assert_eq!(c.opacity_preset, OpacityPreset::Dark);
        assert_eq!(c.ui_scale, UiScale::Readable);
        assert_eq!(c.stat_card_style, StatCardStyle::Modern);
        assert!((c.text_scale - 1.15).abs() < 1e-4);
        assert_eq!(c.secondary_contrast, SecondaryContrast::Max);
        assert!(c.tabular_numbers);
        assert!(c.warning_colors_enabled);
        assert_eq!(c.custom_accent_hex, None);
        assert_eq!(c.card_opacity_override, None);
        assert_eq!(c.card_corner_radius, 10);
        assert!(c.matches_preset(QuickPreset::HighReadability));
    }

    #[test]
    fn v12_part1_legacy_json_defaults_accent_hex_and_clamping() {
        // Legacy v1.1.2 JSON missing custom_accent_hex, card_opacity_override, card_corner_radius.
        let legacy_json = r#"{"theme":"TokyoNight","opacity_preset":"translucent","text_scale":1.05}"#;
        let parsed: Config = serde_json::from_str(legacy_json).unwrap();
        let cfg = parsed.normalized();
        assert_eq!(cfg.theme, ThemeId::TokyoNight);
        assert_eq!(cfg.custom_accent_hex, None);
        assert_eq!(cfg.card_opacity_override, None);
        assert_eq!(cfg.card_corner_radius, 10);
        assert_eq!(cfg.effective_card_alpha(), OpacityPreset::Translucent.card_alpha());

        // Accent hex parser & normalizer valid/invalid cases.
        assert_eq!(parse_accent_hex("#0a52e0"), Ok((10, 82, 224)));
        assert_eq!(parse_accent_hex("ff8800"), Ok((255, 136, 0)));
        assert_eq!(parse_accent_hex("  #Ab12Cd  "), Ok((0xAB, 0x12, 0xCD)));
        assert_eq!(normalize_accent_hex("  #0a52e0 "), Some("#0A52E0".to_string()));
        assert_eq!(normalize_accent_hex("ff8800"), Some("#FF8800".to_string()));
        assert!(parse_accent_hex("").is_err());
        assert!(parse_accent_hex("#fff").is_err());
        assert!(parse_accent_hex("#12345678").is_err());
        assert!(parse_accent_hex("##123456").is_err());
        assert!(parse_accent_hex("#12GG56").is_err());
        assert_eq!(normalize_accent_hex("not-a-hex"), None);

        // Clamping for card_opacity_override (40..=100) and card_corner_radius (0..=24).
        let low = Config {
            custom_accent_hex: Some("  00ffaa ".to_string()),
            card_opacity_override: Some(10),
            card_corner_radius: 0,
            ..Config::default()
        }
        .normalized();
        assert_eq!(low.custom_accent_hex.as_deref(), Some("#00FFAA"));
        assert_eq!(low.card_opacity_override, Some(40));
        assert_eq!(low.effective_card_alpha(), 102);
        assert_eq!(low.card_corner_radius, 0);

        let high = Config {
            custom_accent_hex: Some("invalid".to_string()),
            card_opacity_override: Some(150),
            card_corner_radius: 99,
            ..Config::default()
        }
        .normalized();
        assert_eq!(high.custom_accent_hex, None);
        assert_eq!(high.card_opacity_override, Some(100));
        assert_eq!(high.effective_card_alpha(), 255);
        assert_eq!(high.card_corner_radius, 24);

        // Custom accent overrides both base theme accent and WindowsAccent sync.
        let base_override = Config {
            theme: ThemeId::Default,
            custom_accent_hex: Some("#11CCEE".to_string()),
            card_opacity_override: Some(50),
            ..Config::default()
        }
        .resolved_palette(Some((255, 0, 0)));
        assert_eq!(base_override.accent, Rgba::new(0x11, 0xCC, 0xEE, 255));
        assert_eq!(base_override.card_fill.a, 128);

        let win_override = Config {
            theme: ThemeId::WindowsAccent,
            custom_accent_hex: Some("#22AA44".to_string()),
            ..Config::default()
        }
        .resolved_palette(Some((255, 0, 0)));
        assert_eq!(win_override.accent, Rgba::new(0x22, 0xAA, 0x44, 255));
        assert_eq!(win_override.visualizer_gradient[1].color, Rgba::new(0x22, 0xAA, 0x44, 255));
    }

    #[test]
    fn v12_part2_polling_defaults_clamping_battery_and_reset() {
        // Legacy v1.1.2 JSON missing telemetry_poll_ms and slow_poll_on_battery.
        let legacy_json = r#"{"theme":"Default","opacity_preset":"dark"}"#;
        let legacy = Config::from_json_bytes(legacy_json.as_bytes()).unwrap();
        assert_eq!(legacy.telemetry_poll_ms, 1000);
        assert!(!legacy.slow_poll_on_battery);
        assert_eq!(legacy.effective_telemetry_poll_ms(false), 1000);
        assert_eq!(legacy.effective_telemetry_poll_ms(true), 1000);

        // Bounds clamping (500..=5000 ms).
        let low = Config {
            telemetry_poll_ms: 100,
            ..Config::default()
        }
        .normalized();
        assert_eq!(low.telemetry_poll_ms, 500);
        let high = Config {
            telemetry_poll_ms: 20_000,
            ..Config::default()
        }
        .normalized();
        assert_eq!(high.telemetry_poll_ms, 5000);

        // Effective interval with slow_poll_on_battery enabled vs disabled.
        let cases = [
            (500u32, 3000u32),
            (1000, 3000),
            (2000, 4000),
            (3000, 5000),
            (5000, 5000),
        ];
        for (base, expected_batt) in cases {
            let cfg = Config {
                telemetry_poll_ms: base,
                slow_poll_on_battery: true,
                ..Config::default()
            }
            .normalized();
            assert_eq!(cfg.effective_telemetry_poll_ms(false), base);
            assert_eq!(cfg.effective_telemetry_poll_ms(true), expected_batt);
        }

        // Visual QuickPresets must preserve user polling preferences.
        let mut preset_cfg = Config {
            telemetry_poll_ms: 3000,
            slow_poll_on_battery: true,
            ..Config::default()
        };
        for &preset in QuickPreset::ALL {
            preset_cfg.apply_preset(preset);
            assert_eq!(preset_cfg.telemetry_poll_ms, 3000);
            assert!(preset_cfg.slow_poll_on_battery);
        }

        // reset_app restores only App & Startup polling fields.
        let mut reset_cfg = heavily_modified_config();
        reset_cfg.telemetry_poll_ms = 2000;
        reset_cfg.slow_poll_on_battery = true;
        reset_cfg.reset_app();
        assert_eq!(reset_cfg.telemetry_poll_ms, 1000);
        assert!(!reset_cfg.slow_poll_on_battery);
        assert_eq!(reset_cfg.theme, ThemeId::Cyberpunk);
        assert!(reset_cfg.privacy_mode);
    }

    #[test]
    fn config_json_export_import_round_trip_and_malformed_rejection() {
        let original = Config {
            telemetry_poll_ms: 2000,
            slow_poll_on_battery: true,
            custom_accent_hex: Some("  #aa55ff ".to_string()),
            card_opacity_override: Some(150),
            card_corner_radius: 40,
            ..heavily_modified_config()
        };

        // In-memory JSON round-trip normalizes exported fields.
        let json = original.to_json_string().unwrap();
        let reparsed = Config::from_json_bytes(json.as_bytes()).unwrap();
        assert_eq!(reparsed, original.clone().normalized());
        assert_eq!(reparsed.custom_accent_hex.as_deref(), Some("#AA55FF"));
        assert_eq!(reparsed.card_opacity_override, Some(100));
        assert_eq!(reparsed.card_corner_radius, 24);
        assert_eq!(reparsed.telemetry_poll_ms, 2000);
        assert!(reparsed.slow_poll_on_battery);

        // Atomic file export/import round-trip.
        let temp_path = std::env::temp_dir().join(format!(
            "slatehud_cfg_backup_test_{}.json",
            std::process::id()
        ));
        let _ = fs::remove_file(&temp_path);
        original.export_json_atomic(&temp_path).unwrap();
        let imported = Config::import_json_file(&temp_path).unwrap();
        assert_eq!(imported, original.normalized());
        let _ = fs::remove_file(&temp_path);

        // Malformed JSON and wrong types are rejected cleanly without panicking.
        assert!(Config::from_json_bytes(b"").is_err());
        assert!(Config::from_json_bytes(b"{not valid json").is_err());
        assert!(Config::from_json_bytes(br#"{"telemetry_poll_ms":"fast"}"#).is_err());
    }

    #[test]
    fn apps_source_mode_defaults_serde_legacy_json_and_reset() {
        // Legacy v1.2.0 JSON missing `apps_source_mode` defaults to `Auto`.
        let legacy_json = r#"{"theme":"Default","apps_auto_import":false}"#;
        let legacy = Config::from_json_bytes(legacy_json.as_bytes()).unwrap();
        assert_eq!(legacy.apps_source_mode, AppsSourceMode::Auto);

        for (mode, expected_token) in [
            (AppsSourceMode::Auto, "\"auto\""),
            (AppsSourceMode::StartMenu, "\"start_menu\""),
            (AppsSourceMode::AppsFolder, "\"apps_folder\""),
            (AppsSourceMode::Both, "\"both\""),
        ] {
            let cfg = Config {
                apps_source_mode: mode,
                ..Config::default()
            };
            let json = cfg.to_json_string().unwrap();
            assert!(json.contains(&format!("\"apps_source_mode\": {expected_token}")));
            let parsed = Config::from_json_bytes(json.as_bytes()).unwrap();
            assert_eq!(parsed.apps_source_mode, mode);
            let toml = cfg.to_toml_string().unwrap();
            let parsed_toml = Config::from_toml_str(&toml).unwrap();
            assert_eq!(parsed_toml.apps_source_mode, mode);
        }

        let mut mod_cfg = heavily_modified_config();
        assert_eq!(mod_cfg.apps_source_mode, AppsSourceMode::Both);
        assert!(!mod_cfg.xxmi_launcher.is_empty());
        mod_cfg.reset_apps_games_notes();
        assert_eq!(mod_cfg.apps_source_mode, AppsSourceMode::Auto);
        assert!(mod_cfg.xxmi_launcher.is_empty());
    }

    #[test]
    fn write_bytes_atomic_handles_bare_relative_path_and_unique_temp_names() {
        struct CleanupFile(PathBuf);
        impl Drop for CleanupFile {
            fn drop(&mut self) {
                let _ = fs::remove_file(&self.0);
            }
        }

        // Unique per-write `.{pid}.{counter}.tmp` names never collide across calls or extensions.
        let p = Path::new("config.toml");
        let t1 = atomic_temp_path(p).unwrap();
        let t2 = atomic_temp_path(p).unwrap();
        assert_ne!(t1, t2);
        assert_eq!(t1.parent(), Some(Path::new("")));
        let pid_tag = format!("config.toml.{}.", std::process::id());
        assert!(t1.to_string_lossy().starts_with(&pid_tag));
        assert!(t1.to_string_lossy().ends_with(".tmp"));

        // Bare relative filename (`parent == Some("")`) succeeds without failing `create_dir_all("")`.
        let rel_path = PathBuf::from(format!(
            "_slatehud_atomic_rel_test_{}.txt",
            std::process::id()
        ));
        let _cleanup = CleanupFile(rel_path.clone());
        write_bytes_atomic(&rel_path, b"bare-relative-ok").unwrap();
        assert_eq!(fs::read(&rel_path).unwrap(), b"bare-relative-ok");

        // Concurrent atomic writes to sibling targets in a shared directory never collide on `.tmp`.
        let dir = std::env::temp_dir().join(format!(
            "slatehud_atomic_conc_{}",
            std::process::id()
        ));
        let _ = fs::create_dir_all(&dir);
        let handles: Vec<_> = (0..4)
            .map(|i| {
                let target = dir.join(format!("slot_{i}.json"));
                std::thread::spawn(move || {
                    for iter in 0..8 {
                        let payload = format!("{{\"worker\":{i},\"iter\":{iter}}}");
                        write_bytes_atomic(&target, payload.as_bytes()).unwrap();
                    }
                    let final_text = fs::read_to_string(&target).unwrap();
                    assert_eq!(final_text, format!("{{\"worker\":{i},\"iter\":7}}"));
                })
            })
            .collect();
        for h in handles {
            h.join().unwrap();
        }
        let leftover_tmps: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
            .collect();
        assert!(leftover_tmps.is_empty(), "leftover tmp files: {leftover_tmps:?}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn cycle_ping_host_rotates_cleanly_with_and_without_custom_host() {
        // Without a custom host: 1.1.1.1 -> 8.8.8.8 -> 1.1.1.1.
        let mut cfg = Config::default();
        assert_eq!(cfg.effective_ping_host(), "1.1.1.1");
        cfg.cycle_ping_host();
        assert_eq!(cfg.effective_ping_host(), "8.8.8.8");
        cfg.cycle_ping_host();
        assert_eq!(cfg.effective_ping_host(), "1.1.1.1");

        // With a custom host: 1.1.1.1 -> 8.8.8.8 -> custom -> 1.1.1.1 (never wipes custom).
        cfg.net_ping_custom_host = "9.9.9.9".to_string();
        assert_eq!(cfg.effective_ping_host(), "1.1.1.1");
        cfg.cycle_ping_host();
        assert_eq!(cfg.effective_ping_host(), "8.8.8.8");
        assert_eq!(cfg.net_ping_custom_host, "9.9.9.9");
        cfg.cycle_ping_host();
        assert_eq!(cfg.effective_ping_host(), "9.9.9.9");
        assert_eq!(cfg.net_ping_custom_host, "9.9.9.9");
        cfg.cycle_ping_host();
        assert_eq!(cfg.effective_ping_host(), "1.1.1.1");
        assert_eq!(cfg.net_ping_custom_host, "9.9.9.9");

        // Explicit `"custom"` selector resolves to `net_ping_custom_host` and still cycles cleanly.
        cfg.net_ping_host = "custom".to_string();
        assert_eq!(cfg.effective_ping_host(), "9.9.9.9");
        cfg.cycle_ping_host();
        assert_eq!(cfg.effective_ping_host(), "1.1.1.1");
        assert_eq!(cfg.net_ping_custom_host, "9.9.9.9");

        // Custom host duplicating a built-in does not add a duplicate step.
        cfg.net_ping_custom_host = "8.8.8.8".to_string();
        cfg.cycle_ping_host();
        assert_eq!(cfg.effective_ping_host(), "8.8.8.8");
        cfg.cycle_ping_host();
        assert_eq!(cfg.effective_ping_host(), "1.1.1.1");
    }

    #[test]
    fn all_seven_section_resets_combined_restore_default_config_exhaustively() {
        // Explicit full-struct literal (no `..Config::default()`) guarantees compile-time
        // coverage if a new `Config` field is added later.
        let mut cfg = Config {
            ui_scale: UiScale::Compact,
            opacity_preset: OpacityPreset::Glass,
            layout_placement: LayoutPlacement::Specific,
            layout_wrap: true,
            layout_move_on_maximized: true,
            layout_external_id: r"\\.\DISPLAY2".to_string(),
            layout_laptop_id: r"\\.\DISPLAY1".to_string(),
            layout_target_id: r"\\?\DISPLAY#DEL422B#5&1234&0&UID1#{e6f07b5f}".to_string(),
            stat_card_style: StatCardStyle::Classic,
            theme: ThemeId::Cyberpunk,
            ui_animations: true,
            desktop_tidy: true,
            visualizer_battery_saver: false,
            daily_reset_hour: 7,
            text_scale: 1.15,
            secondary_contrast: SecondaryContrast::Max,
            tabular_numbers: false,
            custom_accent_hex: Some("#33AAFF".to_string()),
            card_opacity_override: Some(65),
            card_corner_radius: 18,
            telemetry_poll_ms: 2500,
            slow_poll_on_battery: true,
            hotkey_toggle_hud: "Ctrl+Shift+H".to_string(),
            hotkey_toggle_privacy: "Ctrl+Shift+P".to_string(),
            hotkey_reload_layout: "Ctrl+Shift+R".to_string(),
            hotkey_open_settings: "Ctrl+Shift+S".to_string(),
            hotkey_quick_note: "Ctrl+Shift+N".to_string(),
            hotkey_cycle_profile: "Ctrl+Shift+C".to_string(),
            active_profile: "Custom".to_string(),
            auto_update_enabled: false,
            update_channel: UpdateChannel::PreRelease,
            settings_window_width: Some(1120),
            settings_window_height: Some(740),
            settings_window_maximized: true,
            show_system: false,
            show_disks: false,
            show_network: false,
            show_battery: false,
            show_now_playing: false,
            show_visualizer: false,
            show_apps: false,
            show_games: false,
            show_notes: false,
            visualizer_auto_hide: true,
            warning_colors_enabled: false,
            temp_warn_c: 68,
            temp_crit_c: 91,
            disk_warn_pct: 77,
            disk_crit_pct: 95,
            privacy_mode: true,
            visualizer_style: VisualizerStyle::Mirrored,
            visualizer_bar_count: 48,
            visualizer_sensitivity: 1.75,
            visualizer_decay: VisualizerDecay::Fast,
            media_compact_idle: true,
            media_cover_accent: true,
            media_launch_target: r"C:\Music\player.exe".to_string(),
            apps_source_mode: AppsSourceMode::Both,
            apps_include_store: false,
            apps_auto_import: true,
            game_favorite_limit: 4,
            games_folder: r"D:\Games".to_string(),
            extra_games_folders: vec![r"E:\Extra".to_string()],
            games_excluded_drives: vec!["Z".to_string()],
            xxmi_launcher: r"D:\Tools\XXMI.exe".to_string(),
            net_custom_dns: vec![CustomDnsEntry {
                name: "Quad9".to_string(),
                primary: "9.9.9.9".to_string(),
                secondary: Some("149.112.112.112".to_string()),
            }],
            sys_history: true,
            sys_external_sensors_enabled: false,
            sys_lhm_enabled: true,
            sys_sensor_provider: SensorProvider::Lhm,
            sys_gpu_battery_saver: false,
            lhm_endpoint: "http://127.0.0.1:9090/data.json".to_string(),
            net_history: true,
            net_ping_enabled: true,
            net_ping_host: "8.8.8.8".to_string(),
            net_ping_custom_host: "9.9.9.9".to_string(),
            net_traffic_scale: TrafficScale::Fixed,
            net_max_download_bps: 250_000_000,
            net_max_upload_bps: 50_000_000,
            disk_drives: vec!["C".to_string(), "F".to_string()],
            disk_display_mode: DiskDisplayMode::FreeOnly,
            disk_binary_units: false,
            disk_io_scale: DiskIoScale::Linear,
            disk_activity_max_bps: 1_000_000_000,
            profiles: vec![ProfilePreset {
                name: "Custom".to_string(),
                show_disks: false,
                ..ProfilePreset::default()
            }],
        };
        assert_ne!(cfg, Config::default());

        cfg.reset_appearance();
        cfg.reset_layout();
        cfg.reset_system_disks();
        cfg.reset_network();
        cfg.reset_media_visualizer();
        cfg.reset_apps_games_notes();
        cfg.reset_app();

        assert_eq!(cfg, Config::default());
    }

    #[test]
    fn normalized_validates_net_custom_dns_and_import_enforces_1mib_cap() {
        let cfg = Config {
            net_custom_dns: vec![
                CustomDnsEntry {
                    name: "  CleanV4  ".to_string(),
                    primary: " 1.1.1.1 ".to_string(),
                    secondary: Some(" 1.0.0.1 ".to_string()),
                },
                CustomDnsEntry {
                    name: "   ".to_string(),
                    primary: "2606:4700:4700::1111".to_string(),
                    secondary: Some("  ".to_string()),
                },
                CustomDnsEntry {
                    name: "BadIp".to_string(),
                    primary: "not-an-ip".to_string(),
                    secondary: None,
                },
                CustomDnsEntry {
                    name: "MixedFamily".to_string(),
                    primary: "1.1.1.1".to_string(),
                    secondary: Some("2606:4700:4700::1001".to_string()),
                },
                CustomDnsEntry {
                    name: "ZonePrimary".to_string(),
                    primary: "fe80::1%12".to_string(),
                    secondary: None,
                },
                CustomDnsEntry {
                    name: "ZoneSecondary".to_string(),
                    primary: "2606:4700:4700::1111".to_string(),
                    secondary: Some("fe80::1%12".to_string()),
                },
            ],
            ..Config::default()
        }
        .normalized();

        assert_eq!(cfg.net_custom_dns.len(), 2);
        assert_eq!(cfg.net_custom_dns[0].name, "CleanV4");
        assert_eq!(cfg.net_custom_dns[0].primary, "1.1.1.1");
        assert_eq!(cfg.net_custom_dns[0].secondary.as_deref(), Some("1.0.0.1"));
        assert_eq!(cfg.net_custom_dns[1].name, "2606:4700:4700::1111");
        assert_eq!(cfg.net_custom_dns[1].secondary, None);

        let oversized_path = std::env::temp_dir().join(format!(
            "slatehud_cfg_oversized_test_{}.json",
            std::process::id()
        ));
        let mut oversized = vec![b' '; (MAX_CONFIG_IMPORT_BYTES as usize) + 64];
        oversized[0] = b'{';
        *oversized.last_mut().unwrap() = b'}';
        fs::write(&oversized_path, &oversized).unwrap();
        let err = Config::import_json_file(&oversized_path).unwrap_err();
        assert!(err.to_string().contains("byte limit"), "unexpected err: {err:#}");
        let _ = fs::remove_file(&oversized_path);
    }

    #[test]
    fn specific_layout_placement_toml_json_and_normalization() {
        let toml_in = r#"
layout_placement = "specific"
layout_target_id = "  \\\\?\\DISPLAY#GIG2414#0  "
"#;
        let cfg = Config::from_toml_str(toml_in).unwrap();
        assert_eq!(cfg.layout_placement, LayoutPlacement::Specific);
        assert_eq!(cfg.layout_target_id, r"\\?\DISPLAY#GIG2414#0");

        let serialized = cfg.to_toml_string().unwrap();
        assert!(serialized.contains(r#"layout_placement = "specific""#));
        let reparsed = Config::from_toml_str(&serialized).unwrap();
        assert_eq!(cfg, reparsed);

        let json = cfg.to_json_string().unwrap();
        assert!(json.contains(r#""layout_placement": "specific""#));
        let from_json = Config::from_json_bytes(json.as_bytes()).unwrap();
        assert_eq!(cfg, from_json);

        // Legacy TOML missing `layout_target_id` defaults cleanly to "".
        let legacy = Config::from_toml_str(r#"layout_placement = "auto""#).unwrap();
        assert_eq!(legacy.layout_placement, LayoutPlacement::Auto);
        assert!(legacy.layout_target_id.is_empty());
    }

    #[test]
    fn hotkeys_default_empty_round_trip_normalize_dedup_and_reset() {
        let def = Config::default();
        assert!(def.hotkey_toggle_hud.is_empty());
        assert!(def.hotkey_toggle_privacy.is_empty());
        assert!(def.hotkey_reload_layout.is_empty());
        assert!(def.hotkey_open_settings.is_empty());
        assert!(def.hotkey_quick_note.is_empty());
        assert!(def.hotkey_cycle_profile.is_empty());

        // Legacy v1.5.1 TOML missing hotkey fields defaults all 6 to empty.
        let legacy = Config::from_toml_str(r#"theme = "TokyoNight""#).unwrap();
        assert!(legacy.hotkey_toggle_hud.is_empty());
        assert!(legacy.hotkey_toggle_privacy.is_empty());
        assert!(legacy.hotkey_reload_layout.is_empty());
        assert!(legacy.hotkey_open_settings.is_empty());
        assert!(legacy.hotkey_quick_note.is_empty());
        assert!(legacy.hotkey_cycle_profile.is_empty());

        // Normalization canonicalizes valid chords and preserves trimmed invalid strings.
        let toml_in = r#"
hotkey_toggle_hud = "  shift + ctrl + h  "
hotkey_toggle_privacy = "alt+win+p"
hotkey_reload_layout = "f15"
hotkey_open_settings = "  not-a-valid-hotkey  "
hotkey_quick_note = "  shift + alt + n  "
hotkey_cycle_profile = "  shift + ctrl + p  "
"#;
        let cfg = Config::from_toml_str(toml_in).unwrap();
        assert_eq!(cfg.hotkey_toggle_hud, "Ctrl+Shift+H");
        assert_eq!(cfg.hotkey_toggle_privacy, "Alt+Win+P");
        assert_eq!(cfg.hotkey_reload_layout, "F15");
        assert_eq!(cfg.hotkey_open_settings, "not-a-valid-hotkey");
        assert_eq!(cfg.hotkey_quick_note, "Alt+Shift+N");
        assert_eq!(cfg.hotkey_binding(HotkeyAction::QuickNote), "Alt+Shift+N");
        assert_eq!(cfg.hotkey_cycle_profile, "Ctrl+Shift+P");
        assert_eq!(cfg.hotkey_binding(HotkeyAction::CycleProfile), "Ctrl+Shift+P");

        let serialized = cfg.to_toml_string().unwrap();
        let reparsed = Config::from_toml_str(&serialized).unwrap();
        assert_eq!(cfg, reparsed);

        // assign_hotkey_dedup clears duplicate chord held by another action (order/case-insensitive).
        let mut dedup = cfg.clone();
        dedup.assign_hotkey_dedup(HotkeyAction::TogglePrivacy, "shift+ctrl+h".to_string());
        assert_eq!(dedup.hotkey_toggle_hud, "");
        assert_eq!(dedup.hotkey_toggle_privacy, "Ctrl+Shift+H");
        assert_eq!(dedup.hotkey_reload_layout, "F15");
        dedup.assign_hotkey_dedup(HotkeyAction::QuickNote, "ctrl+shift+h".to_string());
        assert_eq!(dedup.hotkey_toggle_privacy, "");
        assert_eq!(dedup.hotkey_quick_note, "Ctrl+Shift+H");
        dedup.assign_hotkey_dedup(HotkeyAction::CycleProfile, "ctrl+shift+h".to_string());
        assert_eq!(dedup.hotkey_quick_note, "");
        assert_eq!(dedup.hotkey_cycle_profile, "Ctrl+Shift+H");

        // reset_app clears all 6 hotkey fields without disturbing other sections.
        dedup.theme = ThemeId::Cyberpunk;
        dedup.reset_app();
        assert!(dedup.hotkey_toggle_hud.is_empty());
        assert!(dedup.hotkey_toggle_privacy.is_empty());
        assert!(dedup.hotkey_reload_layout.is_empty());
        assert!(dedup.hotkey_open_settings.is_empty());
        assert!(dedup.hotkey_quick_note.is_empty());
        assert!(dedup.hotkey_cycle_profile.is_empty());
        assert_eq!(dedup.theme, ThemeId::Cyberpunk);
    }

    #[test]
    fn apps_include_store_defaults_true_toml_round_trip_and_reset() {
        assert!(Config::default().apps_include_store);

        // Legacy TOML missing `apps_include_store` defaults to `true`.
        let legacy = Config::from_toml_str(r#"apps_source_mode = "start_menu""#).unwrap();
        assert!(legacy.apps_include_store);

        // Explicit `false` round-trips cleanly through TOML and JSON.
        let disabled = Config::from_toml_str("apps_include_store = false\n").unwrap();
        assert!(!disabled.apps_include_store);
        let toml_out = disabled.to_toml_string().unwrap();
        assert!(toml_out.contains("apps_include_store = false"));
        let reparsed_toml = Config::from_toml_str(&toml_out).unwrap();
        assert!(!reparsed_toml.apps_include_store);

        let json_out = disabled.to_json_string().unwrap();
        let reparsed_json = Config::from_json_bytes(json_out.as_bytes()).unwrap();
        assert!(!reparsed_json.apps_include_store);

        // `reset_apps_games_notes` restores `apps_include_store` to `true`.
        let mut cfg = disabled;
        cfg.reset_apps_games_notes();
        assert!(cfg.apps_include_store);
    }

    #[test]
    fn updater_config_defaults_serde_legacy_toml_and_reset() {
        let def = Config::default();
        assert!(def.auto_update_enabled);
        assert_eq!(def.update_channel, UpdateChannel::Stable);

        // Legacy v1.5.1 TOML and JSON missing updater fields default to enabled + Stable.
        let legacy_toml = Config::from_toml_str("theme = \"Default\"\n").unwrap();
        assert!(legacy_toml.auto_update_enabled);
        assert_eq!(legacy_toml.update_channel, UpdateChannel::Stable);

        let legacy_json = Config::from_json_bytes(br#"{"theme":"TokyoNight"}"#).unwrap();
        assert!(legacy_json.auto_update_enabled);
        assert_eq!(legacy_json.update_channel, UpdateChannel::Stable);

        // Serde rename `"stable"` / `"prerelease"` round-trips through TOML and JSON.
        for (channel, expected_token) in [
            (UpdateChannel::Stable, "\"stable\""),
            (UpdateChannel::PreRelease, "\"prerelease\""),
        ] {
            let cfg = Config {
                auto_update_enabled: false,
                update_channel: channel,
                ..Config::default()
            };
            let toml_out = cfg.to_toml_string().unwrap();
            assert!(toml_out.contains(&format!("update_channel = {expected_token}")));
            assert!(toml_out.contains("auto_update_enabled = false"));
            let parsed_toml = Config::from_toml_str(&toml_out).unwrap();
            assert_eq!(parsed_toml.update_channel, channel);
            assert!(!parsed_toml.auto_update_enabled);

            let json_out = cfg.to_json_string().unwrap();
            assert!(json_out.contains(&format!("\"update_channel\": {expected_token}")));
            let parsed_json = Config::from_json_bytes(json_out.as_bytes()).unwrap();
            assert_eq!(parsed_json.update_channel, channel);
            assert!(!parsed_json.auto_update_enabled);
        }

        // Visual QuickPresets preserve updater preferences.
        let mut preset_cfg = Config {
            auto_update_enabled: false,
            update_channel: UpdateChannel::PreRelease,
            ..Config::default()
        };
        for &preset in QuickPreset::ALL {
            preset_cfg.apply_preset(preset);
            assert!(!preset_cfg.auto_update_enabled);
            assert_eq!(preset_cfg.update_channel, UpdateChannel::PreRelease);
        }

        // `reset_app` restores updater preferences without disturbing other sections.
        let mut reset_cfg = heavily_modified_config();
        reset_cfg.auto_update_enabled = false;
        reset_cfg.update_channel = UpdateChannel::PreRelease;
        reset_cfg.reset_app();
        assert!(reset_cfg.auto_update_enabled);
        assert_eq!(reset_cfg.update_channel, UpdateChannel::Stable);
        assert_eq!(reset_cfg.theme, ThemeId::Cyberpunk);
    }

    #[test]
    fn settings_window_size_resolution_clamping_legacy_toml_and_reset() {
        // Default fallback when `None` (or zero) on a standard 1080p work area.
        assert_eq!(
            resolve_settings_window_size(None, None, 1920.0, 1040.0),
            (SETTINGS_DEFAULT_WIDTH as f32, SETTINGS_DEFAULT_HEIGHT as f32)
        );
        assert_eq!(
            resolve_settings_window_size(Some(0), Some(0), 1920.0, 1040.0),
            (SETTINGS_DEFAULT_WIDTH as f32, SETTINGS_DEFAULT_HEIGHT as f32)
        );

        // Preserves valid saved size that fits comfortably inside the target work area.
        assert_eq!(
            resolve_settings_window_size(Some(1040), Some(720), 1920.0, 1040.0),
            (1040.0, 720.0)
        );

        // Clamps oversized saved dimensions to fit comfortably inside a smaller monitor work area.
        assert_eq!(
            resolve_settings_window_size(Some(1600), Some(1100), 1280.0, 680.0),
            (
                1280.0 - SETTINGS_WORK_AREA_MARGIN_W,
                680.0 - SETTINGS_WORK_AREA_MARGIN_H
            )
        );

        // Enforces minimum size when saved dimensions are below minimum (even on large displays).
        assert_eq!(
            resolve_settings_window_size(Some(320), Some(200), 1920.0, 1040.0),
            (SETTINGS_MIN_WIDTH as f32, SETTINGS_MIN_HEIGHT as f32)
        );

        // Enforces upper cap when work area is unknown (0.0) or non-finite.
        assert_eq!(
            resolve_settings_window_size(Some(99_999), Some(99_999), 0.0, f32::NAN),
            (SETTINGS_MAX_WIDTH as f32, SETTINGS_MAX_HEIGHT as f32)
        );

        // Backward-compatible v1.5.1 TOML/JSON without settings_window_* defaults cleanly.
        let legacy_toml = Config::from_toml_str("theme = \"NordFrost\"\n").unwrap();
        assert_eq!(legacy_toml.settings_window_width, None);
        assert_eq!(legacy_toml.settings_window_height, None);
        assert!(!legacy_toml.settings_window_maximized);

        let legacy_json = Config::from_json_bytes(br#"{"theme":"TokyoNight"}"#).unwrap();
        assert_eq!(legacy_json.settings_window_width, None);
        assert_eq!(legacy_json.settings_window_height, None);
        assert!(!legacy_json.settings_window_maximized);

        // Normalization clamps saved bounds and turns 0 into None.
        let clamped = Config::from_toml_str(
            r#"
settings_window_width = 200
settings_window_height = 99999
settings_window_maximized = true
"#,
        )
        .unwrap();
        assert_eq!(clamped.settings_window_width, Some(SETTINGS_MIN_WIDTH));
        assert_eq!(clamped.settings_window_height, Some(SETTINGS_MAX_HEIGHT));
        assert!(clamped.settings_window_maximized);

        let zeroed = Config {
            settings_window_width: Some(0),
            settings_window_height: Some(700),
            settings_window_maximized: false,
            ..Config::default()
        }
        .normalized();
        assert_eq!(zeroed.settings_window_width, None);
        assert_eq!(zeroed.settings_window_height, Some(700));

        // Round-trip through TOML and JSON preserves saved size and maximized state.
        let custom = Config {
            settings_window_width: Some(1120),
            settings_window_height: Some(760),
            settings_window_maximized: true,
            ..Config::default()
        };
        let toml_out = custom.to_toml_string().unwrap();
        assert_eq!(Config::from_toml_str(&toml_out).unwrap(), custom);
        let json_out = custom.to_json_string().unwrap();
        assert_eq!(Config::from_json_bytes(json_out.as_bytes()).unwrap(), custom);

        // Visual QuickPresets preserve persisted Settings window size & maximized state.
        let mut preset_cfg = custom.clone();
        for &preset in QuickPreset::ALL {
            preset_cfg.apply_preset(preset);
            assert_eq!(preset_cfg.settings_window_width, Some(1120));
            assert_eq!(preset_cfg.settings_window_height, Some(760));
            assert!(preset_cfg.settings_window_maximized);
        }

        // `reset_app` clears persisted Settings window bounds without disturbing other sections.
        let mut reset_cfg = heavily_modified_config();
        reset_cfg.settings_window_width = Some(1120);
        reset_cfg.settings_window_height = Some(760);
        reset_cfg.settings_window_maximized = true;
        reset_cfg.reset_app();
        assert_eq!(reset_cfg.settings_window_width, None);
        assert_eq!(reset_cfg.settings_window_height, None);
        assert!(!reset_cfg.settings_window_maximized);
        assert_eq!(reset_cfg.theme, ThemeId::Cyberpunk);
    }

    #[test]
    fn profiles_legacy_defaults_round_trip_and_normalization() {
        // Legacy v1.5.1 TOML/JSON lacking profiles, active_profile, hotkey_cycle_profile receive 3 starters.
        let legacy_toml = Config::from_toml_str("theme = \"NordFrost\"\n").unwrap();
        assert_eq!(legacy_toml.active_profile, "");
        assert_eq!(legacy_toml.hotkey_cycle_profile, "");
        let names: Vec<&str> = legacy_toml.profiles.iter().map(|p| p.name.as_str()).collect();
        assert_eq!(names, vec!["Dev", "Gaming", "Minimal"]);

        let legacy_json = Config::from_json_bytes(br#"{"theme":"TokyoNight"}"#).unwrap();
        let json_names: Vec<&str> = legacy_json.profiles.iter().map(|p| p.name.as_str()).collect();
        assert_eq!(json_names, vec!["Dev", "Gaming", "Minimal"]);

        // Default config with starter [[profiles]] round-trips through TOML cleanly (no ValueAfterTable).
        let def = Config::default();
        let toml_out = def.to_toml_string().unwrap();
        assert_eq!(Config::from_toml_str(&toml_out).unwrap(), def);

        // Explicit empty profiles list stays empty (does not re-seed).
        let empty = Config::from_toml_str("profiles = []\nactive_profile = \"Dev\"\n").unwrap();
        assert!(empty.profiles.is_empty());
        assert_eq!(empty.active_profile, "");

        // Normalization trims, clamps name length to MAX_PROFILE_NAME_LEN, drops empties/case-insensitive dupes,
        // caps at MAX_PROFILES, normalizes embedded visuals, and canonicalizes active_profile casing.
        let long_name = "A".repeat(MAX_PROFILE_NAME_LEN + 10);
        let mut raw_profiles = vec![
            ProfilePreset {
                name: "   ".to_string(),
                ..ProfilePreset::default()
            },
            ProfilePreset {
                name: "  Work  ".to_string(),
                custom_accent_hex: Some("  #00aaff ".to_string()),
                card_opacity_override: Some(15),
                card_corner_radius: 99,
                layout_target_id: "  mon-1  ".to_string(),
                ..ProfilePreset::default()
            },
            ProfilePreset {
                name: "work".to_string(),
                theme: ThemeId::Cyberpunk,
                ..ProfilePreset::default()
            },
            ProfilePreset {
                name: long_name,
                custom_accent_hex: Some("not-hex".to_string()),
                card_opacity_override: Some(150),
                ..ProfilePreset::default()
            },
        ];
        for i in 0..MAX_PROFILES {
            raw_profiles.push(ProfilePreset {
                name: format!("Extra{i}"),
                ..ProfilePreset::default()
            });
        }
        let cfg = Config {
            active_profile: "  WORK  ".to_string(),
            profiles: raw_profiles,
            ..Config::default()
        }
        .normalized();
        assert_eq!(cfg.profiles.len(), MAX_PROFILES);
        assert_eq!(cfg.active_profile, "Work");
        assert_eq!(cfg.profiles[0].name, "Work");
        assert_eq!(cfg.profiles[0].custom_accent_hex.as_deref(), Some("#00AAFF"));
        assert_eq!(cfg.profiles[0].card_opacity_override, Some(MIN_CARD_OPACITY_PCT));
        assert_eq!(cfg.profiles[0].card_corner_radius, MAX_CARD_CORNER_RADIUS);
        assert_eq!(cfg.profiles[0].layout_target_id, "mon-1");
        assert_eq!(cfg.profiles[1].name.chars().count(), MAX_PROFILE_NAME_LEN);
        assert_eq!(cfg.profiles[1].custom_accent_hex, None);
        assert_eq!(cfg.profiles[1].card_opacity_override, Some(MAX_CARD_OPACITY_PCT));

        // Invalid active_profile clears to "".
        let bad_active = Config {
            active_profile: "NonExistent".to_string(),
            ..Config::default()
        }
        .normalized();
        assert_eq!(bad_active.active_profile, "");
    }

    #[test]
    fn profiles_snapshot_upsert_apply_sync_cycle_delete_and_reset() {
        let mut cfg = Config {
            theme: ThemeId::NordFrost,
            custom_accent_hex: Some("#112233".to_string()),
            card_corner_radius: 14,
            opacity_preset: OpacityPreset::Glass,
            card_opacity_override: Some(72),
            layout_placement: LayoutPlacement::Specific,
            layout_target_id: r"\\?\DISPLAY#DEL#1".to_string(),
            show_disks: false,
            show_apps: false,
            visualizer_auto_hide: true,
            // Non-profile fields that MUST remain untouched on apply_profile:
            hotkey_toggle_hud: "Ctrl+Shift+H".to_string(),
            hotkey_cycle_profile: "Ctrl+Shift+P".to_string(),
            auto_update_enabled: false,
            update_channel: UpdateChannel::PreRelease,
            telemetry_poll_ms: 2500,
            slow_poll_on_battery: true,
            privacy_mode: true,
            settings_window_width: Some(1024),
            settings_window_height: Some(700),
            settings_window_maximized: true,
            ..Config::default()
        };

        assert!(cfg.snapshot_current_as_profile("   ").is_none());
        let snap = cfg.snapshot_current_as_profile(" Focus ").unwrap();
        assert_eq!(snap.name, "Focus");
        assert!(cfg.upsert_profile(snap));
        assert_eq!(cfg.profiles.len(), 4);

        // Diverge bundled fields then apply "focus" case-insensitively.
        cfg.theme = ThemeId::Daylight;
        cfg.show_disks = true;
        cfg.layout_placement = LayoutPlacement::Auto;
        assert!(cfg.apply_profile("focus"));
        assert_eq!(cfg.active_profile, "Focus");
        assert_eq!(cfg.theme, ThemeId::NordFrost);
        assert_eq!(cfg.custom_accent_hex.as_deref(), Some("#112233"));
        assert_eq!(cfg.card_corner_radius, 14);
        assert_eq!(cfg.opacity_preset, OpacityPreset::Glass);
        assert_eq!(cfg.card_opacity_override, Some(72));
        assert_eq!(cfg.layout_placement, LayoutPlacement::Specific);
        assert_eq!(cfg.layout_target_id, r"\\?\DISPLAY#DEL#1");
        assert!(!cfg.show_disks);
        assert!(!cfg.show_apps);
        assert!(cfg.visualizer_auto_hide);
        // Non-bundled fields remain untouched.
        assert_eq!(cfg.hotkey_toggle_hud, "Ctrl+Shift+H");
        assert_eq!(cfg.hotkey_cycle_profile, "Ctrl+Shift+P");
        assert!(!cfg.auto_update_enabled);
        assert_eq!(cfg.update_channel, UpdateChannel::PreRelease);
        assert_eq!(cfg.telemetry_poll_ms, 2500);
        assert!(cfg.slow_poll_on_battery);
        assert!(cfg.privacy_mode);
        assert_eq!(cfg.settings_window_width, Some(1024));
        assert_eq!(cfg.settings_window_height, Some(700));
        assert!(cfg.settings_window_maximized);

        // Non-bundled tweak keeps active_profile intact.
        cfg.privacy_mode = false;
        cfg.sync_active_profile_match();
        assert_eq!(cfg.active_profile, "Focus");

        // Manual tweak to a bundled field clears active_profile.
        cfg.show_disks = true;
        cfg.sync_active_profile_match();
        assert_eq!(cfg.active_profile, "");

        // Cycle wraps around across starter + custom profiles.
        assert_eq!(cfg.cycle_next_profile().as_deref(), Some("Dev"));
        assert_eq!(cfg.cycle_next_profile().as_deref(), Some("Gaming"));
        assert_eq!(cfg.cycle_next_profile().as_deref(), Some("Minimal"));
        assert_eq!(cfg.cycle_next_profile().as_deref(), Some("Focus"));
        assert_eq!(cfg.cycle_next_profile().as_deref(), Some("Dev"));

        // Deleting inactive keeps active_profile; deleting active clears it.
        assert!(cfg.delete_profile("focus"));
        assert_eq!(cfg.active_profile, "Dev");
        assert!(cfg.delete_profile("DEV"));
        assert_eq!(cfg.active_profile, "");
        assert!(!cfg.delete_profile("missing"));

        // Enforces MAX_PROFILES on upsert of new names, still allowing overwrite.
        cfg.reset_profiles_to_defaults();
        assert_eq!(cfg.profiles.len(), 3);
        for i in 0..(MAX_PROFILES - 3) {
            assert!(cfg.upsert_profile(ProfilePreset {
                name: format!("Slot{i}"),
                ..ProfilePreset::default()
            }));
        }
        assert_eq!(cfg.profiles.len(), MAX_PROFILES);
        assert!(!cfg.upsert_profile(ProfilePreset {
            name: "Overflow".to_string(),
            ..ProfilePreset::default()
        }));
        assert!(cfg.upsert_profile(ProfilePreset {
            name: "dev".to_string(),
            theme: ThemeId::Cyberpunk,
            ..ProfilePreset::default()
        }));
        assert_eq!(cfg.profiles[0].theme, ThemeId::Cyberpunk);

        // Reset restores default starters and clears active_profile.
        assert!(cfg.apply_profile("dev"));
        cfg.reset_profiles_to_defaults();
        assert_eq!(cfg.active_profile, "");
        assert_eq!(cfg.profiles, default_starter_profiles());

        // Empty profiles list returns None on cycle.
        cfg.profiles.clear();
        assert_eq!(cfg.cycle_next_profile(), None);
    }
}

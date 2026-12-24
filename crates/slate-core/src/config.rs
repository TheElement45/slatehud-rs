//! Hot-reloadable `config.toml` schema, defaults, and all 9 SlateHUD theme palettes.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use anyhow::{Context as _, Result};
use serde::{Deserialize, Serialize};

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

fn default_daily_reset_hour() -> u8 {
    4
}

fn default_ping_host() -> String {
    "1.1.1.1".to_string()
}

fn default_lhm_endpoint() -> String {
    "http://127.0.0.1:8085/data.json".to_string()
}

fn default_true() -> bool {
    true
}

/// Root `config.toml` configuration for SlateHUD.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    // --- Suite settings ---
    pub ui_scale: UiScale,
    pub opacity_preset: OpacityPreset,
    pub layout_placement: LayoutPlacement,
    pub stat_card_style: StatCardStyle,
    pub theme: ThemeId,
    pub ui_animations: bool,
    #[serde(default = "default_daily_reset_hour")]
    pub daily_reset_hour: u8,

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
    pub disk_display_mode: DiskDisplayMode,
    #[serde(default = "default_true")]
    pub disk_binary_units: bool,
    pub disk_io_scale: DiskIoScale,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            ui_scale: UiScale::Readable,
            opacity_preset: OpacityPreset::Dark,
            layout_placement: LayoutPlacement::Auto,
            stat_card_style: StatCardStyle::Modern,
            theme: ThemeId::Default,
            ui_animations: false,
            daily_reset_hour: 4,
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
            disk_display_mode: DiskDisplayMode::PercentAndFree,
            disk_binary_units: true,
            disk_io_scale: DiskIoScale::Log,
        }
    }
}

impl Config {
    /// Clamps numeric fields and normalizes optional endpoints/hosts.
    pub fn normalized(mut self) -> Self {
        self.daily_reset_hour = self.daily_reset_hour.min(23);
        self.net_ping_host = self.net_ping_host.trim().to_string();
        if self.net_ping_host.is_empty() {
            self.net_ping_host = default_ping_host();
        }
        self.net_ping_custom_host = self.net_ping_custom_host.trim().to_string();
        self.lhm_endpoint = self.lhm_endpoint.trim().to_string();
        if self.lhm_endpoint.is_empty() {
            self.lhm_endpoint = default_lhm_endpoint();
        }
        self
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

    /// Returns the effective ping target host (custom host overrides preset).
    pub fn effective_ping_host(&self) -> &str {
        if !self.net_ping_custom_host.is_empty() {
            &self.net_ping_custom_host
        } else {
            &self.net_ping_host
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

/// Writes bytes atomically using a sibling `.tmp` file + flush + rename.
pub fn write_bytes_atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("creating directory {}", parent.display()))?;
    }
    let tmp_path = path.with_extension(format!(
        "{}.tmp",
        path.extension()
            .and_then(|e| e.to_str())
            .unwrap_or("state")
    ));
    {
        use std::io::Write;
        let mut file = fs::File::create(&tmp_path)
            .with_context(|| format!("creating temp file {}", tmp_path.display()))?;
        file.write_all(bytes)
            .with_context(|| format!("writing temp file {}", tmp_path.display()))?;
        file.sync_all()
            .with_context(|| format!("syncing temp file {}", tmp_path.display()))?;
    }
    fs::rename(&tmp_path, path)
        .with_context(|| format!("renaming {} -> {}", tmp_path.display(), path.display()))?;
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
}

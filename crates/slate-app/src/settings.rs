//! On-demand native `gpui` Settings window (`WindowKind::Normal`, ~780×560 logical px).
//!
//! - Zero `unsafe` code (`#![forbid(unsafe_code)]` crate).
//! - Single-instance: calling `open_settings_window` while open brings it to the foreground.
//! - Destroyed completely on `X` or `Esc` (when no text input is editing), maintaining 0% idle cost.
//! - Clean 2-pane layout styled with the active SlateHUD theme and instant live-apply to
//!   `config.toml` and all 9 desktop widget cards.

use std::cell::{Cell, RefCell};
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use gpui::{
    AnyWindowHandle, App, AsyncApp, Bounds, Context, DisplayId, Entity, FocusHandle, FontWeight,
    Hsla, Image, ImageFormat, KeyDownEvent, MouseButton, MouseDownEvent, MouseMoveEvent, ObjectFit,
    Pixels, PlatformDisplay, Render, ScrollHandle, Window, WindowBackgroundAppearance,
    WindowBounds, WindowKind, WindowOptions, canvas, div, fill, img, point, prelude::*, px, size,
};
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use slate_core::{
    AppsSourceMode, CardId, Config, DiskDisplayMode, DiskIoScale, FullscreenState, HotkeyAction,
    HotkeyRegState, HotkeySpec, LayoutPlacement, MAX_CARD_CORNER_RADIUS, MAX_CARD_OPACITY_PCT,
    MAX_PROFILES, MIN_CARD_OPACITY_PCT, MOD_ALT, MOD_CONTROL, MOD_SHIFT, MOD_WIN, MonitorInfo,
    OpacityPreset, PixelRect, ProfilePreset, QuickPreset, Rgba as CoreRgba, SETTINGS_MAX_HEIGHT,
    SETTINGS_MAX_WIDTH,
    SETTINGS_MIN_HEIGHT, SETTINGS_MIN_WIDTH, SecondaryContrast, SensorProvider, StatCardStyle,
    ThemeId, TrafficScale, UiScale, UpdateChannel, VisualizerDecay, VisualizerStyle,
    find_monitor_by_id, format_hotkey, is_f13_to_f24, monitor_dpi_scale, normalize_accent_hex,
    parse_accent_hex, parse_custom_dns_input, parse_key_token, resolve_settings_window_size,
};
use slate_win32::{
    SystemTray, WindowIconGuard, apply_window_icon, bring_window_to_foreground,
    center_window_on_work_area, is_autostart_enabled, is_start_menu_shortcut_installed,
    launch_app_or_uri, open_folder, set_autostart_enabled, set_window_immersive_dark_mode,
    start_menu_shortcut_path,
};

use crate::state::{
    AppState, DNS_PRESETS, ShortcutTaskResult, apply_desktop_tidy_async, flush_pending_config_save,
    monitor_stable_id, mutate_config, mutate_config_deferred_save, notify_card,
    reload_layout_shell, reset_config_to_defaults, resolve_active_monitor, toggle_apps_auto_import,
    toggle_desktop_tidy,
};
use crate::text_input::{InlineTextInput, TextInputOptions};
use crate::theme::{FONT_ICON, FONT_TEXT, TextTooltip, ThemeColors, to_hsla, with_alpha};
use crate::updater::{UpdaterPhase, format_updater_status};

const APP_ICON_64_PNG: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/app_icon_64.png"));

const SIDEBAR_WIDTH_PX: f32 = 214.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SettingsSection {
    Appearance,
    LayoutDisplay,
    SystemDisks,
    NetworkDns,
    MediaVisualizer,
    AppsGamesNotes,
    AppStartup,
}

impl SettingsSection {
    const ALL: &[Self] = &[
        Self::Appearance,
        Self::LayoutDisplay,
        Self::SystemDisks,
        Self::NetworkDns,
        Self::MediaVisualizer,
        Self::AppsGamesNotes,
        Self::AppStartup,
    ];

    const fn label(self) -> &'static str {
        match self {
            Self::Appearance => "Appearance",
            Self::LayoutDisplay => "Layout & Display",
            Self::SystemDisks => "System & Disks",
            Self::NetworkDns => "Network & DNS",
            Self::MediaVisualizer => "Media & Visualizer",
            Self::AppsGamesNotes => "Apps, Games & Notes",
            Self::AppStartup => "App & Startup",
        }
    }

    const fn subtitle(self) -> &'static str {
        match self {
            Self::Appearance => "Theme palette, surface opacity, scale, and card style.",
            Self::LayoutDisplay => {
                "Workspace profiles, monitor placement, wrapping, and fullscreen behavior."
            }
            Self::SystemDisks => "Sensor priority, sparklines, drive list, and disk units.",
            Self::NetworkDns => "Traffic scale, ICMP ping, DNS presets, and custom servers.",
            Self::MediaVisualizer => "Idle card sizing, album-art sync, and battery saver.",
            Self::AppsGamesNotes => "Desktop tidy, import rules, game folders, and reset hour.",
            Self::AppStartup => "Windows startup, global hotkeys, config files, and updates.",
        }
    }

    const fn icon_glyph(self) -> &'static str {
        match self {
            Self::Appearance => "\u{E790}",
            Self::LayoutDisplay => "\u{E7F4}",
            Self::SystemDisks => "\u{E9D9}",
            Self::NetworkDns => "\u{E774}",
            Self::MediaVisualizer => "\u{E8D6}",
            Self::AppsGamesNotes => "\u{E7FC}",
            Self::AppStartup => "\u{E713}",
        }
    }

    const fn has_section_reset(self) -> bool {
        !matches!(self, Self::AppStartup)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct SettingsOpenedBounds {
    width: u32,
    height: u32,
    maximized: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct CapturedSettingsBounds {
    width: Option<u32>,
    height: Option<u32>,
    maximized: bool,
}

fn sanitize_settings_dim(raw: f32, min: u32, max: u32) -> Option<u32> {
    if !raw.is_finite() || raw <= 0.0 {
        return None;
    }
    Some((raw.round() as u32).clamp(min, max))
}

fn extract_settings_bounds(
    window_bounds: WindowBounds,
    viewport_size: gpui::Size<Pixels>,
    bounds_size: gpui::Size<Pixels>,
) -> CapturedSettingsBounds {
    match window_bounds {
        WindowBounds::Maximized(restored) => CapturedSettingsBounds {
            width: sanitize_settings_dim(
                restored.size.width.as_f32(),
                SETTINGS_MIN_WIDTH,
                SETTINGS_MAX_WIDTH,
            ),
            height: sanitize_settings_dim(
                restored.size.height.as_f32(),
                SETTINGS_MIN_HEIGHT,
                SETTINGS_MAX_HEIGHT,
            ),
            maximized: true,
        },
        WindowBounds::Windowed(bounds) => {
            let w = sanitize_settings_dim(
                bounds.size.width.as_f32(),
                SETTINGS_MIN_WIDTH,
                SETTINGS_MAX_WIDTH,
            )
            .or_else(|| {
                sanitize_settings_dim(
                    viewport_size.width.as_f32(),
                    SETTINGS_MIN_WIDTH,
                    SETTINGS_MAX_WIDTH,
                )
            })
            .or_else(|| {
                sanitize_settings_dim(
                    bounds_size.width.as_f32(),
                    SETTINGS_MIN_WIDTH,
                    SETTINGS_MAX_WIDTH,
                )
            });
            let h = sanitize_settings_dim(
                bounds.size.height.as_f32(),
                SETTINGS_MIN_HEIGHT,
                SETTINGS_MAX_HEIGHT,
            )
            .or_else(|| {
                sanitize_settings_dim(
                    viewport_size.height.as_f32(),
                    SETTINGS_MIN_HEIGHT,
                    SETTINGS_MAX_HEIGHT,
                )
            })
            .or_else(|| {
                sanitize_settings_dim(
                    bounds_size.height.as_f32(),
                    SETTINGS_MIN_HEIGHT,
                    SETTINGS_MAX_HEIGHT,
                )
            });
            CapturedSettingsBounds {
                width: w,
                height: h,
                maximized: false,
            }
        }
        WindowBounds::Fullscreen(restored) => CapturedSettingsBounds {
            width: sanitize_settings_dim(
                restored.size.width.as_f32(),
                SETTINGS_MIN_WIDTH,
                SETTINGS_MAX_WIDTH,
            ),
            height: sanitize_settings_dim(
                restored.size.height.as_f32(),
                SETTINGS_MIN_HEIGHT,
                SETTINGS_MAX_HEIGHT,
            ),
            maximized: false,
        },
    }
}

fn apply_captured_settings_bounds(
    cfg: &mut Config,
    opened: SettingsOpenedBounds,
    captured: CapturedSettingsBounds,
) -> bool {
    let size_unchanged_from_open = match (captured.width, captured.height) {
        (Some(w), Some(h)) => w.abs_diff(opened.width) <= 1 && h.abs_diff(opened.height) <= 1,
        (None, None) => true,
        _ => false,
    };
    if size_unchanged_from_open && captured.maximized == opened.maximized {
        return false;
    }

    let next_w = if size_unchanged_from_open {
        cfg.settings_window_width
    } else {
        captured.width.or(cfg.settings_window_width)
    };
    let next_h = if size_unchanged_from_open {
        cfg.settings_window_height
    } else {
        captured.height.or(cfg.settings_window_height)
    };
    let next_max = captured.maximized;

    if cfg.settings_window_width == next_w
        && cfg.settings_window_height == next_h
        && cfg.settings_window_maximized == next_max
    {
        return false;
    }

    cfg.settings_window_width = next_w;
    cfg.settings_window_height = next_h;
    cfg.settings_window_maximized = next_max;
    true
}

fn read_settings_window_bounds(window: &Window) -> CapturedSettingsBounds {
    extract_settings_bounds(
        window.window_bounds(),
        window.viewport_size(),
        window.bounds().size,
    )
}

fn persist_settings_window_bounds(
    state: &Rc<RefCell<AppState>>,
    opened: SettingsOpenedBounds,
    captured: CapturedSettingsBounds,
    cx: &App,
) {
    let mut st = state.borrow_mut();
    if apply_captured_settings_bounds(&mut st.cfg, opened, captured) {
        st.spawn_save_config_async(cx);
    }
}

struct OpenSettingsState {
    window: AnyWindowHandle,
    view: Entity<SettingsView>,
    hwnd: Option<isize>,
    last_is_dark: bool,
    opened_bounds: SettingsOpenedBounds,
    _icon_guard: Option<WindowIconGuard>,
}

/// Manages the single-instance on-demand Settings window across the shell.
#[derive(Clone, Default)]
pub struct SettingsController {
    active: Rc<RefCell<Option<OpenSettingsState>>>,
    opening: Rc<Cell<bool>>,
}

struct SettingsOpeningGuard(Rc<Cell<bool>>);

impl Drop for SettingsOpeningGuard {
    fn drop(&mut self) {
        self.0.set(false);
    }
}

impl SettingsController {
    fn is_open(&self) -> bool {
        self.active.borrow().is_some()
    }
}

fn extract_hwnd(window: &Window) -> Option<isize> {
    let handle = HasWindowHandle::window_handle(window).ok()?;
    match handle.as_raw() {
        RawWindowHandle::Win32(win32) => Some(win32.hwnd.get()),
        _ => None,
    }
}

fn composite_rgb(base: CoreRgba, over: CoreRgba) -> CoreRgba {
    let a = f32::from(over.a) / 255.0;
    let inv = 1.0 - a;
    let ch = |b: u8, f: u8| -> u8 {
        (f32::from(f) * a + f32::from(b) * inv)
            .round()
            .clamp(0.0, 255.0) as u8
    };
    CoreRgba::new(ch(base.r, over.r), ch(base.g, over.g), ch(base.b, over.b), 255)
}

#[derive(Clone, Copy)]
pub(crate) struct SettingsPalette {
    pub(crate) colors: ThemeColors,
    pub(crate) window_bg: Hsla,
    pub(crate) sidebar_bg: Hsla,
    pub(crate) section_bg: Hsla,
    pub(crate) control_bg: Hsla,
    pub(crate) control_hover: Hsla,
    pub(crate) border: Hsla,
    pub(crate) accent: Hsla,
    pub(crate) accent_soft: Hsla,
    pub(crate) accent_fg: Hsla,
    pub(crate) text_primary: Hsla,
    pub(crate) text_body: Hsla,
    pub(crate) text_muted: Hsla,
    pub(crate) crit: Hsla,
    pub(crate) crit_fg: Hsla,
}

impl SettingsPalette {
    pub(crate) fn from_state(st: &AppState) -> Self {
        let is_dark = st.cfg.theme != ThemeId::Daylight;
        let custom_rgb = st.cfg.custom_accent_rgb();
        let mut pal = st
            .cfg
            .theme
            .palette(OpacityPreset::Dark, custom_rgb.or(Some(st.windows_accent)));
        if let Some(rgb) = custom_rgb {
            pal = pal.with_accent_rgb(rgb);
        }
        let colors =
            ThemeColors::from_palette_with_options(pal, st.cfg.secondary_contrast, None, 10.0);

        let base = pal.input_fill.with_alpha(255);
        let section_rgba = if is_dark {
            composite_rgb(base, pal.card_fill.with_alpha(150))
        } else {
            CoreRgba::new(255, 255, 255, 255)
        };
        let window_rgba = if is_dark {
            base
        } else {
            CoreRgba::new(241, 244, 249, 255)
        };
        let sidebar_rgba = if is_dark {
            composite_rgb(base, CoreRgba::new(0, 0, 0, 56))
        } else {
            CoreRgba::new(232, 237, 244, 255)
        };
        let control_rgba = composite_rgb(section_rgba, pal.pill.with_alpha(if is_dark { 34 } else { 22 }));
        let hover_rgba = composite_rgb(section_rgba, pal.accent.with_alpha(38));

        let fg_for = |c: CoreRgba| -> Hsla {
            let luma = 0.2126 * f32::from(c.r)
                + 0.7152 * f32::from(c.g)
                + 0.0722 * f32::from(c.b);
            if luma > 165.0 {
                to_hsla(CoreRgba::new(18, 20, 24, 255))
            } else {
                to_hsla(CoreRgba::new(255, 255, 255, 255))
            }
        };
        let accent_fg = fg_for(pal.accent);
        let crit_fg = fg_for(pal.crit);

        Self {
            colors,
            window_bg: to_hsla(window_rgba),
            sidebar_bg: to_hsla(sidebar_rgba),
            section_bg: to_hsla(section_rgba),
            control_bg: to_hsla(control_rgba),
            control_hover: to_hsla(hover_rgba),
            border: colors.divider,
            accent: colors.accent,
            accent_soft: with_alpha(colors.accent, if is_dark { 0.16 } else { 0.12 }),
            accent_fg,
            text_primary: colors.primary,
            text_body: colors.text,
            text_muted: colors.muted,
            crit: colors.crit,
            crit_fg,
        }
    }
}

fn monitor_display_name(m: &MonitorInfo) -> &str {
    let trimmed = m.friendly_name.trim();
    if !trimmed.is_empty() {
        trimmed
    } else {
        m.device_name.as_str()
    }
}

fn monitor_same(a: &MonitorInfo, b: &MonitorInfo) -> bool {
    a.device_name.eq_ignore_ascii_case(&b.device_name)
        && a.device_path.eq_ignore_ascii_case(&b.device_path)
}

/// View-model row for one detected display inside Settings → Layout & Display.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct MonitorPickerRow {
    pub stable_id: String,
    pub friendly_name: String,
    pub kind_label: &'static str,
    pub resolution_dpi_label: String,
    pub is_primary: bool,
    pub is_active: bool,
    pub is_selected: bool,
}

/// View-model for the detected-monitors list and optional offline saved-display notice.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct MonitorPickerModel {
    pub rows: Vec<MonitorPickerRow>,
    pub offline_notice: Option<String>,
}

/// Resolves the fallback stable ID when switching to `LayoutPlacement::Specific` while
/// `cfg.layout_target_id` is empty: prefers the HUD's currently resolved active monitor,
/// falling back to the primary or first connected monitor.
pub(crate) fn default_specific_target_id(
    monitors: &[MonitorInfo],
    cfg: &Config,
    fullscreen: &FullscreenState,
) -> Option<String> {
    resolve_active_monitor(monitors, cfg, fullscreen)
        .or_else(|| monitors.iter().find(|m| m.is_primary))
        .or_else(|| monitors.first())
        .map(|m| monitor_stable_id(m).to_string())
}

/// Builds the Settings → Layout & Display monitor picker rows and offline notice without
/// mutating `cfg.layout_target_id`.
pub(crate) fn build_monitor_picker_model(
    monitors: &[MonitorInfo],
    cfg: &Config,
    fullscreen: &FullscreenState,
) -> MonitorPickerModel {
    let active_mon = resolve_active_monitor(monitors, cfg, fullscreen);
    let specific_target = cfg.layout_target_id.trim();
    let matched_specific = (cfg.layout_placement == LayoutPlacement::Specific
        && !specific_target.is_empty())
    .then(|| find_monitor_by_id(monitors, specific_target))
    .flatten();

    let rows = monitors
        .iter()
        .map(|m| {
            let pct = if m.scale_factor_pct > 0 {
                m.scale_factor_pct
            } else {
                (monitor_dpi_scale(m) * 100.0).round() as u32
            };
            MonitorPickerRow {
                stable_id: monitor_stable_id(m).to_string(),
                friendly_name: monitor_display_name(m).to_string(),
                kind_label: m.kind.as_str(),
                resolution_dpi_label: format!(
                    "{}\u{00D7}{} \u{00B7} {}%",
                    m.bounds.width(),
                    m.bounds.height(),
                    pct
                ),
                is_primary: m.is_primary,
                is_active: active_mon.is_some_and(|a| monitor_same(a, m)),
                is_selected: matched_specific.is_some_and(|s| monitor_same(s, m)),
            }
        })
        .collect();

    let offline_notice = if cfg.layout_placement == LayoutPlacement::Specific
        && !specific_target.is_empty()
        && matched_specific.is_none()
    {
        if let Some(active) = active_mon {
            Some(format!(
                "Saved display offline \u{2014} currently showing on {}",
                monitor_display_name(active)
            ))
        } else {
            Some("Saved display offline \u{2014} no active display detected".to_string())
        }
    } else {
        None
    };

    MonitorPickerModel {
        rows,
        offline_notice,
    }
}

#[derive(Debug, Clone, Copy)]
struct LogicalDisplayCandidate {
    id: DisplayId,
    bounds: Bounds<Pixels>,
    visible_bounds: Bounds<Pixels>,
}

/// Converts a physical `PixelRect` into GPUI's logical display space at `dpi_x`
/// (`gpui_platform_windows` divides physical monitor rects by `dpi_x / 96.0`).
fn pixel_rect_to_logical_bounds(rect: PixelRect, dpi_x: u32) -> Bounds<Pixels> {
    let scale = (dpi_x.max(96) as f32) / 96.0;
    Bounds::new(
        point(px(rect.left as f32 / scale), px(rect.top as f32 / scale)),
        size(
            px(rect.width().max(0) as f32 / scale),
            px(rect.height().max(0) as f32 / scale),
        ),
    )
}

fn bounds_max_edge_delta(a: Bounds<Pixels>, b: Bounds<Pixels>) -> f32 {
    let dx = (a.origin.x.as_f32() - b.origin.x.as_f32()).abs();
    let dy = (a.origin.y.as_f32() - b.origin.y.as_f32()).abs();
    let dw = (a.size.width.as_f32() - b.size.width.as_f32()).abs();
    let dh = (a.size.height.as_f32() - b.size.height.as_f32()).abs();
    dx.max(dy).max(dw).max(dh)
}

/// Matches a `MonitorInfo`'s physical `bounds` / `work_area` at `target_dpi_x` against GPUI's
/// logical display candidates so `WindowOptions::display_id` and `WindowBounds::centered` open
/// directly on the HUD's active monitor on frame 0.
fn match_display_id_from_candidates(
    candidates: &[LogicalDisplayCandidate],
    mon_bounds: PixelRect,
    mon_work_area: PixelRect,
    target_dpi_x: u32,
) -> Option<DisplayId> {
    const MAX_LOGICAL_DELTA_PX: f32 = 2.0;

    let expected_bounds = pixel_rect_to_logical_bounds(mon_bounds, target_dpi_x);
    let expected_visible = pixel_rect_to_logical_bounds(mon_work_area, target_dpi_x);

    candidates
        .iter()
        .filter_map(|cand| {
            let db = bounds_max_edge_delta(cand.bounds, expected_bounds);
            if db > MAX_LOGICAL_DELTA_PX {
                return None;
            }
            let dv = bounds_max_edge_delta(cand.visible_bounds, expected_visible);
            let visible_exact = dv <= MAX_LOGICAL_DELTA_PX;
            Some((cand.id, visible_exact, db + dv))
        })
        .min_by(|a, b| b.1.cmp(&a.1).then_with(|| a.2.total_cmp(&b.2)))
        .map(|(id, _, _)| id)
}

pub(crate) fn match_gpui_display_id(
    displays: &[Rc<dyn PlatformDisplay>],
    mon_bounds: PixelRect,
    mon_work_area: PixelRect,
    target_dpi_x: u32,
) -> Option<DisplayId> {
    let candidates: Vec<LogicalDisplayCandidate> = displays
        .iter()
        .map(|d| LogicalDisplayCandidate {
            id: d.id(),
            bounds: d.bounds(),
            visible_bounds: d.visible_bounds(),
        })
        .collect();
    match_display_id_from_candidates(&candidates, mon_bounds, mon_work_area, target_dpi_x)
}

/// Opens the Settings window if closed, or restores & focuses it if already open.
pub fn open_settings_window(state: &Rc<RefCell<AppState>>, cx: &mut App) {
    let controller = state.borrow().settings.clone();

    // Single-instance check: focus existing window instead of opening duplicates.
    let existing = {
        let slot = controller.active.borrow();
        slot.as_ref().map(|s| (s.window, s.hwnd))
    };
    if let Some((handle, hwnd_opt)) = existing {
        if let Some(hwnd) = hwnd_opt {
            bring_window_to_foreground(hwnd);
        }
        let _ = handle.update(cx, |_, window, _| {
            window.activate_window();
        });
        return;
    }

    if controller.opening.replace(true) {
        return;
    }
    let opening_guard = SettingsOpeningGuard(Rc::clone(&controller.opening));

    let (is_dark, saved_w, saved_h, saved_maximized, target_monitor) = {
        let st = state.borrow();
        let is_dark = st.cfg.theme != ThemeId::Daylight;
        let target = st
            .active_target_monitor()
            .filter(|m| m.work_area.width() > 0 && m.work_area.height() > 0)
            .map(|m| {
                let dpi = if m.dpi_x > 0 {
                    m.dpi_x
                } else {
                    (monitor_dpi_scale(m) * 96.0).round() as u32
                };
                (m.bounds, m.work_area, dpi.max(96))
            });
        (
            is_dark,
            st.cfg.settings_window_width,
            st.cfg.settings_window_height,
            st.cfg.settings_window_maximized,
            target,
        )
    };
    let (wa_logical_w, wa_logical_h) = match target_monitor {
        Some((_, work_area, target_dpi)) => {
            let scale = (target_dpi.max(96) as f32) / 96.0;
            (
                work_area.width().max(0) as f32 / scale,
                work_area.height().max(0) as f32 / scale,
            )
        }
        None => (0.0, 0.0),
    };
    let (target_w, target_h) =
        resolve_settings_window_size(saved_w, saved_h, wa_logical_w, wa_logical_h);
    let opened_bounds = SettingsOpenedBounds {
        width: target_w.round() as u32,
        height: target_h.round() as u32,
        maximized: saved_maximized,
    };
    // Match the HUD's active monitor to GPUI's `DisplayId` and keep `show: true`.
    // In `gpui_platform_windows v0.3.0`, `show: false` stashes `initial_placement` in
    // `WindowsWindowState`, and any subsequent `window.activate_window()` calls
    // `SetWindowPlacement` with that stashed rect—overwriting any `SetWindowPos` move.
    let target_display_id = target_monitor.and_then(|(bounds, work_area, target_dpi)| {
        let displays = cx.displays();
        match_gpui_display_id(&displays, bounds, work_area, target_dpi)
    });
    let window_bounds = Some(WindowBounds::centered(
        target_display_id,
        size(px(target_w), px(target_h)),
        cx,
    ));
    let opts = WindowOptions {
        window_bounds,
        titlebar: Some(gpui::TitlebarOptions {
            title: Some("SlateHUD Settings".into()),
            appears_transparent: false,
            traffic_light_position: None,
        }),
        focus: true,
        show: true,
        kind: WindowKind::Normal,
        is_movable: true,
        is_resizable: true,
        is_minimizable: true,
        display_id: target_display_id,
        window_min_size: Some(size(
            px(SETTINGS_MIN_WIDTH as f32),
            px(SETTINGS_MIN_HEIGHT as f32),
        )),
        window_background: WindowBackgroundAppearance::Opaque,
        ..Default::default()
    };

    let st_open = Rc::clone(state);
    let active_slot_init = Rc::clone(&controller.active);
    let this_handle_cell: Rc<Cell<Option<AnyWindowHandle>>> = Rc::new(Cell::new(None));
    let this_handle_close = Rc::clone(&this_handle_cell);
    let closed_early = Rc::new(Cell::new(false));
    let closed_early_close = Rc::clone(&closed_early);
    struct SettingsWindowMeta {
        hwnd: Option<isize>,
        icon_guard: Option<WindowIconGuard>,
        view: Entity<SettingsView>,
    }

    let meta_cell: Rc<RefCell<Option<SettingsWindowMeta>>> = Rc::new(RefCell::new(None));
    let meta_cell_inner = Rc::clone(&meta_cell);

    let open_task = cx.open_window(opts, move |window, cx| {
        let hwnd = extract_hwnd(window);
        let icon_guard = hwnd.map(|h| {
            let g = apply_window_icon(h);
            set_window_immersive_dark_mode(h, is_dark);
            g
        });

        let active_close = Rc::clone(&active_slot_init);
        let st_close = Rc::clone(&st_open);
        window.on_window_should_close(cx, move |window, cx| {
            closed_early_close.set(true);
            // Never leave global hotkeys suspended if the window closes mid-recording.
            st_close.borrow().tray.set_hotkeys_suspended(false);
            let captured = read_settings_window_bounds(window);
            persist_settings_window_bounds(&st_close, opened_bounds, captured, cx);
            // Flush any pending debounced slider save and release window state (0% idle).
            flush_pending_config_save(&st_close, cx);
            let mut slot = active_close.borrow_mut();
            if let Some(this_handle) = this_handle_close.get()
                && slot.as_ref().is_some_and(|open| open.window == this_handle)
            {
                let _ = slot.take();
            }
            true
        });

        let view = cx.new(|cx| SettingsView::new(Rc::clone(&st_open), cx));
        *meta_cell_inner.borrow_mut() = Some(SettingsWindowMeta {
            hwnd,
            icon_guard,
            view: view.clone(),
        });
        view
    });

    let active_slot_async = Rc::clone(&controller.active);
    cx.spawn(async move |cx: &mut AsyncApp| {
        let _opening = opening_guard;
        let Ok(handle) = open_task.await else {
            return;
        };
        if closed_early.get() {
            return;
        }
        let any_handle: AnyWindowHandle = handle.into();
        let meta = meta_cell.borrow_mut().take();
        let Some(SettingsWindowMeta {
            hwnd,
            icon_guard,
            view,
        }) = meta
        else {
            let _ = any_handle.update(cx, |_, window, _| {
                window.remove_window();
            });
            return;
        };
        this_handle_cell.set(Some(any_handle));
        *active_slot_async.borrow_mut() = Some(OpenSettingsState {
            window: any_handle,
            view,
            hwnd,
            last_is_dark: is_dark,
            opened_bounds,
            _icon_guard: icon_guard,
        });
        if let (Some(h), Some((_, work_area, target_dpi))) = (hwnd, target_monitor) {
            // Refine to exact physical-pixel centering on the HUD's active monitor outside any
            // RefCell/GPUI borrow so cross-monitor WM_DPICHANGED handling cannot re-enter borrowed
            // state (corrects mixed-DPI frames, top/left taskbar offsets, and fallback displays).
            center_window_on_work_area(h, work_area, target_w, target_h, target_dpi);
            let _ = any_handle.update(cx, |_, window, cx| {
                window.bounds_changed(cx);
                window.activate_window();
                if saved_maximized {
                    window.zoom_window();
                }
            });
        } else {
            let _ = any_handle.update(cx, |_, window, _| {
                window.activate_window();
                if saved_maximized {
                    window.zoom_window();
                }
            });
        }
        if let Some(h) = hwnd {
            bring_window_to_foreground(h);
        }
    })
    .detach();
}

/// Cleanly closes and destroys the Settings window if open.
pub fn close_settings_window(state: &Rc<RefCell<AppState>>, cx: &mut App) {
    state.borrow().tray.set_hotkeys_suspended(false);
    let controller = state.borrow().settings.clone();
    let open_opt = controller.active.borrow_mut().take();
    if let Some(open) = open_opt {
        let handle = open.window;
        let opened_bounds = open.opened_bounds;
        let icon_guard = open._icon_guard;
        if let Ok(captured) = handle.update(cx, |_, window, _| read_settings_window_bounds(window))
        {
            persist_settings_window_bounds(state, opened_bounds, captured, cx);
        }
        flush_pending_config_save(state, cx);
        cx.defer(move |cx| {
            drop(icon_guard);
            let _ = handle.update(cx, |_, window, _| {
                window.remove_window();
            });
        });
    } else {
        flush_pending_config_save(state, cx);
    }
}

/// Refreshes the open Settings window (no-op with zero cost when closed).
/// Also syncs the native titlebar dark/light mode when switching to/from `Daylight`.
pub fn notify_settings(state: &Rc<RefCell<AppState>>, cx: &mut App) {
    let (controller, is_dark) = {
        let st = state.borrow();
        (st.settings.clone(), st.cfg.theme != ThemeId::Daylight)
    };
    if !controller.is_open() {
        return;
    }
    let (entity_id, hwnd_to_update) = {
        let mut slot = controller.active.borrow_mut();
        let Some(open) = slot.as_mut() else {
            return;
        };
        let hwnd_upd = if open.last_is_dark != is_dark {
            open.last_is_dark = is_dark;
            open.hwnd
        } else {
            None
        };
        (open.view.entity_id(), hwnd_upd)
    };
    if let Some(hwnd) = hwnd_to_update {
        set_window_immersive_dark_mode(hwnd, is_dark);
    }
    cx.notify(entity_id);
}

/// Applies the result of a background Start Menu shortcut install/remove to the open Settings window.
pub fn apply_shortcut_result(
    state: &Rc<RefCell<AppState>>,
    res: ShortcutTaskResult,
    cx: &mut App,
) {
    let view_opt = {
        let controller = state.borrow().settings.clone();
        let slot = controller.active.borrow();
        slot.as_ref().map(|s| s.view.clone())
    };
    if let Some(view) = view_opt {
        view.update(cx, |this, cx| {
            this.shortcut_installed_cached = res.installed;
            this.shortcut_status_note = Some((res.message, res.is_error));
            cx.notify();
        });
    }
}

/// Refreshes all text inputs inside the open Settings window after a full config replacement
/// (no-op with zero cost when closed).
pub fn refresh_all_settings_inputs(state: &Rc<RefCell<AppState>>, cx: &mut App) {
    let view_opt = {
        let controller = state.borrow().settings.clone();
        let slot = controller.active.borrow();
        slot.as_ref().map(|s| s.view.clone())
    };
    if let Some(view) = view_opt {
        view.update(cx, |this, cx| {
            for sec in [
                SettingsSection::Appearance,
                SettingsSection::LayoutDisplay,
                SettingsSection::SystemDisks,
                SettingsSection::NetworkDns,
                SettingsSection::MediaVisualizer,
                SettingsSection::AppsGamesNotes,
            ] {
                this.refresh_section_inputs(sec, cx);
            }
            cx.notify();
        });
    }
}

pub struct SettingsView {
    state: Rc<RefCell<AppState>>,
    tray: Rc<SystemTray>,
    section: SettingsSection,
    scroll_handle: ScrollHandle,
    root_focus_handle: FocusHandle,
    initial_focus_pending: bool,
    app_icon: Arc<Image>,

    // Live-synced inline text inputs (created once for the lifetime of the open window).
    accent_hex_input: Entity<InlineTextInput>,
    profile_name_input: Entity<InlineTextInput>,
    drives_input: Entity<InlineTextInput>,
    dns_input: Entity<InlineTextInput>,
    media_target_input: Entity<InlineTextInput>,
    games_folder_input: Entity<InlineTextInput>,
    extra_game_folder_input: Entity<InlineTextInput>,

    // Slider track bounds (persisted across renders for click/drag math).
    opacity_track_bounds: Rc<Cell<(f32, f32)>>,
    radius_track_bounds: Rc<Cell<(f32, f32)>>,

    // Global hotkey chord recorder state (always resumed on exit / tab switch / Drop).
    recording_hotkey: Option<HotkeyAction>,
    hotkey_record_hint: Option<String>,

    // Inline feedback messages strictly scoped to Settings controls.
    accent_hex_error: Option<String>,
    accent_preview_rgb: Option<(u8, u8, u8)>,
    profile_note: Option<(String, bool)>,
    drives_note: Option<(String, bool)>,
    dns_input_error: Option<String>,
    media_target_note: Option<String>,
    games_folder_note: Option<String>,
    shortcut_status_note: Option<(String, bool)>,
    reset_confirm_pending: bool,
    updates_notes_expanded: bool,
    autostart_cached: bool,
    shortcut_installed_cached: bool,
    exe_path_display: String,
    shortcut_path_display: String,
}

impl Drop for SettingsView {
    fn drop(&mut self) {
        if self.recording_hotkey.take().is_some() {
            self.tray.set_hotkeys_suspended(false);
        }
    }
}

fn is_pure_modifier_key(key_lower: &str) -> bool {
    matches!(
        key_lower,
        "control"
            | "ctrl"
            | "shift"
            | "alt"
            | "platform"
            | "super"
            | "meta"
            | "win"
            | "windows"
            | "capslock"
            | "numlock"
    )
}

/// Maps a GPUI keystroke into a validated `HotkeySpec`, restoring `MOD_SHIFT` when GPUI's
/// Windows backend substitutes shifted punctuation/digit symbols (e.g. `Ctrl+Shift+1` -> `"!"`).
pub(crate) fn keystroke_to_hotkey_spec(
    control: bool,
    alt: bool,
    shift: bool,
    platform: bool,
    key: &str,
) -> Result<HotkeySpec, String> {
    let mut modifiers = 0u32;
    if control {
        modifiers |= MOD_CONTROL;
    }
    if alt {
        modifiers |= MOD_ALT;
    }
    if shift {
        modifiers |= MOD_SHIFT;
    }
    if platform {
        modifiers |= MOD_WIN;
    }

    let base_key = match key {
        "!" => {
            modifiers |= MOD_SHIFT;
            "1"
        }
        "@" => {
            modifiers |= MOD_SHIFT;
            "2"
        }
        "#" => {
            modifiers |= MOD_SHIFT;
            "3"
        }
        "$" => {
            modifiers |= MOD_SHIFT;
            "4"
        }
        "%" => {
            modifiers |= MOD_SHIFT;
            "5"
        }
        "^" => {
            modifiers |= MOD_SHIFT;
            "6"
        }
        "&" => {
            modifiers |= MOD_SHIFT;
            "7"
        }
        "*" => {
            modifiers |= MOD_SHIFT;
            "8"
        }
        "(" => {
            modifiers |= MOD_SHIFT;
            "9"
        }
        ")" => {
            modifiers |= MOD_SHIFT;
            "0"
        }
        "~" => {
            modifiers |= MOD_SHIFT;
            "`"
        }
        "_" => {
            modifiers |= MOD_SHIFT;
            "-"
        }
        "+" => {
            modifiers |= MOD_SHIFT;
            "="
        }
        "{" => {
            modifiers |= MOD_SHIFT;
            "["
        }
        "}" => {
            modifiers |= MOD_SHIFT;
            "]"
        }
        "|" => {
            modifiers |= MOD_SHIFT;
            "\\"
        }
        ":" => {
            modifiers |= MOD_SHIFT;
            ";"
        }
        "\"" => {
            modifiers |= MOD_SHIFT;
            "'"
        }
        "<" => {
            modifiers |= MOD_SHIFT;
            ","
        }
        ">" => {
            modifiers |= MOD_SHIFT;
            "."
        }
        "?" => {
            modifiers |= MOD_SHIFT;
            "/"
        }
        other => other,
    };

    let vk = parse_key_token(base_key).ok_or_else(|| {
        "Unsupported key \u{2014} try A\u{2013}Z, 0\u{2013}9, F1\u{2013}F24, navigation, or punctuation keys."
            .to_string()
    })?;

    if modifiers == 0 && !is_f13_to_f24(vk) {
        return Err(
            "Include a modifier (Ctrl, Alt, Shift, or Win), or press F13\u{2013}F24.".to_string(),
        );
    }

    Ok(HotkeySpec { modifiers, vk })
}

impl SettingsView {
    fn new(state: Rc<RefCell<AppState>>, cx: &mut Context<Self>) -> Self {
        let (tray, colors, accent_hex, drives_str, media_target, games_folder, resolved_games) = {
            let st = state.borrow();
            (
                Rc::clone(&st.tray),
                SettingsPalette::from_state(&st).colors,
                st.cfg.custom_accent_hex.clone().unwrap_or_default(),
                st.cfg.disk_drives.join(", "),
                st.cfg.media_launch_target.clone(),
                st.cfg.games_folder.clone(),
                st.resolved_games_folder().to_string_lossy().into_owned(),
            )
        };

        let make_input = |id: &'static str, placeholder: &str, cx: &mut Context<Self>| {
            cx.new(|cx| {
                InlineTextInput::new(
                    id,
                    placeholder,
                    TextInputOptions {
                        show_clear_button: true,
                        clear_on_right_click: true,
                        height_px: 28.0,
                        font_px: 12.0,
                        leading_search_icon: false,
                    },
                    colors,
                    1.0,
                    cx,
                )
            })
        };

        let accent_hex_input = cx.new(|cx| {
            InlineTextInput::new(
                "settings-accent-hex-input",
                "#RRGGBB",
                TextInputOptions {
                    show_clear_button: false,
                    clear_on_right_click: true,
                    height_px: 28.0,
                    font_px: 12.0,
                    leading_search_icon: false,
                },
                colors,
                1.0,
                cx,
            )
        });
        accent_hex_input.update(cx, |inp, cx| inp.set_text(accent_hex, cx));

        let profile_name_input = make_input("settings-profile-name-input", "Profile name...", cx);

        let drives_input = make_input("settings-drives-input", "C, D, E", cx);
        drives_input.update(cx, |inp, cx| inp.set_text(drives_str, cx));

        let dns_input = make_input("settings-custom-dns-input", "label=1.1.1.1,1.0.0.1", cx);

        let media_target_input = make_input(
            "settings-media-target-input",
            "Executable path or URI (blank = auto)",
            cx,
        );
        media_target_input.update(cx, |inp, cx| inp.set_text(media_target, cx));

        let games_folder_input = make_input(
            "settings-games-folder-input",
            &format!("Default: {resolved_games}"),
            cx,
        );
        games_folder_input.update(cx, |inp, cx| inp.set_text(games_folder, cx));

        let extra_game_folder_input =
            make_input("settings-extra-folder-input", r"D:\MoreGames", cx);

        // Wire custom accent hex live validation, Enter commit, and valid-blur commit.
        {
            let weak_chg = cx.entity().downgrade();
            let weak_sub = cx.entity().downgrade();
            let weak_foc = cx.entity().downgrade();
            accent_hex_input.update(cx, |inp, _| {
                inp.set_callbacks(
                    Some(Rc::new(move |raw, cx| {
                        let _ = weak_chg.update(cx, |this, cx| this.on_accent_hex_change(&raw, cx));
                    })),
                    Some(Rc::new(move |raw, _window, cx| {
                        let _ = weak_sub.update(cx, |this, cx| this.apply_accent_hex(&raw, cx));
                    })),
                    None,
                    Some(Rc::new(move |focused, cx| {
                        if !focused {
                            let weak = weak_foc.clone();
                            cx.defer(move |cx| {
                                let _ = weak.update(cx, |this, cx| this.commit_accent_hex_if_valid(cx));
                            });
                        }
                    })),
                );
            });
        }

        // Wire Enter-to-submit callbacks.
        {
            let weak = cx.entity().downgrade();
            profile_name_input.update(cx, |inp, _| {
                inp.set_callbacks(
                    None,
                    Some(Rc::new(move |raw, _window, cx| {
                        let _ = weak.update(cx, |this, cx| this.save_current_profile(&raw, cx));
                    })),
                    None,
                    None,
                );
            });
        }
        {
            let weak = cx.entity().downgrade();
            drives_input.update(cx, |inp, _| {
                inp.set_callbacks(
                    None,
                    Some(Rc::new(move |raw, _window, cx| {
                        let _ = weak.update(cx, |this, cx| this.apply_drives_text(&raw, cx));
                    })),
                    None,
                    None,
                );
            });
        }
        {
            let weak = cx.entity().downgrade();
            dns_input.update(cx, |inp, _| {
                inp.set_callbacks(
                    None,
                    Some(Rc::new(move |raw, _window, cx| {
                        let _ = weak.update(cx, |this, cx| this.add_custom_dns(&raw, cx));
                    })),
                    None,
                    None,
                );
            });
        }
        {
            let weak = cx.entity().downgrade();
            media_target_input.update(cx, |inp, _| {
                inp.set_callbacks(
                    None,
                    Some(Rc::new(move |raw, _window, cx| {
                        let _ = weak.update(cx, |this, cx| this.save_media_target(&raw, cx));
                    })),
                    None,
                    None,
                );
            });
        }
        {
            let weak = cx.entity().downgrade();
            games_folder_input.update(cx, |inp, _| {
                inp.set_callbacks(
                    None,
                    Some(Rc::new(move |raw, _window, cx| {
                        let _ = weak.update(cx, |this, cx| this.save_games_folder(&raw, cx));
                    })),
                    None,
                    None,
                );
            });
        }
        {
            let weak = cx.entity().downgrade();
            extra_game_folder_input.update(cx, |inp, _| {
                inp.set_callbacks(
                    None,
                    Some(Rc::new(move |raw, _window, cx| {
                        let _ = weak.update(cx, |this, cx| this.add_extra_games_folder(&raw, cx));
                    })),
                    None,
                    None,
                );
            });
        }

        let exe_path_display = std::env::current_exe()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|_| "Unknown".to_string());
        let shortcut_path_display = start_menu_shortcut_path()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|_| r"%APPDATA%\Microsoft\Windows\Start Menu\Programs\SlateHUD.lnk".to_string());

        Self {
            state,
            tray,
            section: SettingsSection::Appearance,
            scroll_handle: ScrollHandle::new(),
            root_focus_handle: cx.focus_handle(),
            initial_focus_pending: true,
            app_icon: Arc::new(Image::from_bytes(ImageFormat::Png, APP_ICON_64_PNG.to_vec())),
            accent_hex_input,
            profile_name_input,
            drives_input,
            dns_input,
            media_target_input,
            games_folder_input,
            extra_game_folder_input,
            opacity_track_bounds: Rc::new(Cell::new((0.0, 0.0))),
            radius_track_bounds: Rc::new(Cell::new((0.0, 0.0))),
            recording_hotkey: None,
            hotkey_record_hint: None,
            accent_hex_error: None,
            accent_preview_rgb: None,
            profile_note: None,
            drives_note: None,
            dns_input_error: None,
            media_target_note: None,
            games_folder_note: None,
            shortcut_status_note: None,
            reset_confirm_pending: false,
            updates_notes_expanded: false,
            autostart_cached: is_autostart_enabled(),
            shortcut_installed_cached: is_start_menu_shortcut_installed(),
            exe_path_display,
            shortcut_path_display,
        }
    }

    fn sync_input_themes(&self, colors: ThemeColors, cx: &mut Context<Self>) {
        for inp in [
            &self.accent_hex_input,
            &self.profile_name_input,
            &self.drives_input,
            &self.dns_input,
            &self.media_target_input,
            &self.games_folder_input,
            &self.extra_game_folder_input,
        ] {
            inp.update(cx, |i, _| i.set_theme(colors, 1.0));
        }
    }

    fn on_accent_hex_change(&mut self, raw: &str, cx: &mut Context<Self>) {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            self.accent_hex_error = None;
            self.accent_preview_rgb = None;
            self.accent_hex_input.update(cx, |inp, _| inp.set_invalid(false));
        } else {
            match parse_accent_hex(trimmed) {
                Ok(rgb) => {
                    self.accent_hex_error = None;
                    self.accent_preview_rgb = Some(rgb);
                    self.accent_hex_input.update(cx, |inp, _| inp.set_invalid(false));
                }
                Err(err) => {
                    self.accent_hex_error = Some(err);
                    self.accent_preview_rgb = None;
                    self.accent_hex_input.update(cx, |inp, _| inp.set_invalid(true));
                }
            }
        }
        cx.notify();
    }

    fn apply_accent_hex(&mut self, raw: &str, cx: &mut Context<Self>) {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            self.clear_accent_hex(cx);
            return;
        }
        let Some(norm) = normalize_accent_hex(trimmed) else {
            self.accent_hex_error = Some("Use 6 hex digits (#RRGGBB)".to_string());
            self.accent_preview_rgb = None;
            self.accent_hex_input.update(cx, |inp, _| inp.set_invalid(true));
            cx.notify();
            return;
        };
        let st = Rc::clone(&self.state);
        let norm_apply = norm.clone();
        mutate_config(&st, cx, |c| {
            c.custom_accent_hex = Some(norm_apply);
        });
        self.accent_hex_error = None;
        self.accent_preview_rgb = None;
        self.accent_hex_input.update(cx, |inp, cx| {
            inp.set_invalid(false);
            inp.set_text(norm, cx);
        });
        cx.notify();
    }

    fn commit_accent_hex_if_valid(&mut self, cx: &mut Context<Self>) {
        let raw = self.accent_hex_input.read(cx).text().to_string();
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return;
        }
        let Some(norm) = normalize_accent_hex(trimmed) else {
            return;
        };
        let already = self.state.borrow().cfg.custom_accent_hex.as_deref() == Some(norm.as_str());
        if !already {
            self.apply_accent_hex(&norm, cx);
        }
    }

    fn clear_accent_hex(&mut self, cx: &mut Context<Self>) {
        let st = Rc::clone(&self.state);
        mutate_config(&st, cx, |c| {
            c.custom_accent_hex = None;
        });
        self.accent_hex_error = None;
        self.accent_preview_rgb = None;
        self.accent_hex_input.update(cx, |inp, cx| {
            inp.set_invalid(false);
            inp.set_text("", cx);
        });
        cx.notify();
    }

    fn apply_workspace_profile(&mut self, name: String, cx: &mut Context<Self>) {
        let st = Rc::clone(&self.state);
        mutate_config(&st, cx, |c| {
            let _ = c.apply_profile(&name);
        });
        self.profile_note = None;
        self.refresh_section_inputs(SettingsSection::Appearance, cx);
        cx.notify();
    }

    fn save_current_profile(&mut self, raw: &str, cx: &mut Context<Self>) {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            self.profile_note = Some(("Enter a profile name first.".to_string(), true));
            cx.notify();
            return;
        }
        let snap_opt = {
            let st = self.state.borrow();
            let exists = st
                .cfg
                .profiles
                .iter()
                .any(|p| p.name.eq_ignore_ascii_case(trimmed));
            if !exists && st.cfg.profiles.len() >= MAX_PROFILES {
                self.profile_note = Some((
                    format!("Profile limit reached ({MAX_PROFILES}). Delete one to add another."),
                    true,
                ));
                cx.notify();
                return;
            }
            st.cfg.snapshot_current_as_profile(trimmed)
        };
        let Some(snap) = snap_opt else {
            self.profile_note = Some(("Enter a valid profile name.".to_string(), true));
            cx.notify();
            return;
        };
        let saved_name = snap.name.clone();
        let active_name = saved_name.clone();
        let st = Rc::clone(&self.state);
        let mut saved = false;
        mutate_config(&st, cx, |c| {
            if c.upsert_profile(snap) {
                c.active_profile = active_name;
                saved = true;
            }
        });
        if saved {
            self.profile_name_input
                .update(cx, |inp, cx| inp.set_text("", cx));
            self.profile_note = Some((format!("Saved profile \"{saved_name}\"."), false));
        } else {
            self.profile_note = Some((format!("Profile limit reached ({MAX_PROFILES})."), true));
        }
        cx.notify();
    }

    fn update_active_profile(&mut self, cx: &mut Context<Self>) {
        let snap_opt = {
            let st = self.state.borrow();
            let active = st.cfg.active_profile.trim();
            if active.is_empty() {
                None
            } else {
                st.cfg.snapshot_current_as_profile(active)
            }
        };
        let Some(snap) = snap_opt else {
            return;
        };
        let updated_name = snap.name.clone();
        let active_name = updated_name.clone();
        let st = Rc::clone(&self.state);
        mutate_config(&st, cx, |c| {
            if c.upsert_profile(snap) {
                c.active_profile = active_name;
            }
        });
        self.profile_note = Some((format!("Updated profile \"{updated_name}\"."), false));
        cx.notify();
    }

    fn delete_active_profile(&mut self, cx: &mut Context<Self>) {
        let target = self.state.borrow().cfg.active_profile.trim().to_string();
        if target.is_empty() {
            return;
        }
        let st = Rc::clone(&self.state);
        let mut deleted = false;
        mutate_config(&st, cx, |c| {
            deleted = c.delete_profile(&target);
        });
        if deleted {
            self.profile_note = Some((format!("Deleted profile \"{target}\"."), false));
        }
        cx.notify();
    }

    fn reset_profiles_defaults(&mut self, cx: &mut Context<Self>) {
        let st = Rc::clone(&self.state);
        mutate_config(&st, cx, |c| c.reset_profiles_to_defaults());
        self.profile_name_input
            .update(cx, |inp, cx| inp.set_text("", cx));
        self.profile_note = Some((
            "Restored starter profiles (Dev, Gaming, Minimal).".to_string(),
            false,
        ));
        cx.notify();
    }

    fn apply_drives_text(&mut self, raw: &str, cx: &mut Context<Self>) {
        let mut parsed = Vec::new();
        for tok in raw.split([',', ';', ' ', '\t']) {
            let letter = tok
                .trim()
                .trim_end_matches(['\\', '/'])
                .trim_end_matches(':')
                .to_ascii_uppercase();
            if letter.is_empty() {
                continue;
            }
            if letter.len() == 1 && letter.as_bytes()[0].is_ascii_alphabetic() {
                if !parsed.iter().any(|d| d == &letter) {
                    parsed.push(letter);
                }
            } else {
                self.drives_note = Some((format!("Invalid drive token: '{tok}'"), true));
                cx.notify();
                return;
            }
        }
        if parsed.is_empty() {
            self.drives_note = Some(("Enter at least one drive letter (e.g. C, D, E).".to_string(), true));
            cx.notify();
            return;
        }
        let formatted = parsed.join(", ");
        let st = Rc::clone(&self.state);
        mutate_config(&st, cx, |c| {
            c.disk_drives = parsed;
        });
        self.drives_input.update(cx, |inp, cx| inp.set_text(formatted.clone(), cx));
        self.drives_note = Some((format!("Applied drives: {formatted}"), false));
        cx.notify();
    }

    fn add_custom_dns(&mut self, raw: &str, cx: &mut Context<Self>) {
        let entry = match parse_custom_dns_input(raw) {
            Ok(e) => e,
            Err(err) => {
                self.dns_input_error = Some(err);
                cx.notify();
                return;
            }
        };
        let st = Rc::clone(&self.state);
        mutate_config(&st, cx, |c| {
            c.net_custom_dns
                .retain(|x| !x.name.eq_ignore_ascii_case(&entry.name));
            c.net_custom_dns.push(entry);
        });
        self.dns_input_error = None;
        self.dns_input.update(cx, |inp, cx| inp.set_text("", cx));
        cx.notify();
    }

    fn save_media_target(&mut self, raw: &str, cx: &mut Context<Self>) {
        let trimmed = raw.trim().to_string();
        let st = Rc::clone(&self.state);
        mutate_config(&st, cx, |c| {
            c.media_launch_target = trimmed.clone();
        });
        self.media_target_note = Some(if trimmed.is_empty() {
            "Cleared (auto-detect music player).".to_string()
        } else {
            "Saved music player target.".to_string()
        });
        cx.notify();
    }

    fn save_games_folder(&mut self, raw: &str, cx: &mut Context<Self>) {
        let trimmed = raw.trim().to_string();
        let st = Rc::clone(&self.state);
        mutate_config(&st, cx, |c| {
            c.games_folder = trimmed.clone();
        });
        self.games_folder_note = Some(if trimmed.is_empty() {
            "Using default/auto Games folder (scanning).".to_string()
        } else {
            format!("Saved & scanning: {trimmed}")
        });
        cx.notify();
    }

    fn add_extra_games_folder(&mut self, raw: &str, cx: &mut Context<Self>) {
        let trimmed = raw.trim().to_string();
        if trimmed.is_empty() {
            return;
        }
        let st = Rc::clone(&self.state);
        mutate_config(&st, cx, |c| {
            if !c
                .extra_games_folders
                .iter()
                .any(|f| f.eq_ignore_ascii_case(&trimmed))
            {
                c.extra_games_folders.push(trimmed);
            }
        });
        self.extra_game_folder_input
            .update(cx, |inp, cx| inp.set_text("", cx));
        cx.notify();
    }

    fn toggle_autostart(&mut self, cx: &mut Context<Self>) {
        let next = !is_autostart_enabled();
        match set_autostart_enabled(next) {
            Ok(()) => {
                self.autostart_cached = next;
                self.state.borrow().tray.set_autostart_enabled(next);
            }
            Err(err) => {
                self.shortcut_status_note = Some((format!("Startup update failed: {err:#}"), true));
            }
        }
        cx.notify();
    }

    fn toggle_start_menu_shortcut(&mut self, cx: &mut Context<Self>) {
        if self.state.borrow().spawn_toggle_start_menu_shortcut() {
            cx.notify();
        }
    }

    fn reload_layout(&self, cx: &mut Context<Self>) {
        reload_layout_shell(&self.state, "settings_reload", cx);
    }

    fn start_hotkey_recording(
        &mut self,
        action: HotkeyAction,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.recording_hotkey == Some(action) {
            self.cancel_hotkey_recording(cx);
            return;
        }
        self.recording_hotkey = Some(action);
        self.hotkey_record_hint = None;
        self.root_focus_handle.focus(window, cx);
        self.tray.set_hotkeys_suspended(true);
        cx.notify();
    }

    fn cancel_hotkey_recording(&mut self, cx: &mut Context<Self>) {
        let was_recording = self.recording_hotkey.take().is_some();
        let had_hint = self.hotkey_record_hint.take().is_some();
        if was_recording {
            self.tray.set_hotkeys_suspended(false);
        }
        if was_recording || had_hint {
            cx.notify();
        }
    }

    fn clear_hotkey_binding(&mut self, action: HotkeyAction, cx: &mut Context<Self>) {
        let resume = if self.recording_hotkey == Some(action) {
            self.recording_hotkey = None;
            self.hotkey_record_hint = None;
            true
        } else {
            false
        };
        let st = Rc::clone(&self.state);
        mutate_config(&st, cx, |c| c.set_hotkey_binding(action, String::new()));
        if resume {
            self.tray.set_hotkeys_suspended(false);
        }
        cx.notify();
    }

    fn handle_hotkey_recording_key(
        &mut self,
        action: HotkeyAction,
        ev: &KeyDownEvent,
        cx: &mut Context<Self>,
    ) {
        cx.stop_propagation();
        let ks = &ev.keystroke;
        let mods = ks.modifiers;
        let key_lower = ks.key.to_ascii_lowercase();

        if key_lower == "escape" {
            self.cancel_hotkey_recording(cx);
            return;
        }
        if is_pure_modifier_key(&key_lower) {
            return;
        }
        if (key_lower == "backspace" || key_lower == "delete")
            && !mods.control
            && !mods.alt
            && !mods.shift
            && !mods.platform
        {
            self.recording_hotkey = None;
            self.hotkey_record_hint = None;
            let st = Rc::clone(&self.state);
            mutate_config(&st, cx, |c| c.set_hotkey_binding(action, String::new()));
            self.tray.set_hotkeys_suspended(false);
            cx.notify();
            return;
        }

        match keystroke_to_hotkey_spec(mods.control, mods.alt, mods.shift, mods.platform, &ks.key) {
            Ok(spec) => {
                let chord = format_hotkey(&spec);
                self.recording_hotkey = None;
                self.hotkey_record_hint = None;
                let st = Rc::clone(&self.state);
                mutate_config(&st, cx, |c| c.assign_hotkey_dedup(action, chord));
                self.tray.set_hotkeys_suspended(false);
                cx.notify();
            }
            Err(hint) => {
                self.hotkey_record_hint = Some(hint);
                cx.notify();
            }
        }
    }

    fn refresh_section_inputs(&mut self, sec: SettingsSection, cx: &mut Context<Self>) {
        match sec {
            SettingsSection::Appearance => {
                let hex = self
                    .state
                    .borrow()
                    .cfg
                    .custom_accent_hex
                    .clone()
                    .unwrap_or_default();
                self.accent_hex_input.update(cx, |inp, cx| {
                    inp.set_invalid(false);
                    inp.set_text(hex, cx);
                });
                self.accent_hex_error = None;
                self.accent_preview_rgb = None;
            }
            SettingsSection::SystemDisks => {
                let drives_str = self.state.borrow().cfg.disk_drives.join(", ");
                self.drives_input
                    .update(cx, |inp, cx| inp.set_text(drives_str, cx));
                self.drives_note = None;
            }
            SettingsSection::NetworkDns => {
                self.dns_input.update(cx, |inp, cx| inp.set_text("", cx));
                self.dns_input_error = None;
            }
            SettingsSection::MediaVisualizer => {
                let target = self.state.borrow().cfg.media_launch_target.clone();
                self.media_target_input
                    .update(cx, |inp, cx| inp.set_text(target, cx));
                self.media_target_note = None;
            }
            SettingsSection::AppsGamesNotes => {
                let games_folder = self.state.borrow().cfg.games_folder.clone();
                self.games_folder_input
                    .update(cx, |inp, cx| inp.set_text(games_folder, cx));
                self.extra_game_folder_input
                    .update(cx, |inp, cx| inp.set_text("", cx));
                self.games_folder_note = None;
            }
            SettingsSection::LayoutDisplay => {
                self.profile_name_input
                    .update(cx, |inp, cx| inp.set_text("", cx));
                self.profile_note = None;
            }
            SettingsSection::AppStartup => {}
        }
    }

    fn reset_section(&mut self, sec: SettingsSection, cx: &mut Context<Self>) {
        let prev_tidy = self.state.borrow().cfg.desktop_tidy;
        let st = Rc::clone(&self.state);
        mutate_config(&st, cx, |c| match sec {
            SettingsSection::Appearance => c.reset_appearance(),
            SettingsSection::LayoutDisplay => c.reset_layout(),
            SettingsSection::SystemDisks => c.reset_system_disks(),
            SettingsSection::NetworkDns => c.reset_network(),
            SettingsSection::MediaVisualizer => c.reset_media_visualizer(),
            SettingsSection::AppsGamesNotes => c.reset_apps_games_notes(),
            SettingsSection::AppStartup => {}
        });
        if sec == SettingsSection::AppsGamesNotes {
            let next_tidy = self.state.borrow().cfg.desktop_tidy;
            if prev_tidy != next_tidy {
                apply_desktop_tidy_async(next_tidy);
            }
        }
        self.refresh_section_inputs(sec, cx);
        cx.notify();
    }

    fn confirm_reset_all(&mut self, cx: &mut Context<Self>) {
        self.reset_confirm_pending = false;
        let st = Rc::clone(&self.state);
        reset_config_to_defaults(&st, cx);
        for sec in [
            SettingsSection::Appearance,
            SettingsSection::LayoutDisplay,
            SettingsSection::SystemDisks,
            SettingsSection::NetworkDns,
            SettingsSection::MediaVisualizer,
            SettingsSection::AppsGamesNotes,
        ] {
            self.refresh_section_inputs(sec, cx);
        }
        cx.notify();
    }

    fn cycle_ping_host(&self, cx: &mut Context<Self>) {
        mutate_config(&self.state, cx, |c| c.cycle_ping_host());
    }

    // -----------------------------------------------------------------------
    // Section builders
    // -----------------------------------------------------------------------

    fn render_appearance(&self, pal: SettingsPalette, cx: &mut Context<Self>) -> gpui::Div {
        let (
            theme,
            opacity,
            opacity_override,
            effective_opacity_pct,
            card_radius,
            custom_accent_hex,
            ui_scale,
            card_style,
            animations,
            text_scale,
            contrast,
            tabular,
            win_accent,
            matched_presets,
        ) = {
            let st = self.state.borrow();
            (
                st.cfg.theme,
                st.cfg.opacity_preset,
                st.cfg.card_opacity_override,
                st.cfg.effective_card_opacity_pct(),
                st.cfg.card_corner_radius,
                st.cfg.custom_accent_hex.clone(),
                st.cfg.ui_scale,
                st.cfg.stat_card_style,
                st.cfg.ui_animations,
                st.cfg.text_scale,
                st.cfg.secondary_contrast,
                st.cfg.tabular_numbers,
                st.windows_accent,
                [
                    st.cfg.matches_preset(QuickPreset::SlateDefault),
                    st.cfg.matches_preset(QuickPreset::Minimal),
                    st.cfg.matches_preset(QuickPreset::HighReadability),
                ],
            )
        };

        let mut presets_row = div().w_full().flex().flex_row().gap(px(8.0));
        for (idx, &preset) in QuickPreset::ALL.iter().enumerate() {
            let active = matched_presets[idx];
            presets_row = presets_row.child(
                div()
                    .id(("settings-quick-preset", idx))
                    .flex_1()
                    .min_w_0()
                    .h(px(30.0))
                    .px(px(10.0))
                    .rounded(px(7.0))
                    .bg(if active { pal.accent_soft } else { pal.control_bg })
                    .border_1()
                    .border_color(if active { pal.accent } else { pal.border })
                    .flex()
                    .items_center()
                    .justify_center()
                    .text_size(px(11.5))
                    .font_weight(if active {
                        FontWeight::SEMIBOLD
                    } else {
                        FontWeight::NORMAL
                    })
                    .text_color(if active { pal.accent } else { pal.text_body })
                    .whitespace_nowrap()
                    .cursor_pointer()
                    .tooltip(TextTooltip::factory(preset.tooltip(), pal.colors))
                    .hover(move |s| {
                        s.bg(if active {
                            pal.accent_soft
                        } else {
                            pal.control_hover
                        })
                    })
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, _, _, cx| {
                            cx.stop_propagation();
                            let st_p = Rc::clone(&this.state);
                            mutate_config(&st_p, cx, |c| c.apply_preset(preset));
                            this.refresh_section_inputs(SettingsSection::Appearance, cx);
                        }),
                    )
                    .child(preset.label()),
            );
        }

        // 3×3 Theme Swatch Grid
        let mut grid = div().w_full().flex().flex_col().gap(px(8.0));
        for row_chunk in ThemeId::ALL.chunks(3) {
            let mut row = div().w_full().flex().flex_row().gap(px(8.0));
            for &id in row_chunk {
                let selected = id == theme;
                let preview = id.palette(OpacityPreset::Dark, Some(win_accent));
                let card_bg = to_hsla(preview.card_fill.with_alpha(255));
                let accent_c = to_hsla(preview.accent);
                let h2_c = to_hsla(preview.history2);
                let warn_c = to_hsla(preview.warn);
                let stroke_c = to_hsla(preview.card_stroke);
                let st_t = Rc::clone(&self.state);
                let border_c = if selected { pal.accent } else { pal.border };
                let swatch_bg = if selected { pal.accent_soft } else { pal.control_bg };

                row = row.child(
                    div()
                        .id(("settings-theme", id as usize))
                        .flex_1()
                        .min_w_0()
                        .p(px(8.0))
                        .rounded(px(8.0))
                        .bg(swatch_bg)
                        .border_1()
                        .border_color(border_c)
                        .cursor_pointer()
                        .hover(move |s| {
                            s.bg(if selected {
                                pal.accent_soft
                            } else {
                                pal.control_hover
                            })
                        })
                        .on_mouse_down(MouseButton::Left, move |_, _, cx| {
                            cx.stop_propagation();
                            mutate_config(&st_t, cx, |c| c.theme = id);
                        })
                        .flex()
                        .flex_col()
                        .gap(px(6.0))
                        .child(
                            div()
                                .w_full()
                                .h(px(28.0))
                                .px(px(7.0))
                                .rounded(px(5.0))
                                .bg(card_bg)
                                .border_1()
                                .border_color(stroke_c)
                                .flex()
                                .flex_row()
                                .items_center()
                                .justify_between()
                                .child(
                                    div()
                                        .w(px(34.0))
                                        .h(px(5.0))
                                        .rounded(px(3.0))
                                        .bg(accent_c),
                                )
                                .child(
                                    div()
                                        .flex()
                                        .flex_row()
                                        .gap(px(4.0))
                                        .child(dot(accent_c, 7.0))
                                        .child(dot(h2_c, 7.0))
                                        .child(dot(warn_c, 7.0)),
                                ),
                        )
                        .child(
                            div()
                                .w_full()
                                .flex()
                                .flex_row()
                                .items_center()
                                .justify_between()
                                .gap(px(4.0))
                                .child(
                                    div()
                                        .min_w_0()
                                        .overflow_hidden()
                                        .whitespace_nowrap()
                                        .text_ellipsis()
                                        .text_size(px(11.5))
                                        .font_weight(if selected {
                                            FontWeight::SEMIBOLD
                                        } else {
                                            FontWeight::NORMAL
                                        })
                                        .text_color(if selected {
                                            pal.text_primary
                                        } else {
                                            pal.text_body
                                        })
                                        .child(id.display_name()),
                                )
                                .when(selected, |d| {
                                    d.child(
                                        div()
                                            .flex_shrink_0()
                                            .font_family(FONT_ICON)
                                            .text_size(px(10.0))
                                            .text_color(pal.accent)
                                            .child("\u{E73E}"),
                                    )
                                }),
                        ),
                );
            }
            grid = grid.child(row);
        }

        let st_op = Rc::clone(&self.state);
        let st_op_set = Rc::clone(&self.state);
        let st_op_rel = Rc::clone(&self.state);
        let st_op_dec = Rc::clone(&self.state);
        let st_op_inc = Rc::clone(&self.state);
        let st_rad_set = Rc::clone(&self.state);
        let st_rad_rel = Rc::clone(&self.state);
        let st_rad_dec = Rc::clone(&self.state);
        let st_rad_inc = Rc::clone(&self.state);
        let st_sc = Rc::clone(&self.state);
        let st_cs = Rc::clone(&self.state);
        let st_an = Rc::clone(&self.state);
        let st_ts_dec = Rc::clone(&self.state);
        let st_ts_inc = Rc::clone(&self.state);
        let st_ct = Rc::clone(&self.state);
        let st_tb = Rc::clone(&self.state);

        let opacity_seg = segmented_control(
            "settings-opacity",
            &[
                (
                    "Dark",
                    opacity_override.is_none() && opacity == OpacityPreset::Dark,
                    OpacityPreset::Dark,
                ),
                (
                    "Translucent",
                    opacity_override.is_none() && opacity == OpacityPreset::Translucent,
                    OpacityPreset::Translucent,
                ),
                (
                    "Glass",
                    opacity_override.is_none() && opacity == OpacityPreset::Glass,
                    OpacityPreset::Glass,
                ),
            ],
            pal,
            move |val, cx| {
                mutate_config(&st_op, cx, |c| {
                    c.opacity_preset = val;
                    c.card_opacity_override = None;
                });
            },
        );
        let preset_name = match opacity {
            OpacityPreset::Dark => "Dark",
            OpacityPreset::Translucent => "Translucent",
            OpacityPreset::Glass => "Glass",
        };
        let daylight_hint = if theme == ThemeId::Daylight {
            " Daylight applies a readable light-surface floor."
        } else {
            ""
        };
        let opacity_desc = match opacity_override {
            Some(pct) => format!("Custom override ({pct}%). Click a preset pill to revert.{daylight_hint}"),
            None => format!("Using {preset_name} preset ({effective_opacity_pct}%). Adjust slider for custom opacity.{daylight_hint}"),
        };
        let opacity_norm = ((f32::from(effective_opacity_pct) - f32::from(MIN_CARD_OPACITY_PCT))
            / f32::from(MAX_CARD_OPACITY_PCT - MIN_CARD_OPACITY_PCT))
        .clamp(0.0, 1.0);
        let opacity_slider = slider_control(
            "settings-card-opacity",
            opacity_norm,
            &format!("{effective_opacity_pct}%"),
            opacity_override.is_some(),
            Rc::clone(&self.opacity_track_bounds),
            pal,
            move |norm, cx| {
                let pct = (f32::from(MIN_CARD_OPACITY_PCT)
                    + norm * f32::from(MAX_CARD_OPACITY_PCT - MIN_CARD_OPACITY_PCT))
                .round() as u8;
                mutate_config_deferred_save(&st_op_set, cx, |c| {
                    c.card_opacity_override =
                        Some(pct.clamp(MIN_CARD_OPACITY_PCT, MAX_CARD_OPACITY_PCT));
                });
            },
            move |cx| flush_pending_config_save(&st_op_rel, cx),
            move |cx| {
                mutate_config(&st_op_dec, cx, |c| {
                    let cur = c.effective_card_opacity_pct();
                    c.card_opacity_override = Some(cur.saturating_sub(5).max(MIN_CARD_OPACITY_PCT));
                });
            },
            move |cx| {
                mutate_config(&st_op_inc, cx, |c| {
                    let cur = c.effective_card_opacity_pct();
                    c.card_opacity_override = Some(
                        cur.saturating_add(5)
                            .clamp(MIN_CARD_OPACITY_PCT, MAX_CARD_OPACITY_PCT),
                    );
                });
            },
        );

        let radius_norm =
            (f32::from(card_radius) / f32::from(MAX_CARD_CORNER_RADIUS)).clamp(0.0, 1.0);
        let radius_slider = slider_control(
            "settings-card-radius",
            radius_norm,
            &format!("{card_radius} px"),
            true,
            Rc::clone(&self.radius_track_bounds),
            pal,
            move |norm, cx| {
                let r = (norm * f32::from(MAX_CARD_CORNER_RADIUS)).round() as u8;
                mutate_config_deferred_save(&st_rad_set, cx, |c| {
                    c.card_corner_radius = r.min(MAX_CARD_CORNER_RADIUS);
                });
            },
            move |cx| flush_pending_config_save(&st_rad_rel, cx),
            move |cx| {
                mutate_config(&st_rad_dec, cx, |c| {
                    c.card_corner_radius = c.card_corner_radius.saturating_sub(1);
                });
            },
            move |cx| {
                mutate_config(&st_rad_inc, cx, |c| {
                    c.card_corner_radius = (c.card_corner_radius + 1).min(MAX_CARD_CORNER_RADIUS);
                });
            },
        );

        let swatch_color = self
            .accent_preview_rgb
            .map(|(r, g, b)| to_hsla(CoreRgba::new(r, g, b, 255)))
            .unwrap_or(pal.accent);
        let has_accent_override = custom_accent_hex.is_some();
        let accent_desc = if let Some(ref hex) = custom_accent_hex {
            format!("Override active ({hex}); overrides theme & Windows Accent Sync.")
        } else {
            "Enter #RRGGBB and press Enter to override theme accent.".to_string()
        };
        let accent_controls = div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(6.0))
            .child(
                div()
                    .flex_shrink_0()
                    .w(px(24.0))
                    .h(px(24.0))
                    .rounded(px(5.0))
                    .bg(swatch_color)
                    .border_1()
                    .border_color(pal.border),
            )
            .child(div().w(px(108.0)).child(self.accent_hex_input.clone()))
            .when(has_accent_override, |d| {
                d.child(action_button(
                    "settings-accent-hex-clear",
                    "Clear",
                    false,
                    pal,
                    cx.listener(|this, _, _, cx| this.clear_accent_hex(cx)),
                ))
            });

        let mut accent_row_block = div()
            .w_full()
            .flex()
            .flex_col()
            .gap(px(4.0))
            .child(setting_row(pal, "Custom accent color", &accent_desc, accent_controls));
        if let Some(ref err) = self.accent_hex_error {
            accent_row_block = accent_row_block.child(
                div()
                    .text_size(px(10.5))
                    .text_color(with_alpha(pal.crit, 0.90))
                    .child(err.clone()),
            );
        }

        let scale_seg = segmented_control(
            "settings-scale",
            &[
                ("Compact", ui_scale == UiScale::Compact, UiScale::Compact),
                ("Readable", ui_scale == UiScale::Readable, UiScale::Readable),
            ],
            pal,
            move |val, cx| mutate_config(&st_sc, cx, |c| c.ui_scale = val),
        );
        let style_seg = segmented_control(
            "settings-card-style",
            &[
                ("Modern", card_style == StatCardStyle::Modern, StatCardStyle::Modern),
                ("Classic", card_style == StatCardStyle::Classic, StatCardStyle::Classic),
            ],
            pal,
            move |val, cx| mutate_config(&st_cs, cx, |c| c.stat_card_style = val),
        );
        let contrast_seg = segmented_control(
            "settings-secondary-contrast",
            &[
                ("Standard", contrast == SecondaryContrast::Standard, SecondaryContrast::Standard),
                ("High", contrast == SecondaryContrast::High, SecondaryContrast::High),
                ("Max", contrast == SecondaryContrast::Max, SecondaryContrast::Max),
            ],
            pal,
            move |val, cx| mutate_config(&st_ct, cx, |c| c.secondary_contrast = val),
        );
        let text_scale_label = format!("{}%", (text_scale * 100.0).round() as u32);

        div()
            .flex()
            .flex_col()
            .gap(px(12.0))
            .child(section_card(pal, "Quick Presets").child(presets_row))
            .child(section_card(pal, "Theme").child(grid))
            .child(
                section_card(pal, "Surface & Typography")
                    .child(accent_row_block)
                    .child(hairline(pal))
                    .child(setting_row(
                        pal,
                        "Opacity preset",
                        "Pure alpha-blended card backgrounds (no DWM blur/acrylic).",
                        opacity_seg,
                    ))
                    .child(hairline(pal))
                    .child(setting_row(
                        pal,
                        "Card opacity",
                        &opacity_desc,
                        opacity_slider,
                    ))
                    .child(hairline(pal))
                    .child(setting_row(
                        pal,
                        "Card corner radius",
                        "Desktop card rounding (0 px sharp to 24 px pill corners).",
                        radius_slider,
                    ))
                    .child(hairline(pal))
                    .child(setting_row(
                        pal,
                        "UI scale",
                        "Scales typography, spacing, and card dimensions across the suite.",
                        scale_seg,
                    ))
                    .child(hairline(pal))
                    .child(setting_row(
                        pal,
                        "Text size multiplier",
                        "Independent widget typography scale (90% to 120%, step 5%).",
                        stepper_control(
                            "settings-text-scale",
                            &text_scale_label,
                            pal,
                            move |cx| {
                                mutate_config(&st_ts_dec, cx, |c| {
                                    c.text_scale = (c.text_scale - 0.05).max(0.90);
                                });
                            },
                            move |cx| {
                                mutate_config(&st_ts_inc, cx, |c| {
                                    c.text_scale = (c.text_scale + 0.05).min(1.20);
                                });
                            },
                        ),
                    ))
                    .child(hairline(pal))
                    .child(setting_row(
                        pal,
                        "Secondary text contrast",
                        "Lifts secondary labels and muted hints on both dark and light themes.",
                        contrast_seg,
                    ))
                    .child(hairline(pal))
                    .child(setting_row(
                        pal,
                        "Tabular numbers",
                        "Uses equal-width figures for live stats so values never jitter horizontally.",
                        toggle_switch("settings-tabular-nums", tabular, pal, move |cx| {
                            mutate_config(&st_tb, cx, |c| c.tabular_numbers = !c.tabular_numbers);
                        }),
                    ))
                    .child(hairline(pal))
                    .child(setting_row(
                        pal,
                        "Card style",
                        "Modern rounded layout or classic compact telemetry layout.",
                        style_seg,
                    ))
                    .child(hairline(pal))
                    .child(setting_row(
                        pal,
                        "UI animations",
                        "Smooth ease-out bar tweening on updates (0 FPS when settled).",
                        toggle_switch("settings-ui-animations", animations, pal, move |cx| {
                            mutate_config(&st_an, cx, |c| c.ui_animations = !c.ui_animations);
                        }),
                    )),
            )
    }

    fn render_layout(&self, pal: SettingsPalette, cx: &mut Context<Self>) -> impl IntoElement {
        let (
            profiles,
            active_profile,
            placement,
            wrap,
            move_on_max,
            mon_count,
            picker_model,
            has_battery,
            show_system,
            show_disks,
            show_network,
            show_battery,
            show_now_playing,
            show_visualizer,
            show_apps,
            show_games,
            show_notes,
            vis_auto_hide,
        ) = {
            let st = self.state.borrow();
            (
                st.cfg.profiles.clone(),
                st.cfg.active_profile.clone(),
                st.cfg.layout_placement,
                st.cfg.layout_wrap,
                st.cfg.layout_move_on_maximized,
                st.monitors.len(),
                build_monitor_picker_model(&st.monitors, &st.cfg, &st.fullscreen),
                st.battery.has_battery,
                st.cfg.show_system,
                st.cfg.show_disks,
                st.cfg.show_network,
                st.cfg.show_battery,
                st.cfg.show_now_playing,
                st.cfg.show_visualizer,
                st.cfg.show_apps,
                st.cfg.show_games,
                st.cfg.show_notes,
                st.cfg.visualizer_auto_hide,
            )
        };
        let has_active_profile = !active_profile.trim().is_empty();
        let mut profiles_row = div()
            .w_full()
            .flex()
            .flex_row()
            .flex_wrap()
            .gap(px(6.0));
        if profiles.is_empty() {
            profiles_row = profiles_row.child(
                div()
                    .text_size(px(11.0))
                    .text_color(pal.text_muted)
                    .child("No profiles saved. Enter a name below or click Reset defaults."),
            );
        } else {
            for (idx, profile) in profiles.iter().enumerate() {
                let is_active = has_active_profile
                    && profile.name.eq_ignore_ascii_case(active_profile.trim());
                let name_click = profile.name.clone();
                let tip = profile_summary_tooltip(profile);
                profiles_row = profiles_row.child(
                    div()
                        .id(("settings-workspace-profile", idx))
                        .h(px(28.0))
                        .px(px(10.0))
                        .rounded(px(7.0))
                        .bg(if is_active {
                            pal.accent_soft
                        } else {
                            pal.control_bg
                        })
                        .border_1()
                        .border_color(if is_active { pal.accent } else { pal.border })
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(5.0))
                        .text_size(px(11.5))
                        .font_weight(if is_active {
                            FontWeight::SEMIBOLD
                        } else {
                            FontWeight::NORMAL
                        })
                        .text_color(if is_active {
                            pal.accent
                        } else {
                            pal.text_body
                        })
                        .whitespace_nowrap()
                        .cursor_pointer()
                        .tooltip(TextTooltip::factory(tip, pal.colors))
                        .hover(move |s| {
                            s.bg(if is_active {
                                pal.accent_soft
                            } else {
                                pal.control_hover
                            })
                        })
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(move |this, _, _, cx| {
                                cx.stop_propagation();
                                this.apply_workspace_profile(name_click.clone(), cx);
                            }),
                        )
                        .when(is_active, |d| {
                            d.child(
                                div()
                                    .flex_shrink_0()
                                    .font_family(FONT_ICON)
                                    .text_size(px(10.0))
                                    .text_color(pal.accent)
                                    .child("\u{E73E}"),
                            )
                        })
                        .child(profile.name.clone()),
                );
            }
        }

        let mut profiles_card = section_card(pal, "Workspace Profiles")
            .child(
                div()
                    .text_size(px(11.0))
                    .text_color(pal.text_muted)
                    .child("Bundle visible cards, theme, opacity, and target monitor into fast-switchable profiles (also accessible from the system tray and Cycle profile hotkey)."),
            )
            .child(profiles_row)
            .child(
                div()
                    .w_full()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(8.0))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .child(self.profile_name_input.clone()),
                    )
                    .child(action_button(
                        "settings-profile-save",
                        "Save current",
                        true,
                        pal,
                        cx.listener(|this, _, _, cx| {
                            let raw = this.profile_name_input.read(cx).text().to_string();
                            this.save_current_profile(&raw, cx);
                        }),
                    )),
            );

        if let Some((ref msg, is_err)) = self.profile_note {
            profiles_card = profiles_card.child(
                div()
                    .text_size(px(11.0))
                    .text_color(if is_err { pal.crit } else { pal.accent })
                    .child(msg.clone()),
            );
        }

        profiles_card = profiles_card.child(
            div()
                .w_full()
                .flex()
                .flex_row()
                .flex_wrap()
                .items_center()
                .gap(px(6.0))
                .child(action_button_disabled(
                    "settings-profile-update",
                    "Update active",
                    !has_active_profile,
                    pal,
                    cx.listener(|this, _, _, cx| this.update_active_profile(cx)),
                ))
                .child(action_button_disabled(
                    "settings-profile-delete",
                    "Delete active",
                    !has_active_profile,
                    pal,
                    cx.listener(|this, _, _, cx| this.delete_active_profile(cx)),
                ))
                .child(action_button(
                    "settings-profile-reset",
                    "Reset defaults",
                    false,
                    pal,
                    cx.listener(|this, _, _, cx| this.reset_profiles_defaults(cx)),
                )),
        );

        let st_pl = Rc::clone(&self.state);
        let st_wr = Rc::clone(&self.state);
        let st_mv = Rc::clone(&self.state);
        let st_vah = Rc::clone(&self.state);

        let placement_seg = segmented_control(
            "settings-placement",
            &[
                ("Auto", placement == LayoutPlacement::Auto, LayoutPlacement::Auto),
                (
                    "External",
                    placement == LayoutPlacement::External,
                    LayoutPlacement::External,
                ),
                (
                    "Laptop",
                    placement == LayoutPlacement::Laptop,
                    LayoutPlacement::Laptop,
                ),
                (
                    "Specific",
                    placement == LayoutPlacement::Specific,
                    LayoutPlacement::Specific,
                ),
            ],
            pal,
            move |val, cx| {
                let fallback_id = if val == LayoutPlacement::Specific {
                    let st = st_pl.borrow();
                    default_specific_target_id(&st.monitors, &st.cfg, &st.fullscreen)
                } else {
                    None
                };
                mutate_config(&st_pl, cx, |c| {
                    c.layout_placement = val;
                    if val == LayoutPlacement::Specific
                        && c.layout_target_id.trim().is_empty()
                        && let Some(id) = fallback_id
                    {
                        c.layout_target_id = id;
                    }
                });
            },
        );

        let mut monitor_list = div().w_full().flex().flex_col().gap(px(5.0));
        if picker_model.rows.is_empty() {
            monitor_list = monitor_list.child(
                div()
                    .w_full()
                    .px(px(10.0))
                    .py(px(6.0))
                    .rounded(px(6.0))
                    .bg(pal.control_bg)
                    .border_1()
                    .border_color(pal.border)
                    .text_size(px(11.0))
                    .text_color(pal.text_muted)
                    .child("No active displays detected."),
            );
        } else {
            for (idx, row) in picker_model.rows.into_iter().enumerate() {
                let selected = row.is_selected;
                let st_row = Rc::clone(&self.state);
                let target_id = row.stable_id;
                let badge = |text: &'static str, accent_styled: bool| {
                    div()
                        .flex_shrink_0()
                        .px(px(5.5))
                        .py(px(1.0))
                        .rounded(px(4.0))
                        .bg(if accent_styled {
                            pal.accent_soft
                        } else {
                            pal.section_bg
                        })
                        .border_1()
                        .border_color(if accent_styled {
                            pal.accent
                        } else {
                            pal.border
                        })
                        .text_size(px(9.5))
                        .font_weight(if accent_styled {
                            FontWeight::SEMIBOLD
                        } else {
                            FontWeight::MEDIUM
                        })
                        .text_color(if accent_styled {
                            pal.accent
                        } else {
                            pal.text_muted
                        })
                        .whitespace_nowrap()
                        .child(text)
                };

                monitor_list = monitor_list.child(
                    div()
                        .id(("settings-monitor-row", idx))
                        .w_full()
                        .min_w_0()
                        .px(px(10.0))
                        .py(px(6.0))
                        .rounded(px(6.0))
                        .bg(if selected {
                            pal.accent_soft
                        } else {
                            pal.control_bg
                        })
                        .border_1()
                        .border_color(if selected { pal.accent } else { pal.border })
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap(px(8.0))
                        .cursor_pointer()
                        .hover(move |s| {
                            s.bg(if selected {
                                pal.accent_soft
                            } else {
                                pal.control_hover
                            })
                        })
                        .on_mouse_down(MouseButton::Left, move |_, _, cx| {
                            cx.stop_propagation();
                            let id = target_id.clone();
                            mutate_config(&st_row, cx, |c| {
                                c.layout_placement = LayoutPlacement::Specific;
                                c.layout_target_id = id;
                            });
                        })
                        .child(
                            div()
                                .min_w_0()
                                .flex_1()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(6.0))
                                .child(dot(if selected { pal.accent } else { pal.border }, 6.5))
                                .child(
                                    div()
                                        .min_w_0()
                                        .overflow_hidden()
                                        .whitespace_nowrap()
                                        .text_ellipsis()
                                        .text_size(px(12.0))
                                        .font_weight(if selected {
                                            FontWeight::SEMIBOLD
                                        } else {
                                            FontWeight::MEDIUM
                                        })
                                        .text_color(if selected {
                                            pal.text_primary
                                        } else {
                                            pal.text_body
                                        })
                                        .child(row.friendly_name),
                                )
                                .child(badge(row.kind_label, false))
                                .when(row.is_primary, |d| d.child(badge("Primary", false)))
                                .when(row.is_active, |d| d.child(badge("Active", true))),
                        )
                        .child(
                            div()
                                .flex_shrink_0()
                                .text_size(px(11.0))
                                .text_color(pal.text_muted)
                                .whitespace_nowrap()
                                .child(row.resolution_dpi_label),
                        ),
                );
            }
        }
        if let Some(notice) = picker_model.offline_notice {
            monitor_list = monitor_list.child(
                div()
                    .w_full()
                    .px(px(9.0))
                    .py(px(5.0))
                    .rounded(px(5.0))
                    .bg(pal.accent_soft)
                    .border_1()
                    .border_color(with_alpha(pal.accent, 0.35))
                    .text_size(px(11.0))
                    .text_color(pal.text_body)
                    .child(notice),
            );
        }

        let wrap_seg = segmented_control(
            "settings-wrap",
            &[("Single row", !wrap, false), ("Wrap", wrap, true)],
            pal,
            move |val, cx| mutate_config(&st_wr, cx, |c| c.layout_wrap = val),
        );

        let reload_btn = action_button(
            "settings-reload-layout",
            "Reload Layout",
            false,
            pal,
            cx.listener(|this, _, _, cx| this.reload_layout(cx)),
        );

        let card_chip = |id: &'static str, label: &'static str, on: bool, setter: fn(&mut slate_core::Config)| {
            let st_c = Rc::clone(&self.state);
            div()
                .id(id)
                .px(px(10.0))
                .h(px(28.0))
                .rounded(px(6.0))
                .bg(if on { pal.accent_soft } else { pal.control_bg })
                .border_1()
                .border_color(if on { pal.accent } else { pal.border })
                .flex()
                .flex_row()
                .items_center()
                .gap(px(5.0))
                .text_size(px(11.5))
                .font_weight(if on {
                    FontWeight::SEMIBOLD
                } else {
                    FontWeight::NORMAL
                })
                .text_color(if on { pal.accent } else { pal.text_muted })
                .cursor_pointer()
                .hover(move |s| s.bg(if on { pal.accent_soft } else { pal.control_hover }))
                .on_mouse_down(MouseButton::Left, move |_, _, cx| {
                    cx.stop_propagation();
                    mutate_config(&st_c, cx, setter);
                })
                .child(dot(if on { pal.accent } else { pal.border }, 6.5))
                .child(label)
        };

        let cards_section = section_card(pal, "Cards")
            .child(
                div()
                    .text_size(px(11.0))
                    .text_color(pal.text_muted)
                    .child(if has_battery {
                        "Show or hide individual cards; hidden cards reflow cleanly with 0% overhead."
                    } else {
                        "Show or hide individual cards; hidden cards reflow cleanly (Battery auto-hides on desktops)."
                    }),
            )
            .child(
                div()
                    .w_full()
                    .flex()
                    .flex_row()
                    .flex_wrap()
                    .gap(px(6.0))
                    .child(card_chip("card-vis-sys", "System", show_system, |c| c.show_system = !c.show_system))
                    .child(card_chip("card-vis-disks", "Disks", show_disks, |c| c.show_disks = !c.show_disks))
                    .child(card_chip("card-vis-net", "Network", show_network, |c| c.show_network = !c.show_network))
                    .child(card_chip("card-vis-batt", "Battery", show_battery, |c| c.show_battery = !c.show_battery))
                    .child(card_chip("card-vis-np", "Now Playing", show_now_playing, |c| c.show_now_playing = !c.show_now_playing))
                    .child(card_chip("card-vis-vis", "Visualizer", show_visualizer, |c| c.show_visualizer = !c.show_visualizer))
                    .child(card_chip("card-vis-apps", "Apps", show_apps, |c| c.show_apps = !c.show_apps))
                    .child(card_chip("card-vis-games", "Game Hub", show_games, |c| c.show_games = !c.show_games))
                    .child(card_chip("card-vis-notes", "Notes", show_notes, |c| c.show_notes = !c.show_notes)),
            )
            .child(hairline(pal))
            .child(setting_row(
                pal,
                "Auto-hide Visualizer on silence",
                "Hides the Visualizer card when audio is idle and slides APPS up to close the gap.",
                toggle_switch("settings-vis-autohide", vis_auto_hide, pal, move |cx| {
                    mutate_config(&st_vah, cx, |c| {
                        c.visualizer_auto_hide = !c.visualizer_auto_hide;
                    });
                }),
            ));

        div()
            .flex()
            .flex_col()
            .gap(px(12.0))
            .child(profiles_card)
            .child(
                section_card(pal, "Monitor & Placement")
                    .child(
                        div()
                            .w_full()
                            .flex()
                            .flex_col()
                            .gap(px(8.0))
                            .child(setting_row(
                                pal,
                                "Monitor target",
                                &format!("{mon_count} display(s) detected."),
                                placement_seg,
                            ))
                            .child(monitor_list),
                    )
                    .child(hairline(pal))
                    .child(setting_row(
                        pal,
                        "Row layout",
                        "Keep all cards on one row or wrap across two rows.",
                        wrap_seg,
                    ))
                    .child(hairline(pal))
                    .child(setting_row(
                        pal,
                        "Move on maximized",
                        "Shift cards to the secondary monitor when an app is maximized.",
                        toggle_switch("settings-move-max", move_on_max, pal, move |cx| {
                            mutate_config(&st_mv, cx, |c| {
                                c.layout_move_on_maximized = !c.layout_move_on_maximized;
                            });
                        }),
                    )),
            )
            .child(cards_section)
            .child(
                section_card(pal, "Maintenance").child(setting_row(
                    pal,
                    "Re-pin desktop cards",
                    "Re-probes displays, re-pins visible HWNDs above the wallpaper, and recalculates layout.",
                    reload_btn,
                )),
            )
    }

    fn render_system_disks(&self, pal: SettingsPalette, cx: &mut Context<Self>) -> impl IntoElement {
        let (
            provider,
            ext_shm,
            lhm,
            sys_hist,
            binary,
            disp_mode,
            io_scale,
            warn_on,
            temp_warn,
            temp_crit,
            disk_warn,
            disk_crit,
        ) = {
            let st = self.state.borrow();
            (
                st.cfg.sys_sensor_provider,
                st.cfg.sys_external_sensors_enabled,
                st.cfg.sys_lhm_enabled,
                st.cfg.sys_history,
                st.cfg.disk_binary_units,
                st.cfg.disk_display_mode,
                st.cfg.disk_io_scale,
                st.cfg.warning_colors_enabled,
                st.cfg.temp_warn_c,
                st.cfg.temp_crit_c,
                st.cfg.disk_warn_pct,
                st.cfg.disk_crit_pct,
            )
        };

        let st_pr = Rc::clone(&self.state);
        let st_ext = Rc::clone(&self.state);
        let st_lhm = Rc::clone(&self.state);
        let st_sh = Rc::clone(&self.state);
        let st_bin = Rc::clone(&self.state);
        let st_dm = Rc::clone(&self.state);
        let st_io = Rc::clone(&self.state);
        let st_wc = Rc::clone(&self.state);
        let st_tw_d = Rc::clone(&self.state);
        let st_tw_i = Rc::clone(&self.state);
        let st_tc_d = Rc::clone(&self.state);
        let st_tc_i = Rc::clone(&self.state);
        let st_dw_d = Rc::clone(&self.state);
        let st_dw_i = Rc::clone(&self.state);
        let st_dc_d = Rc::clone(&self.state);
        let st_dc_i = Rc::clone(&self.state);

        let provider_seg = segmented_control(
            "settings-sensor-provider",
            &[
                ("Auto", provider == SensorProvider::Auto, SensorProvider::Auto),
                ("HWiNFO", provider == SensorProvider::HwInfo, SensorProvider::HwInfo),
                (
                    "Afterburner",
                    provider == SensorProvider::Afterburner,
                    SensorProvider::Afterburner,
                ),
                ("LHM", provider == SensorProvider::Lhm, SensorProvider::Lhm),
                ("NVML", provider == SensorProvider::Nvml, SensorProvider::Nvml),
            ],
            pal,
            move |val, cx| mutate_config(&st_pr, cx, |c| c.sys_sensor_provider = val),
        );
        let units_seg = segmented_control(
            "settings-disk-units",
            &[("Binary (1024)", binary, true), ("Decimal (1000)", !binary, false)],
            pal,
            move |val, cx| mutate_config(&st_bin, cx, |c| c.disk_binary_units = val),
        );
        let display_seg = segmented_control(
            "settings-disk-display",
            &[
                (
                    "% + free",
                    disp_mode == DiskDisplayMode::PercentAndFree,
                    DiskDisplayMode::PercentAndFree,
                ),
                (
                    "Free only",
                    disp_mode == DiskDisplayMode::FreeOnly,
                    DiskDisplayMode::FreeOnly,
                ),
            ],
            pal,
            move |val, cx| mutate_config(&st_dm, cx, |c| c.disk_display_mode = val),
        );
        let io_seg = segmented_control(
            "settings-disk-io-scale",
            &[
                ("Log", io_scale == DiskIoScale::Log, DiskIoScale::Log),
                ("Linear", io_scale == DiskIoScale::Linear, DiskIoScale::Linear),
            ],
            pal,
            move |val, cx| mutate_config(&st_io, cx, |c| c.disk_io_scale = val),
        );

        let apply_drives_btn = action_button(
            "settings-drives-apply",
            "Apply",
            true,
            pal,
            cx.listener(|this, _, _, cx| {
                let raw = this.drives_input.read(cx).text().to_string();
                this.apply_drives_text(&raw, cx);
            }),
        );

        let mut disks_card = section_card(pal, "Disks")
            .child(
                div()
                    .w_full()
                    .flex()
                    .flex_col()
                    .gap(px(6.0))
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(1.5))
                            .child(
                                div()
                                    .text_size(px(12.5))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(pal.text_body)
                                    .child("Configured drives"),
                            )
                            .child(
                                div()
                                    .text_size(px(11.0))
                                    .text_color(pal.text_muted)
                                    .child("Comma-separated drive letters to monitor (e.g. C, D, E)."),
                            ),
                    )
                    .child(
                        div()
                            .w_full()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(8.0))
                            .child(div().flex_1().min_w_0().child(self.drives_input.clone()))
                            .child(apply_drives_btn),
                    ),
            );
        if let Some((ref msg, is_err)) = self.drives_note {
            disks_card = disks_card.child(
                div()
                    .text_size(px(11.0))
                    .text_color(if is_err { pal.crit } else { pal.accent })
                    .child(msg.clone()),
            );
        }

        disks_card = disks_card
            .child(hairline(pal))
            .child(setting_row(pal, "Capacity units", "Windows Explorer binary (1024) or SI decimal (1000).", units_seg))
            .child(hairline(pal))
            .child(setting_row(pal, "Disk display", "Show used percent + free space, or free space only.", display_seg))
            .child(hairline(pal))
            .child(setting_row(pal, "I/O bar scale", "Logarithmic reveals small activity; linear tracks peak bandwidth.", io_seg));

        div()
            .flex()
            .flex_col()
            .gap(px(12.0))
            .child(
                section_card(pal, "System Sensors")
                    .child(
                        div()
                            .w_full()
                            .flex()
                            .flex_col()
                            .gap(px(6.0))
                            .child(
                                div()
                                    .text_size(px(12.5))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(pal.text_body)
                                    .child("Sensor priority"),
                            )
                            .child(provider_seg),
                    )
                    .child(hairline(pal))
                    .child(setting_row(
                        pal,
                        "External shared-memory sensors",
                        "Probe HWiNFO and MSI Afterburner shared memory locally.",
                        toggle_switch("settings-ext-shm", ext_shm, pal, move |cx| {
                            mutate_config(&st_ext, cx, |c| {
                                c.sys_external_sensors_enabled = !c.sys_external_sensors_enabled;
                            });
                        }),
                    ))
                    .child(hairline(pal))
                    .child(setting_row(
                        pal,
                        "LibreHardwareMonitor HTTP",
                        "Poll local loopback endpoint (127.0.0.1 / localhost / [::1]).",
                        toggle_switch("settings-lhm-http", lhm, pal, move |cx| {
                            mutate_config(&st_lhm, cx, |c| c.sys_lhm_enabled = !c.sys_lhm_enabled);
                        }),
                    ))
                    .child(hairline(pal))
                    .child(setting_row(
                        pal,
                        "CPU / GPU history sparklines",
                        "Render 60-second dual trend sparklines inside the System card.",
                        toggle_switch("settings-sys-hist", sys_hist, pal, move |cx| {
                            mutate_config(&st_sh, cx, |c| c.sys_history = !c.sys_history);
                        }),
                    )),
            )
            .child(disks_card)
            .child(
                section_card(pal, "Alert Thresholds")
                    .child(setting_row(
                        pal,
                        "Dynamic warning colors",
                        "Tint hot CPU/GPU rows and full drives amber (#F59E0B) or red (#EF4444).",
                        toggle_switch("settings-warn-colors", warn_on, pal, move |cx| {
                            mutate_config(&st_wc, cx, |c| {
                                c.warning_colors_enabled = !c.warning_colors_enabled;
                            });
                        }),
                    ))
                    .child(hairline(pal))
                    .child(setting_row(
                        pal,
                        "Temperature warning",
                        "Amber thermal threshold for CPU/GPU (50\u{00B0}C to 95\u{00B0}C).",
                        stepper_control(
                            "settings-temp-warn",
                            &format!("{temp_warn}\u{00B0}C"),
                            pal,
                            move |cx| {
                                mutate_config(&st_tw_d, cx, |c| {
                                    c.temp_warn_c = c.temp_warn_c.saturating_sub(1).max(50);
                                });
                            },
                            move |cx| {
                                mutate_config(&st_tw_i, cx, |c| {
                                    c.temp_warn_c = (c.temp_warn_c + 1).min(95);
                                });
                            },
                        ),
                    ))
                    .child(hairline(pal))
                    .child(setting_row(
                        pal,
                        "Temperature critical",
                        "Red thermal threshold (60\u{00B0}C to 105\u{00B0}C, at least warn + 5\u{00B0}C).",
                        stepper_control(
                            "settings-temp-crit",
                            &format!("{temp_crit}\u{00B0}C"),
                            pal,
                            move |cx| {
                                mutate_config(&st_tc_d, cx, |c| {
                                    c.temp_crit_c = c.temp_crit_c.saturating_sub(1);
                                });
                            },
                            move |cx| {
                                mutate_config(&st_tc_i, cx, |c| {
                                    c.temp_crit_c = (c.temp_crit_c + 1).min(105);
                                });
                            },
                        ),
                    ))
                    .child(hairline(pal))
                    .child(setting_row(
                        pal,
                        "Disk warning",
                        "Amber drive usage threshold (60% to 95%).",
                        stepper_control(
                            "settings-disk-warn",
                            &format!("{disk_warn}%"),
                            pal,
                            move |cx| {
                                mutate_config(&st_dw_d, cx, |c| {
                                    c.disk_warn_pct = c.disk_warn_pct.saturating_sub(1).max(60);
                                });
                            },
                            move |cx| {
                                mutate_config(&st_dw_i, cx, |c| {
                                    c.disk_warn_pct = (c.disk_warn_pct + 1).min(95);
                                });
                            },
                        ),
                    ))
                    .child(hairline(pal))
                    .child(setting_row(
                        pal,
                        "Disk critical",
                        "Red drive usage threshold (70% to 99%, at least warn + 3%).",
                        stepper_control(
                            "settings-disk-crit",
                            &format!("{disk_crit}%"),
                            pal,
                            move |cx| {
                                mutate_config(&st_dc_d, cx, |c| {
                                    c.disk_crit_pct = c.disk_crit_pct.saturating_sub(1);
                                });
                            },
                            move |cx| {
                                mutate_config(&st_dc_i, cx, |c| {
                                    c.disk_crit_pct = (c.disk_crit_pct + 1).min(99);
                                });
                            },
                        ),
                    )),
            )
    }

    fn render_network_dns(&self, pal: SettingsPalette, cx: &mut Context<Self>) -> impl IntoElement {
        let (
            privacy,
            scale_mode,
            net_hist,
            ping_on,
            ping_host,
            dns_mode,
            dns_servers,
            custom_dns,
            adapter,
            dns_note,
        ) = {
            let st = self.state.borrow();
            (
                st.cfg.privacy_mode,
                st.cfg.net_traffic_scale,
                st.cfg.net_history,
                st.cfg.net_ping_enabled,
                st.cfg.effective_ping_host().to_string(),
                st.network.dns.mode,
                st.network.dns.servers.clone(),
                st.cfg.net_custom_dns.clone(),
                st.network.adapter_alias.clone(),
                st.dns_status_note.clone(),
            )
        };

        let st_pv = Rc::clone(&self.state);
        let st_sc = Rc::clone(&self.state);
        let st_nh = Rc::clone(&self.state);
        let st_po = Rc::clone(&self.state);

        let scale_seg = segmented_control(
            "settings-net-scale",
            &[
                ("Auto", scale_mode == TrafficScale::Auto, TrafficScale::Auto),
                ("Fixed", scale_mode == TrafficScale::Fixed, TrafficScale::Fixed),
            ],
            pal,
            move |val, cx| mutate_config(&st_sc, cx, |c| c.net_traffic_scale = val),
        );

        let cycle_btn = action_button(
            "settings-ping-cycle",
            &format!("Target: {ping_host} (Cycle)"),
            false,
            pal,
            cx.listener(|this, _, _, cx| this.cycle_ping_host(cx)),
        );

        // DNS preset chips wrapped across rows.
        let mut preset_wrap = div().w_full().flex().flex_row().flex_wrap().gap(px(6.0));
        for (idx, preset) in DNS_PRESETS.iter().enumerate() {
            let active = if preset.mode == "dhcp" {
                dns_mode == slate_core::DnsMode::Dhcp
            } else {
                dns_servers.iter().any(|s| {
                    preset.primary.is_some_and(|p| s.eq_ignore_ascii_case(p))
                        || preset.secondary.is_some_and(|p| s.eq_ignore_ascii_case(p))
                })
            };
            let st_dns = Rc::clone(&self.state);
            let label = match preset.primary {
                Some(ip) => format!("{} ({ip})", preset.name),
                None => preset.name.to_string(),
            };
            preset_wrap = preset_wrap.child(
                div()
                    .id(("settings-dns-preset", idx))
                    .px(px(10.0))
                    .h(px(28.0))
                    .rounded(px(6.0))
                    .bg(if active { pal.accent_soft } else { pal.control_bg })
                    .border_1()
                    .border_color(if active { pal.accent } else { pal.border })
                    .flex()
                    .items_center()
                    .text_size(px(11.5))
                    .font_weight(if active {
                        FontWeight::SEMIBOLD
                    } else {
                        FontWeight::NORMAL
                    })
                    .text_color(if active { pal.accent } else { pal.text_body })
                    .cursor_pointer()
                    .hover(move |s| s.bg(if active { pal.accent_soft } else { pal.control_hover }))
                    .on_mouse_down(MouseButton::Left, move |_, _, cx| {
                        cx.stop_propagation();
                        st_dns.borrow_mut().spawn_dns_apply(preset);
                        notify_card(&st_dns, CardId::Network, cx);
                        notify_settings(&st_dns, cx);
                    })
                    .child(label),
            );
        }

        let mut custom_list = div().w_full().flex().flex_col().gap(px(6.0));
        if custom_dns.is_empty() {
            custom_list = custom_list.child(
                div()
                    .text_size(px(11.0))
                    .text_color(pal.text_muted)
                    .child("No custom DNS entries saved yet."),
            );
        } else {
            for (idx, entry) in custom_dns.iter().enumerate() {
                let ip_desc = match entry.secondary.as_deref() {
                    Some(sec) => format!("{}, {sec}", entry.primary),
                    None => entry.primary.clone(),
                };
                let active = dns_servers.iter().any(|s| {
                    s.eq_ignore_ascii_case(&entry.primary)
                        || entry
                            .secondary
                            .as_deref()
                            .is_some_and(|sec| s.eq_ignore_ascii_case(sec))
                });
                let st_ap = Rc::clone(&self.state);
                let e_ap = entry.clone();
                let st_rm = Rc::clone(&self.state);
                let rm_name = entry.name.clone();
                custom_list = custom_list.child(
                    div()
                        .w_full()
                        .px(px(10.0))
                        .py(px(6.0))
                        .rounded(px(6.0))
                        .bg(pal.control_bg)
                        .border_1()
                        .border_color(if active { pal.accent } else { pal.border })
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap(px(8.0))
                        .child(
                            div()
                                .min_w_0()
                                .flex_1()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(8.0))
                                .child(
                                    div()
                                        .text_size(px(12.0))
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(pal.text_primary)
                                        .child(entry.name.clone()),
                                )
                                .child(
                                    div()
                                        .min_w_0()
                                        .overflow_hidden()
                                        .whitespace_nowrap()
                                        .text_ellipsis()
                                        .text_size(px(11.0))
                                        .text_color(pal.text_muted)
                                        .child(ip_desc),
                                ),
                        )
                        .child(
                            div()
                                .flex_shrink_0()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(6.0))
                                .child(action_button(
                                    gpui::SharedString::from(format!("settings-cdns-apply-{idx}")),
                                    if active { "Active" } else { "Apply" },
                                    active,
                                    pal,
                                    move |_, _, cx| {
                                        st_ap.borrow_mut().spawn_custom_dns_apply(
                                            &e_ap.name,
                                            "static",
                                            Some(e_ap.primary.as_str()),
                                            e_ap.secondary.as_deref(),
                                        );
                                        notify_card(&st_ap, CardId::Network, cx);
                                        notify_settings(&st_ap, cx);
                                    },
                                ))
                                .child(action_button(
                                    gpui::SharedString::from(format!("settings-cdns-rm-{idx}")),
                                    "Remove",
                                    false,
                                    pal,
                                    move |_, _, cx| {
                                        mutate_config(&st_rm, cx, |c| {
                                            c.net_custom_dns
                                                .retain(|x| !x.name.eq_ignore_ascii_case(&rm_name));
                                        });
                                    },
                                )),
                        ),
                );
            }
        }

        let add_dns_btn = action_button(
            "settings-cdns-add",
            "Add",
            true,
            pal,
            cx.listener(|this, _, _, cx| {
                let raw = this.dns_input.read(cx).text().to_string();
                this.add_custom_dns(&raw, cx);
            }),
        );

        let mut dns_card = section_card(pal, "DNS Servers")
            .child(
                div()
                    .text_size(px(11.0))
                    .text_color(pal.text_muted)
                    .child(if adapter.is_empty() {
                        "No active network adapter detected. Applying DNS prompts UAC once via --apply-dns.".to_string()
                    } else {
                        format!("Active adapter: {adapter} (prompts UAC once via --apply-dns).")
                    }),
            )
            .child(preset_wrap);

        if let Some(note) = dns_note {
            dns_card = dns_card.child(
                div()
                    .text_size(px(11.0))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(pal.accent)
                    .child(note),
            );
        }

        dns_card = dns_card
            .child(hairline(pal))
            .child(
                div()
                    .text_size(px(12.0))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(pal.text_body)
                    .child("Custom DNS entries"),
            )
            .child(custom_list)
            .child(
                div()
                    .w_full()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(8.0))
                    .child(div().flex_1().min_w_0().child(self.dns_input.clone()))
                    .child(add_dns_btn),
            );

        if let Some(ref err) = self.dns_input_error {
            dns_card = dns_card.child(
                div()
                    .text_size(px(11.0))
                    .text_color(pal.crit)
                    .child(err.clone()),
            );
        }

        div()
            .flex()
            .flex_col()
            .gap(px(12.0))
            .child(
                section_card(pal, "Traffic & Ping")
                    .child(setting_row(
                        pal,
                        "Privacy Mode",
                        "Masks WAN/LAN IPs, DNS details, and Notes tasks for screen-sharing or streaming.",
                        toggle_switch("settings-net-privacy", privacy, pal, move |cx| {
                            mutate_config(&st_pv, cx, |c| c.privacy_mode = !c.privacy_mode);
                        }),
                    ))
                    .child(hairline(pal))
                    .child(setting_row(
                        pal,
                        "Traffic scale",
                        "Auto-scales bars to recent peak or locks to configured max.",
                        scale_seg,
                    ))
                    .child(hairline(pal))
                    .child(setting_row(
                        pal,
                        "Traffic history sparklines",
                        "Render 60-second upload/download trend lines in the Network card.",
                        toggle_switch("settings-net-hist", net_hist, pal, move |cx| {
                            mutate_config(&st_nh, cx, |c| c.net_history = !c.net_history);
                        }),
                    ))
                    .child(hairline(pal))
                    .child(setting_row(
                        pal,
                        "Ping monitoring",
                        "Opt-in ICMP latency probe (off by default).",
                        toggle_switch("settings-net-ping", ping_on, pal, move |cx| {
                            mutate_config(&st_po, cx, |c| c.net_ping_enabled = !c.net_ping_enabled);
                        }),
                    ))
                    .child(hairline(pal))
                    .child(setting_row(
                        pal,
                        "Ping target",
                        "Cycles 1.1.1.1, 8.8.8.8, and any custom ping host.",
                        cycle_btn,
                    )),
            )
            .child(dns_card)
    }

    fn render_media_visualizer(
        &self,
        pal: SettingsPalette,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let (compact_idle, cover_accent, vis_saver, vis_style, bar_count, sensitivity, decay) = {
            let st = self.state.borrow();
            (
                st.cfg.media_compact_idle,
                st.cfg.media_cover_accent,
                st.cfg.visualizer_battery_saver,
                st.cfg.visualizer_style,
                st.cfg.visualizer_bar_count,
                st.cfg.visualizer_sensitivity,
                st.cfg.visualizer_decay,
            )
        };
        let st_ci = Rc::clone(&self.state);
        let st_ca = Rc::clone(&self.state);
        let st_vs = Rc::clone(&self.state);
        let st_vst = Rc::clone(&self.state);
        let st_vbc = Rc::clone(&self.state);
        let st_vsd = Rc::clone(&self.state);
        let st_vsi = Rc::clone(&self.state);
        let st_vdc = Rc::clone(&self.state);

        let style_seg = segmented_control(
            "settings-vis-style",
            &[
                ("Classic", vis_style == VisualizerStyle::ClassicBars, VisualizerStyle::ClassicBars),
                ("Peak Caps", vis_style == VisualizerStyle::PeakCaps, VisualizerStyle::PeakCaps),
                ("Mirrored", vis_style == VisualizerStyle::Mirrored, VisualizerStyle::Mirrored),
                ("Dots", vis_style == VisualizerStyle::MinimalDots, VisualizerStyle::MinimalDots),
            ],
            pal,
            move |val, cx| mutate_config(&st_vst, cx, |c| c.visualizer_style = val),
        );
        let count_seg = segmented_control(
            "settings-vis-bars",
            &[
                ("24", bar_count == 24, 24usize),
                ("36", bar_count == 36, 36usize),
                ("48", bar_count == 48, 48usize),
            ],
            pal,
            move |val, cx| mutate_config(&st_vbc, cx, |c| c.visualizer_bar_count = val),
        );
        let decay_seg = segmented_control(
            "settings-vis-decay",
            &[
                ("Fast", decay == VisualizerDecay::Fast, VisualizerDecay::Fast),
                ("Balanced", decay == VisualizerDecay::Balanced, VisualizerDecay::Balanced),
                ("Smooth", decay == VisualizerDecay::Smooth, VisualizerDecay::Smooth),
            ],
            pal,
            move |val, cx| mutate_config(&st_vdc, cx, |c| c.visualizer_decay = val),
        );
        let sens_label = format!("{sensitivity:.2}x");

        let save_btn = action_button(
            "settings-media-save",
            "Save",
            true,
            pal,
            cx.listener(|this, _, _, cx| {
                let raw = this.media_target_input.read(cx).text().to_string();
                this.save_media_target(&raw, cx);
            }),
        );

        let mut player_card = section_card(pal, "Default Music Player").child(
            div()
                .w_full()
                .flex()
                .flex_col()
                .gap(px(6.0))
                .child(
                    div()
                        .text_size(px(11.0))
                        .text_color(pal.text_muted)
                        .child("Executable path or URI launched when clicking the Now Playing icon (leave blank to auto-detect)."),
                )
                .child(
                    div()
                        .w_full()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(8.0))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .child(self.media_target_input.clone()),
                        )
                        .child(save_btn),
                ),
        );
        if let Some(ref note) = self.media_target_note {
            player_card = player_card.child(
                div()
                    .text_size(px(11.0))
                    .text_color(pal.accent)
                    .child(note.clone()),
            );
        }

        div()
            .flex()
            .flex_col()
            .gap(px(12.0))
            .child(
                section_card(pal, "Now Playing & Visualizer")
                    .child(setting_row(
                        pal,
                        "Compact idle mode",
                        "Shrink the Now Playing card height when no track is active.",
                        toggle_switch("settings-media-compact", compact_idle, pal, move |cx| {
                            mutate_config(&st_ci, cx, |c| {
                                c.media_compact_idle = !c.media_compact_idle;
                            });
                        }),
                    ))
                    .child(hairline(pal))
                    .child(setting_row(
                        pal,
                        "Album art accent sync",
                        "Tint Now Playing and Visualizer highlights from the current cover art.",
                        toggle_switch("settings-media-accent", cover_accent, pal, move |cx| {
                            mutate_config(&st_ca, cx, |c| {
                                c.media_cover_accent = !c.media_cover_accent;
                            });
                        }),
                    ))
                    .child(hairline(pal))
                    .child(setting_row(
                        pal,
                        "Visualizer battery saver",
                        "Cap Visualizer at 15 FPS on battery (25 FPS on AC); still drops loopback after 2 s silence.",
                        toggle_switch("settings-vis-saver", vis_saver, pal, move |cx| {
                            mutate_config(&st_vs, cx, |c| {
                                c.visualizer_battery_saver = !c.visualizer_battery_saver;
                            });
                        }),
                    ))
                    .child(hairline(pal))
                    .child(setting_row(
                        pal,
                        "Visualizer style",
                        "Bar geometry; Peak Caps settle cleanly to 0 FPS on silence.",
                        style_seg,
                    ))
                    .child(hairline(pal))
                    .child(setting_row(
                        pal,
                        "Bar count",
                        "Resamples the 36-band FFT spectrum without hot-path allocations.",
                        count_seg,
                    ))
                    .child(hairline(pal))
                    .child(setting_row(
                        pal,
                        "Sensitivity",
                        "Gain multiplier applied to spectrum levels (0.50x to 2.00x).",
                        stepper_control(
                            "settings-vis-sens",
                            &sens_label,
                            pal,
                            move |cx| {
                                mutate_config(&st_vsd, cx, |c| {
                                    c.visualizer_sensitivity =
                                        (c.visualizer_sensitivity - 0.25).max(0.5);
                                });
                            },
                            move |cx| {
                                mutate_config(&st_vsi, cx, |c| {
                                    c.visualizer_sensitivity =
                                        (c.visualizer_sensitivity + 0.25).min(2.0);
                                });
                            },
                        ),
                    ))
                    .child(hairline(pal))
                    .child(setting_row(
                        pal,
                        "Decay speed",
                        "Falloff rate for FFT bars and floating peak caps.",
                        decay_seg,
                    )),
            )
            .child(player_card)
    }

    fn render_apps_games_notes(
        &self,
        pal: SettingsPalette,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let (
            tidy,
            apps_source_mode,
            apps_include_store,
            auto_import,
            fav_limit,
            extra_folders,
            reset_hour,
            apps_scanning,
            games_scanning,
        ) = {
            let st = self.state.borrow();
            (
                st.cfg.desktop_tidy,
                st.cfg.apps_source_mode,
                st.cfg.apps_include_store,
                st.cfg.apps_auto_import,
                st.cfg.game_favorite_limit,
                st.cfg.extra_games_folders.clone(),
                st.cfg.daily_reset_hour,
                st.apps_scanning,
                st.games_scanning,
            )
        };

        let st_td = Rc::clone(&self.state);
        let st_src = Rc::clone(&self.state);
        let st_store = Rc::clone(&self.state);
        let st_ai = Rc::clone(&self.state);
        let st_fm = Rc::clone(&self.state);
        let st_fp = Rc::clone(&self.state);
        let st_hm = Rc::clone(&self.state);
        let st_hp = Rc::clone(&self.state);
        let st_ra = Rc::clone(&self.state);
        let st_rg = Rc::clone(&self.state);

        let save_games_btn = action_button(
            "settings-games-folder-save",
            "Save",
            true,
            pal,
            cx.listener(|this, _, _, cx| {
                let raw = this.games_folder_input.read(cx).text().to_string();
                this.save_games_folder(&raw, cx);
            }),
        );
        let add_extra_btn = action_button(
            "settings-extra-folder-add",
            "Add",
            false,
            pal,
            cx.listener(|this, _, _, cx| {
                let raw = this.extra_game_folder_input.read(cx).text().to_string();
                this.add_extra_games_folder(&raw, cx);
            }),
        );

        let mut extra_list = div().w_full().flex().flex_col().gap(px(5.0));
        if extra_folders.is_empty() {
            extra_list = extra_list.child(
                div()
                    .text_size(px(11.0))
                    .text_color(pal.text_muted)
                    .child("No extra game folders added."),
            );
        } else {
            for (idx, folder) in extra_folders.iter().enumerate() {
                let st_rm = Rc::clone(&self.state);
                let rm_val = folder.clone();
                extra_list = extra_list.child(
                    div()
                        .w_full()
                        .px(px(10.0))
                        .py(px(5.0))
                        .rounded(px(6.0))
                        .bg(pal.control_bg)
                        .border_1()
                        .border_color(pal.border)
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap(px(8.0))
                        .child(
                            div()
                                .min_w_0()
                                .flex_1()
                                .overflow_hidden()
                                .whitespace_nowrap()
                                .text_ellipsis()
                                .text_size(px(11.5))
                                .text_color(pal.text_body)
                                .child(folder.clone()),
                        )
                        .child(action_button(
                            gpui::SharedString::from(format!("settings-extra-rm-{idx}")),
                            "Remove",
                            false,
                            pal,
                            move |_, _, cx| {
                                mutate_config(&st_rm, cx, |c| {
                                    c.extra_games_folders
                                        .retain(|f| !f.eq_ignore_ascii_case(&rm_val));
                                });
                            },
                        )),
                );
            }
        }

        let mut games_card = section_card(pal, "Game Hub")
            .child(setting_row(
                pal,
                "Favorite limit",
                "Maximum pinned favorite tiles in Game Hub (1 to 12).",
                stepper_control(
                    "settings-fav-limit",
                    &fav_limit.to_string(),
                    pal,
                    move |cx| {
                        mutate_config(&st_fm, cx, |c| {
                            c.game_favorite_limit = c.game_favorite_limit.saturating_sub(1).max(1);
                        });
                    },
                    move |cx| {
                        mutate_config(&st_fp, cx, |c| {
                            c.game_favorite_limit = (c.game_favorite_limit + 1).min(12);
                        });
                    },
                ),
            ))
            .child(hairline(pal))
            .child(
                div()
                    .w_full()
                    .flex()
                    .flex_col()
                    .gap(px(6.0))
                    .child(
                        div()
                            .text_size(px(12.5))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(pal.text_body)
                            .child("Primary games folder"),
                    )
                    .child(
                        div()
                            .w_full()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(8.0))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .child(self.games_folder_input.clone()),
                            )
                            .child(save_games_btn),
                    ),
            );
        if let Some(ref note) = self.games_folder_note {
            games_card = games_card.child(
                div()
                    .text_size(px(11.0))
                    .text_color(pal.accent)
                    .child(note.clone()),
            );
        }

        games_card = games_card
            .child(hairline(pal))
            .child(
                div()
                    .text_size(px(12.0))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(pal.text_body)
                    .child("Extra game folders"),
            )
            .child(extra_list)
            .child(
                div()
                    .w_full()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(8.0))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .child(self.extra_game_folder_input.clone()),
                    )
                    .child(add_extra_btn),
            );

        let apps_source_seg = segmented_control(
            "settings-apps-source",
            &[
                ("Auto", apps_source_mode == AppsSourceMode::Auto, AppsSourceMode::Auto),
                (
                    "Start Menu",
                    apps_source_mode == AppsSourceMode::StartMenu,
                    AppsSourceMode::StartMenu,
                ),
                (
                    "Apps Folder",
                    apps_source_mode == AppsSourceMode::AppsFolder,
                    AppsSourceMode::AppsFolder,
                ),
                ("Both", apps_source_mode == AppsSourceMode::Both, AppsSourceMode::Both),
            ],
            pal,
            move |val, cx| {
                mutate_config(&st_src, cx, |c| c.apps_source_mode = val);
            },
        );

        div()
            .flex()
            .flex_col()
            .gap(px(12.0))
            .child(
                section_card(pal, "Apps & Desktop")
                    .child(setting_row(
                        pal,
                        "Apps source",
                        "Auto uses Desktop\\Apps if populated, else falls back to Start Menu Programs.",
                        apps_source_seg,
                    ))
                    .child(hairline(pal))
                    .child(setting_row(
                        pal,
                        "Include Store / MSIX apps",
                        "Also discover Microsoft Store and MSIX apps when Start Menu or Auto discovery is active.",
                        toggle_switch("settings-apps-include-store", apps_include_store, pal, move |cx| {
                            mutate_config(&st_store, cx, |c| {
                                c.apps_include_store = !c.apps_include_store;
                            });
                        }),
                    ))
                    .child(hairline(pal))
                    .child(setting_row(
                        pal,
                        "Tidy desktop",
                        "Hides desktop icons and the Apps folder immediately; re-applied on startup.",
                        toggle_switch("settings-desktop-tidy", tidy, pal, move |cx| {
                            toggle_desktop_tidy(&st_td, cx);
                        }),
                    ))
                    .child(hairline(pal))
                    .child(setting_row(
                        pal,
                        "Auto-import shortcuts",
                        "Automatically copy eligible Desktop shortcuts into Desktop\\Apps on scan.",
                        toggle_switch("settings-auto-import", auto_import, pal, move |cx| {
                            toggle_apps_auto_import(&st_ai, cx);
                        }),
                    )),
            )
            .child(games_card)
            .child(
                section_card(pal, "Notes & Rescans")
                    .child(setting_row(
                        pal,
                        "Daily reset hour",
                        "Rollover boundary for Daily tasks and S/D usage counters (0 to 23, default 04:00).",
                        stepper_control(
                            "settings-reset-hour",
                            &format!("{reset_hour:02}:00"),
                            pal,
                            move |cx| {
                                mutate_config(&st_hm, cx, |c| {
                                    c.daily_reset_hour = c.daily_reset_hour.saturating_sub(1);
                                });
                            },
                            move |cx| {
                                mutate_config(&st_hp, cx, |c| {
                                    c.daily_reset_hour = (c.daily_reset_hour + 1).min(23);
                                });
                            },
                        ),
                    ))
                    .child(hairline(pal))
                    .child(setting_row(
                        pal,
                        "Library scans",
                        "Re-scan installed shortcuts, launchers, games, and 128 px icons.",
                        div()
                            .flex()
                            .flex_row()
                            .gap(px(8.0))
                            .child(action_button(
                                "settings-rescan-apps",
                                if apps_scanning {
                                    "Scanning Apps..."
                                } else {
                                    "Rescan Apps"
                                },
                                false,
                                pal,
                                move |_, _, cx| {
                                    st_ra.borrow_mut().spawn_apps_scan();
                                    notify_card(&st_ra, CardId::Apps, cx);
                                    notify_settings(&st_ra, cx);
                                },
                            ))
                            .child(action_button(
                                "settings-rescan-games",
                                if games_scanning {
                                    "Scanning Games..."
                                } else {
                                    "Rescan Games"
                                },
                                false,
                                pal,
                                move |_, _, cx| {
                                    st_rg.borrow_mut().spawn_games_scan();
                                    notify_card(&st_rg, CardId::Games, cx);
                                    notify_settings(&st_rg, cx);
                                },
                            )),
                    )),
            )
    }

    fn render_app_startup(&self, pal: SettingsPalette, cx: &mut Context<Self>) -> impl IntoElement {
        let (
            cfg_path,
            privacy,
            poll_ms,
            slow_on_batt,
            on_battery,
            effective_poll_ms,
            dialog_open,
            shortcut_busy,
            backup_status,
            hotkey_rows,
            auto_update_enabled,
            update_channel,
            updater_phase,
            updater_current_ver,
            updater_install_label,
            updater_notes,
        ) = {
            let st = self.state.borrow();
            let on_batt = st.battery.has_battery && !st.battery.on_ac;
            let hk_rows: Vec<(HotkeyAction, String, HotkeyRegState)> = HotkeyAction::ALL
                .iter()
                .map(|&action| {
                    (
                        action,
                        st.cfg.hotkey_binding(action).to_string(),
                        st.hotkey_state(action).clone(),
                    )
                })
                .collect();
            (
                st.cfg_path.clone(),
                st.cfg.privacy_mode,
                st.cfg.telemetry_poll_ms,
                st.cfg.slow_poll_on_battery,
                on_batt,
                st.cfg.effective_telemetry_poll_ms(on_batt),
                st.config_dialog_open.load(Ordering::Acquire),
                st.shortcut_busy.load(Ordering::Acquire),
                st.config_backup_status.clone(),
                hk_rows,
                st.cfg.auto_update_enabled,
                st.cfg.update_channel,
                st.updater.phase.clone(),
                st.updater.current_version.clone(),
                st.updater.install_kind_label(),
                st.updater.release_notes_summary(),
            )
        };
        let st_pv = Rc::clone(&self.state);
        let st_poll = Rc::clone(&self.state);
        let st_slow = Rc::clone(&self.state);
        let st_auto_upd = Rc::clone(&self.state);
        let st_upd_chan = Rc::clone(&self.state);
        let st_upd_act = Rc::clone(&self.state);
        let cfg_folder = cfg_path
            .parent()
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("."));
        let cfg_folder_display = cfg_folder.display().to_string();
        let cfg_path_display = cfg_path.display().to_string();
        let st_open_cfg = Rc::clone(&self.state);
        let st_export = Rc::clone(&self.state);
        let st_import = Rc::clone(&self.state);
        let folder_for_btn = cfg_folder.clone();

        let poll_desc = if slow_on_batt && on_battery {
            format!(
                "How often system telemetry updates. Active: {} ({} on battery).",
                format_poll_interval(poll_ms),
                format_poll_interval(effective_poll_ms)
            )
        } else {
            format!(
                "How often system telemetry updates. Active: {}.",
                format_poll_interval(poll_ms)
            )
        };
        let poll_seg = segmented_control(
            "settings-poll-ms",
            &[
                ("0.5s", poll_ms == 500, 500u32),
                ("1s", poll_ms == 1000, 1000),
                ("2s", poll_ms == 2000, 2000),
                ("3s", poll_ms == 3000, 3000),
                ("5s", poll_ms == 5000, 5000),
            ],
            pal,
            move |val, cx| {
                mutate_config(&st_poll, cx, |c| c.telemetry_poll_ms = val);
            },
        );
        let perf_card = section_card(pal, "Performance & Power")
            .child(setting_row(
                pal,
                "Telemetry refresh rate",
                &poll_desc,
                poll_seg,
            ))
            .child(hairline(pal))
            .child(setting_row(
                pal,
                "Slow-poll on battery",
                "Reduces telemetry polling to 3\u{2013}5s when unplugged to save battery.",
                toggle_switch("settings-slow-poll-battery", slow_on_batt, pal, move |cx| {
                    mutate_config(&st_slow, cx, |c| {
                        c.slow_poll_on_battery = !c.slow_poll_on_battery;
                    });
                }),
            ));

        let shortcut_badge = if self.shortcut_installed_cached {
            "Installed"
        } else {
            "Not installed"
        };
        let shortcut_btn_label = if shortcut_busy {
            "Updating\u{2026}"
        } else if self.shortcut_installed_cached {
            "Remove Shortcut"
        } else {
            "Install Shortcut"
        };
        let shortcut_control = if shortcut_busy {
            action_button_disabled(
                "settings-start-menu-shortcut",
                shortcut_btn_label,
                true,
                pal,
                |_, _, _| {},
            )
        } else {
            action_button(
                "settings-start-menu-shortcut",
                shortcut_btn_label,
                !self.shortcut_installed_cached,
                pal,
                cx.listener(|this, _, _, cx| this.toggle_start_menu_shortcut(cx)),
            )
        };

        let weak_auto = cx.entity().downgrade();
        let mut integration_card = section_card(pal, "Windows Integration")
            .child(setting_row(
                pal,
                "Privacy Mode",
                "Also available from the system tray menu. Masks IPs, DNS details, and Notes tasks.",
                toggle_switch("settings-startup-privacy", privacy, pal, move |cx| {
                    mutate_config(&st_pv, cx, |c| c.privacy_mode = !c.privacy_mode);
                }),
            ))
            .child(hairline(pal))
            .child(setting_row(
                pal,
                "Start with Windows",
                r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run\SlateHUD (no admin).",
                toggle_switch("settings-autostart", self.autostart_cached, pal, move |cx| {
                    let _ = weak_auto.update(cx, |this, cx| this.toggle_autostart(cx));
                }),
            ))
            .child(hairline(pal))
            .child(setting_row(
                pal,
                &format!("Start Menu Shortcut ({shortcut_badge})"),
                &self.shortcut_path_display,
                shortcut_control,
            ));
        if let Some((ref msg, is_err)) = self.shortcut_status_note {
            integration_card = integration_card.child(
                div()
                    .text_size(px(11.0))
                    .text_color(if is_err { pal.crit } else { pal.accent })
                    .child(msg.clone()),
            );
        }

        let factory_reset_control = if self.reset_confirm_pending {
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(6.0))
                .child(
                    div()
                        .id("settings-reset-all-confirm")
                        .px(px(12.0))
                        .h(px(28.0))
                        .rounded(px(6.0))
                        .bg(pal.crit)
                        .border_1()
                        .border_color(pal.crit)
                        .flex()
                        .items_center()
                        .justify_center()
                        .text_size(px(11.5))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(pal.crit_fg)
                        .cursor_pointer()
                        .whitespace_nowrap()
                        .hover(move |s| s.bg(with_alpha(pal.crit, 0.86)))
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(|this, _, _, cx| {
                                cx.stop_propagation();
                                this.confirm_reset_all(cx);
                            }),
                        )
                        .child("Confirm Reset"),
                )
                .child(action_button(
                    "settings-reset-all-cancel",
                    "Cancel",
                    false,
                    pal,
                    cx.listener(|this, _, _, cx| {
                        this.reset_confirm_pending = false;
                        cx.notify();
                    }),
                ))
                .into_any_element()
        } else {
            action_button(
                "settings-reset-all-trigger",
                "Reset All to Defaults",
                false,
                pal,
                cx.listener(|this, _, _, cx| {
                    this.reset_confirm_pending = true;
                    cx.notify();
                }),
            )
            .into_any_element()
        };

        let backup_buttons = div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(6.0))
            .child(action_button_disabled(
                "settings-export-json",
                if dialog_open {
                    "Export JSON\u{2026}"
                } else {
                    "Export JSON"
                },
                dialog_open,
                pal,
                move |_, _, cx| {
                    if st_export.borrow().spawn_config_export_dialog() {
                        notify_settings(&st_export, cx);
                    }
                },
            ))
            .child(action_button_disabled(
                "settings-import-json",
                if dialog_open {
                    "Import JSON\u{2026}"
                } else {
                    "Import JSON"
                },
                dialog_open,
                pal,
                move |_, _, cx| {
                    if st_import.borrow().spawn_config_import_dialog() {
                        notify_settings(&st_import, cx);
                    }
                },
            ));

        let mut config_card = section_card(pal, "Configuration & Files")
            .child(setting_row(
                pal,
                "Config folder",
                &cfg_folder_display,
                action_button(
                    "settings-open-cfg-dir",
                    "Open Config Folder",
                    false,
                    pal,
                    move |_, _, _| {
                        let _ = open_folder(&folder_for_btn);
                    },
                ),
            ))
            .child(hairline(pal))
            .child(setting_row(
                pal,
                "Configuration file",
                &cfg_path_display,
                action_button(
                    "settings-open-cfg-file",
                    "Open config.toml",
                    false,
                    pal,
                    move |_, _, _| {
                        st_open_cfg.borrow_mut().open_config_file();
                    },
                ),
            ))
            .child(hairline(pal))
            .child(setting_row(
                pal,
                "Config Backup",
                "Export or import a portable JSON backup of your SlateHUD settings.",
                backup_buttons,
            ));

        if dialog_open {
            config_card = config_card.child(
                div()
                    .min_w_0()
                    .text_size(px(11.0))
                    .text_color(pal.text_muted)
                    .child("Waiting for file dialog\u{2026}"),
            );
        } else if let Some((ref msg, is_err)) = backup_status {
            config_card = config_card.child(
                div()
                    .min_w_0()
                    .text_size(px(11.0))
                    .text_color(if is_err { pal.crit } else { pal.accent })
                    .child(msg.clone()),
            );
        }

        config_card = config_card.child(hairline(pal)).child(setting_row(
            pal,
            "Factory Reset",
            "Resets config.toml to defaults. Keeps your Tasks, pinned Apps/Games, and icon caches.",
            factory_reset_control,
        ));

        let mut hotkeys_card = section_card(pal, "Global Hotkeys").child(
            div()
                .text_size(px(11.0))
                .text_color(pal.text_muted)
                .child("Optional system-wide shortcuts (unset by default). Click a binding to record, or press Backspace while recording to clear."),
        );
        for (idx, (action, binding, reg_state)) in hotkey_rows.into_iter().enumerate() {
            let is_recording = self.recording_hotkey == Some(action);
            let is_bound = !binding.is_empty();
            let button_label = if is_recording {
                "Press keys\u{2026} (Esc to cancel)".to_string()
            } else if is_bound {
                binding.clone()
            } else {
                "Not set".to_string()
            };

            let status_pill: Option<gpui::AnyElement> = match reg_state {
                HotkeyRegState::Unset => None,
                HotkeyRegState::Active => Some(
                    div()
                        .flex_shrink_0()
                        .px(px(6.0))
                        .py(px(1.5))
                        .rounded(px(4.0))
                        .bg(pal.accent_soft)
                        .border_1()
                        .border_color(with_alpha(pal.accent, 0.45))
                        .text_size(px(9.5))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(pal.accent)
                        .whitespace_nowrap()
                        .child("Active")
                        .into_any_element(),
                ),
                HotkeyRegState::Conflict => Some(
                    div()
                        .id(("settings-hotkey-conflict", idx))
                        .flex_shrink_0()
                        .px(px(6.0))
                        .py(px(1.5))
                        .rounded(px(4.0))
                        .bg(with_alpha(pal.colors.warn, 0.16))
                        .border_1()
                        .border_color(with_alpha(pal.colors.warn, 0.55))
                        .text_size(px(9.5))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(pal.colors.warn)
                        .whitespace_nowrap()
                        .tooltip(TextTooltip::factory(
                            "This key combination is already registered by Windows or another app.",
                            pal.colors,
                        ))
                        .child("Conflict \u{2014} in use")
                        .into_any_element(),
                ),
                HotkeyRegState::Invalid(err_msg) => Some(
                    div()
                        .id(("settings-hotkey-invalid", idx))
                        .flex_shrink_0()
                        .px(px(6.0))
                        .py(px(1.5))
                        .rounded(px(4.0))
                        .bg(with_alpha(pal.crit, 0.16))
                        .border_1()
                        .border_color(with_alpha(pal.crit, 0.55))
                        .text_size(px(9.5))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(pal.crit)
                        .whitespace_nowrap()
                        .tooltip(TextTooltip::factory(err_msg, pal.colors))
                        .child("Invalid")
                        .into_any_element(),
                ),
            };

            let chord_btn = div()
                .id(("settings-hotkey-chord", idx))
                .min_w(px(132.0))
                .h(px(26.0))
                .px(px(10.0))
                .rounded(px(6.0))
                .bg(if is_recording {
                    pal.accent_soft
                } else {
                    pal.control_bg
                })
                .border_1()
                .border_color(if is_recording { pal.accent } else { pal.border })
                .flex()
                .items_center()
                .justify_center()
                .text_size(px(11.0))
                .font_weight(if is_recording {
                    FontWeight::SEMIBOLD
                } else if is_bound {
                    FontWeight::MEDIUM
                } else {
                    FontWeight::NORMAL
                })
                .text_color(if is_recording {
                    pal.accent
                } else if is_bound {
                    pal.text_primary
                } else {
                    pal.text_muted
                })
                .whitespace_nowrap()
                .cursor_pointer()
                .hover(move |s| {
                    s.bg(if is_recording {
                        pal.accent_soft
                    } else {
                        pal.control_hover
                    })
                })
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, _, window, cx| {
                        cx.stop_propagation();
                        this.start_hotkey_recording(action, window, cx);
                    }),
                )
                .child(button_label);

            let clear_btn = is_bound.then(|| {
                div()
                    .id(("settings-hotkey-clear", idx))
                    .w(px(26.0))
                    .h(px(26.0))
                    .rounded(px(6.0))
                    .bg(pal.control_bg)
                    .border_1()
                    .border_color(pal.border)
                    .flex()
                    .items_center()
                    .justify_center()
                    .text_size(px(12.5))
                    .text_color(pal.text_muted)
                    .cursor_pointer()
                    .tooltip(TextTooltip::factory("Clear hotkey", pal.colors))
                    .hover(move |s| s.bg(pal.control_hover).text_color(pal.text_primary))
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, _, _, cx| {
                            cx.stop_propagation();
                            this.clear_hotkey_binding(action, cx);
                        }),
                    )
                    .child("\u{00D7}")
            });

            if idx > 0 {
                hotkeys_card = hotkeys_card.child(hairline(pal));
            }
            hotkeys_card = hotkeys_card.child(
                div()
                    .w_full()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap(px(10.0))
                    .child(
                        div()
                            .min_w_0()
                            .flex_1()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(8.0))
                            .child(
                                div()
                                    .text_size(px(12.0))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(pal.text_body)
                                    .whitespace_nowrap()
                                    .child(action.label()),
                            )
                            .when_some(status_pill, |d, pill| d.child(pill)),
                    )
                    .child(
                        div()
                            .flex_shrink_0()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(5.0))
                            .child(chord_btn)
                            .when_some(clear_btn, |d, btn| d.child(btn)),
                    ),
            );
        }
        if let Some(ref hint) = self.hotkey_record_hint {
            hotkeys_card = hotkeys_card.child(
                div()
                    .text_size(px(11.0))
                    .text_color(pal.colors.warn)
                    .child(hint.clone()),
            );
        }

        let channel_seg = segmented_control(
            "settings-update-channel",
            &[
                (
                    "Stable",
                    update_channel == UpdateChannel::Stable,
                    UpdateChannel::Stable,
                ),
                (
                    "Pre-release",
                    update_channel == UpdateChannel::PreRelease,
                    UpdateChannel::PreRelease,
                ),
            ],
            pal,
            move |val, cx| {
                mutate_config(&st_upd_chan, cx, |c| c.update_channel = val);
            },
        );

        let updater_status_text = format_updater_status(
            &updater_phase,
            &updater_current_ver,
            auto_update_enabled,
        );
        let updater_status_color = match &updater_phase {
            UpdaterPhase::Error(_) => pal.crit,
            UpdaterPhase::Ready(_) | UpdaterPhase::Available(_) => pal.accent,
            _ => pal.text_muted,
        };
        let download_progress_frac = match &updater_phase {
            UpdaterPhase::Downloading {
                downloaded,
                total: Some(total),
                ..
            } if *total > 0 => Some((*downloaded as f32 / *total as f32).clamp(0.0, 1.0)),
            _ => None,
        };
        let updater_action_btn: gpui::AnyElement = match &updater_phase {
            UpdaterPhase::Idle | UpdaterPhase::Error(_) => action_button(
                "settings-update-check",
                "Check now",
                false,
                pal,
                move |_, _, cx| {
                    let st = Rc::clone(&st_upd_act);
                    cx.defer(move |cx| {
                        let (auto_dl, chan) = {
                            let s = st.borrow();
                            (s.cfg.auto_update_enabled, s.cfg.update_channel)
                        };
                        st.borrow_mut().updater.start_check(chan, auto_dl);
                        notify_settings(&st, cx);
                    });
                },
            )
            .into_any_element(),
            UpdaterPhase::Checking => action_button_disabled(
                "settings-update-checking",
                "Checking...",
                true,
                pal,
                |_, _, _| {},
            )
            .into_any_element(),
            UpdaterPhase::Available(_) => action_button(
                "settings-update-download",
                "Download update",
                true,
                pal,
                move |_, _, cx| {
                    let st = Rc::clone(&st_upd_act);
                    cx.defer(move |cx| {
                        st.borrow_mut().updater.start_download_available();
                        notify_settings(&st, cx);
                    });
                },
            )
            .into_any_element(),
            UpdaterPhase::Downloading { .. } => action_button(
                "settings-update-cancel",
                "Cancel",
                false,
                pal,
                move |_, _, cx| {
                    let st = Rc::clone(&st_upd_act);
                    cx.defer(move |cx| {
                        st.borrow().updater.cancel_active();
                        notify_settings(&st, cx);
                    });
                },
            )
            .into_any_element(),
            UpdaterPhase::Ready(_) => action_button(
                "settings-update-restart",
                "Restart to update",
                true,
                pal,
                move |_, _, cx| {
                    let st = Rc::clone(&st_upd_act);
                    cx.defer(move |cx| {
                        let armed = st.borrow_mut().updater.request_restart_to_update();
                        if armed {
                            cx.quit();
                        }
                    });
                },
            )
            .into_any_element(),
        };

        let install_tag = div()
            .flex_shrink_0()
            .px(px(6.0))
            .py(px(1.0))
            .rounded(px(4.0))
            .bg(pal.control_bg)
            .border_1()
            .border_color(pal.border)
            .text_size(px(9.5))
            .font_weight(FontWeight::MEDIUM)
            .text_color(pal.text_muted)
            .whitespace_nowrap()
            .child(updater_install_label);

        let updater_status_row = div()
            .w_full()
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .gap(px(14.0))
            .child(
                div()
                    .min_w_0()
                    .flex_1()
                    .flex()
                    .flex_col()
                    .gap(px(3.0))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(7.0))
                            .child(
                                div()
                                    .text_size(px(12.5))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(pal.text_body)
                                    .child("Status"),
                            )
                            .child(install_tag),
                    )
                    .child(
                        div()
                            .text_size(px(11.0))
                            .text_color(updater_status_color)
                            .child(updater_status_text),
                    )
                    .when_some(download_progress_frac, |d, frac| {
                        d.child(
                            div()
                                .w_full()
                                .max_w(px(260.0))
                                .h(px(3.5))
                                .mt(px(2.0))
                                .rounded(px(99.0))
                                .bg(pal.border)
                                .overflow_hidden()
                                .child(
                                    div()
                                        .h_full()
                                        .w(gpui::relative(frac))
                                        .rounded(px(99.0))
                                        .bg(pal.accent),
                                ),
                        )
                    }),
            )
            .child(div().flex_shrink_0().child(updater_action_btn));

        let mut updates_card = section_card(pal, "Updates")
            .child(setting_row(
                pal,
                "Automatic updates",
                "Download new versions in the background and install them when you close the app.",
                toggle_switch("settings-auto-update", auto_update_enabled, pal, move |cx| {
                    mutate_config(&st_auto_upd, cx, |c| {
                        c.auto_update_enabled = !c.auto_update_enabled;
                    });
                }),
            ))
            .child(hairline(pal))
            .child(setting_row(
                pal,
                "Update channel",
                "Stable receives tested releases; Pre-release includes -beta and -rc builds.",
                channel_seg,
            ))
            .child(hairline(pal))
            .child(updater_status_row);

        if let Some(notes) = updater_notes {
            let expanded = self.updates_notes_expanded;
            let chevron = if expanded { "\u{25BE}" } else { "\u{25B8}" };
            let notes_header = div()
                .id("settings-updates-notes-toggle")
                .w_full()
                .px(px(6.0))
                .py(px(4.0))
                .rounded(px(6.0))
                .flex()
                .flex_row()
                .items_center()
                .gap(px(6.0))
                .cursor_pointer()
                .hover(move |s| s.bg(pal.control_hover))
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, _, _, cx| {
                        cx.stop_propagation();
                        this.updates_notes_expanded = !this.updates_notes_expanded;
                        cx.notify();
                    }),
                )
                .child(
                    div()
                        .w(px(12.0))
                        .text_size(px(11.0))
                        .text_color(pal.text_muted)
                        .child(chevron),
                )
                .child(
                    div()
                        .text_size(px(11.5))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(pal.text_body)
                        .child(format!("What's new in v{}", notes.version)),
                );

            updates_card = updates_card.child(hairline(pal)).child(notes_header);

            if expanded {
                let mut body = div()
                    .w_full()
                    .p(px(10.0))
                    .rounded(px(7.0))
                    .bg(pal.control_bg)
                    .border_1()
                    .border_color(pal.border)
                    .flex()
                    .flex_col()
                    .gap(px(4.0));
                for line in notes.lines {
                    body = body.child(
                        div()
                            .w_full()
                            .text_size(px(11.0))
                            .text_color(pal.text_body)
                            .child(line),
                    );
                }
                if let Some(github_url) = notes.github_url {
                    body = body.child(
                        div()
                            .pt(px(6.0))
                            .flex()
                            .flex_row()
                            .justify_end()
                            .child(action_button(
                                "settings-updates-view-github",
                                "View on GitHub",
                                false,
                                pal,
                                move |_, _, _| {
                                    let _ = launch_app_or_uri(&github_url, None, None);
                                },
                            )),
                    );
                }
                updates_card = updates_card.child(body);
            }
        }

        div()
            .flex()
            .flex_col()
            .gap(px(12.0))
            .child(integration_card)
            .child(hotkeys_card)
            .child(perf_card)
            .child(config_card)
            .child(updates_card)
            .child(
                section_card(pal, "About")
                    .child(info_row(pal, "Application", "SlateHUD Native Desktop Suite"))
                    .child(hairline(pal))
                    .child(info_row(pal, "Version", concat!("v", env!("CARGO_PKG_VERSION"))))
                    .child(hairline(pal))
                    .child(info_row(pal, "Executable", &self.exe_path_display)),
            )
    }
}

impl Render for SettingsView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if self.initial_focus_pending {
            self.initial_focus_pending = false;
            self.root_focus_handle.focus(window, cx);
        }

        let pal = {
            let st = self.state.borrow();
            SettingsPalette::from_state(&st)
        };
        self.sync_input_themes(pal.colors, cx);

        let mut nav = div()
            .w_full()
            .flex()
            .flex_col()
            .gap(px(3.0));
        for &sec in SettingsSection::ALL {
            let active = self.section == sec;
            nav = nav.child(
                div()
                    .id(("settings-nav", sec as usize))
                    .w_full()
                    .h(px(34.0))
                    .px(px(8.0))
                    .rounded(px(7.0))
                    .bg(if active {
                        pal.accent_soft
                    } else {
                        Hsla::transparent_black()
                    })
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(8.0))
                    .cursor_pointer()
                    .hover(move |s| {
                        s.bg(if active {
                            pal.accent_soft
                        } else {
                            pal.control_hover
                        })
                    })
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, _, _, cx| {
                            if this.section != sec {
                                this.cancel_hotkey_recording(cx);
                                this.section = sec;
                                this.reset_confirm_pending = false;
                                this.scroll_handle.set_offset(point(px(0.0), px(0.0)));
                                if sec == SettingsSection::AppStartup {
                                    this.autostart_cached = is_autostart_enabled();
                                    this.shortcut_installed_cached =
                                        is_start_menu_shortcut_installed();
                                }
                                cx.notify();
                            }
                        }),
                    )
                    .child(
                        div()
                            .flex_shrink_0()
                            .w(px(3.0))
                            .h(px(16.0))
                            .rounded(px(99.0))
                            .bg(if active {
                                pal.accent
                            } else {
                                Hsla::transparent_black()
                            }),
                    )
                    .child(
                        div()
                            .flex_shrink_0()
                            .w(px(16.0))
                            .font_family(FONT_ICON)
                            .text_size(px(13.0))
                            .text_color(if active { pal.accent } else { pal.text_muted })
                            .child(sec.icon_glyph()),
                    )
                    .child(
                        div()
                            .min_w_0()
                            .flex_1()
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .text_ellipsis()
                            .text_size(px(12.5))
                            .font_weight(if active {
                                FontWeight::SEMIBOLD
                            } else {
                                FontWeight::NORMAL
                            })
                            .text_color(if active {
                                pal.text_primary
                            } else {
                                pal.text_body
                            })
                            .child(sec.label()),
                    ),
            );
        }

        let sidebar = div()
            .flex_shrink_0()
            .w(px(SIDEBAR_WIDTH_PX))
            .h_full()
            .p(px(12.0))
            .bg(pal.sidebar_bg)
            .border_r_1()
            .border_color(pal.border)
            .flex()
            .flex_col()
            .gap(px(14.0))
            .child(
                div()
                    .w_full()
                    .px(px(4.0))
                    .pt(px(2.0))
                    .pb(px(4.0))
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(10.0))
                    .child(
                        img(Arc::clone(&self.app_icon))
                            .w(px(32.0))
                            .h(px(32.0))
                            .flex_shrink_0()
                            .object_fit(ObjectFit::Contain),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .child(
                                div()
                                    .text_size(px(14.0))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(pal.text_primary)
                                    .child("SlateHUD"),
                            )
                            .child(
                                div()
                                    .text_size(px(10.5))
                                    .text_color(pal.text_muted)
                                    .child(concat!("Settings · v", env!("CARGO_PKG_VERSION"))),
                            ),
                    ),
            )
            .child(hairline(pal))
            .child(nav);

        let body: gpui::AnyElement = match self.section {
            SettingsSection::Appearance => self.render_appearance(pal, cx).into_any_element(),
            SettingsSection::LayoutDisplay => self.render_layout(pal, cx).into_any_element(),
            SettingsSection::SystemDisks => self.render_system_disks(pal, cx).into_any_element(),
            SettingsSection::NetworkDns => self.render_network_dns(pal, cx).into_any_element(),
            SettingsSection::MediaVisualizer => {
                self.render_media_visualizer(pal, cx).into_any_element()
            }
            SettingsSection::AppsGamesNotes => {
                self.render_apps_games_notes(pal, cx).into_any_element()
            }
            SettingsSection::AppStartup => self.render_app_startup(pal, cx).into_any_element(),
        };

        let current_sec = self.section;
        let reset_section_btn = current_sec.has_section_reset().then(|| {
            div()
                .id("settings-reset-section")
                .flex_shrink_0()
                .px(px(10.0))
                .h(px(26.0))
                .rounded(px(6.0))
                .bg(Hsla::transparent_black())
                .border_1()
                .border_color(pal.border)
                .flex()
                .items_center()
                .justify_center()
                .text_size(px(11.0))
                .font_weight(FontWeight::MEDIUM)
                .text_color(pal.text_muted)
                .whitespace_nowrap()
                .cursor_pointer()
                .tooltip(TextTooltip::factory(
                    "Restore only this tab's settings to defaults.",
                    pal.colors,
                ))
                .hover(move |s| s.bg(pal.control_hover).text_color(pal.text_body))
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, _, _, cx| {
                        cx.stop_propagation();
                        this.reset_section(current_sec, cx);
                    }),
                )
                .child("Reset section")
        });

        let content_pane = div()
            .flex_1()
            .min_w_0()
            .h_full()
            .bg(pal.window_bg)
            .flex()
            .flex_col()
            .child(
                div()
                    .flex_shrink_0()
                    .px(px(22.0))
                    .pt(px(18.0))
                    .pb(px(12.0))
                    .border_b_1()
                    .border_color(pal.border)
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap(px(12.0))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .gap(px(2.0))
                            .child(
                                div()
                                    .text_size(px(18.0))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(pal.text_primary)
                                    .child(self.section.label()),
                            )
                            .child(
                                div()
                                    .text_size(px(11.5))
                                    .text_color(pal.text_muted)
                                    .child(self.section.subtitle()),
                            ),
                    )
                    .when_some(reset_section_btn, |d, btn| d.child(btn)),
            )
            .child(
                div()
                    .id("settings-scroll-body")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .track_scroll(&self.scroll_handle)
                    .px(px(22.0))
                    .py(px(16.0))
                    .child(div().w_full().pb(px(12.0)).child(body)),
            );

        div()
            .id("slate-settings-root")
            .track_focus(&self.root_focus_handle)
            .size_full()
            .bg(pal.window_bg)
            .font_family(FONT_TEXT)
            .text_color(pal.text_body)
            .flex()
            .flex_row()
            .overflow_hidden()
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| {
                    flush_pending_config_save(&this.state, cx);
                }),
            )
            .on_key_down(cx.listener(|this, ev: &KeyDownEvent, _window, cx| {
                if let Some(action) = this.recording_hotkey {
                    this.handle_hotkey_recording_key(action, ev, cx);
                    return;
                }
                if ev.keystroke.key.eq_ignore_ascii_case("escape") {
                    if this.reset_confirm_pending {
                        this.reset_confirm_pending = false;
                        cx.stop_propagation();
                        cx.notify();
                        return;
                    }
                    let st = Rc::clone(&this.state);
                    cx.defer(move |cx| close_settings_window(&st, cx));
                }
            }))
            .child(sidebar)
            .child(content_pane)
    }
}

// ---------------------------------------------------------------------------
// Reusable Settings UI primitives
// ---------------------------------------------------------------------------

fn dot(color: Hsla, size_px: f32) -> gpui::Div {
    div()
        .w(px(size_px))
        .h(px(size_px))
        .rounded(px(99.0))
        .bg(color)
}

fn hairline(pal: SettingsPalette) -> gpui::Div {
    div().w_full().h(px(1.0)).bg(pal.border)
}

fn section_card(pal: SettingsPalette, title: &'static str) -> gpui::Div {
    div()
        .w_full()
        .p(px(14.0))
        .rounded(px(10.0))
        .bg(pal.section_bg)
        .border_1()
        .border_color(pal.border)
        .flex()
        .flex_col()
        .gap(px(10.0))
        .child(
            div()
                .text_size(px(11.0))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(pal.text_muted)
                .child(title.to_uppercase()),
        )
}

fn setting_row(
    pal: SettingsPalette,
    title: &str,
    description: &str,
    control: impl IntoElement,
) -> gpui::Div {
    div()
        .w_full()
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .gap(px(14.0))
        .child(
            div()
                .min_w_0()
                .flex_1()
                .flex()
                .flex_col()
                .gap(px(1.5))
                .child(
                    div()
                        .text_size(px(12.5))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(pal.text_body)
                        .child(title.to_string()),
                )
                .child(
                    div()
                        .text_size(px(11.0))
                        .text_color(pal.text_muted)
                        .child(description.to_string()),
                ),
        )
        .child(div().flex_shrink_0().child(control))
}

fn info_row(pal: SettingsPalette, label: &str, value: &str) -> gpui::Div {
    div()
        .w_full()
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .gap(px(12.0))
        .child(
            div()
                .flex_shrink_0()
                .text_size(px(12.0))
                .font_weight(FontWeight::MEDIUM)
                .text_color(pal.text_muted)
                .child(label.to_string()),
        )
        .child(
            div()
                .min_w_0()
                .overflow_hidden()
                .whitespace_nowrap()
                .text_ellipsis()
                .text_size(px(11.5))
                .text_color(pal.text_body)
                .child(value.to_string()),
        )
}

fn toggle_switch(
    id: &'static str,
    on: bool,
    pal: SettingsPalette,
    on_toggle: impl Fn(&mut App) + 'static,
) -> gpui::Stateful<gpui::Div> {
    let track_bg = if on { pal.accent } else { pal.control_bg };
    let border_c = if on { pal.accent } else { pal.border };
    let knob_bg = if on { pal.accent_fg } else { pal.text_muted };

    div()
        .id(id)
        .w(px(38.0))
        .h(px(21.0))
        .px(px(2.5))
        .rounded(px(99.0))
        .bg(track_bg)
        .border_1()
        .border_color(border_c)
        .flex()
        .flex_row()
        .items_center()
        .when(on, |d| d.justify_end())
        .when(!on, |d| d.justify_start())
        .cursor_pointer()
        .on_mouse_down(MouseButton::Left, move |_, _, cx| {
            cx.stop_propagation();
            on_toggle(cx);
        })
        .child(
            div()
                .w(px(14.0))
                .h(px(14.0))
                .rounded(px(99.0))
                .bg(knob_bg),
        )
}

fn segmented_control<T: Copy + 'static>(
    id_prefix: &'static str,
    options: &[(&'static str, bool, T)],
    pal: SettingsPalette,
    on_pick: impl Fn(T, &mut App) + 'static,
) -> gpui::Div {
    let on_pick = Rc::new(on_pick);
    let mut row = div()
        .p(px(2.5))
        .rounded(px(7.0))
        .bg(pal.control_bg)
        .border_1()
        .border_color(pal.border)
        .flex()
        .flex_row()
        .flex_wrap()
        .items_center()
        .gap(px(2.0));

    for (idx, &(label, active, val)) in options.iter().enumerate() {
        let cb = Rc::clone(&on_pick);
        row = row.child(
            div()
                .id(gpui::SharedString::from(format!("{id_prefix}-{idx}")))
                .px(px(9.5))
                .h(px(24.0))
                .rounded(px(5.0))
                .bg(if active {
                    pal.accent
                } else {
                    Hsla::transparent_black()
                })
                .flex()
                .items_center()
                .justify_center()
                .text_size(px(11.5))
                .font_weight(if active {
                    FontWeight::SEMIBOLD
                } else {
                    FontWeight::NORMAL
                })
                .text_color(if active { pal.accent_fg } else { pal.text_body })
                .cursor_pointer()
                .hover(move |s| {
                    if !active {
                        s.bg(pal.control_hover)
                    } else {
                        s
                    }
                })
                .on_mouse_down(MouseButton::Left, move |_, _, cx| {
                    cx.stop_propagation();
                    cb(val, cx);
                })
                .child(label),
        );
    }
    row
}

fn profile_summary_tooltip(p: &ProfilePreset) -> String {
    let mut cards = Vec::new();
    if p.show_system {
        cards.push("System");
    }
    if p.show_disks {
        cards.push("Disks");
    }
    if p.show_network {
        cards.push("Network");
    }
    if p.show_battery {
        cards.push("Battery");
    }
    if p.show_now_playing {
        cards.push("Now Playing");
    }
    if p.show_visualizer {
        cards.push("Visualizer");
    }
    if p.show_apps {
        cards.push("Apps");
    }
    if p.show_games {
        cards.push("Games");
    }
    if p.show_notes {
        cards.push("Notes");
    }
    let cards_label = if cards.is_empty() {
        "None".to_string()
    } else {
        cards.join(", ")
    };
    let placement = match p.layout_placement {
        LayoutPlacement::Auto => "Auto",
        LayoutPlacement::External => "External",
        LayoutPlacement::Laptop => "Laptop",
        LayoutPlacement::Specific => "Specific display",
    };
    format!(
        "Theme: {} | Placement: {placement} | Cards: {cards_label}",
        p.theme.display_name()
    )
}

fn format_poll_interval(ms: u32) -> String {
    if ms.is_multiple_of(1000) {
        format!("{}s", ms / 1000)
    } else if ms.is_multiple_of(100) {
        format!("{:.1}s", ms as f64 / 1000.0)
    } else {
        format!("{ms}ms")
    }
}

fn action_button_disabled(
    id: impl Into<gpui::ElementId>,
    label: &str,
    disabled: bool,
    pal: SettingsPalette,
    on_click: impl Fn(&gpui::MouseDownEvent, &mut Window, &mut App) + 'static,
) -> gpui::Stateful<gpui::Div> {
    let base = div()
        .id(id)
        .px(px(12.0))
        .h(px(28.0))
        .rounded(px(6.0))
        .bg(pal.control_bg)
        .border_1()
        .border_color(pal.border)
        .flex()
        .items_center()
        .justify_center()
        .text_size(px(11.5))
        .font_weight(FontWeight::MEDIUM)
        .text_color(if disabled { pal.text_muted } else { pal.text_body })
        .whitespace_nowrap()
        .child(label.to_string());
    if disabled {
        base.opacity(0.6).cursor_default()
    } else {
        base.cursor_pointer()
            .hover(move |s| s.bg(pal.control_hover))
            .on_mouse_down(MouseButton::Left, move |ev, window, cx| {
                cx.stop_propagation();
                on_click(ev, window, cx);
            })
    }
}

fn action_button(
    id: impl Into<gpui::ElementId>,
    label: &str,
    primary: bool,
    pal: SettingsPalette,
    on_click: impl Fn(&gpui::MouseDownEvent, &mut Window, &mut App) + 'static,
) -> gpui::Stateful<gpui::Div> {
    let bg = if primary { pal.accent } else { pal.control_bg };
    let border_c = if primary { pal.accent } else { pal.border };
    let fg = if primary { pal.accent_fg } else { pal.text_body };
    let hover_bg = if primary {
        with_alpha(pal.accent, 0.88)
    } else {
        pal.control_hover
    };

    div()
        .id(id)
        .px(px(12.0))
        .h(px(28.0))
        .rounded(px(6.0))
        .bg(bg)
        .border_1()
        .border_color(border_c)
        .flex()
        .items_center()
        .justify_center()
        .text_size(px(11.5))
        .font_weight(FontWeight::MEDIUM)
        .text_color(fg)
        .cursor_pointer()
        .whitespace_nowrap()
        .hover(move |s| s.bg(hover_bg))
        .on_mouse_down(MouseButton::Left, move |ev, window, cx| {
            cx.stop_propagation();
            on_click(ev, window, cx);
        })
        .child(label.to_string())
}

fn stepper_control(
    id_prefix: &'static str,
    value_label: &str,
    pal: SettingsPalette,
    on_dec: impl Fn(&mut App) + 'static,
    on_inc: impl Fn(&mut App) + 'static,
) -> gpui::Div {
    div()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(2.0))
        .p(px(2.0))
        .rounded(px(7.0))
        .bg(pal.control_bg)
        .border_1()
        .border_color(pal.border)
        .child(
            div()
                .id(gpui::SharedString::from(format!("{id_prefix}-dec")))
                .w(px(24.0))
                .h(px(22.0))
                .rounded(px(5.0))
                .flex()
                .items_center()
                .justify_center()
                .text_size(px(13.0))
                .text_color(pal.text_body)
                .cursor_pointer()
                .hover(move |s| s.bg(pal.control_hover))
                .on_mouse_down(MouseButton::Left, move |_, _, cx| {
                    cx.stop_propagation();
                    on_dec(cx);
                })
                .child("\u{2212}"),
        )
        .child(
            div()
                .min_w(px(46.0))
                .px(px(6.0))
                .flex()
                .items_center()
                .justify_center()
                .text_size(px(12.0))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(pal.text_primary)
                .child(value_label.to_string()),
        )
        .child(
            div()
                .id(gpui::SharedString::from(format!("{id_prefix}-inc")))
                .w(px(24.0))
                .h(px(22.0))
                .rounded(px(5.0))
                .flex()
                .items_center()
                .justify_center()
                .text_size(px(13.0))
                .text_color(pal.text_body)
                .cursor_pointer()
                .hover(move |s| s.bg(pal.control_hover))
                .on_mouse_down(MouseButton::Left, move |_, _, cx| {
                    cx.stop_propagation();
                    on_inc(cx);
                })
                .child("+"),
        )
}

#[allow(clippy::too_many_arguments)]
fn slider_control(
    id_prefix: &'static str,
    normalized: f32,
    value_label: &str,
    accent_active: bool,
    track_bounds: Rc<Cell<(f32, f32)>>,
    pal: SettingsPalette,
    on_set: impl Fn(f32, &mut App) + 'static,
    on_release: impl Fn(&mut App) + 'static,
    on_dec: impl Fn(&mut App) + 'static,
    on_inc: impl Fn(&mut App) + 'static,
) -> gpui::Div {
    let norm = normalized.clamp(0.0, 1.0);
    let fill_color = if accent_active {
        pal.accent
    } else {
        with_alpha(pal.text_muted, 0.72)
    };
    let thumb_color = if accent_active {
        pal.accent
    } else {
        pal.text_body
    };
    let track_bg = pal.border;
    let on_set_click = Rc::new(on_set);
    let on_set_drag = Rc::clone(&on_set_click);
    let bounds_paint = Rc::clone(&track_bounds);
    let bounds_click = Rc::clone(&track_bounds);
    let bounds_drag = track_bounds;

    div()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(4.0))
        .p(px(2.0))
        .rounded(px(7.0))
        .bg(pal.control_bg)
        .border_1()
        .border_color(pal.border)
        .child(
            div()
                .id(gpui::SharedString::from(format!("{id_prefix}-dec")))
                .w(px(22.0))
                .h(px(22.0))
                .rounded(px(5.0))
                .flex()
                .items_center()
                .justify_center()
                .text_size(px(13.0))
                .text_color(pal.text_body)
                .cursor_pointer()
                .hover(move |s| s.bg(pal.control_hover))
                .on_mouse_down(MouseButton::Left, move |_, _, cx| {
                    cx.stop_propagation();
                    on_dec(cx);
                })
                .child("\u{2212}"),
        )
        .child(
            div()
                .id(gpui::SharedString::from(format!("{id_prefix}-track")))
                .w(px(116.0))
                .h(px(22.0))
                .px(px(5.0))
                .flex()
                .items_center()
                .cursor_pointer()
                .on_mouse_down(MouseButton::Left, move |ev: &MouseDownEvent, _, cx| {
                    cx.stop_propagation();
                    let (ox, w) = bounds_click.get();
                    if w > 1.0 {
                        let x: f32 = ev.position.x.into();
                        let t = ((x - ox) / w).clamp(0.0, 1.0);
                        on_set_click(t, cx);
                    }
                })
                .on_mouse_move(move |ev: &MouseMoveEvent, _, cx| {
                    if ev.pressed_button != Some(MouseButton::Left) {
                        return;
                    }
                    let (ox, w) = bounds_drag.get();
                    if w > 1.0 {
                        let x: f32 = ev.position.x.into();
                        let t = ((x - ox) / w).clamp(0.0, 1.0);
                        on_set_drag(t, cx);
                    }
                })
                .on_mouse_up(MouseButton::Left, move |_, _, cx| {
                    on_release(cx);
                })
                .child(
                    canvas(
                        move |bounds: Bounds<Pixels>, _, _| {
                            let ox: f32 = bounds.origin.x.into();
                            let w: f32 = bounds.size.width.into();
                            bounds_paint.set((ox, w));
                            bounds
                        },
                        move |bounds, _, window, _| {
                            let w = bounds.size.width.as_f32();
                            let cy = bounds.origin.y.as_f32() + bounds.size.height.as_f32() * 0.5;
                            let track_h = 4.0;
                            let track_y = cy - track_h * 0.5;
                            window.paint_quad(
                                fill(
                                    Bounds::new(
                                        point(bounds.origin.x, px(track_y)),
                                        size(bounds.size.width, px(track_h)),
                                    ),
                                    track_bg,
                                )
                                .corner_radii(px(track_h * 0.5)),
                            );
                            let fill_w = (w * norm).clamp(0.0, w);
                            if fill_w > 0.5 {
                                window.paint_quad(
                                    fill(
                                        Bounds::new(
                                            point(bounds.origin.x, px(track_y)),
                                            size(px(fill_w), px(track_h)),
                                        ),
                                        fill_color,
                                    )
                                    .corner_radii(px(track_h * 0.5)),
                                );
                            }
                            let thumb_d = 12.0;
                            let thumb_cx = bounds.origin.x.as_f32() + fill_w;
                            let thumb_x = (thumb_cx - thumb_d * 0.5)
                                .clamp(bounds.origin.x.as_f32() - thumb_d * 0.35, bounds.origin.x.as_f32() + w - thumb_d * 0.65);
                            let thumb_y = cy - thumb_d * 0.5;
                            window.paint_quad(
                                fill(
                                    Bounds::new(
                                        point(px(thumb_x), px(thumb_y)),
                                        size(px(thumb_d), px(thumb_d)),
                                    ),
                                    thumb_color,
                                )
                                .corner_radii(px(thumb_d * 0.5)),
                            );
                        },
                    )
                    .w_full()
                    .h_full(),
                ),
        )
        .child(
            div()
                .min_w(px(40.0))
                .px(px(4.0))
                .flex()
                .items_center()
                .justify_center()
                .text_size(px(11.5))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(if accent_active {
                    pal.text_primary
                } else {
                    pal.text_muted
                })
                .child(value_label.to_string()),
        )
        .child(
            div()
                .id(gpui::SharedString::from(format!("{id_prefix}-inc")))
                .w(px(22.0))
                .h(px(22.0))
                .rounded(px(5.0))
                .flex()
                .items_center()
                .justify_center()
                .text_size(px(13.0))
                .text_color(pal.text_body)
                .cursor_pointer()
                .hover(move |s| s.bg(pal.control_hover))
                .on_mouse_down(MouseButton::Left, move |_, _, cx| {
                    cx.stop_propagation();
                    on_inc(cx);
                })
                .child("+"),
        )
}

#[cfg(test)]
mod tests {
    use super::*;
    use slate_core::{MonitorKind, PixelRect};

    fn mk_mon(
        dev: &str,
        path: &str,
        friendly: &str,
        kind: MonitorKind,
        primary: bool,
        dims: (i32, i32),
        dpi: u32,
    ) -> MonitorInfo {
        let (w, h) = dims;
        MonitorInfo {
            device_name: dev.to_string(),
            device_path: path.to_string(),
            friendly_name: friendly.to_string(),
            kind,
            is_primary: primary,
            bounds: PixelRect::new(0, 0, w, h),
            work_area: PixelRect::new(0, 0, w, h - 40),
            dpi_x: dpi,
            dpi_y: dpi,
            scale_factor_pct: ((dpi.max(96) * 100) + 48) / 96,
        }
    }

    #[test]
    fn monitor_picker_model_marks_primary_active_selected_and_detects_offline_specific() {
        let laptop = mk_mon(
            r"\\.\DISPLAY1",
            r"\\?\DISPLAY#AUO#1",
            "Built-in Display",
            MonitorKind::Laptop,
            true,
            (1920, 1080),
            120,
        );
        let ext = mk_mon(
            r"\\.\DISPLAY2",
            r"\\?\DISPLAY#DEL422B#2",
            "Dell U2723QE",
            MonitorKind::External,
            false,
            (3840, 2160),
            144,
        );
        let fs = FullscreenState::default();

        // Single monitor in Auto mode: Primary + Active, not Specific-selected, no offline notice.
        let cfg_auto = Config::default();
        let single = build_monitor_picker_model(std::slice::from_ref(&laptop), &cfg_auto, &fs);
        assert_eq!(single.rows.len(), 1);
        assert_eq!(single.rows[0].friendly_name, "Built-in Display");
        assert_eq!(single.rows[0].kind_label, "Laptop");
        assert_eq!(single.rows[0].resolution_dpi_label, "1920\u{00D7}1080 \u{00B7} 125%");
        assert!(single.rows[0].is_primary);
        assert!(single.rows[0].is_active);
        assert!(!single.rows[0].is_selected);
        assert!(single.offline_notice.is_none());

        // Multi-monitor in Specific mode matching external display.
        let cfg_spec = Config {
            layout_placement: LayoutPlacement::Specific,
            layout_target_id: r"\\?\DISPLAY#DEL422B#2".to_string(),
            ..Config::default()
        };
        let multi = build_monitor_picker_model(&[laptop.clone(), ext.clone()], &cfg_spec, &fs);
        assert_eq!(multi.rows.len(), 2);
        assert!(multi.rows[0].is_primary && !multi.rows[0].is_active && !multi.rows[0].is_selected);
        assert!(!multi.rows[1].is_primary && multi.rows[1].is_active && multi.rows[1].is_selected);
        assert_eq!(multi.rows[1].resolution_dpi_label, "3840\u{00D7}2160 \u{00B7} 150%");
        assert!(multi.offline_notice.is_none());

        // External display disconnected: Specific falls back to Primary and shows offline notice
        // WITHOUT mutating layout_target_id.
        let offline = build_monitor_picker_model(std::slice::from_ref(&laptop), &cfg_spec, &fs);
        assert_eq!(offline.rows.len(), 1);
        assert!(offline.rows[0].is_primary);
        assert!(offline.rows[0].is_active);
        assert!(!offline.rows[0].is_selected);
        assert_eq!(
            offline.offline_notice.as_deref(),
            Some("Saved display offline \u{2014} currently showing on Built-in Display")
        );
        assert_eq!(cfg_spec.layout_target_id, r"\\?\DISPLAY#DEL422B#2");

        // Clicking Specific when target_id is empty resolves active monitor's stable ID.
        assert_eq!(
            default_specific_target_id(&[laptop, ext], &cfg_auto, &fs).as_deref(),
            Some(r"\\?\DISPLAY#DEL422B#2")
        );

        // Empty monitor list produces empty rows and offline notice when Specific is configured.
        let headless = build_monitor_picker_model(&[], &cfg_spec, &fs);
        assert!(headless.rows.is_empty());
        assert!(headless.offline_notice.is_some());
    }

    #[test]
    fn keystroke_to_hotkey_spec_handles_modifiers_shifted_symbols_f13_and_bare_rejection() {
        // Normal chord.
        let spec = keystroke_to_hotkey_spec(true, false, true, false, "h").unwrap();
        assert_eq!(format_hotkey(&spec), "Ctrl+Shift+H");

        // GPUI Windows shifted-symbol substitution restores MOD_SHIFT + base key.
        let shifted_num = keystroke_to_hotkey_spec(true, false, false, false, "!").unwrap();
        assert_eq!(format_hotkey(&shifted_num), "Ctrl+Shift+1");
        let shifted_slash = keystroke_to_hotkey_spec(true, true, false, false, "?").unwrap();
        assert_eq!(format_hotkey(&shifted_slash), "Ctrl+Alt+Shift+/");

        // Extended function key F13..=F24 allowed without modifiers.
        let bare_f13 = keystroke_to_hotkey_spec(false, false, false, false, "f13").unwrap();
        assert_eq!(format_hotkey(&bare_f13), "F13");
        let bare_f24 = keystroke_to_hotkey_spec(false, false, false, false, "f24").unwrap();
        assert_eq!(format_hotkey(&bare_f24), "F24");

        // Bare non-F13..F24 keys and unsupported keys are rejected.
        assert!(keystroke_to_hotkey_spec(false, false, false, false, "h").is_err());
        assert!(keystroke_to_hotkey_spec(false, false, false, false, "f12").is_err());
        assert!(keystroke_to_hotkey_spec(true, false, false, false, "tab").is_err());
        assert!(is_pure_modifier_key("control"));
        assert!(is_pure_modifier_key("platform"));
        assert!(!is_pure_modifier_key("h"));
    }

    #[test]
    fn match_display_id_handles_1080p_mixed_dpi_and_negative_coord_monitors() {
        let mk_cand = |id: u64, bounds: PixelRect, work_area: PixelRect, dpi: u32| {
            LogicalDisplayCandidate {
                id: DisplayId::new(id),
                bounds: pixel_rect_to_logical_bounds(bounds, dpi),
                visible_bounds: pixel_rect_to_logical_bounds(work_area, dpi),
            }
        };

        let primary_bounds = PixelRect::new(0, 0, 1920, 1080);
        let primary_wa = PixelRect::new(0, 0, 1920, 1040);
        let right_4k_bounds = PixelRect::new(1920, 0, 5760, 2160);
        let right_4k_wa = PixelRect::new(1920, 0, 5760, 2100);
        let left_1440p_bounds = PixelRect::new(-2560, 0, 0, 1440);
        let left_1440p_wa = PixelRect::new(-2560, 0, 0, 1390);
        let above_bounds = PixelRect::new(0, -1080, 1920, 0);
        let above_wa = PixelRect::new(0, -1080, 1920, -40);

        let candidates = [
            mk_cand(1, primary_bounds, primary_wa, 96),
            mk_cand(2, right_4k_bounds, right_4k_wa, 144),
            mk_cand(3, left_1440p_bounds, left_1440p_wa, 120),
            mk_cand(4, above_bounds, above_wa, 96),
        ];

        // Standard 1080p @ 100%.
        assert_eq!(
            match_display_id_from_candidates(&candidates, primary_bounds, primary_wa, 96),
            Some(DisplayId::new(1))
        );
        // Mixed-DPI 4K @ 150% right of primary.
        assert_eq!(
            match_display_id_from_candidates(&candidates, right_4k_bounds, right_4k_wa, 144),
            Some(DisplayId::new(2))
        );
        // Mixed-DPI 1440p @ 125% at negative X coordinates left of primary.
        assert_eq!(
            match_display_id_from_candidates(&candidates, left_1440p_bounds, left_1440p_wa, 120),
            Some(DisplayId::new(3))
        );
        // Negative Y coordinates above primary.
        assert_eq!(
            match_display_id_from_candidates(&candidates, above_bounds, above_wa, 96),
            Some(DisplayId::new(4))
        );
        // Still matches by outer bounds even if taskbar auto-hide changed work_area between scans.
        let autohide_wa = PixelRect::new(1920, 0, 5760, 2160);
        assert_eq!(
            match_display_id_from_candidates(&candidates, right_4k_bounds, autohide_wa, 144),
            Some(DisplayId::new(2))
        );
        // Disconnected/unknown monitor returns None so caller falls back to centered(None, ...).
        let disconnected = PixelRect::new(6000, 0, 7920, 1080);
        assert_eq!(
            match_display_id_from_candidates(&candidates, disconnected, disconnected, 96),
            None
        );
    }

    #[test]
    fn settings_window_bounds_capture_handles_noop_resize_maximize_and_reset() {
        let opened_default = SettingsOpenedBounds {
            width: 780,
            height: 560,
            maximized: false,
        };
        let zero_size = size(px(0.0), px(0.0));

        // Immediate open-and-close without resizing causes 0 config writes (including ±1 px DPI jitter).
        let mut cfg = Config::default();
        let cap_same = extract_settings_bounds(
            WindowBounds::Windowed(Bounds::new(point(px(100.0), px(100.0)), size(px(781.0), px(559.0)))),
            zero_size,
            zero_size,
        );
        assert!(!apply_captured_settings_bounds(&mut cfg, opened_default, cap_same));
        assert_eq!(cfg.settings_window_width, None);
        assert_eq!(cfg.settings_window_height, None);
        assert!(!cfg.settings_window_maximized);

        // Resizing saves rounded logical dimensions.
        let cap_resized = extract_settings_bounds(
            WindowBounds::Windowed(Bounds::new(point(px(80.0), px(80.0)), size(px(1024.4), px(719.6)))),
            zero_size,
            zero_size,
        );
        assert!(apply_captured_settings_bounds(&mut cfg, opened_default, cap_resized));
        assert_eq!(cfg.settings_window_width, Some(1024));
        assert_eq!(cfg.settings_window_height, Some(720));
        assert!(!cfg.settings_window_maximized);

        // Maximizing records `maximized = true` while preserving restored normal bounds.
        let opened_saved = SettingsOpenedBounds {
            width: 1024,
            height: 720,
            maximized: false,
        };
        let cap_max = extract_settings_bounds(
            WindowBounds::Maximized(Bounds::new(point(px(80.0), px(80.0)), size(px(1100.0), px(760.0)))),
            size(px(1920.0), px(1040.0)),
            size(px(1920.0), px(1040.0)),
        );
        assert!(apply_captured_settings_bounds(&mut cfg, opened_saved, cap_max));
        assert_eq!(cfg.settings_window_width, Some(1100));
        assert_eq!(cfg.settings_window_height, Some(760));
        assert!(cfg.settings_window_maximized);

        // Reopening maximized and immediately closing causes 0 writes.
        let opened_max = SettingsOpenedBounds {
            width: 1100,
            height: 760,
            maximized: true,
        };
        assert!(!apply_captured_settings_bounds(&mut cfg, opened_max, cap_max));

        // Un-maximizing clears `settings_window_maximized` while preserving saved normal size.
        let cap_unmax = extract_settings_bounds(
            WindowBounds::Windowed(Bounds::new(point(px(80.0), px(80.0)), size(px(1100.0), px(760.0)))),
            zero_size,
            zero_size,
        );
        assert!(apply_captured_settings_bounds(&mut cfg, opened_max, cap_unmax));
        assert_eq!(cfg.settings_window_width, Some(1100));
        assert_eq!(cfg.settings_window_height, Some(760));
        assert!(!cfg.settings_window_maximized);

        // Factory Reset while open followed by closing without resizing preserves cleared defaults.
        cfg.reset_app();
        let cap_unchanged_after_reset = extract_settings_bounds(
            WindowBounds::Windowed(Bounds::new(point(px(80.0), px(80.0)), size(px(1024.0), px(720.0)))),
            zero_size,
            zero_size,
        );
        assert!(!apply_captured_settings_bounds(
            &mut cfg,
            opened_saved,
            cap_unchanged_after_reset,
        ));
        assert_eq!(cfg.settings_window_width, None);
        assert_eq!(cfg.settings_window_height, None);
        assert!(!cfg.settings_window_maximized);

        // Windowed fallback uses viewport_size when WindowBounds::Windowed reports 0x0.
        let cap_fallback = extract_settings_bounds(
            WindowBounds::Windowed(Bounds::new(point(px(0.0), px(0.0)), zero_size)),
            size(px(900.0), px(620.0)),
            zero_size,
        );
        assert_eq!(cap_fallback.width, Some(900));
        assert_eq!(cap_fallback.height, Some(620));
        assert!(!cap_fallback.maximized);
    }
}

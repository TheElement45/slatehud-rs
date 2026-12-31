//! System widget card (`CPU`, `GPU`, `VRAM`, `RAM`, `Pagefile`, optional dual sparkline).

use std::cell::RefCell;
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::rc::Rc;
use std::time::{Duration, Instant};

use gpui::{AsyncApp, Context, FontWeight, MouseButton, Render, Window, div, prelude::*, px};
use slate_core::{
    CardId, Config, CpuSnapshot, GpuSnapshot, HistoryRing, PagefileSnapshot, RamSnapshot,
    SensorSource, StatCardStyle,
};
use slate_win32::launch_app_or_uri;

use crate::menu::MenuItem;
use crate::state::{
    AppState, dismiss_menu, mutate_config, notify_all_cards, open_suite_menu, open_theme_picker,
    refresh_cards_after_uncover, sync_all_viewports,
};
use crate::theme::{
    CRIT_MEM_PCT, CRIT_USAGE_PCT, DualSparklineSpec, FONT_ICON, SmoothBarState, TextTooltip,
    ThemeColors, WARN_MEM_PCT, WARN_USAGE_PCT, card_container, dual_sparkline, progress_bar,
    tabular_features,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GpuRenderSig {
    Paused,
    Active {
        usage_pct_disp: u16,
        temp_disp: Option<i16>,
        temp_level: Option<bool>,
        power_disp: Option<i16>,
        fan_value: Option<u32>,
        fan_unit: &'static str,
        source: Option<SensorSource>,
        vram_pct_disp: Option<u16>,
        vram_level: Option<bool>,
        vram_used_tenth_gb: Option<u32>,
        vram_total_tenth_gb: Option<u32>,
    },
}

/// Compact rendered-value signature for `SystemCardView` (zero heap allocations).
/// Identical consecutive signatures skip bar tweens and `cx.notify()` on 1 Hz ticks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct SystemRenderSig {
    cpu_pct_disp: u16,
    cpu_usage_level: Option<bool>,
    cpu_temp_disp: Option<i16>,
    cpu_temp_level: Option<bool>,
    cpu_power_disp: Option<i16>,
    cpu_temp_source: Option<SensorSource>,
    cpu_power_source: Option<SensorSource>,
    cpu_sensor_names_hash: u64,
    gpu: Option<GpuRenderSig>,
    ram_pct_tenth: u16,
    ram_level: Option<bool>,
    ram_used_tenth_gb: u32,
    ram_total_tenth_gb: u32,
    pagefile: Option<(u16, Option<bool>, u32, u32)>,
    history_hash: Option<u64>,
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn compute_system_render_sig(
    cpu: &CpuSnapshot,
    gpu: Option<&GpuSnapshot>,
    ram: &RamSnapshot,
    pagefile: Option<&PagefileSnapshot>,
    sys_history: bool,
    cpu_history: &HistoryRing,
    gpu_history: &HistoryRing,
    warn_enabled: bool,
    temp_warn_c: f64,
    temp_crit_c: f64,
) -> SystemRenderSig {
    let gpu_sig = gpu.map(|g| {
        if g.paused_on_battery {
            GpuRenderSig::Paused
        } else {
            let (vram_pct_disp, vram_level, vram_used_tenth_gb, vram_total_tenth_gb) =
                match (g.vram_used_mib, g.vram_total_mib) {
                    (Some(used), Some(total)) if total > 0 => {
                        let pct = (used as f64 / total as f64) * 100.0;
                        (
                            Some(pct.clamp(0.0, 100.0).round() as u16),
                            ThemeColors::threshold_level(
                                pct,
                                warn_enabled,
                                WARN_MEM_PCT,
                                CRIT_MEM_PCT,
                            ),
                            Some(((used as f64 / 1024.0) * 10.0).round() as u32),
                            Some(((total as f64 / 1024.0) * 10.0).round() as u32),
                        )
                    }
                    _ => (None, None, None, None),
                };
            GpuRenderSig::Active {
                usage_pct_disp: g.usage_pct.clamp(0.0, 100.0).round() as u16,
                temp_disp: g.temp_c.map(|t| t.round() as i16),
                temp_level: g.temp_c.and_then(|t| {
                    ThemeColors::threshold_level(t, warn_enabled, temp_warn_c, temp_crit_c)
                }),
                power_disp: g.power_w.filter(|&w| w >= 0.0).map(|w| w.round() as i16),
                fan_value: g.fan_value,
                fan_unit: g.fan_unit,
                source: g.source,
                vram_pct_disp,
                vram_level,
                vram_used_tenth_gb,
                vram_total_tenth_gb,
            }
        }
    });

    let mut names_h = DefaultHasher::new();
    cpu.temp_name.as_deref().hash(&mut names_h);
    cpu.power_name.as_deref().hash(&mut names_h);
    let cpu_sensor_names_hash = names_h.finish();

    let history_hash = sys_history.then(|| {
        let mut h = DefaultHasher::new();
        cpu_history.len().hash(&mut h);
        for v in cpu_history.iter() {
            (v.clamp(0.0, 100.0).round() as u16).hash(&mut h);
        }
        gpu_history.len().hash(&mut h);
        for v in gpu_history.iter() {
            (v.clamp(0.0, 100.0).round() as u16).hash(&mut h);
        }
        h.finish()
    });

    SystemRenderSig {
        cpu_pct_disp: cpu.usage_pct.clamp(0.0, 100.0).round() as u16,
        cpu_usage_level: ThemeColors::threshold_level(
            cpu.usage_pct,
            warn_enabled,
            WARN_USAGE_PCT,
            CRIT_USAGE_PCT,
        ),
        cpu_temp_disp: cpu.temp_c.map(|t| t.round() as i16),
        cpu_temp_level: cpu.temp_c.and_then(|t| {
            ThemeColors::threshold_level(t, warn_enabled, temp_warn_c, temp_crit_c)
        }),
        cpu_power_disp: cpu.power_w.filter(|&w| w >= 0.0).map(|w| w.round() as i16),
        cpu_temp_source: cpu.temp_source,
        cpu_power_source: cpu.power_source,
        cpu_sensor_names_hash,
        gpu: gpu_sig,
        ram_pct_tenth: (ram.pct.clamp(0.0, 100.0) * 10.0).round() as u16,
        ram_level: ThemeColors::threshold_level(ram.pct, warn_enabled, WARN_MEM_PCT, CRIT_MEM_PCT),
        ram_used_tenth_gb: ((ram.used_bytes as f64 / 1_073_741_824.0) * 10.0).round() as u32,
        ram_total_tenth_gb: ((ram.total_bytes as f64 / 1_073_741_824.0) * 10.0).round() as u32,
        pagefile: pagefile.map(|pf| {
            (
                pf.pct.clamp(0.0, 100.0).round() as u16,
                ThemeColors::threshold_level(pf.pct, warn_enabled, WARN_MEM_PCT, CRIT_MEM_PCT),
                ((pf.used_bytes as f64 / 1_073_741_824.0) * 10.0).round() as u32,
                ((pf.total_bytes as f64 / 1_073_741_824.0) * 10.0).round() as u32,
            )
        }),
        history_hash,
    }
}

pub struct SystemCardView {
    state: Rc<RefCell<AppState>>,
    bars: SmoothBarState,
    anim_running: bool,
    last_sig: Option<SystemRenderSig>,
}

impl SystemCardView {
    pub fn new(state: Rc<RefCell<AppState>>) -> Self {
        Self {
            state,
            bars: SmoothBarState::default(),
            anim_running: false,
            last_sig: None,
        }
    }

    fn read_targets_and_sig(
        st: &AppState,
    ) -> (bool, f32, f32, f32, f32, f32, SystemRenderSig) {
        let animate = st.cfg.ui_animations && !st.hud_covered_by_fullscreen;
        let gpu_pct = st
            .gpu
            .as_ref()
            .filter(|g| !g.paused_on_battery)
            .map(|g| g.usage_pct as f32)
            .unwrap_or(0.0);
        let vram_pct = st
            .gpu
            .as_ref()
            .filter(|g| !g.paused_on_battery)
            .and_then(|g| match (g.vram_used_mib, g.vram_total_mib) {
                (Some(u), Some(t)) if t > 0 => Some((u as f64 / t as f64 * 100.0) as f32),
                _ => None,
            })
            .unwrap_or(0.0);
        let pf_pct = st.pagefile.as_ref().map(|p| p.pct as f32).unwrap_or(0.0);
        let sig = compute_system_render_sig(
            &st.cpu,
            st.gpu.as_ref(),
            &st.ram,
            st.pagefile.as_ref(),
            st.cfg.sys_history,
            &st.cpu_history,
            &st.gpu_history,
            st.cfg.warning_colors_enabled,
            f64::from(st.cfg.temp_warn_c),
            f64::from(st.cfg.temp_crit_c),
        );
        (
            animate,
            st.cpu.usage_pct as f32,
            gpu_pct,
            vram_pct,
            st.ram.pct as f32,
            pf_pct,
            sig,
        )
    }

    pub fn refresh_after_uncover(&mut self, cx: &mut Context<Self>) {
        let (_, cpu_pct, gpu_pct, vram_pct, ram_pct, pf_pct, sig) = {
            let st = self.state.borrow();
            if !st.is_card_visible(CardId::System) {
                return;
            }
            Self::read_targets_and_sig(&st)
        };
        let now = Instant::now();
        self.bars.set_target("cpu", cpu_pct, false, now);
        self.bars.set_target("gpu", gpu_pct, false, now);
        self.bars.set_target("vram", vram_pct, false, now);
        self.bars.set_target("ram", ram_pct, false, now);
        self.bars.set_target("pf", pf_pct, false, now);
        self.bars.snap_all();
        self.last_sig = Some(sig);
        cx.notify();
    }

    pub fn on_telemetry_tick(&mut self, cx: &mut Context<Self>) {
        let (animate, cpu_pct, gpu_pct, vram_pct, ram_pct, pf_pct, next_sig) = {
            let st = self.state.borrow();
            if !st.is_card_visible(CardId::System) || st.hud_covered_by_fullscreen {
                return;
            }
            Self::read_targets_and_sig(&st)
        };
        if self.last_sig.as_ref() == Some(&next_sig) && !self.anim_running {
            return;
        }
        self.last_sig = Some(next_sig);
        let now = Instant::now();
        let mut started = false;
        started |= self.bars.set_target("cpu", cpu_pct, animate, now);
        started |= self.bars.set_target("gpu", gpu_pct, animate, now);
        started |= self.bars.set_target("vram", vram_pct, animate, now);
        started |= self.bars.set_target("ram", ram_pct, animate, now);
        started |= self.bars.set_target("pf", pf_pct, animate, now);
        if !animate {
            self.bars.snap_all();
        }
        if started && !self.anim_running {
            self.anim_running = true;
            cx.spawn(async move |this, cx: &mut AsyncApp| {
                loop {
                    cx.background_executor()
                        .timer(Duration::from_millis(16))
                        .await;
                    let keep_going = this.update(cx, |view, cx| {
                        if view.state.borrow().hud_covered_by_fullscreen {
                            view.bars.snap_all();
                            view.anim_running = false;
                            return false;
                        }
                        let still = view.bars.tick(Instant::now());
                        if !still {
                            view.anim_running = false;
                        }
                        cx.notify();
                        still
                    });
                    match keep_going {
                        Ok(true) => {}
                        _ => break,
                    }
                }
            })
            .detach();
        }
        cx.notify();
    }

    fn open_menu(&self, cx: &mut gpui::App) {
        let (sys_hist, anim, shm, lhm, provider) = {
            let st = self.state.borrow();
            (
                st.cfg.sys_history,
                st.cfg.ui_animations,
                st.cfg.sys_external_sensors_enabled,
                st.cfg.sys_lhm_enabled,
                st.cfg.sys_sensor_provider,
            )
        };
        let on_off = |b: bool| if b { "On" } else { "Off" };

        let st_h = Rc::clone(&self.state);
        let st_a = Rc::clone(&self.state);
        let st_s = Rc::clone(&self.state);
        let st_l = Rc::clone(&self.state);
        let st_p = Rc::clone(&self.state);

        let extras = vec![
            MenuItem::action(
                format!("Toggle CPU/GPU history ({})", on_off(sys_hist)),
                sys_hist,
                move |cx| mutate_config(&st_h, cx, |c| c.sys_history = !c.sys_history),
            ),
            MenuItem::action(
                format!("Toggle UI animations ({})", on_off(anim)),
                anim,
                move |cx| mutate_config(&st_a, cx, |c| c.ui_animations = !c.ui_animations),
            ),
            MenuItem::action(
                format!("Toggle external sensors ({})", on_off(shm)),
                shm,
                move |cx| {
                    mutate_config(&st_s, cx, |c| {
                        c.sys_external_sensors_enabled = !c.sys_external_sensors_enabled;
                    });
                },
            ),
            MenuItem::action(
                format!("Toggle LHM HTTP ({})", on_off(lhm)),
                lhm,
                move |cx| mutate_config(&st_l, cx, |c| c.sys_lhm_enabled = !c.sys_lhm_enabled),
            ),
            MenuItem::action(
                format!("Sensor priority: {}", provider.as_str()),
                false,
                move |cx| {
                    mutate_config(&st_p, cx, |c| {
                        c.sys_sensor_provider = Config::next_sensor_provider(c.sys_sensor_provider);
                    });
                },
            ),
        ];

        open_suite_menu(&self.state, extras, cx);
    }
}

fn format_temp_power(temp_c: Option<f64>, power_w: Option<f64>) -> String {
    let mut parts = Vec::with_capacity(2);
    if let Some(t) = temp_c {
        parts.push(format!("{t:.0}\u{00B0}C"));
    }
    if let Some(w) = power_w
        && w >= 0.0
    {
        parts.push(format!("{w:.0}W"));
    }
    parts.join(" \u{00B7} ")
}

#[allow(clippy::too_many_arguments)]
fn metric_row(
    label: &str,
    primary: String,
    sub: String,
    primary_color: gpui::Hsla,
    sub_color: gpui::Hsla,
    bar_pct: f32,
    bar_color: gpui::Hsla,
    modern: bool,
    colors: ThemeColors,
    scale: f32,
    text_scale: f32,
    tabular: bool,
    tooltip: Option<String>,
) -> gpui::Stateful<gpui::Div> {
    let id = gpui::SharedString::from(format!("sys-row-{label}"));
    let combined = if !modern && !sub.is_empty() {
        format!("{primary} ({sub})")
    } else {
        primary
    };
    let show_sub = modern && !sub.is_empty();
    let t_scale = scale * text_scale;
    let lh_scale = scale * text_scale.clamp(0.90, 1.15);

    let mut row = div()
        .id(id)
        .w_full()
        .min_w_0()
        .flex()
        .flex_col()
        .gap(px(1.5 * scale))
        .child(
            div()
                .w_full()
                .min_w_0()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(4.0 * scale))
                .text_size(px(10.6 * t_scale))
                .line_height(px(13.0 * lh_scale))
                .child(
                    div()
                        .flex_shrink_0()
                        .text_color(colors.secondary)
                        .font_weight(FontWeight::MEDIUM)
                        .child(label.to_string()),
                )
                .child(
                    div()
                        .min_w_0()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(4.0 * scale))
                        .overflow_hidden()
                        .child(
                            div()
                                .flex_shrink_0()
                                .text_size(px(if modern { 11.5 } else { 10.8 } * t_scale))
                                .text_color(primary_color)
                                .font_weight(FontWeight::BOLD)
                                .whitespace_nowrap()
                                .when(tabular, |d| d.font_features(tabular_features()))
                                .child(combined),
                        )
                        .when(show_sub, |d| {
                            d.child(
                                div()
                                    .min_w_0()
                                    .overflow_hidden()
                                    .whitespace_nowrap()
                                    .text_ellipsis()
                                    .text_size(px(10.7 * t_scale))
                                    .text_color(sub_color)
                                    .font_weight(FontWeight::NORMAL)
                                    .when(tabular, |d2| d2.font_features(tabular_features()))
                                    .child(sub),
                            )
                        }),
                ),
        )
        .child(progress_bar(bar_pct, 3.5, colors, bar_color, scale));

    if let Some(tip) = tooltip
        && !tip.is_empty()
    {
        row = row.tooltip(TextTooltip::factory(tip, colors));
    }
    row
}

impl Render for SystemCardView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let (
            colors,
            scale,
            text_scale,
            tabular,
            warn_enabled,
            temp_warn_c,
            temp_crit_c,
            modern,
            sys_history,
            cpu,
            gpu,
            ram,
            pagefile,
            cpu_hist,
            gpu_hist,
        ) = {
            let st = self.state.borrow();
            (
                st.colors(),
                st.ui_scale(),
                st.text_scale(),
                st.cfg.tabular_numbers,
                st.cfg.warning_colors_enabled,
                f64::from(st.cfg.temp_warn_c),
                f64::from(st.cfg.temp_crit_c),
                st.cfg.stat_card_style == StatCardStyle::Modern,
                st.cfg.sys_history,
                st.cpu.clone(),
                st.gpu.clone(),
                st.ram.clone(),
                st.pagefile.clone(),
                if st.cfg.sys_history {
                    st.cpu_history.iter().collect::<Vec<_>>()
                } else {
                    Vec::new()
                },
                if st.cfg.sys_history {
                    st.gpu_history.iter().collect::<Vec<_>>()
                } else {
                    Vec::new()
                },
            )
        };
        let t_scale = scale * text_scale;

        let cpu_temp_level = cpu
            .temp_c
            .and_then(|t| ThemeColors::threshold_level(t, warn_enabled, temp_warn_c, temp_crit_c));
        let cpu_color = if warn_enabled {
            colors.severity_usage(cpu.usage_pct)
        } else {
            colors.text
        };
        let cpu_sub = format_temp_power(cpu.temp_c, cpu.power_w);
        let (cpu_sub_color, cpu_bar_color) = match cpu_temp_level {
            Some(true) => (colors.alert_crit_text(), colors.alert_crit_bar()),
            Some(false) => (
                colors.alert_warn_text(),
                if cpu_color == colors.crit {
                    colors.crit
                } else {
                    colors.alert_warn_bar()
                },
            ),
            None => (colors.muted, colors.bar_color_for(cpu_color)),
        };
        let mut cpu_tip_lines = Vec::new();
        if let Some(t) = cpu.temp_c {
            cpu_tip_lines.push(format!(
                "{}: {} ({t:.0}\u{00B0}C)",
                cpu.temp_source.map(|s| s.as_str()).unwrap_or("Sensor"),
                cpu.temp_name.as_deref().unwrap_or("CPU Temp")
            ));
        }
        if let Some(w) = cpu.power_w {
            cpu_tip_lines.push(format!(
                "{}: {} ({w:.0} W)",
                cpu.power_source.map(|s| s.as_str()).unwrap_or("Sensor"),
                cpu.power_name.as_deref().unwrap_or("CPU Power")
            ));
        }
        let cpu_tip = (!cpu_tip_lines.is_empty()).then(|| cpu_tip_lines.join("\n"));

        // GPU + VRAM rows
        let (gpu_primary, gpu_sub, gpu_pct, gpu_color, gpu_sub_color, gpu_bar_color, gpu_tip) =
            match &gpu {
                Some(g) if g.paused_on_battery => (
                    "Paused".to_string(),
                    "battery".to_string(),
                    0.0f32,
                    colors.muted,
                    colors.muted,
                    colors.muted,
                    Some("NVML GPU polling paused on battery".to_string()),
                ),
                Some(g) => {
                    let sub = format_temp_power(g.temp_c, g.power_w);
                    let lvl = g.temp_c.and_then(|t| {
                        ThemeColors::threshold_level(t, warn_enabled, temp_warn_c, temp_crit_c)
                    });
                    let (sc, bc) = match lvl {
                        Some(true) => (colors.alert_crit_text(), colors.alert_crit_bar()),
                        Some(false) => (colors.alert_warn_text(), colors.alert_warn_bar()),
                        None => (colors.muted, colors.accent),
                    };
                    let src = g.source.map(|s| s.as_str()).unwrap_or("GPU");
                    let pwr = g
                        .power_w
                        .map(|w| format!("{w:.0} W"))
                        .unwrap_or_else(|| "Unavailable".to_string());
                    let fan = g
                        .fan_value
                        .map(|f| format!("{f}{}", g.fan_unit))
                        .unwrap_or_else(|| "Unavailable".to_string());
                    (
                        format!("{:.0}%", g.usage_pct),
                        sub,
                        g.usage_pct as f32,
                        colors.text,
                        sc,
                        bc,
                        Some(format!("Source: {src}\nPower: {pwr}\nFan: {fan}")),
                    )
                }
                None => (
                    "Unavailable".to_string(),
                    String::new(),
                    0.0f32,
                    colors.muted,
                    colors.muted,
                    colors.muted,
                    Some("GPU telemetry unavailable".to_string()),
                ),
            };

        let (vram_primary, vram_sub, vram_pct, vram_color, vram_bar_color, vram_tip) = match &gpu {
            Some(g) if g.paused_on_battery => (
                "Paused".to_string(),
                String::new(),
                0.0f32,
                colors.muted,
                colors.muted,
                Some("GPU VRAM paused on battery".to_string()),
            ),
            Some(g) => match (g.vram_used_mib, g.vram_total_mib) {
                (Some(used), Some(total)) if total > 0 => {
                    let pct = (used as f64 / total as f64) * 100.0;
                    let c = if warn_enabled {
                        colors.severity_mem(pct)
                    } else {
                        colors.text
                    };
                    (
                        format!("{pct:.0}%"),
                        format!("{:.1} / {:.1} GB", used as f64 / 1024.0, total as f64 / 1024.0),
                        pct as f32,
                        c,
                        colors.bar_color_for(c),
                        Some(format!("{pct:.0}% dedicated GPU memory used")),
                    )
                }
                _ => (
                    "Unavailable".to_string(),
                    String::new(),
                    0.0f32,
                    colors.muted,
                    colors.muted,
                    Some("VRAM usage unavailable".to_string()),
                ),
            },
            None => (
                "Unavailable".to_string(),
                String::new(),
                0.0f32,
                colors.muted,
                colors.muted,
                Some("VRAM usage unavailable".to_string()),
            ),
        };

        let ram_color = if warn_enabled {
            colors.severity_mem(ram.pct)
        } else {
            colors.text
        };
        let ram_bar_color = colors.bar_color_for(ram_color);
        let ram_sub = format!(
            "{:.1} / {:.1} GB",
            ram.used_bytes as f64 / 1_073_741_824.0,
            ram.total_bytes as f64 / 1_073_741_824.0
        );

        let st_dismiss = Rc::clone(&self.state);
        let st_title_m = Rc::clone(&self.state);
        let st_title_r = Rc::clone(&self.state);
        let st_theme = Rc::clone(&self.state);
        let st_style = Rc::clone(&self.state);

        let icon_btn = |id: &'static str, glyph: &'static str, tip: &'static str| {
            div()
                .id(id)
                .w(px(16.0 * scale))
                .h(px(16.0 * scale))
                .flex()
                .items_center()
                .justify_center()
                .font_family(FONT_ICON)
                .text_size(px(11.0 * scale))
                .text_color(colors.muted)
                .cursor_pointer()
                .hover(move |s| s.text_color(colors.accent))
                .tooltip(TextTooltip::factory(tip, colors))
                .child(glyph)
        };

        let row_gap = if modern { 3.0 } else { 4.5 } * scale;

        card_container(colors, scale)
            .px(px(16.0 * scale))
            .pt(px(9.0 * scale))
            .pb(px(8.0 * scale))
            .justify_between()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |_, _, _, cx| {
                    dismiss_menu(&st_dismiss, cx);
                }),
            )
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(|this, _, _, cx| {
                    this.open_menu(cx);
                }),
            )
            .child(
                div()
                    .w_full()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .gap(px(if modern { 3.5 } else { 5.0 } * scale))
                    .child(
                        // Header row: SYSTEM + theme + style + taskmgr icons
                        div()
                            .w_full()
                            .min_w_0()
                            .h(px(16.0 * scale))
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .child(
                                div()
                                    .id("sys-title")
                                    .text_size(px(11.4 * t_scale))
                                    .font_weight(FontWeight::BOLD)
                                    .text_color(colors.primary)
                                    .cursor_pointer()
                                    .tooltip(TextTooltip::factory(
                                        "Click: Task Manager\nMiddle-click: single-row / wrap\nRight-click: realign layout",
                                        colors,
                                    ))
                                    .on_mouse_down(MouseButton::Left, |_, _, _| {
                                        let _ = launch_app_or_uri("taskmgr.exe", None, None);
                                    })
                                    .on_mouse_down(MouseButton::Middle, move |_, _, cx| {
                                        cx.stop_propagation();
                                        mutate_config(&st_title_m, cx, |c| {
                                            c.layout_wrap = !c.layout_wrap;
                                        });
                                    })
                                    .on_mouse_down(MouseButton::Right, move |_, _, cx| {
                                        cx.stop_propagation();
                                        let uncovered = st_title_r.borrow_mut().apply_layout();
                                        sync_all_viewports(&st_title_r, cx);
                                        if uncovered {
                                            refresh_cards_after_uncover(&st_title_r, cx);
                                        } else {
                                            notify_all_cards(&st_title_r, cx);
                                        }
                                    })
                                    .child("SYSTEM"),
                            )
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap(px(4.0 * scale))
                                    .child(
                                        icon_btn("sys-btn-theme", "\u{E790}", "Switch SlateHUD theme")
                                            .on_mouse_down(MouseButton::Left, move |_, _, cx| {
                                                cx.stop_propagation();
                                                open_theme_picker(&st_theme, cx);
                                            }),
                                    )
                                    .child(
                                        icon_btn(
                                            "sys-btn-style",
                                            if modern { "\u{E8FD}" } else { "\u{E80A}" },
                                            if modern {
                                                "Switch telemetry cards to Classic layout"
                                            } else {
                                                "Switch telemetry cards to Modern layout"
                                            },
                                        )
                                        .on_mouse_down(MouseButton::Left, move |_, _, cx| {
                                            cx.stop_propagation();
                                            mutate_config(&st_style, cx, |c| {
                                                c.stat_card_style = match c.stat_card_style {
                                                    StatCardStyle::Modern => StatCardStyle::Classic,
                                                    StatCardStyle::Classic => StatCardStyle::Modern,
                                                };
                                            });
                                        }),
                                    )
                                    .child(
                                        icon_btn("sys-btn-taskmgr", "\u{E9D9}", "Open Task Manager")
                                            .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                                cx.stop_propagation();
                                                let _ = launch_app_or_uri("taskmgr.exe", None, None);
                                            }),
                                    ),
                            ),
                    )
                    .child(
                        div()
                            .w_full()
                            .flex()
                            .flex_col()
                            .gap(px(row_gap))
                            .child(metric_row(
                                "CPU",
                                format!("{:.0}%", cpu.usage_pct),
                                cpu_sub,
                                cpu_color,
                                cpu_sub_color,
                                self.bars.value_pct("cpu", cpu.usage_pct as f32),
                                cpu_bar_color,
                                modern,
                                colors,
                                scale,
                                text_scale,
                                tabular,
                                cpu_tip,
                            ))
                            .child(metric_row(
                                "GPU",
                                gpu_primary,
                                gpu_sub,
                                gpu_color,
                                gpu_sub_color,
                                self.bars.value_pct("gpu", gpu_pct),
                                gpu_bar_color,
                                modern,
                                colors,
                                scale,
                                text_scale,
                                tabular,
                                gpu_tip,
                            ))
                            .child(div().w_full().my(px(0.5 * scale)).h(px(1.0)).bg(colors.divider))
                            .when(modern, |d| {
                                d.child(
                                    div()
                                        .text_size(px(10.4 * t_scale))
                                        .line_height(px(12.0 * scale * text_scale.clamp(0.90, 1.15)))
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(colors.muted)
                                        .mt(px(-scale))
                                        .child("Memory"),
                                )
                            })
                            .child(metric_row(
                                "VRAM",
                                vram_primary,
                                vram_sub,
                                vram_color,
                                colors.muted,
                                self.bars.value_pct("vram", vram_pct),
                                vram_bar_color,
                                modern,
                                colors,
                                scale,
                                text_scale,
                                tabular,
                                vram_tip,
                            ))
                            .child(metric_row(
                                "RAM",
                                format!("{:.0}%", ram.pct),
                                ram_sub,
                                ram_color,
                                colors.muted,
                                self.bars.value_pct("ram", ram.pct as f32),
                                ram_bar_color,
                                modern,
                                colors,
                                scale,
                                text_scale,
                                tabular,
                                Some(format!("{:.1}% physical memory in use", ram.pct)),
                            ))
                            .when_some(pagefile, |d, pf| {
                                let pf_color = if warn_enabled {
                                    colors.severity_mem(pf.pct)
                                } else {
                                    colors.text
                                };
                                let pf_bar = colors.bar_color_for(pf_color);
                                let pf_sub = format!(
                                    "{:.1} / {:.1} GB",
                                    pf.used_bytes as f64 / 1_073_741_824.0,
                                    pf.total_bytes as f64 / 1_073_741_824.0
                                );
                                d.child(metric_row(
                                    "Pagefile",
                                    format!("{:.0}%", pf.pct),
                                    pf_sub,
                                    pf_color,
                                    colors.muted,
                                    self.bars.value_pct("pf", pf.pct as f32),
                                    pf_bar,
                                    modern,
                                    colors,
                                    scale,
                                    text_scale,
                                    tabular,
                                    Some("Pagefile usage only (excludes physical RAM)".to_string()),
                                ))
                            }),
                    ),
            )
            .when(sys_history, |d| {
                d.child(
                    div()
                        .w_full()
                        .mt(px(4.0 * scale))
                        .flex()
                        .flex_col()
                        .gap(px(2.0 * scale))
                        .child(
                            div()
                                .text_size(px(10.0 * t_scale))
                                .line_height(px(12.5 * scale * text_scale.clamp(0.90, 1.15)))
                                .text_color(colors.secondary)
                                .child("Recent load (CPU / GPU)"),
                        )
                        .child(dual_sparkline(DualSparklineSpec {
                            series_a: cpu_hist,
                            series_b: Some(gpu_hist),
                            fixed_max: Some(100.0),
                            color_a: colors.accent,
                            color_b: colors.history2,
                            divider_color: colors.divider,
                            height_px: 18.0,
                            scale,
                        })),
                )
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn system_render_sig_ignores_sub_display_jitter_and_detects_real_changes() {
        let hist = HistoryRing::default();
        let mut cpu = CpuSnapshot {
            usage_pct: 2.1,
            temp_c: Some(44.2),
            power_w: Some(12.3),
            ..Default::default()
        };
        let ram = RamSnapshot {
            used_bytes: 8 * 1_073_741_824,
            total_bytes: 32 * 1_073_741_824,
            pct: 25.02,
        };
        let s1 = compute_system_render_sig(
            &cpu, None, &ram, None, false, &hist, &hist, true, 75.0, 85.0,
        );

        // Sub-display jitter (still renders "2%", "44°C", "12W", "25.0%") produces identical signature.
        cpu.usage_pct = 2.4;
        cpu.temp_c = Some(44.4);
        cpu.power_w = Some(12.1);
        let s2 = compute_system_render_sig(
            &cpu, None, &ram, None, false, &hist, &hist, true, 75.0, 85.0,
        );
        assert_eq!(s1, s2);

        // Crossing a visible display threshold ("2%" -> "3%") changes the signature.
        cpu.usage_pct = 2.6;
        let s3 = compute_system_render_sig(
            &cpu, None, &ram, None, false, &hist, &hist, true, 75.0, 85.0,
        );
        assert_ne!(s1, s3);
    }

    #[test]
    fn system_render_sig_detects_threshold_crossings_and_sensor_name_changes() {
        let hist = HistoryRing::default();
        let ram = RamSnapshot {
            used_bytes: 8 * 1_073_741_824,
            total_bytes: 32 * 1_073_741_824,
            pct: 25.0,
        };
        let mut cpu = CpuSnapshot {
            usage_pct: 50.0,
            temp_c: Some(74.6),
            temp_name: Some("Tctl".to_string()),
            power_w: Some(45.0),
            power_name: Some("Package".to_string()),
            ..Default::default()
        };

        // 74.6°C and 75.3°C both round to "75°C", but cross the 75°C warning threshold.
        let below_warn = compute_system_render_sig(
            &cpu, None, &ram, None, false, &hist, &hist, true, 75.0, 85.0,
        );
        cpu.temp_c = Some(75.3);
        let above_warn = compute_system_render_sig(
            &cpu, None, &ram, None, false, &hist, &hist, true, 75.0, 85.0,
        );
        assert_ne!(below_warn, above_warn);

        // With warning colors disabled, 74.6°C vs 75.3°C keep the same signature.
        cpu.temp_c = Some(74.6);
        let off_a = compute_system_render_sig(
            &cpu, None, &ram, None, false, &hist, &hist, false, 75.0, 85.0,
        );
        cpu.temp_c = Some(75.3);
        let off_b = compute_system_render_sig(
            &cpu, None, &ram, None, false, &hist, &hist, false, 75.0, 85.0,
        );
        assert_eq!(off_a, off_b);

        // Changing CPU tooltip sensor names (`temp_name` / `power_name`) invalidates signature.
        let named_a = compute_system_render_sig(
            &cpu, None, &ram, None, false, &hist, &hist, true, 75.0, 85.0,
        );
        cpu.temp_name = Some("Core Max".to_string());
        let named_b = compute_system_render_sig(
            &cpu, None, &ram, None, false, &hist, &hist, true, 75.0, 85.0,
        );
        assert_ne!(named_a, named_b);

        // GPU critical temperature crossing (84.6°C -> 85.2°C, both display "85°C").
        let mut gpu = GpuSnapshot {
            usage_pct: 60.0,
            temp_c: Some(84.6),
            ..Default::default()
        };
        let g_warn = compute_system_render_sig(
            &cpu, Some(&gpu), &ram, None, false, &hist, &hist, true, 75.0, 85.0,
        );
        gpu.temp_c = Some(85.2);
        let g_crit = compute_system_render_sig(
            &cpu, Some(&gpu), &ram, None, false, &hist, &hist, true, 75.0, 85.0,
        );
        assert_ne!(g_warn, g_crit);
    }
}

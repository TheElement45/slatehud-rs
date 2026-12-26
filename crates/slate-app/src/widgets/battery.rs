//! Battery widget card (auto-hidden when `!has_battery`, power-mode pill, health/wear).

use std::cell::RefCell;
use std::rc::Rc;
use std::time::{Duration, Instant};

use gpui::{
    AsyncApp, Bounds, Context, FontWeight, Hsla, MouseButton, Render, Window, canvas, div, fill,
    point, prelude::*, px, size,
};
use slate_core::{BatterySnapshot, CardId, PowerMode, StatCardStyle};
use slate_win32::launch_app_or_uri;

use crate::state::{AppState, WorkerCommand, dismiss_menu, open_suite_menu};
use crate::theme::{
    CRIT_BATT_PCT, CRIT_BATT_WEAR_PCT, SmoothBarState, TextTooltip, WARN_BATT_PCT,
    WARN_BATT_WEAR_PCT, card_container, format_duration_hm, format_watts_signed, pill_badge,
    progress_bar, tabular_features,
};

/// Compact rendered-value signature for `BatteryCardView` (zero heap allocations).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct BatteryRenderSig {
    has_battery: bool,
    percent: Option<u8>,
    on_ac: bool,
    charging: bool,
    remaining_mins: Option<u32>,
    design_mwh: Option<u32>,
    full_charge_mwh: Option<u32>,
    health_pct: Option<u8>,
    wear_pct: Option<u8>,
    rate_tenth_w: Option<i32>,
    power_mode: PowerMode,
}

pub(crate) fn compute_battery_render_sig(b: &BatterySnapshot) -> BatteryRenderSig {
    BatteryRenderSig {
        has_battery: b.has_battery,
        percent: b.percent,
        on_ac: b.on_ac,
        charging: b.charging,
        remaining_mins: b.remaining_secs.map(|r| r / 60),
        design_mwh: b.design_mwh,
        full_charge_mwh: b.full_charge_mwh,
        health_pct: b.health_pct,
        wear_pct: b.wear_pct,
        rate_tenth_w: b.rate_mw.and_then(|m| {
            (m.unsigned_abs() >= 100).then(|| (f64::from(m) / 100.0).round() as i32)
        }),
        power_mode: b.power_mode,
    }
}

pub struct BatteryCardView {
    state: Rc<RefCell<AppState>>,
    bars: SmoothBarState,
    anim_running: bool,
}

impl BatteryCardView {
    pub fn new(state: Rc<RefCell<AppState>>) -> Self {
        Self {
            state,
            bars: SmoothBarState::default(),
            anim_running: false,
        }
    }

    pub fn refresh_after_uncover(&mut self, cx: &mut Context<Self>) {
        let pct = {
            let st = self.state.borrow();
            if !st.is_card_visible(CardId::Battery) {
                return;
            }
            f32::from(st.battery.percent.unwrap_or(0))
        };
        self.bars.set_target("batt", pct, false, Instant::now());
        self.bars.snap_all();
        cx.notify();
    }

    pub fn on_telemetry_tick(&mut self, cx: &mut Context<Self>) {
        let (animate, pct) = {
            let st = self.state.borrow();
            if !st.is_card_visible(CardId::Battery) || st.hud_covered_by_fullscreen {
                return;
            }
            let animate =
                st.cfg.ui_animations && !st.visualizer_hidden && !st.hud_covered_by_fullscreen;
            (animate, f32::from(st.battery.percent.unwrap_or(0)))
        };
        let started = self.bars.set_target("batt", pct, animate, Instant::now());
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
}

fn short_power_mode(mode: PowerMode) -> &'static str {
    match mode {
        PowerMode::Efficiency => "Eff",
        PowerMode::Balanced => "Bal",
        PowerMode::Performance => "Perf",
    }
}

fn describe_battery(
    pct: Option<u8>,
    on_ac: bool,
    charging: bool,
    remaining_secs: Option<u32>,
) -> (&'static str, &'static str, String) {
    if on_ac {
        if pct == Some(100) {
            ("Plugged in", "Status", "Fully charged".to_string())
        } else if charging {
            ("Plugged in", "Status", "Charging".to_string())
        } else {
            ("Plugged in", "Status", "Not charging".to_string())
        }
    } else if let Some(secs) = remaining_secs
        && secs > 0
        && secs < u32::MAX
    {
        ("On battery", "Time left", format_duration_hm(secs))
    } else {
        ("On battery", "Time left", "No estimate".to_string())
    }
}

fn battery_badge_icon(
    pct: f32,
    outline: Hsla,
    fill_color: Hsla,
    scale: f32,
) -> impl IntoElement {
    let clamped = pct.clamp(0.0, 100.0);
    canvas(
        move |bounds, _, _| bounds,
        move |bounds, _, window, _| {
            let body_w = 14.0 * scale;
            let body_h = 8.0 * scale;
            let ox = bounds.origin.x;
            let oy = bounds.origin.y.as_f32() + (bounds.size.height.as_f32() - body_h) * 0.5;
            let body = Bounds::new(point(ox, px(oy)), size(px(body_w), px(body_h)));
            window.paint_quad(gpui::PaintQuad {
                bounds: body,
                corner_radii: gpui::Corners::all(px(1.5 * scale)),
                background: Hsla::transparent_black().into(),
                border_widths: gpui::Edges::all(px(1.0 * scale.max(0.9))),
                border_color: outline,
                border_style: gpui::BorderStyle::Solid,
            });
            let nub = Bounds::new(
                point(ox + px(body_w), px(oy + 2.0 * scale)),
                size(px(2.0 * scale), px(4.0 * scale)),
            );
            window.paint_quad(fill(nub, outline));
            if clamped > 0.0 {
                let inner_w = (10.0 * scale) * (clamped / 100.0);
                let bar = Bounds::new(
                    point(ox + px(2.0 * scale), px(oy + 2.0 * scale)),
                    size(px(inner_w), px(4.0 * scale)),
                );
                window.paint_quad(fill(bar, fill_color));
            }
        },
    )
    .w(px(17.0 * scale))
    .h(px(12.0 * scale))
}

impl Render for BatteryCardView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let (colors, scale, text_scale, tabular, modern, batt) = {
            let st = self.state.borrow();
            (
                st.colors(),
                st.ui_scale(),
                st.text_scale(),
                st.cfg.tabular_numbers,
                st.cfg.stat_card_style == StatCardStyle::Modern,
                st.battery.clone(),
            )
        };
        let t_scale = scale * text_scale;
        let lh_scale = scale * text_scale.clamp(0.90, 1.15);

        let (power_str, life_label, life_value) =
            describe_battery(batt.percent, batt.on_ac, batt.charging, batt.remaining_secs);
        let pct_val = batt.percent.unwrap_or(0);
        let pct_str = batt
            .percent
            .map(|p| format!("{p}%"))
            .unwrap_or_else(|| "Unavailable".to_string());
        let watts = batt.rate_mw.and_then(format_watts_signed);

        let pct_color = if batt.percent.is_none() {
            colors.muted
        } else if !batt.on_ac && pct_val <= CRIT_BATT_PCT {
            colors.crit
        } else if !batt.on_ac && pct_val <= WARN_BATT_PCT {
            colors.warn
        } else {
            colors.text
        };
        let bar_color = colors.bar_color_for(pct_color);

        let mode_short = short_power_mode(batt.power_mode);
        let mode_tip = format!(
            "Power mode: {}\nClick to cycle Efficiency / Balanced / Performance",
            batt.power_mode.as_str()
        );

        let (health_primary, health_sub, health_color, health_tip) =
            match (batt.health_pct, batt.wear_pct) {
                (Some(h), Some(w)) => {
                    let c = if w >= CRIT_BATT_WEAR_PCT {
                        colors.crit
                    } else if w >= WARN_BATT_WEAR_PCT {
                        colors.warn
                    } else {
                        colors.text
                    };
                    let tip = match (batt.design_mwh, batt.full_charge_mwh) {
                        (Some(d), Some(f)) => format!(
                            "Design: {:.1} Wh | Full: {:.1} Wh | Wear: {w}%",
                            f64::from(d) / 1000.0,
                            f64::from(f) / 1000.0
                        ),
                        _ => format!("Health: {h}% | Wear: {w}%"),
                    };
                    (format!("{h}%"), format!("{w}% wear"), c, tip)
                }
                _ => (
                    "Unavailable".to_string(),
                    String::new(),
                    colors.muted,
                    "Battery capacity metadata unavailable".to_string(),
                ),
            };

        let st_dismiss = Rc::clone(&self.state);
        let st_menu = Rc::clone(&self.state);
        let tx_mode = self.state.borrow().worker_tx.clone();
        let tx_mode_classic = tx_mode.clone();

        card_container(colors, scale)
            .px(px(16.0 * scale))
            .pt(px(10.0 * scale))
            .pb(px(9.0 * scale))
            .justify_between()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |_, _, _, cx| dismiss_menu(&st_dismiss, cx)),
            )
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(move |_, _, _, cx| open_suite_menu(&st_menu, Vec::new(), cx)),
            )
            .child(
                div()
                    .w_full()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .gap(px(if modern { 5.0 } else { 4.5 } * scale))
                    .child(
                        // Header: BATTERY + drawn battery badge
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
                                    .id("batt-title")
                                    .text_size(px(11.4 * t_scale))
                                    .font_weight(FontWeight::BOLD)
                                    .text_color(colors.primary)
                                    .cursor_pointer()
                                    .tooltip(TextTooltip::factory(
                                        "Open Windows battery settings",
                                        colors,
                                    ))
                                    .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                        cx.stop_propagation();
                                        let _ = launch_app_or_uri(
                                            "ms-settings:batterysaver",
                                            None,
                                            None,
                                        );
                                    })
                                    .child("BATTERY"),
                            )
                            .child(
                                div()
                                    .id("batt-badge")
                                    .tooltip(TextTooltip::factory(
                                        format!("{power_str}: {life_value}"),
                                        colors,
                                    ))
                                    .child(battery_badge_icon(
                                        f32::from(pct_val),
                                        colors.secondary,
                                        bar_color,
                                        scale,
                                    )),
                            ),
                    )
                    .when(modern, |d| {
                        d.child(
                            div()
                                .w_full()
                                .flex()
                                .flex_row()
                                .items_center()
                                .justify_between()
                                .child(
                                    div()
                                        .flex()
                                        .flex_row()
                                        .items_end()
                                        .gap(px(6.0 * scale))
                                        .child(
                                            div()
                                                .text_size(px(18.0 * t_scale))
                                                .line_height(px(20.0 * lh_scale))
                                                .font_weight(FontWeight::BOLD)
                                                .text_color(pct_color)
                                                .when(tabular, |d| {
                                                    d.font_features(tabular_features())
                                                })
                                                .child(pct_str.clone()),
                                        )
                                        .when_some(watts.clone(), |d, w| {
                                            d.child(
                                                div()
                                                    .text_size(px(11.2 * t_scale))
                                                    .text_color(colors.muted)
                                                    .pb(px(1.5 * scale))
                                                    .when(tabular, |d2| {
                                                        d2.font_features(tabular_features())
                                                    })
                                                    .child(w),
                                            )
                                        }),
                                )
                                .child(
                                    pill_badge(mode_short, colors, scale, 56.0, 18.0, 10.0)
                                        .id("batt-mode-pill")
                                        .tooltip(TextTooltip::factory(mode_tip.clone(), colors))
                                        .on_mouse_down(MouseButton::Left, move |_, _, cx| {
                                            cx.stop_propagation();
                                            let _ =
                                                tx_mode.try_send(WorkerCommand::CyclePowerMode);
                                        }),
                                ),
                        )
                        .child(progress_bar(
                            self.bars.value_pct("batt", f32::from(pct_val)),
                            5.0,
                            colors,
                            bar_color,
                            scale,
                        ))
                        .child(div().w_full().my(px(1.5 * scale)).h(px(1.0)).bg(colors.divider))
                    })
                    .when(!modern, |d| {
                        let classic_pct = match &watts {
                            Some(w) => format!("{pct_str} ({w})"),
                            None => pct_str.clone(),
                        };
                        d.child(
                            div()
                                .w_full()
                                .flex()
                                .flex_row()
                                .items_center()
                                .justify_between()
                                .text_size(px(10.8 * t_scale))
                                .child(
                                    div()
                                        .text_color(colors.secondary)
                                        .font_weight(FontWeight::MEDIUM)
                                        .child("Charge"),
                                )
                                .child(
                                    div()
                                        .text_color(pct_color)
                                        .font_weight(FontWeight::BOLD)
                                        .when(tabular, |d| d.font_features(tabular_features()))
                                        .child(classic_pct),
                                ),
                        )
                        .child(progress_bar(
                            self.bars.value_pct("batt", f32::from(pct_val)),
                            4.0,
                            colors,
                            bar_color,
                            scale,
                        ))
                        .child(
                            div()
                                .w_full()
                                .flex()
                                .flex_row()
                                .items_center()
                                .justify_between()
                                .text_size(px(10.8 * scale))
                                .child(
                                    div()
                                        .text_color(colors.secondary)
                                        .font_weight(FontWeight::MEDIUM)
                                        .child("Power"),
                                )
                                .child(
                                    div()
                                        .flex()
                                        .flex_row()
                                        .items_center()
                                        .gap(px(5.0 * scale))
                                        .child(
                                            div()
                                                .text_color(colors.text)
                                                .font_weight(FontWeight::BOLD)
                                                .child(power_str),
                                        )
                                        .child(
                                            pill_badge(mode_short, colors, scale, 44.0, 16.0, 9.6)
                                                .id("batt-mode-pill-classic")
                                                .tooltip(TextTooltip::factory(
                                                    mode_tip.clone(),
                                                    colors,
                                                ))
                                                .on_mouse_down(
                                                    MouseButton::Left,
                                                    move |_, _, cx| {
                                                        cx.stop_propagation();
                                                        let _ = tx_mode_classic.try_send(
                                                            WorkerCommand::CyclePowerMode,
                                                        );
                                                    },
                                                ),
                                        ),
                                ),
                        )
                    }),
            )
            .child(
                div()
                    .w_full()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .gap(px(2.5 * scale))
                    .child(
                        div()
                            .w_full()
                            .min_w_0()
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .gap(px(4.0 * scale))
                            .text_size(px(11.3 * t_scale))
                            .line_height(px(14.0 * lh_scale))
                            .child(
                                div()
                                    .flex_shrink_0()
                                    .text_color(colors.secondary)
                                    .font_weight(FontWeight::MEDIUM)
                                    .child(life_label),
                            )
                            .child(
                                div()
                                    .min_w_0()
                                    .overflow_hidden()
                                    .whitespace_nowrap()
                                    .text_ellipsis()
                                    .text_size(px(11.0 * t_scale))
                                    .text_color(colors.text)
                                    .font_weight(FontWeight::BOLD)
                                    .when(tabular, |d| d.font_features(tabular_features()))
                                    .child(if modern {
                                        format!("{power_str} \u{00B7} {life_value}")
                                    } else {
                                        life_value
                                    }),
                            ),
                    )
                    .child(
                        div()
                            .id("batt-health-row")
                            .w_full()
                            .min_w_0()
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .gap(px(4.0 * scale))
                            .text_size(px(11.3 * t_scale))
                            .line_height(px(14.0 * lh_scale))
                            .tooltip(TextTooltip::factory(health_tip, colors))
                            .child(
                                div()
                                    .flex_shrink_0()
                                    .text_color(colors.secondary)
                                    .font_weight(FontWeight::MEDIUM)
                                    .child("Health"),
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
                                            .text_size(px(if modern { 11.4 } else { 10.8 } * t_scale))
                                            .text_color(health_color)
                                            .font_weight(FontWeight::BOLD)
                                            .whitespace_nowrap()
                                            .when(tabular, |d| d.font_features(tabular_features()))
                                            .child(if !modern && !health_sub.is_empty() {
                                                format!("{health_primary} ({health_sub})")
                                            } else {
                                                health_primary
                                            }),
                                    )
                                    .when(modern && !health_sub.is_empty(), |d| {
                                        d.child(
                                            div()
                                                .min_w_0()
                                                .overflow_hidden()
                                                .whitespace_nowrap()
                                                .text_ellipsis()
                                                .text_size(px(10.6 * t_scale))
                                                .text_color(colors.muted)
                                                .when(tabular, |d2| {
                                                    d2.font_features(tabular_features())
                                                })
                                                .child(health_sub),
                                        )
                                    }),
                            ),
                    ),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn battery_render_sig_rounds_watts_like_display_and_tracks_capacity() {
        let mut b = BatterySnapshot {
            has_battery: true,
            percent: Some(80),
            on_ac: true,
            charging: true,
            remaining_secs: Some(3600),
            design_mwh: Some(60_000),
            full_charge_mwh: Some(54_000),
            health_pct: Some(90),
            wear_pct: Some(10),
            rate_mw: Some(140),
            power_mode: PowerMode::Balanced,
        };

        // 140 mW ("+0.1 W") vs 160 mW ("+0.2 W") round to different tenths of a watt.
        let s_140 = compute_battery_render_sig(&b);
        b.rate_mw = Some(160);
        let s_160 = compute_battery_render_sig(&b);
        assert_ne!(s_140, s_160);

        // Negative discharge rounding (-140 mW -> "-0.1 W" vs -160 mW -> "-0.2 W").
        b.rate_mw = Some(-140);
        let s_n140 = compute_battery_render_sig(&b);
        b.rate_mw = Some(-160);
        let s_n160 = compute_battery_render_sig(&b);
        assert_ne!(s_n140, s_n160);

        // Below 100 mW deadband matches `format_watts_signed` returning `None`.
        b.rate_mw = Some(80);
        let s_low_pos = compute_battery_render_sig(&b);
        b.rate_mw = Some(-80);
        let s_low_neg = compute_battery_render_sig(&b);
        assert_eq!(s_low_pos, s_low_neg);

        // Capacity tooltip fields (`design_mwh` / `full_charge_mwh`) invalidate signature.
        b.full_charge_mwh = Some(53_500);
        assert_ne!(s_low_neg, compute_battery_render_sig(&b));
        b.full_charge_mwh = Some(54_000);
        b.design_mwh = Some(61_000);
        assert_ne!(s_low_neg, compute_battery_render_sig(&b));
    }
}

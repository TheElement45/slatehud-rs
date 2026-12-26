//! Configurable audio spectrum Visualizer card (`Active` 25 FPS / `Economy` 15 FPS /
//! `Idle` 0 FPS / `Suspended` hidden on fullscreen).
//! Supports `ClassicBars`, `PeakCaps`, `Mirrored`, and `MinimalDots` styles with 24/36/48 bars,
//! sensitivity multiplier, and Fast/Balanced/Smooth decay — zero allocations on hot path and
//! strictly 0 FPS once audio is silent and peak caps finish decaying to 0.

use std::cell::RefCell;
use std::rc::Rc;
use std::time::{Duration, Instant};

use gpui::{
    AsyncApp, Bounds, Context, MouseButton, Render, Window, canvas, fill, point, prelude::*, px,
    size,
};
use slate_core::{
    CardId, VIS_MAX_BAR_COUNT, VisualizerMode, VisualizerPeakState, VisualizerStyle,
    resample_spectrum,
};

use crate::state::{
    AppState, dismiss_menu, notify_card, open_suite_menu, refresh_cards_after_uncover,
    sync_all_viewports,
};
use crate::theme::{card_container, to_hsla, with_alpha};

pub struct VisualizerCardView {
    state: Rc<RefCell<AppState>>,
    levels: [f32; VIS_MAX_BAR_COUNT],
    levels_count: usize,
    cached_bar_count: usize,
    cached_sensitivity: f32,
    levels_valid: bool,
    peaks: VisualizerPeakState,
    last_update: Option<Instant>,
    decay_running: bool,
}

impl VisualizerCardView {
    pub fn new(state: Rc<RefCell<AppState>>) -> Self {
        Self {
            state,
            levels: [0.0; VIS_MAX_BAR_COUNT],
            levels_count: 0,
            cached_bar_count: 0,
            cached_sensitivity: 0.0,
            levels_valid: false,
            peaks: VisualizerPeakState::default(),
            last_update: None,
            decay_running: false,
        }
    }

    /// Clears peaks, cached bar levels, and `vis_caps_active` whenever Visualizer becomes
    /// hidden or suspended (including fullscreen hide).
    pub fn reset_hidden_state(&mut self) {
        self.peaks.reset();
        self.levels.fill(0.0);
        self.levels_valid = false;
        self.last_update = None;
        self.decay_running = false;
        self.state.borrow_mut().vis_caps_active = false;
    }

    /// Clears floating peak caps when switching away from `VisualizerStyle::PeakCaps`.
    pub fn reset_peaks(&mut self) {
        self.peaks.reset();
        self.decay_running = false;
        self.state.borrow_mut().vis_caps_active = false;
    }

    pub fn on_visualizer_snapshot(&mut self, cx: &mut Context<Self>) {
        let now = Instant::now();
        let dt = self
            .last_update
            .map(|prev| now.duration_since(prev).as_secs_f32().clamp(0.01, 0.25))
            .unwrap_or(0.04);
        self.last_update = Some(now);

        let (
            prev_caps_active,
            show_vis,
            vis_hidden,
            style,
            bar_count,
            sensitivity,
            decay,
            vis_mode,
            bands,
            on_battery,
            saver,
            auto_hide,
        ) = {
            let st = self.state.borrow();
            (
                st.vis_caps_active,
                st.cfg.show_visualizer,
                st.visualizer_hidden,
                st.cfg.visualizer_style,
                st.cfg.visualizer_bar_count,
                st.cfg.visualizer_sensitivity,
                st.cfg.visualizer_decay,
                st.visualizer.mode,
                st.visualizer.bands,
                st.battery.has_battery && !st.battery.on_ac,
                st.cfg.visualizer_battery_saver,
                st.cfg.visualizer_auto_hide,
            )
        };

        if !show_vis || vis_hidden || vis_mode == VisualizerMode::Suspended {
            self.reset_hidden_state();
            if prev_caps_active && auto_hide {
                let st = Rc::clone(&self.state);
                cx.defer(move |cx| {
                    let uncovered = st.borrow_mut().apply_layout();
                    sync_all_viewports(&st, cx);
                    if uncovered {
                        refresh_cards_after_uncover(&st, cx);
                    } else {
                        notify_card(&st, CardId::Apps, cx);
                        notify_card(&st, CardId::Visualizer, cx);
                    }
                });
            }
            cx.notify();
            return;
        }

        let count = resample_spectrum(&bands, &mut self.levels, bar_count, sensitivity);
        self.levels_count = count;
        self.cached_bar_count = bar_count;
        self.cached_sensitivity = sensitivity;
        self.levels_valid = true;
        let capturing = vis_mode.captures_loopback();

        if style == VisualizerStyle::PeakCaps {
            if capturing {
                let active = self.peaks.update(&self.levels, count, dt, decay);
                self.state.borrow_mut().vis_caps_active = active;
            } else {
                // Entering Idle while peak caps may still be elevated: decay cleanly to 0, then stop (0 FPS).
                let active = self.peaks.decay_only(count, dt, decay);
                self.state.borrow_mut().vis_caps_active = active;
                if active && !self.decay_running {
                    self.decay_running = true;
                    let step_ms = if on_battery && saver { 67 } else { 40 };
                    cx.spawn(async move |this, cx: &mut AsyncApp| {
                        let mut last = Instant::now();
                        loop {
                            cx.background_executor()
                                .timer(Duration::from_millis(step_ms))
                                .await;
                            let step_dt = last.elapsed().as_secs_f32().clamp(0.01, 0.25);
                            last = Instant::now();
                            let keep = this.update(cx, |view, cx| {
                                let (
                                    prev_caps,
                                    st_style,
                                    st_count,
                                    st_decay,
                                    st_mode,
                                    st_show,
                                    st_hide,
                                    st_auto,
                                ) = {
                                    let st = view.state.borrow();
                                    (
                                        st.vis_caps_active,
                                        st.cfg.visualizer_style,
                                        st.cfg.visualizer_bar_count,
                                        st.cfg.visualizer_decay,
                                        st.visualizer.mode,
                                        st.cfg.show_visualizer,
                                        st.visualizer_hidden,
                                        st.cfg.visualizer_auto_hide,
                                    )
                                };
                                if !st_show
                                    || st_hide
                                    || st_mode == VisualizerMode::Suspended
                                    || st_style != VisualizerStyle::PeakCaps
                                {
                                    if !st_show || st_hide || st_mode == VisualizerMode::Suspended {
                                        view.reset_hidden_state();
                                    } else {
                                        view.reset_peaks();
                                    }
                                    if prev_caps && st_auto {
                                        let st = Rc::clone(&view.state);
                                        cx.defer(move |cx| {
                                            let uncovered = st.borrow_mut().apply_layout();
                                            sync_all_viewports(&st, cx);
                                            if uncovered {
                                                refresh_cards_after_uncover(&st, cx);
                                            } else {
                                                notify_card(&st, CardId::Apps, cx);
                                                notify_card(&st, CardId::Visualizer, cx);
                                            }
                                        });
                                    }
                                    return false;
                                }
                                if st_mode.captures_loopback() {
                                    view.decay_running = false;
                                    return false;
                                }
                                let still = view.peaks.decay_only(st_count, step_dt, st_decay);
                                view.state.borrow_mut().vis_caps_active = still;
                                if !still {
                                    view.decay_running = false;
                                    if prev_caps && st_auto {
                                        let st = Rc::clone(&view.state);
                                        cx.defer(move |cx| {
                                            let uncovered = st.borrow_mut().apply_layout();
                                            sync_all_viewports(&st, cx);
                                            if uncovered {
                                                refresh_cards_after_uncover(&st, cx);
                                            } else {
                                                notify_card(&st, CardId::Apps, cx);
                                                notify_card(&st, CardId::Visualizer, cx);
                                            }
                                        });
                                    }
                                }
                                cx.notify();
                                still
                            });
                            match keep {
                                Ok(true) => {}
                                _ => break,
                            }
                        }
                    })
                    .detach();
                }
            }
        } else {
            self.peaks.reset();
            self.state.borrow_mut().vis_caps_active = false;
            if !capturing {
                self.levels.fill(0.0);
            }
        }

        let next_caps_active = self.state.borrow().vis_caps_active;
        if prev_caps_active && !next_caps_active && auto_hide {
            let st = Rc::clone(&self.state);
            cx.defer(move |cx| {
                let uncovered = st.borrow_mut().apply_layout();
                sync_all_viewports(&st, cx);
                if uncovered {
                    refresh_cards_after_uncover(&st, cx);
                } else {
                    notify_card(&st, CardId::Apps, cx);
                    notify_card(&st, CardId::Visualizer, cx);
                }
            });
        }

        cx.notify();
    }
}

impl Render for VisualizerCardView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let (colors, scale, vis_mode, bands, cover_accent, style, bar_count, sensitivity) = {
            let st = self.state.borrow();
            (
                st.colors(),
                st.ui_scale(),
                st.visualizer.mode,
                st.visualizer.bands,
                st.effective_media_accent(),
                st.cfg.visualizer_style,
                st.cfg.visualizer_bar_count,
                st.cfg.visualizer_sensitivity,
            )
        };

        // Reuse already-resampled `self.levels` from `on_visualizer_snapshot` unless bar count
        // or sensitivity changed in Settings since the last snapshot.
        let count = if !self.levels_valid
            || self.cached_bar_count != bar_count
            || (self.cached_sensitivity - sensitivity).abs() > 1e-4
        {
            let c = resample_spectrum(&bands, &mut self.levels, bar_count, sensitivity);
            self.levels_count = c;
            self.cached_bar_count = bar_count;
            self.cached_sensitivity = sensitivity;
            self.levels_valid = true;
            c
        } else {
            self.levels_count
        };
        let levels = self.levels;
        let peaks_copy = self.peaks.clone();
        let has_active_caps = style == VisualizerStyle::PeakCaps && self.peaks.has_active(count);
        let is_idle = !vis_mode.captures_loopback() && !has_active_caps;
        let active_bg = colors.visualizer_bar_background_with_accent(cover_accent);
        let cap_color = match cover_accent {
            Some([r, g, b]) => {
                let lift = |v: u8| ((f32::from(v) * 0.55 + 255.0 * 0.45) / 255.0).clamp(0.0, 1.0);
                gpui::Rgba {
                    r: lift(r),
                    g: lift(g),
                    b: lift(b),
                    a: 1.0,
                }
                .into()
            }
            None => with_alpha(colors.primary, 0.92),
        };
        let idle_stop = match cover_accent {
            Some([r, g, b]) => with_alpha(
                gpui::Rgba {
                    r: f32::from(r) / 255.0,
                    g: f32::from(g) / 255.0,
                    b: f32::from(b) / 255.0,
                    a: 1.0,
                }
                .into(),
                0.28,
            ),
            None => with_alpha(to_hsla(colors.visualizer_gradient[1].color), 0.28),
        };

        let st_dismiss = Rc::clone(&self.state);
        let st_menu = Rc::clone(&self.state);

        card_container(colors, scale)
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |_, _, _, cx| dismiss_menu(&st_dismiss, cx)),
            )
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(move |_, _, _, cx| open_suite_menu(&st_menu, Vec::new(), cx)),
            )
            .child(
                canvas(
                    move |bounds, _, _| bounds,
                    move |bounds, _, window, _| {
                        if vis_mode == VisualizerMode::Suspended {
                            return;
                        }
                        let card_w = bounds.size.width.as_f32();
                        let card_h = bounds.size.height.as_f32();
                        let inner_w = (card_w - 28.0 * scale).max(120.0 * scale);
                        let pitch = inner_w / count as f32;
                        let bar_w = (pitch * 0.62).clamp(2.0 * scale, 8.0 * scale);
                        let total_w = (count.saturating_sub(1) as f32) * pitch + bar_w;
                        let start_x = bounds.origin.x.as_f32() + (card_w - total_w) * 0.5;
                        let origin_y = bounds.origin.y.as_f32();
                        let base_y = card_h - 10.0 * scale;
                        let max_h = (card_h - 18.0 * scale).max(16.0 * scale);
                        let min_h = 2.0 * scale;
                        let radius = (bar_w * 0.4).max(1.2 * scale);

                        match style {
                            VisualizerStyle::ClassicBars => {
                                for (i, &level) in levels[..count].iter().enumerate() {
                                    let bar_h = if is_idle {
                                        min_h
                                    } else {
                                        (level.clamp(0.0, 1.0) * max_h + min_h).min(max_h + min_h)
                                    };
                                    let x = start_x + i as f32 * pitch;
                                    let y = origin_y + base_y - bar_h;
                                    let rect =
                                        Bounds::new(point(px(x), px(y)), size(px(bar_w), px(bar_h)));
                                    window.paint_quad(
                                        fill(rect, if is_idle { idle_stop.into() } else { active_bg })
                                            .corner_radii(px(radius)),
                                    );
                                }
                            }
                            VisualizerStyle::PeakCaps => {
                                let cap_h = 2.0 * scale;
                                let cap_gap = 2.0 * scale;
                                for (i, &level) in levels[..count].iter().enumerate() {
                                    let eff_lvl = if vis_mode.captures_loopback() {
                                        level.clamp(0.0, 1.0)
                                    } else {
                                        0.0
                                    };
                                    let bar_h = if is_idle {
                                        min_h
                                    } else {
                                        (eff_lvl * (max_h - cap_h - cap_gap) + min_h)
                                            .min(max_h - cap_h)
                                    };
                                    let x = start_x + i as f32 * pitch;
                                    let y = origin_y + base_y - bar_h;
                                    let rect =
                                        Bounds::new(point(px(x), px(y)), size(px(bar_w), px(bar_h)));
                                    window.paint_quad(
                                        fill(
                                            rect,
                                            if eff_lvl <= 0.001 {
                                                idle_stop.into()
                                            } else {
                                                active_bg
                                            },
                                        )
                                        .corner_radii(px(radius)),
                                    );

                                    let cap_lvl = peaks_copy.cap(i);
                                    if cap_lvl > 0.002 {
                                        let cap_y_offset =
                                            (cap_lvl * (max_h - cap_h - cap_gap) + min_h + cap_gap)
                                                .min(max_h);
                                        let cy = origin_y + base_y - cap_y_offset - cap_h;
                                        let cap_rect = Bounds::new(
                                            point(px(x), px(cy.max(origin_y + 4.0 * scale))),
                                            size(px(bar_w), px(cap_h)),
                                        );
                                        window.paint_quad(
                                            fill(cap_rect, cap_color)
                                                .corner_radii(px(cap_h * 0.5)),
                                        );
                                    }
                                }
                            }
                            VisualizerStyle::Mirrored => {
                                let mid_y = origin_y + card_h * 0.5;
                                let half_max = (card_h * 0.5 - 7.0 * scale).max(6.0 * scale);
                                for (i, &level) in levels[..count].iter().enumerate() {
                                    let bar_h = if is_idle {
                                        2.0 * scale
                                    } else {
                                        (level.clamp(0.0, 1.0) * (half_max * 2.0) + 2.0 * scale)
                                            .min(half_max * 2.0)
                                    };
                                    let x = start_x + i as f32 * pitch;
                                    let y = mid_y - bar_h * 0.5;
                                    let rect =
                                        Bounds::new(point(px(x), px(y)), size(px(bar_w), px(bar_h)));
                                    window.paint_quad(
                                        fill(rect, if is_idle { idle_stop.into() } else { active_bg })
                                            .corner_radii(px(radius)),
                                    );
                                }
                            }
                            VisualizerStyle::MinimalDots => {
                                let rows: usize = 6;
                                let dot_gap = 2.0 * scale;
                                let dot_h = ((max_h - (rows - 1) as f32 * dot_gap) / rows as f32)
                                    .max(2.0 * scale);
                                let dot_radius = (dot_h * 0.5).min(bar_w * 0.5);
                                for (i, &level) in levels[..count].iter().enumerate() {
                                    let x = start_x + i as f32 * pitch;
                                    let lit = if is_idle {
                                        1usize
                                    } else {
                                        ((level.clamp(0.0, 1.0) * rows as f32).round() as usize)
                                            .clamp(1, rows)
                                    };
                                    for r in 0..lit {
                                        let dy = origin_y + base_y - dot_h
                                            - r as f32 * (dot_h + dot_gap);
                                        let rect = Bounds::new(
                                            point(px(x), px(dy)),
                                            size(px(bar_w), px(dot_h)),
                                        );
                                        window.paint_quad(
                                            fill(
                                                rect,
                                                if is_idle { idle_stop.into() } else { active_bg },
                                            )
                                            .corner_radii(px(dot_radius)),
                                        );
                                    }
                                }
                            }
                        }
                    },
                )
                .size_full(),
            )
    }
}

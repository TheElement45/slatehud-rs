//! 36-band horizontal audio spectrum Visualizer card (`Active` 25 FPS / `Economy` 15 FPS /
//! `Idle` 0 FPS / `Suspended` hidden on fullscreen). Zero wakeups or repaints when idle.

use std::cell::RefCell;
use std::rc::Rc;

use gpui::{
    Bounds, Context, MouseButton, Render, Window, canvas, fill, point, prelude::*, px, size,
};
use slate_core::{VIS_BAND_COUNT, VisualizerMode};

use crate::state::{AppState, dismiss_menu, open_suite_menu};
use crate::theme::{card_container, to_hsla, with_alpha};

pub struct VisualizerCardView {
    state: Rc<RefCell<AppState>>,
}

impl VisualizerCardView {
    pub fn new(state: Rc<RefCell<AppState>>) -> Self {
        Self { state }
    }
}

impl Render for VisualizerCardView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let (colors, scale, vis_mode, bands, cover_accent) = {
            let st = self.state.borrow();
            let accent = st.effective_media_accent();
            (
                st.colors(),
                st.ui_scale(),
                st.visualizer.mode,
                st.visualizer.bands,
                accent,
            )
        };

        let is_idle = !vis_mode.captures_loopback();
        let active_bg = colors.visualizer_bar_background_with_accent(cover_accent);
        let idle_stop = match cover_accent {
            Some([r, g, b]) => with_alpha(
                gpui::Rgba {
                    r: f32::from(r) / 255.0,
                    g: f32::from(g) / 255.0,
                    b: f32::from(b) / 255.0,
                    a: 1.0,
                }
                .into(),
                0.25,
            ),
            None => with_alpha(to_hsla(colors.visualizer_gradient[1].color), 0.25),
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
                        let bar_w = 5.0 * scale;
                        let pitch = 8.0 * scale;
                        let max_h = 24.0 * scale;
                        let base_y = 34.0 * scale;
                        let min_h = 2.0 * scale;
                        let radius = 2.0 * scale;

                        // Center 36 bars cleanly inside the 320 * scale wide card.
                        let total_w = (VIS_BAND_COUNT as f32 - 1.0) * pitch + bar_w;
                        let start_x = bounds.origin.x.as_f32()
                            + (bounds.size.width.as_f32() - total_w) * 0.5;
                        let origin_y = bounds.origin.y.as_f32();

                        for (i, &level) in bands.iter().enumerate() {
                            let bar_h = if is_idle {
                                min_h
                            } else {
                                (level.clamp(0.0, 1.0) * max_h + min_h).min(max_h + min_h)
                            };
                            let x = start_x + i as f32 * pitch;
                            let y = origin_y + base_y - bar_h;
                            let rect = Bounds::new(point(px(x), px(y)), size(px(bar_w), px(bar_h)));
                            let bg = if is_idle {
                                idle_stop.into()
                            } else {
                                active_bg
                            };
                            window.paint_quad(fill(rect, bg).corner_radii(px(radius)));
                        }
                    },
                )
                .size_full(),
            )
    }
}

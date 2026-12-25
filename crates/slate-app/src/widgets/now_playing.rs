//! NowPlaying widget card (WinRT SMTC + Core Audio + interactive seek/volume + player picker
//! + cover-art HSL accent push + compact idle collapse). Zero `unsafe` code.

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::time::Duration;

use gpui::{
    AsyncApp, Bounds, Context, FontWeight, Hsla, MouseButton, MouseDownEvent, ObjectFit,
    Pixels, Render, ScrollDelta, ScrollEvent, Window, canvas, div, fill, img, point, prelude::*,
    px, size,
};
use slate_core::{MediaCommand, PlaybackState, RepeatMode, format_duration_ms};

use crate::menu::MenuItem;
use crate::state::{
    AppState, dismiss_menu, mutate_config, open_player_picker, open_suite_menu,
};
use crate::theme::{
    FONT_ICON, FONT_TEXT, TextTooltip, card_container, tabular_features, with_alpha,
};

pub struct NowPlayingCardView {
    state: Rc<RefCell<AppState>>,
    show_remaining: bool,
    seek_hovered: bool,
    seek_bar_bounds: Rc<Cell<(f32, f32)>>,
    vol_flash_pct: Option<u8>,
    vol_flash_gen: u64,
}

impl NowPlayingCardView {
    pub fn new(state: Rc<RefCell<AppState>>) -> Self {
        Self {
            state,
            show_remaining: false,
            seek_hovered: false,
            seek_bar_bounds: Rc::new(Cell::new((0.0, 0.0))),
            vol_flash_pct: None,
            vol_flash_gen: 0,
        }
    }

    pub fn flash_volume(&mut self, pct: u8, cx: &mut Context<Self>) {
        self.vol_flash_gen = self.vol_flash_gen.wrapping_add(1);
        let generation = self.vol_flash_gen;
        self.vol_flash_pct = Some(pct);
        cx.notify();

        cx.spawn(async move |this, cx: &mut AsyncApp| {
            cx.background_executor()
                .timer(Duration::from_millis(1200))
                .await;
            let _ = this.update(cx, |v, cx| {
                if v.vol_flash_gen == generation {
                    v.vol_flash_pct = None;
                    cx.notify();
                }
            });
        })
        .detach();
    }

    fn is_idle(media: &slate_core::MediaSnapshot) -> bool {
        media.state == PlaybackState::Stopped
            && (media.session_count == 0 || media.title == "No Track Playing")
    }

    fn focus_or_launch(state: &Rc<RefCell<AppState>>) {
        let st = state.borrow();
        if Self::is_idle(&st.media) {
            st.launch_music_app();
        } else {
            st.media_engine.send_command(MediaCommand::FocusPlayer);
        }
    }

    fn play_pause_or_launch(state: &Rc<RefCell<AppState>>) {
        let st = state.borrow();
        if Self::is_idle(&st.media) {
            st.launch_music_app();
        } else {
            st.media_engine.send_command(MediaCommand::PlayPause);
        }
    }

    fn open_menu(&self, cx: &mut gpui::App) {
        let (is_idle, locked, cover_accent, compact_idle) = {
            let st = self.state.borrow();
            (
                Self::is_idle(&st.media),
                st.media.locked,
                st.cfg.media_cover_accent,
                st.cfg.media_compact_idle,
            )
        };
        let on_off = |b: bool| if b { "On" } else { "Off" };

        let st_focus = Rc::clone(&self.state);
        let st_cover = Rc::clone(&self.state);
        let st_lock = Rc::clone(&self.state);
        let st_pick = Rc::clone(&self.state);
        let st_accent = Rc::clone(&self.state);
        let st_compact = Rc::clone(&self.state);

        let extras = vec![
            MenuItem::action(
                if is_idle {
                    "Open music app"
                } else {
                    "Focus player"
                },
                false,
                move |_| Self::focus_or_launch(&st_focus),
            ),
            MenuItem::action("Refresh album art", false, move |_| {
                st_cover
                    .borrow()
                    .media_engine
                    .send_command(MediaCommand::RefetchCover);
            }),
            MenuItem::action(
                format!("Lock player ({})", on_off(locked)),
                locked,
                move |_| {
                    st_lock
                        .borrow()
                        .media_engine
                        .send_command(MediaCommand::ToggleLockPlayer);
                },
            ),
            MenuItem::action("Switch player...", false, move |cx| {
                open_player_picker(&st_pick, cx);
            }),
            MenuItem::action(
                format!("Album art accent ({})", on_off(cover_accent)),
                cover_accent,
                move |cx| {
                    mutate_config(&st_accent, cx, |c| {
                        c.media_cover_accent = !c.media_cover_accent;
                    });
                },
            ),
            MenuItem::action(
                format!("Compact idle mode ({})", on_off(compact_idle)),
                compact_idle,
                move |cx| {
                    mutate_config(&st_compact, cx, |c| {
                        c.media_compact_idle = !c.media_compact_idle;
                    });
                },
            ),
        ];

        open_suite_menu(&self.state, extras, cx);
    }
}

fn cover_thumb(
    verified_path: Option<std::path::PathBuf>,
    size_px: f32,
    colors: crate::theme::ThemeColors,
    scale: f32,
) -> impl IntoElement {
    let fallback = move || {
        div()
            .size_full()
            .flex()
            .items_center()
            .justify_center()
            .font_family(FONT_ICON)
            .text_size(px((size_px * 0.38) * scale))
            .text_color(colors.muted)
            .child("\u{E8D6}")
            .into_any_element()
    };

    div()
        .flex_shrink_0()
        .w(px(size_px * scale))
        .h(px(size_px * scale))
        .rounded(px(colors.inner_radius(7.0, 12.0) * scale))
        .bg(colors.pill)
        .border_1()
        .border_color(colors.divider)
        .overflow_hidden()
        .flex()
        .items_center()
        .justify_center()
        .child(match verified_path {
            Some(p) => img(p)
                .size_full()
                .object_fit(ObjectFit::Cover)
                .with_fallback(fallback)
                .into_any_element(),
            None => fallback(),
        })
}

fn volume_icon_glyph(muted: bool, pct: u8) -> &'static str {
    if muted || pct == 0 {
        "\u{E74F}"
    } else if pct < 34 {
        "\u{E993}"
    } else if pct < 67 {
        "\u{E994}"
    } else {
        "\u{E995}"
    }
}

impl Render for NowPlayingCardView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let (
            colors,
            scale,
            text_scale,
            tabular,
            media,
            cover_exists,
            audio,
            compact_idle,
            cover_accent_rgb,
        ) = {
            let st = self.state.borrow();
            (
                st.colors(),
                st.ui_scale(),
                st.text_scale(),
                st.cfg.tabular_numbers,
                st.media.clone(),
                st.media_cover_exists,
                st.audio.clone(),
                st.cfg.media_compact_idle,
                st.effective_media_accent(),
            )
        };
        let t_scale = scale * text_scale;
        let lh_scale = scale * text_scale.clamp(0.90, 1.15);

        let active_accent: Hsla = match cover_accent_rgb {
            Some([r, g, b]) => gpui::Rgba {
                r: f32::from(r) / 255.0,
                g: f32::from(g) / 255.0,
                b: f32::from(b) / 255.0,
                a: 1.0,
            }
            .into(),
            None => colors.accent,
        };

        let is_idle = Self::is_idle(&media);
        let is_compact = compact_idle && is_idle;
        let vol_pct = audio.volume_percent();
        let vol_glyph = volume_icon_glyph(audio.muted, vol_pct);
        let vol_text = if let Some(flash) = self.vol_flash_pct {
            format!("Vol {flash}%")
        } else if audio.muted {
            "Mute".to_string()
        } else {
            format!("{vol_pct}%")
        };
        let vol_color = if self.vol_flash_pct.is_some() {
            active_accent
        } else if audio.muted {
            colors.muted
        } else {
            colors.secondary
        };

        let st_dismiss = Rc::clone(&self.state);
        let st_wheel = Rc::clone(&self.state);
        let st_art_l = Rc::clone(&self.state);
        let st_art_m = Rc::clone(&self.state);
        let st_vol_l = Rc::clone(&self.state);
        let st_vol_m = Rc::clone(&self.state);
        let st_pp = Rc::clone(&self.state);

        let base_card = card_container(colors, scale)
            .px(px(12.0 * scale))
            .py(px(if is_compact { 8.0 } else { 9.0 } * scale))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |_, _, _, cx| dismiss_menu(&st_dismiss, cx)),
            )
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(|this, _, _, cx| this.open_menu(cx)),
            )
            .on_scroll(cx.listener(move |this, ev: &ScrollEvent, _, cx| {
                let dy = match ev.delta {
                    ScrollDelta::Lines(p) => p.y,
                    ScrollDelta::Pixels(p) => p.y.as_f32(),
                };
                if dy.abs() < 0.01 {
                    return;
                }
                cx.stop_propagation();
                let delta = if dy > 0.0 { 0.02f32 } else { -0.02f32 };
                let cur_pct = st_wheel.borrow().audio.volume_percent();
                let est = ((i16::from(cur_pct) + if delta > 0.0 { 2 } else { -2 }).clamp(0, 100))
                    as u8;
                st_wheel.borrow().spawn_volume_delta(delta);
                this.flash_volume(est, cx);
            }));

        if is_compact {
            return base_card.justify_center().child(
                div()
                    .w_full()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(10.0 * scale))
                    .child(
                        div()
                            .id("np-art-compact")
                            .cursor_pointer()
                            .tooltip(TextTooltip::factory("Click: open music app", colors))
                            .on_mouse_down(MouseButton::Left, move |_, _, cx| {
                                cx.stop_propagation();
                                Self::focus_or_launch(&st_art_l);
                            })
                            .child(cover_thumb(None, 46.0, colors, scale)),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .gap(px(2.0 * scale))
                            .child(
                                div()
                                    .text_size(px(11.0 * t_scale))
                                    .font_weight(FontWeight::BOLD)
                                    .text_color(colors.primary)
                                    .overflow_hidden()
                                    .whitespace_nowrap()
                                    .text_ellipsis()
                                    .child("No Track Playing"),
                            )
                            .child(
                                div()
                                    .text_size(px(10.6 * t_scale))
                                    .text_color(colors.muted)
                                    .overflow_hidden()
                                    .whitespace_nowrap()
                                    .text_ellipsis()
                                    .child("Click play to open music app"),
                            ),
                    )
                    .child(
                        div()
                            .id("np-vol-compact")
                            .flex_shrink_0()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(3.0 * scale))
                            .cursor_pointer()
                            .tooltip(TextTooltip::factory(
                                "Scroll: volume \u{00B1}2%\nClick: mute | Middle-click: switch output",
                                colors,
                            ))
                            .on_mouse_down(MouseButton::Left, move |_, _, cx| {
                                cx.stop_propagation();
                                st_vol_l.borrow().spawn_toggle_mute();
                            })
                            .on_mouse_down(MouseButton::Middle, move |_, _, cx| {
                                cx.stop_propagation();
                                st_vol_m.borrow().spawn_cycle_audio_device();
                            })
                            .child(
                                div()
                                    .font_family(FONT_ICON)
                                    .text_size(px(10.5 * scale))
                                    .text_color(vol_color)
                                    .child(vol_glyph),
                            )
                            .child(
                                div()
                                    .text_size(px(10.5 * t_scale))
                                    .text_color(vol_color)
                                    .when(tabular, |d| d.font_features(tabular_features()))
                                    .child(vol_text),
                            ),
                    )
                    .child(
                        div()
                            .id("np-pp-compact")
                            .flex_shrink_0()
                            .w(px(28.0 * scale))
                            .h(px(28.0 * scale))
                            .rounded(px(99.0))
                            .bg(with_alpha(active_accent, 0.22))
                            .border_1()
                            .border_color(with_alpha(active_accent, 0.65))
                            .flex()
                            .items_center()
                            .justify_center()
                            .font_family(FONT_ICON)
                            .text_size(px(11.5 * scale))
                            .text_color(active_accent)
                            .cursor_pointer()
                            .hover(move |s| s.bg(with_alpha(active_accent, 0.35)))
                            .on_mouse_down(MouseButton::Left, move |_, _, cx| {
                                cx.stop_propagation();
                                Self::play_pause_or_launch(&st_pp);
                            })
                            .child("\u{E768}"),
                    ),
            );
        }

        let player_label = if media.player_name.is_empty() {
            if is_idle {
                "Idle".to_string()
            } else {
                "Media".to_string()
            }
        } else {
            media.player_name.clone()
        };

        let elapsed_str = format_duration_ms(media.position_ms);
        let total_str = if self.show_remaining && media.duration_ms > 0 {
            format!(
                "-{}",
                format_duration_ms(media.duration_ms.saturating_sub(media.position_ms))
            )
        } else {
            format_duration_ms(media.duration_ms)
        };
        let progress_frac = if media.duration_ms > 0 {
            (media.position_ms as f32 / media.duration_ms as f32).clamp(0.0, 1.0)
        } else {
            0.0
        };
        let can_seek = media.duration_ms > 0 && media.caps.seek;

        let st_src_l = Rc::clone(&self.state);
        let st_src_m = Rc::clone(&self.state);
        let st_lock_l = Rc::clone(&self.state);
        let st_lock_m = Rc::clone(&self.state);
        let st_title_l = Rc::clone(&self.state);
        let st_title_m = Rc::clone(&self.state);
        let st_artist_l = Rc::clone(&self.state);
        let st_seek = Rc::clone(&self.state);
        let st_shuf = Rc::clone(&self.state);
        let st_prev = Rc::clone(&self.state);
        let st_next = Rc::clone(&self.state);
        let st_rep = Rc::clone(&self.state);
        let st_dev_l = Rc::clone(&self.state);
        let st_dev_m = Rc::clone(&self.state);

        let seek_bounds_paint = Rc::clone(&self.seek_bar_bounds);
        let seek_bounds_click = Rc::clone(&self.seek_bar_bounds);
        let seek_hovered = self.seek_hovered;

        let show_shuf_rep = !is_idle;
        let pp_glyph = if media.state == PlaybackState::Playing {
            "\u{E769}"
        } else {
            "\u{E768}"
        };
        let rep_glyph = if media.repeat == RepeatMode::Track {
            "\u{E8ED}"
        } else {
            "\u{E8EE}"
        };

        let transport_icon = |id: &'static str,
                              glyph: &'static str,
                              active: bool,
                              enabled: bool,
                              tip: String| {
            let fg = if active && enabled {
                active_accent
            } else {
                colors.secondary
            };
            div()
                .id(id)
                .relative()
                .w(px(22.0 * scale))
                .h(px(22.0 * scale))
                .rounded(px(99.0))
                .flex()
                .items_center()
                .justify_center()
                .font_family(FONT_ICON)
                .text_size(px(10.5 * scale))
                .text_color(fg)
                .when(!enabled, |d| d.opacity(0.35))
                .when(enabled, |d| {
                    d.cursor_pointer().hover(move |s| {
                        s.bg(colors.tile_hover_surface())
                            .text_color(colors.primary)
                    })
                })
                .tooltip(TextTooltip::factory(tip, colors))
                .child(glyph)
        };

        let shuffle_supported = media.can_shuffle;
        let repeat_supported = media.can_repeat;
        let shuffle_tip = if !shuffle_supported {
            format!("Shuffle not supported by {player_label} (Windows SMTC)")
        } else if media.shuffle {
            "Shuffle: On (click to turn off)".to_string()
        } else {
            "Shuffle: Off (click to turn on)".to_string()
        };
        let repeat_tip = if !repeat_supported {
            format!("Repeat not supported by {player_label} (Windows SMTC)")
        } else {
            match media.repeat {
                RepeatMode::Off => "Repeat: Off (click for All)".to_string(),
                RepeatMode::List => "Repeat: All (click for One)".to_string(),
                RepeatMode::Track => "Repeat: One (click for Off)".to_string(),
            }
        };

        let dev_name = if audio.device_name.is_empty() {
            "Audio Output".to_string()
        } else {
            audio.device_name.clone()
        };

        base_card.justify_between().child(
            // Top section: Art + Source/Title/Artist
            div()
                .w_full()
                .min_w_0()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(10.0 * scale))
                .child(
                    div()
                        .id("np-cover-art")
                        .cursor_pointer()
                        .tooltip(TextTooltip::factory(
                            "Click: focus / open player\nMiddle-click: refetch album art",
                            colors,
                        ))
                        .on_mouse_down(MouseButton::Left, move |_, _, cx| {
                            cx.stop_propagation();
                            Self::focus_or_launch(&st_art_l);
                        })
                        .on_mouse_down(MouseButton::Middle, move |_, _, cx| {
                            cx.stop_propagation();
                            st_art_m
                                .borrow()
                                .media_engine
                                .send_command(MediaCommand::RefetchCover);
                        })
                        .child(cover_thumb(
                            cover_exists.then(|| media.cover_path.clone()).flatten(),
                            62.0,
                            colors,
                            scale,
                        )),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .h(px(62.0 * scale))
                        .flex()
                        .flex_col()
                        .justify_between()
                        .child(
                            // Source player + session/lock pill + volume readout
                            div()
                                .w_full()
                                .min_w_0()
                                .flex()
                                .flex_row()
                                .items_center()
                                .justify_between()
                                .gap(px(4.0 * scale))
                                .child(
                                    div()
                                        .min_w_0()
                                        .flex()
                                        .flex_row()
                                        .items_center()
                                        .gap(px(4.0 * scale))
                                        .child(
                                            div()
                                                .id("np-player-name")
                                                .min_w_0()
                                                .overflow_hidden()
                                                .whitespace_nowrap()
                                                .text_ellipsis()
                                                .text_size(px(10.6 * t_scale))
                                                .font_weight(FontWeight::SEMIBOLD)
                                                .text_color(active_accent)
                                                .cursor_pointer()
                                                .tooltip(TextTooltip::factory(
                                                    "Click: next player\nMiddle-click: lock / unlock player",
                                                    colors,
                                                ))
                                                .on_mouse_down(MouseButton::Left, move |_, _, cx| {
                                                    cx.stop_propagation();
                                                    st_src_l
                                                        .borrow()
                                                        .media_engine
                                                        .send_command(MediaCommand::NextPlayer);
                                                })
                                                .on_mouse_down(
                                                    MouseButton::Middle,
                                                    move |_, _, cx| {
                                                        cx.stop_propagation();
                                                        st_src_m.borrow().media_engine.send_command(
                                                            MediaCommand::ToggleLockPlayer,
                                                        );
                                                    },
                                                )
                                                .child(player_label),
                                        )
                                        .when(media.session_count > 1 || media.locked, |d| {
                                            let badge_text = if media.locked {
                                                format!("\u{E72E} {}", media.session_count.max(1))
                                            } else {
                                                format!("{}", media.session_count)
                                            };
                                            d.child(
                                                div()
                                                    .id("np-session-badge")
                                                    .flex_shrink_0()
                                                    .px(px(4.0 * scale))
                                                    .h(px(14.0 * scale))
                                                    .rounded(px(colors.inner_radius(4.0, 6.0) * scale))
                                                    .bg(if media.locked {
                                                        with_alpha(active_accent, 0.22)
                                                    } else {
                                                        colors.pill
                                                    })
                                                    .border_1()
                                                    .border_color(if media.locked {
                                                        with_alpha(active_accent, 0.55)
                                                    } else {
                                                        colors.divider
                                                    })
                                                    .flex()
                                                    .items_center()
                                                    .justify_center()
                                                    .font_family(FONT_TEXT)
                                                    .text_size(px(9.6 * scale))
                                                    .text_color(if media.locked {
                                                        active_accent
                                                    } else {
                                                        colors.muted
                                                    })
                                                    .cursor_pointer()
                                                    .tooltip(TextTooltip::factory(
                                                        "Click: pick active player\nMiddle-click: toggle lock",
                                                        colors,
                                                    ))
                                                    .on_mouse_down(
                                                        MouseButton::Left,
                                                        move |_, _, cx| {
                                                            cx.stop_propagation();
                                                            open_player_picker(&st_lock_l, cx);
                                                        },
                                                    )
                                                    .on_mouse_down(
                                                        MouseButton::Middle,
                                                        move |_, _, cx| {
                                                            cx.stop_propagation();
                                                            st_lock_m
                                                                .borrow()
                                                                .media_engine
                                                                .send_command(
                                                                    MediaCommand::ToggleLockPlayer,
                                                                );
                                                        },
                                                    )
                                                    .child(badge_text),
                                            )
                                        }),
                                )
                                .child(
                                    div()
                                        .id("np-vol-row")
                                        .flex_shrink_0()
                                        .flex()
                                        .flex_row()
                                        .items_center()
                                        .gap(px(3.0 * scale))
                                        .cursor_pointer()
                                        .tooltip(TextTooltip::factory(
                                            "Scroll anywhere: volume \u{00B1}2%\nClick: mute | Middle-click: switch output",
                                            colors,
                                        ))
                                        .on_mouse_down(MouseButton::Left, move |_, _, cx| {
                                            cx.stop_propagation();
                                            st_vol_l.borrow().spawn_toggle_mute();
                                        })
                                        .on_mouse_down(MouseButton::Middle, move |_, _, cx| {
                                            cx.stop_propagation();
                                            st_vol_m.borrow().spawn_cycle_audio_device();
                                        })
                                        .child(
                                            div()
                                                .font_family(FONT_ICON)
                                                .text_size(px(10.0 * scale))
                                                .text_color(vol_color)
                                                .child(vol_glyph),
                                        )
                                        .child(
                                            div()
                                                .text_size(px(10.4 * t_scale))
                                                .font_weight(FontWeight::MEDIUM)
                                                .text_color(vol_color)
                                                .when(tabular, |d| {
                                                    d.font_features(tabular_features())
                                                })
                                                .child(vol_text),
                                        ),
                                ),
                        )
                        .child(
                            div()
                                .id("np-track-title")
                                .w_full()
                                .min_w_0()
                                .overflow_hidden()
                                .whitespace_nowrap()
                                .text_ellipsis()
                                .text_size(px(12.0 * t_scale))
                                .line_height(px(14.5 * lh_scale))
                                .font_weight(FontWeight::BOLD)
                                .text_color(colors.primary)
                                .cursor_pointer()
                                .tooltip(TextTooltip::factory(
                                    format!(
                                        "{}\nClick: focus player | Middle-click: next player",
                                        media.title
                                    ),
                                    colors,
                                ))
                                .on_mouse_down(MouseButton::Left, move |_, _, cx| {
                                    cx.stop_propagation();
                                    Self::focus_or_launch(&st_title_l);
                                })
                                .on_mouse_down(MouseButton::Middle, move |_, _, cx| {
                                    cx.stop_propagation();
                                    st_title_m
                                        .borrow()
                                        .media_engine
                                        .send_command(MediaCommand::NextPlayer);
                                })
                                .child(media.title.clone()),
                        )
                        .child(
                            div()
                                .id("np-track-artist")
                                .w_full()
                                .min_w_0()
                                .overflow_hidden()
                                .whitespace_nowrap()
                                .text_ellipsis()
                                .text_size(px(11.2 * t_scale))
                                .line_height(px(13.5 * lh_scale))
                                .text_color(colors.secondary)
                                .cursor_pointer()
                                .on_mouse_down(MouseButton::Left, move |_, _, cx| {
                                    cx.stop_propagation();
                                    Self::focus_or_launch(&st_artist_l);
                                })
                                .child(media.artist.clone()),
                        ),
                ),
        )
        .child(
            // Middle section: Elapsed + interactive seek bar + Total/-Remaining
            div()
                .w_full()
                .min_w_0()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(6.0 * scale))
                .child(
                    div()
                        .flex_shrink_0()
                        .text_size(px(10.4 * t_scale))
                        .text_color(colors.muted)
                        .when(tabular, |d| d.font_features(tabular_features()))
                        .child(elapsed_str),
                )
                .child(
                    div()
                        .id("np-seek-wrap")
                        .flex_1()
                        .min_w_0()
                        .h(px(14.0 * scale))
                        .flex()
                        .items_center()
                        .when(can_seek, |d| d.cursor_pointer())
                        .on_hover(cx.listener(|this, hovered, _, cx| {
                            if this.seek_hovered != *hovered {
                                this.seek_hovered = *hovered;
                                cx.notify();
                            }
                        }))
                        .on_mouse_down(MouseButton::Left, move |ev: &MouseDownEvent, _, cx| {
                            if !can_seek {
                                return;
                            }
                            cx.stop_propagation();
                            let (ox, w) = seek_bounds_click.get();
                            if w > 1.0 {
                                let x: f32 = ev.position.x.into();
                                let pct = ((x - ox) / w).clamp(0.0, 1.0) * 100.0;
                                st_seek
                                    .borrow()
                                    .media_engine
                                    .send_command(MediaCommand::SeekPercent(pct));
                            }
                        })
                        .child(
                            canvas(
                                move |bounds: Bounds<Pixels>, _, _| {
                                    let ox: f32 = bounds.origin.x.into();
                                    let w: f32 = bounds.size.width.into();
                                    seek_bounds_paint.set((ox, w));
                                    bounds
                                },
                                move |bounds, _, window, _| {
                                    let w = bounds.size.width.as_f32();
                                    let cy = bounds.origin.y.as_f32()
                                        + bounds.size.height.as_f32() * 0.5;
                                    let track_h = if seek_hovered && can_seek {
                                        4.5 * scale
                                    } else {
                                        3.2 * scale
                                    };
                                    let ty = cy - track_h * 0.5;
                                    let radius = track_h * 0.5;
                                    let track = Bounds::new(
                                        point(bounds.origin.x, px(ty)),
                                        size(px(w), px(track_h)),
                                    );
                                    window.paint_quad(
                                        fill(track, colors.bar_back).corner_radii(px(radius)),
                                    );
                                    if progress_frac > 0.0 {
                                        let fw = (w * progress_frac).max(track_h).min(w);
                                        let bar = Bounds::new(
                                            point(bounds.origin.x, px(ty)),
                                            size(px(fw), px(track_h)),
                                        );
                                        window.paint_quad(
                                            fill(bar, active_accent).corner_radii(px(radius)),
                                        );
                                    }
                                    if seek_hovered && can_seek {
                                        let knob = 8.5 * scale;
                                        let kx = bounds.origin.x.as_f32()
                                            + (w * progress_frac).clamp(knob * 0.5, w - knob * 0.5)
                                            - knob * 0.5;
                                        let ky = cy - knob * 0.5;
                                        let rect = Bounds::new(
                                            point(px(kx), px(ky)),
                                            size(px(knob), px(knob)),
                                        );
                                        window.paint_quad(
                                            fill(rect, colors.primary)
                                                .corner_radii(px(knob * 0.5)),
                                        );
                                    }
                                },
                            )
                            .w_full()
                            .h_full(),
                        ),
                )
                .child(
                    div()
                        .id("np-total-time")
                        .flex_shrink_0()
                        .text_size(px(10.4 * t_scale))
                        .text_color(colors.muted)
                        .when(tabular, |d| d.font_features(tabular_features()))
                        .cursor_pointer()
                        .tooltip(TextTooltip::factory("Click: toggle remaining time", colors))
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(|this, _, _, cx| {
                                cx.stop_propagation();
                                this.show_remaining = !this.show_remaining;
                                cx.notify();
                            }),
                        )
                        .child(total_str),
                ),
        )
        .child(
            // Bottom section: Transport buttons + Audio Device pill
            div()
                .w_full()
                .min_w_0()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(6.0 * scale))
                .child(
                    div()
                        .flex_shrink_0()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(3.0 * scale))
                        .when(show_shuf_rep, |d| {
                            d.child(
                                transport_icon(
                                    "np-btn-shuffle",
                                    "\u{E8B1}",
                                    media.shuffle,
                                    shuffle_supported,
                                    shuffle_tip,
                                )
                                .when(shuffle_supported, |btn| {
                                    btn.on_mouse_down(MouseButton::Left, move |_, _, cx| {
                                        cx.stop_propagation();
                                        st_shuf
                                            .borrow()
                                            .media_engine
                                            .send_command(MediaCommand::ToggleShuffle);
                                    })
                                }),
                            )
                        })
                        .child(
                            transport_icon(
                                "np-btn-prev",
                                "\u{E892}",
                                false,
                                true,
                                "Previous track".to_string(),
                            )
                            .on_mouse_down(MouseButton::Left, move |_, _, cx| {
                                cx.stop_propagation();
                                st_prev
                                    .borrow()
                                    .media_engine
                                    .send_command(MediaCommand::Prev);
                            }),
                        )
                        .child(
                            div()
                                .id("np-btn-playpause")
                                .w(px(26.0 * scale))
                                .h(px(26.0 * scale))
                                .rounded(px(99.0))
                                .bg(with_alpha(active_accent, 0.22))
                                .border_1()
                                .border_color(with_alpha(active_accent, 0.65))
                                .flex()
                                .items_center()
                                .justify_center()
                                .font_family(FONT_ICON)
                                .text_size(px(11.0 * scale))
                                .text_color(active_accent)
                                .cursor_pointer()
                                .hover(move |s| s.bg(with_alpha(active_accent, 0.35)))
                                .tooltip(TextTooltip::factory(
                                    if is_idle {
                                        "Open music app"
                                    } else if media.state == PlaybackState::Playing {
                                        "Pause"
                                    } else {
                                        "Play"
                                    },
                                    colors,
                                ))
                                .on_mouse_down(MouseButton::Left, move |_, _, cx| {
                                    cx.stop_propagation();
                                    Self::play_pause_or_launch(&st_pp);
                                })
                                .child(pp_glyph),
                        )
                        .child(
                            transport_icon(
                                "np-btn-next",
                                "\u{E893}",
                                false,
                                true,
                                "Next track".to_string(),
                            )
                            .on_mouse_down(MouseButton::Left, move |_, _, cx| {
                                cx.stop_propagation();
                                st_next
                                    .borrow()
                                    .media_engine
                                    .send_command(MediaCommand::Next);
                            }),
                        )
                        .when(show_shuf_rep, |d| {
                            let is_repeat_one = repeat_supported && media.repeat == RepeatMode::Track;
                            d.child(
                                transport_icon(
                                    "np-btn-repeat",
                                    rep_glyph,
                                    media.repeat != RepeatMode::Off,
                                    repeat_supported,
                                    repeat_tip,
                                )
                                .when(is_repeat_one, |btn| {
                                    btn.child(
                                        div()
                                            .absolute()
                                            .top(px(-1.0 * scale))
                                            .right(px(-1.0 * scale))
                                            .w(px(9.0 * scale))
                                            .h(px(9.0 * scale))
                                            .rounded(px(99.0))
                                            .bg(active_accent)
                                            .flex()
                                            .items_center()
                                            .justify_center()
                                            .font_family(FONT_TEXT)
                                            .text_size(px(6.6 * scale))
                                            .font_weight(FontWeight::BOLD)
                                            .text_color(colors.card_fill)
                                            .child("1"),
                                    )
                                })
                                .when(repeat_supported, |btn| {
                                    btn.on_mouse_down(MouseButton::Left, move |_, _, cx| {
                                        cx.stop_propagation();
                                        st_rep
                                            .borrow()
                                            .media_engine
                                            .send_command(MediaCommand::CycleRepeat);
                                    })
                                }),
                            )
                        }),
                )
                .child(
                    div()
                        .id("np-audio-device")
                        .flex_1()
                        .min_w_0()
                        .max_w(px(136.0 * scale))
                        .h(px(22.0 * scale))
                        .px(px(7.0 * scale))
                        .rounded(px(99.0))
                        .bg(colors.pill)
                        .border_1()
                        .border_color(colors.divider)
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(4.0 * scale))
                        .cursor_pointer()
                        .hover(move |s| {
                            s.bg(colors.tile_hover_surface())
                                .border_color(active_accent)
                        })
                        .tooltip(TextTooltip::factory(
                            format!(
                                "Output: {dev_name}\nClick: switch output device\nMiddle-click: mute / unmute"
                            ),
                            colors,
                        ))
                        .on_mouse_down(MouseButton::Left, move |_, _, cx| {
                            cx.stop_propagation();
                            st_dev_l.borrow().spawn_cycle_audio_device();
                        })
                        .on_mouse_down(MouseButton::Middle, move |_, _, cx| {
                            cx.stop_propagation();
                            st_dev_m.borrow().spawn_toggle_mute();
                        })
                        .child(
                            div()
                                .flex_shrink_0()
                                .font_family(FONT_ICON)
                                .text_size(px(10.2 * scale))
                                .text_color(colors.muted)
                                .child("\u{E7F5}"),
                        )
                        .child(
                            div()
                                .min_w_0()
                                .overflow_hidden()
                                .whitespace_nowrap()
                                .text_ellipsis()
                                .text_size(px(10.2 * t_scale))
                                .text_color(colors.secondary)
                                .child(dev_name),
                        ),
                ),
        )
    }
}

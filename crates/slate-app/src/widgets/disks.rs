//! Disks widget card (configured drives `C:\`, `D:\`, `E:\`, Read/Write throughput, `S/D` written).

use std::cell::RefCell;
use std::rc::Rc;
use std::time::{Duration, Instant};

use gpui::{AsyncApp, Context, FontWeight, MouseButton, Render, Window, div, prelude::*, px};
use slate_core::{CardId, DiskDisplayMode, DiskIoScale, StatCardStyle, UsageResetKind, UsageScope};
use slate_win32::launch_app_or_uri;

use crate::menu::MenuItem;
use crate::state::{
    AppState, WorkerCommand, dismiss_menu, mutate_config, open_suite_menu, open_usage_menu,
};
use crate::theme::{
    FONT_ICON, SmoothBarState, TextTooltip, ThemeColors, card_container, disk_io_bar_pct,
    format_disk_size, format_rate_bps, format_usage_bytes, pill_badge, progress_bar,
    tabular_features,
};

pub struct DisksCardView {
    state: Rc<RefCell<AppState>>,
    bars: SmoothBarState,
    anim_running: bool,
}

impl DisksCardView {
    pub fn new(state: Rc<RefCell<AppState>>) -> Self {
        Self {
            state,
            bars: SmoothBarState::default(),
            anim_running: false,
        }
    }

    pub fn on_telemetry_tick(&mut self, cx: &mut Context<Self>) {
        let (animate, log_scale, max_bps, read_rate, write_rate, drive_targets) = {
            let st = self.state.borrow();
            if !st.is_card_visible(CardId::Disks) {
                return;
            }
            let animate = st.cfg.ui_animations && !st.visualizer_hidden;
            let log_scale = st.cfg.disk_io_scale == DiskIoScale::Log;
            let max_bps = st.cfg.disk_activity_max_bps;
            let targets: Vec<(String, f32)> = st
                .cfg
                .disk_drives
                .iter()
                .map(|letter| {
                    let needle = format!("{}:", letter.to_ascii_uppercase());
                    let pct = st
                        .disks
                        .drives
                        .iter()
                        .find(|d| d.letter.eq_ignore_ascii_case(&needle))
                        .filter(|d| d.total_bytes > 0)
                        .map(|d| {
                            let used = d.total_bytes.saturating_sub(d.free_bytes);
                            (used as f64 / d.total_bytes as f64 * 100.0) as f32
                        })
                        .unwrap_or(0.0);
                    (format!("drive-{needle}"), pct)
                })
                .collect();
            (
                animate,
                log_scale,
                max_bps,
                st.disks.total_read_rate_bps,
                st.disks.total_write_rate_bps,
                targets,
            )
        };
        let now = Instant::now();
        let mut started = false;
        started |= self
            .bars
            .set_target("read", disk_io_bar_pct(read_rate, log_scale, max_bps), animate, now);
        started |= self
            .bars
            .set_target("write", disk_io_bar_pct(write_rate, log_scale, max_bps), animate, now);
        for (key, pct) in drive_targets {
            started |= self.bars.set_target(&key, pct, animate, now);
        }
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
        let (display_mode, binary_units, io_scale, csv_path) = {
            let st = self.state.borrow();
            (
                st.cfg.disk_display_mode,
                st.cfg.disk_binary_units,
                st.cfg.disk_io_scale,
                st.disk_csv_path(),
            )
        };

        let st_d = Rc::clone(&self.state);
        let st_u = Rc::clone(&self.state);
        let st_s = Rc::clone(&self.state);
        let tx_rs = self.state.borrow().worker_tx.clone();
        let tx_rd = self.state.borrow().worker_tx.clone();
        let st_open = Rc::clone(&self.state);

        let extras = vec![
            MenuItem::action(
                match display_mode {
                    DiskDisplayMode::PercentAndFree => "Disk display: % + free",
                    DiskDisplayMode::FreeOnly => "Disk display: Free only",
                },
                false,
                move |cx| {
                    mutate_config(&st_d, cx, |c| {
                        c.disk_display_mode = match c.disk_display_mode {
                            DiskDisplayMode::PercentAndFree => DiskDisplayMode::FreeOnly,
                            DiskDisplayMode::FreeOnly => DiskDisplayMode::PercentAndFree,
                        };
                    });
                },
            ),
            MenuItem::action(
                if binary_units {
                    "Disk units: Binary (GiB)"
                } else {
                    "Disk units: Decimal (GB)"
                },
                false,
                move |cx| mutate_config(&st_u, cx, |c| c.disk_binary_units = !c.disk_binary_units),
            ),
            MenuItem::action(
                match io_scale {
                    DiskIoScale::Log => "Disk I/O scale: Log",
                    DiskIoScale::Linear => "Disk I/O scale: Linear",
                },
                false,
                move |cx| {
                    mutate_config(&st_s, cx, |c| {
                        c.disk_io_scale = match c.disk_io_scale {
                            DiskIoScale::Log => DiskIoScale::Linear,
                            DiskIoScale::Linear => DiskIoScale::Log,
                        };
                    });
                },
            ),
            MenuItem::action("Reset session disk I/O", false, move |_| {
                let _ = tx_rs.try_send(WorkerCommand::ResetUsage(
                    UsageScope::Disk,
                    UsageResetKind::Session,
                ));
            }),
            MenuItem::action("Reset today's disk I/O", false, move |_| {
                let _ = tx_rd.try_send(WorkerCommand::ResetUsage(
                    UsageScope::Disk,
                    UsageResetKind::Daily,
                ));
            }),
            MenuItem::action("Open disk usage log", false, move |_| {
                st_open.borrow().open_csv_log(csv_path.clone());
            }),
        ];

        open_suite_menu(&self.state, extras, cx);
    }
}

impl Render for DisksCardView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let (
            colors,
            scale,
            text_scale,
            tabular,
            warn_enabled,
            disk_warn_pct,
            disk_crit_pct,
            modern,
            configured_drives,
            display_mode,
            binary,
            io_scale,
            max_bps,
            disks,
            usage,
        ) = {
            let st = self.state.borrow();
            (
                st.colors(),
                st.ui_scale(),
                st.text_scale(),
                st.cfg.tabular_numbers,
                st.cfg.warning_colors_enabled,
                f64::from(st.cfg.disk_warn_pct),
                f64::from(st.cfg.disk_crit_pct),
                st.cfg.stat_card_style == StatCardStyle::Modern,
                st.cfg.disk_drives.clone(),
                st.cfg.disk_display_mode,
                st.cfg.disk_binary_units,
                st.cfg.disk_io_scale,
                st.cfg.disk_activity_max_bps,
                st.disks.clone(),
                st.usage.clone(),
            )
        };
        let t_scale = scale * text_scale;
        let lh_scale = scale * text_scale.clamp(0.90, 1.15);

        let log_scale = io_scale == DiskIoScale::Log;
        let read_pct = disk_io_bar_pct(disks.total_read_rate_bps, log_scale, max_bps);
        let write_pct = disk_io_bar_pct(disks.total_write_rate_bps, log_scale, max_bps);
        let read_str = format_rate_bps(disks.total_read_rate_bps, binary);
        let write_str = format_rate_bps(disks.total_write_rate_bps, binary);
        let sess_w = format_usage_bytes(usage.session_disk_write, binary);
        let day_w = format_usage_bytes(usage.day_disk_write, binary);

        let written_tip = format!(
            "Session: {} write / {} read\nToday: {} write / {} read\n7 days: {} write / {} read\n30 days: {} write / {} read\nClick for options",
            sess_w,
            format_usage_bytes(usage.session_disk_read, binary),
            day_w,
            format_usage_bytes(usage.day_disk_read, binary),
            format_usage_bytes(usage.disk_7d_write, binary),
            format_usage_bytes(usage.disk_7d_read, binary),
            format_usage_bytes(usage.disk_30d_write, binary),
            format_usage_bytes(usage.disk_30d_read, binary),
        );

        let mut drive_list = div()
            .w_full()
            .min_w_0()
            .flex()
            .flex_col()
            .gap(px(if modern { 3.5 } else { 5.0 } * scale));

        for (idx, drive_letter) in configured_drives.iter().enumerate() {
            let needle = format!("{}:", drive_letter.to_ascii_uppercase());
            let found = disks
                .drives
                .iter()
                .find(|d| d.letter.eq_ignore_ascii_case(&needle));
            let label = format!("{drive_letter}:\\");
            let root_target = label.clone();

            let (primary, sub, primary_color, bar_color, bar_pct, tip, clickable) = match found {
                Some(d) if d.total_bytes > 0 => {
                    let used = d.total_bytes.saturating_sub(d.free_bytes);
                    let used_pct = (used as f64 / d.total_bytes as f64) * 100.0;
                    let free_str = format_disk_size(d.free_bytes, binary);
                    let used_str = format_disk_size(used, binary);
                    let total_str = format_disk_size(d.total_bytes, binary);
                    let (p_color, b_color) = match ThemeColors::threshold_level(
                        used_pct,
                        warn_enabled,
                        disk_warn_pct,
                        disk_crit_pct,
                    ) {
                        Some(true) => (colors.alert_crit_text(), colors.alert_crit_bar()),
                        Some(false) => (colors.alert_warn_text(), colors.alert_warn_bar()),
                        None => (colors.text, colors.accent),
                    };
                    let (p, s) = match display_mode {
                        DiskDisplayMode::FreeOnly => (format!("{free_str} free"), String::new()),
                        DiskDisplayMode::PercentAndFree if modern => {
                            (format!("{used_pct:.0}%"), format!("{free_str} free"))
                        }
                        DiskDisplayMode::PercentAndFree => {
                            (format!("{used_pct:.0}% ({free_str} free)"), String::new())
                        }
                    };
                    (
                        p,
                        s,
                        p_color,
                        b_color,
                        used_pct as f32,
                        format!(
                            "{label} | {used_pct:.0}% used ({used_str} / {total_str})\nClick to open {label}"
                        ),
                        true,
                    )
                }
                _ => (
                    "Not present".to_string(),
                    String::new(),
                    colors.muted,
                    colors.muted,
                    0.0f32,
                    "Drive not present".to_string(),
                    false,
                ),
            };

            let row = div()
                .id(("disk-row", idx))
                .w_full()
                .min_w_0()
                .flex()
                .flex_col()
                .gap(px(1.5 * scale))
                .tooltip(TextTooltip::factory(tip, colors))
                .when(clickable, |d| {
                    d.cursor_pointer().on_mouse_down(MouseButton::Left, move |_, _, cx| {
                        cx.stop_propagation();
                        let _ = launch_app_or_uri(&root_target, None, None);
                    })
                })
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
                                .text_color(if clickable {
                                    colors.secondary
                                } else {
                                    colors.muted
                                })
                                .font_weight(FontWeight::MEDIUM)
                                .child(label),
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
                                        .text_size(px(if modern { 11.5 } else { 10.5 } * t_scale))
                                        .text_color(primary_color)
                                        .font_weight(FontWeight::BOLD)
                                        .whitespace_nowrap()
                                        .when(tabular, |d| d.font_features(tabular_features()))
                                        .child(primary),
                                )
                                .when(!sub.is_empty(), |d| {
                                    d.child(
                                        div()
                                            .min_w_0()
                                            .overflow_hidden()
                                            .whitespace_nowrap()
                                            .text_ellipsis()
                                            .text_size(px(10.7 * t_scale))
                                            .text_color(colors.muted)
                                            .when(tabular, |d2| d2.font_features(tabular_features()))
                                            .child(sub),
                                    )
                                }),
                        ),
                )
                .child(progress_bar(
                    self.bars.value_pct(&format!("drive-{needle}"), bar_pct),
                    3.5,
                    colors,
                    bar_color,
                    scale,
                ));

            drive_list = drive_list.child(row);
        }

        let st_dismiss = Rc::clone(&self.state);
        let st_pill = Rc::clone(&self.state);
        let st_written = Rc::clone(&self.state);
        let st_rw_toggle = Rc::clone(&self.state);

        let scale_pill_label = if log_scale { "Log" } else { "Lin" };
        let scale_tip = format!(
            "Disk I/O bar scale: {}\nClick to switch Log / Linear",
            if log_scale { "Log" } else { "Linear" }
        );

        card_container(colors, scale)
            .px(px(16.0 * scale))
            .pt(px(9.0 * scale))
            .pb(px(8.0 * scale))
            .justify_between()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |_, _, _, cx| dismiss_menu(&st_dismiss, cx)),
            )
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(|this, _, _, cx| this.open_menu(cx)),
            )
            .child(
                div()
                    .w_full()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .gap(px(3.5 * scale))
                    .child(
                        // Header row: DISKS + Recycle Bin icon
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
                                    .id("disks-title")
                                    .text_size(px(11.4 * t_scale))
                                    .font_weight(FontWeight::BOLD)
                                    .text_color(colors.primary)
                                    .cursor_pointer()
                                    .tooltip(TextTooltip::factory("Open This PC", colors))
                                    .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                        cx.stop_propagation();
                                        let _ = launch_app_or_uri(
                                            "shell:MyComputerFolder",
                                            None,
                                            None,
                                        );
                                    })
                                    .child("DISKS"),
                            )
                            .child(
                                div()
                                    .id("disks-recycle")
                                    .w(px(16.0 * scale))
                                    .h(px(16.0 * scale))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .font_family(FONT_ICON)
                                    .text_size(px(11.2 * scale))
                                    .text_color(colors.muted)
                                    .cursor_pointer()
                                    .hover(move |s| s.text_color(colors.accent))
                                    .tooltip(TextTooltip::factory("Open Recycle Bin", colors))
                                    .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                        cx.stop_propagation();
                                        let _ = launch_app_or_uri(
                                            "shell:RecycleBinFolder",
                                            None,
                                            None,
                                        );
                                    })
                                    .child("\u{E74D}"),
                            ),
                    )
                    .child(drive_list)
                    .child(div().w_full().my(px(1.0 * scale)).h(px(1.0)).bg(colors.divider))
                    .when(modern, |d| {
                        d.child(
                            div()
                                .w_full()
                                .flex()
                                .flex_row()
                                .items_center()
                                .justify_between()
                                .mt(px(-1.0 * scale))
                                .child(
                                    div()
                                        .text_size(px(10.7 * t_scale))
                                        .line_height(px(12.5 * lh_scale))
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(colors.muted)
                                        .child("Throughput"),
                                )
                                .child(
                                    pill_badge(scale_pill_label, colors, scale, 30.0, 15.0, 9.6)
                                        .id("disks-io-pill")
                                        .tooltip(TextTooltip::factory(scale_tip.clone(), colors))
                                        .on_mouse_down(MouseButton::Left, move |_, _, cx| {
                                            cx.stop_propagation();
                                            mutate_config(&st_pill, cx, |c| {
                                                c.disk_io_scale = match c.disk_io_scale {
                                                    DiskIoScale::Log => DiskIoScale::Linear,
                                                    DiskIoScale::Linear => DiskIoScale::Log,
                                                };
                                            });
                                        }),
                                ),
                        )
                    })
                    .child(
                        div()
                            .id("disks-read-write")
                            .w_full()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .gap(px(3.5 * scale))
                            .cursor_pointer()
                            .tooltip(TextTooltip::factory(scale_tip, colors))
                            .on_mouse_down(MouseButton::Left, move |_, _, cx| {
                                cx.stop_propagation();
                                mutate_config(&st_rw_toggle, cx, |c| {
                                    c.disk_io_scale = match c.disk_io_scale {
                                        DiskIoScale::Log => DiskIoScale::Linear,
                                        DiskIoScale::Linear => DiskIoScale::Log,
                                    };
                                });
                            })
                            .child(
                                div()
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
                                            .text_size(px(10.6 * t_scale))
                                            .line_height(px(13.0 * lh_scale))
                                            .child(
                                                div()
                                                    .flex()
                                                    .flex_row()
                                                    .items_center()
                                                    .gap(px(5.0 * scale))
                                                    .child(
                                                        div()
                                                            .text_color(colors.secondary)
                                                            .font_weight(FontWeight::MEDIUM)
                                                            .child("Read"),
                                                    )
                                                    .when(!modern, |d| {
                                                        d.child(pill_badge(
                                                            scale_pill_label,
                                                            colors,
                                                            scale,
                                                            28.0,
                                                            14.0,
                                                            9.2,
                                                        ))
                                                    }),
                                            )
                                            .child(
                                                div()
                                                    .flex_shrink_0()
                                                    .text_size(px(11.5 * t_scale))
                                                    .text_color(colors.text)
                                                    .font_weight(FontWeight::BOLD)
                                                    .when(tabular, |d| {
                                                        d.font_features(tabular_features())
                                                    })
                                                    .child(read_str),
                                            ),
                                    )
                                    .child(progress_bar(
                                        self.bars.value_pct("read", read_pct),
                                        3.5,
                                        colors,
                                        colors.accent,
                                        scale,
                                    )),
                            )
                            .child(
                                div()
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
                                            .text_size(px(10.6 * t_scale))
                                            .line_height(px(13.0 * lh_scale))
                                            .child(
                                                div()
                                                    .text_color(colors.secondary)
                                                    .font_weight(FontWeight::MEDIUM)
                                                    .child("Write"),
                                            )
                                            .child(
                                                div()
                                                    .flex_shrink_0()
                                                    .text_size(px(11.5 * t_scale))
                                                    .text_color(colors.text)
                                                    .font_weight(FontWeight::BOLD)
                                                    .when(tabular, |d| {
                                                        d.font_features(tabular_features())
                                                    })
                                                    .child(write_str),
                                            ),
                                    )
                                    .child(progress_bar(
                                        self.bars.value_pct("write", write_pct),
                                        3.5,
                                        colors,
                                        colors.accent,
                                        scale,
                                    )),
                            ),
                    ),
            )
            .child(
                div()
                    .id("disks-written-sd")
                    .w_full()
                    .min_w_0()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap(px(4.0 * scale))
                    .text_size(px(10.6 * t_scale))
                    .line_height(px(13.5 * lh_scale))
                    .cursor_pointer()
                    .tooltip(TextTooltip::factory(written_tip, colors))
                    .on_mouse_down(MouseButton::Left, move |_, _, cx| {
                        cx.stop_propagation();
                        open_usage_menu(&st_written, UsageScope::Disk, cx);
                    })
                    .child(
                        div()
                            .flex_shrink_0()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(3.5 * scale))
                            .child(
                                div()
                                    .text_color(colors.secondary)
                                    .font_weight(FontWeight::MEDIUM)
                                    .child("Written"),
                            )
                            .child(
                                div()
                                    .text_size(px(10.0 * t_scale))
                                    .text_color(colors.muted)
                                    .child("S/D"),
                            ),
                    )
                    .child(
                        div()
                            .min_w_0()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(3.0 * scale))
                            .overflow_hidden()
                            .child(
                                div()
                                    .flex_shrink_0()
                                    .text_size(px(if modern { 11.0 } else { 10.5 } * t_scale))
                                    .text_color(colors.text)
                                    .font_weight(FontWeight::BOLD)
                                    .whitespace_nowrap()
                                    .when(tabular, |d| d.font_features(tabular_features()))
                                    .child(if modern {
                                        sess_w
                                    } else {
                                        format!("{sess_w} / {day_w}")
                                    }),
                            )
                            .when(modern, |d| {
                                d.child(
                                    div()
                                        .min_w_0()
                                        .overflow_hidden()
                                        .whitespace_nowrap()
                                        .text_ellipsis()
                                        .text_size(px(10.5 * t_scale))
                                        .text_color(colors.muted)
                                        .when(tabular, |d2| d2.font_features(tabular_features()))
                                        .child(format!("/ {day_w}")),
                                )
                            }),
                    ),
            )
    }
}

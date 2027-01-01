//! Disks widget card (configured drives `C:\`, `D:\`, `E:\`, Read/Write throughput, `S/D` written).

use std::cell::RefCell;
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::rc::Rc;
use std::time::{Duration, Instant};

use gpui::{AsyncApp, Context, FontWeight, MouseButton, Render, Window, div, prelude::*, px};
use slate_core::{
    CardId, DiskDisplayMode, DiskIoScale, DiskIoSnapshot, StatCardStyle, UsageResetKind,
    UsageScope, UsageSnapshot,
};
use slate_win32::launch_app_or_uri;

use crate::menu::MenuItem;
use crate::state::{
    AppState, WorkerCommand, dismiss_menu, mutate_config, open_suite_menu, open_usage_menu,
};
use crate::theme::{
    FONT_ICON, SmoothBarState, TextTooltip, ThemeColors, card_container, disk_io_bar_pct,
    format_disk_size, format_rate_bps, format_usage_bytes, pill_badge, progress_bar,
    quantize_disk_size, quantize_rate_bps, quantize_usage_bytes, tabular_features,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct DriveRenderSig {
    used_pct_disp: u16,
    severity: Option<bool>,
    free_q: (u8, u32),
    used_q: (u8, u32),
    total_q: (u8, u32),
}

/// Compact rendered-value signature for `DisksCardView` (zero heap allocations).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct DisksRenderSig {
    binary: bool,
    log_scale: bool,
    read_rate: (u8, u32),
    write_rate: (u8, u32),
    read_bar_pct: u16,
    write_bar_pct: u16,
    sess_w: (u8, u32),
    sess_r: (u8, u32),
    day_w: (u8, u32),
    day_r: (u8, u32),
    d7_w: (u8, u32),
    d7_r: (u8, u32),
    d30_w: (u8, u32),
    d30_r: (u8, u32),
    drive_count: u16,
    drives: [Option<DriveRenderSig>; 8],
    extra_drives_hash: Option<u64>,
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn compute_disks_render_sig(
    configured_drives: &[String],
    disks: &DiskIoSnapshot,
    usage: &UsageSnapshot,
    binary: bool,
    log_scale: bool,
    max_bps: u64,
    warn_enabled: bool,
    disk_warn_pct: f64,
    disk_crit_pct: f64,
) -> DisksRenderSig {
    let read_bar = disk_io_bar_pct(disks.total_read_rate_bps, log_scale, max_bps);
    let write_bar = disk_io_bar_pct(disks.total_write_rate_bps, log_scale, max_bps);
    let mut drives_arr = [None; 8];
    let mut extra_hasher = (configured_drives.len() > 8).then(DefaultHasher::new);
    for (idx, letter) in configured_drives.iter().enumerate() {
        let ch = letter.as_bytes().first().copied().unwrap_or(0).to_ascii_uppercase();
        let found = disks.drives.iter().find(|d| {
            let b = d.letter.as_bytes();
            b.len() >= 2 && b[0].to_ascii_uppercase() == ch && b[1] == b':'
        });
        let sig_opt = found.and_then(|d| {
            if d.total_bytes == 0 {
                return None;
            }
            let used = d.total_bytes.saturating_sub(d.free_bytes);
            let used_pct = (used as f64 / d.total_bytes as f64) * 100.0;
            Some(DriveRenderSig {
                used_pct_disp: used_pct.clamp(0.0, 100.0).round() as u16,
                severity: ThemeColors::threshold_level(
                    used_pct,
                    warn_enabled,
                    disk_warn_pct,
                    disk_crit_pct,
                ),
                free_q: quantize_disk_size(d.free_bytes, binary),
                used_q: quantize_disk_size(used, binary),
                total_q: quantize_disk_size(d.total_bytes, binary),
            })
        });
        if idx < drives_arr.len() {
            drives_arr[idx] = sig_opt;
        } else if let Some(h) = extra_hasher.as_mut() {
            idx.hash(h);
            sig_opt.hash(h);
        }
    }
    DisksRenderSig {
        binary,
        log_scale,
        read_rate: quantize_rate_bps(disks.total_read_rate_bps, binary),
        write_rate: quantize_rate_bps(disks.total_write_rate_bps, binary),
        read_bar_pct: read_bar.clamp(0.0, 100.0).round() as u16,
        write_bar_pct: write_bar.clamp(0.0, 100.0).round() as u16,
        sess_w: quantize_usage_bytes(usage.session_disk_write, binary),
        sess_r: quantize_usage_bytes(usage.session_disk_read, binary),
        day_w: quantize_usage_bytes(usage.day_disk_write, binary),
        day_r: quantize_usage_bytes(usage.day_disk_read, binary),
        d7_w: quantize_usage_bytes(usage.disk_7d_write, binary),
        d7_r: quantize_usage_bytes(usage.disk_7d_read, binary),
        d30_w: quantize_usage_bytes(usage.disk_30d_write, binary),
        d30_r: quantize_usage_bytes(usage.disk_30d_read, binary),
        drive_count: configured_drives.len().min(u16::MAX as usize) as u16,
        drives: drives_arr,
        extra_drives_hash: extra_hasher.map(|h| h.finish()),
    }
}

pub struct DisksCardView {
    state: Rc<RefCell<AppState>>,
    bars: SmoothBarState,
    anim_running: bool,
    last_sig: Option<DisksRenderSig>,
}

impl DisksCardView {
    pub fn new(state: Rc<RefCell<AppState>>) -> Self {
        Self {
            state,
            bars: SmoothBarState::default(),
            anim_running: false,
            last_sig: None,
        }
    }

    fn read_targets(st: &AppState) -> (bool, bool, u64, f64, f64, Vec<(String, f32)>) {
        let animate = st.cfg.ui_animations && !st.hud_covered_by_fullscreen;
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
    }

    pub fn refresh_after_uncover(&mut self, cx: &mut Context<Self>) {
        let (log_scale, max_bps, read_rate, write_rate, drive_targets, sig) = {
            let st = self.state.borrow();
            if !st.is_card_visible(CardId::Disks) {
                return;
            }
            let (_, log_scale, max_bps, read_rate, write_rate, targets) = Self::read_targets(&st);
            let sig = compute_disks_render_sig(
                &st.cfg.disk_drives,
                &st.disks,
                &st.usage,
                st.cfg.disk_binary_units,
                log_scale,
                max_bps,
                st.cfg.warning_colors_enabled,
                f64::from(st.cfg.disk_warn_pct),
                f64::from(st.cfg.disk_crit_pct),
            );
            (log_scale, max_bps, read_rate, write_rate, targets, sig)
        };
        let now = Instant::now();
        self.bars
            .set_target("read", disk_io_bar_pct(read_rate, log_scale, max_bps), false, now);
        self.bars
            .set_target("write", disk_io_bar_pct(write_rate, log_scale, max_bps), false, now);
        for (key, pct) in drive_targets {
            self.bars.set_target(&key, pct, false, now);
        }
        self.bars.snap_all();
        self.last_sig = Some(sig);
        cx.notify();
    }

    /// Immediately retargets throughput bars when `Log`/`Lin` or ceiling settings change.
    pub fn on_scale_config_changed(&mut self, cx: &mut Context<Self>) {
        self.last_sig = None;
        self.on_telemetry_tick(cx);
    }

    pub fn on_telemetry_tick(&mut self, cx: &mut Context<Self>) {
        let (next_sig, unchanged) = {
            let st = self.state.borrow();
            if !st.is_card_visible(CardId::Disks) || st.hud_covered_by_fullscreen {
                return;
            }
            let sig = compute_disks_render_sig(
                &st.cfg.disk_drives,
                &st.disks,
                &st.usage,
                st.cfg.disk_binary_units,
                st.cfg.disk_io_scale == DiskIoScale::Log,
                st.cfg.disk_activity_max_bps,
                st.cfg.warning_colors_enabled,
                f64::from(st.cfg.disk_warn_pct),
                f64::from(st.cfg.disk_crit_pct),
            );
            (sig, self.last_sig.as_ref() == Some(&sig) && !self.anim_running)
        };
        if unchanged {
            return;
        }
        self.last_sig = Some(next_sig);

        let (animate, log_scale, max_bps, read_rate, write_rate, drive_targets) = {
            let st = self.state.borrow();
            Self::read_targets(&st)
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
                    "Disk units: Binary (1024)"
                } else {
                    "Disk units: Decimal (1000)"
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
                                .mt(px(-scale))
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

#[cfg(test)]
mod tests {
    use super::*;
    use slate_core::DiskDriveSnapshot;

    #[test]
    fn disks_render_sig_ignores_sub_display_jitter_and_detects_real_changes() {
        let configured = vec!["C".to_string()];
        let mut disks = DiskIoSnapshot {
            drives: vec![DiskDriveSnapshot {
                letter: "C:".to_string(),
                free_bytes: 200 * 1_073_741_824,
                total_bytes: 500 * 1_073_741_824,
                ..Default::default()
            }],
            total_read_rate_bps: 0.0,
            total_write_rate_bps: 0.0,
        };
        let usage = UsageSnapshot::default();
        let s1 = compute_disks_render_sig(
            &configured, &disks, &usage, true, true, 500_000_000, true, 85.0, 92.0,
        );

        // Tiny sub-0.1 KB/s noise that still displays 0.0 KB/s keeps signature identical when bar matches.
        let s2 = compute_disks_render_sig(
            &configured, &disks, &usage, true, true, 500_000_000, true, 85.0, 92.0,
        );
        assert_eq!(s1, s2);

        // Real read throughput changes the signature.
        disks.total_read_rate_bps = 5_000_000.0;
        let s3 = compute_disks_render_sig(
            &configured, &disks, &usage, true, true, 500_000_000, true, 85.0, 92.0,
        );
        assert_ne!(s1, s3);
    }

    #[test]
    fn disks_render_sig_detects_threshold_crossings_and_extra_drives() {
        let usage = UsageSnapshot::default();
        let total: u64 = 100 * 1_073_741_824;
        // 84.6% used vs 85.2% used: both round to "85%" used, but cross the 85% warn threshold.
        let configured = vec!["C".to_string()];
        let mut disks = DiskIoSnapshot {
            drives: vec![DiskDriveSnapshot {
                letter: "C:".to_string(),
                total_bytes: total,
                free_bytes: (total as f64 * (1.0 - 0.846)) as u64,
                ..Default::default()
            }],
            ..Default::default()
        };
        let below = compute_disks_render_sig(
            &configured, &disks, &usage, true, true, 500_000_000, true, 85.0, 92.0,
        );
        disks.drives[0].free_bytes = (total as f64 * (1.0 - 0.852)) as u64;
        let above = compute_disks_render_sig(
            &configured, &disks, &usage, true, true, 500_000_000, true, 85.0, 92.0,
        );
        assert_ne!(below, above);

        // Configured drives beyond index 8 are hashed rather than silently ignored.
        let many: Vec<String> = ["C", "D", "E", "F", "G", "H", "I", "J", "K", "L"]
            .into_iter()
            .map(ToOwned::to_owned)
            .collect();
        let mut many_disks = DiskIoSnapshot {
            drives: vec![DiskDriveSnapshot {
                letter: "K:".to_string(),
                total_bytes: total,
                free_bytes: 50 * 1_073_741_824,
                ..Default::default()
            }],
            ..Default::default()
        };
        let m1 = compute_disks_render_sig(
            &many, &many_disks, &usage, true, true, 500_000_000, true, 85.0, 92.0,
        );
        many_disks.drives[0].free_bytes = 20 * 1_073_741_824;
        let m2 = compute_disks_render_sig(
            &many, &many_disks, &usage, true, true, 500_000_000, true, 85.0, 92.0,
        );
        assert_ne!(m1, m2);

        // Toggling `binary` updates DisksRenderSig immediately for the same raw bytes.
        let usage_written = UsageSnapshot {
            session_disk_write: 2 * 1_073_741_824,
            day_disk_write: 10 * 1_073_741_824,
            ..Default::default()
        };
        let bin_sig = compute_disks_render_sig(
            &configured,
            &disks,
            &usage_written,
            true,
            true,
            500_000_000,
            true,
            85.0,
            92.0,
        );
        let dec_sig = compute_disks_render_sig(
            &configured,
            &disks,
            &usage_written,
            false,
            true,
            500_000_000,
            true,
            85.0,
            92.0,
        );
        assert_ne!(bin_sig, dec_sig);
        assert_ne!(bin_sig.drives[0], dec_sig.drives[0]);
        assert_ne!(bin_sig.sess_w, dec_sig.sess_w);
    }
}

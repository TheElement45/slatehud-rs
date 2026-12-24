use std::rc::Rc;

use gpui::{
    Context, FontWeight, MouseButton, MouseDownEvent, Point, Pixels, Render, Window, div,
    prelude::*, px, rgb, rgba,
};
use slate_core::{DisplaySnapshot, MonitorKind};
use slate_win32::DesktopDebugStats;

pub type AppActionCallback = Rc<dyn Fn()>;

/// Card A — interactive click counter, hover highlight, and right-click test menu.
pub struct CardAView {
    click_count: u64,
    last_action: String,
    menu_pos: Option<Point<Pixels>>,
    debug_desktop: bool,
    on_repin: AppActionCallback,
    on_quit: AppActionCallback,
}

impl CardAView {
    pub fn new(
        debug_desktop: bool,
        on_repin: AppActionCallback,
        on_quit: AppActionCallback,
    ) -> Self {
        Self {
            click_count: 0,
            last_action: "Ready — click card or right-click for menu".to_string(),
            menu_pos: None,
            debug_desktop,
            on_repin,
            on_quit,
        }
    }

    pub fn notify_reloaded(&mut self, cx: &mut Context<Self>) {
        self.last_action = "Layout reloaded & cards re-pinned".to_string();
        self.menu_pos = None;
        cx.notify();
    }

    fn increment(&mut self, source: &str, cx: &mut Context<Self>) {
        self.click_count += 1;
        self.last_action = format!("{source} #{}", self.click_count);
        self.menu_pos = None;
        if self.debug_desktop {
            let stats = DesktopDebugStats::current();
            eprintln!(
                "[card-a] {} count={} repins={} win_d_recoveries={}",
                source, self.click_count, stats.repin_count, stats.win_d_recovery_count
            );
        }
        cx.notify();
    }

    fn reset(&mut self, cx: &mut Context<Self>) {
        self.click_count = 0;
        self.last_action = "Counter reset".to_string();
        self.menu_pos = None;
        if self.debug_desktop {
            eprintln!("[card-a] counter reset");
        }
        cx.notify();
    }

    fn menu_item(
        &self,
        label: &'static str,
        danger: bool,
        on_click: impl Fn(&mut Self, &MouseDownEvent, &mut Window, &mut Context<Self>) + 'static,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let text_color = if danger {
            rgb(0xFF7B72)
        } else {
            rgb(0xE6EDF3)
        };
        div()
            .w_full()
            .px_3()
            .py(px(6.))
            .rounded(px(6.))
            .text_xs()
            .text_color(text_color)
            .hover(|s| s.bg(rgba(0x3B82F644)))
            .on_mouse_down(MouseButton::Left, cx.listener(move |this, ev, window, cx| {
                cx.stop_propagation();
                on_click(this, ev, window, cx);
            }))
            .child(label)
    }
}

impl Render for CardAView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let stats = DesktopDebugStats::current();
        let menu_pos = self.menu_pos;

        let mut root = div()
            .relative()
            .size_full()
            .rounded(px(16.))
            .bg(rgba(0x111622CC))
            .border_1()
            .border_color(rgba(0xFFFFFF28))
            .p_4()
            .flex()
            .flex_col()
            .justify_between()
            .text_color(rgb(0xE6EDF3))
            .overflow_hidden()
            .hover(|s| s.bg(rgba(0x182032D9)).border_color(rgba(0x60A5FA77)))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _ev, _window, cx| {
                    if this.menu_pos.is_some() {
                        this.menu_pos = None;
                        this.last_action = "Context menu dismissed".to_string();
                        cx.notify();
                    } else {
                        this.increment("Left click", cx);
                    }
                }),
            )
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(|this, ev: &MouseDownEvent, _window, cx| {
                    // Clamp menu position so it always fits inside the 360x260 card.
                    let x = ev.position.x.min(px(190.)).max(px(12.));
                    let y = ev.position.y.min(px(108.)).max(px(12.));
                    this.menu_pos = Some(Point::new(x, y));
                    this.last_action = "Right-click test menu opened".to_string();
                    if this.debug_desktop {
                        eprintln!(
                            "[card-a] right-click menu at ({:.0}, {:.0})",
                            x.as_f32(),
                            y.as_f32()
                        );
                    }
                    cx.notify();
                }),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .child(
                                div()
                                    .text_sm()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .child("Card A — Desktop Layer Test"),
                            )
                            .child(
                                div()
                                    .px_2()
                                    .py(px(2.))
                                    .rounded(px(999.))
                                    .bg(rgba(0x22C55E2E))
                                    .border_1()
                                    .border_color(rgba(0x22C55E66))
                                    .text_xs()
                                    .text_color(rgb(0x86EFAC))
                                    .child("PINNED"),
                            ),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(rgb(0x94A3B8))
                            .child("Toolwindow • NoActivate • Above shell, below apps"),
                    ),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .p_3()
                    .rounded(px(12.))
                    .bg(rgba(0x0B0F1988))
                    .border_1()
                    .border_color(rgba(0xFFFFFF16))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(rgb(0x94A3B8))
                                    .child("Click counter"),
                            )
                            .child(
                                div()
                                    .text_2xl()
                                    .font_weight(FontWeight::BOLD)
                                    .text_color(rgb(0x60A5FA))
                                    .child(self.click_count.to_string()),
                            ),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(rgb(0xCBD5E1))
                            .child(self.last_action.clone()),
                    ),
            )
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .text_xs()
                    .text_color(rgb(0x64748B))
                    .child(format!(
                        "Repins: {} • Win+D: {}",
                        stats.repin_count, stats.win_d_recovery_count
                    ))
                    .child("Right-click for menu"),
            );

        if let Some(pos) = menu_pos {
            let menu = div()
                .absolute()
                .left(pos.x)
                .top(pos.y)
                .w(px(156.))
                .p(px(4.))
                .rounded(px(10.))
                .bg(rgba(0x0F172AF2))
                .border_1()
                .border_color(rgba(0xFFFFFF33))
                .flex()
                .flex_col()
                .gap(px(2.))
                .child(self.menu_item(
                    "Increment Counter",
                    false,
                    |this, _, _, cx| this.increment("Menu increment", cx),
                    cx,
                ))
                .child(self.menu_item(
                    "Reset Counter",
                    false,
                    |this, _, _, cx| this.reset(cx),
                    cx,
                ))
                .child(self.menu_item(
                    "Re-pin Cards",
                    false,
                    |this, _, _, cx| {
                        (this.on_repin)();
                        this.last_action = "Manual re-pin requested".to_string();
                        this.menu_pos = None;
                        cx.notify();
                    },
                    cx,
                ))
                .child(div().w_full().h(px(1.)).bg(rgba(0xFFFFFF1C)))
                .child(self.menu_item(
                    "Quit SlateHUD",
                    true,
                    |this, _, _, _cx| {
                        this.menu_pos = None;
                        (this.on_quit)();
                    },
                    cx,
                ));

            root = root.child(menu);
        }

        root
    }
}

/// Card B — live `DisplayProbe` monitors, DPI/work area, and fullscreen/capture-overlay status.
pub struct CardBView {
    snapshot: DisplaySnapshot,
}

impl CardBView {
    pub fn new(snapshot: DisplaySnapshot) -> Self {
        Self { snapshot }
    }

    pub fn update_monitors(&mut self, monitors: Vec<slate_core::MonitorInfo>, cx: &mut Context<Self>) {
        self.snapshot.monitors = monitors;
        cx.notify();
    }

    pub fn update_fullscreen(
        &mut self,
        fullscreen: slate_core::FullscreenState,
        cx: &mut Context<Self>,
    ) {
        self.snapshot.fullscreen = fullscreen;
        cx.notify();
    }
}

impl Render for CardBView {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        let fs = &self.snapshot.fullscreen;

        let stable_badge = if fs.stable_fullscreen {
            ("FULLSCREEN", rgba(0xEF444438), rgba(0xEF444488), rgb(0xFCA5A5))
        } else if fs.pending_transition == Some(true) {
            ("DEBOUNCING 2s", rgba(0xF59E0B38), rgba(0xF59E0B88), rgb(0xFCD34D))
        } else {
            ("NORMAL", rgba(0x22C55E2E), rgba(0x22C55E66), rgb(0x86EFAC))
        };

        let mut monitor_rows = div().flex().flex_col().gap_2();
        if self.snapshot.monitors.is_empty() {
            monitor_rows = monitor_rows.child(
                div()
                    .text_xs()
                    .text_color(rgb(0x94A3B8))
                    .child("No active monitors reported."),
            );
        } else {
            for mon in &self.snapshot.monitors {
                let kind_badge_bg = match mon.kind {
                    MonitorKind::Laptop => rgba(0x6366F138),
                    MonitorKind::External => rgba(0x0EA5E938),
                };
                let kind_text = match mon.kind {
                    MonitorKind::Laptop => rgb(0xA5B4FC),
                    MonitorKind::External => rgb(0x7DD3FC),
                };
                let name = if mon.friendly_name.is_empty() {
                    mon.device_name.clone()
                } else {
                    mon.friendly_name.clone()
                };

                monitor_rows = monitor_rows.child(
                    div()
                        .p(px(8.))
                        .rounded(px(10.))
                        .bg(rgba(0x0B0F1988))
                        .border_1()
                        .border_color(rgba(0xFFFFFF16))
                        .flex()
                        .flex_col()
                        .gap(px(3.))
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .justify_between()
                                .child(
                                    div()
                                        .text_xs()
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(rgb(0xF1F5F9))
                                        .child(if mon.is_primary {
                                            format!("{name} (Primary)")
                                        } else {
                                            name
                                        }),
                                )
                                .child(
                                    div()
                                        .px(px(6.))
                                        .py(px(1.))
                                        .rounded(px(999.))
                                        .bg(kind_badge_bg)
                                        .text_xs()
                                        .text_color(kind_text)
                                        .child(mon.kind.as_str()),
                                ),
                        )
                        .child(
                            div()
                                .text_xs()
                                .text_color(rgb(0xCBD5E1))
                                .child(format!(
                                    "DPI: {}x{} ({}%) • {}x{} @ ({},{})",
                                    mon.dpi_x,
                                    mon.dpi_y,
                                    mon.scale_factor_pct,
                                    mon.bounds.width(),
                                    mon.bounds.height(),
                                    mon.bounds.left,
                                    mon.bounds.top
                                )),
                        )
                        .child(
                            div()
                                .text_xs()
                                .text_color(rgb(0x94A3B8))
                                .child(format!(
                                    "Work: {}x{} @ ({},{}) • {}",
                                    mon.work_area.width(),
                                    mon.work_area.height(),
                                    mon.work_area.left,
                                    mon.work_area.top,
                                    mon.device_name
                                )),
                        ),
                );
            }
        }

        let overlay_line = match &fs.ignored_overlay {
            Some(ov) => div()
                .text_xs()
                .text_color(rgb(0xFCD34D))
                .child(format!(
                    "IGNORED overlay: {} ({} / {})",
                    ov.matched_token, ov.process_name, ov.class_name
                )),
            None => div()
                .text_xs()
                .text_color(rgb(0x94A3B8))
                .child("Capture overlay: none"),
        };

        let pending_text = match fs.pending_transition {
            Some(true) => "entering (waiting 2.0s)",
            Some(false) => "exiting (waiting 2.0s)",
            None => "idle",
        };

        let fg_desc = if fs.foreground_process.is_empty() && fs.foreground_class.is_empty() {
            "shell / own / none".to_string()
        } else {
            format!("{} ({})", fs.foreground_process, fs.foreground_class)
        };

        div()
            .size_full()
            .rounded(px(16.))
            .bg(rgba(0x111622CC))
            .border_1()
            .border_color(rgba(0xFFFFFF28))
            .p_4()
            .flex()
            .flex_col()
            .justify_between()
            .gap_3()
            .text_color(rgb(0xE6EDF3))
            .overflow_hidden()
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .child(
                                div()
                                    .text_sm()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .child("Card B — DisplayProbe Status"),
                            )
                            .child(
                                div()
                                    .px_2()
                                    .py(px(2.))
                                    .rounded(px(999.))
                                    .bg(stable_badge.1)
                                    .border_1()
                                    .border_color(stable_badge.2)
                                    .text_xs()
                                    .text_color(stable_badge.3)
                                    .child(stable_badge.0),
                            ),
                    )
                    .child(monitor_rows),
            )
            .child(
                div()
                    .p(px(10.))
                    .rounded(px(10.))
                    .bg(rgba(0x0B0F19AA))
                    .border_1()
                    .border_color(rgba(0xFFFFFF18))
                    .flex()
                    .flex_col()
                    .gap(px(3.))
                    .child(
                        div()
                            .text_xs()
                            .text_color(rgb(0xE2E8F0))
                            .child(format!(
                                "Raw: {} • Stable (2s): {} • Debounce: {}",
                                fs.raw_fullscreen, fs.stable_fullscreen, pending_text
                            )),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(rgb(0x94A3B8))
                            .child(format!(
                                "Reason: {} • FG: {}",
                                fs.reason.map(|r| r.as_str()).unwrap_or("none"),
                                fg_desc
                            )),
                    )
                    .child(overlay_line),
            )
    }
}

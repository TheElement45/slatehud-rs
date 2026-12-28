//! Shared borderless `gpui` popup context menu (`WindowKind::PopUp`).
//!
//! Renders in its own topmost popup HWND so short cards (like `Battery`) never clip
//! menus. Dismisses cleanly on outside click (`WM_ACTIVATE(WA_INACTIVE)`), clicking any
//! SlateHUD card, pressing `Esc`, or selecting an item.
//!
//! Safety against re-entrancy:
//! - Uses `Cell<u64>` / `Cell<bool>` for sequence/flags (no `RefCell` borrow-conflict panics).
//! - Never holds any `RefCell` borrow across `open_window`, `update`, or `remove_window`.
//! - Defers `remove_window()` via `cx.defer(...)` so closing from inside mouse/key handlers
//!   cannot re-enter `window_procedure` synchronously.

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use gpui::{
    AnyWindowHandle, App, AsyncApp, Bounds, Context, FocusHandle, FontWeight, KeyDownEvent,
    MouseButton, Render, Window, WindowBackgroundAppearance, WindowBounds, WindowKind,
    WindowOptions, div, point, prelude::*, px, size,
};
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use slate_core::{LayoutPlacement, MonitorInfo, OpacityPreset, UiScale, find_monitor_by_id};
use slate_win32::{
    PopupDismissGuard, PopupOutsideClickGuard, get_cursor_pos, monitor_scale_at_point,
    position_popup_window,
};

use crate::state::monitor_stable_id;
use crate::theme::{FONT_TEXT, ThemeColors, set_popup_menu_open, with_alpha};

pub type MenuAction = Rc<dyn Fn(&mut App)>;

pub enum MenuItem {
    Action {
        label: String,
        active: bool,
        on_select: MenuAction,
    },
    Separator,
}

impl MenuItem {
    pub fn action(
        label: impl Into<String>,
        active: bool,
        on_select: impl Fn(&mut App) + 'static,
    ) -> Self {
        Self::Action {
            label: label.into(),
            active,
            on_select: Rc::new(on_select),
        }
    }

    pub fn separator() -> Self {
        Self::Separator
    }
}

fn extract_hwnd(window: &Window) -> Option<isize> {
    let handle = HasWindowHandle::window_handle(window).ok()?;
    match handle.as_raw() {
        RawWindowHandle::Win32(win32) => Some(win32.hwnd.get()),
        _ => None,
    }
}

struct ContextMenuView {
    items: Vec<MenuItem>,
    colors: ThemeColors,
    scale: f32,
    focus_handle: FocusHandle,
    on_close: Rc<dyn Fn(&mut App)>,
    on_action_taken: Rc<Cell<bool>>,
}

impl Render for ContextMenuView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if !self.focus_handle.is_focused(window) {
            self.focus_handle.focus(window, cx);
        }
        let colors = self.colors;
        let scale = self.scale;
        let row_h = 24.0 * scale;
        let mut container = div()
            .id("slate-context-menu")
            .track_focus(&self.focus_handle)
            .size_full()
            .p(px(5.0 * scale))
            .rounded(px(colors.inner_radius(8.0, 14.0) * scale))
            .bg(with_alpha(colors.input_fill, 0.96))
            .border_1()
            .border_color(colors.card_stroke)
            .font_family(FONT_TEXT)
            .flex()
            .flex_col()
            .gap(px(1.0 * scale))
            .overflow_hidden()
            .on_key_down(cx.listener(|this, ev: &KeyDownEvent, _window, cx| {
                if ev.keystroke.key.eq_ignore_ascii_case("escape") {
                    let close = Rc::clone(&this.on_close);
                    cx.defer(move |cx| close(cx));
                }
            }));

        for (idx, item) in self.items.iter().enumerate() {
            match item {
                MenuItem::Separator => {
                    container = container.child(
                        div()
                            .w_full()
                            .my(px(3.0 * scale))
                            .h(px(1.0))
                            .bg(colors.divider),
                    );
                }
                MenuItem::Action {
                    label,
                    active,
                    on_select,
                } => {
                    let text_color = if *active {
                        colors.accent
                    } else {
                        colors.text
                    };
                    let cb = Rc::clone(on_select);
                    let close = Rc::clone(&self.on_close);
                    let taken = Rc::clone(&self.on_action_taken);
                    let active_flag = *active;
                    let label_text = label.clone();

                    container = container.child(
                        div()
                            .id(("menu-item", idx))
                            .w_full()
                            .min_w_0()
                            .h(px(row_h))
                            .px(px(8.0 * scale))
                            .rounded(px(colors.inner_radius(5.0, 9.0) * scale))
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .text_size(px(11.5 * scale))
                            .font_weight(if active_flag {
                                FontWeight::SEMIBOLD
                            } else {
                                FontWeight::NORMAL
                            })
                            .text_color(text_color)
                            .cursor_pointer()
                            .hover(move |s| {
                                s.bg(with_alpha(colors.accent, 0.18))
                                    .text_color(colors.primary)
                            })
                            .on_mouse_down(MouseButton::Left, move |_, _, cx| {
                                cx.stop_propagation();
                                if taken.replace(true) {
                                    return;
                                }
                                let cb = Rc::clone(&cb);
                                let close = Rc::clone(&close);
                                cx.defer(move |cx| {
                                    close(cx);
                                    // Run action on a subsequent defer turn so `remove_window()`
                                    // finishes tearing down the popup HWND first.
                                    cx.defer(move |cx| {
                                        cb(cx);
                                    });
                                });
                            })
                            .child(
                                div()
                                    .min_w_0()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap(px(6.0 * scale))
                                    .child(
                                        div()
                                            .flex_shrink_0()
                                            .w(px(6.0 * scale))
                                            .h(px(6.0 * scale))
                                            .rounded(px(99.0))
                                            .bg(if active_flag {
                                                colors.accent
                                            } else {
                                                gpui::Hsla::transparent_black()
                                            }),
                                    )
                                    .child(
                                        div()
                                            .min_w_0()
                                            .overflow_hidden()
                                            .whitespace_nowrap()
                                            .text_ellipsis()
                                            .child(label_text),
                                    ),
                            ),
                    );
                }
            }
        }

        container
    }
}

struct OpenMenuState {
    window: AnyWindowHandle,
    _dismiss_guard: Option<PopupDismissGuard>,
    _outside_guard: Option<PopupOutsideClickGuard>,
}

type VisibilityCallback = Rc<dyn Fn(bool, &mut App)>;

/// Manages a single reusable topmost popup context menu window across all cards.
#[derive(Clone, Default)]
pub struct ContextMenuController {
    active: Rc<RefCell<Option<OpenMenuState>>>,
    seq: Rc<Cell<u64>>,
    dismissing: Rc<Cell<bool>>,
    on_visibility_changed: Rc<RefCell<Option<VisibilityCallback>>>,
}

impl ContextMenuController {
    pub fn set_visibility_callback(&self, cb: impl Fn(bool, &mut App) + 'static) {
        *self.on_visibility_changed.borrow_mut() = Some(Rc::new(cb));
    }

    fn emit_visibility(&self, open: bool, cx: &mut App) {
        set_popup_menu_open(open);
        let cb = self.on_visibility_changed.borrow().clone();
        if let Some(f) = cb {
            f(open, cx);
        }
    }

    /// Schedules dismissal of any open popup window without holding any `RefCell`
    /// borrow across Win32/gpui window operations or re-entering `window_procedure`.
    pub fn dismiss(&self, cx: &mut App) {
        self.seq.set(self.seq.get().wrapping_add(1));
        if self.dismissing.replace(true) {
            return;
        }
        let open_opt = self.active.borrow_mut().take();
        self.dismissing.set(false);

        let Some(mut open) = open_opt else {
            set_popup_menu_open(false);
            return;
        };
        // Drop both guards before removing the HWND so WM_ACTIVATE / WH_MOUSE_LL cannot re-enter.
        drop(open._outside_guard.take());
        drop(open._dismiss_guard.take());
        self.emit_visibility(false, cx);
        let handle = open.window;
        cx.defer(move |cx| {
            let _ = handle.update(cx, |_, window, _| {
                window.remove_window();
            });
        });
    }

    pub fn open(&self, items: Vec<MenuItem>, colors: ThemeColors, ui_scale: f32, cx: &mut App) {
        open_context_menu(self, items, colors, ui_scale, cx);
    }
}

/// Opens the shared context menu cleanly while storing its `PopupDismissGuard` and
/// RAII `WH_MOUSE_LL` `PopupOutsideClickGuard` inside `controller`.
pub fn open_context_menu(
    controller: &ContextMenuController,
    items: Vec<MenuItem>,
    colors: ThemeColors,
    ui_scale: f32,
    cx: &mut App,
) {
    controller.dismiss(cx);
    if items.is_empty() {
        return;
    }
    let my_seq = controller.seq.get();
    controller.emit_visibility(true, cx);

    let (anchor_x, anchor_y) = get_cursor_pos().unwrap_or((120, 120));
    let mon_dpi_scale = monitor_scale_at_point(anchor_x, anchor_y);
    let scale = ui_scale.clamp(0.9, 1.35);

    let max_chars = items
        .iter()
        .filter_map(|it| match it {
            MenuItem::Action { label, .. } => Some(label.chars().count()),
            MenuItem::Separator => None,
        })
        .max()
        .unwrap_or(16);
    let logical_w = ((max_chars as f32 * 6.6 + 44.0).clamp(192.0, 304.0)) * scale;
    let logical_h: f32 = 10.0 * scale
        + items
            .iter()
            .map(|it| match it {
                MenuItem::Action { .. } => 25.0 * scale,
                MenuItem::Separator => 7.0 * scale,
            })
            .sum::<f32>();

    let phys_w = (logical_w * mon_dpi_scale).round().max(1.0) as i32;
    let phys_h = (logical_h * mon_dpi_scale).round().max(1.0) as i32;

    let (dismiss_tx, dismiss_rx) = crossbeam_channel::bounded::<()>(2);
    let (async_dismiss_tx, async_dismiss_rx) = async_channel::bounded::<()>(2);
    let _ = std::thread::Builder::new()
        .name("slate-popup-dismiss".to_string())
        .spawn(move || {
            if dismiss_rx.recv().is_ok() {
                let _ = async_dismiss_tx.send_blocking(());
            }
        });

    let controller_for_close = controller.clone();
    let on_close: Rc<dyn Fn(&mut App)> = Rc::new(move |cx: &mut App| {
        controller_for_close.dismiss(cx);
    });

    let guard_cell: Rc<RefCell<(Option<PopupDismissGuard>, Option<PopupOutsideClickGuard>)>> =
        Rc::new(RefCell::new((None, None)));
    let guard_cell_inner = Rc::clone(&guard_cell);
    let on_close_view = Rc::clone(&on_close);

    let opts = WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(Bounds::new(
            point(px(0.0), px(0.0)),
            size(px(logical_w), px(logical_h)),
        ))),
        titlebar: None,
        focus: true,
        show: false,
        kind: WindowKind::PopUp,
        is_movable: false,
        is_resizable: false,
        is_minimizable: false,
        window_background: WindowBackgroundAppearance::Transparent,
        ..Default::default()
    };

    let open_task = cx.open_window(opts, move |window, cx| {
        if let Some(hwnd) = extract_hwnd(window) {
            position_popup_window(hwnd, anchor_x, anchor_y, phys_w, phys_h);
            let dismiss_guard = PopupDismissGuard::attach(hwnd, dismiss_tx.clone()).ok();
            let outside_guard = PopupOutsideClickGuard::attach(hwnd, dismiss_tx.clone()).ok();
            *guard_cell_inner.borrow_mut() = (dismiss_guard, outside_guard);
        }
        let focus_handle = cx.focus_handle();
        focus_handle.focus(window, cx);
        cx.new(|_| ContextMenuView {
            items,
            colors,
            scale,
            focus_handle,
            on_close: on_close_view,
            on_action_taken: Rc::new(Cell::new(false)),
        })
    });

    let active_slot = Rc::clone(&controller.active);
    let seq_slot = Rc::clone(&controller.seq);
    let ctrl_async = controller.clone();
    cx.spawn(async move |cx: &mut AsyncApp| {
        let Ok(handle) = open_task.await else {
            cx.update(|cx| {
                if seq_slot.get() == my_seq {
                    ctrl_async.emit_visibility(false, cx);
                }
            });
            return;
        };
        let any_handle: AnyWindowHandle = handle.into();
        let (dismiss_guard, outside_guard) = {
            let mut g = guard_cell.borrow_mut();
            (g.0.take(), g.1.take())
        };
        if seq_slot.get() != my_seq {
            drop(outside_guard);
            drop(dismiss_guard);
            let _ = any_handle.update(cx, |_, window, _| {
                window.remove_window();
            });
            return;
        }

        // Explicitly sync gpui's cached viewport_size with the HWND rect set by
        // `position_popup_window` (avoids CW_USEDEFAULT viewport clipping).
        let _ = any_handle.update(cx, |_, window, cx| {
            window.bounds_changed(cx);
        });

        *active_slot.borrow_mut() = Some(OpenMenuState {
            window: any_handle,
            _dismiss_guard: dismiss_guard,
            _outside_guard: outside_guard,
        });

        if async_dismiss_rx.recv().await.is_ok() {
            cx.update(|cx| {
                let open_opt = {
                    let mut slot = active_slot.borrow_mut();
                    if slot.as_ref().is_some_and(|open| open.window == any_handle) {
                        slot.take()
                    } else {
                        None
                    }
                };
                if let Some(mut open) = open_opt {
                    drop(open._outside_guard.take());
                    drop(open._dismiss_guard.take());
                    ctrl_async.emit_visibility(false, cx);
                    let handle = open.window;
                    cx.defer(move |cx| {
                        let _ = handle.update(cx, |_, window, _| {
                            window.remove_window();
                        });
                    });
                }
            });
        }
    })
    .detach();
}

/// Maximum monitor friendly-name length (in Unicode scalar values) in context menu entries.
pub const MAX_MENU_MONITOR_NAME_CHARS: usize = 24;

/// Pure descriptor for a per-monitor item appended to the card right-click context menu
/// when 2 or more displays are connected.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DisplayMonitorMenuEntry {
    pub label: String,
    pub target_id: String,
    pub active: bool,
}

/// Truncates `s` safely on UTF-8 character boundaries, appending `…` when trimmed length
/// exceeds `max_chars`.
pub fn truncate_utf8_chars(s: &str, max_chars: usize) -> String {
    let trimmed = s.trim();
    if max_chars == 0 {
        return String::new();
    }
    if trimmed.chars().count() <= max_chars {
        return trimmed.to_string();
    }
    if max_chars == 1 {
        return "\u{2026}".to_string();
    }
    let mut out: String = trimmed.chars().take(max_chars - 1).collect();
    out.push('\u{2026}');
    out
}

/// Builds per-monitor context menu items when 2 or more displays are connected.
/// Returns an empty `Vec` for 0 or 1 connected monitors.
pub fn build_display_monitor_menu_entries(
    monitors: &[MonitorInfo],
    placement: LayoutPlacement,
    target_id: &str,
) -> Vec<DisplayMonitorMenuEntry> {
    if monitors.len() < 2 {
        return Vec::new();
    }
    let matched_specific = (placement == LayoutPlacement::Specific && !target_id.trim().is_empty())
        .then(|| find_monitor_by_id(monitors, target_id))
        .flatten();

    monitors
        .iter()
        .map(|m| {
            let raw_name = if !m.friendly_name.trim().is_empty() {
                m.friendly_name.trim()
            } else {
                m.device_name.as_str()
            };
            let suffix = if m.is_primary { " (Primary)" } else { "" };
            let name_budget = if m.is_primary {
                MAX_MENU_MONITOR_NAME_CHARS.saturating_sub(6)
            } else {
                MAX_MENU_MONITOR_NAME_CHARS
            };
            let short_name = truncate_utf8_chars(raw_name, name_budget);
            let label = format!("Display: {short_name}{suffix}");
            let stable_id = monitor_stable_id(m).to_string();
            let active = matched_specific.is_some_and(|matched| {
                matched.device_name.eq_ignore_ascii_case(&m.device_name)
                    && matched.device_path.eq_ignore_ascii_case(&m.device_path)
            });
            DisplayMonitorMenuEntry {
                label,
                target_id: stable_id,
                active,
            }
        })
        .collect()
}

/// Shared suite items placed at the top of every card's right-click menu (NO Blur/Acrylic items).
#[allow(clippy::too_many_arguments)]
pub fn suite_menu_prefix(
    ui_scale: UiScale,
    opacity: Option<OpacityPreset>,
    placement: LayoutPlacement,
    monitors: &[MonitorInfo],
    target_id: &str,
    set_scale: impl Fn(UiScale, &mut App) + 'static,
    set_opacity: impl Fn(OpacityPreset, &mut App) + 'static,
    set_placement: impl Fn(LayoutPlacement, &mut App) + 'static,
    set_specific_monitor: impl Fn(String, &mut App) + 'static,
) -> Vec<MenuItem> {
    let set_scale = Rc::new(set_scale);
    let set_opacity = Rc::new(set_opacity);
    let set_placement = Rc::new(set_placement);
    let set_specific = Rc::new(set_specific_monitor);

    let s1 = Rc::clone(&set_scale);
    let s2 = Rc::clone(&set_scale);
    let o1 = Rc::clone(&set_opacity);
    let o2 = Rc::clone(&set_opacity);
    let o3 = Rc::clone(&set_opacity);
    let p1 = Rc::clone(&set_placement);
    let p2 = Rc::clone(&set_placement);
    let p3 = Rc::clone(&set_placement);

    let mut items = vec![
        MenuItem::action("Size: Compact", ui_scale == UiScale::Compact, move |cx| {
            s1(UiScale::Compact, cx);
        }),
        MenuItem::action("Size: Readable", ui_scale == UiScale::Readable, move |cx| {
            s2(UiScale::Readable, cx);
        }),
        MenuItem::action(
            "Background: Dark",
            opacity == Some(OpacityPreset::Dark),
            move |cx| o1(OpacityPreset::Dark, cx),
        ),
        MenuItem::action(
            "Background: Translucent",
            opacity == Some(OpacityPreset::Translucent),
            move |cx| o2(OpacityPreset::Translucent, cx),
        ),
        MenuItem::action(
            "Background: Glass",
            opacity == Some(OpacityPreset::Glass),
            move |cx| o3(OpacityPreset::Glass, cx),
        ),
        MenuItem::action(
            "Display: Auto",
            placement == LayoutPlacement::Auto,
            move |cx| p1(LayoutPlacement::Auto, cx),
        ),
        MenuItem::action(
            "Display: External",
            placement == LayoutPlacement::External,
            move |cx| p2(LayoutPlacement::External, cx),
        ),
        MenuItem::action(
            "Display: Laptop",
            placement == LayoutPlacement::Laptop,
            move |cx| p3(LayoutPlacement::Laptop, cx),
        ),
    ];

    for entry in build_display_monitor_menu_entries(monitors, placement, target_id) {
        let cb = Rc::clone(&set_specific);
        let id = entry.target_id;
        items.push(MenuItem::action(entry.label, entry.active, move |cx| {
            cb(id.clone(), cx);
        }));
    }

    items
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
    ) -> MonitorInfo {
        MonitorInfo {
            device_name: dev.to_string(),
            device_path: path.to_string(),
            friendly_name: friendly.to_string(),
            kind,
            is_primary: primary,
            bounds: PixelRect::new(0, 0, 1920, 1080),
            work_area: PixelRect::new(0, 0, 1920, 1040),
            dpi_x: 96,
            dpi_y: 96,
            scale_factor_pct: 100,
        }
    }

    #[test]
    fn display_menu_entries_hidden_for_single_monitor_and_shown_for_multi() {
        let m1 = mk_mon(
            r"\\.\DISPLAY1",
            r"\\?\DISPLAY#DEL422B#1",
            "Dell U2723QE",
            MonitorKind::External,
            true,
        );
        let m2 = mk_mon(
            r"\\.\DISPLAY2",
            "",
            "Built-in Display",
            MonitorKind::Laptop,
            false,
        );

        // Single monitor: no extra per-monitor entries appended.
        assert!(
            build_display_monitor_menu_entries(
                std::slice::from_ref(&m1),
                LayoutPlacement::Auto,
                ""
            )
            .is_empty()
        );

        // 2+ monitors: entries appended with (Primary) tag and Specific active indicator.
        let entries = build_display_monitor_menu_entries(
            &[m1.clone(), m2.clone()],
            LayoutPlacement::Specific,
            r"\\?\DISPLAY#DEL422B#1",
        );
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].label, "Display: Dell U2723QE (Primary)");
        assert_eq!(entries[0].target_id, r"\\?\DISPLAY#DEL422B#1");
        assert!(entries[0].active);

        assert_eq!(entries[1].label, "Display: Built-in Display");
        assert_eq!(entries[1].target_id, r"\\.\DISPLAY2");
        assert!(!entries[1].active);

        // In Auto mode, neither specific monitor item is marked active.
        let auto_entries = build_display_monitor_menu_entries(
            &[m1, m2],
            LayoutPlacement::Auto,
            r"\\?\DISPLAY#DEL422B#1",
        );
        assert!(auto_entries.iter().all(|e| !e.active));
    }

    #[test]
    fn truncate_utf8_chars_handles_multibyte_boundaries_safely() {
        // 30 CJK + emoji characters — must truncate cleanly at UTF-8 char boundaries.
        let long_cjk = "超高解像度ウルトラワイドゲーミングモニター🖥テスト画面表示";
        let truncated = truncate_utf8_chars(long_cjk, 12);
        assert_eq!(truncated.chars().count(), 12);
        assert!(truncated.ends_with('\u{2026}'));

        let m1 = mk_mon(r"\\.\DISPLAY1", "path-1", long_cjk, MonitorKind::External, true);
        let m2 = mk_mon(r"\\.\DISPLAY2", "path-2", "Second", MonitorKind::Laptop, false);
        let entries = build_display_monitor_menu_entries(&[m1, m2], LayoutPlacement::Auto, "");
        assert!(entries[0].label.starts_with("Display: "));
        assert!(entries[0].label.ends_with(" (Primary)"));
        assert!(entries[0].label.contains('\u{2026}'));
    }
}

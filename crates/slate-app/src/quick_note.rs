#![forbid(unsafe_code)]

//! On-demand lightweight Quick-Capture Notes popup (`WindowKind::Normal`, `460×164` logical px).
//!
//! - Zero `unsafe` code and zero idle overhead: destroyed completely via `remove_window()` on
//!   submit or dismiss (`Esc`, `Cancel`, titlebar `×`, or app quit).
//! - Single-instance: invoking `open_or_focus_quick_note_window` while open re-activates the
//!   existing popup, brings it to the foreground, and returns focus to `InlineTextInput`.
//! - Hidden-HUD safe: opening or submitting while `hud_hidden == true` never wakes desktop cards
//!   or touches `hud_hidden`, `hud_hidden_atomic`, or `CardVisibilityMask`.

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use gpui::{
    App, AsyncApp, Context, Entity, EntityId, FocusHandle, FontWeight, KeyDownEvent, MouseButton,
    Render, Window, WindowBackgroundAppearance, WindowBounds, WindowHandle, WindowKind,
    WindowOptions, div, prelude::*, px, size,
};
use jiff::Zoned;
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use slate_core::{
    CardId, NOTES_PAGE_COUNT, NOTES_ROWS_PER_PAGE, NotesAppendError, ThemeId, monitor_dpi_scale,
};
use slate_win32::{
    WindowIconGuard, apply_window_icon, bring_window_to_foreground, center_window_on_work_area,
    set_window_immersive_dark_mode,
};

use crate::settings::{SettingsPalette, match_gpui_display_id};
use crate::state::{AppState, notify_card};
use crate::text_input::{InlineTextInput, TextInputOptions};
use crate::theme::{FONT_TEXT, with_alpha};

const QUICK_NOTE_WIDTH_PX: f32 = 460.0;
const QUICK_NOTE_HEIGHT_PX: f32 = 164.0;

struct QuickNoteOpeningGuard(Rc<Cell<bool>>);

impl Drop for QuickNoteOpeningGuard {
    fn drop(&mut self) {
        self.0.set(false);
    }
}

fn extract_hwnd(window: &Window) -> Option<isize> {
    let handle = HasWindowHandle::window_handle(window).ok()?;
    match handle.as_raw() {
        RawWindowHandle::Win32(win32) => Some(win32.hwnd.get()),
        _ => None,
    }
}

/// Cycles the quick-capture destination page (`1..=3`) forward (`Tab`) or backward (`Shift+Tab`).
pub(crate) fn cycle_quick_note_page(current: u8, forward: bool) -> u8 {
    let idx = usize::from(current.saturating_sub(1)).min(NOTES_PAGE_COUNT - 1);
    let next_idx = if forward {
        (idx + 1) % NOTES_PAGE_COUNT
    } else {
        (idx + NOTES_PAGE_COUNT - 1) % NOTES_PAGE_COUNT
    };
    (next_idx + 1) as u8
}

/// Interprets `Ctrl+1` / `Ctrl+2` / `Ctrl+3` into a direct `1..=3` tab jump without
/// interfering with plain digit entry (`1`..`3`) or other modifier combinations.
pub(crate) fn quick_note_key_to_page(
    control: bool,
    alt: bool,
    shift: bool,
    platform: bool,
    key: &str,
) -> Option<u8> {
    if !control || alt || shift || platform {
        return None;
    }
    match key {
        "1" => Some(1),
        "2" => Some(2),
        "3" => Some(3),
        _ => None,
    }
}

/// Returns `Some(true)` for `Tab` (forward) or `Some(false)` for `Shift+Tab` (backward).
pub(crate) fn is_quick_note_tab_cycle(
    control: bool,
    alt: bool,
    shift: bool,
    platform: bool,
    key: &str,
) -> Option<bool> {
    if control || alt || platform || !key.eq_ignore_ascii_case("tab") {
        return None;
    }
    Some(!shift)
}

/// Formats the inline warning pill shown when attempting to save into a `5/5` tab.
pub(crate) fn format_page_full_warning(title: &str) -> String {
    format!("{title} is full ({NOTES_ROWS_PER_PAGE}/{NOTES_ROWS_PER_PAGE}) \u{2014} switch tab")
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum QuickNoteFeedback {
    EmptyHint,
    PageFull(String),
    Error(String),
}

pub struct QuickNoteView {
    state: Rc<RefCell<AppState>>,
    selected_page: u8,
    input: Entity<InlineTextInput>,
    root_focus_handle: FocusHandle,
    feedback: Option<QuickNoteFeedback>,
}

impl QuickNoteView {
    pub fn new(state: Rc<RefCell<AppState>>, cx: &mut Context<Self>) -> Self {
        let (pal, selected_page) = {
            let st = state.borrow();
            (
                SettingsPalette::from_state(&st),
                st.notes_store.pick_quick_capture_page(),
            )
        };

        let input = cx.new(|cx| {
            InlineTextInput::new(
                "quick-note-input",
                "Capture a quick note...",
                TextInputOptions {
                    show_clear_button: true,
                    clear_on_right_click: true,
                    height_px: 34.0,
                    font_px: 12.5,
                    leading_search_icon: false,
                },
                pal.colors,
                1.0,
                cx,
            )
        });

        let view_change = cx.entity().downgrade();
        let view_submit = cx.entity().downgrade();
        let st_cancel = Rc::clone(&state);
        input.update(cx, |inp, cx| {
            inp.set_callbacks(
                Some(Rc::new(move |_value, cx| {
                    let _ = view_change.update(cx, |view, cx| {
                        if view.feedback.take().is_some() {
                            view.input.update(cx, |inner, cx| {
                                inner.set_invalid(false);
                                cx.notify();
                            });
                            cx.notify();
                        }
                    });
                })),
                Some(Rc::new(move |value, window, cx| {
                    let _ = view_submit.update(cx, |view, cx| {
                        view.submit(&value, window, cx);
                    });
                })),
                Some(Rc::new(move |window, cx| {
                    let st = Rc::clone(&st_cancel);
                    window.defer(cx, move |_window, cx| {
                        close_quick_note_window(&st, cx);
                    });
                })),
                None,
            );
            inp.request_focus(cx);
        });

        Self {
            state,
            selected_page,
            input,
            root_focus_handle: cx.focus_handle(),
            feedback: None,
        }
    }

    pub fn focus_input(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.input.update(cx, |inp, cx| {
            inp.focus_now(window, cx);
        });
    }

    fn select_page(&mut self, page: u8, window: &mut Window, cx: &mut Context<Self>) {
        let clamped = page.clamp(1, NOTES_PAGE_COUNT as u8);
        self.selected_page = clamped;
        self.feedback = None;
        self.input.update(cx, |inp, cx| {
            inp.set_invalid(false);
            inp.focus_now(window, cx);
        });
        cx.notify();
    }

    fn submit(&mut self, value: &str, window: &mut Window, cx: &mut Context<Self>) {
        let page = self.selected_page;
        let now = Zoned::now();
        let res = {
            let mut st = self.state.borrow_mut();
            st.notes_store.append_to_page(page, value, &now)
        };
        match res {
            Ok(_row) => {
                self.feedback = None;
                self.input.update(cx, |inp, _| inp.set_invalid(false));
                let st_notify = Rc::clone(&self.state);
                let st_close = Rc::clone(&self.state);
                window.defer(cx, move |_window, cx| {
                    notify_card(&st_notify, CardId::Notes, cx);
                    close_quick_note_window(&st_close, cx);
                });
            }
            Err(NotesAppendError::EmptyText) => {
                self.feedback = Some(QuickNoteFeedback::EmptyHint);
                self.input.update(cx, |inp, cx| {
                    inp.set_invalid(false);
                    inp.focus_now(window, cx);
                });
                cx.notify();
            }
            Err(NotesAppendError::PageFull { title, .. }) => {
                self.feedback = Some(QuickNoteFeedback::PageFull(format_page_full_warning(
                    &title,
                )));
                self.input.update(cx, |inp, cx| {
                    inp.set_invalid(true);
                    inp.focus_now(window, cx);
                });
                cx.notify();
            }
            Err(err @ (NotesAppendError::InvalidPage(_) | NotesAppendError::Storage(_))) => {
                self.feedback = Some(QuickNoteFeedback::Error(err.to_string()));
                self.input.update(cx, |inp, cx| {
                    inp.set_invalid(true);
                    inp.focus_now(window, cx);
                });
                cx.notify();
            }
        }
    }
}

impl Render for QuickNoteView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let (pal, tabs) = {
            let st = self.state.borrow();
            let doc = st.notes_store.document();
            let tabs: [(u8, String, usize); NOTES_PAGE_COUNT] = std::array::from_fn(|idx| {
                let page_num = (idx + 1) as u8;
                let page = &doc.pages[idx];
                (page_num, page.title.clone(), doc.page_used_count(page_num))
            });
            (SettingsPalette::from_state(&st), tabs)
        };

        self.input.update(cx, |inp, _| {
            inp.set_theme(pal.colors, 1.0);
        });

        let selected_idx = usize::from(self.selected_page.saturating_sub(1))
            .min(NOTES_PAGE_COUNT - 1);
        let (_, ref selected_title, selected_used) = tabs[selected_idx];
        let selected_is_full = selected_used >= NOTES_ROWS_PER_PAGE;

        let warn_text_color = pal.colors.alert_warn_text();
        let warn_bg = with_alpha(pal.colors.warn, if pal.colors.is_light { 0.14 } else { 0.16 });
        let warn_border = with_alpha(pal.colors.warn, 0.55);

        let mut tab_bar = div()
            .w_full()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(6.0));

        for (page_num, title, used) in &tabs {
            let page_num = *page_num;
            let used = *used;
            let is_selected = page_num == self.selected_page;
            let is_full = used >= NOTES_ROWS_PER_PAGE;

            let pill_bg = if is_selected && is_full {
                warn_bg
            } else if is_selected {
                pal.accent_soft
            } else {
                pal.control_bg
            };
            let pill_border = if is_selected && is_full {
                warn_border
            } else if is_selected {
                pal.accent
            } else if is_full {
                with_alpha(pal.colors.warn, 0.42)
            } else {
                pal.border
            };
            let title_color = if is_selected {
                pal.text_primary
            } else if is_full {
                pal.text_muted
            } else {
                pal.text_body
            };
            let count_color = if is_full {
                warn_text_color
            } else if is_selected {
                pal.accent
            } else {
                pal.text_muted
            };

            tab_bar = tab_bar.child(
                div()
                    .id(("quick-note-tab", usize::from(page_num)))
                    .flex_1()
                    .min_w_0()
                    .h(px(28.0))
                    .px(px(9.0))
                    .rounded(px(6.0))
                    .bg(pill_bg)
                    .border_1()
                    .border_color(pill_border)
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap(px(6.0))
                    .cursor_pointer()
                    .hover(move |s| {
                        if is_selected {
                            s
                        } else {
                            s.bg(pal.control_hover)
                        }
                    })
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, _, window, cx| {
                            cx.stop_propagation();
                            this.select_page(page_num, window, cx);
                        }),
                    )
                    .child(
                        div()
                            .min_w_0()
                            .flex_1()
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .text_ellipsis()
                            .text_size(px(11.5))
                            .font_weight(if is_selected {
                                FontWeight::SEMIBOLD
                            } else {
                                FontWeight::MEDIUM
                            })
                            .text_color(title_color)
                            .child(title.clone()),
                    )
                    .child(
                        div()
                            .flex_shrink_0()
                            .text_size(px(10.5))
                            .font_weight(if is_selected || is_full {
                                FontWeight::SEMIBOLD
                            } else {
                                FontWeight::NORMAL
                            })
                            .text_color(count_color)
                            .whitespace_nowrap()
                            .child(format!("{used}/{NOTES_ROWS_PER_PAGE}")),
                    ),
            );
        }

        let status_row = {
            let mut row = div()
                .w_full()
                .h(px(20.0))
                .flex()
                .flex_row()
                .items_center()
                .overflow_hidden();

            match &self.feedback {
                Some(QuickNoteFeedback::PageFull(msg)) => {
                    row = row.child(
                        div()
                            .px(px(7.0))
                            .py(px(2.0))
                            .rounded(px(4.0))
                            .bg(warn_bg)
                            .border_1()
                            .border_color(warn_border)
                            .text_size(px(10.5))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(warn_text_color)
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .text_ellipsis()
                            .child(msg.clone()),
                    );
                }
                Some(QuickNoteFeedback::EmptyHint) => {
                    row = row.child(
                        div()
                            .text_size(px(10.5))
                            .text_color(pal.text_muted)
                            .whitespace_nowrap()
                            .child("Type a note to save"),
                    );
                }
                Some(QuickNoteFeedback::Error(msg)) => {
                    row = row.child(
                        div()
                            .text_size(px(10.5))
                            .text_color(pal.crit)
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .text_ellipsis()
                            .child(msg.clone()),
                    );
                }
                None if selected_is_full => {
                    row = row.child(
                        div()
                            .px(px(7.0))
                            .py(px(2.0))
                            .rounded(px(4.0))
                            .bg(warn_bg)
                            .border_1()
                            .border_color(warn_border)
                            .text_size(px(10.5))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(warn_text_color)
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .text_ellipsis()
                            .child(format_page_full_warning(selected_title)),
                    );
                }
                None => {}
            }
            row
        };

        let cancel_btn = div()
            .id("quick-note-cancel")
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
            .text_color(pal.text_body)
            .whitespace_nowrap()
            .cursor_pointer()
            .hover(move |s| s.bg(pal.control_hover))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, window, cx| {
                    cx.stop_propagation();
                    let st = Rc::clone(&this.state);
                    window.defer(cx, move |_window, cx| {
                        close_quick_note_window(&st, cx);
                    });
                }),
            )
            .child("Cancel");

        let save_btn_base = div()
            .id("quick-note-save")
            .px(px(14.0))
            .h(px(28.0))
            .rounded(px(6.0))
            .bg(if selected_is_full {
                pal.control_bg
            } else {
                pal.accent
            })
            .border_1()
            .border_color(if selected_is_full {
                pal.border
            } else {
                pal.accent
            })
            .flex()
            .items_center()
            .justify_center()
            .text_size(px(11.5))
            .font_weight(FontWeight::SEMIBOLD)
            .text_color(if selected_is_full {
                pal.text_muted
            } else {
                pal.accent_fg
            })
            .whitespace_nowrap()
            .child("Save");

        let save_btn = if selected_is_full {
            save_btn_base.opacity(0.55).cursor_default()
        } else {
            save_btn_base
                .cursor_pointer()
                .hover(move |s| s.bg(with_alpha(pal.accent, 0.88)))
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, _, window, cx| {
                        cx.stop_propagation();
                        let val = this.input.read(cx).text().to_string();
                        this.submit(&val, window, cx);
                    }),
                )
        };

        let footer = div()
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
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .text_ellipsis()
                    .text_size(px(10.5))
                    .text_color(pal.text_muted)
                    .child("Enter Save \u{00B7} Tab Switch \u{00B7} Esc Close"),
            )
            .child(
                div()
                    .flex_shrink_0()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(6.0))
                    .child(cancel_btn)
                    .child(save_btn),
            );

        div()
            .id("slate-quick-note-root")
            .track_focus(&self.root_focus_handle)
            .size_full()
            .p(px(12.0))
            .bg(pal.window_bg)
            .font_family(FONT_TEXT)
            .text_color(pal.text_body)
            .flex()
            .flex_col()
            .justify_between()
            .gap(px(8.0))
            .overflow_hidden()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, window, cx| {
                    this.focus_input(window, cx);
                }),
            )
            .on_key_down(cx.listener(|this, ev: &KeyDownEvent, window, cx| {
                let ks = &ev.keystroke;
                let mods = ks.modifiers;
                if let Some(forward) = is_quick_note_tab_cycle(
                    mods.control,
                    mods.alt,
                    mods.shift,
                    mods.platform,
                    &ks.key,
                ) {
                    cx.stop_propagation();
                    let next = cycle_quick_note_page(this.selected_page, forward);
                    this.select_page(next, window, cx);
                    return;
                }
                if let Some(page) = quick_note_key_to_page(
                    mods.control,
                    mods.alt,
                    mods.shift,
                    mods.platform,
                    &ks.key,
                ) {
                    cx.stop_propagation();
                    this.select_page(page, window, cx);
                    return;
                }
                if ks.key.eq_ignore_ascii_case("escape") {
                    cx.stop_propagation();
                    let st = Rc::clone(&this.state);
                    window.defer(cx, move |_window, cx| {
                        close_quick_note_window(&st, cx);
                    });
                    return;
                }
                if ks.key.eq_ignore_ascii_case("enter") || ks.key.eq_ignore_ascii_case("return") {
                    cx.stop_propagation();
                    let val = this.input.read(cx).text().to_string();
                    this.submit(&val, window, cx);
                }
            }))
            .child(
                div()
                    .w_full()
                    .flex()
                    .flex_col()
                    .gap(px(8.0))
                    .child(tab_bar)
                    .child(self.input.clone())
                    .child(status_row),
            )
            .child(footer)
    }
}

/// Opens the Quick-Capture Notes popup centered on the active target monitor, or brings the
/// existing popup to the foreground and re-focuses its input if already open.
pub fn open_or_focus_quick_note_window(state: &Rc<RefCell<AppState>>, cx: &mut App) {
    let existing = {
        let st = state.borrow();
        st.quick_note_window.map(|handle| (handle, st.quick_note_hwnd))
    };
    if let Some((handle, hwnd_opt)) = existing {
        if let Some(hwnd) = hwnd_opt {
            bring_window_to_foreground(hwnd);
        }
        if handle
            .update(cx, |view, window, cx| {
                window.activate_window();
                view.focus_input(window, cx);
            })
            .is_ok()
        {
            return;
        }
        let mut st = state.borrow_mut();
        st.quick_note_window = None;
        st.quick_note_entity_id = None;
        st.quick_note_hwnd = None;
        let _ = st.quick_note_icon_guard.take();
    }

    let opening_flag = Rc::clone(&state.borrow().quick_note_opening);
    if opening_flag.replace(true) {
        return;
    }
    let opening_guard = QuickNoteOpeningGuard(opening_flag);

    let (is_dark, target_monitor) = {
        let st = state.borrow();
        let is_dark = st.cfg.theme != ThemeId::Daylight;
        let target = st
            .active_target_monitor()
            .or_else(|| st.monitors.iter().find(|m| m.is_primary))
            .or_else(|| st.monitors.first())
            .filter(|m| m.work_area.width() > 0 && m.work_area.height() > 0)
            .map(|m| {
                let dpi = if m.dpi_x > 0 {
                    m.dpi_x
                } else {
                    (monitor_dpi_scale(m) * 96.0).round() as u32
                };
                (m.bounds, m.work_area, dpi.max(96))
            });
        (is_dark, target)
    };

    let target_display_id = target_monitor.and_then(|(bounds, work_area, target_dpi)| {
        let displays = cx.displays();
        match_gpui_display_id(&displays, bounds, work_area, target_dpi)
    });
    let window_bounds = Some(WindowBounds::centered(
        target_display_id,
        size(px(QUICK_NOTE_WIDTH_PX), px(QUICK_NOTE_HEIGHT_PX)),
        cx,
    ));
    let opts = WindowOptions {
        window_bounds,
        titlebar: Some(gpui::TitlebarOptions {
            title: Some("Quick Note".into()),
            appears_transparent: false,
            traffic_light_position: None,
        }),
        focus: true,
        show: true,
        kind: WindowKind::Normal,
        is_movable: true,
        is_resizable: false,
        is_minimizable: false,
        display_id: target_display_id,
        window_background: WindowBackgroundAppearance::Opaque,
        ..Default::default()
    };

    struct QuickNoteWindowMeta {
        hwnd: Option<isize>,
        icon_guard: Option<WindowIconGuard>,
        entity_id: EntityId,
    }

    let st_open = Rc::clone(state);
    let this_handle_cell: Rc<Cell<Option<WindowHandle<QuickNoteView>>>> = Rc::new(Cell::new(None));
    let this_handle_close = Rc::clone(&this_handle_cell);
    let closed_early = Rc::new(Cell::new(false));
    let closed_early_close = Rc::clone(&closed_early);
    let meta_cell: Rc<RefCell<Option<QuickNoteWindowMeta>>> = Rc::new(RefCell::new(None));
    let meta_cell_inner = Rc::clone(&meta_cell);

    let open_task = cx.open_window(opts, move |window, cx| {
        let hwnd = extract_hwnd(window);
        let icon_guard = hwnd.map(|h| {
            let g = apply_window_icon(h);
            set_window_immersive_dark_mode(h, is_dark);
            g
        });

        let st_close = Rc::clone(&st_open);
        window.on_window_should_close(cx, move |_window, _cx| {
            closed_early_close.set(true);
            let mut st = st_close.borrow_mut();
            if let Some(this_handle) = this_handle_close.get()
                && st.quick_note_window == Some(this_handle)
            {
                st.quick_note_window = None;
                st.quick_note_entity_id = None;
                st.quick_note_hwnd = None;
                let _ = st.quick_note_icon_guard.take();
            }
            true
        });

        let view = cx.new(|cx| QuickNoteView::new(Rc::clone(&st_open), cx));
        *meta_cell_inner.borrow_mut() = Some(QuickNoteWindowMeta {
            hwnd,
            icon_guard,
            entity_id: view.entity_id(),
        });
        view
    });

    let st_async = Rc::clone(state);
    cx.spawn(async move |cx: &mut AsyncApp| {
        let _opening = opening_guard;
        let Ok(handle) = open_task.await else {
            return;
        };
        if closed_early.get() {
            let _ = meta_cell.borrow_mut().take();
            return;
        }
        let Some(QuickNoteWindowMeta {
            hwnd,
            icon_guard,
            entity_id,
        }) = meta_cell.borrow_mut().take()
        else {
            let _ = handle.update(cx, |_, window, _| {
                window.remove_window();
            });
            return;
        };

        this_handle_cell.set(Some(handle));
        {
            let mut st = st_async.borrow_mut();
            st.quick_note_window = Some(handle);
            st.quick_note_entity_id = Some(entity_id);
            st.quick_note_hwnd = hwnd;
            st.quick_note_last_is_dark = is_dark;
            st.quick_note_icon_guard = icon_guard;
        }

        if let (Some(h), Some((_, work_area, target_dpi))) = (hwnd, target_monitor) {
            center_window_on_work_area(
                h,
                work_area,
                QUICK_NOTE_WIDTH_PX,
                QUICK_NOTE_HEIGHT_PX,
                target_dpi,
            );
            let _ = handle.update(cx, |view, window, cx| {
                window.bounds_changed(cx);
                window.activate_window();
                view.focus_input(window, cx);
            });
        } else {
            let _ = handle.update(cx, |view, window, cx| {
                window.activate_window();
                view.focus_input(window, cx);
            });
        }
        if let Some(h) = hwnd {
            bring_window_to_foreground(h);
        }
    })
    .detach();
}

/// Cleanly closes and destroys the Quick-Capture Notes popup if open (0% idle cost).
pub fn close_quick_note_window(state: &Rc<RefCell<AppState>>, cx: &mut App) {
    let open_opt = {
        let mut st = state.borrow_mut();
        st.quick_note_entity_id = None;
        st.quick_note_hwnd = None;
        let icon_guard = st.quick_note_icon_guard.take();
        st.quick_note_window.take().map(|handle| (handle, icon_guard))
    };
    if let Some((handle, icon_guard)) = open_opt {
        cx.defer(move |cx| {
            drop(icon_guard);
            let _ = handle.update(cx, |_, window, _| {
                window.remove_window();
            });
        });
    }
}

/// Refreshes the open Quick-Capture Notes popup (no-op with zero cost when closed).
/// Syncs the native dark/light titlebar chrome when switching to/from `Daylight`.
pub fn notify_quick_note(state: &Rc<RefCell<AppState>>, cx: &mut App) {
    let (entity_id, hwnd_to_update, is_dark) = {
        let mut st = state.borrow_mut();
        let Some(entity_id) = st.quick_note_entity_id else {
            return;
        };
        let is_dark = st.cfg.theme != ThemeId::Daylight;
        let hwnd_upd = if st.quick_note_last_is_dark != is_dark {
            st.quick_note_last_is_dark = is_dark;
            st.quick_note_hwnd
        } else {
            None
        };
        (entity_id, hwnd_upd, is_dark)
    };
    if let Some(hwnd) = hwnd_to_update {
        set_window_immersive_dark_mode(hwnd, is_dark);
    }
    cx.notify(entity_id);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tab_cycling_wraps_forward_and_backward_across_all_three_pages() {
        // Forward (Tab): 1 -> 2 -> 3 -> 1.
        assert_eq!(cycle_quick_note_page(1, true), 2);
        assert_eq!(cycle_quick_note_page(2, true), 3);
        assert_eq!(cycle_quick_note_page(3, true), 1);

        // Backward (Shift+Tab): 1 -> 3 -> 2 -> 1.
        assert_eq!(cycle_quick_note_page(1, false), 3);
        assert_eq!(cycle_quick_note_page(3, false), 2);
        assert_eq!(cycle_quick_note_page(2, false), 1);

        // Out-of-range inputs clamp safely without panicking.
        assert_eq!(cycle_quick_note_page(0, true), 2);
        assert_eq!(cycle_quick_note_page(99, true), 1);
        assert_eq!(cycle_quick_note_page(0, false), 3);
    }

    #[test]
    fn keyboard_shortcuts_distinguish_ctrl_digits_and_tab_from_plain_typing() {
        // Ctrl+1..3 jump directly to pages 1..3.
        assert_eq!(quick_note_key_to_page(true, false, false, false, "1"), Some(1));
        assert_eq!(quick_note_key_to_page(true, false, false, false, "2"), Some(2));
        assert_eq!(quick_note_key_to_page(true, false, false, false, "3"), Some(3));
        assert_eq!(quick_note_key_to_page(true, false, false, false, "4"), None);

        // Plain digits and non-Ctrl combos never intercept typing.
        assert_eq!(quick_note_key_to_page(false, false, false, false, "1"), None);
        assert_eq!(quick_note_key_to_page(true, true, false, false, "1"), None);
        assert_eq!(quick_note_key_to_page(true, false, true, false, "1"), None);
        assert_eq!(quick_note_key_to_page(false, false, false, true, "1"), None);

        // Tab / Shift+Tab detected cleanly; modified Tab ignored.
        assert_eq!(is_quick_note_tab_cycle(false, false, false, false, "tab"), Some(true));
        assert_eq!(is_quick_note_tab_cycle(false, false, true, false, "Tab"), Some(false));
        assert_eq!(is_quick_note_tab_cycle(true, false, false, false, "tab"), None);
        assert_eq!(is_quick_note_tab_cycle(false, true, false, false, "tab"), None);
        assert_eq!(is_quick_note_tab_cycle(false, false, false, false, "a"), None);

        assert_eq!(
            format_page_full_warning("TASKS"),
            "TASKS is full (5/5) \u{2014} switch tab"
        );
    }

    #[test]
    fn hotkey_quick_note_config_backward_compat_and_round_trip() {
        use slate_core::{Config, HotkeyAction};

        // v1.5.1 TOML & JSON lacking `hotkey_quick_note` default cleanly to "".
        let legacy_toml = Config::from_toml_str("theme = \"NordFrost\"\n").unwrap();
        assert!(legacy_toml.hotkey_quick_note.is_empty());
        assert_eq!(legacy_toml.hotkey_binding(HotkeyAction::QuickNote), "");

        let legacy_json = Config::from_json_bytes(br#"{"theme":"TokyoNight"}"#).unwrap();
        assert!(legacy_json.hotkey_quick_note.is_empty());

        // Configured `hotkey_quick_note` normalizes and round-trips through TOML & JSON.
        let mut cfg = Config::default();
        cfg.set_hotkey_binding(HotkeyAction::QuickNote, "  shift + ctrl + n  ".to_string());
        let cfg = cfg.normalized();
        assert_eq!(cfg.hotkey_quick_note, "Ctrl+Shift+N");

        let toml_out = cfg.to_toml_string().unwrap();
        assert!(toml_out.contains(r#"hotkey_quick_note = "Ctrl+Shift+N""#));
        assert_eq!(Config::from_toml_str(&toml_out).unwrap(), cfg);

        let json_out = cfg.to_json_string().unwrap();
        assert!(json_out.contains(r#""hotkey_quick_note": "Ctrl+Shift+N""#));
        assert_eq!(Config::from_json_bytes(json_out.as_bytes()).unwrap(), cfg);
    }
}

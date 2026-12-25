//! Notes widget card (3 pages, 5 rows/page, inline title/task editor, daily repeat badges,
//! single-step `.undo` swap, inline clear bar `COMPLETED | ALL | CANCEL`, and 04:00 rollover).
//! Zero `unsafe` code.

use std::cell::RefCell;
use std::rc::Rc;

use gpui::{
    Context, Entity, FocusHandle, FontWeight, KeyDownEvent, MouseButton, Render, Window, div,
    prelude::*, px,
};
use jiff::Zoned;
use slate_core::{CardId, NOTES_PAGE_COUNT, NOTES_ROWS_PER_PAGE};
use slate_win32::launch_app_or_uri;

use crate::menu::MenuItem;
use crate::state::{
    AppState, dismiss_menu, open_suite_menu, set_card_keyboard_focus,
};
use crate::text_input::{InlineTextInput, TextInputOptions};
use crate::theme::{FONT_ICON, TextTooltip, card_container, with_alpha};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EditTarget {
    Title,
    Row(u8), // 1..=5
}

pub struct NotesCardView {
    state: Rc<RefCell<AppState>>,
    editing: Option<EditTarget>,
    editor: Entity<InlineTextInput>,
    confirm_clear: bool,
    clear_focus: FocusHandle,
}

impl NotesCardView {
    pub fn new(state: Rc<RefCell<AppState>>, cx: &mut Context<Self>) -> Self {
        let (colors, scale) = {
            let st = state.borrow();
            (st.colors(), st.ui_scale())
        };
        let editor = cx.new(|cx| {
            InlineTextInput::new(
                "notes-inline-editor",
                "Type task...",
                TextInputOptions {
                    show_clear_button: false,
                    clear_on_right_click: false,
                    height_px: 21.0,
                    font_px: 11.2,
                    leading_search_icon: false,
                },
                colors,
                scale,
                cx,
            )
        });

        let st_focus = Rc::clone(&state);
        let view_submit = cx.entity().downgrade();
        let view_cancel = cx.entity().downgrade();
        let view_blur = cx.entity().downgrade();
        editor.update(cx, |inp, _| {
            inp.set_callbacks(
                None,
                Some(Rc::new(move |value, _window, cx| {
                    let _ = view_submit.update(cx, |v, cx| {
                        v.commit_edit(&value, cx);
                    });
                })),
                Some(Rc::new(move |_window, cx| {
                    let _ = view_cancel.update(cx, |v, cx| {
                        v.editing = None;
                        cx.notify();
                    });
                })),
                Some(Rc::new(move |focused, cx| {
                    set_card_keyboard_focus(&st_focus, CardId::Notes, focused);
                    if !focused {
                        let _ = view_blur.update(cx, |v, cx| {
                            if v.editing.is_some() {
                                v.editing = None;
                                cx.notify();
                            }
                        });
                    }
                })),
            );
        });

        Self {
            state,
            editing: None,
            editor,
            confirm_clear: false,
            clear_focus: cx.focus_handle(),
        }
    }

    fn begin_edit(&mut self, target: EditTarget, initial: String, cx: &mut Context<Self>) {
        self.confirm_clear = false;
        self.editing = Some(target);
        self.editor.update(cx, |inp, cx| {
            inp.set_text(initial, cx);
            inp.request_focus(cx);
        });
        cx.notify();
    }

    fn commit_edit(&mut self, value: &str, cx: &mut Context<Self>) {
        let Some(target) = self.editing.take() else {
            return;
        };
        let now = Zoned::now();
        {
            let mut st = self.state.borrow_mut();
            let page = st.notes_store.document().active_page;
            let res = match target {
                EditTarget::Title => st.notes_store.set_page_title(page, value),
                EditTarget::Row(row) => st.notes_store.edit(page, row, value, &now),
            };
            if let Err(err) = res {
                eprintln!("[notes] save failed: {err:#}");
            }
        }
        cx.notify();
    }

    fn open_notes_file(&self) {
        let path = self.state.borrow().notes_store.path().to_path_buf();
        let _ = launch_app_or_uri(&path.to_string_lossy(), None, None);
    }

    fn open_row_menu(&self, row: u8, cx: &mut gpui::App) {
        let (page, is_empty, is_daily, privacy, colors, scale, menu) = {
            let st = self.state.borrow();
            let doc = st.notes_store.document();
            let p = doc.active_page;
            let item = &doc.pages[(p - 1) as usize].items[(row - 1) as usize];
            (
                p,
                item.is_empty(),
                item.daily,
                st.cfg.privacy_mode,
                st.colors(),
                st.ui_scale(),
                st.menu.clone(),
            )
        };

        let mut items = Vec::new();
        if privacy {
            items.push(MenuItem::action("Hidden (Privacy Mode)", false, |_| {}));
            menu.open(items, colors, scale, cx);
            return;
        }
        if !is_empty {
            let st_d = Rc::clone(&self.state);
            let vw_d = self.state.borrow().notes_view.clone();
            items.push(MenuItem::action(
                if is_daily {
                    "Make one-time"
                } else {
                    "Repeat daily"
                },
                is_daily,
                move |cx| {
                    let now = Zoned::now();
                    let _ = st_d.borrow_mut().notes_store.toggle_daily(page, row, &now);
                    if let Some(v) = &vw_d {
                        v.update(cx, |_, cx| cx.notify());
                    }
                },
            ));
        }

        let st_e = Rc::clone(&self.state);
        let vw_e = self.state.borrow().notes_view.clone();
        items.push(MenuItem::action("Edit task", false, move |cx| {
            let initial = {
                let st = st_e.borrow();
                st.notes_store.document().pages[(page - 1) as usize].items[(row - 1) as usize]
                    .text
                    .clone()
            };
            if let Some(v) = &vw_e {
                v.update(cx, |view, cx| {
                    view.begin_edit(EditTarget::Row(row), initial, cx);
                });
            }
        }));

        if !is_empty {
            let st_del = Rc::clone(&self.state);
            let vw_del = self.state.borrow().notes_view.clone();
            items.push(MenuItem::action(
                "Delete task (undo available)",
                false,
                move |cx| {
                    let _ = st_del.borrow_mut().notes_store.delete(page, row);
                    if let Some(v) = &vw_del {
                        v.update(cx, |_, cx| cx.notify());
                    }
                },
            ));
        }

        if row > 1 {
            let st_up = Rc::clone(&self.state);
            let vw_up = self.state.borrow().notes_view.clone();
            items.push(MenuItem::action("Move up", false, move |cx| {
                let _ = st_up.borrow_mut().notes_store.move_up(page, row);
                if let Some(v) = &vw_up {
                    v.update(cx, |_, cx| cx.notify());
                }
            }));
        }
        if (row as usize) < NOTES_ROWS_PER_PAGE {
            let st_dn = Rc::clone(&self.state);
            let vw_dn = self.state.borrow().notes_view.clone();
            items.push(MenuItem::action("Move down", false, move |cx| {
                let _ = st_dn.borrow_mut().notes_store.move_down(page, row);
                if let Some(v) = &vw_dn {
                    v.update(cx, |_, cx| cx.notify());
                }
            }));
        }

        menu.open(items, colors, scale, cx);
    }
}

impl Render for NotesCardView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let (colors, scale, text_scale, privacy, active_page, page_title, items, has_undo) = {
            let st = self.state.borrow();
            let doc = st.notes_store.document();
            let p = doc.active_page.clamp(1, NOTES_PAGE_COUNT as u8);
            let page = &doc.pages[(p - 1) as usize];
            (
                st.colors(),
                st.ui_scale(),
                st.text_scale(),
                st.cfg.privacy_mode,
                p,
                page.title.clone(),
                page.items.clone(),
                st.notes_store.has_undo(),
            )
        };
        let t_scale = scale * text_scale;

        self.editor.update(cx, |inp, _| {
            inp.set_theme(colors, scale);
            inp.set_text_scale(text_scale);
        });

        let st_dismiss = Rc::clone(&self.state);
        let st_menu = Rc::clone(&self.state);

        let mut header_tabs = div()
            .flex_shrink_0()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(2.0 * scale));

        for p in 1..=(NOTES_PAGE_COUNT as u8) {
            let active = p == active_page;
            header_tabs = header_tabs.child(
                div()
                    .id(("notes-tab", usize::from(p)))
                    .w(px(16.0 * scale))
                    .h(px(16.0 * scale))
                    .rounded(px(colors.inner_radius(3.5, 6.0) * scale))
                    .bg(if active {
                        with_alpha(colors.accent, 0.22)
                    } else {
                        colors.pill
                    })
                    .border_1()
                    .border_color(if active {
                        with_alpha(colors.accent, 0.65)
                    } else {
                        colors.divider
                    })
                    .flex()
                    .items_center()
                    .justify_center()
                    .text_size(px(10.0 * scale))
                    .font_weight(if active {
                        FontWeight::BOLD
                    } else {
                        FontWeight::MEDIUM
                    })
                    .text_color(if active { colors.accent } else { colors.muted })
                    .cursor_pointer()
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, _, _, cx| {
                            cx.stop_propagation();
                            this.confirm_clear = false;
                            this.editing = None;
                            let _ = this.state.borrow_mut().notes_store.set_active_page(p);
                            cx.notify();
                        }),
                    )
                    .child(format!("{p}")),
            );
        }

        let icon_btn = |id: &'static str, glyph: &'static str, tip: &'static str, active: bool| {
            div()
                .id(id)
                .w(px(15.0 * scale))
                .h(px(15.0 * scale))
                .flex()
                .items_center()
                .justify_center()
                .font_family(FONT_ICON)
                .text_size(px(10.0 * scale))
                .text_color(if active { colors.accent } else { colors.muted })
                .cursor_pointer()
                .hover(move |s| s.text_color(colors.accent))
                .tooltip(TextTooltip::factory(tip, colors))
                .child(glyph)
        };

        if self.confirm_clear && !self.clear_focus.is_focused(window) {
            self.clear_focus.focus(window, cx);
        }

        let mut rows_col = div()
            .w_full()
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .justify_between()
            .gap(px(2.0 * scale));

        for idx in 0..NOTES_ROWS_PER_PAGE {
            let row_num = (idx + 1) as u8;
            let item = &items[idx];
            let is_empty = item.is_empty();
            let is_editing = self.editing == Some(EditTarget::Row(row_num));
            let row_text = item.text.clone();
            let row_text_edit = row_text.clone();
            let done = item.completed && !is_empty;
            let daily = item.daily && !is_empty;

            rows_col = rows_col.child(
                div()
                    .id(("notes-row", idx))
                    .w_full()
                    .min_w_0()
                    .flex_1()
                    .min_h(px(26.0 * scale))
                    .px(px(5.0 * scale))
                    .rounded(px(colors.inner_radius(5.0, 9.0) * scale))
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(6.0 * scale))
                    .hover(move |s| s.bg(colors.row_hover_surface()))
                    .on_mouse_down(
                        MouseButton::Right,
                        cx.listener(move |this, _, _, cx| {
                            cx.stop_propagation();
                            this.open_row_menu(row_num, cx);
                        }),
                    )
                    // Checkbox
                    .child(
                        div()
                            .id(("notes-chk", idx))
                            .flex_shrink_0()
                            .w(px(13.0 * scale))
                            .h(px(13.0 * scale))
                            .rounded(px(colors.inner_radius(3.5, 6.0) * scale))
                            .bg(if done {
                                colors.accent
                            } else {
                                gpui::Hsla::transparent_black()
                            })
                            .border_1()
                            .border_color(if done {
                                colors.accent
                            } else {
                                with_alpha(colors.muted, 0.7)
                            })
                            .flex()
                            .items_center()
                            .justify_center()
                            .font_family(FONT_ICON)
                            .text_size(px(8.5 * scale))
                            .text_color(colors.card_fill)
                            .cursor_pointer()
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(move |this, _, _, cx| {
                                    cx.stop_propagation();
                                    if is_empty {
                                        this.begin_edit(
                                            EditTarget::Row(row_num),
                                            String::new(),
                                            cx,
                                        );
                                    } else {
                                        let _ = this
                                            .state
                                            .borrow_mut()
                                            .notes_store
                                            .toggle(active_page, row_num);
                                        cx.notify();
                                    }
                                }),
                            )
                            .when(done, |d| d.child("\u{E73E}")),
                    )
                    // Text or inline editor
                    .child(if is_editing && !privacy {
                        div()
                            .flex_1()
                            .min_w_0()
                            .child(self.editor.clone())
                            .into_any_element()
                    } else {
                        let label = if is_empty {
                            "+ Add task".to_string()
                        } else if privacy {
                            "\u{2022}\u{2022}\u{2022}\u{2022}\u{2022}\u{2022}\u{2022}\u{2022}\u{2022}\u{2022}".to_string()
                        } else {
                            row_text
                        };
                        let text_color = if is_empty {
                            with_alpha(colors.muted, 0.72)
                        } else if privacy || done {
                            colors.muted
                        } else {
                            colors.text
                        };
                        let txt_div = div()
                            .id(("notes-txt", idx))
                            .flex_1()
                            .min_w_0()
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .text_ellipsis()
                            .text_size(px(11.2 * t_scale))
                            .text_color(text_color)
                            .when(done && !privacy, |d| d.line_through())
                            .when(privacy && !is_empty, |d| {
                                d.tooltip(TextTooltip::factory("Hidden (Privacy Mode)", colors))
                            })
                            .when(!(privacy && !is_empty), |d| {
                                d.cursor_pointer().on_mouse_down(
                                    MouseButton::Left,
                                    cx.listener(move |this, _, _, cx| {
                                        cx.stop_propagation();
                                        this.begin_edit(
                                            EditTarget::Row(row_num),
                                            row_text_edit.clone(),
                                            cx,
                                        );
                                    }),
                                )
                            })
                            .child(label);
                        txt_div.into_any_element()
                    })
                    // Daily repeat badge
                    .when(daily && !is_editing, |d| {
                        d.child(
                            div()
                                .id(("notes-daily", idx))
                                .flex_shrink_0()
                                .font_family(FONT_ICON)
                                .text_size(px(9.2 * scale))
                                .text_color(colors.accent)
                                .cursor_pointer()
                                .tooltip(TextTooltip::factory(
                                    "Repeats daily (resets at configured hour)",
                                    colors,
                                ))
                                .on_mouse_down(
                                    MouseButton::Left,
                                    cx.listener(move |this, _, _, cx| {
                                        cx.stop_propagation();
                                        this.open_row_menu(row_num, cx);
                                    }),
                                )
                                .child("\u{E895}"),
                        )
                    }),
            );
        }

        let title_for_edit = page_title.clone();
        card_container(colors, scale)
            .id("notes-card-root")
            .track_focus(&self.clear_focus)
            .px(px(12.0 * scale))
            .pt(px(10.0 * scale))
            .pb(px(9.0 * scale))
            .gap(px(5.0 * scale))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |_, _, _, cx| dismiss_menu(&st_dismiss, cx)),
            )
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(move |_, _, _, cx| open_suite_menu(&st_menu, Vec::new(), cx)),
            )
            .on_hover(cx.listener(|this, hovered: &bool, _, cx| {
                if !*hovered && this.confirm_clear {
                    this.confirm_clear = false;
                    cx.notify();
                }
            }))
            .on_key_down(cx.listener(|this, ev: &KeyDownEvent, _, cx| {
                if this.confirm_clear && ev.keystroke.key.eq_ignore_ascii_case("escape") {
                    this.confirm_clear = false;
                    cx.notify();
                }
            }))
            // Header
            .child(
                div()
                    .w_full()
                    .min_w_0()
                    .h(px(20.0 * scale))
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap(px(4.0 * scale))
                    .child(if self.editing == Some(EditTarget::Title) {
                        div()
                            .flex_1()
                            .min_w_0()
                            .child(self.editor.clone())
                            .into_any_element()
                    } else {
                        div()
                            .id("notes-title")
                            .flex_1()
                            .min_w_0()
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .text_ellipsis()
                            .text_size(px(11.0 * t_scale))
                            .font_weight(FontWeight::BOLD)
                            .text_color(colors.primary)
                            .cursor_pointer()
                            .tooltip(TextTooltip::factory(
                                if privacy {
                                    "Hidden (Privacy Mode)"
                                } else {
                                    "Click: rename page\nRight-click: open notes.json"
                                },
                                colors,
                            ))
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(move |this, _, _, cx| {
                                    cx.stop_propagation();
                                    this.begin_edit(
                                        EditTarget::Title,
                                        title_for_edit.clone(),
                                        cx,
                                    );
                                }),
                            )
                            .on_mouse_down(
                                MouseButton::Right,
                                cx.listener(|this, _, _, cx| {
                                    cx.stop_propagation();
                                    this.open_notes_file();
                                }),
                            )
                            .child(page_title)
                            .into_any_element()
                    })
                    .child(header_tabs)
                    .child(
                        div()
                            .flex_shrink_0()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(2.0 * scale))
                            .when(has_undo, |d| {
                                d.child(
                                    icon_btn("notes-undo", "\u{E7A7}", "Undo last change", false)
                                        .on_mouse_down(
                                            MouseButton::Left,
                                            cx.listener(|this, _, _, cx| {
                                                cx.stop_propagation();
                                                let _ = this
                                                    .state
                                                    .borrow_mut()
                                                    .notes_store
                                                    .undo();
                                                cx.notify();
                                            }),
                                        ),
                                )
                            })
                            .child(
                                icon_btn("notes-open", "\u{E8E5}", "Open notes.json", false)
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(|this, _, _, cx| {
                                            cx.stop_propagation();
                                            this.open_notes_file();
                                        }),
                                    ),
                            )
                            .child(
                                icon_btn(
                                    "notes-clear",
                                    "\u{E74D}",
                                    "Clear tasks on this page",
                                    self.confirm_clear,
                                )
                                .on_mouse_down(
                                    MouseButton::Left,
                                    cx.listener(|this, _, _, cx| {
                                        cx.stop_propagation();
                                        this.confirm_clear = !this.confirm_clear;
                                        cx.notify();
                                    }),
                                ),
                            ),
                    ),
            )
            .child(div().w_full().h(px(1.0)).bg(colors.divider))
            .child(rows_col)
            .child(div().w_full().h(px(1.0)).bg(colors.divider))
            .child(if self.confirm_clear {
                let btn = |id: &'static str, label: &'static str, accent: bool| {
                    div()
                        .id(id)
                        .flex_1()
                        .h(px(20.0 * scale))
                        .rounded(px(colors.inner_radius(4.0, 6.0) * scale))
                        .bg(if accent {
                            with_alpha(colors.crit, 0.22)
                        } else {
                            colors.pill
                        })
                        .border_1()
                        .border_color(if accent {
                            with_alpha(colors.crit, 0.55)
                        } else {
                            colors.divider
                        })
                        .flex()
                        .items_center()
                        .justify_center()
                        .text_size(px(9.6 * scale))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(if accent { colors.crit } else { colors.text })
                        .cursor_pointer()
                        .child(label)
                };
                div()
                    .w_full()
                    .h(px(24.0 * scale))
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(4.0 * scale))
                    .child(btn("notes-clr-done", "COMPLETED", false).on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, _, _, cx| {
                            cx.stop_propagation();
                            let _ = this
                                .state
                                .borrow_mut()
                                .notes_store
                                .clear_completed(active_page);
                            this.confirm_clear = false;
                            cx.notify();
                        }),
                    ))
                    .child(btn("notes-clr-all", "ALL", true).on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, _, _, cx| {
                            cx.stop_propagation();
                            let _ = this
                                .state
                                .borrow_mut()
                                .notes_store
                                .clear_all(active_page);
                            this.confirm_clear = false;
                            cx.notify();
                        }),
                    ))
                    .child(btn("notes-clr-cancel", "CANCEL", false).on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, _, _, cx| {
                            cx.stop_propagation();
                            this.confirm_clear = false;
                            cx.notify();
                        }),
                    ))
                    .into_any_element()
            } else {
                div()
                    .w_full()
                    .h(px(27.0 * scale))
                    .flex()
                    .flex_col()
                    .items_center()
                    .justify_center()
                    .gap(px(1.5 * scale))
                    .text_size(px(9.5 * t_scale))
                    .line_height(px(12.0 * scale * text_scale.clamp(0.90, 1.15)))
                    .text_color(colors.muted)
                    .child(if privacy {
                        "Privacy Mode active"
                    } else {
                        "Click a row to add a task"
                    })
                    .child(if privacy {
                        "Tasks masked on screen"
                    } else {
                        "Right-click a task for options"
                    })
                    .into_any_element()
            })
    }
}

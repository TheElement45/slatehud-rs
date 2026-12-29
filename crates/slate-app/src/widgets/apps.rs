//! Apps Hub interactive widget card (live-as-you-type search, 8-slot pinned bar, 6 category tabs,
//! `Shelf`/`Classic` views, paginated 128 px PNG icon grid, secondary profile links, hidden toggle,
//! async background scan, `DesktopTidy` & `Auto-import` suite toggles). Zero `unsafe` code.

use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::Ordering;

use gpui::{
    Context, Entity, FontWeight, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent,
    ObjectFit, Render, ScrollDelta, ScrollEvent, Window, div, img, prelude::*, px,
};
use slate_core::{
    APP_MAX_FAVORITES, AppCategory, AppEntry, CardId, is_apps_folder_target, ordered_app_favorites,
};
use slate_win32::{launch_app_or_uri, open_folder, reveal_in_explorer};

use crate::menu::MenuItem;
use crate::state::{
    AppState, dismiss_menu, notify_card, open_suite_menu, reorder_app_tile,
    reset_apps_custom_order, set_card_keyboard_focus, toggle_apps_auto_import, toggle_desktop_tidy,
};
use crate::text_input::{InlineTextInput, TextInputOptions};
use crate::theme::{FONT_ICON, TextTooltip, ThemeColors, card_container, with_alpha};
use crate::widgets::{TileDragState, TileDragZone, drag_keys_match};

// Unscaled vertical layout constants for dynamic row pagination (matches render tree below).
// Base chrome = pt(11) + pb(9) + header(22) + gap(8) + search(24) + gap(8)
//             + subheader(18) + gap(6) + gap(8) + gap(6) + footer(20).
const APPS_BASE_CHROME_H: f32 = 140.0;
// Top + bottom card_container `border_1()` + footer 1 px divider (unscaled 1 px each).
const APPS_BORDER_AND_DIVIDER_H: f32 = 3.0;
// Pinned label(14) + gap(6) + pinned_rows + gap(10) + tabs(24) + gap(8).
const APPS_PINNED_TABS_OVERHEAD_H: f32 = 62.0;
const APPS_PINNED_EMPTY_H: f32 = 40.0;
const APPS_PINNED_ROW_H: f32 = 58.0;
const APPS_PINNED_ROW_GAP: f32 = 6.0;
const APPS_GRID_GAP: f32 = 6.0;
const APPS_SHELF_ROW_H: f32 = 81.5;
const APPS_CLASSIC_ROW_H: f32 = 34.0;

fn apps_pinned_tabs_chrome_h(fav_count: usize) -> f32 {
    let pin_area_h = if fav_count == 0 {
        APPS_PINNED_EMPTY_H
    } else {
        let rows = fav_count.div_ceil(4) as f32;
        rows * APPS_PINNED_ROW_H + (rows - 1.0) * APPS_PINNED_ROW_GAP
    };
    APPS_PINNED_TABS_OVERHEAD_H + pin_area_h
}

fn compute_apps_visible_rows(
    card_height: f32,
    scale: f32,
    show_pinned_and_tabs: bool,
    fav_count: usize,
    classic_view: bool,
) -> usize {
    let s = scale.max(0.01);
    let unscaled_h = card_height / s;
    let chrome_h = APPS_BASE_CHROME_H
        + (APPS_BORDER_AND_DIVIDER_H / s)
        + if show_pinned_and_tabs {
            apps_pinned_tabs_chrome_h(fav_count)
        } else {
            0.0
        };
    let grid_h = (unscaled_h - chrome_h).max(0.0);
    let row_h = if classic_view {
        APPS_CLASSIC_ROW_H
    } else {
        APPS_SHELF_ROW_H
    };
    let rows = ((grid_h + APPS_GRID_GAP) / (row_h + APPS_GRID_GAP)).floor();
    rows.max(1.0) as usize
}

fn short_app_cat_label(cat: AppCategory) -> &'static str {
    match cat {
        AppCategory::Communication => "Comm",
        AppCategory::Development => "Dev",
        AppCategory::Creative => "Creative",
        AppCategory::Utilities => "Util",
        AppCategory::System => "System",
        AppCategory::Productivity => "Prod",
    }
}

pub struct AppsCardView {
    state: Rc<RefCell<AppState>>,
    active_category: AppCategory,
    page: usize,
    show_hidden: bool,
    classic_view: bool,
    search_query: String,
    search_input: Entity<InlineTextInput>,
    drag: Option<TileDragState>,
}

impl AppsCardView {
    pub fn new(state: Rc<RefCell<AppState>>, cx: &mut Context<Self>) -> Self {
        let (colors, scale) = {
            let st = state.borrow();
            (st.colors(), st.ui_scale())
        };
        let search_input = cx.new(|cx| {
            InlineTextInput::new(
                "apps-search-input",
                "Search apps...",
                TextInputOptions {
                    show_clear_button: true,
                    clear_on_right_click: true,
                    height_px: 24.0,
                    font_px: 11.5,
                    leading_search_icon: true,
                },
                colors,
                scale,
                cx,
            )
        });

        let st_focus = Rc::clone(&state);
        let view_chg = cx.entity().downgrade();
        search_input.update(cx, |inp, _| {
            inp.set_callbacks(
                Some(Rc::new(move |query, cx| {
                    let _ = view_chg.update(cx, |v, cx| {
                        v.search_query = query;
                        v.page = 0;
                        v.drag = None;
                        cx.notify();
                    });
                })),
                None,
                Some(Rc::new(move |_window, _cx| {
                    // Esc restores WS_EX_NOACTIVATE cleanly (handled by InlineTextInput blur hook).
                })),
                Some(Rc::new(move |focused, _cx| {
                    set_card_keyboard_focus(&st_focus, CardId::Apps, focused);
                })),
            );
        });

        Self {
            state,
            active_category: AppCategory::Communication,
            page: 0,
            show_hidden: false,
            classic_view: false,
            search_query: String::new(),
            search_input,
            drag: None,
        }
    }

    /// Defensively clears any active/pending pointer drag (called on `AppsScanned` refreshes).
    pub fn clear_drag(&mut self) {
        self.drag = None;
    }

    fn cancel_drag_and_notify(&mut self, cx: &mut Context<Self>) {
        if let Some(drag) = self.drag.take()
            && drag.active
        {
            cx.notify();
        }
    }

    fn begin_tile_drag(
        &mut self,
        zone: TileDragZone,
        key: String,
        ev: &MouseDownEvent,
        cx: &mut Context<Self>,
    ) {
        dismiss_menu(&self.state, cx);
        self.drag = Some(TileDragState::new(zone, key, ev.position));
    }

    fn handle_tile_mouse_move(
        &mut self,
        ev: &MouseMoveEvent,
        zone: TileDragZone,
        key: &str,
        cx: &mut Context<Self>,
    ) {
        let Some(drag) = self.drag.as_mut() else {
            return;
        };
        cx.stop_propagation();
        if ev.pressed_button != Some(MouseButton::Left) {
            let was_active = drag.active;
            self.drag = None;
            if was_active {
                cx.notify();
            }
            return;
        }
        drag.last_tile_move_pos = Some(ev.position);
        let mut changed = false;
        if !drag.active && drag.crossed_threshold(ev.position) {
            drag.active = true;
            changed = true;
        }
        if drag.active {
            let next_hover = if drag.zone == zone && !drag_keys_match(&drag.source_key, key, false)
            {
                Some(key.to_string())
            } else {
                None
            };
            if drag.hover_target_key != next_hover {
                drag.hover_target_key = next_hover;
                changed = true;
            }
        }
        if changed {
            cx.notify();
        }
    }

    fn handle_card_mouse_move(&mut self, ev: &MouseMoveEvent, cx: &mut Context<Self>) {
        let Some(drag) = self.drag.as_mut() else {
            return;
        };
        if ev.pressed_button != Some(MouseButton::Left) {
            let was_active = drag.active;
            self.drag = None;
            if was_active {
                cx.notify();
            }
            return;
        }
        let mut changed = false;
        if !drag.active && drag.crossed_threshold(ev.position) {
            drag.active = true;
            changed = true;
        }
        if drag.last_tile_move_pos == Some(ev.position) {
            drag.last_tile_move_pos = None;
        } else {
            drag.last_tile_move_pos = None;
            if drag.hover_target_key.take().is_some() {
                changed = true;
            }
        }
        if changed {
            cx.notify();
        }
    }

    fn handle_tile_mouse_up(
        &mut self,
        zone: TileDragZone,
        key: &str,
        launch_path: &Path,
        visible_keys: &Rc<Vec<String>>,
        cx: &mut Context<Self>,
    ) {
        cx.stop_propagation();
        let Some(drag) = self.drag.take() else {
            return;
        };
        if drag.active {
            cx.notify();
            if drag.zone == zone && !drag_keys_match(&drag.source_key, key, false) {
                let st = Rc::clone(&self.state);
                let visible = (**visible_keys).clone();
                let from = drag.source_key;
                let to = key.to_string();
                let is_pinned = zone == TileDragZone::Pinned;
                cx.defer(move |cx| {
                    reorder_app_tile(&st, cx, is_pinned, &visible, &from, &to);
                });
            }
        } else if drag.zone == zone && drag_keys_match(&drag.source_key, key, false) {
            let _ = launch_app_or_uri(&launch_path.to_string_lossy(), None, None);
        }
    }

    fn open_card_menu(&self, cx: &mut gpui::App) {
        let (tidy, auto_imp, has_custom_order) = {
            let st = self.state.borrow();
            (
                st.cfg.desktop_tidy,
                st.cfg.apps_auto_import,
                !st.apps_custom_order.is_empty(),
            )
        };
        let on_off = |b: bool| if b { "On" } else { "Off" };
        let st_tidy = Rc::clone(&self.state);
        let st_imp = Rc::clone(&self.state);
        let mut extras = vec![
            MenuItem::action(
                format!("Tidy desktop: {}", on_off(tidy)),
                tidy,
                move |cx| toggle_desktop_tidy(&st_tidy, cx),
            ),
            MenuItem::action(
                format!("Auto-import shortcuts: {}", on_off(auto_imp)),
                auto_imp,
                move |cx| toggle_apps_auto_import(&st_imp, cx),
            ),
        ];
        if has_custom_order {
            let st_reset = Rc::clone(&self.state);
            extras.push(MenuItem::action(
                "Reset custom tile order",
                false,
                move |cx| reset_apps_custom_order(&st_reset, cx),
            ));
        }
        open_suite_menu(&self.state, extras, cx);
    }

    fn open_tile_menu(&self, entry: AppEntry, cx: &mut gpui::App) {
        let (colors, scale, menu, fav_count, fav_pos) = {
            let st = self.state.borrow();
            let favs = ordered_app_favorites(&st.apps_catalog.apps);
            let pos = favs.iter().position(|e| e.key == entry.key);
            (st.colors(), st.ui_scale(), st.menu.clone(), favs.len(), pos)
        };

        let mut items = Vec::new();
        if entry.hidden {
            let st = Rc::clone(&self.state);
            let key = entry.key.clone();
            items.push(MenuItem::action("Restore app", false, move |cx| {
                st.borrow_mut().update_app_hidden(&key, false);
                notify_card(&st, CardId::Apps, cx);
            }));
            if entry.is_manual {
                items.push(MenuItem::separator());
                let st_rm = Rc::clone(&self.state);
                let key_rm = entry.key.clone();
                items.push(MenuItem::action("Remove app", false, move |cx| {
                    let st_d = Rc::clone(&st_rm);
                    let key_d = key_rm.clone();
                    cx.defer(move |cx| {
                        st_d.borrow_mut().remove_manual_app(&key_d);
                        notify_card(&st_d, CardId::Apps, cx);
                    });
                }));
            }
            menu.open(items, colors, scale, cx);
            return;
        }

        // Pin / Unpin (max 8)
        {
            let st = Rc::clone(&self.state);
            let key = entry.key.clone();
            let is_fav = entry.favorite;
            let can_pin = is_fav || fav_count < APP_MAX_FAVORITES;
            let label = if is_fav {
                "Unpin from top".to_string()
            } else if can_pin {
                format!("Pin to top ({fav_count}/{APP_MAX_FAVORITES})")
            } else {
                format!("Pinned full ({APP_MAX_FAVORITES}/{APP_MAX_FAVORITES})")
            };
            items.push(MenuItem::action(label, is_fav, move |cx| {
                if !can_pin && !is_fav {
                    return;
                }
                st.borrow_mut().toggle_app_favorite(&key);
                notify_card(&st, CardId::Apps, cx);
            }));
        }

        // Open shortcut location (omitted for virtual shell:AppsFolder\ Store/MSIX entries)
        if !is_apps_folder_target(&entry.path.to_string_lossy()) {
            let p = entry.path.clone();
            items.push(MenuItem::action("Open shortcut location", false, move |_| {
                let _ = reveal_in_explorer(&p);
            }));
        }

        // Optional secondary link
        if let Some(sec_path) = entry.secondary_path.clone() {
            let sec_label = if entry.secondary_label.is_empty() {
                "Open secondary profile".to_string()
            } else {
                format!("Open {}", entry.secondary_label)
            };
            items.push(MenuItem::action(sec_label, false, move |_| {
                let _ = launch_app_or_uri(&sec_path.to_string_lossy(), None, None);
            }));
        }

        items.push(MenuItem::separator());

        // 6 category moves
        for &cat in AppCategory::ALL {
            let st = Rc::clone(&self.state);
            let key = entry.key.clone();
            items.push(MenuItem::action(
                format!("Move to {}", cat.as_str()),
                entry.category == cat,
                move |cx| {
                    st.borrow_mut().update_app_category(&key, cat);
                    notify_card(&st, CardId::Apps, cx);
                },
            ));
        }

        if let Some(pos) = fav_pos {
            items.push(MenuItem::separator());
            if pos > 0 {
                let st = Rc::clone(&self.state);
                let key = entry.key.clone();
                items.push(MenuItem::action("Move favorite left", false, move |cx| {
                    st.borrow_mut().move_app_favorite(&key, -1);
                    notify_card(&st, CardId::Apps, cx);
                }));
            }
            if pos + 1 < fav_count {
                let st = Rc::clone(&self.state);
                let key = entry.key.clone();
                items.push(MenuItem::action("Move favorite right", false, move |cx| {
                    st.borrow_mut().move_app_favorite(&key, 1);
                    notify_card(&st, CardId::Apps, cx);
                }));
            }
        }

        items.push(MenuItem::separator());
        {
            let st = Rc::clone(&self.state);
            let key = entry.key.clone();
            items.push(MenuItem::action("Hide app", false, move |cx| {
                st.borrow_mut().update_app_hidden(&key, true);
                notify_card(&st, CardId::Apps, cx);
            }));
        }
        if entry.is_manual {
            let st_rm = Rc::clone(&self.state);
            let key_rm = entry.key.clone();
            items.push(MenuItem::action("Remove app", false, move |cx| {
                let st_d = Rc::clone(&st_rm);
                let key_d = key_rm.clone();
                cx.defer(move |cx| {
                    st_d.borrow_mut().remove_manual_app(&key_d);
                    notify_card(&st_d, CardId::Apps, cx);
                });
            }));
        }

        menu.open(items, colors, scale, cx);
    }
}

fn app_icon(
    path: Option<PathBuf>,
    label: &str,
    size_px: f32,
    colors: ThemeColors,
    scale: f32,
) -> impl IntoElement {
    let initial = label
        .chars()
        .next()
        .map(|c| c.to_uppercase().to_string())
        .unwrap_or_else(|| "?".to_string());
    let radius = colors.inner_radius((size_px * 0.16).clamp(4.0, 8.0), 10.0);
    let fallback = move || {
        div()
            .size_full()
            .rounded(px(radius * scale))
            .bg(colors.pill)
            .flex()
            .items_center()
            .justify_center()
            .text_size(px((size_px * 0.42) * scale))
            .font_weight(FontWeight::BOLD)
            .text_color(colors.muted)
            .child(initial.clone())
            .into_any_element()
    };

    div()
        .flex_shrink_0()
        .w(px(size_px * scale))
        .h(px(size_px * scale))
        .rounded(px(radius * scale))
        .overflow_hidden()
        .flex()
        .items_center()
        .justify_center()
        .child(match path.filter(|p| p.is_file()) {
            Some(p) => img(p)
                .size_full()
                .object_fit(ObjectFit::Contain)
                .with_fallback(fallback)
                .into_any_element(),
            None => fallback(),
        })
}

impl Render for AppsCardView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let (colors, scale, text_scale, card_height, apps, apps_folder, scanning, add_dialog_open) = {
            let st = self.state.borrow();
            (
                st.colors(),
                st.ui_scale(),
                st.text_scale(),
                st.layout_plan.rect(CardId::Apps).height,
                st.apps_catalog.apps.clone(),
                st.apps_catalog.shortcut_folder.clone(),
                st.apps_scanning,
                st.app_dialog_open.load(Ordering::Acquire),
            )
        };
        let t_scale = scale * text_scale;
        let lh_scale = scale * text_scale.clamp(0.90, 1.15);

        self.search_input.update(cx, |inp, _| {
            inp.set_theme(colors, scale);
            inp.set_text_scale(text_scale);
        });

        let query_lower = self.search_query.trim().to_lowercase();
        let searching = !query_lower.is_empty();

        let visible_total = apps.iter().filter(|a| !a.hidden).count();
        let hidden_total = apps.iter().filter(|a| a.hidden).count();

        let favs: Vec<AppEntry> = ordered_app_favorites(&apps)
            .into_iter()
            .cloned()
            .collect();

        let filtered: Vec<AppEntry> = apps
            .iter()
            .filter(|a| {
                if self.show_hidden {
                    if !a.hidden {
                        return false;
                    }
                } else if a.hidden {
                    return false;
                }
                if searching {
                    a.label.to_lowercase().contains(&query_lower)
                        || a.name.to_lowercase().contains(&query_lower)
                } else if self.show_hidden {
                    true
                } else {
                    a.category == self.active_category
                }
            })
            .cloned()
            .collect();

        let show_pinned = !searching && !self.show_hidden;
        let cols = if self.classic_view { 2usize } else { 4usize };
        let rows = compute_apps_visible_rows(
            card_height,
            scale,
            show_pinned,
            favs.len(),
            self.classic_view,
        );
        let page_size = rows * cols;

        let page_count = filtered.len().div_ceil(page_size).max(1);
        if self.page >= page_count {
            self.page = page_count - 1;
        }
        let start = self.page * page_size;
        let end = (start + page_size).min(filtered.len());
        let page_items = &filtered[start..end];

        let drag_active = self.drag.as_ref().is_some_and(|d| d.active);
        let pinned_keys: Rc<Vec<String>> = Rc::new(favs.iter().map(|a| a.key.clone()).collect());
        let grid_keys: Rc<Vec<String>> = Rc::new(filtered.iter().map(|a| a.key.clone()).collect());
        let can_drag_grid = !self.show_hidden;

        let st_dismiss = Rc::clone(&self.state);
        let st_add = Rc::clone(&self.state);
        let st_scan = Rc::clone(&self.state);
        let folder_for_open = apps_folder.clone();

        let header_count = if self.show_hidden {
            hidden_total
        } else {
            visible_total
        };

        let icon_btn = |id: &'static str, glyph: &'static str, active: bool, tip: &'static str| {
            div()
                .id(id)
                .w(px(16.0 * scale))
                .h(px(16.0 * scale))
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

        // Pinned 4×2 grid (max 8, borderless 46 px icons with subtle hover highlight)
        let mut pinned_grid = div()
            .w_full()
            .flex()
            .flex_col()
            .gap(px(APPS_PINNED_ROW_GAP * scale));
        if favs.is_empty() {
            pinned_grid = pinned_grid.child(
                div()
                    .w_full()
                    .h(px(APPS_PINNED_EMPTY_H * scale))
                    .flex()
                    .items_center()
                    .text_size(px(10.2 * scale))
                    .text_color(colors.muted)
                    .child("Right-click any app to pin"),
            );
        } else {
            let pin_rows = favs.len().div_ceil(4);
            for r in 0..pin_rows {
                let mut row_div = div()
                    .w_full()
                    .h(px(APPS_PINNED_ROW_H * scale))
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(APPS_GRID_GAP * scale));
                for c in 0..4 {
                    let idx = r * 4 + c;
                    if let Some(fav) = favs.get(idx) {
                        let p_launch = fav.path.clone();
                        let entry_menu = fav.clone();
                        let label = fav.label.clone();
                        let key_down = fav.key.clone();
                        let key_move = fav.key.clone();
                        let key_up = fav.key.clone();
                        let vis_keys = Rc::clone(&pinned_keys);
                        let is_source = self
                            .drag
                            .as_ref()
                            .is_some_and(|d| d.is_source(TileDragZone::Pinned, &fav.key, false));
                        let is_target = self.drag.as_ref().is_some_and(|d| {
                            d.is_drop_target(TileDragZone::Pinned, &fav.key, false)
                        });
                        row_div = row_div.child(
                            div()
                                .id(("app-pin", idx))
                                .flex_1()
                                .min_w_0()
                                .h_full()
                                .rounded(px(colors.inner_radius(8.0, 12.0) * scale))
                                .border_1()
                                .border_color(if is_target {
                                    colors.accent
                                } else if is_source {
                                    colors.divider
                                } else {
                                    gpui::Hsla::transparent_black()
                                })
                                .when(is_target, |d| d.bg(with_alpha(colors.accent, 0.18)))
                                .when(is_source, |d| d.opacity(0.42))
                                .flex()
                                .items_center()
                                .justify_center()
                                .when(drag_active, |d| d.cursor_grabbing())
                                .when(!drag_active, |d| {
                                    d.cursor_pointer()
                                        .hover(move |s| s.bg(colors.tile_hover_surface()))
                                        .tooltip(TextTooltip::factory(label, colors))
                                })
                                .on_mouse_down(
                                    MouseButton::Left,
                                    cx.listener(move |this, ev: &MouseDownEvent, _, cx| {
                                        cx.stop_propagation();
                                        this.begin_tile_drag(
                                            TileDragZone::Pinned,
                                            key_down.clone(),
                                            ev,
                                            cx,
                                        );
                                    }),
                                )
                                .on_mouse_move(cx.listener(move |this, ev: &MouseMoveEvent, _, cx| {
                                    this.handle_tile_mouse_move(
                                        ev,
                                        TileDragZone::Pinned,
                                        &key_move,
                                        cx,
                                    );
                                }))
                                .on_mouse_up(
                                    MouseButton::Left,
                                    cx.listener(move |this, _ev: &MouseUpEvent, _, cx| {
                                        this.handle_tile_mouse_up(
                                            TileDragZone::Pinned,
                                            &key_up,
                                            &p_launch,
                                            &vis_keys,
                                            cx,
                                        );
                                    }),
                                )
                                .on_mouse_down(
                                    MouseButton::Right,
                                    cx.listener(move |this, _, _, cx| {
                                        cx.stop_propagation();
                                        this.cancel_drag_and_notify(cx);
                                        this.open_tile_menu(entry_menu.clone(), cx);
                                    }),
                                )
                                .child(app_icon(
                                    fav.icon_path.clone(),
                                    &fav.label,
                                    46.0,
                                    colors,
                                    scale,
                                )),
                        );
                    } else {
                        row_div = row_div.child(div().flex_1().min_w_0());
                    }
                }
                pinned_grid = pinned_grid.child(row_div);
            }
        }

        // Minimal text category tabs with sharp bottom accent underline
        let mut cat_tabs = div()
            .w_full()
            .h(px(24.0 * scale))
            .flex()
            .flex_row()
            .items_end()
            .border_b_1()
            .border_color(colors.divider)
            .gap(px(1.0 * scale));
        for (idx, &cat) in AppCategory::ALL.iter().enumerate() {
            let active = !searching && !self.show_hidden && self.active_category == cat;
            cat_tabs = cat_tabs.child(
                div()
                    .id(("app-cat", idx))
                    .flex_1()
                    .min_w_0()
                    .h_full()
                    .pb(px(2.0 * scale))
                    .border_b_2()
                    .border_color(if active {
                        colors.accent
                    } else {
                        gpui::Hsla::transparent_black()
                    })
                    .flex()
                    .items_center()
                    .justify_center()
                    .whitespace_nowrap()
                    .text_size(px(10.7 * scale * text_scale.clamp(0.90, 1.10)))
                    .font_weight(if active {
                        FontWeight::BOLD
                    } else {
                        FontWeight::MEDIUM
                    })
                    .text_color(if active { colors.primary } else { colors.muted })
                    .cursor_pointer()
                    .hover(move |s| {
                        if !active {
                            s.text_color(colors.text)
                        } else {
                            s
                        }
                    })
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, _, _, cx| {
                            cx.stop_propagation();
                            this.show_hidden = false;
                            this.active_category = cat;
                            this.page = 0;
                            this.drag = None;
                            cx.notify();
                        }),
                    )
                    .child(short_app_cat_label(cat)),
            );
        }

        // Paginated grid (Shelf = 4 cols × 2 rows of borderless 46 px icons; Classic = 2 cols)
        let mut grid = div()
            .id("apps-grid")
            .w_full()
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .gap(px(APPS_GRID_GAP * scale))
            .on_scroll(cx.listener(move |this, ev: &ScrollEvent, _, cx| {
                let dy = match ev.delta {
                    ScrollDelta::Lines(p) => p.y,
                    ScrollDelta::Pixels(p) => p.y.as_f32(),
                };
                if dy.abs() < 0.01 || page_count <= 1 {
                    return;
                }
                cx.stop_propagation();
                if dy < 0.0 && this.page + 1 < page_count {
                    this.page += 1;
                    this.drag = None;
                    cx.notify();
                } else if dy > 0.0 && this.page > 0 {
                    this.page -= 1;
                    this.drag = None;
                    cx.notify();
                }
            }));

        if page_items.is_empty() {
            grid = grid.justify_center().items_center().child(
                div()
                    .text_size(px(10.8 * scale))
                    .text_color(colors.muted)
                    .child(if scanning {
                        "Scanning apps..."
                    } else if searching {
                        "No matching apps"
                    } else if self.show_hidden {
                        "No hidden apps"
                    } else {
                        "No apps in this category"
                    }),
            );
        } else {
            let single_row_h = if self.classic_view {
                APPS_CLASSIC_ROW_H + 4.0
            } else {
                APPS_SHELF_ROW_H + 8.0
            };
            for r in 0..rows {
                let mut row_div = div()
                    .w_full()
                    .flex()
                    .flex_row()
                    .gap(px(APPS_GRID_GAP * scale));
                if rows == 1 {
                    row_div = row_div.h(px(single_row_h * scale)).flex_none();
                } else {
                    row_div = row_div.flex_1().min_h_0();
                }
                for c in 0..cols {
                    let slot = r * cols + c;
                    if let Some(entry) = page_items.get(slot) {
                        let launch_p = entry.path.clone();
                        let sec_p = entry.secondary_path.clone();
                        let sec_lbl = entry.secondary_label.clone();
                        let entry_menu = entry.clone();
                        let key_down = entry.key.clone();
                        let key_move = entry.key.clone();
                        let key_up = entry.key.clone();
                        let vis_keys = Rc::clone(&grid_keys);
                        let is_source = can_drag_grid
                            && self
                                .drag
                                .as_ref()
                                .is_some_and(|d| d.is_source(TileDragZone::Grid, &entry.key, false));
                        let is_target = can_drag_grid
                            && self.drag.as_ref().is_some_and(|d| {
                                d.is_drop_target(TileDragZone::Grid, &entry.key, false)
                            });
                        let tip = if !entry.secondary_label.is_empty() {
                            format!("{}\nSecondary: {}", entry.label, entry.secondary_label)
                        } else {
                            entry.label.clone()
                        };

                        if self.classic_view {
                            let mut tile = div()
                                .id(("app-tile-c", slot))
                                .flex_1()
                                .min_w_0()
                                .h_full()
                                .px(px(7.0 * scale))
                                .rounded(px(colors.inner_radius(6.0, 10.0) * scale))
                                .bg(if is_target {
                                    with_alpha(colors.accent, 0.18)
                                } else {
                                    colors.tile_surface(false)
                                })
                                .border_1()
                                .border_color(if is_target {
                                    colors.accent
                                } else {
                                    colors.divider
                                })
                                .when(is_source, |d| d.opacity(0.42))
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(7.0 * scale))
                                .when(drag_active, |d| d.cursor_grabbing())
                                .when(!drag_active, |d| {
                                    d.cursor_pointer()
                                        .hover(move |s| {
                                            s.bg(colors.tile_hover_surface())
                                                .border_color(colors.accent)
                                        })
                                        .tooltip(TextTooltip::factory(tip, colors))
                                });
                            if can_drag_grid {
                                tile = tile
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(move |this, ev: &MouseDownEvent, _, cx| {
                                            cx.stop_propagation();
                                            this.begin_tile_drag(
                                                TileDragZone::Grid,
                                                key_down.clone(),
                                                ev,
                                                cx,
                                            );
                                        }),
                                    )
                                    .on_mouse_move(cx.listener(
                                        move |this, ev: &MouseMoveEvent, _, cx| {
                                            this.handle_tile_mouse_move(
                                                ev,
                                                TileDragZone::Grid,
                                                &key_move,
                                                cx,
                                            );
                                        },
                                    ))
                                    .on_mouse_up(
                                        MouseButton::Left,
                                        cx.listener(move |this, _ev: &MouseUpEvent, _, cx| {
                                            this.handle_tile_mouse_up(
                                                TileDragZone::Grid,
                                                &key_up,
                                                &launch_p,
                                                &vis_keys,
                                                cx,
                                            );
                                        }),
                                    );
                            } else {
                                tile = tile.on_mouse_down(
                                    MouseButton::Left,
                                    cx.listener(move |this, _, _, cx| {
                                        cx.stop_propagation();
                                        this.drag = None;
                                        dismiss_menu(&this.state, cx);
                                        let _ = launch_app_or_uri(
                                            &launch_p.to_string_lossy(),
                                            None,
                                            None,
                                        );
                                    }),
                                );
                            }
                            row_div = row_div.child(
                                tile.on_mouse_down(
                                    MouseButton::Right,
                                    cx.listener(move |this, _, _, cx| {
                                        cx.stop_propagation();
                                        this.cancel_drag_and_notify(cx);
                                        this.open_tile_menu(entry_menu.clone(), cx);
                                    }),
                                )
                                .child(app_icon(
                                    entry.icon_path.clone(),
                                    &entry.label,
                                    22.0,
                                    colors,
                                    scale,
                                ))
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .overflow_hidden()
                                        .whitespace_nowrap()
                                        .text_ellipsis()
                                        .text_size(px(11.0 * t_scale))
                                        .text_color(colors.text)
                                        .child(entry.label.clone()),
                                )
                                .when_some(sec_p, |d, sp| {
                                    d.child(
                                        div()
                                            .id(("app-sec-c", slot))
                                            .flex_shrink_0()
                                            .w(px(15.0 * scale))
                                            .h(px(15.0 * scale))
                                            .rounded(px(colors.inner_radius(3.0, 5.0) * scale))
                                            .flex()
                                            .items_center()
                                            .justify_center()
                                            .text_size(px(10.0 * scale))
                                            .text_color(colors.accent)
                                            .when(!drag_active, |b| {
                                                b.tooltip(TextTooltip::factory(
                                                    format!("Open {sec_lbl}"),
                                                    colors,
                                                ))
                                            })
                                            .on_mouse_down(
                                                MouseButton::Left,
                                                cx.listener(move |this, _, _, cx| {
                                                    cx.stop_propagation();
                                                    this.drag = None;
                                                    dismiss_menu(&this.state, cx);
                                                    let _ = launch_app_or_uri(
                                                        &sp.to_string_lossy(),
                                                        None,
                                                        None,
                                                    );
                                                }),
                                            )
                                            .child("\u{25BE}"),
                                    )
                                }),
                            );
                        } else {
                            let mut tile = div()
                                .id(("app-tile-s", slot))
                                .relative()
                                .flex_1()
                                .min_w_0()
                                .h_full()
                                .px(px(3.0 * scale))
                                .pt(px(2.5 * scale))
                                .pb(px(1.0 * scale))
                                .rounded(px(colors.inner_radius(8.0, 12.0) * scale))
                                .border_1()
                                .border_color(if is_target {
                                    colors.accent
                                } else if is_source {
                                    colors.divider
                                } else {
                                    gpui::Hsla::transparent_black()
                                })
                                .when(is_target, |d| d.bg(with_alpha(colors.accent, 0.18)))
                                .when(is_source, |d| d.opacity(0.42))
                                .flex()
                                .flex_col()
                                .items_center()
                                .justify_start()
                                .gap(px(3.0 * scale))
                                .when(drag_active, |d| d.cursor_grabbing())
                                .when(!drag_active, |d| {
                                    d.cursor_pointer()
                                        .hover(move |s| s.bg(colors.tile_hover_surface()))
                                        .tooltip(TextTooltip::factory(tip, colors))
                                });
                            if can_drag_grid {
                                tile = tile
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(move |this, ev: &MouseDownEvent, _, cx| {
                                            cx.stop_propagation();
                                            this.begin_tile_drag(
                                                TileDragZone::Grid,
                                                key_down.clone(),
                                                ev,
                                                cx,
                                            );
                                        }),
                                    )
                                    .on_mouse_move(cx.listener(
                                        move |this, ev: &MouseMoveEvent, _, cx| {
                                            this.handle_tile_mouse_move(
                                                ev,
                                                TileDragZone::Grid,
                                                &key_move,
                                                cx,
                                            );
                                        },
                                    ))
                                    .on_mouse_up(
                                        MouseButton::Left,
                                        cx.listener(move |this, _ev: &MouseUpEvent, _, cx| {
                                            this.handle_tile_mouse_up(
                                                TileDragZone::Grid,
                                                &key_up,
                                                &launch_p,
                                                &vis_keys,
                                                cx,
                                            );
                                        }),
                                    );
                            } else {
                                tile = tile.on_mouse_down(
                                    MouseButton::Left,
                                    cx.listener(move |this, _, _, cx| {
                                        cx.stop_propagation();
                                        this.drag = None;
                                        dismiss_menu(&this.state, cx);
                                        let _ = launch_app_or_uri(
                                            &launch_p.to_string_lossy(),
                                            None,
                                            None,
                                        );
                                    }),
                                );
                            }
                            row_div = row_div.child(
                                tile.on_mouse_down(
                                    MouseButton::Right,
                                    cx.listener(move |this, _, _, cx| {
                                        cx.stop_propagation();
                                        this.cancel_drag_and_notify(cx);
                                        this.open_tile_menu(entry_menu.clone(), cx);
                                    }),
                                )
                                .child(app_icon(
                                    entry.icon_path.clone(),
                                    &entry.label,
                                    46.0,
                                    colors,
                                    scale,
                                ))
                                .child(
                                    div()
                                        .w_full()
                                        .text_center()
                                        .whitespace_normal()
                                        .text_ellipsis()
                                        .line_clamp(2)
                                        .text_size(px(10.5 * t_scale))
                                        .line_height(px(13.0 * lh_scale))
                                        .text_color(colors.text)
                                        .child(entry.label.clone()),
                                )
                                .when_some(sec_p, |d, sp| {
                                    d.child(
                                        div()
                                            .id(("app-sec-s", slot))
                                            .absolute()
                                            .top(px(3.0 * scale))
                                            .right(px(3.0 * scale))
                                            .w(px(14.0 * scale))
                                            .h(px(14.0 * scale))
                                            .rounded(px(colors.inner_radius(4.0, 6.0) * scale))
                                            .bg(with_alpha(colors.input_fill, 0.9))
                                            .border_1()
                                            .border_color(colors.divider)
                                            .flex()
                                            .items_center()
                                            .justify_center()
                                            .text_size(px(9.5 * scale))
                                            .text_color(colors.accent)
                                            .when(!drag_active, |b| {
                                                b.tooltip(TextTooltip::factory(
                                                    format!("Open {sec_lbl}"),
                                                    colors,
                                                ))
                                            })
                                            .on_mouse_down(
                                                MouseButton::Left,
                                                cx.listener(move |this, _, _, cx| {
                                                    cx.stop_propagation();
                                                    this.drag = None;
                                                    dismiss_menu(&this.state, cx);
                                                    let _ = launch_app_or_uri(
                                                        &sp.to_string_lossy(),
                                                        None,
                                                        None,
                                                    );
                                                }),
                                            )
                                            .child("\u{25BE}"),
                                    )
                                }),
                            );
                        }
                    } else {
                        row_div = row_div.child(div().flex_1().min_w_0());
                    }
                }
                grid = grid.child(row_div);
            }
        }

        let section_label = if self.show_hidden {
            "Hidden apps"
        } else if searching {
            "Search results"
        } else {
            self.active_category.as_str()
        };
        let cur_page = self.page;
        card_container(colors, scale)
            .px(px(12.0 * scale))
            .pt(px(11.0 * scale))
            .pb(px(9.0 * scale))
            .gap(px(0.0))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, _, _, cx| {
                    this.cancel_drag_and_notify(cx);
                    dismiss_menu(&st_dismiss, cx);
                }),
            )
            .on_mouse_move(cx.listener(|this, ev: &MouseMoveEvent, _, cx| {
                this.handle_card_mouse_move(ev, cx);
            }))
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| {
                    this.cancel_drag_and_notify(cx);
                }),
            )
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(|this, _, _, cx| {
                    this.cancel_drag_and_notify(cx);
                    this.open_card_menu(cx);
                }),
            )
            // Header
            .child(
                div()
                    .w_full()
                    .h(px(22.0 * scale))
                    .mb(px(8.0 * scale))
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(5.0 * scale))
                            .child(
                                div()
                                    .text_size(px(11.0 * t_scale))
                                    .font_weight(FontWeight::BOLD)
                                    .text_color(colors.primary)
                                    .child("APPS"),
                            )
                            .child(
                                div()
                                    .text_size(px(10.2 * scale))
                                    .text_color(colors.muted)
                                    .child(format!("{header_count}")),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(4.0 * scale))
                            .child(
                                icon_btn(
                                    "apps-hidden-toggle",
                                    if self.show_hidden {
                                        "\u{ED1A}"
                                    } else {
                                        "\u{E7B3}"
                                    },
                                    self.show_hidden,
                                    if self.show_hidden {
                                        "Show visible apps"
                                    } else {
                                        "Show hidden apps"
                                    },
                                )
                                .on_mouse_down(
                                    MouseButton::Left,
                                    cx.listener(|this, _, _, cx| {
                                        cx.stop_propagation();
                                        this.show_hidden = !this.show_hidden;
                                        this.page = 0;
                                        this.drag = None;
                                        cx.notify();
                                    }),
                                ),
                            )
                            .child(
                                icon_btn(
                                    "apps-style-toggle",
                                    if self.classic_view {
                                        "\u{E80A}"
                                    } else {
                                        "\u{E8FD}"
                                    },
                                    false,
                                    if self.classic_view {
                                        "Switch to Shelf grid"
                                    } else {
                                        "Switch to Classic list"
                                    },
                                )
                                .on_mouse_down(
                                    MouseButton::Left,
                                    cx.listener(|this, _, _, cx| {
                                        cx.stop_propagation();
                                        this.classic_view = !this.classic_view;
                                        this.drag = None;
                                        cx.notify();
                                    }),
                                ),
                            )
                            .child(
                                div()
                                    .id("apps-add-btn")
                                    .px(px(6.0 * scale))
                                    .h(px(16.0 * scale))
                                    .rounded(px(colors.inner_radius(4.0, 6.0) * scale))
                                    .bg(colors.pill)
                                    .border_1()
                                    .border_color(if add_dialog_open {
                                        colors.accent
                                    } else {
                                        colors.divider
                                    })
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .text_size(px(9.5 * scale))
                                    .font_weight(FontWeight::BOLD)
                                    .text_color(if add_dialog_open {
                                        colors.accent
                                    } else {
                                        colors.secondary
                                    })
                                    .cursor_pointer()
                                    .hover(move |s| {
                                        s.bg(colors.tile_hover_surface())
                                            .border_color(colors.accent)
                                    })
                                    .tooltip(TextTooltip::factory(
                                        "Add an app (.exe, .lnk, .url)",
                                        colors,
                                    ))
                                    .on_mouse_down(MouseButton::Left, move |_, _, cx| {
                                        cx.stop_propagation();
                                        if st_add.borrow().spawn_pick_app() {
                                            notify_card(&st_add, CardId::Apps, cx);
                                        }
                                    })
                                    .child(if add_dialog_open { "..." } else { "+ Add" }),
                            )
                            .child(
                                div()
                                    .id("apps-refresh-btn")
                                    .px(px(6.0 * scale))
                                    .h(px(16.0 * scale))
                                    .rounded(px(colors.inner_radius(4.0, 6.0) * scale))
                                    .bg(colors.pill)
                                    .border_1()
                                    .border_color(if scanning {
                                        colors.accent
                                    } else {
                                        colors.divider
                                    })
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .text_size(px(9.5 * scale))
                                    .font_weight(FontWeight::BOLD)
                                    .text_color(if scanning {
                                        colors.accent
                                    } else {
                                        colors.secondary
                                    })
                                    .cursor_pointer()
                                    .hover(move |s| {
                                        s.bg(colors.tile_hover_surface())
                                            .border_color(colors.accent)
                                    })
                                    .on_mouse_down(MouseButton::Left, move |_, _, cx| {
                                        cx.stop_propagation();
                                        st_scan.borrow_mut().spawn_apps_scan();
                                        notify_card(&st_scan, CardId::Apps, cx);
                                    })
                                    .child(if scanning { "SCANNING" } else { "REFRESH" }),
                            ),
                    ),
            )
            // Live search box
            .child(
                div()
                    .w_full()
                    .mb(px(8.0 * scale))
                    .child(self.search_input.clone()),
            )
            // Pinned 4×2 section
            .when(show_pinned, |d| {
                d.child(
                    div()
                        .w_full()
                        .mb(px(10.0 * scale))
                        .flex()
                        .flex_col()
                        .gap(px(6.0 * scale))
                        .child(
                            div()
                                .w_full()
                                .h(px(14.0 * scale))
                                .flex()
                                .flex_row()
                                .items_center()
                                .justify_between()
                                .text_size(px(9.9 * t_scale))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(colors.muted)
                                .child("PINNED")
                                .child(format!("{}/{APP_MAX_FAVORITES}", favs.len())),
                        )
                        .child(pinned_grid),
                )
            })
            // Category tabs
            .when(!searching && !self.show_hidden, |d| {
                d.child(div().w_full().mb(px(8.0 * scale)).child(cat_tabs))
            })
            // Section subheader: <Category Name> <count> left, < 1/N > right
            .child(
                div()
                    .w_full()
                    .h(px(18.0 * scale))
                    .mb(px(6.0 * scale))
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(5.0 * scale))
                            .child(
                                div()
                                    .text_size(px(11.1 * t_scale))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(colors.secondary)
                                    .child(section_label),
                            )
                            .child(
                                div()
                                    .text_size(px(10.3 * scale))
                                    .text_color(colors.muted)
                                    .child(format!("{}", filtered.len())),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(3.0 * scale))
                            .text_size(px(10.3 * scale))
                            .text_color(colors.muted)
                            .child(
                                div()
                                    .id("apps-prev-page")
                                    .px(px(4.0 * scale))
                                    .text_color(if cur_page > 0 {
                                        colors.secondary
                                    } else {
                                        with_alpha(colors.muted, 0.4)
                                    })
                                    .when(cur_page > 0, |d| {
                                        d.cursor_pointer()
                                            .hover(move |s| s.text_color(colors.accent))
                                    })
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(move |this, _, _, cx| {
                                            cx.stop_propagation();
                                            if this.page > 0 {
                                                this.page -= 1;
                                                this.drag = None;
                                                cx.notify();
                                            }
                                        }),
                                    )
                                    .child("<"),
                            )
                            .child(format!("{}/{page_count}", cur_page + 1))
                            .child(
                                div()
                                    .id("apps-next-page")
                                    .px(px(4.0 * scale))
                                    .text_color(if cur_page + 1 < page_count {
                                        colors.secondary
                                    } else {
                                        with_alpha(colors.muted, 0.4)
                                    })
                                    .when(cur_page + 1 < page_count, |d| {
                                        d.cursor_pointer()
                                            .hover(move |s| s.text_color(colors.accent))
                                    })
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(move |this, _, _, cx| {
                                            cx.stop_propagation();
                                            if this.page + 1 < page_count {
                                                this.page += 1;
                                                this.drag = None;
                                                cx.notify();
                                            }
                                        }),
                                    )
                                    .child(">"),
                            ),
                    ),
            )
            // Grid
            .child(grid)
            // Divider + Footer
            .child(
                div()
                    .w_full()
                    .mt(px(8.0 * scale))
                    .mb(px(6.0 * scale))
                    .h(px(1.0))
                    .bg(colors.divider),
            )
            .child(
                div()
                    .w_full()
                    .h(px(20.0 * scale))
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .id("apps-open-folder")
                            .text_size(px(10.3 * t_scale))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(colors.secondary)
                            .cursor_pointer()
                            .hover(move |s| s.text_color(colors.accent))
                            .on_mouse_down(MouseButton::Left, move |_, _, cx| {
                                cx.stop_propagation();
                                if folder_for_open.is_dir() {
                                    let _ = open_folder(&folder_for_open);
                                } else if let Some(desk) = slate_win32::default_desktop_dir() {
                                    let _ = open_folder(&desk.join("Apps"));
                                }
                            })
                            .child("Open Apps folder"),
                    )
                    .child(
                        div()
                            .text_size(px(9.7 * scale))
                            .text_color(colors.muted)
                            .child("Right-click an app for options"),
                    ),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn apps_visible_rows_scales_with_height_and_view_mode() {
        // 1080p Readable (scale 1.125, apps_h = 585.0 -> 520.0 unscaled) gives a clean 4×2 Shelf grid
        assert_eq!(compute_apps_visible_rows(585.0, 1.125, true, 8, false), 2);
        assert_eq!(compute_apps_visible_rows(585.0, 1.125, true, 8, true), 4);
        // 1..=4 pinned icons use 1 pinned row, giving extra room in the grid
        assert_eq!(compute_apps_visible_rows(585.0, 1.125, true, 4, false), 3);
        // Searching hides pinned bar + tabs, giving 4 full rows of results
        assert_eq!(compute_apps_visible_rows(585.0, 1.125, false, 8, false), 4);
        // Small fallback clamps cleanly to >= 1 row
        assert_eq!(compute_apps_visible_rows(280.0, 1.0, true, 8, false), 1);
        assert_eq!(compute_apps_visible_rows(200.0, 1.0, true, 8, true), 1);
    }
}

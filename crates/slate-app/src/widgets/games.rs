//! Game Hub interactive widget card (live-as-you-type search, `+ Add` native picker button,
//! configurable 1..=12 pinned bar, `Recent`/`All`/`RPG`/`Action`/`Strategy`/`Other` tabs,
//! `Shelf`/`Classic` views, paginated 128 px PNG icon grid, MRU Recent recording, native
//! `IFileOpenDialog` target override, manual entry removal, and dynamic bottom Platform Rail
//! showing only installed launchers). Zero `unsafe` code.

use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use gpui::{
    App, AsyncApp, Context, Entity, FontWeight, MouseButton, MouseDownEvent, MouseMoveEvent,
    MouseUpEvent, ObjectFit, Render, ScrollDelta, ScrollEvent, Window, div, img, prelude::*, px,
};
use slate_core::{
    CardId, GameCategory, GameLaunchTargetKind, GameRecord, PageTurnDirection, PinnedGameItem,
    PlatformEntry, clamp_favorite_limit, classify_game_launch_target, lookup_game_launch_args,
    pagination_drop_target, resolve_game_launch_spec, resolve_pinned_favorites,
};
use slate_win32::{launch_app_or_uri, launch_executable_with_args_in_dir, open_folder};

use crate::menu::MenuItem;
use crate::state::{
    AppState, dismiss_menu, notify_card, open_suite_menu, reorder_game_tile,
    reorder_game_tile_to_index, reset_games_custom_order, set_card_keyboard_focus,
};
use crate::text_input::{InlineTextInput, TextInputOptions};
use crate::theme::{FONT_ICON, TextTooltip, ThemeColors, card_container, with_alpha};
use crate::widgets::{TileDragState, TileDragZone, drag_keys_match};

// Unscaled vertical layout constants for dynamic row pagination (matches render tree below).
// Base chrome = pt(11) + pb(9) + header(22) + gap(8) + search(24) + gap(8)
//             + subheader(18) + gap(6) + gap(6) + gap(6) (+ rail_h).
const GAMES_BASE_CHROME_H: f32 = 118.0;
// Top + bottom card_container `border_1()` + 1 px rail divider (unscaled 1 px each).
const GAMES_BORDER_AND_DIVIDER_H: f32 = 3.0;
// Pinned label(14) + gap(6) + pinned_rows + gap(10) + tabs(24) + gap(8).
const GAMES_PINNED_TABS_OVERHEAD_H: f32 = 62.0;
const GAMES_PINNED_EMPTY_H: f32 = 40.0;
const GAMES_PINNED_ROW_H: f32 = 58.0;
const GAMES_PINNED_ROW_GAP: f32 = 6.0;
// Dynamic platform icon rail: up to 8 icons per compact row (wraps cleanly for 9+).
const GAMES_RAIL_COLS: usize = 8;
const GAMES_RAIL_ROW_H: f32 = 28.0;
const GAMES_RAIL_ROW_GAP: f32 = 4.0;
// gap(3) + muted hint(15).
const GAMES_RAIL_HINT_H: f32 = 18.0;
const GAMES_RAIL_EMPTY_H: f32 = 44.0;
const GAMES_GRID_GAP: f32 = 6.0;
const GAMES_SHELF_ROW_H: f32 = 81.5;
const GAMES_CLASSIC_ROW_H: f32 = 34.0;
// Compact inline Launch Options editor box height when open (plus note/error line when shown).
const GAMES_ARGS_EDITOR_BASE_H: f32 = 58.0;
const GAMES_ARGS_EDITOR_NOTE_H: f32 = 14.0;
const DRAG_PAGE_FLIP_DELAY: Duration = Duration::from_millis(450);

fn truncate_args_preview(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        s.to_string()
    } else {
        let mut out: String = s.chars().take(max_chars.saturating_sub(1)).collect();
        out.push('\u{2026}');
        out
    }
}

fn games_rail_h(platform_count: usize) -> f32 {
    if platform_count == 0 {
        GAMES_RAIL_EMPTY_H
    } else {
        let rows = platform_count.div_ceil(GAMES_RAIL_COLS) as f32;
        rows * GAMES_RAIL_ROW_H + (rows - 1.0) * GAMES_RAIL_ROW_GAP + GAMES_RAIL_HINT_H
    }
}

fn games_pinned_tabs_chrome_h(fav_count: usize) -> f32 {
    let pin_area_h = if fav_count == 0 {
        GAMES_PINNED_EMPTY_H
    } else {
        let rows = fav_count.div_ceil(4) as f32;
        rows * GAMES_PINNED_ROW_H + (rows - 1.0) * GAMES_PINNED_ROW_GAP
    };
    GAMES_PINNED_TABS_OVERHEAD_H + pin_area_h
}

#[allow(dead_code)]
fn compute_games_visible_rows(
    card_height: f32,
    scale: f32,
    show_pinned_and_tabs: bool,
    fav_count: usize,
    platform_count: usize,
    classic_view: bool,
) -> usize {
    compute_games_visible_rows_with_extra(
        card_height,
        scale,
        show_pinned_and_tabs,
        fav_count,
        platform_count,
        classic_view,
        0.0,
    )
}

fn compute_games_visible_rows_with_extra(
    card_height: f32,
    scale: f32,
    show_pinned_and_tabs: bool,
    fav_count: usize,
    platform_count: usize,
    classic_view: bool,
    extra_chrome_h: f32,
) -> usize {
    let s = scale.max(0.01);
    let unscaled_h = card_height / s;
    let rail_h = games_rail_h(platform_count);
    let pinned_h = if show_pinned_and_tabs {
        games_pinned_tabs_chrome_h(fav_count)
    } else {
        0.0
    };
    let chrome_h =
        GAMES_BASE_CHROME_H + (GAMES_BORDER_AND_DIVIDER_H / s) + rail_h + pinned_h + extra_chrome_h;
    let grid_h = (unscaled_h - chrome_h).max(0.0);
    let row_h = if classic_view {
        GAMES_CLASSIC_ROW_H
    } else {
        GAMES_SHELF_ROW_H
    };
    let rows = ((grid_h + GAMES_GRID_GAP) / (row_h + GAMES_GRID_GAP)).floor();
    rows.max(1.0) as usize
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GameTab {
    Recent,
    All,
    Rpg,
    Action,
    Strategy,
    Other,
}

impl GameTab {
    const ALL: [GameTab; 6] = [
        Self::Recent,
        Self::All,
        Self::Rpg,
        Self::Action,
        Self::Strategy,
        Self::Other,
    ];

    const fn label(self) -> &'static str {
        match self {
            Self::Recent => "Recent",
            Self::All => "All",
            Self::Rpg => "RPG",
            Self::Action => "Action",
            Self::Strategy => "Strat",
            Self::Other => "Other",
        }
    }

    const fn section_title(self) -> &'static str {
        match self {
            Self::Recent => "Recent",
            Self::All => "All Games",
            Self::Rpg => "RPG",
            Self::Action => "Action",
            Self::Strategy => "Strategy",
            Self::Other => "Other",
        }
    }
}

pub struct GamesCardView {
    state: Rc<RefCell<AppState>>,
    active_tab: GameTab,
    page: usize,
    show_hidden: bool,
    classic_view: bool,
    search_query: String,
    search_input: Entity<InlineTextInput>,
    editing_args_game: Option<(String, String, GameLaunchTargetKind)>,
    editing_args_error: Option<String>,
    args_input: Entity<InlineTextInput>,
    drag: Option<TileDragState>,
    drag_source_title: Option<String>,
    drag_hover_page_btn: Option<PageTurnDirection>,
    page_flip_gen: u64,
}

impl GamesCardView {
    pub fn new(state: Rc<RefCell<AppState>>, cx: &mut Context<Self>) -> Self {
        let (colors, scale) = {
            let st = state.borrow();
            (st.colors(), st.ui_scale())
        };
        let search_input = cx.new(|cx| {
            InlineTextInput::new(
                "games-search-input",
                "Search games...",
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
                        v.reset_drag_state();
                        cx.notify();
                    });
                })),
                None,
                None,
                Some(Rc::new(move |focused, _cx| {
                    set_card_keyboard_focus(&st_focus, CardId::Games, focused);
                })),
            );
        });

        let args_input = cx.new(|cx| {
            InlineTextInput::new(
                "games-args-input",
                "e.g. -use-d3d12 -windowed",
                TextInputOptions {
                    show_clear_button: false,
                    clear_on_right_click: false,
                    height_px: 22.0,
                    font_px: 10.6,
                    leading_search_icon: false,
                },
                colors,
                scale,
                cx,
            )
        });

        let st_args_focus = Rc::clone(&state);
        let view_args_chg = cx.entity().downgrade();
        let view_args_sub = cx.entity().downgrade();
        let view_args_can = cx.entity().downgrade();
        args_input.update(cx, |inp, _| {
            inp.set_callbacks(
                Some(Rc::new(move |_val, cx| {
                    let _ = view_args_chg.update(cx, |v, cx| {
                        if v.editing_args_error.take().is_some() {
                            v.args_input.update(cx, |i, _| i.set_invalid(false));
                            cx.notify();
                        }
                    });
                })),
                Some(Rc::new(move |raw, _window, cx| {
                    let _ = view_args_sub.update(cx, |v, cx| {
                        v.commit_launch_args(&raw, cx);
                    });
                })),
                Some(Rc::new(move |_window, cx| {
                    let _ = view_args_can.update(cx, |v, cx| {
                        v.cancel_launch_args(cx);
                    });
                })),
                Some(Rc::new(move |focused, _cx| {
                    set_card_keyboard_focus(&st_args_focus, CardId::Games, focused);
                })),
            );
        });

        Self {
            state,
            active_tab: GameTab::All,
            page: 0,
            show_hidden: false,
            classic_view: false,
            search_query: String::new(),
            search_input,
            editing_args_game: None,
            editing_args_error: None,
            args_input,
            drag: None,
            drag_source_title: None,
            drag_hover_page_btn: None,
            page_flip_gen: 0,
        }
    }

    pub fn open_launch_args_editor(
        &mut self,
        game_id: String,
        title: String,
        target_kind: GameLaunchTargetKind,
        initial_args: Option<String>,
        cx: &mut Context<Self>,
    ) {
        self.reset_drag_state();
        self.editing_args_game = Some((game_id, title, target_kind));
        self.editing_args_error = None;
        self.args_input.update(cx, |inp, cx| {
            inp.set_invalid(false);
            inp.set_text(initial_args.unwrap_or_default(), cx);
            inp.request_focus(cx);
        });
        cx.notify();
    }

    fn commit_launch_args(&mut self, raw: &str, cx: &mut Context<Self>) {
        let Some((ref id, _, _)) = self.editing_args_game else {
            return;
        };
        let res = self.state.borrow_mut().set_game_launch_args_for(id, raw, cx);
        match res {
            Ok(_) => {
                self.editing_args_game = None;
                self.editing_args_error = None;
                self.args_input.update(cx, |inp, _| inp.set_invalid(false));
                cx.notify();
            }
            Err(msg) => {
                self.editing_args_error = Some(msg);
                self.args_input.update(cx, |inp, cx| {
                    inp.set_invalid(true);
                    inp.request_focus(cx);
                });
                cx.notify();
            }
        }
    }

    fn clear_launch_args(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some((id, _, _)) = self.editing_args_game.take() {
            let _ = self.state.borrow_mut().set_game_launch_args_for(&id, "", cx);
        }
        self.editing_args_error = None;
        self.args_input.update(cx, |inp, cx| {
            inp.set_invalid(false);
            inp.clear(false, cx);
            inp.blur_now(window, cx);
        });
        cx.notify();
    }

    fn cancel_launch_args(&mut self, cx: &mut Context<Self>) {
        self.editing_args_game = None;
        self.editing_args_error = None;
        self.args_input.update(cx, |inp, _| inp.set_invalid(false));
        cx.notify();
    }

    fn cancel_page_flip_timer(&mut self) {
        self.page_flip_gen = self.page_flip_gen.wrapping_add(1);
    }

    fn reset_drag_state(&mut self) {
        self.drag = None;
        self.drag_source_title = None;
        self.drag_hover_page_btn = None;
        self.cancel_page_flip_timer();
    }

    /// Defensively clears any active/pending pointer drag (called on `GamesScanned` refreshes).
    pub fn clear_drag(&mut self) {
        self.reset_drag_state();
    }

    fn cancel_drag_and_notify(&mut self, cx: &mut Context<Self>) {
        let was_active = self.drag.as_ref().is_some_and(|d| d.active);
        let had_page_hover = self.drag_hover_page_btn.is_some();
        self.reset_drag_state();
        if was_active || had_page_hover {
            cx.notify();
        }
    }

    fn begin_tile_drag(
        &mut self,
        zone: TileDragZone,
        id: String,
        title: String,
        ev: &MouseDownEvent,
        cx: &mut Context<Self>,
    ) {
        dismiss_menu(&self.state, cx);
        self.drag_hover_page_btn = None;
        self.cancel_page_flip_timer();
        self.drag = Some(TileDragState::new(zone, id, ev.position));
        self.drag_source_title = Some(title);
    }

    fn schedule_page_flip_timer(
        &mut self,
        dir: PageTurnDirection,
        page_count: usize,
        cx: &mut Context<Self>,
    ) {
        self.page_flip_gen = self.page_flip_gen.wrapping_add(1);
        let generation = self.page_flip_gen;
        cx.spawn(async move |this, cx: &mut AsyncApp| {
            cx.background_executor().timer(DRAG_PAGE_FLIP_DELAY).await;
            let _ = this.update(cx, |v, cx| {
                if v.page_flip_gen != generation {
                    return;
                }
                let still_dragging_grid = v
                    .drag
                    .as_ref()
                    .is_some_and(|d| d.active && d.zone == TileDragZone::Grid);
                if !still_dragging_grid || v.drag_hover_page_btn != Some(dir) {
                    return;
                }
                let flipped = match dir {
                    PageTurnDirection::Prev => {
                        if v.page > 0 {
                            v.page -= 1;
                            true
                        } else {
                            false
                        }
                    }
                    PageTurnDirection::Next => {
                        if v.page + 1 < page_count {
                            v.page += 1;
                            true
                        } else {
                            false
                        }
                    }
                };
                if !flipped {
                    return;
                }
                if let Some(drag) = v.drag.as_mut() {
                    drag.hover_target_key = None;
                }
                let can_continue = match dir {
                    PageTurnDirection::Prev => v.page > 0,
                    PageTurnDirection::Next => v.page + 1 < page_count,
                };
                if can_continue {
                    v.schedule_page_flip_timer(dir, page_count, cx);
                } else {
                    v.drag_hover_page_btn = None;
                    v.cancel_page_flip_timer();
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn handle_tile_mouse_move(
        &mut self,
        ev: &MouseMoveEvent,
        zone: TileDragZone,
        id: &str,
        cx: &mut Context<Self>,
    ) {
        if self.drag.is_none() {
            return;
        }
        cx.stop_propagation();
        if ev.pressed_button != Some(MouseButton::Left) {
            self.cancel_drag_and_notify(cx);
            return;
        }
        let mut changed = false;
        if self.drag_hover_page_btn.take().is_some() {
            self.cancel_page_flip_timer();
            changed = true;
        }
        if let Some(drag) = self.drag.as_mut() {
            drag.last_tile_move_pos = Some(ev.position);
            if !drag.active && drag.crossed_threshold(ev.position) {
                drag.active = true;
                changed = true;
            }
            if drag.active {
                let next_hover = if drag.zone == zone && !drag_keys_match(&drag.source_key, id, true)
                {
                    Some(id.to_string())
                } else {
                    None
                };
                if drag.hover_target_key != next_hover {
                    drag.hover_target_key = next_hover;
                    changed = true;
                }
            }
        }
        if changed {
            cx.notify();
        }
    }

    fn handle_page_btn_mouse_move(
        &mut self,
        ev: &MouseMoveEvent,
        dir: PageTurnDirection,
        can_step: bool,
        page_count: usize,
        cx: &mut Context<Self>,
    ) {
        if self.drag.is_none() {
            return;
        }
        cx.stop_propagation();
        if ev.pressed_button != Some(MouseButton::Left) {
            self.cancel_drag_and_notify(cx);
            return;
        }
        let mut changed = false;
        let is_grid_drag = if let Some(drag) = self.drag.as_mut() {
            drag.last_tile_move_pos = Some(ev.position);
            if !drag.active && drag.crossed_threshold(ev.position) {
                drag.active = true;
                changed = true;
            }
            let grid_active = drag.active && drag.zone == TileDragZone::Grid;
            if grid_active && can_step && drag.hover_target_key.take().is_some() {
                changed = true;
            }
            grid_active
        } else {
            false
        };

        if is_grid_drag && can_step {
            if self.drag_hover_page_btn != Some(dir) {
                self.drag_hover_page_btn = Some(dir);
                self.schedule_page_flip_timer(dir, page_count, cx);
                changed = true;
            }
        } else if self.drag_hover_page_btn.take().is_some() {
            self.cancel_page_flip_timer();
            changed = true;
        }
        if changed {
            cx.notify();
        }
    }

    fn handle_page_btn_hover(
        &mut self,
        hovered: bool,
        dir: PageTurnDirection,
        cx: &mut Context<Self>,
    ) {
        if !hovered && self.drag_hover_page_btn == Some(dir) {
            self.drag_hover_page_btn = None;
            self.cancel_page_flip_timer();
            cx.notify();
        }
    }

    fn handle_page_btn_mouse_up(
        &mut self,
        dir: PageTurnDirection,
        page_size: usize,
        visible_ids: &Rc<Vec<String>>,
        cx: &mut Context<Self>,
    ) {
        cx.stop_propagation();
        let Some(drag) = self.drag.take() else {
            return;
        };
        self.drag_source_title = None;
        self.drag_hover_page_btn = None;
        self.cancel_page_flip_timer();
        if !drag.active {
            return;
        }
        if drag.zone == TileDragZone::Grid
            && let Some((target_index, next_page)) =
                pagination_drop_target(dir, self.page, page_size, visible_ids.len())
        {
            self.page = next_page;
            let st = Rc::clone(&self.state);
            let visible = (**visible_ids).clone();
            let from = drag.source_key;
            cx.defer(move |cx| {
                reorder_game_tile_to_index(&st, cx, &visible, &from, target_index);
            });
        }
        cx.notify();
    }

    fn handle_card_mouse_move(&mut self, ev: &MouseMoveEvent, cx: &mut Context<Self>) {
        if self.drag.is_none() {
            return;
        }
        if ev.pressed_button != Some(MouseButton::Left) {
            self.cancel_drag_and_notify(cx);
            return;
        }
        let mut changed = false;
        let mut moved_outside_targets = false;
        if let Some(drag) = self.drag.as_mut() {
            if !drag.active && drag.crossed_threshold(ev.position) {
                drag.active = true;
                changed = true;
            }
            if drag.last_tile_move_pos == Some(ev.position) {
                drag.last_tile_move_pos = None;
            } else {
                drag.last_tile_move_pos = None;
                moved_outside_targets = true;
                if drag.hover_target_key.take().is_some() {
                    changed = true;
                }
            }
        }
        if moved_outside_targets && self.drag_hover_page_btn.take().is_some() {
            self.cancel_page_flip_timer();
            changed = true;
        }
        if changed {
            cx.notify();
        }
    }

    fn handle_game_tile_mouse_up(
        &mut self,
        zone: TileDragZone,
        game: &GameRecord,
        visible_ids: &Rc<Vec<String>>,
        cx: &mut Context<Self>,
    ) {
        cx.stop_propagation();
        let Some(drag) = self.drag.take() else {
            return;
        };
        self.drag_source_title = None;
        self.drag_hover_page_btn = None;
        self.cancel_page_flip_timer();
        if drag.active {
            cx.notify();
            if drag.zone == zone && !drag_keys_match(&drag.source_key, &game.id, true) {
                let st = Rc::clone(&self.state);
                let visible = (**visible_ids).clone();
                let from = drag.source_key;
                let to = game.id.clone();
                let is_pinned = zone == TileDragZone::Pinned;
                cx.defer(move |cx| {
                    reorder_game_tile(&st, cx, is_pinned, &visible, &from, &to);
                });
            }
        } else if drag.zone == zone && drag_keys_match(&drag.source_key, &game.id, true) {
            Self::launch_game(&self.state, game, cx);
            cx.notify();
        }
    }

    fn handle_platform_pin_mouse_up(
        &mut self,
        plat: &PlatformEntry,
        visible_ids: &Rc<Vec<String>>,
        cx: &mut Context<Self>,
    ) {
        cx.stop_propagation();
        let Some(drag) = self.drag.take() else {
            return;
        };
        self.drag_source_title = None;
        self.drag_hover_page_btn = None;
        self.cancel_page_flip_timer();
        if drag.active {
            cx.notify();
            if drag.zone == TileDragZone::Pinned
                && !drag_keys_match(&drag.source_key, &plat.id, true)
            {
                let st = Rc::clone(&self.state);
                let visible = (**visible_ids).clone();
                let from = drag.source_key;
                let to = plat.id.clone();
                cx.defer(move |cx| {
                    reorder_game_tile(&st, cx, true, &visible, &from, &to);
                });
            }
        } else if drag.zone == TileDragZone::Pinned
            && drag_keys_match(&drag.source_key, &plat.id, true)
            && plat.available
        {
            if is_games_folder_platform(plat) {
                let _ = open_folder(Path::new(&plat.path));
            } else {
                let _ = launch_app_or_uri(&plat.path, None, None);
            }
        }
    }

    fn open_card_menu(&self, cx: &mut gpui::App) {
        let has_custom_order = !self.state.borrow().games_custom_order.is_empty();
        let mut extras = Vec::new();
        if has_custom_order {
            let st_reset = Rc::clone(&self.state);
            extras.push(MenuItem::action(
                "Reset custom tile order",
                false,
                move |cx| reset_games_custom_order(&st_reset, cx),
            ));
        }
        open_suite_menu(&self.state, extras, cx);
    }

    fn launch_game(state: &Rc<RefCell<AppState>>, game: &GameRecord, cx: &App) {
        let spec = {
            let st = state.borrow();
            resolve_game_launch_spec(game, st.game_launch_args(&game.id))
        };
        let wd = (!spec.working_directory.is_empty()).then_some(spec.working_directory.as_str());
        let _ = launch_executable_with_args_in_dir(&spec.path, &spec.arguments, wd);
        state.borrow_mut().record_recent_game(&game.id, cx);
    }

    fn open_game_install_folder(game: &GameRecord) {
        let folder = PathBuf::from(&game.folder);
        if folder.is_dir() {
            let _ = open_folder(&folder);
            return;
        }
        let target = PathBuf::from(&game.path);
        if let Some(parent) = target.parent()
            && parent.is_dir()
        {
            let _ = open_folder(parent);
        }
    }

    fn open_tile_menu(&self, game: GameRecord, cx: &mut gpui::App) {
        let (colors, scale, menu, fav_limit, fav_count, fav_pos) = {
            let st = self.state.borrow();
            let limit = clamp_favorite_limit(st.cfg.game_favorite_limit);
            let pos = st
                .games_catalog
                .favorites
                .iter()
                .position(|id| id.eq_ignore_ascii_case(&game.id));
            (
                st.colors(),
                st.ui_scale(),
                st.menu.clone(),
                limit,
                st.games_catalog.favorites.len(),
                pos,
            )
        };

        let mut items = Vec::new();
        if game.hidden {
            let st = Rc::clone(&self.state);
            let id = game.id.clone();
            items.push(MenuItem::action("Restore game", false, move |cx| {
                st.borrow_mut().update_game_hidden(&id, false);
                notify_card(&st, CardId::Games, cx);
            }));
            if game.is_manual {
                items.push(MenuItem::separator());
                let st_rm = Rc::clone(&self.state);
                let id_rm = game.id.clone();
                items.push(MenuItem::action("Remove game", false, move |cx| {
                    let st_d = Rc::clone(&st_rm);
                    let id_d = id_rm.clone();
                    cx.defer(move |cx| {
                        st_d.borrow_mut().remove_manual_game(&id_d);
                        notify_card(&st_d, CardId::Games, cx);
                    });
                }));
            }
            menu.open(items, colors, scale, cx);
            return;
        }

        // Pin / Unpin
        {
            let st = Rc::clone(&self.state);
            let id = game.id.clone();
            let is_fav = fav_pos.is_some();
            let can_pin = is_fav || fav_count < fav_limit;
            let label = if is_fav {
                "Unpin from top".to_string()
            } else if can_pin {
                format!("Pin to top ({fav_count}/{fav_limit})")
            } else {
                format!("Pinned full ({fav_limit}/{fav_limit})")
            };
            items.push(MenuItem::action(label, is_fav, move |cx| {
                if !can_pin && !is_fav {
                    return;
                }
                st.borrow_mut().toggle_game_favorite(&id);
                notify_card(&st, CardId::Games, cx);
            }));
        }

        // Open installation folder
        {
            let g_copy = game.clone();
            items.push(MenuItem::action("Open installation folder", false, move |_| {
                Self::open_game_install_folder(&g_copy);
            }));
        }

        // Change launch target... (IFileOpenDialog -> Overrides.txt -> async rescan)
        {
            let st = Rc::clone(&self.state);
            let g_copy = game.clone();
            items.push(MenuItem::action("Change launch target...", false, move |cx| {
                if st.borrow_mut().spawn_pick_game_target(g_copy.clone()) {
                    notify_card(&st, CardId::Games, cx);
                }
            }));
        }

        // Launch Options... (per-game custom CLI args in Data\games-args.json)
        {
            let target_kind = classify_game_launch_target(&game.path);
            let (current_args, games_view) = {
                let st = self.state.borrow();
                (
                    st.game_launch_args(&game.id).map(ToOwned::to_owned),
                    st.games_view.clone(),
                )
            };
            if target_kind == GameLaunchTargetKind::AppsFolder {
                items.push(MenuItem::action(
                    "Launch Options (N/A for Store app)",
                    false,
                    |_| {},
                ));
            } else {
                let has_args = current_args.is_some();
                let label = match current_args.as_deref() {
                    Some(a) => format!("Launch Options... ({})", truncate_args_preview(a, 18)),
                    None => "Launch Options...".to_string(),
                };
                let id = game.id.clone();
                let title = game.title.clone();
                items.push(MenuItem::action(label, has_args, move |cx| {
                    if let Some(v) = &games_view {
                        let id_c = id.clone();
                        let title_c = title.clone();
                        let args_c = current_args.clone();
                        v.update(cx, |view, cx| {
                            view.open_launch_args_editor(id_c, title_c, target_kind, args_c, cx);
                        });
                    }
                }));
            }
        }

        items.push(MenuItem::separator());

        // 4 category overrides + Reset category
        for cat in [
            GameCategory::Rpg,
            GameCategory::Action,
            GameCategory::Strategy,
            GameCategory::Other,
        ] {
            let st = Rc::clone(&self.state);
            let id = game.id.clone();
            items.push(MenuItem::action(
                format!("Change category to {}", cat.as_str()),
                game.category == cat,
                move |cx| {
                    st.borrow_mut().update_game_category(&id, Some(cat));
                    notify_card(&st, CardId::Games, cx);
                },
            ));
        }
        {
            let st = Rc::clone(&self.state);
            let id = game.id.clone();
            items.push(MenuItem::action("Reset category", false, move |cx| {
                st.borrow_mut().update_game_category(&id, None);
                notify_card(&st, CardId::Games, cx);
            }));
        }

        if let Some(pos) = fav_pos {
            items.push(MenuItem::separator());
            if pos > 0 {
                let st = Rc::clone(&self.state);
                let id = game.id.clone();
                items.push(MenuItem::action("Move favorite left", false, move |cx| {
                    st.borrow_mut().move_game_favorite(&id, -1);
                    notify_card(&st, CardId::Games, cx);
                }));
            }
            if pos + 1 < fav_count {
                let st = Rc::clone(&self.state);
                let id = game.id.clone();
                items.push(MenuItem::action("Move favorite right", false, move |cx| {
                    st.borrow_mut().move_game_favorite(&id, 1);
                    notify_card(&st, CardId::Games, cx);
                }));
            }
        }

        items.push(MenuItem::separator());
        {
            let st = Rc::clone(&self.state);
            let id = game.id.clone();
            items.push(MenuItem::action("Hide game", false, move |cx| {
                st.borrow_mut().update_game_hidden(&id, true);
                notify_card(&st, CardId::Games, cx);
            }));
        }
        if game.is_manual {
            let st_rm = Rc::clone(&self.state);
            let id_rm = game.id.clone();
            items.push(MenuItem::action("Remove game", false, move |cx| {
                let st_d = Rc::clone(&st_rm);
                let id_d = id_rm.clone();
                cx.defer(move |cx| {
                    st_d.borrow_mut().remove_manual_game(&id_d);
                    notify_card(&st_d, CardId::Games, cx);
                });
            }));
        }

        menu.open(items, colors, scale, cx);
    }

    fn open_platform_pin_menu(&self, plat: PlatformEntry, cx: &mut gpui::App) {
        let (colors, scale, menu, fav_count, fav_pos) = {
            let st = self.state.borrow();
            let pos = st
                .games_catalog
                .favorites
                .iter()
                .position(|id| id.eq_ignore_ascii_case(&plat.id));
            (
                st.colors(),
                st.ui_scale(),
                st.menu.clone(),
                st.games_catalog.favorites.len(),
                pos,
            )
        };

        let mut items = Vec::new();
        {
            let st = Rc::clone(&self.state);
            let id = plat.id.clone();
            items.push(MenuItem::action("Unpin from top", true, move |cx| {
                st.borrow_mut().toggle_game_favorite(&id);
                notify_card(&st, CardId::Games, cx);
            }));
        }

        if let Some(pos) = fav_pos {
            items.push(MenuItem::separator());
            if pos > 0 {
                let st = Rc::clone(&self.state);
                let id = plat.id.clone();
                items.push(MenuItem::action("Move favorite left", false, move |cx| {
                    st.borrow_mut().move_game_favorite(&id, -1);
                    notify_card(&st, CardId::Games, cx);
                }));
            }
            if pos + 1 < fav_count {
                let st = Rc::clone(&self.state);
                let id = plat.id.clone();
                items.push(MenuItem::action("Move favorite right", false, move |cx| {
                    st.borrow_mut().move_game_favorite(&id, 1);
                    notify_card(&st, CardId::Games, cx);
                }));
            }
        }

        menu.open(items, colors, scale, cx);
    }
}

fn is_games_folder_platform(plat: &PlatformEntry) -> bool {
    plat.id.eq_ignore_ascii_case("gamesfolder")
        || plat.id.eq_ignore_ascii_case("platform:games_folder")
        || plat.title.to_ascii_lowercase().contains("games folder")
}

fn game_icon_verified(
    verified_path: Option<PathBuf>,
    label: &str,
    size_px: f32,
    colors: ThemeColors,
    scale: f32,
) -> impl IntoElement {
    let initial = label
        .chars()
        .next()
        .map(|c| c.to_uppercase().to_string())
        .unwrap_or_else(|| "G".to_string());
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
        .child(match verified_path {
            Some(p) => img(p)
                .size_full()
                .object_fit(ObjectFit::Contain)
                .with_fallback(fallback)
                .into_any_element(),
            None => fallback(),
        })
}

fn game_icon(
    path: Option<PathBuf>,
    label: &str,
    size_px: f32,
    colors: ThemeColors,
    scale: f32,
) -> impl IntoElement {
    game_icon_verified(path.filter(|p| p.is_file()), label, size_px, colors, scale)
}

fn platform_button(
    idx: usize,
    plat: &PlatformEntry,
    colors: ThemeColors,
    scale: f32,
) -> impl IntoElement {
    let launch_path = plat.path.clone();
    let title = plat.title.clone();
    let available = plat.available;
    let is_folder = is_games_folder_platform(plat);
    let verified_icon = plat.icon_path.as_ref().filter(|p| p.is_file()).cloned();

    div()
        .id(("game-plat", idx))
        .flex_shrink_0()
        .w(px(30.0 * scale))
        .h(px(28.0 * scale))
        .rounded(px(colors.inner_radius(6.0, 10.0) * scale))
        .flex()
        .items_center()
        .justify_center()
        .when(!available, |d| d.opacity(0.42))
        .when(available, |d| {
            d.cursor_pointer()
                .hover(move |s| s.bg(colors.tile_hover_surface()))
        })
        .tooltip(TextTooltip::factory(
            if available {
                title.clone()
            } else {
                format!("{title} (unavailable)")
            },
            colors,
        ))
        .on_mouse_down(MouseButton::Left, move |_, _, cx| {
            if !available {
                return;
            }
            cx.stop_propagation();
            if is_folder {
                let _ = open_folder(Path::new(&launch_path));
            } else {
                let _ = launch_app_or_uri(&launch_path, None, None);
            }
        })
        .child(if verified_icon.is_some() {
            game_icon_verified(verified_icon, &title, 22.0, colors, scale).into_any_element()
        } else if is_folder {
            div()
                .font_family(FONT_ICON)
                .text_size(px(16.0 * scale))
                .text_color(if available {
                    colors.secondary
                } else {
                    colors.muted
                })
                .child("\u{E8B7}")
                .into_any_element()
        } else {
            game_icon_verified(None, &title, 22.0, colors, scale).into_any_element()
        })
}

impl Render for GamesCardView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let (
            colors,
            scale,
            text_scale,
            card_height,
            games,
            platforms,
            favorite_ids,
            recent_ids,
            launch_args_map,
            fav_limit,
            games_root,
            scanning,
            add_dialog_open,
        ) = {
            let st = self.state.borrow();
            (
                st.colors(),
                st.ui_scale(),
                st.text_scale(),
                st.layout_plan.rect(CardId::Games).height,
                st.games_catalog.games.clone(),
                st.games_catalog.platforms.clone(),
                st.games_catalog.favorites.clone(),
                st.games_catalog.recents.clone(),
                st.games_launch_args.clone(),
                clamp_favorite_limit(st.cfg.game_favorite_limit),
                st.resolved_games_folder(),
                st.games_scanning,
                st.game_dialog_open.load(Ordering::Acquire),
            )
        };
        // Dynamic rail visibility (also hides stale unavailable entries from older catalogs).
        let rail_platforms: Vec<PlatformEntry> = platforms
            .iter()
            .filter(|p| p.available)
            .cloned()
            .collect();
        let t_scale = scale * text_scale;
        let lh_scale = scale * text_scale.clamp(0.90, 1.15);

        self.search_input.update(cx, |inp, _| {
            inp.set_theme(colors, scale);
            inp.set_text_scale(text_scale);
        });
        self.args_input.update(cx, |inp, _| {
            inp.set_theme(colors, scale);
            inp.set_text_scale(text_scale);
        });

        let query_lower = self.search_query.trim().to_lowercase();
        let searching = !query_lower.is_empty();

        let visible_total = games.iter().filter(|g| !g.hidden && g.category != GameCategory::Hide).count();
        let hidden_total = games.iter().filter(|g| g.hidden || g.category == GameCategory::Hide).count();

        let favs = resolve_pinned_favorites(&favorite_ids, &games, &platforms, fav_limit);

        let filtered: Vec<GameRecord> = if self.show_hidden {
            games
                .iter()
                .filter(|g| {
                    (g.hidden || g.category == GameCategory::Hide)
                        && (!searching || g.title.to_lowercase().contains(&query_lower))
                })
                .cloned()
                .collect()
        } else if searching {
            games
                .iter()
                .filter(|g| {
                    !g.hidden
                        && g.category != GameCategory::Hide
                        && g.title.to_lowercase().contains(&query_lower)
                })
                .cloned()
                .collect()
        } else if self.active_tab == GameTab::Recent {
            recent_ids
                .iter()
                .filter_map(|id| {
                    games
                        .iter()
                        .find(|g| {
                            g.id.eq_ignore_ascii_case(id)
                                && !g.hidden
                                && g.category != GameCategory::Hide
                        })
                        .cloned()
                })
                .collect()
        } else {
            games
                .iter()
                .filter(|g| {
                    if g.hidden || g.category == GameCategory::Hide {
                        return false;
                    }
                    match self.active_tab {
                        GameTab::Recent => false,
                        GameTab::All => true,
                        GameTab::Rpg => g.category == GameCategory::Rpg,
                        GameTab::Action => g.category == GameCategory::Action,
                        GameTab::Strategy => g.category == GameCategory::Strategy,
                        GameTab::Other => g.category == GameCategory::Other,
                    }
                })
                .cloned()
                .collect()
        };

        let show_pinned = !searching && !self.show_hidden;
        let cols = if self.classic_view { 2usize } else { 4usize };
        let args_editor_extra_h = match &self.editing_args_game {
            Some((_, _, kind)) => {
                let has_note =
                    self.editing_args_error.is_some() || !kind.supports_launch_args();
                GAMES_ARGS_EDITOR_BASE_H + if has_note { GAMES_ARGS_EDITOR_NOTE_H } else { 0.0 }
            }
            None => 0.0,
        };
        let rows = compute_games_visible_rows_with_extra(
            card_height,
            scale,
            show_pinned,
            favs.len(),
            rail_platforms.len(),
            self.classic_view,
            args_editor_extra_h,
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
        let pinned_ids: Rc<Vec<String>> =
            Rc::new(favs.iter().map(|item| item.id().to_string()).collect());
        let grid_ids: Rc<Vec<String>> = Rc::new(filtered.iter().map(|g| g.id.clone()).collect());
        let can_drag_grid = !self.show_hidden && (searching || self.active_tab != GameTab::Recent);

        let st_dismiss = Rc::clone(&self.state);
        let st_add = Rc::clone(&self.state);
        let st_scan = Rc::clone(&self.state);
        let folder_title = games_root.clone();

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

        // Pinned 4×2 grid (wraps cleanly to a 3rd row when fav_count > 8)
        let mut pinned_grid = div()
            .w_full()
            .flex()
            .flex_col()
            .gap(px(GAMES_PINNED_ROW_GAP * scale));
        if favs.is_empty() {
            pinned_grid = pinned_grid.child(
                div()
                    .w_full()
                    .h(px(GAMES_PINNED_EMPTY_H * scale))
                    .flex()
                    .items_center()
                    .text_size(px(10.2 * scale))
                    .text_color(colors.muted)
                    .child("Right-click any game to pin"),
            );
        } else {
            let pin_rows = favs.len().div_ceil(4);
            for r in 0..pin_rows {
                let mut row_div = div()
                    .w_full()
                    .h(px(GAMES_PINNED_ROW_H * scale))
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(GAMES_GRID_GAP * scale));
                for c in 0..4 {
                    let idx = r * 4 + c;
                    if let Some(fav_item) = favs.get(idx) {
                        match fav_item {
                            PinnedGameItem::Game(fav) => {
                                let g_up = fav.clone();
                                let g_menu = fav.clone();
                                let id_down = fav.id.clone();
                                let title_down = fav.title.clone();
                                let id_move = fav.id.clone();
                                let vis_ids = Rc::clone(&pinned_ids);
                                let tip = match lookup_game_launch_args(&launch_args_map, &fav.id)
                                    .filter(|_| {
                                        classify_game_launch_target(&fav.path)
                                            .supports_launch_args()
                                    }) {
                                    Some(args) => format!(
                                        "{}\nArgs: {}",
                                        fav.title,
                                        truncate_args_preview(args, 36)
                                    ),
                                    None => fav.title.clone(),
                                };
                                let is_source = self.drag.as_ref().is_some_and(|d| {
                                    d.is_source(TileDragZone::Pinned, &fav.id, true)
                                });
                                let is_target = self.drag.as_ref().is_some_and(|d| {
                                    d.is_drop_target(TileDragZone::Pinned, &fav.id, true)
                                });
                                row_div = row_div.child(
                                    div()
                                        .id(("game-pin", idx))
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
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .when(is_source || !fav.available, |d| {
                                            d.opacity(if is_source { 0.40 } else { 0.45 })
                                        })
                                        .when(drag_active, |d| d.cursor_grabbing())
                                        .when(!drag_active, |d| {
                                            d.cursor_pointer()
                                                .hover(move |s| s.bg(colors.tile_hover_surface()))
                                                .tooltip(TextTooltip::factory(tip, colors))
                                        })
                                        .on_mouse_down(
                                            MouseButton::Left,
                                            cx.listener(move |this, ev: &MouseDownEvent, _, cx| {
                                                cx.stop_propagation();
                                                this.begin_tile_drag(
                                                    TileDragZone::Pinned,
                                                    id_down.clone(),
                                                    title_down.clone(),
                                                    ev,
                                                    cx,
                                                );
                                            }),
                                        )
                                        .on_mouse_move(cx.listener(
                                            move |this, ev: &MouseMoveEvent, _, cx| {
                                                this.handle_tile_mouse_move(
                                                    ev,
                                                    TileDragZone::Pinned,
                                                    &id_move,
                                                    cx,
                                                );
                                            },
                                        ))
                                        .on_mouse_up(
                                            MouseButton::Left,
                                            cx.listener(move |this, _ev: &MouseUpEvent, _, cx| {
                                                this.handle_game_tile_mouse_up(
                                                    TileDragZone::Pinned,
                                                    &g_up,
                                                    &vis_ids,
                                                    cx,
                                                );
                                            }),
                                        )
                                        .on_mouse_down(
                                            MouseButton::Right,
                                            cx.listener(move |this, _, _, cx| {
                                                cx.stop_propagation();
                                                this.cancel_drag_and_notify(cx);
                                                this.open_tile_menu(g_menu.clone(), cx);
                                            }),
                                        )
                                        .child(game_icon(
                                            fav.icon_path.clone(),
                                            &fav.title,
                                            46.0,
                                            colors,
                                            scale,
                                        )),
                                );
                            }
                            PinnedGameItem::Platform(plat) => {
                                let available = plat.available;
                                let p_up = plat.clone();
                                let p_menu = plat.clone();
                                let id_down = plat.id.clone();
                                let title_down = plat.title.clone();
                                let id_move = plat.id.clone();
                                let vis_ids = Rc::clone(&pinned_ids);
                                let tip = if available {
                                    plat.title.clone()
                                } else {
                                    format!("{} (unavailable)", plat.title)
                                };
                                let is_source = self.drag.as_ref().is_some_and(|d| {
                                    d.is_source(TileDragZone::Pinned, &plat.id, true)
                                });
                                let is_target = self.drag.as_ref().is_some_and(|d| {
                                    d.is_drop_target(TileDragZone::Pinned, &plat.id, true)
                                });
                                row_div = row_div.child(
                                    div()
                                        .id(("game-pin", idx))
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
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .when(is_source || !available, |d| {
                                            d.opacity(if is_source { 0.40 } else { 0.45 })
                                        })
                                        .when(drag_active, |d| d.cursor_grabbing())
                                        .when(!drag_active, |d| {
                                            d.when(available, |inner| {
                                                inner
                                                    .cursor_pointer()
                                                    .hover(move |s| s.bg(colors.tile_hover_surface()))
                                            })
                                            .tooltip(TextTooltip::factory(tip, colors))
                                        })
                                        .on_mouse_down(
                                            MouseButton::Left,
                                            cx.listener(move |this, ev: &MouseDownEvent, _, cx| {
                                                cx.stop_propagation();
                                                this.begin_tile_drag(
                                                    TileDragZone::Pinned,
                                                    id_down.clone(),
                                                    title_down.clone(),
                                                    ev,
                                                    cx,
                                                );
                                            }),
                                        )
                                        .on_mouse_move(cx.listener(
                                            move |this, ev: &MouseMoveEvent, _, cx| {
                                                this.handle_tile_mouse_move(
                                                    ev,
                                                    TileDragZone::Pinned,
                                                    &id_move,
                                                    cx,
                                                );
                                            },
                                        ))
                                        .on_mouse_up(
                                            MouseButton::Left,
                                            cx.listener(move |this, _ev: &MouseUpEvent, _, cx| {
                                                this.handle_platform_pin_mouse_up(
                                                    &p_up, &vis_ids, cx,
                                                );
                                            }),
                                        )
                                        .on_mouse_down(
                                            MouseButton::Right,
                                            cx.listener(move |this, _, _, cx| {
                                                cx.stop_propagation();
                                                this.cancel_drag_and_notify(cx);
                                                this.open_platform_pin_menu(p_menu.clone(), cx);
                                            }),
                                        )
                                        .child(game_icon(
                                            plat.icon_path.clone(),
                                            &plat.title,
                                            46.0,
                                            colors,
                                            scale,
                                        )),
                                );
                            }
                        }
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
        for (idx, tab) in GameTab::ALL.iter().copied().enumerate() {
            let active = !searching && !self.show_hidden && self.active_tab == tab;
            cat_tabs = cat_tabs.child(
                div()
                    .id(("game-cat", idx))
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
                            this.active_tab = tab;
                            this.page = 0;
                            this.reset_drag_state();
                            cx.notify();
                        }),
                    )
                    .child(tab.label()),
            );
        }

        // Paginated grid (Shelf = 4 cols × 2 rows of borderless 46 px icons; Classic = 2 cols)
        let mut grid = div()
            .id("games-grid")
            .w_full()
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .gap(px(GAMES_GRID_GAP * scale))
            .on_scroll(cx.listener(move |this, ev: &ScrollEvent, _, cx| {
                let dy = match ev.delta {
                    ScrollDelta::Lines(p) => p.y,
                    ScrollDelta::Pixels(p) => p.y.as_f32(),
                };
                if dy.abs() < 0.01 || page_count <= 1 {
                    return;
                }
                cx.stop_propagation();
                let next_page = if dy < 0.0 && this.page + 1 < page_count {
                    Some(this.page + 1)
                } else if dy > 0.0 && this.page > 0 {
                    Some(this.page - 1)
                } else {
                    None
                };
                if let Some(p) = next_page {
                    this.page = p;
                    if let Some(drag) = this.drag.as_mut()
                        && drag.active
                        && drag.zone == TileDragZone::Grid
                    {
                        drag.hover_target_key = None;
                        this.drag_hover_page_btn = None;
                        this.cancel_page_flip_timer();
                    } else {
                        this.reset_drag_state();
                    }
                    cx.notify();
                }
            }));

        if page_items.is_empty() {
            grid = grid.justify_center().items_center().child(
                div()
                    .text_size(px(10.8 * scale))
                    .text_color(colors.muted)
                    .child(if scanning {
                        "Scanning games..."
                    } else if searching {
                        "No matching games"
                    } else if self.show_hidden {
                        "No hidden games"
                    } else if self.active_tab == GameTab::Recent {
                        "No recently launched games"
                    } else {
                        "No games in this category"
                    }),
            );
        } else {
            let single_row_h = if self.classic_view {
                GAMES_CLASSIC_ROW_H + 4.0
            } else {
                GAMES_SHELF_ROW_H + 8.0
            };
            for r in 0..rows {
                let mut row_div = div()
                    .w_full()
                    .flex()
                    .flex_row()
                    .gap(px(GAMES_GRID_GAP * scale));
                if rows == 1 {
                    row_div = row_div.h(px(single_row_h * scale)).flex_none();
                } else {
                    row_div = row_div.flex_1().min_h_0();
                }
                for c in 0..cols {
                    let slot = r * cols + c;
                    if let Some(game) = page_items.get(slot) {
                        let g_launch = game.clone();
                        let g_menu = game.clone();
                        let id_down = game.id.clone();
                        let title_down = game.title.clone();
                        let id_move = game.id.clone();
                        let vis_ids = Rc::clone(&grid_ids);
                        let tip = match lookup_game_launch_args(&launch_args_map, &game.id)
                            .filter(|_| {
                                classify_game_launch_target(&game.path).supports_launch_args()
                            }) {
                            Some(args) => format!(
                                "{}\n{} \u{00B7} {}\nArgs: {}",
                                game.title,
                                game.source_kind.as_str(),
                                game.category.as_str(),
                                truncate_args_preview(args, 36)
                            ),
                            None => format!(
                                "{}\n{} \u{00B7} {}",
                                game.title,
                                game.source_kind.as_str(),
                                game.category.as_str()
                            ),
                        };
                        let dim = !game.available;
                        let is_source = can_drag_grid
                            && self
                                .drag
                                .as_ref()
                                .is_some_and(|d| d.is_source(TileDragZone::Grid, &game.id, true));
                        let is_target = can_drag_grid
                            && self.drag.as_ref().is_some_and(|d| {
                                d.is_drop_target(TileDragZone::Grid, &game.id, true)
                            });

                        if self.classic_view {
                            let mut tile = div()
                                .id(("game-tile-c", slot))
                                .flex_1()
                                .min_w_0()
                                .h_full()
                                .px(px(7.0 * scale))
                                .rounded(px(colors.inner_radius(6.0, 10.0) * scale))
                                .bg(if is_target {
                                    with_alpha(colors.accent, 0.18)
                                } else {
                                    colors.tile_surface(dim)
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
                                                id_down.clone(),
                                                title_down.clone(),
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
                                                &id_move,
                                                cx,
                                            );
                                        },
                                    ))
                                    .on_mouse_up(
                                        MouseButton::Left,
                                        cx.listener(move |this, _ev: &MouseUpEvent, _, cx| {
                                            this.handle_game_tile_mouse_up(
                                                TileDragZone::Grid,
                                                &g_launch,
                                                &vis_ids,
                                                cx,
                                            );
                                        }),
                                    );
                            } else {
                                tile = tile.on_mouse_down(
                                    MouseButton::Left,
                                    cx.listener(move |this, _, _, cx| {
                                        cx.stop_propagation();
                                        this.reset_drag_state();
                                        dismiss_menu(&this.state, cx);
                                        Self::launch_game(&this.state, &g_launch, cx);
                                        cx.notify();
                                    }),
                                );
                            }
                            row_div = row_div.child(
                                tile.on_mouse_down(
                                    MouseButton::Right,
                                    cx.listener(move |this, _, _, cx| {
                                        cx.stop_propagation();
                                        this.cancel_drag_and_notify(cx);
                                        this.open_tile_menu(g_menu.clone(), cx);
                                    }),
                                )
                                .child(game_icon(
                                    game.icon_path.clone(),
                                    &game.title,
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
                                        .text_color(if dim {
                                            colors.muted
                                        } else {
                                            colors.text
                                        })
                                        .child(game.title.clone()),
                                ),
                            );
                        } else {
                            let mut tile = div()
                                .id(("game-tile-s", slot))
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
                                .flex()
                                .flex_col()
                                .items_center()
                                .justify_start()
                                .gap(px(3.0 * scale))
                                .when(is_source || dim, |d| {
                                    d.opacity(if is_source { 0.42 } else { 0.5 })
                                })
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
                                                id_down.clone(),
                                                title_down.clone(),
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
                                                &id_move,
                                                cx,
                                            );
                                        },
                                    ))
                                    .on_mouse_up(
                                        MouseButton::Left,
                                        cx.listener(move |this, _ev: &MouseUpEvent, _, cx| {
                                            this.handle_game_tile_mouse_up(
                                                TileDragZone::Grid,
                                                &g_launch,
                                                &vis_ids,
                                                cx,
                                            );
                                        }),
                                    );
                            } else {
                                tile = tile.on_mouse_down(
                                    MouseButton::Left,
                                    cx.listener(move |this, _, _, cx| {
                                        cx.stop_propagation();
                                        this.reset_drag_state();
                                        dismiss_menu(&this.state, cx);
                                        Self::launch_game(&this.state, &g_launch, cx);
                                        cx.notify();
                                    }),
                                );
                            }
                            row_div = row_div.child(
                                tile.on_mouse_down(
                                    MouseButton::Right,
                                    cx.listener(move |this, _, _, cx| {
                                        cx.stop_propagation();
                                        this.cancel_drag_and_notify(cx);
                                        this.open_tile_menu(g_menu.clone(), cx);
                                    }),
                                )
                                .child(game_icon(
                                    game.icon_path.clone(),
                                    &game.title,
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
                                        .text_color(if dim {
                                            colors.muted
                                        } else {
                                            colors.text
                                        })
                                        .child(game.title.clone()),
                                ),
                            );
                        }
                    } else {
                        row_div = row_div.child(div().flex_1().min_w_0());
                    }
                }
                grid = grid.child(row_div);
            }
        }

        // Bottom Platform Rail: dynamic compact borderless icons (wraps cleanly past 8 launchers)
        let mut rail_icons = div()
            .w_full()
            .flex()
            .flex_col()
            .items_center()
            .gap(px(GAMES_RAIL_ROW_GAP * scale));
        if rail_platforms.is_empty() {
            let fallback_folder = games_root.clone();
            rail_icons = rail_icons.child(
                div()
                    .w_full()
                    .h(px(26.0 * scale))
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_center()
                    .child(
                        div()
                            .id("game-plat-fallback-folder")
                            .px(px(10.0 * scale))
                            .h(px(24.0 * scale))
                            .rounded(px(colors.inner_radius(6.0, 9.0) * scale))
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_center()
                            .gap(px(5.0 * scale))
                            .text_size(px(10.3 * scale))
                            .text_color(colors.secondary)
                            .cursor_pointer()
                            .hover(move |s| {
                                s.bg(colors.tile_hover_surface())
                                    .text_color(colors.accent)
                            })
                            .on_mouse_down(MouseButton::Left, move |_, _, cx| {
                                cx.stop_propagation();
                                if fallback_folder.is_dir() {
                                    let _ = open_folder(&fallback_folder);
                                }
                            })
                            .child("Open Games folder"),
                    ),
            );
        } else {
            for (row_idx, chunk) in rail_platforms.chunks(GAMES_RAIL_COLS).enumerate() {
                let mut row_div = div()
                    .w_full()
                    .h(px(GAMES_RAIL_ROW_H * scale))
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_center()
                    .gap(px(6.0 * scale));
                for (col_idx, plat) in chunk.iter().enumerate() {
                    let idx = row_idx * GAMES_RAIL_COLS + col_idx;
                    row_div = row_div.child(platform_button(idx, plat, colors, scale));
                }
                rail_icons = rail_icons.child(row_div);
            }
        }

        let section_label = if self.show_hidden {
            "Hidden games"
        } else if searching {
            "Search results"
        } else {
            self.active_tab.section_title()
        };
        let cur_page = self.page;
        let grid_drag_active = can_drag_grid
            && self
                .drag
                .as_ref()
                .is_some_and(|d| d.active && d.zone == TileDragZone::Grid);
        let drag_source_on_page = grid_drag_active
            && self.drag.as_ref().is_some_and(|d| {
                page_items
                    .iter()
                    .any(|g| drag_keys_match(&d.source_key, &g.id, true))
            });
        let drag_title_opt = grid_drag_active.then(|| {
            self.drag_source_title
                .clone()
                .or_else(|| {
                    self.drag.as_ref().and_then(|d| {
                        filtered
                            .iter()
                            .find(|g| drag_keys_match(&d.source_key, &g.id, true))
                            .map(|g| g.title.clone())
                    })
                })
                .unwrap_or_else(|| "Game".to_string())
        });
        let prev_enabled = cur_page > 0;
        let next_enabled = cur_page + 1 < page_count;
        let prev_drop_ready = grid_drag_active && prev_enabled;
        let next_drop_ready = grid_drag_active && next_enabled;
        let prev_drop_hover =
            prev_drop_ready && self.drag_hover_page_btn == Some(PageTurnDirection::Prev);
        let next_drop_hover =
            next_drop_ready && self.drag_hover_page_btn == Some(PageTurnDirection::Next);
        let prev_vis_ids = Rc::clone(&grid_ids);
        let next_vis_ids = Rc::clone(&grid_ids);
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
                                    .id("games-title")
                                    .text_size(px(11.0 * t_scale))
                                    .font_weight(FontWeight::BOLD)
                                    .text_color(colors.primary)
                                    .cursor_pointer()
                                    .tooltip(TextTooltip::factory("Open Games folder", colors))
                                    .on_mouse_down(MouseButton::Left, move |_, _, cx| {
                                        cx.stop_propagation();
                                        if folder_title.is_dir() {
                                            let _ = open_folder(&folder_title);
                                        }
                                    })
                                    .child("GAME HUB"),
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
                                    "games-hidden-toggle",
                                    if self.show_hidden {
                                        "\u{ED1A}"
                                    } else {
                                        "\u{E7B3}"
                                    },
                                    self.show_hidden,
                                    if self.show_hidden {
                                        "Show visible games"
                                    } else {
                                        "Show hidden games"
                                    },
                                )
                                .on_mouse_down(
                                    MouseButton::Left,
                                    cx.listener(|this, _, _, cx| {
                                        cx.stop_propagation();
                                        this.show_hidden = !this.show_hidden;
                                        this.page = 0;
                                        this.reset_drag_state();
                                        cx.notify();
                                    }),
                                ),
                            )
                            .child(
                                icon_btn(
                                    "games-style-toggle",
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
                                        this.reset_drag_state();
                                        cx.notify();
                                    }),
                                ),
                            )
                            .child(
                                div()
                                    .id("games-add-btn")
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
                                        "Add a game (.exe, .lnk, .url)",
                                        colors,
                                    ))
                                    .on_mouse_down(MouseButton::Left, move |_, _, cx| {
                                        cx.stop_propagation();
                                        if st_add.borrow().spawn_pick_manual_game() {
                                            notify_card(&st_add, CardId::Games, cx);
                                        }
                                    })
                                    .child(if add_dialog_open { "..." } else { "+ Add" }),
                            )
                            .child(
                                div()
                                    .id("games-scan-btn")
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
                                        st_scan.borrow_mut().spawn_games_scan();
                                        notify_card(&st_scan, CardId::Games, cx);
                                    })
                                    .child(if scanning { "SCANNING" } else { "SCAN" }),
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
            // Compact inline Launch Options editor row (on-demand via right-click -> Launch Options...)
            .when_some(self.editing_args_game.clone(), |d, (_id, title, target_kind)| {
                let note_opt = if let Some(ref err) = self.editing_args_error {
                    Some((err.clone(), true))
                } else if target_kind == GameLaunchTargetKind::SteamUri {
                    Some((
                        "Steam URIs ignore CLI args \u{2014} use Change launch target... for .exe"
                            .to_string(),
                        false,
                    ))
                } else if !target_kind.supports_launch_args() {
                    Some((
                        "URI targets ignore CLI args \u{2014} use Change launch target... for .exe"
                            .to_string(),
                        false,
                    ))
                } else {
                    None
                };
                d.child(
                    div()
                        .id("games-args-editor")
                        .w_full()
                        .mb(px(6.0 * scale))
                        .px(px(6.0 * scale))
                        .py(px(5.0 * scale))
                        .rounded(px(colors.inner_radius(6.0, 9.0) * scale))
                        .bg(colors.tile_surface(false))
                        .border_1()
                        .border_color(with_alpha(colors.accent, 0.50))
                        .flex()
                        .flex_col()
                        .gap(px(4.0 * scale))
                        .on_mouse_down(MouseButton::Left, |_, _, cx| {
                            cx.stop_propagation();
                        })
                        .child(
                            div()
                                .w_full()
                                .h(px(14.0 * scale))
                                .flex()
                                .flex_row()
                                .items_center()
                                .justify_between()
                                .gap(px(6.0 * scale))
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .overflow_hidden()
                                        .whitespace_nowrap()
                                        .text_ellipsis()
                                        .text_size(px(9.8 * t_scale))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(colors.secondary)
                                        .child(format!("Launch Options \u{00B7} {title}")),
                                )
                                .child(
                                    div()
                                        .id("games-args-close")
                                        .w(px(14.0 * scale))
                                        .h(px(14.0 * scale))
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .text_size(px(10.5 * scale))
                                        .text_color(colors.muted)
                                        .cursor_pointer()
                                        .hover(move |s| s.text_color(colors.primary))
                                        .tooltip(TextTooltip::factory("Cancel (Esc)", colors))
                                        .on_mouse_down(
                                            MouseButton::Left,
                                            cx.listener(|this, _, window, cx| {
                                                cx.stop_propagation();
                                                this.cancel_launch_args(cx);
                                                this.args_input
                                                    .update(cx, |inp, cx| inp.blur_now(window, cx));
                                            }),
                                        )
                                        .child("\u{00D7}"),
                                ),
                        )
                        .child(
                            div()
                                .w_full()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(4.0 * scale))
                                .child(div().flex_1().min_w_0().child(self.args_input.clone()))
                                .child(
                                    div()
                                        .id("games-args-save")
                                        .px(px(6.0 * scale))
                                        .h(px(22.0 * scale))
                                        .rounded(px(colors.inner_radius(4.5, 7.0) * scale))
                                        .bg(with_alpha(colors.accent, 0.22))
                                        .border_1()
                                        .border_color(with_alpha(colors.accent, 0.60))
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .text_size(px(9.6 * scale))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(colors.primary)
                                        .cursor_pointer()
                                        .hover(move |s| {
                                            s.bg(with_alpha(colors.accent, 0.34))
                                                .border_color(colors.accent)
                                        })
                                        .tooltip(TextTooltip::factory("Save (Enter)", colors))
                                        .on_mouse_down(
                                            MouseButton::Left,
                                            cx.listener(|this, _, window, cx| {
                                                cx.stop_propagation();
                                                let raw =
                                                    this.args_input.read(cx).text().to_string();
                                                this.commit_launch_args(&raw, cx);
                                                if this.editing_args_game.is_none() {
                                                    this.args_input.update(cx, |inp, cx| {
                                                        inp.blur_now(window, cx);
                                                    });
                                                }
                                            }),
                                        )
                                        .child("Save"),
                                )
                                .child(
                                    div()
                                        .id("games-args-clear")
                                        .px(px(6.0 * scale))
                                        .h(px(22.0 * scale))
                                        .rounded(px(colors.inner_radius(4.5, 7.0) * scale))
                                        .bg(colors.pill)
                                        .border_1()
                                        .border_color(colors.divider)
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .text_size(px(9.6 * scale))
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(colors.secondary)
                                        .cursor_pointer()
                                        .hover(move |s| {
                                            s.bg(colors.tile_hover_surface())
                                                .border_color(colors.accent)
                                                .text_color(colors.primary)
                                        })
                                        .tooltip(TextTooltip::factory(
                                            "Clear saved launch arguments",
                                            colors,
                                        ))
                                        .on_mouse_down(
                                            MouseButton::Left,
                                            cx.listener(|this, _, window, cx| {
                                                cx.stop_propagation();
                                                this.clear_launch_args(window, cx);
                                            }),
                                        )
                                        .child("Clear"),
                                ),
                        )
                        .when_some(note_opt, |d2, (msg, is_err)| {
                            d2.child(
                                div()
                                    .w_full()
                                    .overflow_hidden()
                                    .whitespace_nowrap()
                                    .text_ellipsis()
                                    .text_size(px(9.2 * scale))
                                    .text_color(if is_err { colors.crit } else { colors.muted })
                                    .child(msg),
                            )
                        }),
                )
            })
            // Pinned 4×2 section (wraps cleanly to 3rd row if fav_count > 8)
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
                                .child(format!("{}/{fav_limit}", favs.len())),
                        )
                        .child(pinned_grid),
                )
            })
            // Category tabs
            .when(!searching && !self.show_hidden, |d| {
                d.child(div().w_full().mb(px(8.0 * scale)).child(cat_tabs))
            })
            // Section subheader: <Category Name> <count> (or active drag pill) left, < 1/N > right
            .child(
                div()
                    .w_full()
                    .h(px(18.0 * scale))
                    .mb(px(6.0 * scale))
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap(px(6.0 * scale))
                    .child(if let Some(moving_title) = drag_title_opt {
                        div()
                            .id("games-drag-pill")
                            .flex_1()
                            .min_w_0()
                            .h(px(17.0 * scale))
                            .px(px(6.0 * scale))
                            .rounded(px(99.0))
                            .bg(with_alpha(
                                colors.accent,
                                if drag_source_on_page { 0.14 } else { 0.22 },
                            ))
                            .border_1()
                            .border_color(with_alpha(
                                colors.accent,
                                if drag_source_on_page { 0.55 } else { 0.85 },
                            ))
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(3.0 * scale))
                            .overflow_hidden()
                            .child(
                                div()
                                    .min_w_0()
                                    .overflow_hidden()
                                    .whitespace_nowrap()
                                    .text_ellipsis()
                                    .text_size(px(9.6 * scale))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(colors.primary)
                                    .child(format!("Moving: {moving_title}")),
                            )
                            .child(
                                div()
                                    .flex_shrink_0()
                                    .whitespace_nowrap()
                                    .text_size(px(9.2 * scale))
                                    .text_color(colors.secondary)
                                    .child(if page_count > 1 {
                                        "\u{2014} slot or < / >"
                                    } else {
                                        "\u{2014} drop on slot"
                                    }),
                            )
                            .into_any_element()
                    } else {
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
                            )
                            .into_any_element()
                    })
                    .child(
                        div()
                            .flex_shrink_0()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(3.0 * scale))
                            .text_size(px(10.3 * scale))
                            .text_color(colors.muted)
                            .child(
                                div()
                                    .id("games-prev-page")
                                    .px(px(if grid_drag_active { 6.0 } else { 4.0 } * scale))
                                    .h(px(17.0 * scale))
                                    .rounded(px(colors.inner_radius(4.0, 6.0) * scale))
                                    .border_1()
                                    .border_color(if prev_drop_hover {
                                        colors.accent
                                    } else if prev_drop_ready {
                                        with_alpha(colors.accent, 0.55)
                                    } else {
                                        gpui::Hsla::transparent_black()
                                    })
                                    .when(prev_drop_hover, |d| {
                                        d.bg(with_alpha(colors.accent, 0.24))
                                    })
                                    .when(prev_drop_ready && !prev_drop_hover, |d| {
                                        d.bg(with_alpha(colors.accent, 0.10))
                                    })
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .text_color(if prev_drop_hover {
                                        colors.accent
                                    } else if prev_enabled {
                                        colors.secondary
                                    } else {
                                        with_alpha(colors.muted, 0.4)
                                    })
                                    .when(drag_active, |d| d.cursor_grabbing())
                                    .when(!drag_active && prev_enabled, |d| {
                                        d.cursor_pointer()
                                            .hover(move |s| s.text_color(colors.accent))
                                    })
                                    .on_hover(cx.listener(|this, hovered: &bool, _, cx| {
                                        this.handle_page_btn_hover(
                                            *hovered,
                                            PageTurnDirection::Prev,
                                            cx,
                                        );
                                    }))
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(move |this, _, _, cx| {
                                            cx.stop_propagation();
                                            if this.page > 0 {
                                                this.page -= 1;
                                                this.reset_drag_state();
                                                cx.notify();
                                            }
                                        }),
                                    )
                                    .on_mouse_move(cx.listener(
                                        move |this, ev: &MouseMoveEvent, _, cx| {
                                            this.handle_page_btn_mouse_move(
                                                ev,
                                                PageTurnDirection::Prev,
                                                prev_enabled,
                                                page_count,
                                                cx,
                                            );
                                        },
                                    ))
                                    .on_mouse_up(
                                        MouseButton::Left,
                                        cx.listener(move |this, _ev: &MouseUpEvent, _, cx| {
                                            this.handle_page_btn_mouse_up(
                                                PageTurnDirection::Prev,
                                                page_size,
                                                &prev_vis_ids,
                                                cx,
                                            );
                                        }),
                                    )
                                    .child("<"),
                            )
                            .child(format!("{}/{page_count}", cur_page + 1))
                            .child(
                                div()
                                    .id("games-next-page")
                                    .px(px(if grid_drag_active { 6.0 } else { 4.0 } * scale))
                                    .h(px(17.0 * scale))
                                    .rounded(px(colors.inner_radius(4.0, 6.0) * scale))
                                    .border_1()
                                    .border_color(if next_drop_hover {
                                        colors.accent
                                    } else if next_drop_ready {
                                        with_alpha(colors.accent, 0.55)
                                    } else {
                                        gpui::Hsla::transparent_black()
                                    })
                                    .when(next_drop_hover, |d| {
                                        d.bg(with_alpha(colors.accent, 0.24))
                                    })
                                    .when(next_drop_ready && !next_drop_hover, |d| {
                                        d.bg(with_alpha(colors.accent, 0.10))
                                    })
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .text_color(if next_drop_hover {
                                        colors.accent
                                    } else if next_enabled {
                                        colors.secondary
                                    } else {
                                        with_alpha(colors.muted, 0.4)
                                    })
                                    .when(drag_active, |d| d.cursor_grabbing())
                                    .when(!drag_active && next_enabled, |d| {
                                        d.cursor_pointer()
                                            .hover(move |s| s.text_color(colors.accent))
                                    })
                                    .on_hover(cx.listener(|this, hovered: &bool, _, cx| {
                                        this.handle_page_btn_hover(
                                            *hovered,
                                            PageTurnDirection::Next,
                                            cx,
                                        );
                                    }))
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(move |this, _, _, cx| {
                                            cx.stop_propagation();
                                            if this.page + 1 < page_count {
                                                this.page += 1;
                                                this.reset_drag_state();
                                                cx.notify();
                                            }
                                        }),
                                    )
                                    .on_mouse_move(cx.listener(
                                        move |this, ev: &MouseMoveEvent, _, cx| {
                                            this.handle_page_btn_mouse_move(
                                                ev,
                                                PageTurnDirection::Next,
                                                next_enabled,
                                                page_count,
                                                cx,
                                            );
                                        },
                                    ))
                                    .on_mouse_up(
                                        MouseButton::Left,
                                        cx.listener(move |this, _ev: &MouseUpEvent, _, cx| {
                                            this.handle_page_btn_mouse_up(
                                                PageTurnDirection::Next,
                                                page_size,
                                                &next_vis_ids,
                                                cx,
                                            );
                                        }),
                                    )
                                    .child(">"),
                            ),
                    ),
            )
            // Grid
            .child(grid)
            // Divider
            .child(
                div()
                    .w_full()
                    .mt(px(6.0 * scale))
                    .mb(px(6.0 * scale))
                    .h(px(1.0))
                    .bg(colors.divider),
            )
            // Bottom Platform Rail + muted hint (includes Discord!)
            .child(
                div()
                    .w_full()
                    .flex()
                    .flex_col()
                    .items_center()
                    .gap(px(3.0 * scale))
                    .child(rail_icons)
                    .child(
                        div()
                            .h(px(15.0 * scale))
                            .flex()
                            .items_center()
                            .justify_center()
                            .text_size(px(9.7 * scale))
                            .text_color(if grid_drag_active {
                                colors.accent
                            } else {
                                colors.muted
                            })
                            .child(if grid_drag_active && page_count > 1 {
                                "Drop on slot or < / > \u{00B7} hold < / > or scroll to flip"
                            } else if grid_drag_active {
                                "Drop on another game tile to reorder"
                            } else {
                                "Right-click a game for options"
                            }),
                    ),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn games_visible_rows_scales_with_height_pins_and_view_mode() {
        // 1080p Readable (scale 1.125, games_h = 603.0 -> 536.0 unscaled) gives a clean 4×2 Shelf grid
        assert_eq!(
            compute_games_visible_rows(603.0, 1.125, true, 8, 6, false),
            2
        );
        // Wrapping past 8 installed launchers adds a compact second rail row cleanly
        assert_eq!(games_rail_h(0), 44.0);
        assert_eq!(games_rail_h(1), 46.0);
        assert_eq!(games_rail_h(8), 46.0);
        assert_eq!(games_rail_h(9), 78.0);
        assert_eq!(
            compute_games_visible_rows(603.0, 1.125, true, 8, 10, false),
            1
        );
        // Wrapping past 8 pinned favorites reserves the 3rd pinned row cleanly without squishing tiles
        assert_eq!(
            compute_games_visible_rows(603.0, 1.125, true, 12, 6, false),
            1
        );
        // 1..=4 pinned icons use 1 pinned row, giving extra room in the grid
        assert_eq!(
            compute_games_visible_rows(603.0, 1.125, true, 4, 6, false),
            2
        );
        assert_eq!(
            compute_games_visible_rows(603.0, 1.125, true, 8, 6, true),
            4
        );
        // Searching hides pinned bar + tabs, giving 4 full rows of results
        assert_eq!(
            compute_games_visible_rows(603.0, 1.125, false, 8, 6, false),
            4
        );
        // Small fallback clamps cleanly to >= 1 row
        assert_eq!(
            compute_games_visible_rows(320.0, 1.0, true, 8, 6, false),
            1
        );
        assert_eq!(
            compute_games_visible_rows(220.0, 1.0, true, 12, 6, true),
            1
        );
        // Opening the inline Launch Options editor reserves chrome cleanly without clipping.
        assert_eq!(
            compute_games_visible_rows_with_extra(
                603.0,
                1.125,
                true,
                8,
                6,
                false,
                GAMES_ARGS_EDITOR_BASE_H,
            ),
            1
        );
        assert_eq!(truncate_args_preview("-use-d3d12", 18), "-use-d3d12");
        assert_eq!(
            truncate_args_preview("-use-d3d12 -windowed -popupwindow", 18),
            "-use-d3d12 -windo\u{2026}"
        );
    }
}

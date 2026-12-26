//! Reusable lightweight single-line `gpui` text input (zero idle timer, zero `unsafe`).
//! Supports typing, Backspace/Delete, Left/Right/Home/End cursor navigation, Shift-selection,
//! Ctrl+A/C/X/V, `Enter` submit, `Esc` cancel, optional `×` clear button, right-click clear,
//! and focus/blur hooks for toggling `WS_EX_NOACTIVATE` on desktop-pinned widget cards.

use std::rc::Rc;

use gpui::{
    App, ClipboardItem, Context, FocusHandle, KeyDownEvent, MouseButton, Render, Subscription,
    Window, div, prelude::*, px,
};

use crate::theme::{FONT_ICON, FONT_TEXT, ThemeColors, with_alpha};

pub type ChangeCallback = Rc<dyn Fn(String, &mut App)>;
pub type SubmitCallback = Rc<dyn Fn(String, &mut Window, &mut App)>;
pub type CancelCallback = Rc<dyn Fn(&mut Window, &mut App)>;
pub type FocusChangeCallback = Rc<dyn Fn(bool, &mut App)>;

#[derive(Clone, Copy)]
pub struct TextInputOptions {
    pub show_clear_button: bool,
    pub clear_on_right_click: bool,
    pub height_px: f32,
    pub font_px: f32,
    pub leading_search_icon: bool,
}

impl Default for TextInputOptions {
    fn default() -> Self {
        Self {
            show_clear_button: false,
            clear_on_right_click: false,
            height_px: 22.0,
            font_px: 10.5,
            leading_search_icon: false,
        }
    }
}

pub struct InlineTextInput {
    id: &'static str,
    text: String,
    cursor: usize,
    sel_anchor: Option<usize>,
    placeholder: String,
    options: TextInputOptions,
    colors: ThemeColors,
    scale: f32,
    text_scale: f32,
    invalid: bool,
    is_focused: bool,
    pending_focus: bool,
    focus_handle: FocusHandle,
    focus_out_sub: Option<Subscription>,
    on_change: Option<ChangeCallback>,
    on_submit: Option<SubmitCallback>,
    on_cancel: Option<CancelCallback>,
    on_focus_change: Option<FocusChangeCallback>,
}

impl InlineTextInput {
    pub fn new(
        id: &'static str,
        placeholder: impl Into<String>,
        options: TextInputOptions,
        colors: ThemeColors,
        scale: f32,
        cx: &mut Context<Self>,
    ) -> Self {
        Self {
            id,
            text: String::new(),
            cursor: 0,
            sel_anchor: None,
            placeholder: placeholder.into(),
            options,
            colors,
            scale,
            text_scale: 1.0,
            invalid: false,
            is_focused: false,
            pending_focus: false,
            focus_handle: cx.focus_handle(),
            focus_out_sub: None,
            on_change: None,
            on_submit: None,
            on_cancel: None,
            on_focus_change: None,
        }
    }

    pub fn set_callbacks(
        &mut self,
        on_change: Option<ChangeCallback>,
        on_submit: Option<SubmitCallback>,
        on_cancel: Option<CancelCallback>,
        on_focus_change: Option<FocusChangeCallback>,
    ) {
        self.on_change = on_change;
        self.on_submit = on_submit;
        self.on_cancel = on_cancel;
        self.on_focus_change = on_focus_change;
    }

    pub fn text(&self) -> &str {
        &self.text
    }

    pub fn set_theme(&mut self, colors: ThemeColors, scale: f32) {
        self.colors = colors;
        self.scale = scale;
    }

    pub fn set_text_scale(&mut self, text_scale: f32) {
        self.text_scale = text_scale.clamp(0.90, 1.20);
    }

    pub fn set_invalid(&mut self, invalid: bool) {
        self.invalid = invalid;
    }

    pub fn set_text(&mut self, value: impl Into<String>, cx: &mut Context<Self>) {
        let s = sanitize_single_line(&value.into());
        self.cursor = s.len();
        self.sel_anchor = None;
        self.text = s;
        cx.notify();
    }

    pub fn clear(&mut self, emit_change: bool, cx: &mut Context<Self>) {
        if self.text.is_empty() && self.sel_anchor.is_none() {
            return;
        }
        self.text.clear();
        self.cursor = 0;
        self.sel_anchor = None;
        if emit_change && let Some(cb) = self.on_change.clone() {
            cx.defer(move |cx| cb(String::new(), cx));
        }
        cx.notify();
    }

    /// Requests keyboard focus on the next render (used when an inline edit opens).
    pub fn request_focus(&mut self, cx: &mut Context<Self>) {
        self.pending_focus = true;
        self.is_focused = true;
        self.sel_anchor = if self.text.is_empty() {
            None
        } else {
            Some(0)
        };
        self.cursor = self.text.len();
        if let Some(cb) = self.on_focus_change.clone() {
            cx.defer(move |cx| cb(true, cx));
        }
        cx.notify();
    }

    pub fn focus_now(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.pending_focus = false;
        self.is_focused = true;
        if let Some(cb) = self.on_focus_change.clone() {
            cb(true, cx);
        }
        self.focus_handle.focus(window, cx);
        cx.notify();
    }

    pub fn blur_now(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.pending_focus = false;
        if self.is_focused {
            self.is_focused = false;
            self.sel_anchor = None;
            window.blur(cx);
            if let Some(cb) = self.on_focus_change.clone() {
                cx.defer(move |cx| cb(false, cx));
            }
            cx.notify();
        }
    }

    fn selection_range(&self) -> Option<(usize, usize)> {
        let anchor = self.sel_anchor?;
        let a = clamp_char_boundary(&self.text, anchor);
        let b = clamp_char_boundary(&self.text, self.cursor);
        if a == b {
            None
        } else if a < b {
            Some((a, b))
        } else {
            Some((b, a))
        }
    }

    fn delete_selection(&mut self) -> bool {
        let Some((start, end)) = self.selection_range() else {
            self.sel_anchor = None;
            return false;
        };
        self.text.replace_range(start..end, "");
        self.cursor = start;
        self.sel_anchor = None;
        true
    }

    fn insert_text(&mut self, raw: &str, cx: &mut Context<Self>) {
        let clean = sanitize_single_line(raw);
        if clean.is_empty() {
            return;
        }
        self.delete_selection();
        let pos = clamp_char_boundary(&self.text, self.cursor);
        self.text.insert_str(pos, &clean);
        self.cursor = pos + clean.len();
        self.emit_change(cx);
        cx.notify();
    }

    fn emit_change(&self, cx: &mut Context<Self>) {
        if let Some(cb) = self.on_change.clone() {
            let val = self.text.clone();
            cx.defer(move |cx| cb(val, cx));
        }
    }

    fn handle_key_down(
        &mut self,
        ev: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let ks = &ev.keystroke;
        let mods = ks.modifiers;
        let key_lower = ks.key.to_ascii_lowercase();
        let is_ctrl_cmd = (mods.control && !mods.alt) || mods.platform;

        if is_ctrl_cmd {
            match key_lower.as_str() {
                "a" => {
                    self.sel_anchor = if self.text.is_empty() { None } else { Some(0) };
                    self.cursor = self.text.len();
                    cx.stop_propagation();
                    cx.notify();
                    return;
                }
                "c" => {
                    let copied = if let Some((s, e)) = self.selection_range() {
                        self.text[s..e].to_string()
                    } else {
                        self.text.clone()
                    };
                    if !copied.is_empty() {
                        cx.write_to_clipboard(ClipboardItem::new_string(copied));
                    }
                    cx.stop_propagation();
                    return;
                }
                "x" => {
                    if let Some((s, e)) = self.selection_range() {
                        let cut = self.text[s..e].to_string();
                        cx.write_to_clipboard(ClipboardItem::new_string(cut));
                        self.delete_selection();
                        self.emit_change(cx);
                        cx.notify();
                    }
                    cx.stop_propagation();
                    return;
                }
                "v" => {
                    if let Some(item) = cx.read_from_clipboard()
                        && let Some(pasted) = item.text()
                    {
                        self.insert_text(&pasted, cx);
                    }
                    cx.stop_propagation();
                    return;
                }
                _ => {}
            }
        }

        match key_lower.as_str() {
            "enter" | "return" => {
                cx.stop_propagation();
                let val = self.text.clone();
                if let Some(f) = self.on_submit.clone() {
                    window.defer(cx, move |window, cx| {
                        f(val, window, cx);
                    });
                }
                self.blur_now(window, cx);
            }
            "escape" => {
                cx.stop_propagation();
                if let Some(f) = self.on_cancel.clone() {
                    window.defer(cx, move |window, cx| {
                        f(window, cx);
                    });
                }
                self.blur_now(window, cx);
            }
            "backspace" => {
                cx.stop_propagation();
                if self.delete_selection() {
                    self.emit_change(cx);
                    cx.notify();
                } else if self.cursor > 0 {
                    let prev = prev_char_boundary(&self.text, self.cursor);
                    self.text.replace_range(prev..self.cursor, "");
                    self.cursor = prev;
                    self.emit_change(cx);
                    cx.notify();
                }
            }
            "delete" => {
                cx.stop_propagation();
                if self.delete_selection() {
                    self.emit_change(cx);
                    cx.notify();
                } else if self.cursor < self.text.len() {
                    let next = next_char_boundary(&self.text, self.cursor);
                    self.text.replace_range(self.cursor..next, "");
                    self.emit_change(cx);
                    cx.notify();
                }
            }
            "left" => {
                cx.stop_propagation();
                if mods.shift {
                    if self.sel_anchor.is_none() {
                        self.sel_anchor = Some(self.cursor);
                    }
                    self.cursor = prev_char_boundary(&self.text, self.cursor);
                } else if let Some((s, _)) = self.selection_range() {
                    self.cursor = s;
                    self.sel_anchor = None;
                } else {
                    self.cursor = prev_char_boundary(&self.text, self.cursor);
                    self.sel_anchor = None;
                }
                cx.notify();
            }
            "right" => {
                cx.stop_propagation();
                if mods.shift {
                    if self.sel_anchor.is_none() {
                        self.sel_anchor = Some(self.cursor);
                    }
                    self.cursor = next_char_boundary(&self.text, self.cursor);
                } else if let Some((_, e)) = self.selection_range() {
                    self.cursor = e;
                    self.sel_anchor = None;
                } else {
                    self.cursor = next_char_boundary(&self.text, self.cursor);
                    self.sel_anchor = None;
                }
                cx.notify();
            }
            "home" => {
                cx.stop_propagation();
                if mods.shift {
                    if self.sel_anchor.is_none() {
                        self.sel_anchor = Some(self.cursor);
                    }
                } else {
                    self.sel_anchor = None;
                }
                self.cursor = 0;
                cx.notify();
            }
            "end" => {
                cx.stop_propagation();
                if mods.shift {
                    if self.sel_anchor.is_none() {
                        self.sel_anchor = Some(self.cursor);
                    }
                } else {
                    self.sel_anchor = None;
                }
                self.cursor = self.text.len();
                cx.notify();
            }
            "space" if !is_ctrl_cmd => {
                cx.stop_propagation();
                self.insert_text(" ", cx);
            }
            _ => {
                if is_ctrl_cmd {
                    return;
                }
                let ch_opt = ks
                    .key_char
                    .as_deref()
                    .filter(|s| !s.is_empty() && !s.chars().any(char::is_control))
                    .map(str::to_string)
                    .or_else(|| {
                        if mods.alt {
                            return None;
                        }
                        let mut chars = ks.key.chars();
                        let ch = chars.next()?;
                        if chars.next().is_some() || ch.is_control() {
                            return None;
                        }
                        Some(if mods.shift {
                            ch.to_uppercase().to_string()
                        } else {
                            ch.to_string()
                        })
                    });
                if let Some(ch) = ch_opt {
                    cx.stop_propagation();
                    self.insert_text(&ch, cx);
                }
            }
        }
    }
}

impl Render for InlineTextInput {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if self.focus_out_sub.is_none() {
            let fh = self.focus_handle.clone();
            let weak = cx.entity().downgrade();
            let sub = window.on_focus_out(&fh, cx, move |_ev, _window, cx| {
                let _ = weak.update(cx, |this, cx| {
                    if this.is_focused {
                        this.is_focused = false;
                        this.sel_anchor = None;
                        if let Some(cb) = this.on_focus_change.clone() {
                            cx.defer(move |cx| cb(false, cx));
                        }
                        cx.notify();
                    }
                });
            });
            self.focus_out_sub = Some(sub);
        }

        if self.pending_focus {
            self.pending_focus = false;
            self.focus_handle.focus(window, cx);
        }

        let focused = self.is_focused && self.focus_handle.is_focused(window);
        let colors = self.colors;
        let scale = self.scale;
        let font_scale = scale * self.text_scale.clamp(0.90, 1.15);
        let opts = self.options;
        let cur = clamp_char_boundary(&self.text, self.cursor);
        let sel = if focused {
            self.selection_range()
        } else {
            None
        };

        let border_color = if self.invalid {
            with_alpha(colors.crit, if focused { 0.85 } else { 0.60 })
        } else if focused {
            colors.accent
        } else if colors.is_light {
            colors.card_stroke
        } else {
            colors.divider
        };
        let input_bg = if colors.is_light {
            with_alpha(colors.input_fill, 0.94)
        } else {
            with_alpha(colors.input_fill, 0.92)
        };
        let sel_bg = if colors.is_light {
            with_alpha(colors.accent, 0.22)
        } else {
            with_alpha(colors.accent, 0.35)
        };

        let text_content = if self.text.is_empty() && !focused {
            div()
                .min_w_0()
                .flex_1()
                .overflow_hidden()
                .whitespace_nowrap()
                .text_ellipsis()
                .text_color(colors.muted)
                .child(self.placeholder.clone())
        } else if let Some((s, e)) = sel {
            let before = self.text[..s].to_string();
            let selected = self.text[s..e].to_string();
            let after = self.text[e..].to_string();
            div()
                .min_w_0()
                .flex_1()
                .overflow_hidden()
                .whitespace_nowrap()
                .flex()
                .flex_row()
                .items_center()
                .child(before)
                .child(
                    div()
                        .bg(sel_bg)
                        .text_color(colors.primary)
                        .child(selected),
                )
                .child(after)
        } else {
            let before = self.text[..cur].to_string();
            let after = self.text[cur..].to_string();
            div()
                .min_w_0()
                .flex_1()
                .overflow_hidden()
                .whitespace_nowrap()
                .flex()
                .flex_row()
                .items_center()
                .when(self.text.is_empty() && focused, |d| {
                    d.child(
                        div()
                            .w(px(1.5))
                            .h(px((opts.font_px + 2.5) * scale))
                            .bg(colors.accent)
                            .flex_shrink_0(),
                    )
                    .child(
                        div()
                            .ml(px(2.0 * scale))
                            .text_color(colors.muted)
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .text_ellipsis()
                            .child(self.placeholder.clone()),
                    )
                })
                .when(!self.text.is_empty(), |d| {
                    d.child(before)
                        .when(focused, |d2| {
                            d2.child(
                                div()
                                    .w(px(1.5))
                                    .h(px((opts.font_px + 2.5) * scale))
                                    .bg(colors.accent)
                                    .flex_shrink_0(),
                            )
                        })
                        .child(after)
                })
        };

        let show_clear = opts.show_clear_button && !self.text.is_empty();
        let clear_right = opts.clear_on_right_click;

        div()
            .id(self.id)
            .track_focus(&self.focus_handle)
            .w_full()
            .min_w_0()
            .h(px(opts.height_px * scale))
            .px(px(6.0 * scale))
            .rounded(px(colors.inner_radius(5.0, 9.0) * scale))
            .bg(input_bg)
            .border_1()
            .border_color(border_color)
            .font_family(FONT_TEXT)
            .text_size(px(opts.font_px * font_scale))
            .text_color(colors.text)
            .flex()
            .flex_row()
            .items_center()
            .gap(px(4.0 * scale))
            .cursor_text()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, window, cx| {
                    cx.stop_propagation();
                    this.focus_now(window, cx);
                }),
            )
            .when(clear_right, |d| {
                d.on_mouse_down(
                    MouseButton::Right,
                    cx.listener(|this, _, _, cx| {
                        cx.stop_propagation();
                        this.clear(true, cx);
                    }),
                )
            })
            .on_key_down(cx.listener(Self::handle_key_down))
            .when(opts.leading_search_icon, |d| {
                d.child(
                    div()
                        .flex_shrink_0()
                        .font_family(FONT_ICON)
                        .text_size(px(9.5 * scale))
                        .text_color(colors.muted)
                        .child("\u{E721}"),
                )
            })
            .child(text_content)
            .when(show_clear, |d| {
                let clear_id = gpui::SharedString::from(format!("{}-clear", self.id));
                d.child(
                    div()
                        .id(clear_id)
                        .flex_shrink_0()
                        .w(px(14.0 * scale))
                        .h(px(14.0 * scale))
                        .rounded(px(99.0))
                        .flex()
                        .items_center()
                        .justify_center()
                        .text_size(px(10.0 * scale))
                        .text_color(colors.muted)
                        .cursor_pointer()
                        .hover(move |s| s.text_color(colors.primary))
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(|this, _, _, cx| {
                                cx.stop_propagation();
                                this.clear(true, cx);
                            }),
                        )
                        .child("\u{00D7}"),
                )
            })
    }
}

fn sanitize_single_line(raw: &str) -> String {
    raw.replace(['\r', '\n', '\t'], " ")
}

fn clamp_char_boundary(s: &str, idx: usize) -> usize {
    let mut i = idx.min(s.len());
    while i > 0 && !s.is_char_boundary(i) {
        i -= 1;
    }
    i
}

fn prev_char_boundary(s: &str, idx: usize) -> usize {
    let i = clamp_char_boundary(s, idx);
    if i == 0 {
        return 0;
    }
    let mut p = i - 1;
    while p > 0 && !s.is_char_boundary(p) {
        p -= 1;
    }
    p
}

fn next_char_boundary(s: &str, idx: usize) -> usize {
    let i = clamp_char_boundary(s, idx);
    if i >= s.len() {
        return s.len();
    }
    let mut n = i + 1;
    while n < s.len() && !s.is_char_boundary(n) {
        n += 1;
    }
    n
}

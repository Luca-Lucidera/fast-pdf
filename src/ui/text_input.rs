//! Clean, responsive single-line text input entity for GPUI.
//!
//! Supports cursor navigation, Shift selection, Ctrl+A/C/V/X, Home/End, Backspace/Delete,
//! optional password masking with reveal toggle, numeric filtering, and placeholder text.

use gpui::{
    ClipboardItem, Context, CursorStyle, EventEmitter, FocusHandle, Focusable, KeyDownEvent,
    MouseButton, MouseDownEvent, Render, Rgba, SharedString, Window, div, prelude::*, px,
};

use super::theme::{Theme, FONT_UI};

#[derive(Clone, Debug)]
pub enum InputEvent {
    Changed,
    Submitted(String),
    Escaped,
    Blurred,
    Tab(bool),
}

pub struct TextInput {
    focus_handle: FocusHandle,
    value: String,
    cursor: usize,
    anchor: usize,
    placeholder: SharedString,
    secure: bool,
    revealed: bool,
    numeric_only: bool,
    select_all_on_click: bool,
    blur_hooked: bool,
    max_len: Option<usize>,
    centered: bool,
    font_size: f32,
}

impl TextInput {
    pub fn new(cx: &mut Context<Self>, placeholder: impl Into<SharedString>) -> Self {
        Self {
            focus_handle: cx.focus_handle(),
            value: String::new(),
            cursor: 0,
            anchor: 0,
            placeholder: placeholder.into(),
            secure: false,
            revealed: false,
            numeric_only: false,
            select_all_on_click: false,
            blur_hooked: false,
            max_len: None,
            centered: false,
            font_size: 13.0,
        }
    }

    pub fn with_value(mut self, text: impl Into<String>) -> Self {
        self.value = text.into();
        self.cursor = self.value.len();
        self.anchor = self.cursor;
        self
    }

    pub fn secure(mut self) -> Self {
        self.secure = true;
        self
    }

    pub fn numeric(mut self) -> Self {
        self.numeric_only = true;
        self
    }

    pub fn select_all_on_click(mut self) -> Self {
        self.select_all_on_click = true;
        self
    }

    pub fn hook_blur(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.blur_hooked {
            return;
        }
        self.blur_hooked = true;
        let fh = self.focus_handle.clone();
        cx.on_blur(&fh, window, |_this, _window, cx| {
            cx.emit(InputEvent::Blurred);
        })
        .detach();
    }

    pub fn centered(mut self) -> Self {
        self.centered = true;
        self
    }

    pub fn max_len(mut self, n: usize) -> Self {
        self.max_len = Some(n);
        self
    }

    pub fn font_size(mut self, size: f32) -> Self {
        self.font_size = size;
        self
    }

    pub fn text(&self) -> &str {
        &self.value
    }

    pub fn is_empty(&self) -> bool {
        self.value.is_empty()
    }

    pub fn set_text(&mut self, text: impl Into<String>, cx: &mut Context<Self>) {
        self.value = text.into();
        self.cursor = self.value.len();
        self.anchor = self.cursor;
        cx.notify();
    }

    pub fn clear(&mut self, cx: &mut Context<Self>) {
        if self.secure {
            // Wipe sensitive bytes before clearing.
            unsafe {
                for b in self.value.as_bytes_mut() {
                    std::ptr::write_volatile(b, 0);
                }
            }
        }
        self.value.clear();
        self.cursor = 0;
        self.anchor = 0;
        cx.notify();
    }

    pub fn set_revealed(&mut self, revealed: bool, cx: &mut Context<Self>) {
        self.revealed = revealed;
        cx.notify();
    }

    pub fn select_all_and_focus(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.anchor = 0;
        self.cursor = self.value.len();
        window.focus(&self.focus_handle);
        cx.notify();
    }

    pub fn focus(&self, window: &mut Window) {
        window.focus(&self.focus_handle);
    }

    pub fn is_focused(&self, window: &Window) -> bool {
        self.focus_handle.is_focused(window)
    }

    fn sel_range(&self) -> std::ops::Range<usize> {
        let a = self.anchor.min(self.value.len());
        let b = self.cursor.min(self.value.len());
        if a <= b { a..b } else { b..a }
    }

    fn prev_char(&self, idx: usize) -> usize {
        if idx == 0 {
            return 0;
        }
        let mut i = idx.min(self.value.len()) - 1;
        while i > 0 && !self.value.is_char_boundary(i) {
            i -= 1;
        }
        i
    }

    fn next_char(&self, idx: usize) -> usize {
        let len = self.value.len();
        if idx >= len {
            return len;
        }
        let mut i = idx + 1;
        while i < len && !self.value.is_char_boundary(i) {
            i += 1;
        }
        i
    }

    fn insert_str(&mut self, s: &str, cx: &mut Context<Self>) {
        let filtered: String = s
            .chars()
            .filter(|c| !c.is_control() && (!self.numeric_only || c.is_ascii_digit()))
            .collect();
        if filtered.is_empty() {
            return;
        }
        let range = self.sel_range();
        if let Some(max) = self.max_len {
            let cur_chars = self.value.chars().count();
            let sel_chars = self.value[range.clone()].chars().count();
            let room = max.saturating_sub(cur_chars.saturating_sub(sel_chars));
            if room == 0 {
                return;
            }
            let clipped: String = filtered.chars().take(room).collect();
            self.value.replace_range(range.clone(), &clipped);
            self.cursor = range.start + clipped.len();
        } else {
            self.value.replace_range(range.clone(), &filtered);
            self.cursor = range.start + filtered.len();
        }
        self.anchor = self.cursor;
        cx.emit(InputEvent::Changed);
        cx.notify();
    }

    fn delete_selection(&mut self, cx: &mut Context<Self>) -> bool {
        let range = self.sel_range();
        if range.is_empty() {
            return false;
        }
        self.value.replace_range(range.clone(), "");
        self.cursor = range.start;
        self.anchor = self.cursor;
        cx.emit(InputEvent::Changed);
        cx.notify();
        true
    }

    fn on_key_down(&mut self, event: &KeyDownEvent, _window: &mut Window, cx: &mut Context<Self>) {
        let ks = &event.keystroke;
        let ctrl = ks.modifiers.control || ks.modifiers.platform;
        let shift = ks.modifiers.shift;

        match ks.key.as_str() {
            "enter" => {
                cx.stop_propagation();
                cx.emit(InputEvent::Submitted(self.value.clone()));
                return;
            }
            "escape" => {
                cx.stop_propagation();
                cx.emit(InputEvent::Escaped);
                return;
            }
            "tab" => {
                cx.stop_propagation();
                cx.emit(InputEvent::Tab(shift));
                return;
            }
            "backspace" => {
                cx.stop_propagation();
                if !self.delete_selection(cx) && self.cursor > 0 {
                    let prev = self.prev_char(self.cursor);
                    self.value.replace_range(prev..self.cursor, "");
                    self.cursor = prev;
                    self.anchor = prev;
                    cx.emit(InputEvent::Changed);
                    cx.notify();
                }
                return;
            }
            "delete" => {
                cx.stop_propagation();
                if !self.delete_selection(cx) && self.cursor < self.value.len() {
                    let next = self.next_char(self.cursor);
                    self.value.replace_range(self.cursor..next, "");
                    self.anchor = self.cursor;
                    cx.emit(InputEvent::Changed);
                    cx.notify();
                }
                return;
            }
            "left" => {
                cx.stop_propagation();
                if !shift && self.anchor != self.cursor {
                    self.cursor = self.sel_range().start;
                    self.anchor = self.cursor;
                } else {
                    self.cursor = self.prev_char(self.cursor);
                    if !shift {
                        self.anchor = self.cursor;
                    }
                }
                cx.notify();
                return;
            }
            "right" => {
                cx.stop_propagation();
                if !shift && self.anchor != self.cursor {
                    self.cursor = self.sel_range().end;
                    self.anchor = self.cursor;
                } else {
                    self.cursor = self.next_char(self.cursor);
                    if !shift {
                        self.anchor = self.cursor;
                    }
                }
                cx.notify();
                return;
            }
            "home" => {
                cx.stop_propagation();
                self.cursor = 0;
                if !shift {
                    self.anchor = 0;
                }
                cx.notify();
                return;
            }
            "end" => {
                cx.stop_propagation();
                self.cursor = self.value.len();
                if !shift {
                    self.anchor = self.cursor;
                }
                cx.notify();
                return;
            }
            "a" if ctrl => {
                cx.stop_propagation();
                self.anchor = 0;
                self.cursor = self.value.len();
                cx.notify();
                return;
            }
            "c" if ctrl => {
                cx.stop_propagation();
                if !self.secure {
                    let r = self.sel_range();
                    if !r.is_empty() {
                        cx.write_to_clipboard(ClipboardItem::new_string(self.value[r].to_string()));
                    }
                }
                return;
            }
            "x" if ctrl => {
                cx.stop_propagation();
                if !self.secure {
                    let r = self.sel_range();
                    if !r.is_empty() {
                        cx.write_to_clipboard(ClipboardItem::new_string(self.value[r].to_string()));
                        self.delete_selection(cx);
                    }
                }
                return;
            }
            "v" if ctrl => {
                cx.stop_propagation();
                if let Some(clip) = cx.read_from_clipboard().and_then(|c| c.text()) {
                    let cleaned = clip.replace(['\r', '\n'], " ");
                    self.insert_str(&cleaned, cx);
                }
                return;
            }
            _ => {}
        }

        if !ctrl && !ks.modifiers.alt {
            if let Some(ch) = &ks.key_char {
                if !ch.is_empty() && !ch.chars().all(|c| c.is_control()) {
                    cx.stop_propagation();
                    self.insert_str(ch, cx);
                    return;
                }
            }
            if ks.key.len() == 1 {
                cx.stop_propagation();
                let ch = if shift { ks.key.to_uppercase() } else { ks.key.clone() };
                self.insert_str(&ch, cx);
            }
        }
    }

    fn display_parts(&self) -> (String, String, String) {
        let masked = self.secure && !self.revealed;
        let to_disp = |s: &str| -> String {
            if masked {
                "\u{2022}".repeat(s.chars().count())
            } else {
                s.to_string()
            }
        };
        let r = self.sel_range();
        let before = to_disp(&self.value[..r.start]);
        let selected = to_disp(&self.value[r.clone()]);
        let after = to_disp(&self.value[r.end..]);
        (before, selected, after)
    }

    pub fn render_with_theme(&self, theme: &Theme, window: &Window, cx: &mut Context<Self>) -> impl IntoElement {
        let focused = self.focus_handle.is_focused(window);
        let empty = self.value.is_empty();
        let (before, selected, after) = self.display_parts();
        let has_sel = !selected.is_empty();
        let text_color: Rgba = theme.ink;
        let caret_color: Rgba = theme.accent;
        let sel_bg: Rgba = theme.accent_soft;

        let mut content = div()
            .flex()
            .flex_row()
            .items_center()
            .w_full()
            .overflow_hidden()
            .whitespace_nowrap()
            .font_family(FONT_UI)
            .text_size(px(self.font_size));

        if self.centered {
            content = content.justify_center();
        }

        if empty {
            if focused {
                content = content.child(div().w(px(1.5)).h(px(self.font_size + 3.0)).bg(caret_color).rounded(px(1.0)));
            }
            if !self.placeholder.is_empty() {
                content = content.child(
                    div()
                        .text_color(theme.ink_subtle)
                        .child(self.placeholder.clone()),
                );
            }
        } else {
            if !before.is_empty() {
                content = content.child(div().text_color(text_color).child(before));
            }
            if has_sel {
                content = content.child(
                    div()
                        .bg(sel_bg)
                        .rounded(px(2.0))
                        .text_color(text_color)
                        .child(selected),
                );
            }
            if focused && !has_sel {
                content = content.child(div().w(px(1.5)).h(px(self.font_size + 3.0)).bg(caret_color).rounded(px(1.0)));
            }
            if !after.is_empty() {
                content = content.child(div().text_color(text_color).child(after));
            }
        }

        div()
            .track_focus(&self.focus_handle)
            .w_full()
            .h_full()
            .flex()
            .items_center()
            .cursor(CursorStyle::IBeam)
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, event: &MouseDownEvent, window, cx| {
                    cx.stop_propagation();
                    let was_focused = this.focus_handle.is_focused(window);
                    window.focus(&this.focus_handle);
                    if event.click_count >= 2 || (this.select_all_on_click && !was_focused) {
                        this.anchor = 0;
                        this.cursor = this.value.len();
                    } else {
                        this.cursor = this.value.len();
                        this.anchor = this.cursor;
                    }
                    cx.notify();
                }),
            )
            .on_key_down(cx.listener(Self::on_key_down))
            .child(content)
    }
}

impl Drop for TextInput {
    fn drop(&mut self) {
        if self.secure {
            unsafe {
                for b in self.value.as_bytes_mut() {
                    std::ptr::write_volatile(b, 0);
                }
            }
        }
    }
}

impl EventEmitter<InputEvent> for TextInput {}

impl Focusable for TextInput {
    fn focus_handle(&self, _cx: &gpui::App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for TextInput {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let mode = cx.try_global::<super::theme::ActiveTheme>().map(|t| t.0).unwrap_or_default();
        let theme = Theme::of(mode);
        self.render_with_theme(&theme, window, cx)
    }
}

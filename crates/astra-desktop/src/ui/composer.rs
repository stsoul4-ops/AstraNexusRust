use std::cell::{Cell, RefCell};
use std::ops::Range;
use std::rc::Rc;
use std::time::Instant;

use gpui::{
    Bounds, ClipboardItem, ContentMask, Context, FontWeight, Hsla, KeyDownEvent, MouseButton,
    Pixels, ShapedLine, SharedString, TextAlign, TextRun, div, fill, point, prelude::*, px, rgba,
};

use crate::ui::prefs::edit_text_on_key_down;
use crate::ui::theme::AstraTheme;
use crate::ui::workspace::{AppScreen, AstraWorkspaceView};

pub const COMPOSER_BLINK_PERIOD_MS: u128 = 530;

/// Cached line geometry captured during prepaint so mouse clicks/drags map accurately to UTF-8 indices.
#[derive(Clone, Debug)]
pub struct ComposerHitLayout {
    pub bounds: Bounds<Pixels>,
    pub line: ShapedLine,
    pub scroll_x: Pixels,
    pub text_len: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ComposerKeyOutcome {
    Ignored,
    /// Caret/selection/clipboard read changed visual state without modifying draft text.
    CursorMoved,
    Changed,
    Submit(String),
}

fn is_grapheme_extend(ch: char) -> bool {
    matches!(
        ch as u32,
        0x0300..=0x036F
            | 0x1AB0..=0x1AFF
            | 0x1DC0..=0x1DFF
            | 0x200D // Zero-Width Joiner
            | 0x20D0..=0x20FF // Combining diacritical marks & keycap (0x20E3)
            | 0xFE00..=0xFE0F // Variation selectors (VS1..VS16)
            | 0xFE20..=0xFE2F
            | 0x1F3FB..=0x1F3FF // Fitzpatrick skin tone modifiers
            | 0xE0100..=0xE01EF
    )
}

fn is_word_char(ch: char) -> bool {
    ch.is_alphanumeric() || ch == '_'
}

pub fn snap_to_char_boundary(text: &str, idx: usize) -> usize {
    let mut i = idx.min(text.len());
    while i > 0 && !text.is_char_boundary(i) {
        i -= 1;
    }
    i
}

pub fn next_grapheme_boundary(text: &str, idx: usize) -> usize {
    let mut i = snap_to_char_boundary(text, idx);
    let Some(first) = text[i..].chars().next() else {
        return text.len();
    };
    i += first.len_utf8();
    while i < text.len() {
        let ch = text[i..].chars().next().unwrap();
        if ch == '\u{200D}' {
            i += ch.len_utf8();
            if let Some(joined) = text[i..].chars().next() {
                i += joined.len_utf8();
            }
            continue;
        }
        if is_grapheme_extend(ch) {
            i += ch.len_utf8();
            continue;
        }
        break;
    }
    i
}

pub fn prev_grapheme_boundary(text: &str, idx: usize) -> usize {
    let mut i = snap_to_char_boundary(text, idx);
    if i == 0 {
        return 0;
    }
    loop {
        let Some((char_start, ch)) = text[..i].char_indices().next_back() else {
            return 0;
        };
        i = char_start;
        if i == 0 {
            return 0;
        }
        if is_grapheme_extend(ch) {
            continue;
        }
        if let Some((zwj_start, '\u{200D}')) = text[..i].char_indices().next_back() {
            i = zwj_start;
            continue;
        }
        return i;
    }
}

pub fn prev_word_boundary(text: &str, idx: usize) -> usize {
    let mut i = snap_to_char_boundary(text, idx);
    while i > 0 {
        let prev = prev_grapheme_boundary(text, i);
        let ch = text[prev..i].chars().next().unwrap_or(' ');
        if is_word_char(ch) {
            break;
        }
        i = prev;
    }
    while i > 0 {
        let prev = prev_grapheme_boundary(text, i);
        let ch = text[prev..i].chars().next().unwrap_or(' ');
        if !is_word_char(ch) {
            break;
        }
        i = prev;
    }
    i
}

pub fn next_word_boundary(text: &str, idx: usize) -> usize {
    let mut i = snap_to_char_boundary(text, idx);
    while i < text.len() {
        let next = next_grapheme_boundary(text, i);
        let ch = text[i..next].chars().next().unwrap_or(' ');
        if is_word_char(ch) {
            break;
        }
        i = next;
    }
    while i < text.len() {
        let next = next_grapheme_boundary(text, i);
        let ch = text[i..next].chars().next().unwrap_or(' ');
        if !is_word_char(ch) {
            break;
        }
        i = next;
    }
    i
}

/// Maps an x offset relative to the start of the shaped single-line text into the nearest
/// UTF-8 grapheme boundary, handling trailing characters and multi-byte/ZWJ clusters accurately.
pub fn closest_index_for_local_x(line: &gpui::LineLayout, text: &str, local_x: Pixels) -> usize {
    if text.is_empty() || local_x <= px(0.0) {
        return 0;
    }
    let mut prev_b = 0usize;
    let mut prev_x = px(0.0);
    while prev_b < text.len() {
        let next_b = next_grapheme_boundary(text, prev_b);
        let next_x = if next_b >= text.len() {
            line.width
        } else {
            line.x_for_index(next_b)
        };
        let midpoint = (prev_x + next_x) * 0.5;
        if local_x <= midpoint {
            return prev_b;
        }
        prev_b = next_b;
        prev_x = next_x;
    }
    text.len()
}

pub fn compute_horizontal_scroll(
    prev_scroll: f32,
    caret_x: f32,
    text_width: f32,
    avail_width: f32,
) -> f32 {
    if avail_width <= 6.0 || text_width <= avail_width - 2.5 {
        return 0.0;
    }
    let max_scroll = (text_width - avail_width + 3.0).max(0.0);
    let mut s = prev_scroll.clamp(0.0, max_scroll);
    if caret_x - s > avail_width - 3.0 {
        s = caret_x - (avail_width - 3.0);
    }
    if caret_x - s < 2.0 {
        s = (caret_x - 2.0).max(0.0);
    }
    s.clamp(0.0, max_scroll)
}

fn matches_shortcut(key: &str, latin: &str, cyrillic: char) -> bool {
    key.eq_ignore_ascii_case(latin)
        || key
            .chars()
            .next()
            .is_some_and(|ch| ch.to_lowercase().next() == Some(cyrillic))
}

/// Stateful UTF-8 single-line text editor buffer with caret, selection range, horizontal scroll,
/// blink cadence, clipboard shortcuts, and mouse hit-test layout.
#[derive(Debug, Clone)]
pub struct ComposerBuffer {
    pub text: String,
    pub cursor: usize,
    pub anchor: usize,
    pub focused: bool,
    pub dragging: bool,
    pub scroll_x: Rc<Cell<f32>>,
    pub last_activity: Instant,
    pub hit_layout: Rc<RefCell<Option<ComposerHitLayout>>>,
}

impl Default for ComposerBuffer {
    fn default() -> Self {
        Self {
            text: String::new(),
            cursor: 0,
            anchor: 0,
            focused: false,
            dragging: false,
            scroll_x: Rc::new(Cell::new(0.0)),
            last_activity: Instant::now(),
            hit_layout: Rc::new(RefCell::new(None)),
        }
    }
}

impl ComposerBuffer {
    fn clamp_offsets(&mut self) {
        self.cursor = snap_to_char_boundary(&self.text, self.cursor);
        self.anchor = snap_to_char_boundary(&self.text, self.anchor);
    }

    pub fn reset_blink(&mut self) {
        self.last_activity = Instant::now();
    }

    pub fn caret_visible(&self) -> bool {
        self.focused
            && (self.last_activity.elapsed().as_millis() / COMPOSER_BLINK_PERIOD_MS)
                .is_multiple_of(2)
    }

    pub fn ms_until_next_blink(&self) -> u64 {
        let rem = COMPOSER_BLINK_PERIOD_MS
            - (self.last_activity.elapsed().as_millis() % COMPOSER_BLINK_PERIOD_MS);
        u64::try_from(rem).unwrap_or(530).max(20)
    }

    pub fn focus(&mut self) {
        self.focused = true;
        self.reset_blink();
    }

    pub fn blur(&mut self) {
        self.focused = false;
        self.dragging = false;
        self.anchor = self.cursor;
    }

    pub fn selection_range(&self) -> Option<Range<usize>> {
        let c = snap_to_char_boundary(&self.text, self.cursor);
        let a = snap_to_char_boundary(&self.text, self.anchor);
        if a == c {
            None
        } else if a < c {
            Some(a..c)
        } else {
            Some(c..a)
        }
    }

    pub fn has_selection(&self) -> bool {
        self.selection_range().is_some()
    }

    pub fn selected_text(&self) -> Option<&str> {
        let range = self.selection_range()?;
        self.text.get(range)
    }

    pub fn set_text(&mut self, text: String) {
        self.text = text;
        self.cursor = self.text.len();
        self.anchor = self.cursor;
        self.scroll_x.set(0.0);
        self.reset_blink();
    }

    pub fn clear(&mut self) {
        self.text.clear();
        self.cursor = 0;
        self.anchor = 0;
        self.dragging = false;
        self.scroll_x.set(0.0);
        self.reset_blink();
    }

    pub fn select_all(&mut self) {
        self.focused = true;
        self.anchor = 0;
        self.cursor = self.text.len();
        self.reset_blink();
    }

    fn delete_active_selection(&mut self) -> bool {
        let Some(range) = self.selection_range() else {
            return false;
        };
        self.text.replace_range(range.clone(), "");
        self.cursor = range.start;
        self.anchor = range.start;
        self.reset_blink();
        true
    }

    pub fn insert_str(&mut self, s: &str) {
        self.clamp_offsets();
        let _ = self.delete_active_selection();
        self.text.insert_str(self.cursor, s);
        self.cursor += s.len();
        self.anchor = self.cursor;
        self.reset_blink();
    }

    pub fn backspace(&mut self, by_word: bool) -> bool {
        self.clamp_offsets();
        if self.delete_active_selection() {
            return true;
        }
        if self.cursor == 0 {
            self.reset_blink();
            return false;
        }
        let target = if by_word {
            prev_word_boundary(&self.text, self.cursor)
        } else {
            prev_grapheme_boundary(&self.text, self.cursor)
        };
        self.text.replace_range(target..self.cursor, "");
        self.cursor = target;
        self.anchor = target;
        self.reset_blink();
        true
    }

    pub fn delete_forward(&mut self, by_word: bool) -> bool {
        self.clamp_offsets();
        if self.delete_active_selection() {
            return true;
        }
        if self.cursor >= self.text.len() {
            self.reset_blink();
            return false;
        }
        let target = if by_word {
            next_word_boundary(&self.text, self.cursor)
        } else {
            next_grapheme_boundary(&self.text, self.cursor)
        };
        self.text.replace_range(self.cursor..target, "");
        self.anchor = self.cursor;
        self.reset_blink();
        true
    }

    pub fn move_left(&mut self, select: bool, by_word: bool) {
        self.clamp_offsets();
        if !select
            && !by_word
            && let Some(sel) = self.selection_range()
        {
            self.cursor = sel.start;
            self.anchor = sel.start;
            self.reset_blink();
            return;
        }
        let next = if by_word {
            prev_word_boundary(&self.text, self.cursor)
        } else {
            prev_grapheme_boundary(&self.text, self.cursor)
        };
        self.cursor = next;
        if !select {
            self.anchor = next;
        }
        self.reset_blink();
    }

    pub fn move_right(&mut self, select: bool, by_word: bool) {
        self.clamp_offsets();
        if !select
            && !by_word
            && let Some(sel) = self.selection_range()
        {
            self.cursor = sel.end;
            self.anchor = sel.end;
            self.reset_blink();
            return;
        }
        let next = if by_word {
            next_word_boundary(&self.text, self.cursor)
        } else {
            next_grapheme_boundary(&self.text, self.cursor)
        };
        self.cursor = next;
        if !select {
            self.anchor = next;
        }
        self.reset_blink();
    }

    pub fn move_home(&mut self, select: bool) {
        self.cursor = 0;
        if !select {
            self.anchor = 0;
        }
        self.reset_blink();
    }

    pub fn move_end(&mut self, select: bool) {
        self.cursor = self.text.len();
        if !select {
            self.anchor = self.cursor;
        }
        self.reset_blink();
    }

    pub fn cut_selection(&mut self) -> Option<String> {
        let range = self.selection_range()?;
        let cut = self.text[range.clone()].to_string();
        self.text.replace_range(range.clone(), "");
        self.cursor = range.start;
        self.anchor = range.start;
        self.reset_blink();
        Some(cut)
    }

    pub fn set_cursor_from_window_x(&mut self, window_x: Pixels, extend_selection: bool) {
        let idx = if let Some(layout) = self.hit_layout.borrow().as_ref() {
            if layout.text_len == self.text.len() {
                let local_x = window_x - layout.bounds.left() + layout.scroll_x;
                closest_index_for_local_x(&layout.line, &self.text, local_x)
            } else {
                self.text.len()
            }
        } else {
            self.text.len()
        };
        self.cursor = idx;
        if !extend_selection {
            self.anchor = idx;
        }
        self.reset_blink();
    }

    pub fn handle_key_down<V: 'static>(
        &mut self,
        event: &KeyDownEvent,
        cx: &mut Context<V>,
    ) -> ComposerKeyOutcome {
        let key = event.keystroke.key.as_str();
        let mods = event.keystroke.modifiers;
        let ctrl_or_cmd = (mods.platform || mods.control) && !mods.alt;

        if ctrl_or_cmd {
            if matches_shortcut(key, "a", 'ф') {
                self.select_all();
                return ComposerKeyOutcome::CursorMoved;
            }
            if matches_shortcut(key, "c", 'с') {
                if let Some(selected) = self.selected_text() {
                    cx.write_to_clipboard(ClipboardItem::new_string(selected.to_string()));
                    self.reset_blink();
                    return ComposerKeyOutcome::CursorMoved;
                }
                return ComposerKeyOutcome::Ignored;
            }
            if matches_shortcut(key, "x", 'ч') {
                if let Some(cut) = self.cut_selection() {
                    self.focused = true;
                    cx.write_to_clipboard(ClipboardItem::new_string(cut));
                    return ComposerKeyOutcome::Changed;
                }
                return ComposerKeyOutcome::Ignored;
            }
            if matches_shortcut(key, "v", 'м') {
                if let Some(clip) = cx.read_from_clipboard().and_then(|item| item.text()) {
                    let clean = clip.replace("\r\n", " ").replace(['\r', '\n'], " ");
                    if !clean.is_empty() {
                        self.focused = true;
                        self.insert_str(&clean);
                        return ComposerKeyOutcome::Changed;
                    }
                }
                return ComposerKeyOutcome::Ignored;
            }
        }

        // Ignore unhandled modifier shortcuts (except Ctrl+Left/Right/Backspace/Delete & Shift).
        if mods.platform || mods.alt {
            return ComposerKeyOutcome::Ignored;
        }

        match key {
            "enter" if !mods.shift && !mods.control => {
                let submitted = self.text.trim().to_string();
                if submitted.is_empty() {
                    ComposerKeyOutcome::Ignored
                } else {
                    self.clear();
                    ComposerKeyOutcome::Submit(submitted)
                }
            }
            "left" => {
                if !self.focused && self.text.is_empty() {
                    return ComposerKeyOutcome::Ignored;
                }
                self.focused = true;
                self.move_left(mods.shift, mods.control);
                ComposerKeyOutcome::CursorMoved
            }
            "right" => {
                if !self.focused && self.text.is_empty() {
                    return ComposerKeyOutcome::Ignored;
                }
                self.focused = true;
                self.move_right(mods.shift, mods.control);
                ComposerKeyOutcome::CursorMoved
            }
            "home" => {
                if !self.focused && self.text.is_empty() {
                    return ComposerKeyOutcome::Ignored;
                }
                self.focused = true;
                self.move_home(mods.shift);
                ComposerKeyOutcome::CursorMoved
            }
            "end" => {
                if !self.focused && self.text.is_empty() {
                    return ComposerKeyOutcome::Ignored;
                }
                self.focused = true;
                self.move_end(mods.shift);
                ComposerKeyOutcome::CursorMoved
            }
            "backspace" => {
                if !self.focused && self.text.is_empty() {
                    return ComposerKeyOutcome::Ignored;
                }
                self.focused = true;
                if self.backspace(mods.control) {
                    ComposerKeyOutcome::Changed
                } else {
                    ComposerKeyOutcome::CursorMoved
                }
            }
            "delete" => {
                if !self.focused && self.text.is_empty() {
                    return ComposerKeyOutcome::Ignored;
                }
                self.focused = true;
                if self.delete_forward(mods.control) {
                    ComposerKeyOutcome::Changed
                } else {
                    ComposerKeyOutcome::CursorMoved
                }
            }
            "escape" => {
                if self.has_selection() {
                    self.anchor = self.cursor;
                    self.reset_blink();
                    ComposerKeyOutcome::CursorMoved
                } else if self.focused {
                    self.blur();
                    ComposerKeyOutcome::CursorMoved
                } else {
                    ComposerKeyOutcome::Ignored
                }
            }
            "space" if !mods.control => {
                self.focused = true;
                self.insert_str(" ");
                ComposerKeyOutcome::Changed
            }
            _ => {
                if mods.control {
                    return ComposerKeyOutcome::Ignored;
                }
                if let Some(ref ch) = event.keystroke.key_char
                    && !ch.is_empty()
                    && !ch.chars().all(char::is_control)
                {
                    let clean = ch.replace(['\r', '\n'], "");
                    if !clean.is_empty() {
                        self.focused = true;
                        self.insert_str(&clean);
                        return ComposerKeyOutcome::Changed;
                    }
                }
                ComposerKeyOutcome::Ignored
            }
        }
    }

    pub fn take_trimmed(&mut self) -> Option<String> {
        let trimmed = self.text.trim().to_string();
        if trimmed.is_empty() {
            None
        } else {
            self.clear();
            Some(trimmed)
        }
    }
}

pub struct ComposerCanvasPaint {
    line: Option<ShapedLine>,
    line_height: Pixels,
    font_size: Pixels,
    caret_x: Pixels,
    scroll_x: Pixels,
    selection: Option<Range<usize>>,
    focused: bool,
    caret_visible: bool,
}

#[allow(clippy::too_many_arguments)]
pub fn render_composer_text_canvas(
    text: String,
    placeholder: &'static str,
    cursor: usize,
    selection: Option<Range<usize>>,
    focused: bool,
    caret_visible: bool,
    scroll_x_cell: Rc<Cell<f32>>,
    hit_layout: Rc<RefCell<Option<ComposerHitLayout>>>,
) -> gpui::Canvas<ComposerCanvasPaint> {
    let font_size = AstraTheme::scaled_px(14.0);
    let line_height = px((f32::from(font_size) * 1.45).ceil());

    gpui::canvas(
        move |bounds, window, _cx| {
            let text_style = window.text_style();
            let font = text_style.font();
            let caret_color = AstraTheme::text_primary();

            let (line_opt, caret_x, new_scroll_x) = if text.is_empty() {
                scroll_x_cell.set(0.0);
                if focused {
                    // Focused & empty: hide placeholder so the thin blinking caret at x=0 signals input readiness cleanly.
                    (None, px(0.0), px(0.0))
                } else {
                    let ph_str: SharedString = placeholder.into();
                    let run = TextRun {
                        len: ph_str.len(),
                        font,
                        color: Hsla::from(AstraTheme::text_muted()),
                        background_color: None,
                        underline: None,
                        strikethrough: None,
                    };
                    let shaped = window
                        .text_system()
                        .shape_line(ph_str, font_size, &[run], None);
                    (Some(shaped), px(0.0), px(0.0))
                }
            } else {
                let text_shared: SharedString = text.clone().into();
                let run = TextRun {
                    len: text_shared.len(),
                    font,
                    color: Hsla::from(caret_color),
                    background_color: None,
                    underline: None,
                    strikethrough: None,
                };
                let shaped = window
                    .text_system()
                    .shape_line(text_shared, font_size, &[run], None);
                let cx_px = shaped.x_for_index(cursor.min(text.len()));
                let next_scroll = compute_horizontal_scroll(
                    scroll_x_cell.get(),
                    f32::from(cx_px),
                    f32::from(shaped.width()),
                    f32::from(bounds.size.width),
                );
                scroll_x_cell.set(next_scroll);
                (Some(shaped), cx_px, px(next_scroll))
            };

            *hit_layout.borrow_mut() = Some(ComposerHitLayout {
                bounds,
                line: line_opt.clone().unwrap_or_default(),
                scroll_x: if text.is_empty() {
                    px(0.0)
                } else {
                    new_scroll_x
                },
                text_len: text.len(),
            });

            ComposerCanvasPaint {
                line: line_opt,
                line_height,
                font_size,
                caret_x,
                scroll_x: new_scroll_x,
                selection,
                focused,
                caret_visible,
            }
        },
        move |bounds, state, window, cx| {
            window.with_content_mask(Some(ContentMask { bounds }), |window| {
                let text_x = bounds.left() - state.scroll_x;
                let text_origin = point(text_x, bounds.top());

                if let (Some(line), Some(sel)) = (&state.line, &state.selection) {
                    let sel_left = text_x + line.x_for_index(sel.start);
                    let sel_right = text_x + line.x_for_index(sel.end);
                    let sel_w = (sel_right - sel_left).max(px(4.0));
                    let sel_h = px((f32::from(state.font_size) * 1.24)
                        .clamp(14.0, f32::from(state.line_height)));
                    let sel_y = bounds.top() + (bounds.size.height - sel_h) * 0.5;
                    let mut sel_col: Hsla = AstraTheme::accent_primary_hover().into();
                    sel_col.a = 0.42;
                    window.paint_quad(
                        fill(
                            Bounds {
                                origin: point(sel_left, sel_y),
                                size: gpui::size(sel_w, sel_h),
                            },
                            sel_col,
                        )
                        .corner_radii(px(4.0)),
                    );
                }

                if let Some(ref line) = state.line {
                    let _ = line.paint(
                        text_origin,
                        state.line_height,
                        TextAlign::Left,
                        None,
                        window,
                        cx,
                    );
                }

                if state.focused && state.caret_visible {
                    let caret_w = px(1.75);
                    let caret_h = px((f32::from(state.font_size) * 1.22)
                        .clamp(14.0, f32::from(state.line_height)));
                    let caret_y = bounds.top() + (bounds.size.height - caret_h) * 0.5;
                    let min_x = bounds.left();
                    let max_x = (bounds.right() - caret_w).max(min_x);
                    let caret_x = (text_x + state.caret_x).clamp(min_x, max_x);
                    window.paint_quad(
                        fill(
                            Bounds {
                                origin: point(caret_x, caret_y),
                                size: gpui::size(caret_w, caret_h),
                            },
                            AstraTheme::text_primary(),
                        )
                        .corner_radii(px(1.0)),
                    );
                }
            });
        },
    )
    .w_full()
    .h(line_height)
}

// ============================================================================
// Poll Creation Modal + Composer "+" Action Menu
// ============================================================================

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PollCreateField {
    Question,
    Option(usize),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PollModalKeyOutcome {
    Ignored,
    Changed,
    Close,
    Submit,
}

#[derive(Debug, Clone)]
pub struct PollCreateModalState {
    pub question: String,
    pub options: Vec<String>,
    pub multiple: bool,
    pub anonymous: bool,
    pub active_input: PollCreateField,
    pub submitting: bool,
    pub error: Option<String>,
}

impl Default for PollCreateModalState {
    fn default() -> Self {
        Self {
            question: String::new(),
            options: vec![String::new(), String::new()],
            multiple: false,
            anonymous: false,
            active_input: PollCreateField::Question,
            submitting: false,
            error: None,
        }
    }
}

impl PollCreateModalState {
    pub fn valid_options(&self) -> Vec<String> {
        self.options
            .iter()
            .map(|o| o.trim().to_string())
            .filter(|o| !o.is_empty())
            .collect()
    }

    pub fn can_submit(&self) -> bool {
        !self.submitting && !self.question.trim().is_empty() && self.valid_options().len() >= 2
    }

    pub fn add_option(&mut self) {
        if self.options.len() < 6 {
            let idx = self.options.len();
            self.options.push(String::new());
            self.active_input = PollCreateField::Option(idx);
        }
    }

    pub fn remove_option(&mut self, idx: usize) {
        if self.options.len() <= 2 || idx >= self.options.len() {
            return;
        }
        self.options.remove(idx);
        if let PollCreateField::Option(cur) = self.active_input
            && cur >= self.options.len()
        {
            self.active_input = PollCreateField::Option(self.options.len() - 1);
        }
    }

    pub fn handle_key_down(
        &mut self,
        event: &KeyDownEvent,
        cx: &mut Context<AstraWorkspaceView>,
    ) -> PollModalKeyOutcome {
        let key = event.keystroke.key.as_str();
        if key == "escape" {
            return if self.submitting {
                PollModalKeyOutcome::Ignored
            } else {
                PollModalKeyOutcome::Close
            };
        }
        if key == "tab" {
            self.active_input = match self.active_input {
                PollCreateField::Question => PollCreateField::Option(0),
                PollCreateField::Option(idx) => {
                    if idx + 1 < self.options.len() {
                        PollCreateField::Option(idx + 1)
                    } else {
                        PollCreateField::Question
                    }
                }
            };
            return PollModalKeyOutcome::Changed;
        }
        if key == "enter" && !event.keystroke.modifiers.shift {
            return if self.can_submit() {
                PollModalKeyOutcome::Submit
            } else {
                PollModalKeyOutcome::Ignored
            };
        }
        let changed = match self.active_input {
            PollCreateField::Question => {
                edit_text_on_key_down(&mut self.question, event, 220, false, cx)
            }
            PollCreateField::Option(idx) => self
                .options
                .get_mut(idx)
                .is_some_and(|opt| edit_text_on_key_down(opt, event, 120, false, cx)),
        };
        if changed {
            self.error = None;
            PollModalKeyOutcome::Changed
        } else {
            PollModalKeyOutcome::Ignored
        }
    }
}

pub fn render_composer_plus_menu(
    anchor_bounds: Option<Bounds<Pixels>>,
    viewport_height: Pixels,
    games_expanded: bool,
    is_e2ee_dm: bool,
    uploading: bool,
    cx: &mut Context<AstraWorkspaceView>,
) -> gpui::AnyElement {
    let bottom_px = anchor_bounds
        .map(|b| (f32::from(viewport_height - b.top()) + 8.0).max(66.0))
        .unwrap_or(68.0);
    let left_px = anchor_bounds
        .map(|b| f32::from(b.left()).max(12.0))
        .unwrap_or(280.0);

    let mut card = div()
        .id("composer-plus-popover")
        .absolute()
        .bottom(px(bottom_px))
        .left(px(left_px))
        .occlude()
        .w(px(276.0))
        .p(px(7.0))
        .rounded(px(18.0))
        .shadow(AstraTheme::center_island_shadows())
        .overflow_hidden()
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_mouse_move(cx.listener(|this, ev, _window, cx| {
            this.handle_glass_cursor_move(ev, cx);
        }))
        .flex()
        .flex_col()
        .gap(px(4.0))
        .child(AstraTheme::glass_backdrop_layer(
            gpui::Corners::all(px(18.0)),
            AstraTheme::modal_glass_params(),
        ))
        .child(
            div()
                .id("plus-menu-file")
                .px_3()
                .py(px(8.0))
                .rounded(px(11.0))
                .cursor_pointer()
                .hover(|s| s.bg(AstraTheme::active_channel_bg()))
                .flex()
                .items_center()
                .gap(px(10.0))
                .on_click(cx.listener(|this, _, _, cx| {
                    if let AppScreen::Workspace(ref mut w) = this.screen {
                        w.composer_plus_menu_open = false;
                        w.composer_games_submenu_open = false;
                    }
                    this.trigger_pick_attachment(cx);
                }))
                .child(div().text_sm().child("📎"))
                .child(
                    div()
                        .min_w_0()
                        .flex_1()
                        .flex()
                        .flex_col()
                        .child(
                            div()
                                .text_xs()
                                .font_weight(FontWeight::BOLD)
                                .text_color(AstraTheme::text_primary())
                                .child(if uploading {
                                    "Загрузка вложения..."
                                } else {
                                    "Фото / видео / файл"
                                }),
                        )
                        .child(
                            div()
                                .text_size(px(10.5))
                                .text_color(AstraTheme::text_secondary())
                                .child("Выбрать файл с компьютера"),
                        ),
                ),
        )
        .child(
            div()
                .id("plus-menu-poll")
                .px_3()
                .py(px(8.0))
                .rounded(px(11.0))
                .cursor_pointer()
                .hover(|s| s.bg(AstraTheme::active_channel_bg()))
                .flex()
                .items_center()
                .gap(px(10.0))
                .on_click(cx.listener(move |this, _, _, cx| {
                    if let AppScreen::Workspace(ref mut w) = this.screen {
                        w.composer_plus_menu_open = false;
                        w.composer_games_submenu_open = false;
                        w.composer.blur();
                        if is_e2ee_dm {
                            this.set_status_banner("Опросы недоступны в секретных E2EE-чатах", cx);
                        } else {
                            w.poll_modal = Some(PollCreateModalState::default());
                        }
                        cx.notify();
                    }
                }))
                .child(div().text_sm().child("📊"))
                .child(
                    div()
                        .min_w_0()
                        .flex_1()
                        .flex()
                        .flex_col()
                        .child(
                            div()
                                .text_xs()
                                .font_weight(FontWeight::BOLD)
                                .text_color(AstraTheme::text_primary())
                                .child("Опрос"),
                        )
                        .child(
                            div()
                                .text_size(px(10.5))
                                .text_color(AstraTheme::text_secondary())
                                .child(if is_e2ee_dm {
                                    "Недоступно в E2EE-чате"
                                } else {
                                    "Вопрос и до 6 вариантов ответа"
                                }),
                        ),
                ),
        )
        .child(
            div()
                .id("plus-menu-games-toggle")
                .px_3()
                .py(px(8.0))
                .rounded(px(11.0))
                .cursor_pointer()
                .bg(if games_expanded {
                    AstraTheme::active_channel_bg()
                } else {
                    rgba(0x00000000)
                })
                .hover(|s| s.bg(AstraTheme::active_channel_bg()))
                .flex()
                .items_center()
                .justify_between()
                .gap(px(10.0))
                .on_click(cx.listener(|this, _, _, cx| {
                    if let AppScreen::Workspace(ref mut w) = this.screen {
                        w.composer_games_submenu_open = !w.composer_games_submenu_open;
                        cx.notify();
                    }
                }))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(10.0))
                        .child(div().text_sm().child("🎮"))
                        .child(
                            div()
                                .flex()
                                .flex_col()
                                .child(
                                    div()
                                        .text_xs()
                                        .font_weight(FontWeight::BOLD)
                                        .text_color(AstraTheme::text_primary())
                                        .child("Игры / мини-игры"),
                                )
                                .child(
                                    div()
                                        .text_size(px(10.5))
                                        .text_color(AstraTheme::text_secondary())
                                        .child("Крестики-нолики, монетка, шар"),
                                ),
                        ),
                )
                .child(
                    div()
                        .text_xs()
                        .text_color(AstraTheme::text_secondary())
                        .child(if games_expanded { "▾" } else { "▸" }),
                ),
        );

    if games_expanded {
        card = card
            .child(div().my(px(2.0)).h(px(1.0)).bg(AstraTheme::divider()))
            .child(
                div()
                    .pl_2()
                    .flex()
                    .flex_col()
                    .gap(px(3.0))
                    .child(render_plus_game_item(
                        "plus-game-ttt",
                        "❌",
                        "Крестики-нолики",
                        cx.listener(|this, _, _, cx| {
                            if let AppScreen::Workspace(ref mut w) = this.screen {
                                w.composer_plus_menu_open = false;
                                w.composer_games_submenu_open = false;
                            }
                            this.trigger_create_tic_tac_toe(cx);
                        }),
                    ))
                    .child(render_plus_game_item(
                        "plus-game-coin",
                        "🪙",
                        "Монетка (Орёл / Решка)",
                        cx.listener(|this, _, _, cx| {
                            if let AppScreen::Workspace(ref mut w) = this.screen {
                                w.composer_plus_menu_open = false;
                                w.composer_games_submenu_open = false;
                            }
                            this.trigger_quick_chat_command("/coin", cx);
                        }),
                    ))
                    .child(render_plus_game_item(
                        "plus-game-roll",
                        "🎲",
                        "Случайное число (1–100)",
                        cx.listener(|this, _, _, cx| {
                            if let AppScreen::Workspace(ref mut w) = this.screen {
                                w.composer_plus_menu_open = false;
                                w.composer_games_submenu_open = false;
                            }
                            this.trigger_quick_chat_command("/roll 100", cx);
                        }),
                    ))
                    .child(render_plus_game_item(
                        "plus-game-8ball",
                        "🎱",
                        "Магический шар (/8ball)",
                        cx.listener(|this, _, _, cx| {
                            if let AppScreen::Workspace(ref mut w) = this.screen {
                                w.composer_plus_menu_open = false;
                                w.composer_games_submenu_open = false;
                                w.composer.set_text("/8ball ".to_string());
                                w.composer.focus();
                            }
                            this.ensure_composer_blink_loop(cx);
                            cx.notify();
                        }),
                    )),
            );
    }

    div()
        .id("composer-plus-overlay")
        .absolute()
        .inset_0()
        .child(
            div()
                .id("composer-plus-backdrop")
                .absolute()
                .inset_0()
                .on_mouse_move(cx.listener(|this, ev, _window, cx| {
                    this.handle_glass_cursor_move(ev, cx);
                }))
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, _, _, cx| {
                        if let AppScreen::Workspace(ref mut w) = this.screen {
                            w.composer_plus_menu_open = false;
                            w.composer_games_submenu_open = false;
                            cx.notify();
                        }
                    }),
                ),
        )
        .child(card)
        .into_any_element()
}

fn render_plus_game_item(
    id: &'static str,
    icon: &'static str,
    label: &'static str,
    on_click: impl Fn(&gpui::ClickEvent, &mut gpui::Window, &mut gpui::App) + 'static,
) -> gpui::Stateful<gpui::Div> {
    div()
        .id(id)
        .px_3()
        .py(px(6.0))
        .rounded(px(9.0))
        .cursor_pointer()
        .hover(|s| s.bg(AstraTheme::pill_hover()))
        .flex()
        .items_center()
        .gap(px(8.0))
        .text_xs()
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(AstraTheme::text_light())
        .on_click(on_click)
        .child(icon)
        .child(label)
}

pub fn render_poll_create_modal(
    state: &PollCreateModalState,
    cx: &mut Context<AstraWorkspaceView>,
) -> gpui::AnyElement {
    let can_submit = state.can_submit();
    let q_focused = state.active_input == PollCreateField::Question;
    let opt_count = state.options.len();

    div()
        .id("poll-modal-root")
        .absolute()
        .inset_0()
        .flex()
        .items_center()
        .justify_center()
        .child(
            div()
                .id("poll-modal-backdrop")
                .absolute()
                .inset_0()
                .bg(AstraTheme::modal_backdrop())
                .on_mouse_move(cx.listener(|this, ev, _window, cx| {
                    this.handle_glass_cursor_move(ev, cx);
                }))
                .on_click(cx.listener(|this, _, _, cx| {
                    if let AppScreen::Workspace(ref mut w) = this.screen
                        && w.poll_modal.as_ref().is_some_and(|p| !p.submitting)
                    {
                        w.poll_modal = None;
                        cx.notify();
                    }
                })),
        )
        .child(
            div()
                .id("poll-modal-card")
                .relative()
                .occlude()
                .w(px(440.0))
                .p_5()
                .rounded(px(22.0))
                .shadow(AstraTheme::center_island_shadows())
                .overflow_hidden()
                .on_mouse_move(cx.listener(|this, ev, _window, cx| {
                    this.handle_glass_cursor_move(ev, cx);
                }))
                .flex()
                .flex_col()
                .gap_3()
                .child(AstraTheme::glass_backdrop_layer(
                    gpui::Corners::all(px(22.0)),
                    AstraTheme::modal_glass_params(),
                ))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap_2()
                                .text_sm()
                                .font_weight(FontWeight::EXTRA_BOLD)
                                .text_color(AstraTheme::text_primary())
                                .child("📊")
                                .child("Создать опрос"),
                        )
                        .child(
                            div()
                                .id("btn-close-poll-modal")
                                .size(px(28.0))
                                .rounded_full()
                                .cursor_pointer()
                                .bg(AstraTheme::pill_idle())
                                .hover(|s| s.bg(AstraTheme::pill_hover()))
                                .flex()
                                .items_center()
                                .justify_center()
                                .text_xs()
                                .text_color(AstraTheme::text_light())
                                .on_click(cx.listener(|this, _, _, cx| {
                                    if let AppScreen::Workspace(ref mut w) = this.screen
                                        && w.poll_modal.as_ref().is_some_and(|p| !p.submitting)
                                    {
                                        w.poll_modal = None;
                                        cx.notify();
                                    }
                                }))
                                .child("✕"),
                        ),
                )
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap_1()
                        .child(
                            div()
                                .text_size(px(11.0))
                                .font_weight(FontWeight::BOLD)
                                .text_color(AstraTheme::text_secondary())
                                .child("Вопрос"),
                        )
                        .child(
                            div()
                                .id("poll-input-question")
                                .px_3()
                                .py(px(8.0))
                                .rounded(px(12.0))
                                .cursor_text()
                                .bg(AstraTheme::input_recessed())
                                .border_1()
                                .border_color(if q_focused {
                                    AstraTheme::accent_primary_hover()
                                } else {
                                    AstraTheme::divider()
                                })
                                .text_xs()
                                .text_color(if state.question.is_empty() && !q_focused {
                                    AstraTheme::text_muted()
                                } else {
                                    AstraTheme::text_primary()
                                })
                                .on_click(cx.listener(|this, _, _, cx| {
                                    if let AppScreen::Workspace(ref mut w) = this.screen
                                        && let Some(ref mut pm) = w.poll_modal
                                    {
                                        pm.active_input = PollCreateField::Question;
                                        cx.notify();
                                    }
                                }))
                                .child(if state.question.is_empty() && !q_focused {
                                    "О чём спросить участников?".to_string()
                                } else if q_focused {
                                    format!("{}▎", state.question)
                                } else {
                                    state.question.clone()
                                }),
                        ),
                )
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(6.0))
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .justify_between()
                                .child(
                                    div()
                                        .text_size(px(11.0))
                                        .font_weight(FontWeight::BOLD)
                                        .text_color(AstraTheme::text_secondary())
                                        .child(format!("Варианты ответа ({opt_count}/6)")),
                                )
                                .when(opt_count < 6, |hdr| {
                                    hdr.child(
                                        div()
                                            .id("poll-add-option")
                                            .cursor_pointer()
                                            .text_size(px(11.0))
                                            .font_weight(FontWeight::BOLD)
                                            .text_color(AstraTheme::accent_primary_light())
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                if let AppScreen::Workspace(ref mut w) = this.screen
                                                    && let Some(ref mut pm) = w.poll_modal
                                                {
                                                    pm.add_option();
                                                    cx.notify();
                                                }
                                            }))
                                            .child("+ Добавить вариант"),
                                    )
                                }),
                        )
                        .children(state.options.iter().enumerate().map(|(idx, val)| {
                            let is_foc = state.active_input == PollCreateField::Option(idx);
                            div()
                                .flex()
                                .items_center()
                                .gap(px(6.0))
                                .child(
                                    div()
                                        .id(SharedString::from(format!("poll-opt-{idx}")))
                                        .flex_1()
                                        .min_w_0()
                                        .px_3()
                                        .py(px(7.0))
                                        .rounded(px(11.0))
                                        .cursor_text()
                                        .bg(AstraTheme::input_recessed())
                                        .border_1()
                                        .border_color(if is_foc {
                                            AstraTheme::accent_primary_hover()
                                        } else {
                                            AstraTheme::divider()
                                        })
                                        .text_xs()
                                        .text_color(if val.is_empty() && !is_foc {
                                            AstraTheme::text_muted()
                                        } else {
                                            AstraTheme::text_primary()
                                        })
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            if let AppScreen::Workspace(ref mut w) = this.screen
                                                && let Some(ref mut pm) = w.poll_modal
                                            {
                                                pm.active_input = PollCreateField::Option(idx);
                                                cx.notify();
                                            }
                                        }))
                                        .child(if val.is_empty() && !is_foc {
                                            format!("Вариант {}", idx + 1)
                                        } else if is_foc {
                                            format!("{val}▎")
                                        } else {
                                            val.clone()
                                        }),
                                )
                                .when(opt_count > 2, |row| {
                                    row.child(
                                        div()
                                            .id(SharedString::from(format!("poll-opt-rm-{idx}")))
                                            .size(px(28.0))
                                            .flex_shrink_0()
                                            .rounded(px(9.0))
                                            .cursor_pointer()
                                            .bg(AstraTheme::pill_idle())
                                            .hover(|s| s.bg(AstraTheme::danger_soft_bg()))
                                            .flex()
                                            .items_center()
                                            .justify_center()
                                            .text_xs()
                                            .text_color(AstraTheme::text_secondary())
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                if let AppScreen::Workspace(ref mut w) = this.screen
                                                    && let Some(ref mut pm) = w.poll_modal
                                                {
                                                    pm.remove_option(idx);
                                                    cx.notify();
                                                }
                                            }))
                                            .child("✕"),
                                    )
                                })
                        })),
                )
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(6.0))
                        .child(render_poll_toggle(
                            "poll-toggle-multiple",
                            "Несколько вариантов ответа",
                            state.multiple,
                            cx.listener(|this, _, _, cx| {
                                if let AppScreen::Workspace(ref mut w) = this.screen
                                    && let Some(ref mut pm) = w.poll_modal
                                {
                                    pm.multiple = !pm.multiple;
                                    cx.notify();
                                }
                            }),
                        ))
                        .child(render_poll_toggle(
                            "poll-toggle-anon",
                            "Анонимный опрос",
                            state.anonymous,
                            cx.listener(|this, _, _, cx| {
                                if let AppScreen::Workspace(ref mut w) = this.screen
                                    && let Some(ref mut pm) = w.poll_modal
                                {
                                    pm.anonymous = !pm.anonymous;
                                    cx.notify();
                                }
                            }),
                        )),
                )
                .when_some(state.error.as_ref(), |col, err| {
                    col.child(
                        div()
                            .px_3()
                            .py(px(6.0))
                            .rounded(px(10.0))
                            .bg(AstraTheme::danger_soft_bg())
                            .text_xs()
                            .text_color(AstraTheme::danger_text())
                            .child(format!("⚠️ {err}")),
                    )
                })
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_end()
                        .gap_2()
                        .pt_1()
                        .child(
                            div()
                                .id("poll-btn-cancel")
                                .px_4()
                                .py(px(8.0))
                                .rounded(px(12.0))
                                .cursor_pointer()
                                .bg(AstraTheme::pill_idle())
                                .hover(|s| s.bg(AstraTheme::pill_hover()))
                                .text_xs()
                                .font_weight(FontWeight::BOLD)
                                .text_color(AstraTheme::text_light())
                                .on_click(cx.listener(|this, _, _, cx| {
                                    if let AppScreen::Workspace(ref mut w) = this.screen
                                        && w.poll_modal.as_ref().is_some_and(|p| !p.submitting)
                                    {
                                        w.poll_modal = None;
                                        cx.notify();
                                    }
                                }))
                                .child("Отмена"),
                        )
                        .child(
                            div()
                                .id("poll-btn-submit")
                                .px_4()
                                .py(px(8.0))
                                .rounded(px(12.0))
                                .cursor_pointer()
                                .bg(if can_submit {
                                    AstraTheme::accent_primary()
                                } else {
                                    AstraTheme::pill_idle()
                                })
                                .when(can_submit, |b| {
                                    b.hover(|s| s.bg(AstraTheme::accent_primary_hover()))
                                })
                                .text_xs()
                                .font_weight(FontWeight::BOLD)
                                .text_color(if can_submit {
                                    AstraTheme::text_primary()
                                } else {
                                    AstraTheme::text_muted()
                                })
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.submit_poll_modal(cx);
                                }))
                                .child(if state.submitting {
                                    "Создание..."
                                } else {
                                    "Создать опрос"
                                }),
                        ),
                ),
        )
        .into_any_element()
}

fn render_poll_toggle(
    id: &'static str,
    label: &'static str,
    checked: bool,
    on_click: impl Fn(&gpui::ClickEvent, &mut gpui::Window, &mut gpui::App) + 'static,
) -> gpui::Stateful<gpui::Div> {
    div()
        .id(id)
        .px_3()
        .py(px(6.0))
        .rounded(px(10.0))
        .cursor_pointer()
        .bg(if checked {
            AstraTheme::active_channel_bg()
        } else {
            AstraTheme::input_recessed()
        })
        .border_1()
        .border_color(if checked {
            AstraTheme::accent_primary()
        } else {
            AstraTheme::divider()
        })
        .flex()
        .items_center()
        .justify_between()
        .text_xs()
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(AstraTheme::text_light())
        .on_click(on_click)
        .child(label)
        .child(
            div()
                .text_xs()
                .font_weight(FontWeight::BOLD)
                .text_color(if checked {
                    AstraTheme::accent_primary_light()
                } else {
                    AstraTheme::text_muted()
                })
                .child(if checked { "✓" } else { "○" }),
        )
}

pub fn render_unencrypted_dm_banner(message: &str, confirmed: bool) -> gpui::Div {
    let mut row = div()
        .mx_4()
        .mb_1()
        .px_3()
        .py(px(6.0))
        .rounded(px(12.0))
        .bg(AstraTheme::warn_soft_bg())
        .border_1()
        .border_color(rgba(0xf59e0b55))
        .flex()
        .flex_wrap()
        .items_center()
        .justify_between()
        .gap_2()
        .child(
            div()
                .min_w_0()
                .flex_1()
                .text_xs()
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(AstraTheme::warn_text())
                .child(format!("⚠️ {message}")),
        );
    if confirmed {
        row = row.child(
            div()
                .flex_shrink_0()
                .text_size(px(10.5))
                .text_color(AstraTheme::text_secondary())
                .child("отправка подтверждена"),
        );
    }
    row
}

pub struct UnencryptedDmConfirmView<'a> {
    pub peer_name: &'a str,
    pub reason_banner: &'a str,
    pub preview_label: &'a str,
}

pub fn render_unencrypted_dm_confirm_modal(
    props: UnencryptedDmConfirmView<'_>,
    cx: &mut Context<AstraWorkspaceView>,
) -> gpui::AnyElement {
    div()
        .id("unencrypted-dm-confirm-modal-root")
        .absolute()
        .inset_0()
        .flex()
        .items_center()
        .justify_center()
        .child(
            div()
                .id("unencrypted-dm-confirm-backdrop")
                .absolute()
                .inset_0()
                .bg(AstraTheme::modal_backdrop())
                .occlude()
                .on_mouse_move(cx.listener(|this, ev, _window, cx| {
                    this.handle_glass_cursor_move(ev, cx);
                }))
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, _, _, cx| {
                        cx.stop_propagation();
                        if let AppScreen::Workspace(ref mut w) = this.screen {
                            w.confirm_unencrypted_dm = None;
                            cx.notify();
                        }
                    }),
                ),
        )
        .child(
            div()
                .id("unencrypted-dm-confirm-card")
                .relative()
                .occlude()
                .w(px(450.0))
                .max_w(px(490.0))
                .p_5()
                .rounded(px(22.0))
                .shadow(AstraTheme::center_island_shadows())
                .overflow_hidden()
                .border_1()
                .border_color(AstraTheme::glass_contour())
                .on_mouse_move(cx.listener(|this, ev, _window, cx| {
                    this.handle_glass_cursor_move(ev, cx);
                }))
                .on_mouse_down(MouseButton::Left, |_, _, cx| {
                    cx.stop_propagation();
                })
                .flex()
                .flex_col()
                .gap_3()
                .child(AstraTheme::glass_backdrop_layer(
                    gpui::Corners::all(px(22.0)),
                    AstraTheme::modal_glass_params(),
                ))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap_2()
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap_2()
                                .text_sm()
                                .font_weight(FontWeight::EXTRA_BOLD)
                                .text_color(AstraTheme::warn_text())
                                .child("⚠️")
                                .child("Отправка без шифрования E2EE"),
                        )
                        .child(
                            div()
                                .id("btn-close-unencrypted-dm-confirm")
                                .size(px(28.0))
                                .rounded_full()
                                .cursor_pointer()
                                .bg(AstraTheme::pill_idle())
                                .hover(|s| s.bg(AstraTheme::pill_hover()))
                                .flex()
                                .items_center()
                                .justify_center()
                                .text_xs()
                                .text_color(AstraTheme::text_secondary())
                                .on_click(cx.listener(|this, _, _, cx| {
                                    if let AppScreen::Workspace(ref mut w) = this.screen {
                                        w.confirm_unencrypted_dm = None;
                                        cx.notify();
                                    }
                                }))
                                .child("✕"),
                        ),
                )
                .child(
                    div()
                        .w_full()
                        .min_w_0()
                        .text_xs()
                        .text_color(AstraTheme::text_light())
                        .child(format!(
                            "У собеседника {} отсутствует или недействителен публичный ключ E2EE. Это и последующие сообщения в данном ЛС до появления ключа будут отправлены открытым текстом.",
                            props.peer_name
                        )),
                )
                .child(
                    div()
                        .w_full()
                        .min_w_0()
                        .px_3()
                        .py(px(7.0))
                        .rounded(px(10.0))
                        .bg(AstraTheme::warn_soft_bg())
                        .border_1()
                        .border_color(rgba(0xf59e0b44))
                        .text_xs()
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(AstraTheme::warn_text())
                        .child(props.reason_banner.to_string()),
                )
                .child(
                    div()
                        .p_3()
                        .rounded(px(12.0))
                        .bg(AstraTheme::input_recessed())
                        .border_1()
                        .border_color(AstraTheme::divider())
                        .text_xs()
                        .text_color(AstraTheme::text_secondary())
                        .child(props.preview_label.to_string()),
                )
                .child(
                    div()
                        .text_xs()
                        .text_color(AstraTheme::text_muted())
                        .child("Нажмите «Отправить без E2EE» (Enter) или отмените отправку (Esc)."),
                )
                .child(
                    div()
                        .pt_1()
                        .flex()
                        .items_center()
                        .justify_end()
                        .gap_2()
                        .child(
                            div()
                                .id("btn-cancel-unencrypted-dm")
                                .px_4()
                                .py(px(7.0))
                                .rounded_full()
                                .cursor_pointer()
                                .bg(AstraTheme::pill_idle())
                                .hover(|s| s.bg(AstraTheme::pill_hover()))
                                .border_1()
                                .border_color(AstraTheme::glass_contour())
                                .text_xs()
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(AstraTheme::text_secondary())
                                .on_click(cx.listener(|this, _, _, cx| {
                                    if let AppScreen::Workspace(ref mut w) = this.screen {
                                        w.confirm_unencrypted_dm = None;
                                        cx.notify();
                                    }
                                }))
                                .child("Отмена"),
                        )
                        .child(
                            div()
                                .id("btn-confirm-unencrypted-dm")
                                .px_4()
                                .py(px(7.0))
                                .rounded_full()
                                .cursor_pointer()
                                .bg(AstraTheme::accent_tspu_warn())
                                .hover(|s| s.opacity(0.9))
                                .text_xs()
                                .font_weight(FontWeight::BOLD)
                                .text_color(AstraTheme::bg_void())
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.confirm_unencrypted_dm_send_now(cx);
                                }))
                                .child("Отправить без E2EE"),
                        ),
                ),
        )
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::{GlyphId, LineLayout, ShapedGlyph, ShapedGlyphs, ShapedRun, point};

    #[test]
    fn composer_inserts_backspaces_and_deletes_in_middle_utf8_cyrillic_and_emoji() {
        let mut buf = ComposerBuffer::default();
        buf.insert_str("Привет мир");
        assert_eq!(buf.cursor, "Привет мир".len());

        // Move left across "мир" (6 bytes) + space (1 byte)
        for _ in 0..4 {
            buf.move_left(false, false);
        }
        assert_eq!(&buf.text[..buf.cursor], "Привет");
        assert_eq!(&buf.text[buf.cursor..], " мир");

        // Insert UTF-8 Cyrillic + emoji in the middle
        buf.insert_str(", 🚀");
        assert_eq!(buf.text, "Привет, 🚀 мир");
        assert_eq!(&buf.text[..buf.cursor], "Привет, 🚀");

        // Backspace deletes the 4-byte emoji atomically
        assert!(buf.backspace(false));
        assert_eq!(buf.text, "Привет,  мир");
        assert_eq!(&buf.text[..buf.cursor], "Привет, ");

        // Delete removes the space to the right of cursor
        assert!(buf.delete_forward(false));
        assert_eq!(buf.text, "Привет, мир");
        assert_eq!(&buf.text[..buf.cursor], "Привет, ");

        // Verify Home / End & edge deletes
        buf.move_home(false);
        assert_eq!(buf.cursor, 0);
        assert!(!buf.backspace(false));
        assert!(buf.delete_forward(false));
        assert_eq!(buf.text, "ривет, мир");

        buf.move_end(false);
        assert_eq!(buf.cursor, buf.text.len());
        assert!(!buf.delete_forward(false));
    }

    #[test]
    fn composer_zwj_emoji_and_combining_graphemes_match_forward_and_backward() {
        let sample = "А👨‍💻Б👍🏽Вй\u{0306}Г❤️!";
        let mut fwd = vec![0usize];
        let mut i = 0;
        while i < sample.len() {
            i = next_grapheme_boundary(sample, i);
            fwd.push(i);
        }
        let mut bwd = vec![sample.len()];
        let mut j = sample.len();
        while j > 0 {
            j = prev_grapheme_boundary(sample, j);
            bwd.push(j);
        }
        bwd.reverse();
        assert_eq!(fwd, bwd);

        let mut buf = ComposerBuffer::default();
        buf.insert_str("Hi👨‍💻Ok");
        buf.move_left(false, false); // before 'k'
        buf.move_left(false, false); // before 'O'
        assert!(buf.backspace(false)); // deletes entire ZWJ family/tech cluster
        assert_eq!(buf.text, "HiOk");
    }

    #[test]
    fn composer_selection_ctrl_a_shift_word_and_cut_replace() {
        let mut buf = ComposerBuffer::default();
        buf.insert_str("Привет Astra Nexus");

        // Ctrl+A selects all and typing replaces everything
        buf.select_all();
        assert_eq!(buf.selected_text(), Some("Привет Astra Nexus"));
        buf.insert_str("Новое");
        assert_eq!(buf.text, "Новое");
        assert!(!buf.has_selection());

        // Word navigation + Shift selection + Backspace on selection
        buf.insert_str(" слово тест");
        assert_eq!(buf.text, "Новое слово тест");
        buf.move_left(true, true); // selects "тест"
        assert_eq!(buf.selected_text(), Some("тест"));
        assert_eq!(buf.cut_selection().as_deref(), Some("тест"));
        assert_eq!(buf.text, "Новое слово ");

        // Shift+Home selects everything left of cursor and Delete removes selection
        buf.move_home(true);
        assert_eq!(buf.selected_text(), Some("Новое слово "));
        assert!(buf.delete_forward(false));
        assert_eq!(buf.text, "");
        assert_eq!(buf.cursor, 0);

        // Home/End with Shift from middle
        buf.insert_str("abcdef");
        for _ in 0..3 {
            buf.move_left(false, false);
        }
        buf.move_end(true);
        assert_eq!(buf.selected_text(), Some("def"));
        buf.move_left(false, false); // collapses selection to start
        assert!(!buf.has_selection());
        assert_eq!(buf.cursor, 3);
    }

    #[test]
    fn composer_hit_testing_midpoint_and_horizontal_scroll() {
        let text = "А🚀я";
        // Byte offsets: 'А' [0..2), '🚀' [2..6), 'я' [6..8)
        let glyphs = ShapedGlyphs::from_vec(vec![
            ShapedGlyph {
                id: GlyphId(1),
                position: point(px(0.0), px(0.0)),
                index: 0,
                is_emoji: false,
            },
            ShapedGlyph {
                id: GlyphId(2),
                position: point(px(10.0), px(0.0)),
                index: 2,
                is_emoji: true,
            },
            ShapedGlyph {
                id: GlyphId(3),
                position: point(px(26.0), px(0.0)),
                index: 6,
                is_emoji: false,
            },
        ]);
        let layout = LineLayout {
            font_size: px(14.0),
            width: px(36.0),
            ascent: px(12.0),
            descent: px(4.0),
            runs: vec![ShapedRun {
                font_id: gpui::FontId(0),
                glyphs,
            }],
            len: text.len(),
        };

        assert_eq!(closest_index_for_local_x(&layout, text, px(-5.0)), 0);
        assert_eq!(closest_index_for_local_x(&layout, text, px(3.0)), 0);
        assert_eq!(closest_index_for_local_x(&layout, text, px(8.0)), 2);
        assert_eq!(closest_index_for_local_x(&layout, text, px(14.0)), 2);
        assert_eq!(closest_index_for_local_x(&layout, text, px(22.0)), 6);
        assert_eq!(closest_index_for_local_x(&layout, text, px(28.0)), 6);
        assert_eq!(closest_index_for_local_x(&layout, text, px(33.0)), 8);

        assert_eq!(compute_horizontal_scroll(0.0, 50.0, 100.0, 200.0), 0.0);
        let s_end = compute_horizontal_scroll(0.0, 250.0, 250.0, 120.0);
        assert!(s_end > 125.0);
        let s_back = compute_horizontal_scroll(s_end, 20.0, 250.0, 120.0);
        assert!(s_back <= 18.0);
    }

    #[test]
    fn poll_create_modal_validation_and_options_lifecycle() {
        let mut st = PollCreateModalState::default();
        assert!(!st.can_submit());
        st.question = "Идём играть?".into();
        st.options[0] = "Да".into();
        assert!(!st.can_submit());
        st.options[1] = "Нет".into();
        assert!(st.can_submit());
        st.add_option();
        assert_eq!(st.options.len(), 3);
        st.remove_option(2);
        assert_eq!(st.options.len(), 2);
        st.remove_option(0); // keeps minimum 2 options
        assert_eq!(st.options.len(), 2);
    }
}

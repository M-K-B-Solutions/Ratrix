//! Reusable 100% pure-monochrome GPUI text input supporting IME, selection, and password masking.

use std::{ops::Range, path::PathBuf};

use gpui::{
    actions, div, fill, point, prelude::*, px, size, App, Bounds, ClipboardEntry, ClipboardItem,
    ContentMask, Context, CursorStyle, Element, ElementId, ElementInputHandler, Entity,
    EntityInputHandler, EventEmitter, FocusHandle, Focusable, GlobalElementId, IntoElement,
    KeyBinding, LayoutId, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, PaintQuad,
    Pixels, Point, ShapedLine, SharedString, Style, TextAlign, TextRun, UTF16Selection,
    UnderlineStyle, Window,
};
use ratrix_theme::{palette, spacing, typography};

use crate::{components::text_buffer::TextBuffer, style::mono_rgb};

actions!(
    mono_text_input,
    [
        Backspace,
        Delete,
        DeleteWordBackward,
        Left,
        Right,
        WordLeft,
        WordRight,
        SelectLeft,
        SelectRight,
        SelectHome,
        SelectEnd,
        SelectAll,
        Home,
        End,
        Paste,
        Cut,
        Copy,
        SubmitInput,
        InsertNewline,
        TabNext,
        TabPrev,
        MoveUp,
        MoveDown,
    ]
);

/// Registers Linux/Windows keybindings scoped exclusively to `MonoTextInput`.
pub fn bind_text_input_keys(cx: &mut App) {
    let ctx = Some("MonoTextInput");
    cx.bind_keys([
        KeyBinding::new("backspace", Backspace, ctx),
        KeyBinding::new("delete", Delete, ctx),
        KeyBinding::new("ctrl-backspace", DeleteWordBackward, ctx),
        KeyBinding::new("left", Left, ctx),
        KeyBinding::new("right", Right, ctx),
        KeyBinding::new("ctrl-left", WordLeft, ctx),
        KeyBinding::new("ctrl-right", WordRight, ctx),
        KeyBinding::new("shift-left", SelectLeft, ctx),
        KeyBinding::new("shift-right", SelectRight, ctx),
        KeyBinding::new("shift-home", SelectHome, ctx),
        KeyBinding::new("shift-end", SelectEnd, ctx),
        KeyBinding::new("ctrl-a", SelectAll, ctx),
        KeyBinding::new("home", Home, ctx),
        KeyBinding::new("end", End, ctx),
        KeyBinding::new("ctrl-v", Paste, ctx),
        KeyBinding::new("ctrl-x", Cut, ctx),
        KeyBinding::new("ctrl-c", Copy, ctx),
        KeyBinding::new("enter", SubmitInput, ctx),
        KeyBinding::new("shift-enter", InsertNewline, ctx),
        KeyBinding::new("tab", TabNext, ctx),
        KeyBinding::new("shift-tab", TabPrev, ctx),
        KeyBinding::new("up", MoveUp, ctx),
        KeyBinding::new("down", MoveDown, ctx),
    ]);
}

/// High-level events emitted by [`MonoTextInput`] to parent GPUI views.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InputEvent {
    Changed,
    CursorMoved,
    Submit,
    ShiftSubmit,
    TabNext,
    TabPrev,
    MoveUp,
    MoveDown,
    PasteImage {
        bytes: Vec<u8>,
        format_hint: Option<String>,
    },
    PasteFiles(Vec<PathBuf>),
}

/// Pure-monochrome GPUI text input implementing [`EntityInputHandler`], supporting
/// single-line masked/unmasked fields and auto-growing multiline composers (`Shift+Enter`).
pub struct MonoTextInput {
    focus_handle: FocusHandle,
    buffer: TextBuffer,
    placeholder: SharedString,
    monospace: bool,
    multiline: bool,
    bordered: bool,
    error_highlight: bool,
    accepts_image_paste: bool,
    last_layout: Option<ShapedLine>,
    last_lines: Vec<(Range<usize>, ShapedLine)>,
    last_bounds: Option<Bounds<Pixels>>,
    scroll_offset_x: Pixels,
    scroll_offset_y: Pixels,
    is_selecting: bool,
}

impl MonoTextInput {
    pub fn new(
        placeholder: impl Into<SharedString>,
        masked: bool,
        monospace: bool,
        cx: &mut Context<Self>,
    ) -> Self {
        Self {
            focus_handle: cx.focus_handle(),
            buffer: TextBuffer::new(masked),
            placeholder: placeholder.into(),
            monospace,
            multiline: false,
            bordered: true,
            error_highlight: false,
            accepts_image_paste: false,
            last_layout: None,
            last_lines: Vec::new(),
            last_bounds: None,
            scroll_offset_x: px(0.0),
            scroll_offset_y: px(0.0),
            is_selecting: false,
        }
    }

    pub fn new_multiline(
        placeholder: impl Into<SharedString>,
        monospace: bool,
        cx: &mut Context<Self>,
    ) -> Self {
        Self {
            focus_handle: cx.focus_handle(),
            buffer: TextBuffer::new(false),
            placeholder: placeholder.into(),
            monospace,
            multiline: true,
            bordered: true,
            error_highlight: false,
            accepts_image_paste: false,
            last_layout: None,
            last_lines: Vec::new(),
            last_bounds: None,
            scroll_offset_x: px(0.0),
            scroll_offset_y: px(0.0),
            is_selecting: false,
        }
    }

    pub fn with_initial_text(
        initial: impl Into<String>,
        placeholder: impl Into<SharedString>,
        masked: bool,
        monospace: bool,
        cx: &mut Context<Self>,
    ) -> Self {
        Self {
            focus_handle: cx.focus_handle(),
            buffer: TextBuffer::with_text(initial, masked),
            placeholder: placeholder.into(),
            monospace,
            multiline: false,
            bordered: true,
            error_highlight: false,
            accepts_image_paste: false,
            last_layout: None,
            last_lines: Vec::new(),
            last_bounds: None,
            scroll_offset_x: px(0.0),
            scroll_offset_y: px(0.0),
            is_selecting: false,
        }
    }

    /// Configures whether the input draws its own `1px` frame (`true`) or sits borderless inside an enclosing shell (`false`).
    pub fn with_border(mut self, bordered: bool) -> Self {
        self.bordered = bordered;
        self
    }

    /// Highlights the input frame with a high-contrast `2px` `#FFFFFF` monochrome border to
    /// signal validation errors without using color.
    pub fn with_error_highlight(mut self, highlighted: bool) -> Self {
        self.error_highlight = highlighted;
        self
    }

    #[inline]
    pub fn has_error_highlight(&self) -> bool {
        self.error_highlight
    }

    pub fn set_error_highlight(&mut self, highlighted: bool, cx: &mut Context<Self>) {
        if self.error_highlight != highlighted {
            self.error_highlight = highlighted;
            cx.notify();
        }
    }

    /// Enables emitting [`InputEvent::PasteImage`] / [`InputEvent::PasteFiles`] when `Ctrl+V`
    /// encounters non-text clipboard entries.
    pub fn with_image_paste(mut self, enabled: bool) -> Self {
        self.accepts_image_paste = enabled;
        self
    }

    #[inline]
    pub fn is_focused(&self, window: &Window) -> bool {
        self.focus_handle.is_focused(window)
    }

    #[inline]
    pub fn text(&self) -> &str {
        self.buffer.content()
    }

    #[inline]
    pub fn cursor_offset(&self) -> usize {
        self.buffer.cursor_offset()
    }

    #[inline]
    pub fn has_selection(&self) -> bool {
        !self.buffer.selected_range().is_empty()
    }

    pub fn replace_byte_range(
        &mut self,
        range: Range<usize>,
        replacement: &str,
        cx: &mut Context<Self>,
    ) {
        let utf16_range = self.buffer.range_to_utf16(&range);
        self.buffer.replace_range(Some(utf16_range), replacement);
        cx.emit(InputEvent::Changed);
        cx.notify();
    }

    #[inline]
    pub fn is_masked(&self) -> bool {
        self.buffer.is_masked()
    }

    pub fn set_masked(&mut self, masked: bool, cx: &mut Context<Self>) {
        self.buffer.set_masked(masked);
        cx.notify();
    }

    pub fn set_placeholder(
        &mut self,
        placeholder: impl Into<SharedString>,
        cx: &mut Context<Self>,
    ) {
        self.placeholder = placeholder.into();
        cx.notify();
    }

    pub fn set_text(&mut self, text: impl Into<String>, cx: &mut Context<Self>) {
        self.buffer.set_text(text);
        self.scroll_offset_x = px(0.0);
        self.scroll_offset_y = px(0.0);
        cx.emit(InputEvent::Changed);
        cx.notify();
    }

    /// Replaces the text buffer without emitting [`InputEvent::Changed`] (used for room-switch
    /// draft hydration so typing indicators and echo `SetRoomDraft`s are not triggered).
    pub fn set_text_silent(&mut self, text: impl Into<String>, cx: &mut Context<Self>) {
        self.buffer.set_text(text);
        self.scroll_offset_x = px(0.0);
        self.scroll_offset_y = px(0.0);
        cx.notify();
    }

    pub fn clear(&mut self, cx: &mut Context<Self>) {
        self.buffer.clear();
        self.scroll_offset_x = px(0.0);
        self.scroll_offset_y = px(0.0);
        cx.emit(InputEvent::Changed);
        cx.notify();
    }

    /// Moves the caret one line up in multiline mode (explicitly invoked by parent views
    /// only when autocomplete is inactive, preserving Guard #2).
    pub fn move_line_up(&mut self, cx: &mut Context<Self>) -> bool {
        if !self.multiline {
            return false;
        }
        if self.buffer.move_vertical(-1) {
            cx.emit(InputEvent::CursorMoved);
            cx.notify();
            true
        } else {
            false
        }
    }

    /// Moves the caret one line down in multiline mode (explicitly invoked by parent views
    /// only when autocomplete is inactive, preserving Guard #2).
    pub fn move_line_down(&mut self, cx: &mut Context<Self>) -> bool {
        if !self.multiline {
            return false;
        }
        if self.buffer.move_vertical(1) {
            cx.emit(InputEvent::CursorMoved);
            cx.notify();
            true
        } else {
            false
        }
    }

    pub fn focus(&self, window: &mut Window, cx: &mut App) {
        self.focus_handle.focus(window, cx);
    }

    fn backspace(&mut self, _: &Backspace, _window: &mut Window, cx: &mut Context<Self>) {
        self.buffer.delete_backward();
        cx.emit(InputEvent::Changed);
        cx.notify();
    }

    fn delete(&mut self, _: &Delete, _window: &mut Window, cx: &mut Context<Self>) {
        self.buffer.delete_forward();
        cx.emit(InputEvent::Changed);
        cx.notify();
    }

    fn delete_word_backward(
        &mut self,
        _: &DeleteWordBackward,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.buffer.delete_word_backward();
        cx.emit(InputEvent::Changed);
        cx.notify();
    }

    fn left(&mut self, _: &Left, _window: &mut Window, cx: &mut Context<Self>) {
        self.buffer.move_left();
        cx.emit(InputEvent::CursorMoved);
        cx.notify();
    }

    fn right(&mut self, _: &Right, _window: &mut Window, cx: &mut Context<Self>) {
        self.buffer.move_right();
        cx.emit(InputEvent::CursorMoved);
        cx.notify();
    }

    fn word_left(&mut self, _: &WordLeft, _window: &mut Window, cx: &mut Context<Self>) {
        self.buffer.move_word_left();
        cx.emit(InputEvent::CursorMoved);
        cx.notify();
    }

    fn word_right(&mut self, _: &WordRight, _window: &mut Window, cx: &mut Context<Self>) {
        self.buffer.move_word_right();
        cx.emit(InputEvent::CursorMoved);
        cx.notify();
    }

    fn select_left(&mut self, _: &SelectLeft, _window: &mut Window, cx: &mut Context<Self>) {
        self.buffer.select_left();
        cx.notify();
    }

    fn select_right(&mut self, _: &SelectRight, _window: &mut Window, cx: &mut Context<Self>) {
        self.buffer.select_right();
        cx.notify();
    }

    fn select_home(&mut self, _: &SelectHome, _window: &mut Window, cx: &mut Context<Self>) {
        self.buffer.select_home();
        cx.notify();
    }

    fn select_end(&mut self, _: &SelectEnd, _window: &mut Window, cx: &mut Context<Self>) {
        self.buffer.select_end();
        cx.notify();
    }

    fn select_all(&mut self, _: &SelectAll, _window: &mut Window, cx: &mut Context<Self>) {
        self.buffer.select_all();
        cx.notify();
    }

    fn home(&mut self, _: &Home, _window: &mut Window, cx: &mut Context<Self>) {
        self.buffer.move_to(0);
        cx.emit(InputEvent::CursorMoved);
        cx.notify();
    }

    fn end(&mut self, _: &End, _window: &mut Window, cx: &mut Context<Self>) {
        self.buffer.move_to(self.buffer.content().len());
        cx.emit(InputEvent::CursorMoved);
        cx.notify();
    }

    fn paste(&mut self, _: &Paste, _window: &mut Window, cx: &mut Context<Self>) {
        let Some(item) = cx.read_from_clipboard() else {
            return;
        };
        if self.accepts_image_paste {
            if let Some(image) = item.entries().iter().find_map(|entry| match entry {
                ClipboardEntry::Image(img) => Some(img),
                _ => None,
            }) {
                cx.emit(InputEvent::PasteImage {
                    bytes: image.bytes.clone(),
                    format_hint: Some(image.format.mime_type().to_owned()),
                });
                return;
            }
        }
        if let Some(text) = item.text() {
            let clean = if self.multiline {
                text.replace("\r\n", "\n").replace('\r', "\n")
            } else {
                text.replace(['\r', '\n'], " ")
            };
            self.buffer.replace_range(None, &clean);
            cx.emit(InputEvent::Changed);
            cx.notify();
            return;
        }
        if self.accepts_image_paste {
            let paths: Vec<PathBuf> = item
                .entries()
                .iter()
                .filter_map(|entry| match entry {
                    ClipboardEntry::ExternalPaths(ext) => Some(ext.paths().iter().cloned()),
                    _ => None,
                })
                .flatten()
                .collect();
            if !paths.is_empty() {
                cx.emit(InputEvent::PasteFiles(paths));
            }
        }
    }

    fn copy(&mut self, _: &Copy, _window: &mut Window, cx: &mut Context<Self>) {
        if self.buffer.is_masked() {
            return;
        }
        let selected = self.buffer.selected_text();
        if !selected.is_empty() {
            cx.write_to_clipboard(ClipboardItem::new_string(selected.to_owned()));
        }
    }

    fn cut(&mut self, _: &Cut, _window: &mut Window, cx: &mut Context<Self>) {
        if self.buffer.is_masked() {
            return;
        }
        let selected = self.buffer.selected_text();
        if !selected.is_empty() {
            cx.write_to_clipboard(ClipboardItem::new_string(selected.to_owned()));
            self.buffer.replace_range(None, "");
            cx.emit(InputEvent::Changed);
            cx.notify();
        }
    }

    fn submit(&mut self, _: &SubmitInput, _window: &mut Window, cx: &mut Context<Self>) {
        cx.emit(InputEvent::Submit);
    }

    fn insert_newline(&mut self, _: &InsertNewline, _window: &mut Window, cx: &mut Context<Self>) {
        if !self.multiline {
            cx.emit(InputEvent::ShiftSubmit);
            return;
        }
        self.buffer.replace_range(None, "\n");
        cx.emit(InputEvent::Changed);
        cx.notify();
    }

    fn tab_next(&mut self, _: &TabNext, _window: &mut Window, cx: &mut Context<Self>) {
        cx.emit(InputEvent::TabNext);
    }

    fn tab_prev(&mut self, _: &TabPrev, _window: &mut Window, cx: &mut Context<Self>) {
        cx.emit(InputEvent::TabPrev);
    }

    fn move_up(&mut self, _: &MoveUp, _window: &mut Window, cx: &mut Context<Self>) {
        cx.emit(InputEvent::MoveUp);
    }

    fn move_down(&mut self, _: &MoveDown, _window: &mut Window, cx: &mut Context<Self>) {
        cx.emit(InputEvent::MoveDown);
    }

    fn on_mouse_down(
        &mut self,
        event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.focus_handle.focus(window, cx);
        self.is_selecting = true;
        let offset = self.raw_index_for_mouse_position(event.position);
        if event.modifiers.shift {
            self.buffer.select_to(offset);
        } else {
            self.buffer.move_to(offset);
        }
        cx.emit(InputEvent::CursorMoved);
        cx.notify();
    }

    fn on_mouse_up(&mut self, _: &MouseUpEvent, _window: &mut Window, _cx: &mut Context<Self>) {
        self.is_selecting = false;
    }

    fn on_mouse_move(
        &mut self,
        event: &MouseMoveEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.is_selecting {
            let offset = self.raw_index_for_mouse_position(event.position);
            self.buffer.select_to(offset);
            cx.notify();
        }
    }

    fn raw_index_for_mouse_position(&self, position: Point<Pixels>) -> usize {
        if self.buffer.is_empty() {
            return 0;
        }
        let Some(bounds) = self.last_bounds.as_ref() else {
            return 0;
        };
        if position.y < bounds.top() {
            return 0;
        }
        if position.y > bounds.bottom() {
            return self.buffer.content().len();
        }
        if self.multiline && !self.last_lines.is_empty() {
            let line_h = px(typography::LINE_HEIGHT_INPUT);
            let rel_y = position.y - bounds.top() + self.scroll_offset_y;
            let raw_idx = if rel_y <= px(0.0) {
                0
            } else {
                (rel_y / line_h).floor() as usize
            };
            let line_idx = raw_idx.min(self.last_lines.len().saturating_sub(1));
            let (ref range, ref shaped) = self.last_lines[line_idx];
            let x_in_line = (position.x - bounds.left()).max(px(0.0));
            let col = shaped.closest_index_for_x(x_in_line);
            return (range.start + col).min(range.end);
        }
        let Some(line) = self.last_layout.as_ref() else {
            return 0;
        };
        let x_in_line = position.x - bounds.left() + self.scroll_offset_x;
        let display_idx = line.closest_index_for_x(x_in_line);
        self.buffer.display_index_to_raw(display_idx)
    }
}

impl EventEmitter<InputEvent> for MonoTextInput {}

impl Focusable for MonoTextInput {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl EntityInputHandler for MonoTextInput {
    fn text_for_range(
        &mut self,
        range_utf16: Range<usize>,
        actual_range: &mut Option<Range<usize>>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<String> {
        let (actual_utf16, text) = self.buffer.text_for_utf16_range(range_utf16);
        actual_range.replace(actual_utf16);
        Some(text)
    }

    fn selected_text_range(
        &mut self,
        _ignore_disabled_input: bool,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<UTF16Selection> {
        Some(UTF16Selection {
            range: self.buffer.range_to_utf16(&self.buffer.selected_range()),
            reversed: self.buffer.selection_reversed(),
        })
    }

    fn marked_text_range(
        &self,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<Range<usize>> {
        self.buffer
            .marked_range()
            .as_ref()
            .map(|r| self.buffer.range_to_utf16(r))
    }

    fn unmark_text(&mut self, _window: &mut Window, _cx: &mut Context<Self>) {
        self.buffer.unmark();
    }

    fn replace_text_in_range(
        &mut self,
        range_utf16: Option<Range<usize>>,
        new_text: &str,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.buffer.replace_range(range_utf16, new_text);
        cx.emit(InputEvent::Changed);
        cx.notify();
    }

    fn replace_and_mark_text_in_range(
        &mut self,
        range_utf16: Option<Range<usize>>,
        new_text: &str,
        new_selected_range_utf16: Option<Range<usize>>,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.buffer
            .replace_and_mark(range_utf16, new_text, new_selected_range_utf16);
        cx.emit(InputEvent::Changed);
        cx.notify();
    }

    fn bounds_for_range(
        &mut self,
        range_utf16: Range<usize>,
        bounds: Bounds<Pixels>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<Bounds<Pixels>> {
        let raw_range = self.buffer.range_from_utf16(&range_utf16);
        if self.multiline && !self.last_lines.is_empty() {
            let line_h = px(typography::LINE_HEIGHT_INPUT);
            for (idx, (range, shaped)) in self.last_lines.iter().enumerate() {
                if raw_range.start >= range.start && raw_range.start <= range.end {
                    let s_col = raw_range.start.saturating_sub(range.start);
                    let e_col = raw_range.end.min(range.end).saturating_sub(range.start);
                    let top = bounds.top() + line_h * (idx as f32) - self.scroll_offset_y;
                    return Some(Bounds::from_corners(
                        point(bounds.left() + shaped.x_for_index(s_col), top),
                        point(bounds.left() + shaped.x_for_index(e_col), top + line_h),
                    ));
                }
            }
            return None;
        }
        let last_layout = self.last_layout.as_ref()?;
        let start_disp = self.buffer.raw_index_to_display(raw_range.start);
        let end_disp = self.buffer.raw_index_to_display(raw_range.end);
        Some(Bounds::from_corners(
            point(
                bounds.left() + last_layout.x_for_index(start_disp) - self.scroll_offset_x,
                bounds.top(),
            ),
            point(
                bounds.left() + last_layout.x_for_index(end_disp) - self.scroll_offset_x,
                bounds.bottom(),
            ),
        ))
    }

    fn character_index_for_point(
        &mut self,
        pt: Point<Pixels>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<usize> {
        let line_point = self.last_bounds?.localize(&pt)?;
        if self.multiline && !self.last_lines.is_empty() {
            let line_h = px(typography::LINE_HEIGHT_INPUT);
            let rel_y = line_point.y + self.scroll_offset_y;
            let raw_idx = if rel_y <= px(0.0) {
                0
            } else {
                (rel_y / line_h).floor() as usize
            };
            let line_idx = raw_idx.min(self.last_lines.len().saturating_sub(1));
            let (ref range, ref shaped) = self.last_lines[line_idx];
            let col = shaped.index_for_x(line_point.x)?;
            let raw_offset = (range.start + col).min(range.end);
            return Some(self.buffer.offset_to_utf16(raw_offset));
        }
        let last_layout = self.last_layout.as_ref()?;
        let disp_idx = last_layout.index_for_x(line_point.x + self.scroll_offset_x)?;
        let raw_idx = self.buffer.display_index_to_raw(disp_idx);
        Some(self.buffer.offset_to_utf16(raw_idx))
    }
}

struct MonoTextElement {
    input: Entity<MonoTextInput>,
}

struct PrepaintLine {
    range: Range<usize>,
    shaped: ShapedLine,
    origin_y: Pixels,
}

struct PrepaintState {
    multiline: bool,
    line: Option<ShapedLine>,
    lines: Vec<PrepaintLine>,
    cursor: Option<PaintQuad>,
    selections: Vec<PaintQuad>,
    scroll_offset_x: Pixels,
    scroll_offset_y: Pixels,
}

impl Element for MonoTextElement {
    type RequestLayoutState = ();
    type PrepaintState = PrepaintState;

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static core::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&gpui::InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        let mut style = Style::default();
        style.size.width = gpui::relative(1.0).into();
        let input = self.input.read(cx);
        if input.multiline {
            let visible_lines = input.buffer.line_count().clamp(1, 5) as f32;
            style.size.height = px(typography::LINE_HEIGHT_INPUT * visible_lines).into();
        } else {
            style.size.height = window.line_height().into();
        }
        (window.request_layout(style, [], cx), ())
    }

    fn prepaint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&gpui::InspectorElementId>,
        bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        window: &mut Window,
        cx: &mut App,
    ) -> Self::PrepaintState {
        let input = self.input.read(cx);
        let is_empty = input.buffer.is_empty();
        let style = window.text_style();
        let text_color = if is_empty {
            mono_rgb(palette::TEXT_MUTED).into()
        } else {
            style.color
        };
        let font_size = style.font_size.to_pixels(window.rem_size());
        let selection_bg = crate::style::mono_rgba(palette::BORDER_STRONG, 0x88);

        if input.multiline {
            let line_h = px(typography::LINE_HEIGHT_INPUT);
            if is_empty {
                let placeholder = input.placeholder.clone();
                let run = TextRun {
                    len: placeholder.len(),
                    font: style.font(),
                    color: text_color,
                    background_color: None,
                    underline: None,
                    strikethrough: None,
                };
                let shaped = window
                    .text_system()
                    .shape_line(placeholder, font_size, &[run], None);
                let cursor = Some(fill(
                    Bounds::new(point(bounds.left(), bounds.top()), size(px(2.0), line_h)),
                    mono_rgb(palette::PURE_WHITE),
                ));
                return PrepaintState {
                    multiline: true,
                    line: Some(shaped),
                    lines: Vec::new(),
                    cursor,
                    selections: Vec::new(),
                    scroll_offset_x: px(0.0),
                    scroll_offset_y: px(0.0),
                };
            }

            let content = input.buffer.content();
            let line_ranges = input.buffer.line_ranges();
            let total_lines = line_ranges.len();
            let (cursor_line_idx, cursor_col) = input.buffer.cursor_line_and_col();
            let selected = input.buffer.selected_range();
            let marked = input.buffer.marked_range();

            let visible_height = bounds.size.height.max(line_h);
            let total_height = line_h * (total_lines as f32);
            let max_scroll_y = (total_height - visible_height).max(px(0.0));
            let mut scroll_offset_y = input.scroll_offset_y.clamp(px(0.0), max_scroll_y);
            let cursor_top = line_h * (cursor_line_idx as f32);
            let cursor_bottom = cursor_top + line_h;
            if cursor_bottom - scroll_offset_y > visible_height {
                scroll_offset_y = (cursor_bottom - visible_height).clamp(px(0.0), max_scroll_y);
            } else if cursor_top < scroll_offset_y {
                scroll_offset_y = cursor_top.clamp(px(0.0), max_scroll_y);
            }

            let mut prepaint_lines = Vec::with_capacity(total_lines);
            let mut selections = Vec::new();
            let mut cursor = None;

            for (idx, range) in line_ranges.into_iter().enumerate() {
                let slice_str = &content[range.clone()];
                let line_text: SharedString = slice_str.to_owned().into();
                let base_run = TextRun {
                    len: line_text.len(),
                    font: style.font(),
                    color: text_color,
                    background_color: None,
                    underline: None,
                    strikethrough: None,
                };
                let runs = if let Some(ref m) = marked {
                    let m_start = m.start.max(range.start);
                    let m_end = m.end.min(range.end);
                    if m_start < m_end {
                        let rel_s = m_start - range.start;
                        let rel_e = m_end - range.start;
                        vec![
                            TextRun {
                                len: rel_s,
                                ..base_run.clone()
                            },
                            TextRun {
                                len: rel_e - rel_s,
                                underline: Some(UnderlineStyle {
                                    color: Some(mono_rgb(palette::PURE_WHITE).into()),
                                    thickness: px(1.0),
                                    wavy: false,
                                }),
                                ..base_run.clone()
                            },
                            TextRun {
                                len: line_text.len().saturating_sub(rel_e),
                                ..base_run
                            },
                        ]
                        .into_iter()
                        .filter(|r| r.len > 0)
                        .collect()
                    } else {
                        vec![base_run]
                    }
                } else {
                    vec![base_run]
                };

                let shaped = window
                    .text_system()
                    .shape_line(line_text, font_size, &runs, None);
                let y = bounds.top() + line_h * (idx as f32) - scroll_offset_y;

                if !selected.is_empty()
                    && selected.start <= range.end
                    && selected.end >= range.start
                {
                    let sel_start = selected.start.max(range.start) - range.start;
                    let sel_end = selected.end.min(range.end) - range.start;
                    let x_start = shaped.x_for_index(sel_start);
                    let mut x_end = shaped.x_for_index(sel_end);
                    if selected.end > range.end {
                        x_end += px(6.0);
                    }
                    if x_end > x_start {
                        selections.push(fill(
                            Bounds::from_corners(
                                point(bounds.left() + x_start, y),
                                point(bounds.left() + x_end, y + line_h),
                            ),
                            selection_bg,
                        ));
                    }
                }

                if selected.is_empty() && idx == cursor_line_idx {
                    let cursor_x = shaped.x_for_index(cursor_col.min(range.len()));
                    cursor = Some(fill(
                        Bounds::new(point(bounds.left() + cursor_x, y), size(px(2.0), line_h)),
                        mono_rgb(palette::PURE_WHITE),
                    ));
                }

                prepaint_lines.push(PrepaintLine {
                    range,
                    shaped,
                    origin_y: y,
                });
            }

            return PrepaintState {
                multiline: true,
                line: None,
                lines: prepaint_lines,
                cursor,
                selections,
                scroll_offset_x: px(0.0),
                scroll_offset_y,
            };
        }

        let display_text: SharedString = if is_empty {
            input.placeholder.clone()
        } else {
            input.buffer.display_text().into()
        };

        let run = TextRun {
            len: display_text.len(),
            font: style.font(),
            color: text_color,
            background_color: None,
            underline: None,
            strikethrough: None,
        };

        let runs = if !is_empty {
            if let Some(marked) = input.buffer.display_marked_range() {
                vec![
                    TextRun {
                        len: marked.start,
                        ..run.clone()
                    },
                    TextRun {
                        len: marked.end.saturating_sub(marked.start),
                        underline: Some(UnderlineStyle {
                            color: Some(mono_rgb(palette::PURE_WHITE).into()),
                            thickness: px(1.0),
                            wavy: false,
                        }),
                        ..run.clone()
                    },
                    TextRun {
                        len: display_text.len().saturating_sub(marked.end),
                        ..run
                    },
                ]
                .into_iter()
                .filter(|r| r.len > 0)
                .collect()
            } else {
                vec![run]
            }
        } else {
            vec![run]
        };

        let line = window
            .text_system()
            .shape_line(display_text, font_size, &runs, None);

        let disp_cursor = if is_empty {
            0
        } else {
            input
                .buffer
                .raw_index_to_display(input.buffer.cursor_offset())
        };
        let cursor_x = line.x_for_index(disp_cursor);

        // Keep horizontal scroll offset synchronized so the caret never leaves the visible box.
        let visible_width = (bounds.size.width - px(2.0)).max(px(1.0));
        let mut scroll_offset_x = input.scroll_offset_x;
        if cursor_x - scroll_offset_x > visible_width {
            scroll_offset_x = cursor_x - visible_width;
        } else if cursor_x < scroll_offset_x {
            scroll_offset_x = cursor_x;
        }
        if line.width <= visible_width {
            scroll_offset_x = px(0.0);
        }

        let disp_selected = input.buffer.display_selected_range();
        let (selections, cursor) = if is_empty || disp_selected.is_empty() {
            (
                Vec::new(),
                Some(fill(
                    Bounds::new(
                        point(bounds.left() + cursor_x - scroll_offset_x, bounds.top()),
                        size(px(2.0), bounds.bottom() - bounds.top()),
                    ),
                    mono_rgb(palette::PURE_WHITE),
                )),
            )
        } else {
            let x_start = line.x_for_index(disp_selected.start);
            let x_end = line.x_for_index(disp_selected.end);
            (
                vec![fill(
                    Bounds::from_corners(
                        point(bounds.left() + x_start - scroll_offset_x, bounds.top()),
                        point(bounds.left() + x_end - scroll_offset_x, bounds.bottom()),
                    ),
                    selection_bg,
                )],
                None,
            )
        };

        PrepaintState {
            multiline: false,
            line: Some(line),
            lines: Vec::new(),
            cursor,
            selections,
            scroll_offset_x,
            scroll_offset_y: px(0.0),
        }
    }

    fn paint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&gpui::InspectorElementId>,
        bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        prepaint: &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut App,
    ) {
        let focus_handle = self.input.read(cx).focus_handle.clone();
        window.handle_input(
            &focus_handle,
            ElementInputHandler::new(bounds, self.input.clone()),
            cx,
        );

        let scroll_offset_x = prepaint.scroll_offset_x;
        let scroll_offset_y = prepaint.scroll_offset_y;
        let selections = std::mem::take(&mut prepaint.selections);
        let cursor = prepaint.cursor.take();
        let line = prepaint.line.take();
        let lines = std::mem::take(&mut prepaint.lines);
        let line_h = px(typography::LINE_HEIGHT_INPUT);

        let mut stored_lines = Vec::with_capacity(lines.len());
        window.with_content_mask(Some(ContentMask { bounds }), |window| {
            for sel in selections {
                window.paint_quad(sel);
            }
            if prepaint.multiline {
                if let Some(ref placeholder_line) = line {
                    let _ = placeholder_line.paint(
                        bounds.origin,
                        line_h,
                        TextAlign::Left,
                        None,
                        window,
                        cx,
                    );
                }
                for pl in lines {
                    let origin = point(bounds.origin.x, pl.origin_y);
                    let _ = pl
                        .shaped
                        .paint(origin, line_h, TextAlign::Left, None, window, cx);
                    stored_lines.push((pl.range, pl.shaped));
                }
            } else if let Some(ref single_line) = line {
                let origin = point(bounds.origin.x - scroll_offset_x, bounds.origin.y);
                let _ = single_line.paint(
                    origin,
                    window.line_height(),
                    TextAlign::Left,
                    None,
                    window,
                    cx,
                );
            }
            if focus_handle.is_focused(window) {
                if let Some(cur) = cursor {
                    window.paint_quad(cur);
                }
            }
        });

        self.input.update(cx, |input, _cx| {
            input.last_layout = line;
            input.last_lines = stored_lines;
            input.last_bounds = Some(bounds);
            input.scroll_offset_x = scroll_offset_x;
            input.scroll_offset_y = scroll_offset_y;
        });
    }
}

impl Render for MonoTextInput {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let is_focused = self.focus_handle.is_focused(window);
        let font_family = if self.monospace {
            typography::FONT_TABULAR_MONO
        } else {
            typography::FONT_UI_SANS
        };

        let base = div()
            .key_context("MonoTextInput")
            .track_focus(&self.focus_handle)
            .cursor(CursorStyle::IBeam)
            .w_full()
            .text_color(mono_rgb(palette::TEXT_PRIMARY))
            .font_family(font_family)
            .text_size(px(typography::TEXT_SM))
            .line_height(px(typography::LINE_HEIGHT_INPUT))
            .on_action(cx.listener(Self::backspace))
            .on_action(cx.listener(Self::delete))
            .on_action(cx.listener(Self::delete_word_backward))
            .on_action(cx.listener(Self::left))
            .on_action(cx.listener(Self::right))
            .on_action(cx.listener(Self::word_left))
            .on_action(cx.listener(Self::word_right))
            .on_action(cx.listener(Self::select_left))
            .on_action(cx.listener(Self::select_right))
            .on_action(cx.listener(Self::select_home))
            .on_action(cx.listener(Self::select_end))
            .on_action(cx.listener(Self::select_all))
            .on_action(cx.listener(Self::home))
            .on_action(cx.listener(Self::end))
            .on_action(cx.listener(Self::paste))
            .on_action(cx.listener(Self::cut))
            .on_action(cx.listener(Self::copy))
            .on_action(cx.listener(Self::submit))
            .on_action(cx.listener(Self::insert_newline))
            .on_action(cx.listener(Self::tab_next))
            .on_action(cx.listener(Self::tab_prev))
            .on_action(cx.listener(Self::move_up))
            .on_action(cx.listener(Self::move_down))
            .on_mouse_down(MouseButton::Left, cx.listener(Self::on_mouse_down))
            .on_mouse_up(MouseButton::Left, cx.listener(Self::on_mouse_up))
            .on_mouse_up_out(MouseButton::Left, cx.listener(Self::on_mouse_up))
            .on_mouse_move(cx.listener(Self::on_mouse_move))
            .child(MonoTextElement { input: cx.entity() });

        if self.bordered {
            if self.error_highlight {
                base.bg(mono_rgb(palette::BG_BASE))
                    .border_2()
                    .border_color(mono_rgb(palette::BORDER_BRIGHT))
                    .px(px(spacing::SPACE_2))
                    .py(px(spacing::SPACE_1))
            } else {
                let border_color = if is_focused {
                    palette::BORDER_BRIGHT
                } else {
                    palette::BORDER_STRONG
                };
                base.bg(mono_rgb(palette::BG_BASE))
                    .border_1()
                    .border_color(mono_rgb(border_color))
                    .px(px(spacing::SPACE_2))
                    .py(px(spacing::SPACE_1))
            }
        } else {
            base.px(px(spacing::SPACE_1)).py(px(spacing::SPACE_1))
        }
    }
}

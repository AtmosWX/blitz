use blitz_traits::{
    events::{BlitzImeEvent, BlitzKeyEvent},
    node_id::NodeId,
    shell::ShellProvider,
};
use keyboard_types::{Key, Modifiers, NamedKey};
use parley::{ContentWidths, FontContext, LayoutContext, PlainEditor};

use super::edit_history::{EditHistory, EditKind, Snapshot};
use crate::util::ACTION_MOD;

#[derive(Debug, Clone, Copy, Default, PartialEq)]
/// Parley Brush type for Blitz which contains the Blitz node id
pub struct TextBrush {
    /// The node id for the span
    pub id: NodeId,
}

impl TextBrush {
    pub(crate) fn from_id(id: NodeId) -> Self {
        Self { id }
    }
}

#[derive(Clone, Default)]
pub struct TextLayout {
    pub text: String,
    pub content_widths: Option<ContentWidths>,
    pub layout: parley::layout::Layout<TextBrush>,
    /// Block-axis offset (in CSS px) of the line boxes from the top of the container's content
    /// box, as applied by `align-content`.
    pub block_offset: f32,
    /// The out-of-flow positions for which some inline span with an inline box below it is a
    /// containing block (as `SPAN_*_CB` flags). The inline root claims those boxes in its place.
    /// Set by each `RunMode::PerformLayout` run of inline layout.
    pub span_cb_flags: stylo_taffy::StyleFlags,
    /// Offset (in physical CSS px) of the unrounded content box origin from the rounded one in
    /// `final_layout`. Paint draws text from the unrounded origin so that it keeps its sub-pixel
    /// position while box edges stay snapped. Set by the `writing-mode` layout pass; zero otherwise.
    pub content_box_subpixel_offset: taffy::Point<f32>,
    /// Whether the lines were last broken by a `RunMode::PerformLayout` run. A sizing run breaks
    /// them at whatever width it measures, so a cached final layout no longer matches them.
    pub final_lines: bool,
}

impl TextLayout {
    pub fn new() -> Self {
        Default::default()
    }

    pub fn content_widths(&mut self) -> ContentWidths {
        *self
            .content_widths
            .get_or_insert_with(|| self.layout.calculate_content_widths())
    }
}

impl std::fmt::Debug for TextLayout {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "TextLayout")
    }
}

// TODO: support keypress events
pub enum GeneratedTextInputEvent {
    Input,
    Select,
    PreEditChange,
    Submit,
}

/// What a password input shows for each character of its value.
const MASK: char = '\u{2022}';

fn mask(value: &str) -> String {
    value.chars().map(|_| MASK).collect()
}

/// The byte offset of character `n` of `text`, or its end.
fn char_offset(text: &str, n: usize) -> usize {
    text.char_indices().nth(n).map_or(text.len(), |(at, _)| at)
}

/// The line-wide form of a word command: a password is one word, so where the words in it end
/// can't be found by moving through them.
fn without_words(command: &str) -> &str {
    match command {
        "deleteWordBackward:" => "deleteToBeginningOfLine:",
        "deleteWordForward:" => "deleteToEndOfLine:",
        "moveWordBackward:" | "moveWordLeft:" => "moveToBeginningOfLine:",
        "moveWordForward:" | "moveWordRight:" => "moveToEndOfLine:",
        "moveWordBackwardAndModifySelection:" | "moveWordLeftAndModifySelection:" => {
            "moveToBeginningOfLineAndModifySelection:"
        }
        "moveWordForwardAndModifySelection:" | "moveWordRightAndModifySelection:" => {
            "moveToEndOfLineAndModifySelection:"
        }
        _ => command,
    }
}

fn value_in<'a>(secret: &'a Option<String>, editor: &'a PlainEditor<TextBrush>) -> &'a str {
    match secret {
        Some(secret) => secret,
        None => editor.raw_text(),
    }
}

pub struct TextInputData {
    /// The text on screen, which for a password input is only its mask: read what was typed
    /// with [`Self::value`].
    pub editor: Box<parley::PlainEditor<TextBrush>>,
    /// Whether the input is a singleline or multiline input
    pub is_multiline: bool,
    /// The scroll offset of the text content within the input, in CSS (unscaled) pixels.
    ///
    /// For single-line inputs this is a horizontal offset; for multi-line inputs it is a
    /// vertical offset. It is kept up to date so that the caret remains visible within the
    /// input's content box.
    pub scroll_offset: f32,
    /// Offset (in physical CSS px) of the unrounded content box origin from the rounded one in
    /// `final_layout`. Paint draws text from the unrounded origin so that it keeps its sub-pixel
    /// position while box edges stay snapped. Set by the `writing-mode` layout pass; zero otherwise.
    pub content_box_subpixel_offset: taffy::Point<f32>,
    /// Undo and redo: edits made by typing, deleting, cutting and pasting. Cleared when the text
    /// is set from outside (`set_text`), as browsers do when script sets an input's value.
    pub(crate) history: EditHistory,
    /// The `placeholder` attribute laid out in the `::placeholder` style, painted while the
    /// input is empty.
    pub placeholder: Option<Box<PlaceholderText>>,
    /// A password input's value, kept out of the editor so that nothing that paints, copies or
    /// describes the editor's text can give it away.
    secret: Option<String>,
}

/// An input's placeholder text and the colour it is painted in.
#[derive(Clone)]
pub struct PlaceholderText {
    pub layout: parley::Layout<TextBrush>,
    pub color: style::color::AbsoluteColor,
    text: String,
    style: parley::TextStyle<'static, 'static, TextBrush>,
    alignment: parley::Alignment,
    /// The width the placeholder wraps at, in device pixels; `None` for a single line.
    width: Option<f32>,
}

impl PlaceholderText {
    pub(crate) fn new(
        text: String,
        style: parley::TextStyle<'static, 'static, TextBrush>,
        alignment: parley::Alignment,
        color: style::color::AbsoluteColor,
    ) -> Self {
        Self {
            layout: parley::Layout::new(),
            color,
            text,
            style,
            alignment,
            width: None,
        }
    }

    /// Wrap at `width` device pixels (a textarea's content width) from the next layout.
    pub(crate) fn set_width(&mut self, width: Option<f32>) {
        self.width = width;
    }

    /// Shape and break the text again, after the fonts, the scale or the width changed.
    pub(crate) fn relayout(
        &mut self,
        font_ctx: &mut FontContext,
        layout_ctx: &mut LayoutContext<TextBrush>,
        scale: f32,
    ) {
        let mut builder = layout_ctx.tree_builder(font_ctx, scale, true, &self.style);
        builder.push_text(&self.text);
        builder.build_into(&mut self.layout);
        self.layout.break_all_lines(self.width);
        self.layout
            .align(self.alignment, parley::AlignmentOptions::default());
    }
}

// FIXME: Implement Clone for PlainEditor
impl Clone for TextInputData {
    fn clone(&self) -> Self {
        TextInputData::new(self.is_multiline)
    }
}

impl TextInputData {
    pub fn new(is_multiline: bool) -> Self {
        let editor = Box::new(parley::PlainEditor::new(16.0));
        Self {
            editor,
            is_multiline,
            scroll_offset: 0.0,
            content_box_subpixel_offset: taffy::Point::ZERO,
            history: EditHistory::default(),
            placeholder: None,
            secret: None,
        }
    }

    /// The input's value, including any IME composition in progress.
    pub fn value(&self) -> &str {
        value_in(&self.secret, &self.editor)
    }

    /// Whether the input shows a mask in place of its value.
    pub fn is_masked(&self) -> bool {
        self.secret.is_some()
    }

    /// Masks the value or shows it, keeping the selection.
    pub(crate) fn set_masked(
        &mut self,
        font_ctx: &mut FontContext,
        layout_ctx: &mut LayoutContext<TextBrush>,
        masked: bool,
    ) {
        if masked == self.is_masked() {
            return;
        }
        self.editor.driver(font_ctx, layout_ctx).clear_compose();
        let shown = self.editor.raw_text();
        let selection = self.editor.raw_selection();
        let [anchor, focus] = [selection.anchor(), selection.focus()]
            .map(|cursor| shown[..cursor.index()].chars().count());
        let value = self.value().to_owned();
        self.secret = masked.then(String::new);
        // The history's selections are places in the text that was shown.
        self.history.clear();
        self.show(&value);
        let shown = self.editor.raw_text();
        let (anchor, focus) = (char_offset(shown, anchor), char_offset(shown, focus));
        self.editor
            .driver(font_ctx, layout_ctx)
            .select_byte_range(anchor, focus);
    }

    /// Makes `value` the input's value and shows it, or its mask.
    pub(crate) fn show(&mut self, value: &str) {
        match &mut self.secret {
            Some(secret) => {
                *secret = value.to_owned();
                self.editor.set_text(&mask(value));
            }
            None => self.editor.set_text(value),
        }
    }

    /// Takes what an edit put in a password input's editor into its value, and masks it.
    ///
    /// An edit leaves the caret where the text it kept from after the selection begins, so what
    /// lies between the kept text on either side is what it inserted.
    fn mask_edit(
        &mut self,
        font_ctx: &mut FontContext,
        layout_ctx: &mut LayoutContext<TextBrush>,
        before: &Snapshot,
    ) {
        let Some(secret) = &self.secret else {
            return;
        };
        let shown = self.editor.raw_text();
        let caret = self.editor.raw_selection().focus().index();
        let start = before.selection.text_range().start.min(caret);
        let kept_before = shown[..start].chars().count();
        let kept_after = shown[caret..].chars().count();
        let resumes = secret.chars().count() - kept_after;
        let value = [
            &secret[..char_offset(secret, kept_before)],
            &shown[start..caret],
            &secret[char_offset(secret, resumes)..],
        ]
        .concat();
        let caret = shown[..caret].chars().count() * MASK.len_utf8();
        self.show(&value);
        self.editor.driver(font_ctx, layout_ctx).move_to_byte(caret);
    }

    pub fn set_text(
        &mut self,
        font_ctx: &mut FontContext,
        layout_ctx: &mut LayoutContext<TextBrush>,
        text: &str,
    ) {
        let unchanged = match &self.secret {
            Some(secret) => secret == text,
            None => self.editor.text() == text,
        };
        if !unchanged {
            self.history.clear();
            self.show(text);
            self.editor.driver(font_ctx, layout_ctx).refresh_layout();
        }
    }

    /// Recompute [`Self::scroll_offset`] so that the caret stays visible within the input's
    /// content box.
    ///
    /// `content_box_width` and `content_box_height` are the dimensions of the input's content
    /// box in CSS (unscaled) pixels.
    pub fn clamp_scroll_offset(&mut self, content_box_width: f32, content_box_height: f32) {
        let Some(layout) = self.editor.try_layout() else {
            return;
        };
        // Parley lays out at the editor's scale, so its geometry is in scaled (device) pixels.
        // We convert into CSS (unscaled) pixels to match `scroll_offset` and the content box.
        let scale = layout.scale();

        // The caret geometry relative to the start of the text content.
        let Some(caret) = self.editor.cursor_geometry(1.5) else {
            return;
        };

        // Caret bounds and content/viewport extents along the scrolling axis (CSS pixels).
        let (caret_start, caret_end, content, viewport) = if self.is_multiline {
            (
                caret.y0 as f32 / scale,
                caret.y1 as f32 / scale,
                layout.height() / scale,
                content_box_height,
            )
        } else {
            (
                caret.x0 as f32 / scale,
                caret.x1 as f32 / scale,
                layout.full_width() / scale,
                content_box_width,
            )
        };

        let mut offset = self.scroll_offset;

        // Scroll so that both edges of the caret are within the visible region.
        if caret_end > offset + viewport {
            offset = caret_end - viewport;
        }
        if caret_start < offset {
            offset = caret_start;
        }

        // Never scroll past the content, and never scroll into negative space. The content
        // extent includes the caret so that a caret at the very end remains fully visible
        // (its rendered width extends slightly past the text).
        let max_offset = (content.max(caret_end) - viewport).max(0.0);
        self.scroll_offset = offset.clamp(0.0, max_offset);
    }

    /// The maximum valid value of [`Self::scroll_offset`] (in CSS pixels) given the input's
    /// content box, i.e. the extent by which the text content overflows the content box along
    /// the input's scroll axis.
    ///
    /// `content_box_width` and `content_box_height` are the dimensions of the input's content
    /// box in CSS (unscaled) pixels.
    pub fn max_scroll_offset(&self, content_box_width: f32, content_box_height: f32) -> f32 {
        let Some(layout) = self.editor.try_layout() else {
            return 0.0;
        };
        let scale = layout.scale();
        let (content, viewport) = if self.is_multiline {
            (layout.height() / scale, content_box_height)
        } else {
            (layout.full_width() / scale, content_box_width)
        };
        (content - viewport).max(0.0)
    }

    /// Scroll the input's text content by `delta` CSS pixels along its scroll axis (horizontal
    /// for single-line inputs, vertical for multi-line inputs), clamping to the scrollable
    /// range.
    ///
    /// Returns the portion of `delta` that could not be consumed (because the input was already
    /// scrolled to its limit), so the caller can bubble it up to an ancestor scroller.
    pub fn scroll_by(
        &mut self,
        delta: f32,
        content_box_width: f32,
        content_box_height: f32,
    ) -> f32 {
        let max_offset = self.max_scroll_offset(content_box_width, content_box_height);
        if max_offset <= 0.0 {
            return delta;
        }

        // Match the sign convention used for block scrolling: a positive delta decreases the
        // scroll offset.
        let new_offset = (self.scroll_offset - delta).clamp(0.0, max_offset);
        let consumed = self.scroll_offset - new_offset;
        self.scroll_offset = new_offset;
        delta - consumed
    }

    /// Whether there's an edit to undo.
    pub fn can_undo(&self) -> bool {
        self.history.can_undo()
    }

    /// Whether there's an undone edit to redo.
    pub fn can_redo(&self) -> bool {
        self.history.can_redo()
    }

    /// Undoes the last edit, or redoes the last undone one. `None` if there's none (or while an
    /// IME composition is in progress).
    pub(crate) fn undo_or_redo(
        &mut self,
        font_ctx: &mut FontContext,
        layout_ctx: &mut LayoutContext<TextBrush>,
        redo: bool,
    ) -> Option<GeneratedTextInputEvent> {
        if self.editor.is_composing() {
            return None;
        }
        let text = value_in(&self.secret, &self.editor);
        let (text, selection) = match redo {
            true => self.history.redo(text),
            false => self.history.undo(text),
        }?;
        self.show(&text);
        self.editor
            .driver(font_ctx, layout_ctx)
            .set_selection(selection);
        Some(GeneratedTextInputEvent::Input)
    }

    fn snapshot(&self) -> Snapshot {
        Snapshot {
            text: self.value().to_owned(),
            selection: *self.editor.raw_selection(),
        }
    }

    /// Records what an event did in the history: an edit of `kind` (from `before`) if it
    /// changed the text, the end of a run of typing if it moved the caret.
    fn record(
        &mut self,
        font_ctx: &mut FontContext,
        layout_ctx: &mut LayoutContext<TextBrush>,
        kind: EditKind,
        before: Snapshot,
        generated: Option<GeneratedTextInputEvent>,
    ) -> Option<GeneratedTextInputEvent> {
        match generated {
            Some(GeneratedTextInputEvent::Input) => {
                self.mask_edit(font_ctx, layout_ctx, &before);
                let text = value_in(&self.secret, &self.editor);
                self.history
                    .record(kind, before, text, *self.editor.raw_selection());
            }
            Some(GeneratedTextInputEvent::Select) => self.history.close(),
            _ => {}
        }
        generated
    }

    pub(crate) fn apply_keypress_event(
        &mut self,
        font_ctx: &mut FontContext,
        layout_ctx: &mut LayoutContext<TextBrush>,
        shell_provider: &dyn ShellProvider,
        event: BlitzKeyEvent,
    ) -> Option<GeneratedTextInputEvent> {
        if !event.state.is_pressed() {
            return None;
        }
        // Undo: Cmd+Z (Ctrl+Z elsewhere). Redo: Shift+Cmd+Z (also Ctrl+Y elsewhere).
        if let Key::Character(c) = &event.key
            && event.modifiers.contains(ACTION_MOD)
        {
            let shift = event.modifiers.contains(Modifiers::SHIFT);
            match c.to_lowercase().as_str() {
                "z" => return self.undo_or_redo(font_ctx, layout_ctx, shift),
                "y" if !cfg!(target_os = "macos") => {
                    return self.undo_or_redo(font_ctx, layout_ctx, true);
                }
                _ => {}
            }
        }
        let action_mod = event.modifiers.contains(ACTION_MOD);
        let kind = match &event.key {
            Key::Named(NamedKey::Backspace) => EditKind::DeleteBackward,
            Key::Named(NamedKey::Delete) => EditKind::DeleteForward,
            Key::Named(NamedKey::Enter) => EditKind::Typing,
            Key::Character(_) if !action_mod => EditKind::Typing,
            _ => EditKind::Other,
        };
        let before = self.snapshot();
        let generated = self.keypress(font_ctx, layout_ctx, shell_provider, event);
        self.record(font_ctx, layout_ctx, kind, before, generated)
    }

    fn keypress(
        &mut self,
        font_ctx: &mut FontContext,
        layout_ctx: &mut LayoutContext<TextBrush>,
        shell_provider: &dyn ShellProvider,
        event: BlitzKeyEvent,
    ) -> Option<GeneratedTextInputEvent> {
        // Do nothing if it is a keyup event
        if !event.state.is_pressed() {
            return None;
        }

        let mods = event.modifiers;
        let shift = mods.contains(Modifiers::SHIFT);
        let action_mod = mods.contains(ACTION_MOD);

        let masked = self.is_masked();
        if masked && action_mod {
            let command = match (&event.key, shift) {
                (Key::Named(NamedKey::ArrowLeft), false) => Some("moveWordLeft:"),
                (Key::Named(NamedKey::ArrowLeft), true) => Some("moveWordLeftAndModifySelection:"),
                (Key::Named(NamedKey::ArrowRight), false) => Some("moveWordRight:"),
                (Key::Named(NamedKey::ArrowRight), true) => {
                    Some("moveWordRightAndModifySelection:")
                }
                (Key::Named(NamedKey::Delete), _) => Some("deleteWordForward:"),
                #[cfg(not(target_os = "macos"))]
                (Key::Named(NamedKey::Backspace), _) => Some("deleteWordBackward:"),
                _ => None,
            };
            if let Some(command) = command {
                return self.apple_standard_keybinding(
                    font_ctx,
                    layout_ctx,
                    shell_provider,
                    command,
                );
            }
        }

        let is_multiline = self.is_multiline;
        let editor = &mut self.editor;
        let mut driver = editor.driver(font_ctx, layout_ctx);
        match event.key {
            // As in browsers, a password can't be copied out.
            Key::Character(c) if masked && action_mod && matches!(c.as_str(), "c" | "x") => {
                return None;
            }
            Key::Character(c) if action_mod && matches!(c.as_str(), "c" | "x" | "v") => {
                match c.to_lowercase().as_str() {
                    "c" => {
                        if let Some(text) = driver.editor.selected_text() {
                            let _ = shell_provider.set_clipboard_text(text.to_owned());
                        }
                    }
                    "x" => {
                        if let Some(text) = driver.editor.selected_text() {
                            let _ = shell_provider.set_clipboard_text(text.to_owned());
                            driver.delete_selection()
                        }
                    }
                    "v" => {
                        let _ = shell_provider.request_clipboard_text();
                        return None;
                    }
                    _ => unreachable!(),
                }

                return Some(GeneratedTextInputEvent::Input);
            }
            Key::Character(c) if action_mod && matches!(c.to_lowercase().as_str(), "a") => {
                if shift {
                    driver.collapse_selection()
                } else {
                    driver.select_all()
                }
                return Some(GeneratedTextInputEvent::Select);
            }
            Key::Named(NamedKey::ArrowLeft) => {
                if action_mod {
                    if shift {
                        driver.select_word_left()
                    } else {
                        driver.move_word_left()
                    }
                } else if shift {
                    driver.select_left()
                } else {
                    driver.move_left()
                }
                return Some(GeneratedTextInputEvent::Select);
            }
            Key::Named(NamedKey::ArrowRight) => {
                if action_mod {
                    if shift {
                        driver.select_word_right()
                    } else {
                        driver.move_word_right()
                    }
                } else if shift {
                    driver.select_right()
                } else {
                    driver.move_right()
                }
                return Some(GeneratedTextInputEvent::Select);
            }
            Key::Named(NamedKey::ArrowUp) => {
                if shift {
                    driver.select_up()
                } else {
                    driver.move_up()
                }
                return Some(GeneratedTextInputEvent::Select);
            }
            Key::Named(NamedKey::ArrowDown) => {
                if shift {
                    driver.select_down()
                } else {
                    driver.move_down()
                }
                return Some(GeneratedTextInputEvent::Select);
            }
            Key::Named(NamedKey::Home) => {
                if action_mod {
                    if shift {
                        driver.select_to_text_start()
                    } else {
                        driver.move_to_text_start()
                    }
                } else if shift {
                    driver.select_to_line_start()
                } else {
                    driver.move_to_line_start()
                }
                return Some(GeneratedTextInputEvent::Select);
            }
            Key::Named(NamedKey::End) => {
                if action_mod {
                    if shift {
                        driver.select_to_text_end()
                    } else {
                        driver.move_to_text_end()
                    }
                } else if shift {
                    driver.select_to_line_end()
                } else {
                    driver.move_to_line_end()
                }
                return Some(GeneratedTextInputEvent::Select);
            }
            Key::Named(NamedKey::Delete) => {
                if action_mod {
                    driver.delete_word()
                } else {
                    driver.delete()
                }
                return Some(GeneratedTextInputEvent::Input);
            }

            // On macOS this is handled by the apple standard keybindings
            #[cfg(not(target_os = "macos"))]
            Key::Named(NamedKey::Backspace) => {
                if action_mod {
                    driver.backdelete_word()
                } else {
                    driver.backdelete()
                }
                return Some(GeneratedTextInputEvent::Input);
            }

            Key::Character(c) if c == "\n" => {
                if is_multiline {
                    driver.insert_or_replace_selection("\n");
                    return Some(GeneratedTextInputEvent::Input);
                } else {
                    return Some(GeneratedTextInputEvent::Submit);
                }
            }
            Key::Named(NamedKey::Enter) => {
                if is_multiline {
                    driver.insert_or_replace_selection("\n");
                    return Some(GeneratedTextInputEvent::Input);
                } else {
                    return Some(GeneratedTextInputEvent::Submit);
                }
            }
            Key::Character(s)
                if !mods.contains(Modifiers::CONTROL) && !mods.contains(Modifiers::META) =>
            {
                driver.insert_or_replace_selection(&s);
                return Some(GeneratedTextInputEvent::Input);
            }
            _ => {}
        };

        None
    }

    pub(crate) fn apply_apple_standard_keybinding(
        &mut self,
        font_ctx: &mut FontContext,
        layout_ctx: &mut LayoutContext<TextBrush>,
        shell_provider: &dyn ShellProvider,
        command: &str,
    ) -> Option<GeneratedTextInputEvent> {
        let kind = if command.starts_with("insert") {
            EditKind::Typing
        } else if command.starts_with("deleteBackward")
            || matches!(
                command,
                "deleteWordBackward:"
                    | "deleteToBeginningOfLine:"
                    | "deleteToBeginningOfParagraph:"
            )
        {
            EditKind::DeleteBackward
        } else if matches!(
            command,
            "deleteForward:"
                | "deleteWordForward:"
                | "deleteToEndOfLine:"
                | "deleteToEndOfParagraph:"
        ) {
            EditKind::DeleteForward
        } else {
            EditKind::Other
        };
        let before = self.snapshot();
        let generated =
            self.apple_standard_keybinding(font_ctx, layout_ctx, shell_provider, command);
        self.record(font_ctx, layout_ctx, kind, before, generated)
    }

    fn apple_standard_keybinding(
        &mut self,
        font_ctx: &mut FontContext,
        layout_ctx: &mut LayoutContext<TextBrush>,
        shell_provider: &dyn ShellProvider,
        command: &str,
    ) -> Option<GeneratedTextInputEvent> {
        let masked = self.is_masked();
        let editor = &mut self.editor;
        let mut driver = editor.driver(font_ctx, layout_ctx);
        let is_multiline = self.is_multiline;
        let command = match masked {
            true => without_words(command),
            false => command,
        };

        match command {
            // Inserting Content

            // Inserts a backtab character.
            "insertBacktab:" => {}
            // Inserts a container break, such as a new page break.
            "insertContainerBreak:" => {}
            // Inserts a double quotation mark without substituting a curly quotation mark.
            "insertDoubleQuoteIgnoringSubstitution:" => {
                driver.insert_or_replace_selection("\"");
                return Some(GeneratedTextInputEvent::Input);
            }
            // Inserts a line break character.
            "insertLineBreak:" => {
                driver.insert_or_replace_selection("\n");
                return Some(GeneratedTextInputEvent::Input);
            }
            // Inserts a newline character.
            "insertNewline:" => {
                if is_multiline {
                    driver.insert_or_replace_selection("\n");
                    return Some(GeneratedTextInputEvent::Input);
                } else {
                    return Some(GeneratedTextInputEvent::Submit);
                }
            }
            // Inserts a newline character without invoking the field editor’s normal handling to end editing.
            "insertNewlineIgnoringFieldEditor:" => {
                driver.insert_or_replace_selection("\n");
                return Some(GeneratedTextInputEvent::Input);
            }
            // Inserts a paragraph separator.
            "insertParagraphSeparator:" => {
                driver.insert_or_replace_selection("\n");
                return Some(GeneratedTextInputEvent::Input);
            }
            "insertSingleQuoteIgnoringSubstitution:" => {
                driver.insert_or_replace_selection("'");
                return Some(GeneratedTextInputEvent::Input);
            }
            // Inserts a tab character.
            "insertTab:" | "insertTabIgnoringFieldEditor:" => {
                // Ignore for now seeing as parley has poor support for laying out tabs
            }
            // Inserts the text you specify.
            "insertText:" => {}

            // Deleting Content

            // Deletes content moving backward from the current insertion point.
            // TODO: handle deleteBackwardByDecomposingPreviousCharacter separately
            "deleteBackward:" | "deleteBackwardByDecomposingPreviousCharacter:" => {
                driver.backdelete();
                return Some(GeneratedTextInputEvent::Input);
            }
            "deleteForward:" => {
                driver.delete();
                return Some(GeneratedTextInputEvent::Input);
            }
            // Deletes content from the insertion point to the beginning of the current line.
            "deleteToBeginningOfLine:" => {
                if driver.editor.raw_selection().is_collapsed() {
                    driver.select_to_line_start();
                }
                driver.delete_selection();
                return Some(GeneratedTextInputEvent::Input);
            }
            // Deletes content from the insertion point to the beginning of the current paragraph.
            "deleteToEndOfLine:" => {
                if driver.editor.raw_selection().is_collapsed() {
                    driver.select_to_line_end();
                }
                driver.delete_selection();
                return Some(GeneratedTextInputEvent::Input);
            }
            "deleteToBeginningOfParagraph:" => {
                if driver.editor.raw_selection().is_collapsed() {
                    driver.select_to_hard_line_start();
                }
                driver.delete_selection();
                return Some(GeneratedTextInputEvent::Input);
            }

            // Deletes content from the insertion point to the end of the current line.
            "deleteToEndOfParagraph:" => {
                if driver.editor.raw_selection().is_collapsed() {
                    driver.select_to_hard_line_end();
                }
                driver.delete_selection();
                return Some(GeneratedTextInputEvent::Input);
            }
            // Deletes content from the insertion point to the end of the current paragraph.
            "deleteWordBackward:" => {
                driver.backdelete_word();
                return Some(GeneratedTextInputEvent::Input);
            }
            // Deletes the word preceding the current insertion point.
            "deleteWordForward:" => {
                driver.delete_word();
                return Some(GeneratedTextInputEvent::Input);
            }
            // Deletes the current selection, placing it in a temporary buffer, such as the Clipboard.
            "yank:" if masked => {}
            "yank:" => {
                if let Some(text) = driver.editor.selected_text() {
                    let _ = shell_provider.set_clipboard_text(text.to_owned());
                    driver.delete_selection();
                    return Some(GeneratedTextInputEvent::Input);
                }
            }

            // Moving the Insertion Pointer

            // Moves the insertion pointer backward in the current content.
            "moveBackward:" => {
                driver.move_left(); // TODO: Bidi-aware
                return Some(GeneratedTextInputEvent::Select);
            }

            // Moves the insertion pointer down in the current content.
            "moveDown:" => {
                driver.move_down();
                return Some(GeneratedTextInputEvent::Select);
            }
            // Moves the insertion pointer forward in the current content.
            "moveForward:" => {
                driver.move_right();
                return Some(GeneratedTextInputEvent::Select);
            } // TODO: Bidi-aware

            // Moves the insertion pointer left in the current content.
            "moveLeft:" => {
                driver.move_left();
                return Some(GeneratedTextInputEvent::Select);
            }
            // Moves the insertion pointer right in the current content.
            "moveRight:" => {
                driver.move_right();
                return Some(GeneratedTextInputEvent::Select);
            }
            // Moves the insertion pointer up in the current content.
            "moveUp:" => {
                driver.move_up();
                return Some(GeneratedTextInputEvent::Select);
            }

            // Modifying the Selection

            // Extends the selection to include the content before the current selection.
            "moveBackwardAndModifySelection:" => {
                driver.select_left(); // TODO: Bidi-aware
                return Some(GeneratedTextInputEvent::Select);
            }
            // Extends the selection to include the content below the current selection.
            "moveDownAndModifySelection:" => {
                driver.select_down();
                return Some(GeneratedTextInputEvent::Select);
            }
            // Extends the selection to include the content after the current selection.
            "moveForwardAndModifySelection:" => {
                driver.select_right(); // TODO: Bidi-aware
                return Some(GeneratedTextInputEvent::Select);
            }
            // Extends the selection to include the content to the left of the current selection.
            "moveLeftAndModifySelection:" => {
                driver.select_left();
                return Some(GeneratedTextInputEvent::Select);
            }
            // Extends the selection to include the content to the right of the current selection.
            "moveRightAndModifySelection:" => {
                driver.select_right();
                return Some(GeneratedTextInputEvent::Select);
            }
            // Extends the selection to include the content above the current selection.
            "moveUpAndModifySelection:" => {
                driver.select_up();
                return Some(GeneratedTextInputEvent::Select);
            }

            // Changing the Selection
            "selectAll:" => {
                driver.select_all();
                return Some(GeneratedTextInputEvent::Select);
            }
            "selectLine:" => {
                driver.move_to_line_start();
                driver.select_to_line_end();
                return Some(GeneratedTextInputEvent::Select);
            }
            "selectParagraph:" => {
                driver.move_to_hard_line_start();
                driver.select_to_hard_line_end();
                return Some(GeneratedTextInputEvent::Select);
            }
            "selectWord:" => {
                // TODO
            }

            // Moving the Selection in Documents
            "moveToBeginningOfDocument:" => {
                driver.move_to_text_start();
                return Some(GeneratedTextInputEvent::Select);
            }
            "moveToBeginningOfDocumentAndModifySelection:" => {
                driver.select_to_text_start();
                return Some(GeneratedTextInputEvent::Select);
            }
            "moveToEndOfDocument:" => {
                driver.move_to_text_end();
                return Some(GeneratedTextInputEvent::Select);
            }
            "moveToEndOfDocumentAndModifySelection:" => {
                driver.move_to_text_end();
                return Some(GeneratedTextInputEvent::Select);
            }

            // Moving the Selection in Paragraphs
            "moveParagraphBackwardAndModifySelection:" => {}
            "moveParagraphForwardAndModifySelection:" => {}
            "moveToBeginningOfParagraph:" => {
                driver.move_to_hard_line_start();
                return Some(GeneratedTextInputEvent::Select);
            }
            "moveToBeginningOfParagraphAndModifySelection:" => {
                driver.select_to_hard_line_start();
                return Some(GeneratedTextInputEvent::Select);
            }
            "moveToEndOfParagraph:" => {
                driver.move_to_hard_line_end();
                return Some(GeneratedTextInputEvent::Select);
            }
            "moveToEndOfParagraphAndModifySelection:" => {
                driver.select_to_hard_line_end();
                return Some(GeneratedTextInputEvent::Select);
            }

            // Moving the Selection in Lines of Text
            "moveToBeginningOfLine:" => {
                driver.move_to_line_start();
                return Some(GeneratedTextInputEvent::Select);
            }
            "moveToBeginningOfLineAndModifySelection:" => {
                driver.select_to_line_start();
                return Some(GeneratedTextInputEvent::Select);
            }
            "moveToEndOfLine:" => {
                driver.move_to_line_end();
                return Some(GeneratedTextInputEvent::Select);
            }
            "moveToEndOfLineAndModifySelection:" => {
                driver.select_to_line_end();
                return Some(GeneratedTextInputEvent::Select);
            }
            "moveToLeftEndOfLine:" => {
                driver.move_to_text_start();
                return Some(GeneratedTextInputEvent::Select);
            }
            "moveToLeftEndOfLineAndModifySelection:" => {
                driver.select_to_line_start();
                return Some(GeneratedTextInputEvent::Select);
            }
            "moveToRightEndOfLine:" => {
                driver.move_to_line_end();
                return Some(GeneratedTextInputEvent::Select);
            }
            "moveToRightEndOfLineAndModifySelection:" => {
                driver.select_to_line_end();
                return Some(GeneratedTextInputEvent::Select);
            }

            // Moving the Selection by Word Boundaries
            "moveWordBackward:" => {
                driver.move_word_left();
                return Some(GeneratedTextInputEvent::Select);
            }
            "moveWordBackwardAndModifySelection:" => {
                driver.select_word_left();
                return Some(GeneratedTextInputEvent::Select);
            }
            "moveWordForward:" => {
                driver.move_word_right();
                return Some(GeneratedTextInputEvent::Select);
            }
            "moveWordForwardAndModifySelection:" => {
                driver.select_word_right();
                return Some(GeneratedTextInputEvent::Select);
            }
            "moveWordLeft:" => {
                driver.move_word_left();
                return Some(GeneratedTextInputEvent::Select);
            }
            "moveWordLeftAndModifySelection:" => {
                driver.select_word_left();
                return Some(GeneratedTextInputEvent::Select);
            }
            "moveWordRight:" => {
                driver.move_word_right();
                return Some(GeneratedTextInputEvent::Select);
            }
            "moveWordRightAndModifySelection:" => {
                driver.select_word_right();
                return Some(GeneratedTextInputEvent::Select);
            }

            // Scrolling Content

            // Scrolls the content down by a page.
            "scrollPageDown:" => {}
            // Scrolls the content up by a page.
            "scrollPageUp:" => {}
            // Scrolls the content down by a line.
            "scrollLineDown:" => {}
            // Scrolls the content up by a line.
            "scrollLineUp:" => {}
            // Scrolls the content to the beginning of the document.
            "scrollToBeginningOfDocument:" => {}
            // Scrolls the content to the end of the document.
            "scrollToEndOfDocument:" => {}
            // Moves the visible content region down by a page.
            "pageDown:" => {}
            // Moves the visible content region up by a page.
            "pageUp:" => {}
            // Moves the visible content region down by a page, and extends the current selection.
            "pageDownAndModifySelection:" => {}
            // Moves the visible content region up by a page, and extends the current selection.
            "pageUpAndModifySelection:" => {}
            // Moves the visible content region so the current selection is visually centered.
            "centerSelectionInVisibleArea:" => {}

            // Transposing Elements

            // Transposes the content around the current selection.
            "transpose:" => {}
            // Transposes the words around the current selection.
            "transposeWords:" => {}

            // Indenting Content
            // Indents the content at the current selection.
            "indent:" => {}

            // Canceling Operations
            // Cancels the current operation.
            "cancelOperation:" => {}

            // Supporting QuickLook
            // Invokes QuickLook to preview the current selection.
            "quickLookPreviewItems:" => {}

            // Supporting Writing Directions
            "makeBaseWritingDirectionLeftToRight:" => {}
            "makeBaseWritingDirectionNatural:" => {}
            "makeBaseWritingDirectionRightToLeft:" => {}
            "makeTextWritingDirectionLeftToRight:" => {}
            "makeTextWritingDirectionNatural:" => {}
            "makeTextWritingDirectionRightToLeft:" => {}

            // Changing Capitalization
            "capitalizeWord:" => {}
            "changeCaseOfLetter:" => {}
            "lowercaseWord:" => {}
            "uppercaseWord:" => {}

            // Supporting Marked Selections
            "setMark:" => {}
            "selectToMark:" => {}
            "deleteToMark:" => {}
            "swapWithMark:" => {}

            // Supporting Autocomplete
            "complete:" => {}

            // Instance Methods
            "showContextMenuForSelection:" => {}

            // Unknown command
            _ => {}
        };

        None
    }

    /// Inserts pasted text in place of the selection, as an undo step of its own.
    pub(crate) fn apply_paste(
        &mut self,
        font_ctx: &mut FontContext,
        layout_ctx: &mut LayoutContext<TextBrush>,
        text: String,
    ) -> Option<GeneratedTextInputEvent> {
        let before = self.snapshot();
        // Pasted text replaces the selection the way committed IME text does.
        let generated = self.ime(font_ctx, layout_ctx, BlitzImeEvent::Commit(text));
        self.record(font_ctx, layout_ctx, EditKind::Other, before, generated)
    }

    pub(crate) fn apply_ime_event(
        &mut self,
        font_ctx: &mut FontContext,
        layout_ctx: &mut LayoutContext<TextBrush>,
        event: BlitzImeEvent,
    ) -> Option<GeneratedTextInputEvent> {
        // Only a commit edits for good; the composition before it is provisional text.
        if !matches!(event, BlitzImeEvent::Commit(_)) {
            return self.ime(font_ctx, layout_ctx, event);
        }
        let before = self.snapshot();
        let generated = self.ime(font_ctx, layout_ctx, event);
        self.record(font_ctx, layout_ctx, EditKind::Typing, before, generated)
    }

    fn ime(
        &mut self,
        font_ctx: &mut FontContext,
        layout_ctx: &mut LayoutContext<TextBrush>,
        event: BlitzImeEvent,
    ) -> Option<GeneratedTextInputEvent> {
        let masked = self.is_masked();
        let editor = &mut self.editor;
        let mut driver = editor.driver(font_ctx, layout_ctx);

        match event {
            // A composition is shown as it's typed, so a password input takes only its result.
            BlitzImeEvent::Preedit(..) if masked => None,
            BlitzImeEvent::Enabled => {
                // Do nothing
                None
            }
            BlitzImeEvent::Disabled => {
                driver.clear_compose();
                Some(GeneratedTextInputEvent::PreEditChange)
            }
            BlitzImeEvent::Commit(text) => {
                driver.clear_compose();
                driver.insert_or_replace_selection(&text);
                Some(GeneratedTextInputEvent::Input)
            }
            BlitzImeEvent::Preedit(text, cursor) => {
                if text.is_empty() {
                    driver.clear_compose();
                } else {
                    driver.set_compose(&text, cursor);
                }
                Some(GeneratedTextInputEvent::PreEditChange)
            }
            BlitzImeEvent::DeleteSurrounding {
                before_bytes,
                after_bytes,
            } => {
                let _ = before_bytes;
                let _ = after_bytes;
                // TODO
                None
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use blitz_traits::events::KeyState;
    use blitz_traits::shell::DummyShellProvider;
    use keyboard_types::{Code, Location};

    struct Input {
        data: TextInputData,
        font_ctx: FontContext,
        layout_ctx: LayoutContext<TextBrush>,
    }

    fn pressed(key: Key, modifiers: Modifiers) -> BlitzKeyEvent {
        BlitzKeyEvent {
            key,
            code: Code::Unidentified,
            modifiers,
            location: Location::Standard,
            is_auto_repeating: false,
            is_composing: false,
            state: KeyState::Pressed,
            text: None,
        }
    }

    impl Input {
        fn mask(&mut self, masked: bool) {
            self.data
                .set_masked(&mut self.font_ctx, &mut self.layout_ctx, masked);
        }

        fn command(&mut self, command: &str) {
            self.data.apply_apple_standard_keybinding(
                &mut self.font_ctx,
                &mut self.layout_ctx,
                &DummyShellProvider,
                command,
            );
        }

        fn commit(&mut self, text: &str) {
            self.data.apply_ime_event(
                &mut self.font_ctx,
                &mut self.layout_ctx,
                BlitzImeEvent::Commit(text.into()),
            );
        }

        fn shown(&self) -> &str {
            self.data.editor.raw_text()
        }

        fn new() -> Self {
            let mut input = Self {
                data: TextInputData::new(false),
                font_ctx: FontContext::new(),
                layout_ctx: LayoutContext::new(),
            };
            input.data.editor.set_scale(1.0);
            input
                .data
                .editor
                .driver(&mut input.font_ctx, &mut input.layout_ctx)
                .refresh_layout();
            input
        }

        fn press(&mut self, key: Key, modifiers: Modifiers) {
            let event = pressed(key, modifiers);
            self.data.apply_keypress_event(
                &mut self.font_ctx,
                &mut self.layout_ctx,
                &DummyShellProvider,
                event,
            );
        }

        fn type_text(&mut self, text: &str) {
            for c in text.chars() {
                self.press(Key::Character(c.to_string()), Modifiers::empty());
            }
        }

        fn undo(&mut self) {
            self.press(Key::Character("z".into()), ACTION_MOD);
        }

        fn redo(&mut self) {
            self.press(Key::Character("Z".into()), ACTION_MOD | Modifiers::SHIFT);
        }

        fn text(&self) -> &str {
            self.data.value()
        }
    }

    #[test]
    fn undo_and_redo_typing_split_by_caret_moves() {
        let mut input = Input::new();
        input.type_text("ab");
        input.press(Key::Named(NamedKey::ArrowLeft), Modifiers::empty());
        input.type_text("cd");
        assert_eq!(input.text(), "acdb");

        input.undo();
        assert_eq!(input.text(), "ab");
        assert_eq!(input.data.editor.raw_selection().focus().index(), 1);
        input.undo();
        assert_eq!(input.text(), "");
        assert!(!input.data.can_undo());

        input.redo();
        input.redo();
        assert_eq!(input.text(), "acdb");
        assert!(!input.data.can_redo());
    }

    #[test]
    fn a_paste_is_an_undo_step_of_its_own() {
        let mut input = Input::new();
        input.type_text("ab");
        input
            .data
            .apply_paste(&mut input.font_ctx, &mut input.layout_ctx, "cd".into());
        assert_eq!(input.text(), "abcd");
        input.undo();
        assert_eq!(input.text(), "ab");
        input.undo();
        assert_eq!(input.text(), "");
    }

    #[test]
    fn setting_the_text_clears_the_history() {
        let mut input = Input::new();
        input.type_text("ab");
        input
            .data
            .set_text(&mut input.font_ctx, &mut input.layout_ctx, "ab");
        assert!(
            input.data.can_undo(),
            "the same text leaves the history alone"
        );
        input
            .data
            .set_text(&mut input.font_ctx, &mut input.layout_ctx, "xyz");
        assert!(!input.data.can_undo());
    }

    fn password() -> Input {
        let mut input = Input::new();
        input.mask(true);
        input
    }

    #[test]
    fn a_password_shows_only_its_mask() {
        let mut input = password();
        input.type_text("ab\u{e9}\u{1f600}d");
        assert_eq!(input.text(), "ab\u{e9}\u{1f600}d");
        assert_eq!(input.shown(), "\u{2022}".repeat(5));

        let none = Modifiers::empty();
        input.press(Key::Named(NamedKey::ArrowLeft), none);
        input.press(Key::Named(NamedKey::ArrowLeft), none);
        input.type_text("X\u{2022}");
        assert_eq!(input.text(), "ab\u{e9}X\u{2022}\u{1f600}d");
        input.press(Key::Named(NamedKey::Delete), none);
        assert_eq!(input.text(), "ab\u{e9}X\u{2022}d");
        input.command("deleteBackward:");
        assert_eq!(input.text(), "ab\u{e9}Xd");

        input.press(Key::Named(NamedKey::ArrowLeft), Modifiers::SHIFT);
        input.press(Key::Named(NamedKey::ArrowLeft), Modifiers::SHIFT);
        input.commit("12");
        assert_eq!(input.text(), "ab12d");
        assert_eq!(input.shown(), "\u{2022}".repeat(5));
        input.command("deleteToBeginningOfLine:");
        assert_eq!(input.text(), "d");
        input.press(Key::Character("a".into()), ACTION_MOD);
        input.type_text("z");
        assert_eq!(input.text(), "z");
    }

    #[test]
    fn a_password_is_one_word() {
        let mut input = password();
        input.type_text("one two");
        input.press(Key::Named(NamedKey::ArrowLeft), Modifiers::empty());
        input.command("deleteWordBackward:");
        assert_eq!(input.text(), "o");
        input.type_text("n t");
        input.press(Key::Named(NamedKey::ArrowLeft), ACTION_MOD);
        input.press(Key::Named(NamedKey::ArrowRight), Modifiers::empty());
        input.press(Key::Named(NamedKey::Delete), ACTION_MOD);
        assert_eq!(input.text(), "n");
        assert_eq!(input.shown(), "\u{2022}");
    }

    #[test]
    fn a_password_undoes_and_redoes() {
        let mut input = password();
        input.type_text("ab");
        input.press(Key::Named(NamedKey::ArrowLeft), Modifiers::empty());
        input.type_text("cd");
        input.undo();
        assert_eq!((input.text(), input.shown().chars().count()), ("ab", 2));
        input.redo();
        assert_eq!((input.text(), input.shown().chars().count()), ("acdb", 4));
        input.type_text("e");
        assert_eq!(input.text(), "acdeb");
    }

    #[test]
    fn a_password_is_never_copied_or_composed_in_view() {
        use std::sync::Mutex;

        #[derive(Default)]
        struct Clipboard(Mutex<Vec<String>>);
        impl ShellProvider for Clipboard {
            fn set_clipboard_text(
                &self,
                text: String,
            ) -> Result<(), blitz_traits::shell::ClipboardError> {
                self.0.lock().unwrap().push(text);
                Ok(())
            }
        }

        let mut input = password();
        input.type_text("ab");
        let clipboard = Clipboard::default();
        for command in ["selectAll:", "yank:"] {
            input.data.apply_apple_standard_keybinding(
                &mut input.font_ctx,
                &mut input.layout_ctx,
                &clipboard,
                command,
            );
        }
        for key in ["a", "c", "x"] {
            input.data.apply_keypress_event(
                &mut input.font_ctx,
                &mut input.layout_ctx,
                &clipboard,
                pressed(Key::Character(key.into()), ACTION_MOD),
            );
        }
        assert_eq!(input.text(), "ab");
        assert!(clipboard.0.lock().unwrap().is_empty());

        input.press(Key::Named(NamedKey::End), Modifiers::empty());
        input.data.apply_ime_event(
            &mut input.font_ctx,
            &mut input.layout_ctx,
            BlitzImeEvent::Preedit("\u{b4}".into(), None),
        );
        assert_eq!((input.text(), input.shown().chars().count()), ("ab", 2));
        input.commit("\u{e9}");
        assert_eq!(
            (input.text(), input.shown().chars().count()),
            ("ab\u{e9}", 3)
        );
    }

    #[test]
    fn revealing_a_password_keeps_its_value_and_selection() {
        let mut input = password();
        input.type_text("\u{e9}bc");
        input.press(Key::Named(NamedKey::ArrowLeft), Modifiers::SHIFT);
        input.mask(false);
        assert_eq!(input.shown(), "\u{e9}bc");
        assert_eq!(input.data.editor.selected_text(), Some("c"));
        input.mask(true);
        assert_eq!(
            (input.text(), input.shown().chars().count()),
            ("\u{e9}bc", 3)
        );
        input.type_text("d");
        assert_eq!(input.text(), "\u{e9}bd");
    }

    #[test]
    fn ime_commit_replaces_preedit() {
        for committed in ["完成", ""] {
            for cursor in [Some((3, 3)), None] {
                let mut input = TextInputData::new(false);
                let mut font_ctx = FontContext::new();
                let mut layout_ctx = LayoutContext::new();
                input.apply_ime_event(
                    &mut font_ctx,
                    &mut layout_ctx,
                    BlitzImeEvent::Preedit("仮".into(), cursor),
                );
                input.apply_ime_event(
                    &mut font_ctx,
                    &mut layout_ctx,
                    BlitzImeEvent::Commit(committed.into()),
                );
                assert_eq!(input.editor.text(), committed);
                input.apply_ime_event(&mut font_ctx, &mut layout_ctx, BlitzImeEvent::Disabled);
                assert_eq!(input.editor.text(), committed);
            }
        }
    }

    #[test]
    fn ime_commit_without_preedit() {
        let mut input = TextInputData::new(false);
        input.apply_ime_event(
            &mut FontContext::new(),
            &mut LayoutContext::new(),
            BlitzImeEvent::Commit("text".into()),
        );
        assert_eq!(input.editor.text(), "text");
    }
}

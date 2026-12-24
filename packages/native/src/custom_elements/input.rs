//! Native single-line and multiline text editors with platform IME support.
//!
//! Caret blinking is ported from Comet's `crates/ui/src/composer.rs` (MIT).

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet, VecDeque};
use std::ops::Range;
use std::rc::Rc;
use std::time::{Duration, Instant};

use gpui::{
    actions, div, fill, point, prelude::*, px, relative, size, App, Bounds, ClipboardItem, Context,
    CursorStyle, ElementInputHandler, Entity, EntityInputHandler, FocusHandle, GlobalElementId,
    KeyBinding, LayoutId, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, PaintQuad,
    Pixels, Point, ScrollEvent, SharedString, StrikethroughStyle, Style, Task, TextRun, TextStyle, UTF16Selection,
    UnderlineStyle, Window, WrappedLine,
};
use unicode_segmentation::{GraphemeCursor, UnicodeSegmentation};

use super::data_grid::{offset_for_thumb, thumb, Thumb};
use super::text_editor::highlights::{rebase_highlight, HighlightSpan, Highlights, SpanStyle};
use super::text_editor::revision::{rebase_offset, Bias, RebaseError, RevisionLog};
use super::text_editor::rows::Counts;
use super::text_editor::segments::{segment_ends, LONG_LINE};
use super::text_editor::storage::{Edit, TextStorage};
use super::text_editor::undo::{EditKind, Transaction, UndoHistory};
use super::text_editor::Selection;
use super::{CustomCallContext, CustomElement, CustomElementFactory, CustomRenderContext};
use crate::element_tree::{TextCaretPayload, TextEditPayload, TextSelectionPayload};
use crate::renderer::{emit_event_full, EventCallback};
use crate::syntax::HighlightKind;
use crate::theme::{SyntaxPalette, Theme};

actions!(
    solo_text_editor,
    [
        Backspace,
        Delete,
        Left,
        Right,
        Up,
        Down,
        SelectLeft,
        SelectRight,
        SelectUp,
        SelectDown,
        SelectAll,
        Home,
        End,
        DocStart,
        DocEnd,
        SelectHome,
        SelectEnd,
        SelectDocStart,
        SelectDocEnd,
        WordLeft,
        WordRight,
        SelectWordLeft,
        SelectWordRight,
        DeleteWordLeft,
        DeleteWordRight,
        DeleteToLineStart,
        DeleteToLineEnd,
        Copy,
        Cut,
        Paste,
        Undo,
        Redo,
        Newline,
        Submit,
        PageUp,
        PageDown,
        SelectPageUp,
        SelectPageDown,
    ]
);

const INPUT_KEY_CONTEXT: &str = "SoloInput";
const TEXTAREA_KEY_CONTEXT: &str = "SoloTextarea";
const CARET_BLINK_MS: u64 = 500;
/// `TextEditorState::rows` counts quarters of a line, so a line in a larger
/// font can take part of another line's height more.
const ROW_UNITS: usize = 4;
/// The underline under a misspelled word.
const MISSPELLED: u32 = 0xef4444ff;
/// How long typing and scrolling pause before spelling is checked.
const SPELLING_PAUSE: Duration = Duration::from_millis(300);
/// Texts whose spelling is remembered.
const SPELLING_CACHE: usize = 2_000;
/// The most segments shaped above a scroll position set before the first
/// paint, so that it lands where it was read.
const MEASURED_AHEAD: usize = 10_000;
/// The scrollbar, drawn as the data grid's.
const SCROLLBAR_WIDTH: f32 = 8.0;
const SCROLLBAR_INSET: f32 = 2.0;

fn caret_visible(ms_since_activity: u64) -> bool {
    (ms_since_activity / CARET_BLINK_MS) % 2 == 0
}

fn utf16_offset_to_utf8(text: &str, offset: usize) -> usize {
    let mut utf8_offset = 0;
    let mut utf16_count = 0;
    for character in text.chars() {
        if utf16_count >= offset {
            break;
        }
        utf16_count += character.len_utf16();
        utf8_offset += character.len_utf8();
    }
    utf8_offset
}

/// The runs for an editor's `text`, styled by the spans in `layers`, each
/// sorted and without overlaps and later ones on top, with the IME
/// composition in `marked` underlined.
fn editor_runs(
    text: &str,
    layers: &[Vec<HighlightSpan>],
    palette: &SyntaxPalette,
    font: &gpui::Font,
    color: gpui::Hsla,
    marked: Option<&Range<usize>>,
) -> Vec<TextRun> {
    let mut cuts = vec![0, text.len()];
    let ranges = layers.iter().flatten().map(|span| &span.range).chain(marked);
    cuts.extend(ranges.flat_map(|range| [range.start.min(text.len()), range.end.min(text.len())]));
    cuts.sort_unstable();
    cuts.dedup();
    let mut next = vec![0; layers.len()];
    let mut runs = Vec::with_capacity(cuts.len());
    for piece in cuts.windows(2) {
        let (start, end) = (piece[0], piece[1]);
        let mut style = SpanStyle::default();
        for (layer, next) in layers.iter().zip(&mut next) {
            while layer.get(*next).is_some_and(|span| span.range.end <= start) {
                *next += 1;
            }
            if let Some(span) = layer.get(*next).filter(|span| span.range.start <= start) {
                style = style.under(span.style);
            }
        }
        let composed = marked.is_some_and(|marked| marked.start <= start && end <= marked.end);
        runs.push(styled_run(end - start, style, composed, palette, font, color));
    }
    if runs.is_empty() {
        runs.push(styled_run(0, SpanStyle::default(), false, palette, font, color));
    }
    runs
}

fn styled_run(
    len: usize,
    style: SpanStyle,
    composed: bool,
    palette: &SyntaxPalette,
    font: &gpui::Font,
    color: gpui::Hsla,
) -> TextRun {
    let color = style.color.or(style.token.map(|kind| palette.color(kind))).unwrap_or(color);
    let mut font = font.clone();
    if let Some(bold) = style.bold {
        font.weight = if bold { gpui::FontWeight::BOLD } else { gpui::FontWeight::NORMAL };
    }
    if let Some(italic) = style.italic {
        font.style = if italic { gpui::FontStyle::Italic } else { gpui::FontStyle::Normal };
    }
    let misspelled = style.misspelled && !composed;
    let underlined = composed || misspelled || style.underline == Some(true);
    TextRun {
        len,
        font,
        color,
        background_color: style.background,
        underline: underlined.then(|| UnderlineStyle {
            color: Some(if misspelled { gpui::rgba(MISSPELLED).into() } else { color }),
            thickness: px(1.0),
            wavy: misspelled,
        }),
        strikethrough: (style.strikethrough == Some(true)).then_some(StrikethroughStyle {
            thickness: px(1.0),
            color: Some(color),
        }),
    }
}

/// How many bytes of the start of `line` are one level of `indent`: the
/// indent itself, a tab, or as many spaces as the indent is wide.
fn indent_width(line: &str, indent: &str) -> usize {
    if line.starts_with(indent) {
        return indent.len();
    }
    if line.starts_with('\t') {
        return 1;
    }
    let width = if indent.contains('\t') { 4 } else { indent.len() };
    line.bytes().take(width).take_while(|&byte| byte == b' ').count()
}

/// What a masked input draws for each grapheme.
const MASK: &str = "\u{2022}";

/// Where byte `index` of `text` is in its masked form.
fn masked_index(text: &str, index: usize) -> usize {
    text.grapheme_indices(true).take_while(|(start, _)| *start < index).count() * MASK.len()
}

/// The byte of `text` that byte `index` of its masked form stands for.
fn unmasked_index(text: &str, index: usize) -> usize {
    text.grapheme_indices(true)
        .nth(index / MASK.len())
        .map_or(text.len(), |(start, _)| start)
}

fn single_line_text(text: &str) -> String {
    text.replace("\r\n", " ").replace(['\r', '\n'], " ")
}

thread_local! {
    /// The keystroke being dispatched. GPUI runs key bindings before key
    /// listeners and never tells an action which key triggered it; an
    /// editor's action handlers read this to let its `captureKeys` through.
    static KEYSTROKE: RefCell<Option<gpui::Keystroke>> = const { RefCell::new(None) };
    /// The focused editor captures the keystroke behind this Tab focus step.
    static FOCUS_STEP_CAPTURED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

pub fn init(cx: &mut App) {
    let mut bindings = text_editor_bindings(INPUT_KEY_CONTEXT, false);
    bindings.extend(text_editor_bindings(TEXTAREA_KEY_CONTEXT, true));
    cx.bind_keys(bindings);
    // Interceptors run before bindings; observers after a binding handles
    // the key. A key that reaches the listeners is forgotten by the root's
    // first key listener (`forget_keystroke`), so an action dispatched later
    // from a menu or code never sees a stale key.
    cx.intercept_keystrokes(|event, _window, _cx| {
        KEYSTROKE.with(|current| *current.borrow_mut() = Some(event.keystroke.clone()));
    })
    .detach();
    cx.observe_keystrokes(|_event, _window, _cx| forget_keystroke())
        .detach();
}

/// The key being dispatched has reached the key listeners: every binding
/// for it has run.
pub(crate) fn forget_keystroke() {
    KEYSTROKE.with(|current| current.borrow_mut().take());
    FOCUS_STEP_CAPTURED.set(false);
}

/// Whether the focused editor captures the key behind this Tab focus step,
/// so focus must stay where it is. Clears the flag.
pub(crate) fn focus_step_captured() -> bool {
    FOCUS_STEP_CAPTURED.replace(false)
}

/// Whether the app handles `keystroke` itself (`captureKeys`). The editor
/// then leaves it alone and reports it through `keyDown`.
fn captures(capture_keys: &[gpui::KeybindingKeystroke], keystroke: &gpui::Keystroke) -> bool {
    capture_keys.iter().any(|target| keystroke.should_match(target))
}

/// Parses `captureKeys` entries; an entry that is not a chord is skipped.
fn parse_capture_keys(value: &serde_json::Value) -> Vec<gpui::KeybindingKeystroke> {
    let Some(entries) = value.as_array() else {
        return Vec::new();
    };
    entries
        .iter()
        .filter_map(|entry| {
            let source = entry.as_str()?;
            match crate::application_commands::parse_chord(source) {
                Ok(keystroke) => Some(gpui::KeybindingKeystroke::from_keystroke(keystroke)),
                Err(error) => {
                    log::warn!("captureKeys: skipping {source:?}: {error}");
                    None
                }
            }
        })
        .collect()
}

fn text_editor_bindings(context: &'static str, multiline: bool) -> Vec<KeyBinding> {
    let context = Some(context);
    let mut bindings = vec![
        KeyBinding::new("enter", Submit, context),
        KeyBinding::new("shift-enter", Newline, context),
        KeyBinding::new("backspace", Backspace, context),
        KeyBinding::new("delete", Delete, context),
        KeyBinding::new("left", Left, context),
        KeyBinding::new("right", Right, context),
        KeyBinding::new("shift-left", SelectLeft, context),
        KeyBinding::new("shift-right", SelectRight, context),
        KeyBinding::new("home", Home, context),
        KeyBinding::new("end", End, context),
        KeyBinding::new("shift-home", SelectHome, context),
        KeyBinding::new("shift-end", SelectEnd, context),
        KeyBinding::new("cmd-left", Home, context),
        KeyBinding::new("cmd-right", End, context),
        KeyBinding::new("cmd-backspace", DeleteToLineStart, context),
        KeyBinding::new("cmd-delete", DeleteToLineEnd, context),
        KeyBinding::new("cmd-up", DocStart, context),
        KeyBinding::new("cmd-down", DocEnd, context),
        KeyBinding::new("shift-cmd-left", SelectHome, context),
        KeyBinding::new("shift-cmd-right", SelectEnd, context),
        KeyBinding::new("shift-cmd-up", SelectDocStart, context),
        KeyBinding::new("shift-cmd-down", SelectDocEnd, context),
    ];
    if multiline {
        bindings.extend([
            KeyBinding::new("up", Up, context),
            KeyBinding::new("down", Down, context),
            KeyBinding::new("shift-up", SelectUp, context),
            KeyBinding::new("shift-down", SelectDown, context),
            KeyBinding::new("pageup", PageUp, context),
            KeyBinding::new("pagedown", PageDown, context),
            KeyBinding::new("shift-pageup", SelectPageUp, context),
            KeyBinding::new("shift-pagedown", SelectPageDown, context),
        ]);
    }

    // `KeyBinding::new` takes `&'static str`, so each spelling is a literal.
    let word = if cfg!(target_os = "macos") {
        [
            "alt-backspace",
            "alt-delete",
            "alt-left",
            "alt-right",
            "shift-alt-left",
            "shift-alt-right",
        ]
    } else {
        [
            "ctrl-backspace",
            "ctrl-delete",
            "ctrl-left",
            "ctrl-right",
            "shift-ctrl-left",
            "shift-ctrl-right",
        ]
    };
    bindings.extend([
        KeyBinding::new(word[0], DeleteWordLeft, context),
        KeyBinding::new(word[1], DeleteWordRight, context),
        KeyBinding::new(word[2], WordLeft, context),
        KeyBinding::new(word[3], WordRight, context),
        KeyBinding::new(word[4], SelectWordLeft, context),
        KeyBinding::new(word[5], SelectWordRight, context),
    ]);
    let cmd = ["cmd-a", "cmd-c", "cmd-x", "cmd-v", "cmd-z", "shift-cmd-z"];
    let ctrl = ["ctrl-a", "ctrl-c", "ctrl-x", "ctrl-v", "ctrl-z", "shift-ctrl-z"];
    // On macOS, Ctrl has the keys below instead.
    let chords: &[_] = if cfg!(target_os = "macos") { &[cmd] } else { &[cmd, ctrl] };
    for &[all, copy, cut, paste, undo, redo] in chords {
        bindings.extend([
            KeyBinding::new(all, SelectAll, context),
            KeyBinding::new(copy, Copy, context),
            KeyBinding::new(cut, Cut, context),
            KeyBinding::new(paste, Paste, context),
            KeyBinding::new(undo, Undo, context),
            KeyBinding::new(redo, Redo, context),
        ]);
    }
    if cfg!(target_os = "macos") {
        // The Emacs-style keys every macOS text field has.
        bindings.extend([
            KeyBinding::new("ctrl-a", Home, context),
            KeyBinding::new("ctrl-e", End, context),
            KeyBinding::new("ctrl-b", Left, context),
            KeyBinding::new("ctrl-f", Right, context),
            KeyBinding::new("ctrl-h", Backspace, context),
            KeyBinding::new("ctrl-d", Delete, context),
            KeyBinding::new("ctrl-k", DeleteToLineEnd, context),
            KeyBinding::new("shift-ctrl-a", SelectHome, context),
            KeyBinding::new("shift-ctrl-e", SelectEnd, context),
            KeyBinding::new("shift-ctrl-b", SelectLeft, context),
            KeyBinding::new("shift-ctrl-f", SelectRight, context),
        ]);
        if multiline {
            bindings.extend([
                KeyBinding::new("ctrl-p", Up, context),
                KeyBinding::new("ctrl-n", Down, context),
            ]);
        }
    }
    bindings
}

pub struct InputFactory;

impl CustomElementFactory for InputFactory {
    fn element_type(&self) -> &str {
        "input"
    }

    fn create(&self, _id: u64) -> Box<dyn CustomElement> {
        Box::new(TextEditorElement::new(false))
    }
}

pub struct TextareaFactory;

impl CustomElementFactory for TextareaFactory {
    fn element_type(&self) -> &str {
        "textarea"
    }

    fn create(&self, _id: u64) -> Box<dyn CustomElement> {
        Box::new(TextEditorElement::new(true))
    }
}

/// Where an editor is scrolled, shared with its element: the scroll calls
/// have no access to the editor's state.
#[derive(Default)]
struct EditorScroll {
    top: Cell<f32>,
    /// A position to scroll to in the next frame.
    target: Cell<Option<f32>>,
}

struct TextEditorElement {
    multiline: bool,
    value: String,
    placeholder: String,
    masked: bool,
    read_only: bool,
    /// Whether Enter submits; otherwise it starts a new line in a textarea.
    submit_on_enter: bool,
    /// What Tab inserts in a textarea; without it Tab moves focus.
    indent: Option<Rc<str>>,
    min_rows: usize,
    max_rows: usize,
    /// Keys the app handles itself; see `captures`.
    capture_keys: Rc<[gpui::KeybindingKeystroke]>,
    /// Whether `value` changed since the editor last took it. Checked per
    /// render, so it must not cost a comparison of the whole text.
    value_changed: bool,
    spell_check: bool,
    scroll: Rc<EditorScroll>,
    theme: Theme,
    state: Option<Entity<TextEditorState>>,
}

impl TextEditorElement {
    fn new(multiline: bool) -> Self {
        Self {
            multiline,
            value: String::new(),
            placeholder: String::new(),
            masked: false,
            read_only: false,
            submit_on_enter: true,
            indent: None,
            min_rows: 1,
            max_rows: if multiline { 10 } else { 1 },
            capture_keys: Rc::from([]),
            value_changed: false,
            spell_check: false,
            scroll: Rc::default(),
            theme: Theme::dark(),
            state: None,
        }
    }

    /// The editor state, created on first use, with this element's props and
    /// listeners applied. Render and `call` both go through it, so a call made
    /// before the first paint sees the latest props too.
    fn sync_state(
        &mut self,
        id: u64,
        events: &HashSet<String>,
        callback: &Option<EventCallback>,
        focus_handle: &FocusHandle,
        cx: &mut Context<crate::renderer::SoloView>,
    ) -> Entity<TextEditorState> {
        let emits_change = events.contains("change");
        let emits_submit = events.contains("submit");
        let emits_key_down = events.contains("keyDown");
        let emits_key_up = events.contains("keyUp");
        let emits_selection_change = events.contains("selectionChange");
        let emits_scroll_change = events.contains("scrollChange");
        let callback = callback.clone();

        if self.state.is_none() {
            // The new editor starts with the current value.
            self.value_changed = false;
        }
        let state = self
            .state
            .get_or_insert_with(|| {
                let value = self.value.clone();
                let multiline = self.multiline;
                let focus_handle = focus_handle.clone();
                // The update below applies the rest of the props.
                cx.new(move |cx| TextEditorState::new(id, value, multiline, focus_handle, cx))
            })
            .clone();

        let value_changed = std::mem::take(&mut self.value_changed);
        state.update(cx, |state, cx| {
            state.callback = callback;
            state.emits_change = emits_change;
            state.emits_submit = emits_submit;
            state.emits_key_down = emits_key_down;
            state.emits_key_up = emits_key_up;
            state.emits_selection_change = emits_selection_change;
            state.emits_scroll_change = emits_scroll_change;
            state.scroll = self.scroll.clone();
            state.placeholder = self.placeholder.clone().into();
            state.read_only = self.read_only;
            state.submit_on_enter = self.submit_on_enter || !self.multiline;
            state.indent = self.indent.clone().filter(|_| self.multiline);
            let masked = self.masked && !self.multiline;
            if state.masked != masked {
                state.masked = masked;
                // The caret keeps its place in the text, not on screen.
                state.follow_cursor = true;
                cx.notify();
            }
            let spell_check = self.spell_check && !masked;
            if state.spell_check != spell_check {
                state.spell_check = spell_check;
                state.stop_spelling();
                cx.notify();
            }
            state.min_rows = self.min_rows.max(1);
            state.max_rows = self.max_rows.max(state.min_rows);
            if state.caret_color != self.theme.caret {
                state.caret_color = self.theme.caret;
                cx.notify();
            }
            state.syntax_palette = self.theme.syntax.clone();
            state.capture_keys = self.capture_keys.clone();
            if value_changed {
                state.sync_prop_value(self.value.clone(), cx);
            }
        });

        state
    }
}

impl CustomElement for TextEditorElement {
    fn render(
        &mut self,
        ctx: CustomRenderContext,
        _window: &mut Window,
        cx: &mut Context<crate::renderer::SoloView>,
    ) -> gpui::AnyElement {
        let focus_handle = ctx
            .focus_handle
            .cloned()
            .unwrap_or_else(|| cx.focus_handle());
        let state = self.sync_state(ctx.id, ctx.events, ctx.event_callback, &focus_handle, cx);

        let element_id = gpui::SharedString::from(format!("__solo_editor_{}", ctx.id));
        let mut editor = div()
            .id(element_id)
            .relative()
            .flex()
            .min_w_0()
            .w_full()
            .track_focus(&focus_handle)
            .child(crate::automation::bounds_tracker(ctx.id))
            .child(state);
        if let Some(style) = ctx.style {
            editor = crate::renderer::apply_styles(editor, style);
        }
        if ctx.events.contains("click") {
            let callback = ctx.event_callback.clone();
            let id = ctx.id;
            editor = editor.on_click(move |event, _window, _cx| {
                emit_event_full(&callback, id, "click", |payload| {
                    let (x, y) = crate::renderer::point_to_xy(event.position());
                    payload.x = Some(x);
                    payload.y = Some(y);
                    payload.modifiers = Some(event.modifiers().into());
                });
            });
        }
        editor.into_any_element()
    }

    fn set_prop(&mut self, key: &str, value: serde_json::Value) {
        match key {
            "value" => {
                let value = value.as_str().unwrap_or_default();
                if value != self.value {
                    self.value = value.to_string();
                    self.value_changed = true;
                }
            }
            "placeholder" => self.placeholder = value.as_str().unwrap_or_default().to_string(),
            "masked" => self.masked = value.as_bool().unwrap_or(false),
            "readOnly" => self.read_only = value.as_bool().unwrap_or(false),
            "spellCheck" => self.spell_check = value.as_bool().unwrap_or(false),
            "submitOnEnter" => self.submit_on_enter = value.as_bool().unwrap_or(true),
            "indent" => {
                self.indent = value.as_str().filter(|indent| !indent.is_empty()).map(Rc::from)
            }
            "minRows" => self.min_rows = value.as_u64().unwrap_or(1) as usize,
            "maxRows" => {
                self.max_rows = value
                    .as_u64()
                    .unwrap_or(if self.multiline { 10 } else { 1 })
                    as usize
            }
            "theme" => self.theme = Theme::from_prop(Some(&value)),
            "captureKeys" => self.capture_keys = parse_capture_keys(&value).into(),
            _ => {}
        }
    }

    fn supported_props(&self) -> &[&str] {
        &[
            "value",
            "placeholder",
            "masked",
            "readOnly",
            "submitOnEnter",
            "spellCheck",
            "indent",
            "minRows",
            "maxRows",
            "theme",
            "captureKeys",
        ]
    }

    fn get_prop(&self, key: &str) -> Option<serde_json::Value> {
        match key {
            "value" => Some(self.value.clone().into()),
            "placeholder" => Some(self.placeholder.clone().into()),
            "masked" => Some(self.masked.into()),
            "readOnly" => Some(self.read_only.into()),
            "spellCheck" => Some(self.spell_check.into()),
            "submitOnEnter" => Some(self.submit_on_enter.into()),
            "indent" => self.indent.as_deref().map(Into::into),
            "minRows" => Some(self.min_rows.into()),
            "maxRows" => Some(self.max_rows.into()),
            _ => None,
        }
    }

    fn supported_events(&self) -> &[&str] {
        &[
            "change",
            "selectionChange",
            "scrollChange",
            "submit",
            "click",
            "keyDown",
            "keyUp",
            "focus",
            "blur",
        ]
    }

    fn destroy(&mut self) {
        self.state = None;
    }

    fn scroll_offset(&self) -> Option<Point<Pixels>> {
        let top = self.scroll.target.get().unwrap_or(self.scroll.top.get());
        // Native offsets are negative, as a ScrollHandle's.
        self.multiline.then(|| point(px(0.0), px(0.0 - top)))
    }

    fn scroll_to(&mut self, offset: Point<Pixels>) -> bool {
        if self.multiline {
            self.scroll.target.set(Some((0.0 - f32::from(offset.y)).max(0.0)));
        }
        self.multiline
    }

    fn call(
        &mut self,
        ctx: CustomCallContext,
        method: &str,
        args: serde_json::Value,
        _window: &mut Window,
        cx: &mut Context<crate::renderer::SoloView>,
    ) -> Result<serde_json::Value, String> {
        let focus_handle = ctx
            .focus_handle
            .cloned()
            .unwrap_or_else(|| cx.focus_handle());
        let state = self.sync_state(ctx.id, ctx.events, ctx.event_callback, &focus_handle, cx);
        state.update(cx, |state, cx| state.call(method, args, cx))
    }
}

/// What caused an edit. Reported with `change` events.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EditOrigin {
    User,
    Undo,
    Redo,
    /// `applyEdits` from JS.
    Api,
    /// A new `value` prop.
    Value,
}

impl EditOrigin {
    fn name(self) -> &'static str {
        match self {
            Self::User => "user",
            Self::Undo => "undo",
            Self::Redo => "redo",
            Self::Api => "api",
            Self::Value => "value",
        }
    }
}

/// An edit or selection from JS, in UTF-16 offsets.
#[derive(serde::Deserialize)]
struct EditArg {
    start: usize,
    end: usize,
    text: String,
}

#[derive(serde::Deserialize)]
struct SelectionArg {
    anchor: usize,
    head: usize,
}

#[derive(serde::Deserialize)]
struct SetSelectionsArgs {
    selections: Vec<SelectionArg>,
    #[serde(default)]
    reveal: bool,
}

#[derive(serde::Deserialize)]
struct ApplyEditsArgs {
    revision: u64,
    edits: Vec<EditArg>,
    selections: Option<Vec<SelectionArg>>,
    #[serde(default = "default_true")]
    undoable: bool,
}

/// A highlight from JS over `start..end`, in UTF-16 offsets.
#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct HighlightArg {
    start: usize,
    end: usize,
    token: Option<String>,
    color: Option<String>,
    background: Option<String>,
    bold: Option<bool>,
    italic: Option<bool>,
    underline: Option<bool>,
    strikethrough: Option<bool>,
    font_size: Option<f32>,
}

impl HighlightArg {
    fn style(&self) -> Result<SpanStyle, String> {
        let color = |value: &Option<String>| match value {
            Some(value) => crate::style::parse_color_hex(value)
                .map(|hex| Some(gpui::rgba(hex).into()))
                .ok_or_else(|| format!("setHighlights: unknown color {value:?}")),
            None => Ok(None),
        };
        let token = match &self.token {
            Some(token) => Some(
                HighlightKind::from_token(token)
                    .ok_or_else(|| format!("setHighlights: unknown token {token:?}"))?,
            ),
            None => None,
        };
        if let Some(size) = self.font_size.filter(|size| !(size.is_finite() && *size > 0.0)) {
            return Err(format!("setHighlights: fontSize {size} is not a positive number"));
        }
        let style = SpanStyle {
            token,
            color: color(&self.color)?,
            background: color(&self.background)?,
            bold: self.bold,
            italic: self.italic,
            underline: self.underline,
            strikethrough: self.strikethrough,
            font_size: self.font_size,
            misspelled: false,
        };
        if style == SpanStyle::default() {
            return Err(format!(
                "setHighlights: highlight {}..{} has no token or style",
                self.start, self.end
            ));
        }
        Ok(style)
    }
}

#[derive(serde::Deserialize)]
struct SpellingArgs {
    offset: usize,
}

#[derive(serde::Deserialize)]
struct RangeArg {
    start: usize,
    end: usize,
}

#[derive(serde::Deserialize)]
struct SetHighlightsArgs {
    revision: u64,
    highlights: Vec<HighlightArg>,
    range: Option<RangeArg>,
    /// The set of highlights to replace; each is on top of those set before.
    #[serde(default)]
    layer: String,
}

fn default_true() -> bool {
    true
}

fn parse_args<T: serde::de::DeserializeOwned>(method: &str, args: serde_json::Value) -> Result<T, String> {
    serde_json::from_value(args).map_err(|error| format!("{method}: {error}"))
}

/// What a line's layout depends on besides its text and highlights.
#[derive(Clone, PartialEq)]
struct ShapeStyle {
    font: gpui::Font,
    font_size: Pixels,
    color: gpui::Hsla,
    wrap_width: Option<Pixels>,
}

/// How far a word boundary search first looks from the caret.
const WORD_WINDOW: usize = 256;
/// How far past the window a word boundary search reads, so the word at the
/// window's near edge is whole.
const WORD_LOOKAROUND: usize = 64;

/// The last grapheme boundary at or before `index`. Word boundaries fall on
/// grapheme boundaries, so a window cut at one segments like the whole line
/// (flags, for one, pair up counting from the start of their run).
fn floor_grapheme_boundary(text: &str, mut index: usize) -> usize {
    index = index.min(text.len());
    while !text.is_char_boundary(index) {
        index -= 1;
    }
    let mut cursor = GraphemeCursor::new(index, text.len(), true);
    match cursor.is_boundary(text, 0) {
        Ok(false) => cursor.prev_boundary(text, 0).ok().flatten().unwrap_or(0),
        _ => index,
    }
}

/// The first grapheme boundary at or after `index`.
fn ceil_grapheme_boundary(text: &str, mut index: usize) -> usize {
    index = index.min(text.len());
    while !text.is_char_boundary(index) {
        index += 1;
    }
    let mut cursor = GraphemeCursor::new(index, text.len(), true);
    match cursor.is_boundary(text, 0) {
        Ok(false) => cursor.next_boundary(text, 0).ok().flatten().unwrap_or(text.len()),
        _ => index,
    }
}

/// Segments per line of `content`: a textarea cuts its long lines.
fn segment_counts(content: &TextStorage, multiline: bool) -> Vec<usize> {
    let mut counts = vec![1; content.line_count()];
    if multiline {
        // A long line is longer than a block's usual size, so only large
        // blocks can hold one.
        let mut offset = 0;
        for chunk in content.chunks() {
            if chunk.len() > LONG_LINE {
                let mut start = offset;
                for line in chunk.split_inclusive('\n') {
                    let text = line.strip_suffix('\n').unwrap_or(line);
                    if text.len() > LONG_LINE {
                        counts[content.line_of(start)] = segment_ends(text).len();
                    }
                    start += line.len();
                }
            }
            offset += chunk.len();
        }
    }
    counts
}

/// A segment shaped for the current frame.
struct VisibleLine {
    /// Its byte offset in the text.
    start: usize,
    /// Its top, in content coordinates.
    top: f32,
    row_height: Pixels,
    layout: WrappedLine,
}

/// A segment laid out.
struct ShapedSegment {
    layout: WrappedLine,
    /// The height of each of its rows, in `ROW_UNITS`.
    row_units: usize,
}

impl ShapedSegment {
    fn units(&self) -> usize {
        (self.layout.wrap_boundaries.len() + 1) * self.row_units
    }
}

/// The text a spelling check covers: it is out of date when this changes.
#[derive(Clone, PartialEq)]
struct SpellingView {
    revision: u64,
    range: Range<usize>,
    typing_at: Option<usize>,
}

/// What a mouse selection grows by: set by a single, double or triple click.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SelectUnit {
    Character,
    Word,
    Line,
}

struct TextEditorState {
    element_id: u64,
    callback: Option<EventCallback>,
    emits_change: bool,
    emits_submit: bool,
    emits_key_down: bool,
    emits_key_up: bool,
    emits_selection_change: bool,
    emits_scroll_change: bool,
    focus_handle: FocusHandle,
    content: TextStorage,
    /// Segments per line of `content`. A textarea lays a long line out in
    /// segments (see `segments.rs`); every other line is one.
    segments: Counts,
    /// The height of each segment in `ROW_UNITS`, measured as segments are
    /// shaped.
    rows: Counts,
    /// The segment ends of the last long line laid out: its line, the
    /// revision, and the ends relative to the line's start.
    long_line: RefCell<Option<(usize, u64, Rc<[usize]>)>>,
    revisions: RevisionLog,
    history: UndoHistory,
    placeholder: SharedString,
    multiline: bool,
    /// Draw a bullet per grapheme and keep the text off the clipboard. The
    /// text, selection and every offset stay the real ones; only shaping and
    /// hit testing go through `masked_index`.
    masked: bool,
    read_only: bool,
    submit_on_enter: bool,
    indent: Option<Rc<str>>,
    min_rows: usize,
    max_rows: usize,
    selected_range: Range<usize>,
    selection_reversed: bool,
    marked_range: Option<Range<usize>>,
    is_selecting: bool,
    /// What a drag selects by, and the word or line it started on.
    select_unit: SelectUnit,
    select_origin: Range<usize>,
    scroll: Rc<EditorScroll>,
    scroll_top: f32,
    /// The scroll position and range the last `scrollChange` reported.
    reported_scroll: Option<(f32, f32)>,
    /// Where on the scrollbar's thumb a drag holds it.
    thumb_grab: Option<f64>,
    scroll_left: f32,
    follow_cursor: bool,
    /// How lines are shaped at the width the editor is drawn at; `None`
    /// before its first prepaint. `rows` holds rows measured with it.
    shape: Option<ShapeStyle>,
    /// The font and colour of the last layout, for `set_draw_width`.
    layout_style: Option<ShapeStyle>,
    /// The lines shaped for this frame, top to bottom, for paint.
    visible: Vec<VisibleLine>,
    last_bounds: Option<Bounds<Pixels>>,
    line_height: Pixels,
    /// Lines shaped so far, for tests that check layout stays visible-only.
    #[cfg(test)]
    shaped: usize,
    caret_color: gpui::Hsla,
    blink_anchor: Instant,
    blink_task: Option<Task<()>>,
    syntax_palette: SyntaxPalette,
    /// The app's highlights (`setHighlights`) by layer, lowest first. Edits
    /// move them.
    highlight: Vec<(String, Highlights)>,
    spell_check: bool,
    /// The misspelled words found so far. Edits move them until their line
    /// is checked again.
    misspelled: Highlights,
    /// The spelling of recently checked texts.
    spelled: HashMap<String, Rc<[Range<usize>]>>,
    /// What the last check covers, or the one `spelling_task` will.
    spelling_view: Option<SpellingView>,
    spelling_task: Option<Task<()>>,
    /// The caret while the word it is in is being typed.
    typing_at: Option<usize>,
    /// The texts recent `change` events reported, oldest first. A controlled
    /// `value` that matches one is that event coming back, not a new value.
    /// The edits undoing each change reported to JS, oldest first, so a
    /// `value` the app built from an earlier change can be recognised.
    echoes: VecDeque<Vec<Edit>>,
    /// The selection the last `selectionChange` reported.
    reported_selection: Selection,
    /// Keys the app handles itself (`captureKeys`).
    capture_keys: Rc<[gpui::KeybindingKeystroke]>,
}

impl TextEditorState {
    fn new(
        element_id: u64,
        value: String,
        multiline: bool,
        focus_handle: FocusHandle,
        cx: &Context<Self>,
    ) -> Self {
        let cursor = value.len();
        let content = TextStorage::new(value);
        let segments = Counts::new(segment_counts(&content, multiline));
        let theme = Theme::dark();
        Self {
            element_id,
            callback: None,
            emits_change: false,
            emits_submit: false,
            emits_key_down: false,
            emits_key_up: false,
            emits_selection_change: false,
            emits_scroll_change: false,
            focus_handle,
            rows: Counts::new(vec![ROW_UNITS; segments.total()]),
            segments,
            long_line: RefCell::new(None),
            content,
            revisions: RevisionLog::new(),
            history: UndoHistory::default(),
            placeholder: SharedString::default(),
            multiline,
            masked: false,
            read_only: false,
            submit_on_enter: true,
            indent: None,
            min_rows: 1,
            max_rows: if multiline { 10 } else { 1 },
            selected_range: cursor..cursor,
            selection_reversed: false,
            marked_range: None,
            is_selecting: false,
            select_unit: SelectUnit::Character,
            select_origin: cursor..cursor,
            scroll: Rc::default(),
            scroll_top: 0.0,
            reported_scroll: None,
            thumb_grab: None,
            scroll_left: 0.0,
            follow_cursor: true,
            shape: None,
            layout_style: None,
            visible: Vec::new(),
            last_bounds: None,
            line_height: px(20.0),
            #[cfg(test)]
            shaped: 0,
            caret_color: theme.caret,
            blink_anchor: cx.background_executor().now(),
            blink_task: None,
            syntax_palette: theme.syntax,
            highlight: Vec::new(),
            spell_check: false,
            misspelled: Highlights::default(),
            spelled: HashMap::new(),
            spelling_view: None,
            spelling_task: None,
            typing_at: None,
            echoes: VecDeque::new(),
            reported_selection: Selection::caret(cursor),
            capture_keys: Rc::from([]),
        }
    }

    fn captures_dispatched_key(&self) -> bool {
        !self.capture_keys.is_empty()
            && KEYSTROKE.with(|current| {
                current.borrow().as_ref().is_some_and(|key| captures(&self.capture_keys, key))
            })
    }

    /// Tab (`forward`) or Shift+Tab: indent, or leave it to focus navigation.
    fn tab(&mut self, forward: bool, cx: &mut Context<Self>) {
        let captured = self.captures_dispatched_key();
        if let Some(indent) = self.indent.clone().filter(|_| !captured && !self.read_only) {
            self.indent_selection(&indent, forward, cx);
            return;
        }
        if captured {
            FOCUS_STEP_CAPTURED.set(true);
        }
        cx.propagate();
    }

    /// Insert `indent` at the caret, or indent every selected line; with
    /// `forward` false, take one level off each. One undo step.
    fn indent_selection(&mut self, indent: &str, forward: bool, cx: &mut Context<Self>) {
        let range = self.selected_range.clone();
        let first = self.content.line_of(range.start);
        let mut last = self.content.line_of(range.end);
        if forward && first == last {
            self.edit_range(range, indent, EditKind::Other, cx);
            return;
        }
        // A selection ending at a line's start does not include that line.
        if last > first && self.content.line_start(last) == range.end {
            last -= 1;
        }
        // Last first, so each edit's offsets hold when it is applied.
        let edits: Vec<Edit> = (first..=last)
            .rev()
            .filter_map(|line| {
                let (start, text) = self.content.line_with_newline(line);
                if forward {
                    let blank = text.trim_end_matches(['\r', '\n']).is_empty();
                    return (!blank).then(|| Edit::new(start..start, indent.to_string()));
                }
                let width = indent_width(text, indent);
                (width > 0).then(|| Edit::new(start..start + width, String::new()))
            })
            .collect();
        if edits.is_empty() {
            return;
        }
        let before = self.selection();
        // The indent of a line selected from its start joins the selection.
        let moved = edits.iter().fold(range, |range, edit| {
            let change = edit.change();
            let start = rebase_offset(range.start, change, Bias::Before);
            start..rebase_offset(range.end, change, Bias::After).max(start)
        });
        let inverse = self.commit(edits, EditOrigin::User, cx);
        self.set_selection(Selection::from_range(moved, before.reversed()));
        self.marked_range = None;
        self.history
            .record_transaction(Transaction::new(inverse, before, self.selection()));
    }

    /// Wraps an action handler so a captured key passes through it to the
    /// key listeners, which report it.
    fn unless_captured<A: gpui::Action>(
        handler: fn(&mut Self, &A, &mut Window, &mut Context<Self>),
    ) -> impl Fn(&mut Self, &A, &mut Window, &mut Context<Self>) + 'static {
        move |this, action, window, cx| {
            if this.captures_dispatched_key() {
                cx.propagate();
            } else {
                handler(this, action, window, cx);
            }
        }
    }

    fn reset_blink(&mut self, cx: &Context<Self>) {
        self.blink_anchor = cx.background_executor().now();
    }

    fn caret_shown(&mut self, window: &Window, cx: &mut Context<Self>) -> bool {
        if !self.focus_handle.is_focused(window) || !window.is_window_active() {
            self.blink_task = None;
            return false;
        }
        if self.blink_task.is_none() {
            self.reset_blink(cx);
            self.blink_task = Some(cx.spawn(async move |this, cx| loop {
                cx.background_executor()
                    .timer(Duration::from_millis(CARET_BLINK_MS))
                    .await;
                if this.update(cx, |_, cx| cx.notify()).is_err() {
                    break;
                }
            }));
        }
        caret_visible(self.blink_anchor.elapsed().as_millis() as u64)
    }

    fn selection(&self) -> Selection {
        Selection::from_range(self.selected_range.clone(), self.selection_reversed)
    }

    fn set_selection(&mut self, selection: Selection) {
        let anchor = self.content.clamp(selection.anchor);
        let head = self.content.clamp(selection.head);
        let selection = Selection { anchor, head };
        self.selected_range = selection.range();
        self.selection_reversed = selection.reversed();
    }

    /// Apply `edits` in order as one revision and return the edits that undo
    /// them, last first. Callers own the selection and the undo history.
    fn commit(&mut self, edits: Vec<Edit>, origin: EditOrigin, cx: &mut Context<Self>) -> Vec<Edit> {
        let mut changes = Vec::with_capacity(edits.len());
        let mut reported = Vec::new();
        let mut inverse = Vec::with_capacity(edits.len());
        for edit in &edits {
            // The log is in UTF-16, the unit JS holds stale offsets in.
            let change = self.content.utf16_change(edit);
            if self.emits_change {
                reported.push(TextEditPayload {
                    start: change.start as f64,
                    end: change.end() as f64,
                    text: edit.text.clone(),
                });
            }
            changes.push(change);
            for (_, highlight) in &mut self.highlight {
                highlight.map(edit.change());
            }
            self.misspelled.map(edit.change());
            let first_line = self.content.line_of(edit.range.start);
            let last_line = self.content.line_of(edit.range.end);
            let old_segments = self.segments.start_of(first_line)
                ..self.segments.start_of(last_line) + self.segments.get(last_line);
            inverse.push(self.content.apply(edit));
            let lines = first_line..first_line + edit.text.matches('\n').count() + 1;
            let counts: Vec<usize> = lines.map(|line| self.segment_count(line)).collect();
            // The rows measured before stay, in order, as estimates: an edit
            // seldom changes much how the text around it wraps.
            let kept = self.rows.slice(old_segments.clone());
            let rows = (0..counts.iter().sum())
                .map(|segment| kept.get(segment).copied().unwrap_or(ROW_UNITS))
                .collect();
            self.segments.splice(first_line..last_line + 1, counts);
            self.rows.splice(old_segments, rows);
        }
        inverse.reverse();
        self.revisions.push(changes);
        if matches!(origin, EditOrigin::User | EditOrigin::Undo | EditOrigin::Redo) {
            self.follow_cursor = true;
        }
        self.reset_blink(cx);
        self.emit_change(reported, origin, &inverse);
        cx.notify();
        inverse
    }

    /// Replace `range` with `text` as a user edit.
    fn edit_range(&mut self, range: Range<usize>, text: &str, kind: EditKind, cx: &mut Context<Self>) {
        let text = if self.multiline {
            text.to_string()
        } else {
            single_line_text(text)
        };
        let before = self.selection();
        let caret = range.start + text.len();
        let mut inverse = self.commit(vec![Edit::new(range, text)], EditOrigin::User, cx);
        self.selected_range = caret..caret;
        self.selection_reversed = false;
        self.marked_range = None;
        self.typing_at = Some(caret);
        let now = cx.background_executor().now();
        self.history.record(
            inverse.pop().expect("one edit"),
            before,
            self.selection(),
            kind,
            now,
        );
    }

    /// Replace the selection, or `fallback` when the selection is empty.
    fn delete_selection_or(&mut self, fallback: Range<usize>, cx: &mut Context<Self>) {
        if self.read_only {
            return;
        }
        let range = if self.selected_range.is_empty() {
            fallback
        } else {
            self.selected_range.clone()
        };
        if !range.is_empty() {
            self.edit_range(range, "", EditKind::Delete, cx);
        }
    }

    fn sync_prop_value(&mut self, value: String, cx: &mut Context<Self>) {
        if let Some(index) = self.echoed_change(&value) {
            self.echoes.drain(..=index);
            return;
        }
        self.echoes.clear();
        self.set_external_text(&value, cx);
    }

    /// The reported change whose text `value` is, if any. The latest is the
    /// current text; older ones are rebuilt by undoing the changes after
    /// them, which only happens when the app's value lags behind.
    fn echoed_change(&self, value: &str) -> Option<usize> {
        let last = self.echoes.len().checked_sub(1)?;
        if self.content == *value {
            return Some(last);
        }
        let mut text = self.content.to_string();
        for index in (0..last).rev() {
            for edit in &self.echoes[index + 1] {
                text.replace_range(edit.range.clone(), &edit.text);
            }
            if text == value {
                return Some(index);
            }
        }
        None
    }

    /// Take a new `value` as one edit of what differs, so the selection,
    /// scroll and undo history carry over. The edit itself is not undoable.
    fn set_external_text(&mut self, value: &str, cx: &mut Context<Self>) {
        let Some(edit) = self.content.diff(value) else {
            return;
        };
        let change = edit.change();
        let before = self.selection();
        self.commit(vec![edit], EditOrigin::Value, cx);
        self.set_selection(before.rebase(change));
        self.marked_range = None;
        self.history.rebase(change);
    }

    fn emit_change(&mut self, edits: Vec<TextEditPayload>, origin: EditOrigin, undo: &[Edit]) {
        if self.emits_change {
            // A `value` edit is already what the prop says.
            if origin != EditOrigin::Value {
                self.echoes.push_back(undo.to_vec());
                while self.echoes.len() > 32 {
                    self.echoes.pop_front();
                }
            }
            emit_event_full(&self.callback, self.element_id, "change", |payload| {
                // A textarea reports edits only: copying its whole text on
                // every keystroke grows with the document.
                payload.value = (!self.multiline).then(|| self.content.to_string());
                payload.revision = Some(self.revisions.revision() as f64);
                payload.edits = Some(edits);
                payload.origin = Some(origin.name().to_string());
            });
        }
    }

    /// Report the selection if it moved since the last report. Runs once per
    /// frame from prepaint, after layout, so several moves in one frame make
    /// one event and the caret position matches what is drawn.
    fn emit_selection_change(&mut self, bounds: Bounds<Pixels>, window: &Window) {
        let selection = self.selection();
        if selection == self.reported_selection {
            return;
        }
        self.reported_selection = selection;
        if !self.emits_selection_change {
            return;
        }
        let caret = self.caret_at(selection.head, window).map(|(caret, height)| TextCaretPayload {
            x: f32::from(bounds.left() + caret.x - px(self.scroll_left)) as f64,
            y: f32::from(bounds.top() + caret.y - px(self.scroll_top)) as f64,
            height: f32::from(height) as f64,
        });
        let selections = vec![TextSelectionPayload {
            anchor: self.offset_to_utf16(selection.anchor) as f64,
            head: self.offset_to_utf16(selection.head) as f64,
        }];
        let revision = self.revisions.revision() as f64;
        emit_event_full(&self.callback, self.element_id, "selectionChange", |payload| {
            payload.revision = Some(revision);
            payload.selections = Some(selections);
            payload.caret = caret;
        });
    }

    /// Report the scroll position if it or its range changed, once per frame.
    fn emit_scroll_change(&mut self, viewport_height: f32) {
        self.scroll.top.set(self.scroll_top);
        let max = (self.content_height() - viewport_height).max(0.0);
        if !self.multiline || self.reported_scroll == Some((self.scroll_top, max)) {
            return;
        }
        self.reported_scroll = Some((self.scroll_top, max));
        if self.emits_scroll_change {
            emit_event_full(&self.callback, self.element_id, "scrollChange", |payload| {
                payload.scroll_x = Some(0.0);
                payload.scroll_y = Some(f64::from(self.scroll_top));
                payload.max_scroll_x = Some(0.0);
                payload.max_scroll_y = Some(f64::from(max));
            });
        }
    }

    /// Forget every misspelled word; the next frame checks again if it is on.
    fn stop_spelling(&mut self) {
        self.misspelled = Highlights::default();
        self.spelling_view = None;
        self.spelling_task = None;
    }

    /// Check the spelling of the lines laid out for this frame once typing
    /// and scrolling pause, unless that was done.
    fn schedule_spelling(&mut self, cx: &mut Context<Self>) {
        let (Some(first), Some(last)) = (self.visible.first(), self.visible.last()) else {
            return;
        };
        if !self.spell_check || self.content.is_empty() {
            return;
        }
        let view = SpellingView {
            revision: self.revisions.revision(),
            range: first.start..last.start + last.layout.len(),
            typing_at: self.typing_at,
        };
        if self.spelling_view.as_ref() == Some(&view) {
            return;
        }
        self.spelling_view = Some(view);
        self.spelling_task = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(SPELLING_PAUSE).await;
            this.update(cx, |state, cx| state.check_spelling(cx)).ok();
        }));
    }

    fn check_spelling(&mut self, cx: &mut Context<Self>) {
        // An edit since is drawn by a frame that schedules another check.
        let Some(view) = self.spelling_view.clone() else {
            return;
        };
        if view.revision != self.revisions.revision() {
            return;
        }
        if self.spelled.len() > SPELLING_CACHE {
            self.spelled.clear();
        }
        let style = SpanStyle { misspelled: true, ..Default::default() };
        let mut found = Vec::new();
        for segment in self.segment_of(view.range.start)..=self.segment_of(view.range.end) {
            let (start, text) = self.segment_text(segment);
            let words = match self.spelled.get(text) {
                Some(words) => words.clone(),
                None => {
                    let text = text.to_string();
                    let words: Rc<[Range<usize>]> = crate::spelling::check(&text).into();
                    self.spelled.insert(text, words.clone());
                    words
                }
            };
            found.extend(
                words
                    .iter()
                    .map(|word| start + word.start..start + word.end)
                    .filter(|word| !view.typing_at.is_some_and(|at| word.start <= at && at <= word.end))
                    .map(|range| HighlightSpan { range, style }),
            );
        }
        let end = self.segment_of(view.range.end);
        let end = self.segment_text(end).0 + self.segment_text(end).1.len();
        self.misspelled.replace(view.range.start..end, found);
        cx.notify();
    }

    /// The marked word at `offset` and what to replace it with, or null.
    fn spelling_at(&self, offset: usize) -> serde_json::Value {
        let line = self.line_range_at(offset);
        let word = self
            .misspelled
            .overlapping(line)
            .map(|span| span.range)
            .find(|word| word.start <= offset && offset <= word.end);
        match word {
            Some(word) => serde_json::json!({
                "start": self.offset_to_utf16(word.start),
                "end": self.offset_to_utf16(word.end),
                "suggestions": crate::spelling::suggestions(&self.content.slice(word)),
            }),
            None => serde_json::Value::Null,
        }
    }

    /// Run a controller method from JS. Offsets in and out are UTF-16.
    fn call(
        &mut self,
        method: &str,
        args: serde_json::Value,
        cx: &mut Context<Self>,
    ) -> Result<serde_json::Value, String> {
        match method {
            "revision" => Ok(self.revisions.revision().into()),
            "getText" => Ok(self.content.to_string().into()),
            "getSelections" => {
                let selection = self.selection();
                Ok(serde_json::json!([{
                    "anchor": self.offset_to_utf16(selection.anchor),
                    "head": self.offset_to_utf16(selection.head),
                }]))
            }
            "setSelections" => {
                let args: SetSelectionsArgs = parse_args(method, args)?;
                let selection = self.primary_selection(&args.selections, method)?;
                self.set_selection(selection);
                self.marked_range = None;
                self.history.break_group();
                self.follow_cursor = args.reveal;
                self.reset_blink(cx);
                cx.notify();
                Ok(serde_json::Value::Null)
            }
            "applyEdits" => {
                let args: ApplyEditsArgs = parse_args(method, args)?;
                self.apply_edits_from_js(args, cx)
            }
            "setHighlights" => {
                let args: SetHighlightsArgs = parse_args(method, args)?;
                self.set_highlights_from_js(args, cx)
            }
            "getSpelling" => {
                let args: SpellingArgs = parse_args(method, args)?;
                Ok(self.spelling_at(self.offset_from_utf16(args.offset)))
            }
            _ => Err(format!("<{}> has no method {method:?}", self.element_type())),
        }
    }

    fn element_type(&self) -> &'static str {
        if self.multiline {
            "textarea"
        } else {
            "input"
        }
    }

    /// The last of `selections`, in bytes of the current text. Phase 1 keeps
    /// one selection, so the others are dropped.
    fn primary_selection(&self, selections: &[SelectionArg], method: &str) -> Result<Selection, String> {
        let primary = selections
            .last()
            .ok_or_else(|| format!("{method}: selections is empty"))?;
        Ok(Selection {
            anchor: self.offset_from_utf16(primary.anchor),
            head: self.offset_from_utf16(primary.head),
        })
    }

    /// `applyEdits`: rebase the edits from their revision to this one, then
    /// apply them as one revision. A rebase that runs into a later edit, or
    /// past the log, rejects the whole call and changes nothing.
    fn apply_edits_from_js(
        &mut self,
        args: ApplyEditsArgs,
        cx: &mut Context<Self>,
    ) -> Result<serde_json::Value, String> {
        let mut edits = args.edits;
        if let Some(edit) = edits.iter().find(|edit| edit.start > edit.end) {
            return Err(format!(
                "applyEdits: edit {}..{} ends before it starts",
                edit.start, edit.end
            ));
        }
        edits.sort_by_key(|edit| edit.start);
        if edits.windows(2).any(|pair| pair[0].end > pair[1].start) {
            return Err("applyEdits: edits overlap".into());
        }

        let rejected = |reason: &str, revision: u64| {
            Ok(serde_json::json!({ "applied": false, "reason": reason, "revision": revision }))
        };
        let mut ranges = Vec::with_capacity(edits.len());
        for edit in &edits {
            match self.revisions.rebase_range(edit.start..edit.end, args.revision) {
                Ok(range) => ranges.push(range),
                Err(RebaseError::Conflict) => return rejected("conflict", self.revisions.revision()),
                Err(RebaseError::Expired) => return rejected("expired", self.revisions.revision()),
            }
        }
        if ranges.windows(2).any(|pair| pair[0].end > pair[1].start) {
            return rejected("conflict", self.revisions.revision());
        }
        let length = self.content.utf16_len();
        if let Some(range) = ranges.iter().find(|range| range.end > length) {
            return Err(format!(
                "applyEdits: edit {}..{} ends past the text, which is {length} long",
                range.start, range.end
            ));
        }

        // Last first, so each edit's offsets hold when it is applied.
        let edits: Vec<Edit> = ranges
            .iter()
            .zip(&edits)
            .rev()
            .map(|(range, edit)| {
                let text = if self.multiline {
                    edit.text.clone()
                } else {
                    single_line_text(&edit.text)
                };
                Edit::new(
                    self.offset_from_utf16(range.start)..self.offset_from_utf16(range.end),
                    text,
                )
            })
            .collect();
        let before = self.selection();
        if !edits.is_empty() {
            let inverse = self.commit(edits.clone(), EditOrigin::Api, cx);
            let after = match &args.selections {
                Some(selections) => self.primary_selection(selections, "applyEdits")?,
                None => edits.iter().fold(before, |selection, edit| selection.rebase(edit.change())),
            };
            self.set_selection(after);
            self.marked_range = None;
            if args.undoable {
                self.history
                    .record_transaction(Transaction::new(inverse, before, self.selection()));
            } else {
                for edit in &edits {
                    self.history.rebase(edit.change());
                }
            }
        } else if let Some(selections) = &args.selections {
            let selection = self.primary_selection(selections, "applyEdits")?;
            self.set_selection(selection);
            self.history.break_group();
            cx.notify();
        }
        Ok(serde_json::json!({ "applied": true, "revision": self.revisions.revision() }))
    }

    /// `setHighlights`: replace the highlights inside `range` (all of them
    /// without one) with `highlights`, both made against `revision` and moved
    /// past the edits since, as if they had been set then.
    fn set_highlights_from_js(
        &mut self,
        args: SetHighlightsArgs,
        cx: &mut Context<Self>,
    ) -> Result<serde_json::Value, String> {
        let mut spans = Vec::with_capacity(args.highlights.len());
        for highlight in &args.highlights {
            if highlight.start > highlight.end {
                return Err(format!(
                    "setHighlights: highlight {}..{} ends before it starts",
                    highlight.start, highlight.end
                ));
            }
            spans.push((highlight.start..highlight.end, highlight.style()?));
        }
        spans.sort_by_key(|(range, _)| range.start);
        if spans.windows(2).any(|pair| pair[0].0.end > pair[1].0.start) {
            return Err("setHighlights: highlights overlap".into());
        }
        if let Some(range) = &args.range {
            if range.start > range.end {
                return Err(format!(
                    "setHighlights: range {}..{} ends before it starts",
                    range.start, range.end
                ));
            }
            if let Some((outside, _)) = spans
                .iter()
                .find(|(span, _)| span.start < range.start || span.end > range.end)
            {
                return Err(format!(
                    "setHighlights: highlight {}..{} is outside range {}..{}",
                    outside.start, outside.end, range.start, range.end
                ));
            }
        }

        // Expiry is the only way a rebase fails, and it fails for any offset.
        if self.revisions.rebase_offset(0, args.revision, Bias::After).is_err() {
            return Ok(serde_json::json!({
                "applied": false,
                "reason": "expired",
                "revision": self.revisions.revision(),
            }));
        }
        let revisions = &self.revisions;
        let rebase = |range: Range<usize>| {
            rebase_highlight(range, |offset, bias| {
                revisions
                    .rebase_offset(offset, args.revision, bias)
                    .unwrap_or(offset)
            })
        };
        let length = self.content.utf16_len();
        let range = match &args.range {
            Some(range) => {
                let range = rebase(range.start..range.end);
                range.start.min(length)..range.end.min(length)
            }
            None => 0..length,
        };
        // Ascending UTF-16 offsets: the range around the spans in order.
        let mut offsets = vec![range.start];
        for (span, _) in &spans {
            let span = rebase(span.clone());
            if span.end > length {
                return Err(format!(
                    "setHighlights: highlight ends at {} past the text, which is {length} long",
                    span.end
                ));
            }
            offsets.extend([span.start, span.end]);
        }
        offsets.push(range.end);
        let bytes = self.content.offsets_from_utf16(&offsets);

        let added = bytes[1..bytes.len() - 1]
            .chunks(2)
            .zip(&spans)
            .filter(|(span, _)| span[0] < span[1])
            .map(|(span, (_, style))| HighlightSpan {
                range: span[0]..span[1],
                style: *style,
            })
            .collect();
        let index = self.highlight.iter().position(|(name, _)| *name == args.layer);
        let index = index.unwrap_or_else(|| {
            // The unnamed layer is the lowest, whenever it is set.
            let index = if args.layer.is_empty() { 0 } else { self.highlight.len() };
            self.highlight.insert(index, (args.layer, Highlights::default()));
            index
        });
        self.highlight[index].1.replace(bytes[0]..bytes[bytes.len() - 1], added);
        cx.notify();
        Ok(serde_json::json!({ "applied": true, "revision": self.revisions.revision() }))
    }

    fn emit_submit(&self) {
        if self.emits_submit {
            emit_event_full(&self.callback, self.element_id, "submit", |payload| {
                payload.value = Some(self.content.to_string());
            });
        }
    }

    fn cursor_offset(&self) -> usize {
        if self.selection_reversed {
            self.selected_range.start
        } else {
            self.selected_range.end
        }
    }

    fn move_to(&mut self, offset: usize, cx: &mut Context<Self>) {
        let offset = self.content.clamp(offset);
        self.selected_range = offset..offset;
        self.selection_reversed = false;
        self.history.break_group();
        self.typing_at = None;
        self.follow_cursor = true;
        self.reset_blink(cx);
        cx.notify();
    }

    fn select_to(&mut self, offset: usize, cx: &mut Context<Self>) {
        let offset = self.content.clamp(offset);
        self.history.break_group();
        self.typing_at = None;
        if self.selection_reversed {
            self.selected_range.start = offset;
        } else {
            self.selected_range.end = offset;
        }
        if self.selected_range.end < self.selected_range.start {
            self.selection_reversed = !self.selection_reversed;
            self.selected_range = self.selected_range.end..self.selected_range.start;
        }
        self.follow_cursor = true;
        self.reset_blink(cx);
        cx.notify();
    }

    // Grapheme and word boundaries never fall inside a line break, so each
    // search looks at the line holding `offset`, then the lines beyond it.
    // Within a line it looks at a window around `offset` that grows until it
    // finds the boundary, so a long line costs what the distance does.

    fn previous_boundary(&self, offset: usize) -> usize {
        if offset == 0 {
            return 0;
        }
        // At a line's start, the boundary is before the previous line break.
        let mut line = self.content.line_of(offset);
        if self.content.line_start(line) == offset {
            line -= 1;
        }
        let (start, text) = self.content.line_with_newline(line);
        let mut cursor = GraphemeCursor::new(offset - start, text.len(), true);
        cursor
            .prev_boundary(text, 0)
            .ok()
            .flatten()
            .map_or(start, |index| start + index)
    }

    fn next_boundary(&self, offset: usize) -> usize {
        if offset >= self.content.len() {
            return self.content.len();
        }
        let (start, text) = self.content.line_with_newline(self.content.line_of(offset));
        let mut cursor = GraphemeCursor::new(offset - start, text.len(), true);
        cursor
            .next_boundary(text, 0)
            .ok()
            .flatten()
            .map_or(start + text.len(), |index| start + index)
    }

    /// The start of the nearest word that starts before `offset`.
    /// A masked text is one word, so its spaces stay hidden.
    fn previous_word_boundary(&self, offset: usize) -> usize {
        if self.masked {
            return 0;
        }
        let mut line = self.content.line_of(offset);
        loop {
            let (start, text) = self.content.line_with_newline(line);
            let end = (offset - start).min(text.len());
            // Past the window's end, so a word ending at `end` is whole.
            let hi = ceil_grapheme_boundary(text, end + WORD_LOOKAROUND);
            let mut width = WORD_WINDOW;
            loop {
                let lo = floor_grapheme_boundary(text, end.saturating_sub(width));
                // A word at the window's start may begin before it.
                let found = text[lo..hi].split_word_bound_indices().rev().find_map(|(index, word)| {
                    let at = lo + index;
                    (at < end && (index > 0 || lo == 0) && !word.trim().is_empty()).then_some(at)
                });
                if let Some(at) = found {
                    return start + at;
                }
                if lo == 0 {
                    break;
                }
                width *= 2;
            }
            if line == 0 {
                return 0;
            }
            line -= 1;
        }
    }

    /// The end of the nearest word that ends after `offset`.
    fn next_word_boundary(&self, offset: usize) -> usize {
        if self.masked {
            return self.content.len();
        }
        let mut line = self.content.line_of(offset);
        while line < self.content.line_count() {
            let (start, text) = self.content.line_with_newline(line);
            let from = offset.saturating_sub(start);
            // Before the window's start, so the word holding `from` is whole.
            let lo = floor_grapheme_boundary(text, from.saturating_sub(WORD_LOOKAROUND));
            let mut width = WORD_WINDOW;
            loop {
                let hi = ceil_grapheme_boundary(text, from + width);
                // A word at the window's end may go on past it.
                let found = text[lo..hi].split_word_bound_indices().find_map(|(index, word)| {
                    let end = lo + index + word.len();
                    (end > from && (end < hi || hi == text.len()) && !word.trim().is_empty())
                        .then_some(end)
                });
                if let Some(end) = found {
                    return start + end;
                }
                if hi == text.len() {
                    break;
                }
                width *= 2;
            }
            line += 1;
        }
        self.content.len()
    }

    fn line_range_at(&self, offset: usize) -> Range<usize> {
        self.content.line_range_at(offset)
    }

    fn visual_line_boundary(&mut self, end: bool, window: &Window) -> usize {
        let Some(cursor) = self.point_for_index(self.cursor_offset(), window) else {
            let line = self.line_range_at(self.cursor_offset());
            return if end { line.end } else { line.start };
        };
        self.index_for_point(
            point(if end { px(1_000_000.0) } else { px(0.0) }, cursor.y + px(0.5)),
            window,
        )
    }

    fn backspace(&mut self, _: &Backspace, _: &mut Window, cx: &mut Context<Self>) {
        let cursor = self.cursor_offset();
        self.delete_selection_or(self.previous_boundary(cursor)..cursor, cx);
    }

    fn delete(&mut self, _: &Delete, _: &mut Window, cx: &mut Context<Self>) {
        let cursor = self.cursor_offset();
        self.delete_selection_or(cursor..self.next_boundary(cursor), cx);
    }

    fn left(&mut self, _: &Left, _: &mut Window, cx: &mut Context<Self>) {
        let offset = if self.selected_range.is_empty() {
            self.previous_boundary(self.cursor_offset())
        } else {
            self.selected_range.start
        };
        self.move_to(offset, cx);
    }

    fn right(&mut self, _: &Right, _: &mut Window, cx: &mut Context<Self>) {
        let offset = if self.selected_range.is_empty() {
            self.next_boundary(self.cursor_offset())
        } else {
            self.selected_range.end
        };
        self.move_to(offset, cx);
    }

    fn up(&mut self, _: &Up, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(offset) = self.next_row(false, window) {
            self.move_to(offset, cx);
        }
    }

    fn down(&mut self, _: &Down, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(offset) = self.next_row(true, window) {
            self.move_to(offset, cx);
        }
    }

    fn select_left(&mut self, _: &SelectLeft, _: &mut Window, cx: &mut Context<Self>) {
        self.select_to(self.previous_boundary(self.cursor_offset()), cx);
    }

    fn select_right(&mut self, _: &SelectRight, _: &mut Window, cx: &mut Context<Self>) {
        self.select_to(self.next_boundary(self.cursor_offset()), cx);
    }

    fn select_up(&mut self, _: &SelectUp, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(offset) = self.next_row(false, window) {
            self.select_to(offset, cx);
        }
    }

    fn select_down(&mut self, _: &SelectDown, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(offset) = self.next_row(true, window) {
            self.select_to(offset, cx);
        }
    }

    fn select_all(&mut self, _: &SelectAll, _: &mut Window, cx: &mut Context<Self>) {
        self.selected_range = 0..self.content.len();
        self.selection_reversed = false;
        self.history.break_group();
        self.reset_blink(cx);
        cx.notify();
    }

    fn home(&mut self, _: &Home, window: &mut Window, cx: &mut Context<Self>) {
        let offset = self.visual_line_boundary(false, window);
        self.move_to(offset, cx);
    }

    fn end(&mut self, _: &End, window: &mut Window, cx: &mut Context<Self>) {
        let offset = self.visual_line_boundary(true, window);
        self.move_to(offset, cx);
    }

    fn doc_start(&mut self, _: &DocStart, _: &mut Window, cx: &mut Context<Self>) {
        self.move_to(0, cx);
    }

    fn doc_end(&mut self, _: &DocEnd, _: &mut Window, cx: &mut Context<Self>) {
        self.move_to(self.content.len(), cx);
    }

    fn select_home(&mut self, _: &SelectHome, window: &mut Window, cx: &mut Context<Self>) {
        let offset = self.visual_line_boundary(false, window);
        self.select_to(offset, cx);
    }

    fn select_end(&mut self, _: &SelectEnd, window: &mut Window, cx: &mut Context<Self>) {
        let offset = self.visual_line_boundary(true, window);
        self.select_to(offset, cx);
    }

    fn select_doc_start(&mut self, _: &SelectDocStart, _: &mut Window, cx: &mut Context<Self>) {
        self.select_to(0, cx);
    }

    fn select_doc_end(&mut self, _: &SelectDocEnd, _: &mut Window, cx: &mut Context<Self>) {
        self.select_to(self.content.len(), cx);
    }

    fn word_left(&mut self, _: &WordLeft, _: &mut Window, cx: &mut Context<Self>) {
        self.move_to(self.previous_word_boundary(self.cursor_offset()), cx);
    }

    fn word_right(&mut self, _: &WordRight, _: &mut Window, cx: &mut Context<Self>) {
        self.move_to(self.next_word_boundary(self.cursor_offset()), cx);
    }

    fn select_word_left(&mut self, _: &SelectWordLeft, _: &mut Window, cx: &mut Context<Self>) {
        self.select_to(self.previous_word_boundary(self.cursor_offset()), cx);
    }

    fn select_word_right(&mut self, _: &SelectWordRight, _: &mut Window, cx: &mut Context<Self>) {
        self.select_to(self.next_word_boundary(self.cursor_offset()), cx);
    }

    fn delete_word_left(&mut self, _: &DeleteWordLeft, _: &mut Window, cx: &mut Context<Self>) {
        let cursor = self.cursor_offset();
        self.delete_selection_or(self.previous_word_boundary(cursor)..cursor, cx);
    }

    fn delete_word_right(&mut self, _: &DeleteWordRight, _: &mut Window, cx: &mut Context<Self>) {
        let cursor = self.cursor_offset();
        self.delete_selection_or(cursor..self.next_word_boundary(cursor), cx);
    }

    fn delete_to_line_start(
        &mut self,
        _: &DeleteToLineStart,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let cursor = self.cursor_offset();
        self.delete_selection_or(self.line_range_at(cursor).start..cursor, cx);
    }

    fn delete_to_line_end(&mut self, _: &DeleteToLineEnd, _: &mut Window, cx: &mut Context<Self>) {
        let cursor = self.cursor_offset();
        self.delete_selection_or(cursor..self.line_range_at(cursor).end, cx);
    }

    fn copy(&mut self, _: &Copy, _: &mut Window, cx: &mut Context<Self>) {
        if !self.masked && !self.selected_range.is_empty() {
            cx.write_to_clipboard(ClipboardItem::new_string(
                self.content.slice(self.selected_range.clone()).into_owned(),
            ));
        }
    }

    fn cut(&mut self, _: &Cut, window: &mut Window, cx: &mut Context<Self>) {
        if self.masked || self.read_only || self.selected_range.is_empty() {
            return;
        }
        self.copy(&Copy, window, cx);
        self.edit_range(self.selected_range.clone(), "", EditKind::Other, cx);
    }

    fn paste(&mut self, _: &Paste, _: &mut Window, cx: &mut Context<Self>) {
        if self.read_only {
            return;
        }
        if let Some(text) = cx.read_from_clipboard().and_then(|item| item.text()) {
            let range = self.marked_range.clone().unwrap_or(self.selected_range.clone());
            self.edit_range(range, &text, EditKind::Other, cx);
        }
    }

    fn undo(&mut self, _: &Undo, _: &mut Window, cx: &mut Context<Self>) {
        if self.read_only {
            return;
        }
        if let Some(transaction) = self.history.pop_undo() {
            let redo = self.commit(transaction.inverse.clone(), EditOrigin::Undo, cx);
            self.marked_range = None;
            self.set_selection(transaction.before);
            self.history.push_redo(transaction.with_inverse(redo));
        }
    }

    fn redo(&mut self, _: &Redo, _: &mut Window, cx: &mut Context<Self>) {
        if self.read_only {
            return;
        }
        if let Some(transaction) = self.history.pop_redo() {
            let undo = self.commit(transaction.inverse.clone(), EditOrigin::Redo, cx);
            self.marked_range = None;
            self.set_selection(transaction.after);
            self.history.push_redone(transaction.with_inverse(undo));
        }
    }

    fn newline(&mut self, _: &Newline, _: &mut Window, cx: &mut Context<Self>) {
        if self.multiline && !self.read_only {
            let range = self.marked_range.clone().unwrap_or(self.selected_range.clone());
            self.edit_range(range, "\n", EditKind::Other, cx);
        }
    }

    fn submit(&mut self, _: &Submit, window: &mut Window, cx: &mut Context<Self>) {
        if self.submit_on_enter {
            self.emit_submit();
        } else {
            self.newline(&Newline, window, cx);
        }
    }

    fn page_up(&mut self, _: &PageUp, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(offset) = self.page_target(-1.0, window) {
            self.move_to(offset, cx);
        }
    }

    fn page_down(&mut self, _: &PageDown, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(offset) = self.page_target(1.0, window) {
            self.move_to(offset, cx);
        }
    }

    fn select_page_up(&mut self, _: &SelectPageUp, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(offset) = self.page_target(-1.0, window) {
            self.select_to(offset, cx);
        }
    }

    fn select_page_down(&mut self, _: &SelectPageDown, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(offset) = self.page_target(1.0, window) {
            self.select_to(offset, cx);
        }
    }

    /// Where the caret lands a page away: the view's height less one line,
    /// which stays in sight. The view scrolls along with it.
    fn page_target(&mut self, direction: f32, window: &Window) -> Option<usize> {
        let line_height = f32::from(self.line_height);
        let height = self.last_bounds.map_or(0.0, |bounds| f32::from(bounds.size.height));
        let distance = direction * (height - line_height).max(line_height);
        let target = self.vertical_target(distance, window)?;
        // Prepaint clamps this to the text.
        self.scroll_top += distance;
        Some(target)
    }

    /// The offset in the row below the caret's, or above it.
    fn next_row(&mut self, down: bool, window: &Window) -> Option<usize> {
        let (_, height) = self.caret_at(self.cursor_offset(), window)?;
        // Just past the caret's own row.
        self.vertical_target(if down { f32::from(height) + 1.0 } else { -1.0 }, window)
    }

    /// The offset `distance` pixels below the caret, or above when negative.
    fn vertical_target(&mut self, distance: f32, window: &Window) -> Option<usize> {
        let current = self.point_for_index(self.cursor_offset(), window)?;
        let target_y = f32::from(current.y) + distance;
        if target_y < 0.0 {
            return Some(0);
        }
        if target_y >= self.content_height() {
            return Some(self.content.len());
        }
        Some(self.index_for_point(point(current.x, px(target_y)), window))
    }

    /// The height of every line, measured or estimated.
    fn content_height(&self) -> f32 {
        self.rows.total() as f32 * self.unit_height()
    }

    /// The height in pixels of one of `ROW_UNITS`.
    fn unit_height(&self) -> f32 {
        f32::from(self.line_height) / ROW_UNITS as f32
    }

    fn row_height(&self, row_units: usize) -> Pixels {
        px(row_units as f32 * self.unit_height())
    }

    /// How many segments `line` is laid out in.
    fn segment_count(&self, line: usize) -> usize {
        let (_, text) = self.content.line_with_newline(line);
        let text = text.strip_suffix('\n').unwrap_or(text);
        if self.multiline && text.len() > LONG_LINE {
            segment_ends(text).len()
        } else {
            1
        }
    }

    /// The segment ends of long line `line`, whose text is `text`. A frame
    /// asks for one long line many times, so the last one is kept.
    fn long_line_ends(&self, line: usize, text: &str) -> Rc<[usize]> {
        let revision = self.revisions.revision();
        if let Some((cached, at, ends)) = &*self.long_line.borrow() {
            if (*cached, *at) == (line, revision) {
                return ends.clone();
            }
        }
        let ends: Rc<[usize]> = segment_ends(text).into();
        *self.long_line.borrow_mut() = Some((line, revision, ends.clone()));
        ends
    }

    /// The start and text of `segment`, without its line break.
    fn segment_text(&self, segment: usize) -> (usize, &str) {
        let (line, first) = self.segments.item_at(segment);
        let (start, text) = self.content.line_with_newline(line);
        let text = text.strip_suffix('\n').unwrap_or(text);
        if self.segments.get(line) == 1 {
            return (start, text);
        }
        let ends = self.long_line_ends(line, text);
        let index = segment - first;
        let from = if index == 0 { 0 } else { ends[index - 1] };
        (start + from, &text[from..ends[index]])
    }

    /// The segment showing `offset`. An offset where a segment ends is
    /// shown at the start of the next one, as at a wrap.
    fn segment_of(&self, offset: usize) -> usize {
        let line = self.content.line_of(offset);
        let first = self.segments.start_of(line);
        if self.segments.get(line) == 1 {
            return first;
        }
        let (start, text) = self.content.line_with_newline(line);
        let ends = self.long_line_ends(line, text.strip_suffix('\n').unwrap_or(text));
        first + ends.partition_point(|&end| end <= offset - start).min(ends.len() - 1)
    }

    /// Shape `segment` the way the last layout shapes text, and record how
    /// many rows it takes. GPUI keeps the previous frame's line layouts, so a
    /// segment shaped again with the same text and runs costs a cache lookup.
    fn shape_segment(&mut self, segment: usize, window: &Window) -> Option<ShapedSegment> {
        let style = self.shape.clone()?;
        let layout = self.shape_segment_with(segment, &style, window)?;
        self.rows.set(segment, layout.units());
        Some(layout)
    }

    /// Shape `segment` with `style`, without recording its rows.
    fn shape_segment_with(
        &mut self,
        segment: usize,
        style: &ShapeStyle,
        window: &Window,
    ) -> Option<ShapedSegment> {
        let mut font_size = style.font_size;
        let (text, runs) = if self.content.is_empty() {
            let run = TextRun {
                len: self.placeholder.len(),
                font: style.font.clone(),
                color: gpui::rgba(0x8f8f8fff).into(),
                background_color: None,
                underline: None,
                strikethrough: None,
            };
            (self.placeholder.clone(), vec![run])
        } else {
            let (start, text) = self.segment_text(segment);
            let end = start + text.len();
            // Highlights would show the text's structure through the mask.
            let layers = self.highlight.iter().map(|(_, layer)| layer).chain([&self.misspelled]);
            let layers: Vec<Vec<HighlightSpan>> = layers
                .filter(|_| !self.masked)
                .map(|layer| {
                    layer
                        .overlapping(start..end)
                        .map(|span| HighlightSpan {
                            range: span.range.start.max(start) - start..span.range.end.min(end) - start,
                            style: span.style,
                        })
                        .collect()
                })
                .collect();
            // GPUI lays a line out in one size: its largest.
            for size in layers.iter().flatten().filter_map(|span| span.style.font_size) {
                font_size = font_size.max(px(size));
            }
            let marked = self
                .marked_range
                .as_ref()
                .map(|marked| marked.start.clamp(start, end) - start..marked.end.clamp(start, end) - start);
            let (text, marked) = if self.masked {
                (
                    MASK.repeat(text.graphemes(true).count()),
                    marked.map(|marked| masked_index(text, marked.start)..masked_index(text, marked.end)),
                )
            } else {
                (text.to_string(), marked)
            };
            let runs = editor_runs(
                &text,
                &layers,
                &self.syntax_palette,
                &style.font,
                style.color,
                marked.as_ref(),
            );
            (SharedString::from(text), runs)
        };
        let layout = window
            .text_system()
            .shape_text(text, font_size, &runs, style.wrap_width, None)
            .ok()?
            .into_iter()
            .next()?;
        #[cfg(test)]
        {
            self.shaped += 1;
        }
        let row_units = (font_size / style.font_size * ROW_UNITS as f32).ceil() as usize;
        Some(ShapedSegment { layout, row_units })
    }

    fn point_for_index(&mut self, index: usize, window: &Window) -> Option<Point<Pixels>> {
        self.caret_at(index, window).map(|(point, _)| point)
    }

    /// Where the caret at `index` is, and the height of its row.
    fn caret_at(&mut self, index: usize, window: &Window) -> Option<(Point<Pixels>, Pixels)> {
        let segment = self.segment_of(index);
        let (start, text) = self.segment_text(segment);
        let local = if self.masked { masked_index(text, index - start) } else { index - start };
        let shaped = self.shape_segment(segment, window)?;
        let row_height = self.row_height(shaped.row_units);
        let local = shaped.layout.position_for_index(local, row_height)?;
        let top = self.rows.start_of(segment) as f32 * self.unit_height();
        Some((point(local.x, local.y + px(top)), row_height))
    }

    fn index_for_point(&mut self, position: Point<Pixels>, window: &Window) -> usize {
        if self.content.is_empty() {
            return 0;
        }
        let y = f32::from(position.y).max(0.0);
        let (segment, first_unit) = self.rows.item_at((y / self.unit_height()) as usize);
        let (start, _) = self.segment_text(segment);
        let Some(shaped) = self.shape_segment(segment, window) else {
            return start;
        };
        let row_height = self.row_height(shaped.row_units);
        let height = f32::from(shaped.layout.size(row_height).height);
        let local_y =
            (y - first_unit as f32 * self.unit_height()).clamp(0.0, (height - 1.0).max(0.0));
        let index = shaped
            .layout
            .closest_index_for_position(point(position.x, px(local_y)), row_height)
            .unwrap_or_else(|index| index);
        let index = if self.masked { unmasked_index(self.segment_text(segment).1, index) } else { index };
        (start + index).min(self.content.len())
    }

    fn index_for_mouse_position(&mut self, position: Point<Pixels>, window: &Window) -> usize {
        let Some(bounds) = self.last_bounds else {
            return 0;
        };
        self.index_for_point(
            point(
                position.x - bounds.left() + px(self.scroll_left),
                position.y - bounds.top() + px(self.scroll_top),
            ),
            window,
        )
    }

    fn on_mouse_down(
        &mut self,
        event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        window.focus(&self.focus_handle, cx);
        if self.press_scrollbar(event.position) {
            cx.notify();
            return;
        }
        self.is_selecting = true;
        let index = self.index_for_mouse_position(event.position, window);
        self.press(index, event.click_count, event.modifiers.shift, cx);
    }

    /// Select from a press at `index`, by the number of clicks.
    fn press(&mut self, index: usize, clicks: usize, extend: bool, cx: &mut Context<Self>) {
        self.select_unit = match clicks {
            _ if extend => SelectUnit::Character,
            0 | 1 => SelectUnit::Character,
            2 => SelectUnit::Word,
            _ => SelectUnit::Line,
        };
        if extend {
            self.select_to(index, cx);
        } else if self.select_unit == SelectUnit::Character {
            self.move_to(index, cx);
        } else {
            self.select_origin = self.unit_at(index);
            self.drag_to(index, cx);
        }
    }

    /// The word or line at `index`. A masked text is one word.
    fn unit_at(&self, index: usize) -> Range<usize> {
        if self.masked {
            return 0..self.content.len();
        }
        let line = self.line_range_at(index);
        match self.select_unit {
            SelectUnit::Character => index..index,
            SelectUnit::Line => line,
            SelectUnit::Word => {
                let word = crate::text::selection::word_range(
                    &self.content.slice(line.clone()),
                    index - line.start,
                );
                line.start + word.start..line.start + word.end
            }
        }
    }

    /// Extend the selection to `index` by whole words or lines, keeping the
    /// one it started on.
    fn drag_to(&mut self, index: usize, cx: &mut Context<Self>) {
        if self.select_unit == SelectUnit::Character {
            self.select_to(index, cx);
            return;
        }
        let unit = self.unit_at(index);
        let origin = self.select_origin.clone();
        let backwards = unit.start < origin.start;
        let (anchor, head) = if backwards {
            (origin.end, unit.start)
        } else {
            (origin.start, unit.end.max(origin.end))
        };
        self.move_to(anchor, cx);
        self.select_to(head, cx);
    }

    /// The scrollbar's thumb along the view's height, when the text
    /// overflows it.
    fn scroll_thumb(&self) -> Option<Thumb> {
        let height = f64::from(f32::from(self.last_bounds?.size.height));
        let content = f64::from(self.content_height());
        // Half a pixel is rounding, not overflow.
        if !self.multiline || content <= height + 0.5 {
            return None;
        }
        thumb(height, height, content, f64::from(self.scroll_top))
    }

    /// Start dragging the scrollbar if `position` is on it. A press beside
    /// the thumb brings the thumb there first.
    fn press_scrollbar(&mut self, position: Point<Pixels>) -> bool {
        let (Some(thumb), Some(bounds)) = (self.scroll_thumb(), self.last_bounds) else {
            return false;
        };
        if position.x < bounds.right() - px(SCROLLBAR_WIDTH + SCROLLBAR_INSET) {
            return false;
        }
        let along = f64::from(f32::from(position.y - bounds.top()));
        let on_thumb = (thumb.start..thumb.start + thumb.len).contains(&along);
        self.thumb_grab = Some(if on_thumb { along - thumb.start } else { thumb.len / 2.0 });
        self.drag_scrollbar(position);
        true
    }

    fn drag_scrollbar(&mut self, position: Point<Pixels>) {
        let (Some(grab), Some(thumb), Some(bounds)) =
            (self.thumb_grab, self.scroll_thumb(), self.last_bounds)
        else {
            return;
        };
        let height = f64::from(f32::from(bounds.size.height));
        let along = f64::from(f32::from(position.y - bounds.top()));
        let content = f64::from(self.content_height());
        self.scroll_top =
            offset_for_thumb(height, thumb.len, height, content, along - grab) as f32;
        self.follow_cursor = false;
    }

    fn on_mouse_up(&mut self, _: &MouseUpEvent, _: &mut Window, _: &mut Context<Self>) {
        self.is_selecting = false;
        self.thumb_grab = None;
    }

    /// Runs for moves anywhere in the window, so a drag goes on outside the
    /// editor.
    fn on_mouse_move(&mut self, event: &MouseMoveEvent, window: &mut Window, cx: &mut Context<Self>) {
        if self.thumb_grab.is_some() {
            self.drag_scrollbar(event.position);
            cx.notify();
        } else if self.is_selecting {
            let index = self.index_for_mouse_position(event.position, window);
            self.drag_to(index, cx);
        }
    }

    fn on_scroll_wheel(
        &mut self,
        event: &ScrollEvent,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // .on_scroll listeners receive every wheel event in the window.
        // Only consume events that actually target this input — without a
        // position check an input with any scrollable overflow swallows
        // scrolling for the whole app (bubble order runs this handler before
        // other elements' scroll handlers).
        let Some(bounds) = self.last_bounds else {
            return;
        };
        let delta = event.delta.pixel_delta(self.line_height);
        let Some(new_scroll_top) = input_wheel_target(
            bounds,
            self.content_height(),
            f32::from(self.line_height),
            self.scroll_top,
            event.position,
            f32::from(delta.y),
        ) else {
            return;
        };
        self.scroll_top = new_scroll_top;
        self.follow_cursor = false;
        cx.stop_propagation();
        cx.notify();
    }

    fn offset_from_utf16(&self, offset: usize) -> usize {
        self.content.offset_from_utf16(offset)
    }

    fn offset_to_utf16(&self, offset: usize) -> usize {
        self.content.offset_to_utf16(offset)
    }

    fn range_to_utf16(&self, range: &Range<usize>) -> Range<usize> {
        self.offset_to_utf16(range.start)..self.offset_to_utf16(range.end)
    }

    fn range_from_utf16(&self, range: &Range<usize>) -> Range<usize> {
        self.offset_from_utf16(range.start)..self.offset_from_utf16(range.end)
    }

    /// Measure the text at `width` for layout. Only the lines filling the
    /// first `max_rows` rows are shaped: the height depends on nothing below
    /// them, and the rest are shaped as they scroll into view.
    ///
    /// Taffy may measure at several widths in one frame. Only the width the
    /// editor was last drawn at uses the row index; another one counts rows
    /// on its own, so it never discards the rows measured so far.
    fn layout_text(
        &mut self,
        width: Pixels,
        style: &TextStyle,
        max_rows: usize,
        window: &mut Window,
    ) -> f32 {
        self.line_height = window.line_height();
        let shape = ShapeStyle {
            font: style.font(),
            font_size: style.font_size.to_pixels(window.rem_size()),
            color: style.color,
            wrap_width: self.multiline.then_some(width),
        };
        let (mut segment, mut units) = (0, 0);
        let max_units = max_rows * ROW_UNITS;
        let height = if self.shape.as_ref() == Some(&shape) {
            while units <= max_units && segment < self.rows.len() {
                self.shape_segment(segment, window);
                units += self.rows.get(segment);
                segment += 1;
            }
            self.content_height()
        } else {
            let segments = self.segments.total();
            while units <= max_units && segment < segments {
                units += self
                    .shape_segment_with(segment, &shape, window)
                    .map_or(ROW_UNITS, |shaped| shaped.units());
                segment += 1;
            }
            // Segments below count one row each, as unmeasured ones do.
            (units + (segments - segment) * ROW_UNITS) as f32 * self.unit_height()
        };
        self.layout_style = Some(shape);
        height.max(f32::from(self.line_height))
    }

    /// Take `width` as the width lines wrap at, from the bounds the editor
    /// is drawn in. Rows measured at another width or font no longer hold.
    fn set_draw_width(&mut self, width: Pixels) {
        let Some(mut shape) = self.layout_style.clone() else {
            return;
        };
        shape.wrap_width = self.multiline.then_some(width);
        if self.shape.as_ref() != Some(&shape) {
            self.rows = Counts::new(vec![ROW_UNITS; self.segments.total()]);
            self.shape = Some(shape);
        }
    }

    /// Shape the lines in view and a viewport more on each side, for paint,
    /// keeping the line at the top of the view in place while their measured
    /// rows replace the estimates.
    fn layout_visible(&mut self, viewport_height: f32, window: &Window) {
        let unit_height = self.unit_height();
        let view_units = (viewport_height / unit_height).ceil() as usize + ROW_UNITS;
        let (anchor, anchor_unit) = self.rows.item_at((self.scroll_top / unit_height) as usize);
        let anchor_offset = self.scroll_top - anchor_unit as f32 * unit_height;
        let (first, _) = self.rows.item_at(anchor_unit.saturating_sub(view_units));
        let mut shaped = Vec::new();
        for segment in first..anchor {
            shaped.extend(self.shape_segment(segment, window).map(|line| (segment, line)));
        }
        let anchor_unit = self.rows.start_of(anchor);
        self.scroll_top = anchor_unit as f32 * unit_height + anchor_offset;
        let last_unit = anchor_unit + 2 * view_units;
        let mut segment = anchor;
        while segment < self.rows.len() && self.rows.start_of(segment) <= last_unit {
            shaped.extend(self.shape_segment(segment, window).map(|line| (segment, line)));
            segment += 1;
        }
        self.scroll_top = self
            .scroll_top
            .clamp(0.0, (self.content_height() - viewport_height).max(0.0));
        self.visible = shaped
            .into_iter()
            .map(|(segment, line)| VisibleLine {
                start: self.segment_text(segment).0,
                top: self.rows.start_of(segment) as f32 * unit_height,
                row_height: self.row_height(line.row_units),
                layout: line.layout,
            })
            .collect();
    }

    /// Take a position set through `scrollTo`. Before the first paint the
    /// lines above it are measured, so it lands on the text it was read at.
    fn take_scroll_target(&mut self, viewport_height: f32, window: &Window) {
        let Some(target) = self.scroll.target.take() else {
            return;
        };
        self.scroll_top = target;
        self.follow_cursor = false;
        if self.reported_scroll.is_none() {
            let last = ((target + viewport_height) / self.unit_height()) as usize;
            let mut segment = 0;
            while segment < self.rows.len().min(MEASURED_AHEAD) && self.rows.start_of(segment) <= last {
                self.shape_segment(segment, window);
                segment += 1;
            }
        }
        // Measure the last lines before clamping to them, to reach the end.
        let view_units = (viewport_height / self.unit_height()).ceil() as usize;
        if target + viewport_height >= self.content_height() {
            let mut segment = self.rows.len();
            let mut units = 0;
            while segment > 0 && units < view_units {
                segment -= 1;
                self.shape_segment(segment, window);
                units += self.rows.get(segment);
            }
        }
    }

    fn clamp_scroll(&mut self, viewport_width: f32, viewport_height: f32, window: &Window) {
        if self.follow_cursor {
            if let Some((cursor, height)) = self.caret_at(self.cursor_offset(), window) {
                let cursor_top = f32::from(cursor.y);
                if cursor_top < self.scroll_top {
                    self.scroll_top = cursor_top;
                } else if cursor_top + f32::from(height) > self.scroll_top + viewport_height {
                    self.scroll_top = cursor_top + f32::from(height) - viewport_height;
                }
                if !self.multiline {
                    let cursor_left = f32::from(cursor.x);
                    if cursor_left < self.scroll_left {
                        self.scroll_left = cursor_left;
                    } else if cursor_left + 2.0 > self.scroll_left + viewport_width {
                        self.scroll_left = cursor_left + 2.0 - viewport_width;
                    }
                }
            }
        }
        self.scroll_top = self
            .scroll_top
            .clamp(0.0, (self.content_height() - viewport_height).max(0.0));
        self.scroll_left = if self.multiline {
            0.0
        } else {
            let content_width = self
                .shape_segment(0, window)
                .map_or(0.0, |line| f32::from(line.layout.unwrapped_layout.width));
            self.scroll_left
                .clamp(0.0, (content_width + 2.0 - viewport_width).max(0.0))
        };
    }
}

impl EntityInputHandler for TextEditorState {
    fn text_for_range(
        &mut self,
        range_utf16: Range<usize>,
        actual_range: &mut Option<Range<usize>>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<String> {
        let range = self.range_from_utf16(&range_utf16);
        let actual = self.range_to_utf16(&range);
        actual_range.replace(actual.clone());
        if self.masked {
            // As many units as asked for, so offsets into it still hold.
            return Some(MASK.repeat(actual.len()));
        }
        Some(self.content.slice(range).into_owned())
    }

    fn selected_text_range(
        &mut self,
        _: bool,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<UTF16Selection> {
        Some(UTF16Selection {
            range: self.range_to_utf16(&self.selected_range),
            reversed: self.selection_reversed,
        })
    }

    fn marked_text_range(&self, _: &mut Window, _: &mut Context<Self>) -> Option<Range<usize>> {
        self.marked_range
            .as_ref()
            .map(|range| self.range_to_utf16(range))
    }

    fn unmark_text(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        self.marked_range = None;
        cx.notify();
    }

    fn replace_text_in_range(
        &mut self,
        range_utf16: Option<Range<usize>>,
        new_text: &str,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.read_only {
            return;
        }
        let range = range_utf16
            .as_ref()
            .map(|range| self.range_from_utf16(range))
            .or(self.marked_range.clone())
            .unwrap_or(self.selected_range.clone());
        let kind = if self.marked_range.is_some() {
            EditKind::Compose
        } else if new_text.contains(['\n', '\r']) || range.len() > 0 && !new_text.is_empty() {
            EditKind::Other
        } else if new_text.is_empty() {
            EditKind::Delete
        } else {
            EditKind::Insert
        };
        self.edit_range(range, new_text, kind, cx);
    }

    fn replace_and_mark_text_in_range(
        &mut self,
        range_utf16: Option<Range<usize>>,
        new_text: &str,
        new_selected_range_utf16: Option<Range<usize>>,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.read_only {
            return;
        }
        let range = range_utf16
            .as_ref()
            .map(|range| self.range_from_utf16(range))
            .or(self.marked_range.clone())
            .unwrap_or(self.selected_range.clone());
        let replacement = if self.multiline {
            new_text.to_string()
        } else {
            single_line_text(new_text)
        };
        // The first composition edit starts a transaction like typing does;
        // the rest of the composition joins it.
        let kind = if self.marked_range.is_some() {
            EditKind::Compose
        } else {
            EditKind::Insert
        };
        self.edit_range(range.clone(), &replacement, kind, cx);
        self.marked_range =
            (!replacement.is_empty()).then_some(range.start..range.start + replacement.len());
        self.selected_range = new_selected_range_utf16
            .as_ref()
            .map(|selected| {
                range.start + utf16_offset_to_utf8(&replacement, selected.start)
                    ..range.start + utf16_offset_to_utf8(&replacement, selected.end)
            })
            .unwrap_or_else(|| range.start + replacement.len()..range.start + replacement.len());
    }

    fn bounds_for_range(
        &mut self,
        range_utf16: Range<usize>,
        bounds: Bounds<Pixels>,
        window: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<Bounds<Pixels>> {
        let range = self.range_from_utf16(&range_utf16);
        let (start, height) = self.caret_at(range.start, window)?;
        Some(Bounds::new(
            point(
                bounds.left() + start.x - px(self.scroll_left),
                bounds.top() + start.y - px(self.scroll_top),
            ),
            size(px(2.0), height),
        ))
    }

    fn character_index_for_point(
        &mut self,
        position: Point<Pixels>,
        window: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<usize> {
        let index = self.index_for_mouse_position(position, window);
        Some(self.offset_to_utf16(index))
    }

    fn set_selected_text_range(
        &mut self,
        range_utf16: Range<usize>,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.selected_range = self.range_from_utf16(&range_utf16);
        self.selection_reversed = false;
        self.history.break_group();
        self.follow_cursor = true;
        self.reset_blink(cx);
        cx.notify();
    }

    fn text_length_utf16(&mut self, _: &mut Window, _: &mut Context<Self>) -> Option<usize> {
        Some(self.content.utf16_len())
    }

    fn accepts_text_input(&self, _: &mut Window, _: &mut Context<Self>) -> bool {
        !self.read_only
    }
}

impl gpui::Render for TextEditorState {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let key_down_callback = self.callback.clone();
        let key_up_callback = self.callback.clone();
        let element_id = self.element_id;
        let emits_key_down = self.emits_key_down;
        let capture_keys = self.capture_keys.clone();
        div()
            .key_context(if self.multiline {
                TEXTAREA_KEY_CONTEXT
            } else {
                INPUT_KEY_CONTEXT
            })
            .track_focus(&self.focus_handle)
            .cursor(CursorStyle::IBeam)
            .on_action(cx.listener(Self::unless_captured(Self::backspace)))
            .on_action(cx.listener(Self::unless_captured(Self::delete)))
            .on_action(cx.listener(Self::unless_captured(Self::left)))
            .on_action(cx.listener(Self::unless_captured(Self::right)))
            .on_action(cx.listener(Self::unless_captured(Self::up)))
            .on_action(cx.listener(Self::unless_captured(Self::down)))
            .on_action(cx.listener(Self::unless_captured(Self::select_left)))
            .on_action(cx.listener(Self::unless_captured(Self::select_right)))
            .on_action(cx.listener(Self::unless_captured(Self::select_up)))
            .on_action(cx.listener(Self::unless_captured(Self::select_down)))
            .on_action(cx.listener(Self::unless_captured(Self::select_all)))
            .on_action(cx.listener(Self::unless_captured(Self::home)))
            .on_action(cx.listener(Self::unless_captured(Self::end)))
            .on_action(cx.listener(Self::unless_captured(Self::doc_start)))
            .on_action(cx.listener(Self::unless_captured(Self::doc_end)))
            .on_action(cx.listener(Self::unless_captured(Self::select_home)))
            .on_action(cx.listener(Self::unless_captured(Self::select_end)))
            .on_action(cx.listener(Self::unless_captured(Self::select_doc_start)))
            .on_action(cx.listener(Self::unless_captured(Self::select_doc_end)))
            .on_action(cx.listener(Self::unless_captured(Self::word_left)))
            .on_action(cx.listener(Self::unless_captured(Self::word_right)))
            .on_action(cx.listener(Self::unless_captured(Self::select_word_left)))
            .on_action(cx.listener(Self::unless_captured(Self::select_word_right)))
            .on_action(cx.listener(Self::unless_captured(Self::delete_word_left)))
            .on_action(cx.listener(Self::unless_captured(Self::delete_word_right)))
            .on_action(cx.listener(Self::unless_captured(Self::delete_to_line_start)))
            .on_action(cx.listener(Self::unless_captured(Self::delete_to_line_end)))
            .on_action(cx.listener(Self::unless_captured(Self::copy)))
            .on_action(cx.listener(Self::unless_captured(Self::cut)))
            .on_action(cx.listener(Self::unless_captured(Self::paste)))
            .on_action(cx.listener(Self::unless_captured(Self::undo)))
            .on_action(cx.listener(Self::unless_captured(Self::redo)))
            .on_action(cx.listener(Self::unless_captured(Self::newline)))
            .on_action(cx.listener(Self::unless_captured(Self::submit)))
            .on_action(cx.listener(Self::unless_captured(Self::page_up)))
            .on_action(cx.listener(Self::unless_captured(Self::page_down)))
            .on_action(cx.listener(Self::unless_captured(Self::select_page_up)))
            .on_action(cx.listener(Self::unless_captured(Self::select_page_down)))
            // Tab focus navigation is the window's; the root's handler leaves
            // focus here when this editor captures the key.
            .on_action(cx.listener(|this, _: &crate::renderer::FocusNext, _, cx| {
                this.tab(true, cx)
            }))
            .on_action(cx.listener(|this, _: &crate::renderer::FocusPrevious, _, cx| {
                this.tab(false, cx)
            }))
            .on_mouse_down(MouseButton::Left, cx.listener(Self::on_mouse_down))
            .on_mouse_up(MouseButton::Left, cx.listener(Self::on_mouse_up))
            .on_mouse_up_out(MouseButton::Left, cx.listener(Self::on_mouse_up))
            .on_scroll(cx.listener(Self::on_scroll_wheel))
            .when(emits_key_down || !capture_keys.is_empty(), move |editor| {
                editor.on_key_down(move |event, _window, cx| {
                    if emits_key_down {
                        emit_event_full(&key_down_callback, element_id, "keyDown", |payload| {
                            payload.key = Some(event.keystroke.key.clone());
                            payload.key_char = event.keystroke.key_char.clone();
                            payload.is_held = Some(event.is_held);
                            payload.modifiers = Some(event.keystroke.modifiers.into());
                        });
                    }
                    // A captured key goes no further: no text input, and no
                    // ancestor's key listener.
                    if captures(&capture_keys, &event.keystroke) {
                        cx.stop_propagation();
                    }
                })
            })
            .when(self.emits_key_up, move |editor| {
                editor.on_key_up(move |event, _window, _cx| {
                    emit_event_full(&key_up_callback, element_id, "keyUp", |payload| {
                        payload.key = Some(event.keystroke.key.clone());
                        payload.key_char = event.keystroke.key_char.clone();
                        payload.modifiers = Some(event.keystroke.modifiers.into());
                    });
                })
            })
            .w_full()
            .min_w_0()
            .child(EditorTextElement {
                input: cx.entity(),
                min_rows: self.min_rows,
                max_rows: self.max_rows,
            })
    }
}

struct EditorTextElement {
    input: Entity<TextEditorState>,
    min_rows: usize,
    max_rows: usize,
}

struct EditorPrepaint {
    /// The scrollbar's thumb, and the area that shows the arrow cursor.
    scrollbar: Option<(PaintQuad, gpui::Hitbox)>,
    caret: Option<PaintQuad>,
    selection: Vec<PaintQuad>,
}

impl gpui::Element for EditorTextElement {
    type RequestLayoutState = ();
    type PrepaintState = EditorPrepaint;

    fn id(&self) -> Option<gpui::ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static core::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&gpui::InspectorElementId>,
        window: &mut Window,
        _: &mut App,
    ) -> (LayoutId, ()) {
        let mut style = Style::default();
        style.size.width = relative(1.0).into();
        let input = self.input.clone();
        let text_style = window.text_style();
        let min_rows = self.min_rows;
        let max_rows = self.max_rows.max(min_rows);
        let layout = window.request_measured_layout(style, move |known, available, window, cx| {
            let width = known.width.unwrap_or(match available.width {
                gpui::AvailableSpace::Definite(width) => width,
                _ => px(320.0),
            });
            let (content_height, line_height) = input.update(cx, |input, _| {
                let content_height = input.layout_text(width, &text_style, max_rows, window);
                (content_height, f32::from(input.line_height))
            });
            let height =
                content_height.clamp(min_rows as f32 * line_height, max_rows as f32 * line_height);
            size(width, px(height))
        });
        (layout, ())
    }

    fn prepaint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&gpui::InspectorElementId>,
        bounds: Bounds<Pixels>,
        _: &mut (),
        window: &mut Window,
        cx: &mut App,
    ) -> EditorPrepaint {
        self.input.update(cx, |input, cx| {
            input.last_bounds = Some(bounds);
            input.set_draw_width(bounds.size.width);
            let (width, height) = (f32::from(bounds.size.width), f32::from(bounds.size.height));
            input.take_scroll_target(height, window);
            input.clamp_scroll(width, height, window);
            input.layout_visible(height, window);
            input.emit_selection_change(bounds, window);
            input.schedule_spelling(cx);
            let origin = point(
                bounds.left() - px(input.scroll_left),
                bounds.top() - px(input.scroll_top),
            );
            let mut selection = Vec::new();
            let mut caret = None;
            if input.selected_range.is_empty() || input.content.is_empty() {
                let (caret_point, caret_height) = input
                    .caret_at(input.cursor_offset(), window)
                    .unwrap_or((point(px(0.0), px(0.0)), input.line_height));
                caret = Some(fill(
                    Bounds::new(
                        point(origin.x + caret_point.x, origin.y + caret_point.y),
                        size(px(2.0), caret_height),
                    ),
                    input.caret_color,
                ));
            } else if let (Some((start, start_height)), Some((end, end_height))) = (
                input.caret_at(input.selected_range.start, window),
                input.caret_at(input.selected_range.end, window),
            ) {
                let color = gpui::rgba(0x7c86ff59);
                if start.y == end.y {
                    selection.push(fill(
                        Bounds::from_corners(
                            point(origin.x + start.x, origin.y + start.y),
                            point(origin.x + end.x, origin.y + start.y + start_height),
                        ),
                        color,
                    ));
                } else {
                    selection.push(fill(
                        Bounds::from_corners(
                            point(origin.x + start.x, origin.y + start.y),
                            point(bounds.right(), origin.y + start.y + start_height),
                        ),
                        color,
                    ));
                    if end.y > start.y + start_height {
                        // Clip the middle to the view: a selection may span
                        // far more rows than fit in a quad's coordinates.
                        let top = (origin.y + start.y + start_height).max(bounds.top());
                        let bottom = (origin.y + end.y).min(bounds.bottom());
                        if bottom > top {
                            selection.push(fill(
                                Bounds::from_corners(
                                    point(origin.x, top),
                                    point(bounds.right(), bottom),
                                ),
                                color,
                            ));
                        }
                    }
                    selection.push(fill(
                        Bounds::from_corners(
                            point(origin.x, origin.y + end.y),
                            point(origin.x + end.x, origin.y + end.y + end_height),
                        ),
                        color,
                    ));
                }
            }
            input.emit_scroll_change(height);
            let scrollbar = input.scroll_thumb().map(|thumb| {
                let width = px(SCROLLBAR_WIDTH);
                let left = bounds.right() - width - px(SCROLLBAR_INSET);
                let bar = Bounds::new(
                    point(left, bounds.top() + px(thumb.start as f32)),
                    size(width, px(thumb.len as f32)),
                );
                let track = Bounds::from_corners(point(left, bounds.top()), bounds.bottom_right());
                let color = crate::theme::with_alpha(window.text_style().color, 0.28);
                (
                    fill(bar, color).corner_radii(width / 2.0),
                    window.insert_hitbox(track, gpui::HitboxBehavior::Normal),
                )
            });
            EditorPrepaint { scrollbar, caret, selection }
        })
    }

    fn paint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&gpui::InspectorElementId>,
        bounds: Bounds<Pixels>,
        _: &mut (),
        prepaint: &mut EditorPrepaint,
        window: &mut Window,
        cx: &mut App,
    ) {
        let focus_handle = self.input.read(cx).focus_handle.clone();
        window.handle_input(
            &focus_handle,
            ElementInputHandler::new(bounds, self.input.clone()),
            cx,
        );
        let input = self.input.clone();
        window.on_mouse_event(move |event: &MouseMoveEvent, phase, window, cx| {
            if phase == gpui::DispatchPhase::Bubble {
                input.update(cx, |input, cx| input.on_mouse_move(event, window, cx));
            }
        });
        window.with_content_mask(Some(gpui::ContentMask { bounds }), |window| {
            for quad in prepaint.selection.drain(..) {
                window.paint_quad(quad);
            }
            let (lines, scroll_top, scroll_left, display) =
                self.input.update(cx, |input, _| {
                    let lines = std::mem::take(&mut input.visible);
                    // The text of the lines shaped for this frame.
                    let display = match (lines.first(), lines.last()) {
                        _ if input.content.is_empty() => input.placeholder.clone(),
                        _ if input.masked => lines
                            .iter()
                            .map(|line| MASK.repeat(line.layout.len() / MASK.len()))
                            .collect::<Vec<_>>()
                            .join("\n")
                            .into(),
                        (Some(first), Some(last)) => input
                            .content
                            .slice(first.start..last.start + last.layout.len())
                            .into_owned()
                            .into(),
                        _ => SharedString::default(),
                    };
                    (
                        lines,
                        input.scroll_top,
                        input.scroll_left,
                        display,
                    )
                });
            crate::text::log_painted_text(window, display);
            for line in &lines {
                let origin = point(
                    bounds.left() - px(scroll_left),
                    bounds.top() + px(line.top - scroll_top),
                );
                let align = gpui::TextAlign::Left;
                line.layout
                    .paint_background(origin, line.row_height, align, Some(bounds), window, cx)
                    .ok();
                line.layout.paint(origin, line.row_height, align, Some(bounds), window, cx).ok();
            }
            self.input.update(cx, |input, _| input.visible = lines);
            let caret_shown = self
                .input
                .update(cx, |input, cx| input.caret_shown(window, cx));
            if caret_shown {
                if let Some(caret) = prepaint.caret.take() {
                    window.paint_quad(caret);
                }
            }
            if let Some((bar, track)) = prepaint.scrollbar.take() {
                window.paint_quad(bar);
                window.set_cursor_style(CursorStyle::Arrow, &track);
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::syntax::HighlightKind;

    fn span(range: Range<usize>, kind: HighlightKind) -> HighlightSpan {
        HighlightSpan { range, style: SpanStyle { token: Some(kind), ..Default::default() } }
    }

    #[test]
    fn runs_color_each_line_and_underline_the_composition() {
        let palette = Theme::dark().syntax;
        let plain = gpui::hsla(0.0, 0.0, 1.0, 1.0);
        let font = gpui::font("Menlo");
        // " é" is three bytes: the run lengths must follow bytes, not chars.
        let text = "ab\nSELECT é";
        let highlight = [vec![span(3..9, HighlightKind::Keyword)]];

        let runs = editor_runs(text, &highlight, &palette, &font, plain, None);
        let lens: Vec<_> = runs.iter().map(|run| run.len).collect();
        assert_eq!(lens, [3, 6, 3]);
        assert_eq!(runs[1].color, palette.keyword);
        assert_eq!(runs[2].color, plain);

        // The composition "b\nSE" splits the first and keyword runs.
        let runs = editor_runs(text, &highlight, &palette, &font, plain, Some(&(1..5)));
        let shape: Vec<_> = runs
            .iter()
            .map(|run| (run.len, run.color == palette.keyword, run.underline.is_some()))
            .collect();
        assert_eq!(
            shape,
            [
                (1, false, false),
                (2, false, true),
                (2, true, true),
                (4, true, false),
                (3, false, false),
            ]
        );
        assert_eq!(runs.iter().map(|run| run.len).sum::<usize>(), text.len());
    }

    #[test]
    fn runs_without_highlight_are_one_plain_run() {
        let palette = Theme::dark().syntax;
        let plain = gpui::hsla(0.0, 0.0, 1.0, 1.0);
        let runs = editor_runs("a\nb", &[], &palette, &gpui::font("Menlo"), plain, None);
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0].len, 3);
    }

    #[test]
    fn layers_combine_where_they_overlap() {
        let palette = Theme::dark().syntax;
        let plain = gpui::hsla(0.0, 0.0, 1.0, 1.0);
        let search = HighlightSpan {
            range: 2..6,
            style: SpanStyle { background: Some(gpui::red()), bold: Some(true), ..Default::default() },
        };
        let layers = [vec![span(0..4, HighlightKind::Keyword)], vec![search]];
        let runs = editor_runs("abcdefgh", &layers, &palette, &gpui::font("Menlo"), plain, None);
        let shape: Vec<_> = runs
            .iter()
            .map(|run| {
                let bold = run.font.weight == gpui::FontWeight::BOLD;
                (run.len, run.color == palette.keyword, run.background_color.is_some(), bold)
            })
            .collect();
        assert_eq!(
            shape,
            [(2, true, false, false), (2, true, true, true), (2, false, true, true), (2, false, false, false)]
        );
    }

    #[test]
    fn ime_offsets_are_relative_to_replacement_text() {
        assert_eq!(utf16_offset_to_utf8("é🙂", 0), 0);
        assert_eq!(utf16_offset_to_utf8("é🙂", 1), "é".len());
        assert_eq!(utf16_offset_to_utf8("é🙂", 3), "é🙂".len());
    }

    #[test]
    fn single_line_newlines_become_one_space() {
        assert_eq!(single_line_text("a\r\nb\nc\rd"), "a b c d");
    }

    #[test]
    fn caret_blink_phase() {
        assert!(caret_visible(0));
        assert!(caret_visible(CARET_BLINK_MS - 1));
        assert!(!caret_visible(CARET_BLINK_MS));
        assert!(!caret_visible(2 * CARET_BLINK_MS - 1));
        assert!(caret_visible(2 * CARET_BLINK_MS));
    }

    #[test]
    fn caret_color_comes_from_the_input_theme() {
        let mut input = TextEditorElement::new(false);
        input.set_prop("theme", serde_json::json!({ "caret": "#22c55e" }));
        assert_eq!(input.theme.caret, gpui::rgba(0x22c55eff).into());
    }

    #[test]
    fn masked_offsets_count_graphemes() {
        let text = "aé👨‍👩‍👧 b";
        let starts: Vec<usize> = text.grapheme_indices(true).map(|(start, _)| start).collect();
        assert_eq!(starts.len(), 5);
        for (count, &start) in starts.iter().enumerate() {
            assert_eq!(masked_index(text, start), count * MASK.len());
            assert_eq!(unmasked_index(text, count * MASK.len()), start);
        }
        assert_eq!(masked_index(text, text.len()), 5 * MASK.len());
        assert_eq!(unmasked_index(text, 5 * MASK.len()), text.len());
    }

    #[gpui::test]
    fn a_masked_input_keeps_its_text_from_input_methods_and_the_clipboard(
        cx: &mut gpui::TestAppContext,
    ) {
        let window = cx.add_window(|_, cx| {
            let mut state = TextEditorState::new(1, "é🙂 x".into(), false, cx.focus_handle(), cx);
            state.masked = true;
            state
        });
        window
            .update(cx, |state, window, cx| {
                cx.write_to_clipboard(ClipboardItem::new_string("before".into()));
                state.select_all(&SelectAll, window, cx);
                state.copy(&Copy, window, cx);
                state.cut(&Cut, window, cx);
                let clipboard = cx.read_from_clipboard().and_then(|item| item.text());
                assert_eq!(clipboard.as_deref(), Some("before"));
                assert_eq!(state.content.to_string(), "é🙂 x");

                // One bullet per UTF-16 unit, so the caller's offsets hold.
                let mut actual = None;
                let text = state.text_for_range(1..5, &mut actual, window, cx);
                assert_eq!((text.as_deref(), actual), (Some("••••"), Some(1..5)));

                // A composition edits the real text and is underlined as bullets.
                state.replace_and_mark_text_in_range(None, "かな", Some(2..2), window, cx);
                assert_eq!(state.content.to_string(), "かな");
                assert_eq!(state.marked_range, Some(0.."かな".len()));
                state.replace_text_in_range(None, "仮名", window, cx);
                assert_eq!(state.content.to_string(), "仮名");

                state.paste(&Paste, window, cx);
                assert_eq!(state.content.to_string(), "仮名before");
            })
            .unwrap();
    }

    #[gpui::test]
    fn clicks_select_words_and_lines_and_drags_extend_them(cx: &mut gpui::TestAppContext) {
        let text = "one two three\nfour five\nsix";
        let window = cx.add_window(|_, cx| {
            TextEditorState::new(1, text.into(), true, cx.focus_handle(), cx)
        });
        window
            .update(cx, |state, _, cx| {
                let selected = |state: &TextEditorState| {
                    (&text[state.selected_range.clone()], state.selection_reversed)
                };
                state.press(5, 1, false, cx);
                assert_eq!(state.selected_range, 5..5);
                state.press(5, 2, false, cx);
                assert_eq!(selected(state), ("two", false));
                state.drag_to(9, cx);
                assert_eq!(selected(state), ("two three", false));
                state.drag_to(1, cx);
                assert_eq!(selected(state), ("one two", true));
                state.press(16, 3, false, cx);
                assert_eq!(selected(state), ("four five", false));
                state.drag_to(2, cx);
                assert_eq!(selected(state), ("one two three\nfour five", true));
                state.press(4, 1, false, cx);
                state.press(7, 1, true, cx);
                assert_eq!(selected(state), ("two", false));
                state.masked = true;
                state.press(5, 2, false, cx);
                assert_eq!(selected(state), (text, false));
            })
            .unwrap();
    }

    #[gpui::test]
    fn tab_indents_the_selected_lines_as_one_undo_step(cx: &mut gpui::TestAppContext) {
        let window = cx.add_window(|_, cx| {
            let mut state =
                TextEditorState::new(1, "a\n\nb\nc".into(), true, cx.focus_handle(), cx);
            state.indent = Some("  ".into());
            state
        });
        window
            .update(cx, |state, window, cx| {
                // Up to the start of "c", which therefore stays put.
                state.set_selection(Selection { anchor: 0, head: 5 });
                state.tab(true, cx);
                assert_eq!(state.content.to_string(), "  a\n\n  b\nc");
                assert_eq!(state.selection(), Selection { anchor: 0, head: 9 });
                state.tab(false, cx);
                assert_eq!(state.content.to_string(), "a\n\nb\nc");
                state.undo(&Undo, window, cx);
                assert_eq!(state.content.to_string(), "  a\n\n  b\nc");
                state.undo(&Undo, window, cx);
                assert_eq!(state.content.to_string(), "a\n\nb\nc");
                assert_eq!(state.selection(), Selection { anchor: 0, head: 5 });

                state.move_to(1, cx);
                state.tab(true, cx);
                assert_eq!(state.content.to_string(), "a  \n\nb\nc");
                state.read_only = true;
                state.tab(true, cx);
                assert_eq!(state.content.to_string(), "a  \n\nb\nc");
            })
            .unwrap();
        assert_eq!(indent_width("\tx", "  "), 1);
        assert_eq!(indent_width("   x", "  "), 2);
        assert_eq!(indent_width(" x", "\t"), 1);
        assert_eq!(indent_width("x", "  "), 0);
    }

    #[gpui::test]
    fn enter_adds_a_line_when_it_does_not_submit(cx: &mut gpui::TestAppContext) {
        let window =
            cx.add_window(|_, cx| TextEditorState::new(1, "a".into(), true, cx.focus_handle(), cx));
        window
            .update(cx, |state, window, cx| {
                state.submit(&Submit, window, cx);
                assert_eq!(state.content.to_string(), "a");
                state.submit_on_enter = false;
                state.submit(&Submit, window, cx);
                assert_eq!(state.content.to_string(), "a\n");
                state.read_only = true;
                state.submit(&Submit, window, cx);
                assert_eq!(state.content.to_string(), "a\n");
            })
            .unwrap();
    }

    #[gpui::test]
    fn page_keys_move_by_the_view_and_stop_at_the_ends(cx: &mut gpui::TestAppContext) {
        let text: String = (0..100).map(|line| format!("line {line}\n")).collect();
        let window = cx.add_window(|_, cx| {
            let mut state = TextEditorState::new(1, text, true, cx.focus_handle(), cx);
            (state.min_rows, state.max_rows) = (10, 10);
            state.selected_range = 0..0;
            state
        });
        cx.update_window(window.into(), |_, window, cx| window.draw(cx).clear(cx))
            .unwrap();
        window
            .update(cx, |state, window, cx| {
                let line = |state: &TextEditorState| state.content.line_of(state.cursor_offset());
                state.page_down(&PageDown, window, cx);
                assert_eq!(line(state), 9);
                state.select_page_down(&SelectPageDown, window, cx);
                assert_eq!((line(state), state.content.line_of(state.selected_range.start)), (18, 9));
                state.page_up(&PageUp, window, cx);
                assert_eq!(line(state), 9);
                for _ in 0..3 {
                    state.page_up(&PageUp, window, cx);
                }
                assert_eq!(state.selected_range, 0..0);
                for _ in 0..20 {
                    state.page_down(&PageDown, window, cx);
                }
                assert_eq!(state.cursor_offset(), state.content.len());
            })
            .unwrap();
    }

    fn draw(window: gpui::WindowHandle<TextEditorState>, cx: &mut gpui::TestAppContext) {
        cx.update_window(window.into(), |_, window, cx| window.draw(cx).clear(cx))
            .unwrap();
    }

    #[gpui::test]
    fn a_larger_highlight_makes_its_line_taller(cx: &mut gpui::TestAppContext) {
        let window = cx.add_window(|_, cx| {
            let text = "Title\nbody\nmore";
            let mut state = TextEditorState::new(1, text.into(), true, cx.focus_handle(), cx);
            (state.min_rows, state.max_rows) = (10, 10);
            state
        });
        draw(window, cx);
        window
            .update(cx, |state, _, cx| {
                let size = f32::from(state.shape.clone().unwrap().font_size);
                let set = |state: &mut TextEditorState, args, cx: &mut Context<_>| {
                    state.call("setHighlights", args, cx)
                };
                let title = serde_json::json!({
                    "revision": 0,
                    "highlights": [{ "start": 0, "end": 5, "bold": true, "fontSize": size * 2.0 }],
                });
                set(state, title, cx).unwrap();
                let found = serde_json::json!({
                    "revision": 0,
                    "highlights": [{ "start": 1, "end": 3, "background": "#ffff00" }],
                    "layer": "search",
                });
                set(state, found, cx).unwrap();
                for bad in [
                    serde_json::json!({ "start": 0, "end": 1 }),
                    serde_json::json!({ "start": 0, "end": 1, "color": "nope" }),
                    serde_json::json!({ "start": 0, "end": 1, "fontSize": 0 }),
                ] {
                    let args = serde_json::json!({ "revision": 0, "highlights": [bad] });
                    assert!(set(state, args, cx).is_err());
                }
            })
            .unwrap();
        draw(window, cx);
        window
            .update(cx, |state, window, cx| {
                let line = state.line_height;
                assert_eq!(state.caret_at(2, window).unwrap().1, line * 2.0);
                let body = state.caret_at(7, window).unwrap();
                assert_eq!((body.0.y, body.1), (line * 2.0, line));
                assert_eq!(state.content_height(), f32::from(line) * 4.0);
                for offset in [0, 3, 5, 6, 8, 12, 15] {
                    let point = state.point_for_index(offset, window).unwrap();
                    let back = state.index_for_point(point + gpui::point(px(0.5), px(1.0)), window);
                    assert_eq!(back, offset);
                }
                state.move_to(8, cx);
                state.up(&Up, window, cx);
                assert!(state.cursor_offset() < 5, "at {}", state.cursor_offset());
                state.down(&Down, window, cx);
                assert_eq!(state.content.line_of(state.cursor_offset()), 1);
                // Clearing the matches leaves the title as it was.
                let clear = serde_json::json!({ "revision": 0, "highlights": [], "layer": "search" });
                state.call("setHighlights", clear, cx).unwrap();
                assert_eq!(state.caret_at(2, window).unwrap().1, line * 2.0);
            })
            .unwrap();
    }

    #[gpui::test]
    fn a_position_set_before_the_first_paint_is_applied(cx: &mut gpui::TestAppContext) {
        let scroll = Rc::new(EditorScroll::default());
        scroll.target.set(Some(900.0));
        let shared = scroll.clone();
        let window = cx.add_window(|_, cx| {
            // The long lines above wrap, so their estimates are too low.
            let text = format!("{}\n", "wrap ".repeat(200)).repeat(50);
            let mut state = TextEditorState::new(1, text, true, cx.focus_handle(), cx);
            (state.min_rows, state.max_rows) = (10, 10);
            state.scroll = shared;
            state
        });
        draw(window, cx);
        assert_eq!(scroll.top.get(), 900.0);
        scroll.target.set(Some(1.0e9));
        draw(window, cx);
        window
            .update(cx, |state, _, _| {
                let height = f32::from(state.last_bounds.unwrap().size.height);
                assert_eq!(state.scroll_top, state.content_height() - height);
            })
            .unwrap();
    }

    #[gpui::test]
    fn the_scrollbar_drags_without_selecting(cx: &mut gpui::TestAppContext) {
        let window = cx.add_window(|_, cx| {
            let text = "line\n".repeat(100);
            let mut state = TextEditorState::new(1, text, true, cx.focus_handle(), cx);
            (state.min_rows, state.max_rows) = (10, 10);
            state.selected_range = 0..0;
            state
        });
        draw(window, cx);
        window
            .update(cx, |state, _, _| {
                let bounds = state.last_bounds.unwrap();
                let at = |y: f32| point(bounds.right() - px(4.0), bounds.top() + px(y));
                assert!(!state.press_scrollbar(point(bounds.left() + px(4.0), bounds.top())));
                assert!(state.press_scrollbar(at(5.0)));
                assert_eq!(state.scroll_top, 0.0);
                state.drag_scrollbar(at(10_000.0));
                let max = state.content_height() - f32::from(bounds.size.height);
                assert!((state.scroll_top - max).abs() < 0.01);
                assert_eq!(state.selected_range, 0..0);
                state.rows = Counts::new(vec![ROW_UNITS]);
                assert!(state.scroll_thumb().is_none());
            })
            .unwrap();
    }

    #[cfg(target_os = "macos")]
    #[gpui::test]
    fn misspelled_words_are_marked_once_the_caret_leaves_them(cx: &mut gpui::TestAppContext) {
        let window = cx.add_window(|_, cx| {
            let mut state = TextEditorState::new(1, "a ".into(), true, cx.focus_handle(), cx);
            state.spell_check = true;
            state
        });
        let settle = |cx: &mut gpui::TestAppContext| {
            draw(window, cx);
            cx.executor().advance_clock(SPELLING_PAUSE * 2);
            cx.run_until_parked();
        };
        let marked = |cx: &mut gpui::TestAppContext| {
            window
                .update(cx, |state, _, _| {
                    let all = 0..state.content.len();
                    state.misspelled.overlapping(all).map(|span| span.range).collect::<Vec<_>>()
                })
                .unwrap()
        };
        window
            .update(cx, |state, _, cx| state.edit_range(2..2, "recieve", EditKind::Insert, cx))
            .unwrap();
        settle(cx);
        assert!(marked(cx).is_empty());
        window
            .update(cx, |state, _, cx| state.edit_range(9..9, " ", EditKind::Insert, cx))
            .unwrap();
        settle(cx);
        assert_eq!(marked(cx), [2..9]);
        window
            .update(cx, |state, _, cx| {
                let found = state.call("getSpelling", serde_json::json!({ "offset": 4 }), cx).unwrap();
                assert_eq!((&found["start"], &found["end"]), (&2.into(), &9.into()));
                assert!(found["suggestions"].as_array().unwrap().contains(&"receive".into()));
                let none = state.call("getSpelling", serde_json::json!({ "offset": 0 }), cx).unwrap();
                assert!(none.is_null());
            })
            .unwrap();
    }

    #[gpui::test]
    fn boundaries_match_a_search_of_the_whole_text(cx: &mut gpui::TestAppContext) {
        // Long lines with and without spaces, flags, CRLF and blank lines.
        let text = format!(
            "{}\r\n\n🇹🇷🇩🇪 can't stop\n{}\n  \n{}",
            "{\"id\":12345,\"name\":\"clické\"},".repeat(400),
            "word ".repeat(2_000),
            "🇹🇷".repeat(300),
        );
        let window = cx.add_window(|_, cx| {
            TextEditorState::new(1, text.clone(), true, cx.focus_handle(), cx)
        });
        let graphemes: Vec<usize> = text.grapheme_indices(true).map(|(index, _)| index).collect();
        let words: Vec<(usize, usize)> = text
            .split_word_bound_indices()
            .filter(|(_, word)| !word.trim().is_empty())
            .map(|(index, word)| (index, index + word.len()))
            .collect();
        window
            .update(cx, |state, _, _| {
                for offset in (0..=text.len()).filter(|&offset| text.is_char_boundary(offset)) {
                    let before = graphemes.partition_point(|&at| at < offset);
                    let previous = before.checked_sub(1).map(|index| graphemes[index]);
                    assert_eq!(state.previous_boundary(offset), previous.unwrap_or(0), "at {offset}");
                    let after = graphemes.partition_point(|&at| at <= offset);
                    let next = graphemes.get(after).copied();
                    assert_eq!(state.next_boundary(offset), next.unwrap_or(text.len()), "at {offset}");
                    let before = words.partition_point(|word| word.0 < offset);
                    let previous = before.checked_sub(1).map(|index| words[index]);
                    assert_eq!(
                        state.previous_word_boundary(offset),
                        previous.map_or(0, |word| word.0),
                        "at {offset}"
                    );
                    let next = words.get(words.partition_point(|word| word.1 <= offset));
                    assert_eq!(
                        state.next_word_boundary(offset),
                        next.map_or(text.len(), |word| word.1),
                        "at {offset}"
                    );
                }
            })
            .unwrap();
    }

    #[gpui::test]
    fn a_long_line_is_laid_out_in_segments(cx: &mut gpui::TestAppContext) {
        const ROWS: usize = 30;
        // A 2 MB minified line, and a short line after it.
        let line = "{\"id\":12345,\"name\":\"click\"},".repeat(2_000_000 / 28);
        let text = format!("{line}\nshort");
        let window = cx.add_window(|_, cx| {
            let mut state = TextEditorState::new(1, text.clone(), true, cx.focus_handle(), cx);
            state.min_rows = ROWS;
            state.max_rows = ROWS;
            state
        });
        let draw = |cx: &mut gpui::TestAppContext| {
            cx.update_window(window.into(), |_, window, cx| window.draw(cx).clear(cx))
                .unwrap();
        };
        draw(cx);

        let middle = line.len() / 2;
        window
            .update(cx, |state, _, _| {
                // The segments cover the line exactly, then the short line.
                let segments = state.segments.get(0);
                assert!(segments > 100, "{segments} segments");
                let joined: String =
                    (0..segments).map(|segment| state.segment_text(segment).1).collect();
                assert!(joined == line);
                assert_eq!(state.segment_text(segments), (line.len() + 1, "short"));
                assert_eq!(state.rows.len(), segments + 1);

                state.selected_range = middle..middle;
                state.follow_cursor = true;
                state.shaped = 0;
            })
            .unwrap();
        draw(cx);

        window
            .update(cx, |state, window, cx| {
                // A frame with the caret mid-line shapes a few segments.
                assert!(state.shaped < 50, "shaped {} segments", state.shaped);

                // Offsets around the caret, across segment ends, map to the
                // points drawn for them and back.
                let segment = state.segment_of(middle);
                let (start, text) = state.segment_text(segment);
                let end_of_segment = start + text.len();
                for offset in (start.saturating_sub(40)..end_of_segment + 40).step_by(7) {
                    let point = state.point_for_index(offset, window).unwrap();
                    let back = state.index_for_point(point + gpui::point(px(0.5), px(1.0)), window);
                    assert_eq!(back, offset, "offset {offset} drawn at {point:?}");
                }

                // Right moves one character; End goes to the end of the
                // caret's row, which the row below starts after.
                state.right(&Right, window, cx);
                assert_eq!(state.cursor_offset(), middle + 1);
                state.end(&End, window, cx);
                let end = state.cursor_offset();
                assert!(end > middle + 1 && end <= end_of_segment);
                let caret = state.point_for_index(middle + 1, window).unwrap();
                let below = state.index_for_point(
                    gpui::point(px(0.0), caret.y + state.line_height + px(1.0)),
                    window,
                );
                assert_eq!(below, end);
            })
            .unwrap();
    }

    #[gpui::test]
    fn a_long_textarea_shapes_only_the_lines_in_view(cx: &mut gpui::TestAppContext) {
        const LINES: usize = 50_000;
        const ROWS: usize = 30;
        let middle = LINES / 2;
        // The line below the middle wraps, so its rows differ from the estimate.
        let text: String = (0..LINES)
            .map(|i| match i == middle + 1 {
                true => format!("{}\n", "wrap ".repeat(400)),
                false => format!("line {i}\n"),
            })
            .collect();
        let window = cx.add_window(|_, cx| {
            let mut state = TextEditorState::new(1, text, true, cx.focus_handle(), cx);
            state.min_rows = ROWS;
            state.max_rows = ROWS;
            state
        });
        let draw = |cx: &mut gpui::TestAppContext| {
            cx.update_window(window.into(), |_, window, cx| window.draw(cx).clear(cx))
                .unwrap();
        };
        draw(cx);

        // Scroll to the middle with the caret there, and count what one frame shapes.
        window
            .update(cx, |state, _, _| {
                let caret = state.content.line_start(middle) + "line ".len();
                state.selected_range = caret..caret;
                state.follow_cursor = false;
                state.scroll_top = middle as f32 * f32::from(state.line_height);
                state.shaped = 0;
            })
            .unwrap();
        draw(cx);

        window
            .update(cx, |state, window, _| {
                // request_layout shapes the first `max_rows` rows; prepaint the
                // view and one more on each side.
                assert!(
                    state.shaped <= ROWS + 1 + 3 * (ROWS + 2),
                    "shaped {} lines of {LINES}",
                    state.shaped
                );
                let first = state.content.line_of(state.visible[0].start);
                let last = state.content.line_of(state.visible.last().unwrap().start);
                assert!(first < middle && middle + ROWS <= last, "visible lines {first}..={last}");

                // The caret matches the line shaped on its own, placed below
                // every line above it (one row each: no line wraps).
                let line_height = state.line_height;
                let style = state.shape.clone().unwrap();
                let text = format!("line {middle}");
                let run = TextRun {
                    len: text.len(),
                    font: style.font.clone(),
                    color: style.color,
                    background_color: None,
                    underline: None,
                    strikethrough: None,
                };
                let reference = window
                    .text_system()
                    .shape_text(text.into(), style.font_size, &[run], style.wrap_width, None)
                    .unwrap()
                    .into_iter()
                    .next()
                    .unwrap()
                    .position_for_index("line ".len(), line_height)
                    .unwrap();
                let caret = state.point_for_index(state.cursor_offset(), window).unwrap();
                assert_eq!(caret.x, reference.x);
                assert_eq!(caret.y, reference.y + line_height * middle as f32);

                // Taffy measuring at another width keeps the rows measured
                // at the drawn width.
                let wrapped = state.rows.get(middle + 1);
                assert!(wrapped > ROW_UNITS);
                let text_style = window.text_style();
                state.layout_text(px(120.0), &text_style, ROWS, window);
                assert!(state.shape == Some(style));
                assert_eq!(state.rows.get(middle + 1), wrapped);
            })
            .unwrap();
    }
}

/// Decide whether a wheel event belongs to this input and compute its new
/// scroll top. Returns None when the event must NOT be consumed: it targets
/// something else (position outside bounds) or there is nothing to scroll.
///
/// A free function so the guard has a direct unit test — this is exactly the
/// logic that previously swallowed wheel events app-wide on Linux.
fn input_wheel_target(
    bounds: gpui::Bounds<Pixels>,
    content_height: f32,
    line_height_px: f32,
    scroll_top: f32,
    position: gpui::Point<Pixels>,
    delta_y_pixels: f32,
) -> Option<f32> {
    if !bounds.contains(&position) {
        return None;
    }
    let viewport_height = f32::from(bounds.size.height);
    let max_scroll = (content_height - viewport_height).max(0.0);
    if max_scroll == 0.0 {
        return None;
    }
    Some((scroll_top - delta_y_pixels).clamp(0.0, max_scroll))
}

#[cfg(test)]
mod wheel_guard_tests {
    use super::input_wheel_target;
    use gpui::{point, px, Bounds, Pixels, Point};

    fn bounds(w: f32, h: f32) -> Bounds<Pixels> {
        Bounds {
            origin: point(px(100.0), px(100.0)),
            size: gpui::Size { width: px(w), height: px(h) },
        }
    }

    #[test]
    fn ignores_events_outside_the_input() {
        let b = bounds(200.0, 32.0);
        let far: Point<Pixels> = point(px(10.0), px(10.0));
        assert_eq!(
            input_wheel_target(b, 64.0, 20.0, 0.0, far, -60.0),
            None,
            "wheel over other elements must not be consumed"
        );
    }

    #[test]
    fn consumes_events_inside_a_scrollable_input() {
        let b = bounds(200.0, 32.0);
        let inside: Point<Pixels> = point(px(150.0), px(110.0));
        assert_eq!(input_wheel_target(b, 92.0, 20.0, 0.0, inside, -60.0), Some(60.0));
    }

    #[test]
    fn ignores_events_when_there_is_nothing_to_scroll() {
        let b = bounds(200.0, 32.0);
        let inside: Point<Pixels> = point(px(150.0), px(110.0));
        assert_eq!(
            input_wheel_target(b, 32.0, 20.0, 0.0, inside, -60.0),
            None,
            "single-line input has no scrollable overflow"
        );
    }

    #[test]
    fn clamps_to_scroll_range() {
        let b = bounds(200.0, 32.0);
        let inside: Point<Pixels> = point(px(150.0), px(110.0));
        // content 92, viewport 32 -> max scroll 60.
        assert_eq!(input_wheel_target(b, 92.0, 20.0, 50.0, inside, -600.0), Some(60.0));
        assert_eq!(input_wheel_target(b, 92.0, 20.0, 0.0, inside, 600.0), Some(0.0));
    }
}

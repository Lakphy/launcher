use std::ops::Range;
use std::rc::Rc;
use std::time::{Duration, Instant};

use crate::md::highlight::{self, Lang, TokenClass};
use crate::persistence::{ComposerDraft, ComposerDraftAttachment};
use crate::platform::{SelectionGranularity, key_binding, paragraph_range_at, word_range_at};
use crate::ui::menu::{ContextMenuHandle, MenuItem, context_menu};
use crate::ui::scrollbar::{self, ScrollbarState};
use gpui::{
    App, BorderStyle, Bounds, ClipboardEntry, ClipboardItem, Context, CursorStyle, DispatchPhase,
    Element, ElementId, ElementInputHandler, Entity, EntityInputHandler, EventEmitter, FocusHandle,
    Focusable, Font, GlobalElementId, Hsla, InspectorElementId, IntoElement, LayoutId, MouseButton,
    MouseDownEvent, MouseExitEvent, MouseMoveEvent, MouseUpEvent, PaintQuad, Pixels, Point,
    ScrollHandle, SharedString, StyledText, Subscription, Task, TextLayout, TextRun,
    TransformationMatrix, UTF16Selection, UnderlineStyle, Window, WrappedLine, actions, div, fill,
    point, prelude::*, px, quad, size,
};
use unicode_segmentation::UnicodeSegmentation;

pub use path_tags::{HoveredPathTag, HoveredTagPayload, SemanticTag, SemanticTagInfo};

use crate::theme::{Theme, sp};

actions!(
    composer,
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
        LineStart,
        LineEnd,
        ParagraphStart,
        ParagraphEnd,
        ParagraphBackward,
        ParagraphForward,
        PageUp,
        PageDown,
        MoveToPreviousWord,
        MoveToNextWord,
        SelectToStart,
        SelectToEnd,
        SelectToLineStart,
        SelectToLineEnd,
        SelectToParagraphStart,
        SelectToParagraphEnd,
        SelectParagraphBackward,
        SelectParagraphForward,
        SelectToPreviousWord,
        SelectToNextWord,
        DeleteToLineStart,
        DeleteToLineEnd,
        DeleteToParagraphStart,
        DeleteToParagraphEnd,
        DeleteToPreviousWord,
        DeleteToNextWord,
        Paste,
        Cut,
        Copy,
        Undo,
        Redo,
        Enter,
        Newline,
        SubmitSteer,
        Clear,
    ]
);

const CURSOR_BLINK_INTERVAL: Duration = Duration::from_millis(500);
const CURSOR_BLINK_PAUSE: Duration = Duration::from_millis(300);

/// The full table, with the AppKit selector each chord answers to, is in
/// `docs/text-field-keys.md`.
pub fn init(cx: &mut App) {
    cx.bind_keys([
        key_binding("backspace", Backspace, Some("TextInput"), cx),
        key_binding("delete", Delete, Some("TextInput"), cx),
        // Bindings match modifiers exactly, so an unbound shift chord would
        // swallow the keystroke; native fields treat it as a plain delete.
        key_binding("shift-backspace", Backspace, Some("TextInput"), cx),
        key_binding("shift-delete", Delete, Some("TextInput"), cx),
        key_binding("alt-backspace", DeleteToPreviousWord, Some("TextInput"), cx),
        key_binding("alt-delete", DeleteToNextWord, Some("TextInput"), cx),
        key_binding("left", Left, Some("TextInput"), cx),
        key_binding("right", Right, Some("TextInput"), cx),
        key_binding("up", Up, Some("TextInput"), cx),
        key_binding("down", Down, Some("TextInput"), cx),
        key_binding("shift-left", SelectLeft, Some("TextInput"), cx),
        key_binding("shift-right", SelectRight, Some("TextInput"), cx),
        // Home and End are platform-split below: macOS points them at the
        // document, Windows and the Linux desktops at the line.
        //
        // Shift extends by one rendered row, and past the first or last row it
        // reaches the field's own start or end the way a native field does.
        key_binding("shift-up", SelectUp, Some("TextInput"), cx),
        key_binding("shift-down", SelectDown, Some("TextInput"), cx),
        key_binding("alt-left", MoveToPreviousWord, Some("TextInput"), cx),
        key_binding("alt-right", MoveToNextWord, Some("TextInput"), cx),
        key_binding(
            "alt-shift-left",
            SelectToPreviousWord,
            Some("TextInput"),
            cx,
        ),
        key_binding("alt-shift-right", SelectToNextWord, Some("TextInput"), cx),
        key_binding("secondary-a", SelectAll, Some("TextInput"), cx),
        key_binding("secondary-v", Paste, Some("TextInput"), cx),
        key_binding("secondary-c", Copy, Some("TextInput"), cx),
        key_binding("secondary-x", Cut, Some("TextInput"), cx),
        key_binding("secondary-z", Undo, Some("TextInput"), cx),
        key_binding("secondary-shift-z", Redo, Some("TextInput"), cx),
        key_binding("enter", Enter, Some("TextInput"), cx),
        key_binding("shift-enter", Newline, Some("TextInput"), cx),
        // Native field editors take ctrl-enter and alt-enter as a literal line
        // break where Enter itself would submit.
        key_binding("ctrl-enter", Newline, Some("TextInput"), cx),
        key_binding("alt-enter", Newline, Some("TextInput"), cx),
        // While a turn is running, Enter queues a follow-up; the platform's
        // primary modifier + Enter injects it when the provider supports it.
        key_binding("secondary-enter", SubmitSteer, Some("TextInput"), cx),
        // Two-stage escape for fields that opt in via `clear_on_escape`:
        // the handler propagates when the field is empty (or not opted in),
        // and the keystroke falls through to the surface's own escape —
        // dismiss a popover, close the palette, cancel the turn.
        key_binding("escape", Clear, Some("TextInput"), cx),
        // Native text views scroll on these. A field that cannot move gives
        // the key back, which is what lets the transcript page.
        key_binding("pageup", PageUp, Some("TextInput"), cx),
        key_binding("pagedown", PageDown, Some("TextInput"), cx),
    ]);

    #[cfg(target_os = "macos")]
    cx.bind_keys([
        // Home and End reach the document ends on macOS; the line ends live on
        // the cmd and emacs chords below.
        key_binding("home", Home, Some("TextInput"), cx),
        key_binding("end", End, Some("TextInput"), cx),
        key_binding("shift-home", SelectToStart, Some("TextInput"), cx),
        key_binding("shift-end", SelectToEnd, Some("TextInput"), cx),
        // cmd-backspace clears the line, not the whole field: a stray chord in
        // a long draft should cost one line, not the draft.
        key_binding("cmd-backspace", DeleteToLineStart, Some("TextInput"), cx),
        key_binding("cmd-delete", DeleteToLineEnd, Some("TextInput"), cx),
        key_binding("ctrl-h", Backspace, Some("TextInput"), cx),
        key_binding("ctrl-d", Delete, Some("TextInput"), cx),
        // Native macOS maps ctrl-backspace to a (decomposing) backspace and
        // ctrl-forward-delete to a plain forward delete; with shift held as
        // well the chord still deletes.
        key_binding("ctrl-backspace", Backspace, Some("TextInput"), cx),
        key_binding("ctrl-delete", Delete, Some("TextInput"), cx),
        key_binding("ctrl-shift-backspace", Backspace, Some("TextInput"), cx),
        key_binding("ctrl-shift-delete", Delete, Some("TextInput"), cx),
        // The emacs kills work on the logical line — `deleteToEndOfParagraph:`
        // in AppKit, the whole input line in readline — so a soft wrap does
        // not stop them; only cmd-backspace/cmd-delete are row-scoped.
        key_binding("ctrl-u", DeleteToParagraphStart, Some("TextInput"), cx),
        key_binding("ctrl-k", DeleteToParagraphEnd, Some("TextInput"), cx),
        // Emacs word motion and the ctrl-alt spelling of the word backspace.
        key_binding(
            "ctrl-alt-backspace",
            DeleteToPreviousWord,
            Some("TextInput"),
            cx,
        ),
        key_binding("ctrl-alt-b", MoveToPreviousWord, Some("TextInput"), cx),
        key_binding("ctrl-alt-f", MoveToNextWord, Some("TextInput"), cx),
        key_binding(
            "ctrl-alt-shift-b",
            SelectToPreviousWord,
            Some("TextInput"),
            cx,
        ),
        key_binding("ctrl-alt-shift-f", SelectToNextWord, Some("TextInput"), cx),
        key_binding("ctrl-b", Left, Some("TextInput"), cx),
        key_binding("ctrl-f", Right, Some("TextInput"), cx),
        // The vertical half of the emacs motion set, bound system-wide on
        // macOS and previously the only part of it missing here.
        key_binding("ctrl-p", Up, Some("TextInput"), cx),
        key_binding("ctrl-n", Down, Some("TextInput"), cx),
        key_binding("cmd-left", LineStart, Some("TextInput"), cx),
        key_binding("cmd-right", LineEnd, Some("TextInput"), cx),
        // `moveToLeftEndOfLine:` / `moveToRightEndOfLine:`. The shift chords
        // below already select to those ends; the plain chords were unbound.
        key_binding("ctrl-left", LineStart, Some("TextInput"), cx),
        key_binding("ctrl-right", LineEnd, Some("TextInput"), cx),
        key_binding("cmd-up", Home, Some("TextInput"), cx),
        key_binding("cmd-down", End, Some("TextInput"), cx),
        // Like the kills, ctrl-a/ctrl-e are paragraph motion in AppKit
        // (`moveToBeginningOfParagraph:`, which stays put at a start); the row
        // ends belong to cmd-left/right. alt-up/alt-down are the stepping
        // pair (`moveParagraphBackward:`) that keeps going from a start.
        key_binding("ctrl-a", ParagraphStart, Some("TextInput"), cx),
        key_binding("ctrl-e", ParagraphEnd, Some("TextInput"), cx),
        key_binding("alt-up", ParagraphBackward, Some("TextInput"), cx),
        key_binding("alt-down", ParagraphForward, Some("TextInput"), cx),
        key_binding("shift-cmd-left", SelectToLineStart, Some("TextInput"), cx),
        key_binding("shift-cmd-right", SelectToLineEnd, Some("TextInput"), cx),
        key_binding("cmd-shift-up", SelectToStart, Some("TextInput"), cx),
        key_binding("cmd-shift-down", SelectToEnd, Some("TextInput"), cx),
        key_binding(
            "ctrl-shift-a",
            SelectToParagraphStart,
            Some("TextInput"),
            cx,
        ),
        key_binding("ctrl-shift-e", SelectToParagraphEnd, Some("TextInput"), cx),
        key_binding("ctrl-shift-b", SelectLeft, Some("TextInput"), cx),
        key_binding("ctrl-shift-f", SelectRight, Some("TextInput"), cx),
        key_binding("ctrl-shift-p", SelectUp, Some("TextInput"), cx),
        key_binding("ctrl-shift-n", SelectDown, Some("TextInput"), cx),
        key_binding(
            "alt-shift-up",
            SelectParagraphBackward,
            Some("TextInput"),
            cx,
        ),
        key_binding(
            "alt-shift-down",
            SelectParagraphForward,
            Some("TextInput"),
            cx,
        ),
        // AppKit's ctrl-shift-left/right select to the row ends
        // (`moveToLeftEndOfLineAndModifySelection:`); word-wise selection on
        // ctrl-shift is the Windows and Linux convention, bound below.
        key_binding("ctrl-shift-left", SelectToLineStart, Some("TextInput"), cx),
        key_binding("ctrl-shift-right", SelectToLineEnd, Some("TextInput"), cx),
    ]);

    // The chords Windows and the Linux desktops share: word motion on ctrl,
    // the line ends on Home/End, and the document ends one modifier up.
    #[cfg(not(target_os = "macos"))]
    cx.bind_keys([
        key_binding("home", LineStart, Some("TextInput"), cx),
        key_binding("end", LineEnd, Some("TextInput"), cx),
        key_binding("shift-home", SelectToLineStart, Some("TextInput"), cx),
        key_binding("shift-end", SelectToLineEnd, Some("TextInput"), cx),
        key_binding("ctrl-home", Home, Some("TextInput"), cx),
        key_binding("ctrl-end", End, Some("TextInput"), cx),
        key_binding("ctrl-shift-home", SelectToStart, Some("TextInput"), cx),
        key_binding("ctrl-shift-end", SelectToEnd, Some("TextInput"), cx),
        key_binding(
            "ctrl-backspace",
            DeleteToPreviousWord,
            Some("TextInput"),
            cx,
        ),
        key_binding("ctrl-delete", DeleteToNextWord, Some("TextInput"), cx),
        key_binding("ctrl-left", MoveToPreviousWord, Some("TextInput"), cx),
        key_binding("ctrl-right", MoveToNextWord, Some("TextInput"), cx),
        key_binding(
            "ctrl-shift-left",
            SelectToPreviousWord,
            Some("TextInput"),
            cx,
        ),
        key_binding("ctrl-shift-right", SelectToNextWord, Some("TextInput"), cx),
        // The redo chord those platforms carry alongside ctrl-shift-z.
        key_binding("ctrl-y", Redo, Some("TextInput"), cx),
    ]);
}

struct BlinkCursor {
    visible: bool,
    paused: bool,
    epoch: usize,
    _task: Task<()>,
}

impl BlinkCursor {
    fn new() -> Self {
        Self {
            visible: false,
            paused: false,
            epoch: 0,
            _task: Task::ready(()),
        }
    }

    fn start(&mut self, cx: &mut Context<Self>) {
        self.blink(self.epoch, cx);
    }

    fn stop(&mut self, cx: &mut Context<Self>) {
        self.epoch = 0;
        cx.notify();
    }

    fn visible(&self) -> bool {
        self.paused || self.visible
    }

    fn pause(&mut self, cx: &mut Context<Self>) {
        self.paused = true;
        self.visible = true;
        cx.notify();

        let epoch = self.next_epoch();
        self._task = cx.spawn(async move |this, cx| {
            cx.background_executor().timer(CURSOR_BLINK_PAUSE).await;
            if let Some(this) = this.upgrade() {
                this.update(cx, |this, cx| {
                    this.paused = false;
                    this.blink(epoch, cx);
                });
            }
        });
    }

    fn next_epoch(&mut self) -> usize {
        self.epoch += 1;
        self.epoch
    }

    fn blink(&mut self, epoch: usize, cx: &mut Context<Self>) {
        if self.paused || epoch != self.epoch {
            self.visible = true;
            return;
        }

        self.visible = !self.visible;
        cx.notify();

        let epoch = self.next_epoch();
        self._task = cx.spawn(async move |this, cx| {
            cx.background_executor().timer(CURSOR_BLINK_INTERVAL).await;
            if let Some(this) = this.upgrade() {
                this.update(cx, |this, cx| this.blink(epoch, cx));
            }
        });
    }
}

/// How long after the previous edit a new one may still coalesce into the
/// same undo step — Zed's transaction group interval.
const UNDO_GROUP_INTERVAL: Duration = Duration::from_millis(300);

/// Undo steps kept before the oldest fall off. Steps are whole coalesced
/// gestures, so this is far more editing than anyone steps back through.
const UNDO_HISTORY_CAP: usize = 1000;

/// One undo step: the text at `start` was `old` and is now `new`. Undoing
/// splices `old` back over `new`; redoing reverses that. A step grows in
/// place while a run of typing or deleting coalesces into it, so the stack
/// stays proportional to gestures, not keystrokes.
struct EditRecord {
    paths: Option<path_tags::Spans>,
    start: usize,
    old: String,
    new: String,
    /// Selection to restore when the step is undone.
    selection_before: Range<usize>,
    selection_reversed_before: bool,
    /// When the newest coalesced edit landed, bounding the group interval.
    edited_at: Instant,
    /// A sealed step never coalesces with later edits. Set at gesture
    /// boundaries: cut, paste, a completion insert, a finished composition.
    sealed: bool,
    /// An IME composition still underway, amended in place as the marked
    /// text changes so the whole entry undoes as one step.
    composing: bool,
}

#[derive(Default)]
struct EditHistory {
    undo: Vec<EditRecord>,
    redo: Vec<EditRecord>,
}

impl EditHistory {
    /// Record a splice of `new_text` over `range`, called with the content
    /// the splice has not yet been applied to. Coalesces with the newest
    /// step where the pair reads as one gesture: an insertion continuing at
    /// the end of an insertion, or a deletion extending a deletion run in
    /// either direction.
    fn record(
        &mut self,
        content: &str,
        range: &Range<usize>,
        new_text: &str,
        selection: Range<usize>,
        selection_reversed: bool,
        now: Instant,
    ) {
        // A whole-content replace (Replace All) arrives as one huge splice;
        // trimming the shared affixes stores only the span that changed.
        let (start, old, new) = trimmed_splice(content, range, new_text);
        if old.is_empty() && new.is_empty() {
            return;
        }
        self.redo.clear();
        if let Some(last) = self.undo.last_mut()
            && !last.sealed
            && !last.composing
            && now.duration_since(last.edited_at) < UNDO_GROUP_INTERVAL
        {
            // Typing run: this insertion continues where the last edit's text
            // ended, which also lets typing extend a replaced selection.
            if old.is_empty() && !last.new.is_empty() && start == last.start + last.new.len() {
                last.new.push_str(&new);
                last.edited_at = now;
                return;
            }
            if new.is_empty() && last.new.is_empty() && !last.old.is_empty() {
                // Backspace run: this deletion ends where the last one started.
                if start + old.len() == last.start {
                    last.start = start;
                    last.old.insert_str(0, &old);
                    last.edited_at = now;
                    return;
                }
                // Forward-delete run: this deletion starts where the last did.
                if start == last.start {
                    last.old.push_str(&old);
                    last.edited_at = now;
                    return;
                }
            }
        }
        self.push(EditRecord {
            paths: None,
            start,
            old,
            new,
            selection_before: selection,
            selection_reversed_before: selection_reversed,
            edited_at: now,
            sealed: false,
            composing: false,
        });
    }

    /// Record an IME splice. The whole composition — every marked-text
    /// revision and the final commit — stays one step, amended in place.
    fn record_composition(
        &mut self,
        content: &str,
        range: &Range<usize>,
        new_text: &str,
        selection: Range<usize>,
        selection_reversed: bool,
        now: Instant,
    ) {
        self.redo.clear();
        if let Some(last) = self.undo.last_mut()
            && last.composing
        {
            let span = last.start..last.start + last.new.len();
            if range.start >= span.start && range.end <= span.end {
                last.new
                    .replace_range(range.start - last.start..range.end - last.start, new_text);
                last.edited_at = now;
                return;
            }
            // A splice outside the open composition should not happen; close
            // the step rather than corrupt it.
            last.composing = false;
            last.sealed = true;
        }
        self.push(EditRecord {
            paths: None,
            start: range.start,
            old: content[range.clone()].to_owned(),
            new: new_text.to_owned(),
            selection_before: selection,
            selection_reversed_before: selection_reversed,
            edited_at: now,
            sealed: false,
            composing: true,
        });
    }

    /// Close the open composition step, if any. A canceled composition that
    /// nets no change records nothing.
    fn finalize_composition(&mut self) {
        if let Some(last) = self.undo.last_mut()
            && last.composing
        {
            last.composing = false;
            last.sealed = true;
            if last.old == last.new {
                self.undo.pop();
            }
        }
    }

    /// Stop later edits from coalescing into the newest step — a gesture
    /// boundary such as cut, paste, or a completion insert.
    fn seal(&mut self) {
        if let Some(last) = self.undo.last_mut() {
            last.sealed = true;
        }
    }

    fn push(&mut self, record: EditRecord) {
        self.undo.push(record);
        if self.undo.len() > UNDO_HISTORY_CAP {
            let excess = self.undo.len() - UNDO_HISTORY_CAP;
            self.undo.drain(..excess);
        }
    }

    /// Apply the newest undo step to `content`, returning the restored
    /// content and the selection to show. The step must still verifiably
    /// describe `content`; on any mismatch the history is corrupt and is
    /// dropped whole rather than applied wrong.
    fn undo(&mut self, content: &str) -> Option<(String, Range<usize>, bool)> {
        let record = self.undo.pop()?;
        let span = record.start..record.start + record.new.len();
        if content.get(span.clone()) != Some(record.new.as_str()) {
            self.undo.clear();
            self.redo.clear();
            return None;
        }
        let restored = [&content[..span.start], &record.old, &content[span.end..]].concat();
        let selection = record.selection_before.start.min(restored.len())
            ..record.selection_before.end.min(restored.len());
        let selection_reversed = record.selection_reversed_before;
        self.redo.push(record);
        Some((restored, selection, selection_reversed))
    }

    /// Reapply the newest undone step, with the caret after the re-applied
    /// text — where the original edit left it.
    fn redo(&mut self, content: &str) -> Option<(String, Range<usize>, bool)> {
        let record = self.redo.pop()?;
        let span = record.start..record.start + record.old.len();
        if content.get(span.clone()) != Some(record.old.as_str()) {
            self.undo.clear();
            self.redo.clear();
            return None;
        }
        let applied = [&content[..span.start], &record.new, &content[span.end..]].concat();
        let caret = record.start + record.new.len();
        self.undo.push(record);
        Some((applied, caret..caret, false))
    }
}

/// The splice with its common affixes removed: where `range` in `content` is
/// replaced by `new_text`, the returned offset and (old, new) pair cover only
/// the bytes that actually differ. Keeps a whole-content replace from storing
/// two copies of the file when only a few spans changed.
fn trimmed_splice(content: &str, range: &Range<usize>, new_text: &str) -> (usize, String, String) {
    let old = &content[range.clone()];
    let prefix = common_prefix_len(old, new_text);
    let (old, new_text) = (&old[prefix..], &new_text[prefix..]);
    let suffix = common_suffix_len(old, new_text);
    (
        range.start + prefix,
        old[..old.len() - suffix].to_owned(),
        new_text[..new_text.len() - suffix].to_owned(),
    )
}

/// Bytes shared at the start of both strings, backed off to a character
/// boundary so a partially shared code point is not split.
fn common_prefix_len(a: &str, b: &str) -> usize {
    let mut len = a
        .as_bytes()
        .iter()
        .zip(b.as_bytes())
        .take_while(|(x, y)| x == y)
        .count();
    while !a.is_char_boundary(len) {
        len -= 1;
    }
    len
}

/// Bytes shared at the end of both strings. The shared bytes are identical,
/// so a boundary found in one is a boundary in the other.
fn common_suffix_len(a: &str, b: &str) -> usize {
    let mut len = a
        .as_bytes()
        .iter()
        .rev()
        .zip(b.as_bytes().iter().rev())
        .take_while(|(x, y)| x == y)
        .count();
    while !a.is_char_boundary(a.len() - len) {
        len -= 1;
    }
    len
}

#[derive(Clone)]
pub enum InputEvent {
    /// Enter — or, in a one-line field, the primary-modifier chord too. The
    /// content is delivered as-is and survives the submission; an owner that
    /// consumes what it submits (the composer) trims and clears itself.
    Submit(String),
    /// The field took focus. A file editor uses this to re-read its file, so
    /// clicking back into it picks up changes made on disk meanwhile.
    Focus,
    /// The text content actually changed. Parents that derive UI from the
    /// content — filter lists, draft state, dirty markers — react to this,
    /// never to raw notifies: the field also notifies for caret blinks and
    /// selection changes, and re-rendering an owner twice a second for a
    /// blinking caret is exactly the per-frame waste the field exists to
    /// contain.
    Edited,
    /// Backspace with nothing left to delete. Owners with something staged
    /// behind the field — the composer's attachments — listen for this;
    /// everyone else ignores it.
    BackspaceOnEmpty,
}

/// Clipboard payloads whose primary representation is an image or file list,
/// emitted instead of a text splice by fields that opted in via
/// [`TextInput::media_paste`]. The composer persists them and presents
/// them as attachment chips.
#[derive(Clone)]
pub struct MediaPaste(pub Vec<ClipboardEntry>);

/// Emitted when the pointer enters, leaves, or switches between inline path
/// tag pills so the owning composer can anchor a hover preview card.
#[derive(Clone)]
pub struct PathTagHoverEvent(pub Option<HoveredPathTag>);

/// Emitted on a clean single click over a resolved inline path tag pill so the
/// owning composer can open a full preview (e.g., the image lightbox).
#[derive(Clone)]
pub struct PathTagOpenEvent(pub ComposerDraftAttachment);

/// Respect the representation priority chosen by the source application.
/// Finder puts paths first (and a text fallback second), while screenshots put
/// an image first. Text-first clipboard content remains ordinary text paste.
fn media_paste_entries(clipboard: &ClipboardItem) -> Option<Vec<ClipboardEntry>> {
    if !matches!(
        clipboard.entries().first(),
        Some(ClipboardEntry::Image(_) | ClipboardEntry::ExternalPaths(_))
    ) {
        return None;
    }
    let entries = clipboard
        .entries()
        .iter()
        .filter(|entry| {
            matches!(
                entry,
                ClipboardEntry::Image(_) | ClipboardEntry::ExternalPaths(_)
            )
        })
        .cloned()
        .collect::<Vec<_>>();
    (!entries.is_empty()).then_some(entries)
}

/// The web's input/textarea split, because it is the load-bearing one: a
/// single-line field never wraps — overlong text slides horizontally under a
/// clipped viewport, pasted breaks collapse to spaces, and Enter always
/// submits, keeping the content the way a find bar keeps its query — while a
/// multi-line field wraps, keeps pasted breaks, and gives vertical arrows to
/// the caret. Everything else a specialised field wants layers on through
/// explicit options ([`multi_line`](TextInput::multi_line),
/// [`submit_on_enter`](TextInput::submit_on_enter),
/// [`auto_height`](TextInput::auto_height),
/// [`media_paste`](TextInput::media_paste)) or a wrapper component.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum FieldMode {
    #[default]
    SingleLine,
    MultiLine,
}

/// Normalise clipboard text for the field it lands in: a single-line field
/// collapses breaks to spaces, a multi-line field keeps them, with CRLF and
/// lone CR folded to the `\n` the layout shapes its lines on.
fn pasted_text_for_mode(mode: FieldMode, text: &str) -> String {
    match mode {
        FieldMode::SingleLine => text.replace(['\n', '\r'], " "),
        FieldMode::MultiLine => text.replace("\r\n", "\n").replace('\r', "\n"),
    }
}

/// Tallest an [`auto_height`](TextInput::auto_height) field grows before
/// its text scrolls under an overlay scrollbar instead of growing the card.
const AUTO_HEIGHT_MAX: Pixels = px(300.);

/// The shared text engine under every box that takes typing — search inputs,
/// the address bar, file editors, and the composer wrapper: native macOS
/// editing and IME composition, grouped undo history, mouse selection, and
/// paint-only syntax colouring, specialised through config rather than forks.
pub struct TextInput {
    path_spans: path_tags::Spans,
    semantic_tags: Vec<SemanticTag>,
    focus_handle: FocusHandle,
    mode: FieldMode,
    read_only: bool,
    password: bool,
    /// Enter submits this multi-line field instead of inserting a newline;
    /// Shift+Enter still breaks the line. (One-line fields always submit.)
    submit_on_enter: bool,
    /// The field owns its height and text metrics, growing with its content
    /// up to [`AUTO_HEIGHT_MAX`] before it scrolls; otherwise a
    /// multi-line field inherits the embedding view's metrics.
    auto_height: bool,
    /// Image and file pastes surface as [`MediaPaste`] instead of being
    /// swallowed by the text path.
    accepts_media_paste: bool,
    /// Escape clears the field when it has content; an empty field lets the
    /// keystroke fall through to the surface's own escape.
    clear_on_escape: bool,
    /// The focusing click selects the whole content on release, the way a
    /// browser address bar arms its URL for retyping.
    select_all_on_focus_click: bool,
    /// A plain click landed while the field was unfocused; unless it grows
    /// into a drag-selection first, the release selects everything.
    focus_click_select_all: bool,
    /// Language for paint-only syntax colouring, in code mode.
    language: Option<Lang>,
    /// Cached token spans over `content`, as absolute byte ranges. Recomputed
    /// only when the content changes, so painting a large file is free.
    highlight: Vec<(Range<usize>, TokenClass)>,
    /// Find-in-file match ranges painted as washes under the text, sorted and
    /// non-overlapping. Owned by the find bar, which recomputes them whenever
    /// the content or the query changes; the field only paints them.
    search_matches: Vec<Range<usize>>,
    /// Index into `search_matches` of the match navigation is on, painted
    /// stronger than its siblings.
    active_search_match: Option<usize>,
    content: SharedString,
    placeholder: SharedString,
    selected_range: Range<usize>,
    selection_reversed: bool,
    marked_range: Option<Range<usize>>,
    /// How far a single-line field's text is slid left of its
    /// clipped viewport, in pixels. Reconciled every prepaint to keep the
    /// caret in view; pinned to zero while the field is unfocused so the
    /// address bar's page echo shows the start of the URL.
    scroll_offset: Pixels,
    /// Vertical scroll state for an auto-height field, whose height is
    /// capped at [`AUTO_HEIGHT_MAX`].
    scroll_handle: ScrollHandle,
    scrollbar_state: Rc<ScrollbarState>,
    /// Horizontal inset an auto-height embedder moves inside the field, so
    /// the scroll viewport — and the overlay scrollbar pinned to its edge —
    /// runs to the card's edge while the text keeps the inset.
    padding_x: Pixels,
    /// The `(caret, content length, wrap width)` the capped viewport last
    /// followed. Prepaint scrolls the caret back into view only when this
    /// changes, so a manual wheel scroll away from the caret holds until the
    /// caret itself next moves.
    caret_reconciled: Option<(usize, usize, Pixels)>,
    last_layout: Option<TextLayout>,
    last_layout_metrics: Option<LayoutMetrics>,
    last_path_tag_layouts: Vec<path_tags::PathTagLayout>,
    last_viewport_bounds: Option<Bounds<Pixels>>,
    hovered_path_tag: Option<HoveredPathTag>,
    pressed_path_tag_id: Option<String>,
    /// Horizontal goal and soft-wrap affinity for consecutive Up/Down
    /// presses. A byte offset at a wrap boundary can mean either the end of
    /// one visual row or the start of the next, so the offset alone is not
    /// enough to reproduce native textarea movement or paint its caret.
    vertical_navigation: Option<VerticalNavigation>,
    /// Only the composer reads prompt history, once when a walk starts.
    prompt_history: Option<PromptHistorySource>,
    /// An in-progress Up/Down walk over a snapshot, plus the draft that
    /// was on screen when the walk started. `None` once the caret moves or
    /// the walk reaches either end.
    prompt_recall: Option<PromptRecall>,
    is_selecting: bool,
    selection_granularity: SelectionGranularity,
    selection_anchor_range: Option<Range<usize>>,
    history: EditHistory,
    external_context_menu_focus_holds: usize,
    context_menu: ContextMenuHandle,
    blink_cursor: Entity<BlinkCursor>,
    _subscriptions: Vec<Subscription>,
}

/// Snapshot of the content and typography `last_layout` was shaped from.
/// macOS's IME calls `firstRectForCharacterRange:` synchronously right after
/// `setMarkedText:` / `insertText:` before the next frame paints, so
/// `bounds_for_range` uses this to detect a stale or placeholder layout and
/// reshape the live content on demand.
struct LayoutMetrics {
    content: SharedString,
    is_placeholder: bool,
    font: Font,
    font_size: Pixels,
    line_height: Pixels,
    text_origin: Point<Pixels>,
    wrap_width: Option<Pixels>,
    // Only editor gutters need these offsets. Keep them across scrolling and
    // selection repaints, which change text_origin but not line wrapping.
    gutter_offsets: std::cell::OnceCell<Rc<[Pixels]>>,
}

impl LayoutMetrics {
    fn same_wrapping(&self, next: &Self) -> bool {
        std::ptr::eq::<str>(&*self.content, &*next.content)
            && self.is_placeholder == next.is_placeholder
            && self.font == next.font
            && self.font_size == next.font_size
            && self.line_height == next.line_height
            && self.wrap_width == next.wrap_width
    }
}

type PromptHistorySource = Box<dyn Fn(&App) -> Rc<[ComposerDraft]>>;

#[derive(Clone)]
struct PromptRecall {
    /// Snapshot of the sent prompts when the walk began, oldest first.
    prompts: Rc<[ComposerDraft]>,
    /// Composer draft before the first recall, restored by Down.
    draft: ComposerDraft,
    /// Index into `prompts`. The draft is the position just past the end.
    index: usize,
    /// Caret this step left behind. A different caret ends the walk.
    placed: usize,
}

#[derive(Clone, Copy)]
struct VerticalNavigation {
    /// Desired horizontal position within a visual row. This survives a
    /// shorter intermediate row so moving again can return to the old column.
    goal_x: Pixels,
    /// The visual row carrying the caret, including soft-wrapped rows.
    visual_row: usize,
    /// Actual caret x within `visual_row`, which can be less than `goal_x`
    /// when that row is shorter.
    cursor_x: Pixels,
    cursor_offset: usize,
    layout_width: Pixels,
}

impl TextInput {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let focus_handle = cx.focus_handle();
        let blink_cursor = cx.new(|_| BlinkCursor::new());
        let _subscriptions = vec![
            cx.observe(&blink_cursor, |_, _, cx| cx.notify()),
            cx.observe_window_activation(window, |input, window, cx| {
                if window.is_window_active()
                    && (input.focus_handle.is_focused(window)
                        || input.context_menu_preserves_visual_focus())
                {
                    input.blink_cursor.update(cx, |cursor, cx| cursor.start(cx));
                } else if !window.is_window_active() {
                    input.blink_cursor.update(cx, |cursor, cx| cursor.stop(cx));
                }
            }),
            cx.on_focus(&focus_handle, window, Self::on_focus),
            cx.on_blur(&focus_handle, window, Self::on_blur),
        ];
        Self {
            focus_handle,
            mode: FieldMode::SingleLine,
            read_only: false,
            password: false,
            submit_on_enter: false,
            auto_height: false,
            accepts_media_paste: false,
            clear_on_escape: false,
            select_all_on_focus_click: false,
            focus_click_select_all: false,
            language: None,
            path_spans: Vec::new(),
            semantic_tags: Vec::new(),
            highlight: Vec::new(),
            search_matches: Vec::new(),
            active_search_match: None,
            content: "".into(),
            placeholder: "".into(),
            selected_range: 0..0,
            selection_reversed: false,
            marked_range: None,
            scroll_offset: px(0.),
            scroll_handle: ScrollHandle::new(),
            scrollbar_state: ScrollbarState::new(),
            padding_x: px(0.),
            caret_reconciled: None,
            last_layout: None,
            last_layout_metrics: None,
            last_path_tag_layouts: Vec::new(),
            last_viewport_bounds: None,
            hovered_path_tag: None,
            pressed_path_tag_id: None,
            vertical_navigation: None,
            prompt_history: None,
            prompt_recall: None,
            is_selecting: false,
            selection_granularity: SelectionGranularity::Character,
            selection_anchor_range: None,
            history: EditHistory::default(),
            external_context_menu_focus_holds: 0,
            context_menu: {
                // The menu takes real focus while open, so the composer holds
                // its caret visible for the duration — otherwise right-clicking
                // the input looks like it defocused.
                let composer = cx.entity().downgrade();
                ContextMenuHandle::new(cx).on_toggle(move |open, window, cx| {
                    let _ = composer.update(cx, |composer: &mut Self, cx| {
                        if open {
                            composer.preserve_visual_focus_for_context_menu(window, cx);
                        } else {
                            composer.release_visual_focus_for_context_menu(window, cx);
                        }
                    });
                })
            },
            blink_cursor,
            _subscriptions,
        }
    }

    pub fn focus(&self) -> FocusHandle {
        self.focus_handle.clone()
    }

    pub fn is_visually_focused(&self, window: &Window) -> bool {
        self.focus_handle.is_focused(window) || self.context_menu_preserves_visual_focus()
    }

    pub fn preserve_visual_focus_for_context_menu(
        &mut self,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if !self.is_visually_focused(window) {
            return false;
        }
        self.external_context_menu_focus_holds += 1;
        cx.notify();
        true
    }

    pub fn release_visual_focus_for_context_menu(
        &mut self,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        self.external_context_menu_focus_holds =
            self.external_context_menu_focus_holds.saturating_sub(1);
        if !self.is_visually_focused(window) {
            self.blink_cursor.update(cx, |cursor, cx| cursor.stop(cx));
        }
        cx.notify();
    }

    /// Whether this field's right-click menu is open. The browser surface
    /// treats that as an overlay above its native webview.
    pub fn context_menu_open(&self) -> bool {
        self.context_menu.is_open()
    }

    fn context_menu_preserves_visual_focus(&self) -> bool {
        self.external_context_menu_focus_holds > 0
    }

    /// Placeholder shown while the field is empty.
    pub fn placeholder(mut self, placeholder: impl Into<SharedString>) -> Self {
        self.placeholder = placeholder.into();
        self
    }

    /// Replace the placeholder after construction. Picker fields use this to
    /// name the workspace they are searching without recreating the focused
    /// input entity whenever the selected project changes.
    pub fn set_placeholder(
        &mut self,
        placeholder: impl Into<SharedString>,
        cx: &mut Context<Self>,
    ) {
        let placeholder = placeholder.into();
        if self.placeholder != placeholder {
            self.placeholder = placeholder;
            cx.notify();
        }
    }

    /// Let the text wrap onto multiple lines: Enter inserts a newline unless
    /// [`submit_on_enter`](Self::submit_on_enter) rebinds it, and pasted
    /// breaks survive. The field inherits the caller's text metrics, so a
    /// gutter beside an editor can rely on the same line height.
    pub fn multi_line(mut self) -> Self {
        self.mode = FieldMode::MultiLine;
        self
    }

    /// Paint-only syntax colouring for `language`, when recognised.
    pub fn syntax(mut self, language: Option<&str>) -> Self {
        self.language = language.and_then(highlight::lang_for_tag);
        self
    }

    /// Make Enter submit this multi-line field instead of inserting a
    /// newline; Shift+Enter still breaks the line.
    pub fn submit_on_enter(mut self) -> Self {
        self.submit_on_enter = true;
        self
    }

    /// Let the field own its height and text metrics: it grows with its
    /// content up to [`AUTO_HEIGHT_MAX`], then scrolls under an overlay
    /// scrollbar that follows the caret.
    pub fn auto_height(mut self) -> Self {
        self.auto_height = true;
        self
    }

    /// Surface image and file pastes as a [`MediaPaste`] event instead of
    /// swallowing them; text-first clipboards still paste as text.
    pub fn media_paste(mut self) -> Self {
        self.accepts_media_paste = true;
        self
    }

    /// Include this field in the containing dialog's keyboard traversal.
    pub fn tab_stop(mut self) -> Self {
        self.focus_handle = self.focus_handle.tab_stop(true);
        self
    }

    pub fn password(mut self) -> Self {
        self.password = true;
        self.tab_stop()
    }

    fn has_inline_tags(&self) -> bool {
        !self.path_spans.is_empty() || !self.semantic_tags.is_empty()
    }

    // GPUI indexes shaped text in UTF-8 bytes. Password masks map one bullet
    // per scalar; inline tags swap delimiters/sigils for non-breaking space
    // pads so the flat pill's icon and close button stay inline with the caret.
    fn display_text(&self) -> SharedString {
        if self.password {
            "•".repeat(self.content.chars().count()).into()
        } else if self.has_inline_tags() {
            path_tags::display_text(&self.content, &self.path_spans, &self.semantic_tags)
        } else {
            self.content.clone()
        }
    }

    fn display_len(&self) -> usize {
        if self.password {
            self.content.chars().count() * '•'.len_utf8()
        } else if self.has_inline_tags() {
            path_tags::display_len(&self.content, &self.path_spans, &self.semantic_tags)
        } else {
            self.content.len()
        }
    }

    fn display_offset(&self, offset: usize) -> usize {
        if self.password {
            self.content[..self.content.floor_char_boundary(offset)]
                .chars()
                .count()
                * '•'.len_utf8()
        } else if self.has_inline_tags() {
            path_tags::display_offset(&self.content, &self.path_spans, &self.semantic_tags, offset)
        } else {
            offset
        }
    }

    fn content_offset(&self, index: usize) -> usize {
        if self.password {
            self.content
                .char_indices()
                .nth(index / '•'.len_utf8())
                .map_or(self.content.len(), |(byte, _)| byte)
        } else if self.has_inline_tags() {
            path_tags::content_offset(&self.content, &self.path_spans, &self.semantic_tags, index)
        } else {
            index.min(self.content.len())
        }
    }

    fn set_hovered_path_tag(&mut self, next: Option<HoveredPathTag>, cx: &mut Context<Self>) {
        if self.hovered_path_tag == next {
            return;
        }
        let hover_target_changed = self
            .hovered_path_tag
            .as_ref()
            .map(|tag| (&tag.id, &tag.bounds, &tag.payload))
            != next
                .as_ref()
                .map(|tag| (&tag.id, &tag.bounds, &tag.payload));
        self.hovered_path_tag = next.clone();
        if hover_target_changed {
            cx.emit(PathTagHoverEvent(next));
        }
        cx.notify();
    }

    fn hit_path_tag(&self, position: Point<Pixels>) -> Option<(&path_tags::PathTagLayout, bool)> {
        if let Some(viewport) = self.last_viewport_bounds
            && !viewport.contains(&position)
        {
            return None;
        }
        self.last_path_tag_layouts.iter().find_map(|layout| {
            layout
                .contains(position)
                .then(|| (layout, layout.close_bounds.contains(&position)))
        })
    }

    fn update_path_tag_hover(&mut self, position: Point<Pixels>, cx: &mut Context<Self>) {
        if self.is_selecting || !self.has_inline_tags() {
            self.set_hovered_path_tag(None, cx);
            return;
        }
        let next = self.hit_path_tag(position).and_then(|(layout, over_close)| {
            let payload = match layout.source {
                path_tags::InlineTagSource::Path(index) => {
                    let (_, attachment) = self.path_spans.get(index)?;
                    HoveredTagPayload::Attachment(attachment.clone())
                }
                path_tags::InlineTagSource::Semantic(index) => {
                    let tag = self.semantic_tags.get(index)?;
                    match &tag.info {
                        SemanticTagInfo::Command {
                            name,
                            scope,
                            argument_hint,
                            description,
                        } => HoveredTagPayload::Command {
                            name: name.clone(),
                            scope: *scope,
                            argument_hint: argument_hint.clone(),
                            description: description.clone(),
                        },
                        SemanticTagInfo::Mention { path, is_dir } => HoveredTagPayload::Mention {
                            path: path.clone(),
                            is_dir: *is_dir,
                        },
                    }
                }
            };
            Some(HoveredPathTag {
                id: layout.id.clone(),
                tone: layout.tone,
                icon: layout.icon,
                bounds: layout.anchor_bounds(),
                over_close,
                payload,
            })
        });
        self.set_hovered_path_tag(next, cx);
    }

    fn remove_inline_tag(&mut self, source: path_tags::InlineTagSource, cx: &mut Context<Self>) {
        let range = match source {
            path_tags::InlineTagSource::Path(index) => {
                let Some((range, _)) = self.path_spans.get(index) else {
                    return;
                };
                range.clone()
            }
            path_tags::InlineTagSource::Semantic(index) => {
                let Some(tag) = self.semantic_tags.get(index) else {
                    return;
                };
                tag.range.clone()
            }
        };
        let remove = path_tags::removal_range(&self.content, &range);
        self.set_hovered_path_tag(None, cx);
        self.replace_range(remove, "", cx);
    }

    /// Make Escape clear the field first, the filter-field convention: only
    /// a second press on the emptied field reaches the surface's own escape
    /// (dismissing the popover or palette around it).
    pub fn clear_on_escape(mut self) -> Self {
        self.clear_on_escape = true;
        self
    }

    /// Horizontal inset kept inside the field's scroll viewport rather than
    /// on the embedding card, so the overlay scrollbar sits at the card's
    /// edge instead of floating next to the text.
    pub fn set_padding_x(&mut self, padding: Pixels) {
        self.padding_x = padding;
    }

    /// Make the focusing click select the whole content on release, the way a
    /// browser address bar arms its URL for retyping. A drag from unfocused
    /// still selects the dragged range, and the next click places the caret.
    pub fn select_all_on_focus_click(mut self) -> Self {
        self.select_all_on_focus_click = true;
        self
    }

    /// Reject edits while still allowing selection and copy.
    pub fn read_only(mut self, read_only: bool) -> Self {
        self.read_only = read_only;
        self
    }

    /// Flip read-only after construction. A file editor starts locked because
    /// its contents are still being read off the UI thread, and unlocks once
    /// the read lands and says the file is writable.
    pub fn set_read_only(&mut self, read_only: bool) {
        self.read_only = read_only;
    }

    /// Re-tokenize after a content change. Cheap for a composer (no language),
    /// one linear pass for a code editor.
    fn refresh_highlight(&mut self) {
        self.color_paths();
        let Some(language) = self.language else {
            return;
        };
        self.highlight.clear();
        let mut line_start = 0;
        for (line, tokens) in self
            .content
            .split('\n')
            .zip(highlight::tokenize(language, &self.content))
        {
            self.highlight.extend(tokens.into_iter().map(|token| {
                (
                    line_start + token.range.start..line_start + token.range.end,
                    token.class,
                )
            }));
            line_start += line.len() + 1;
        }
    }

    pub fn content(&self) -> &str {
        &self.content
    }

    /// The caret's byte offset into `content`.
    pub fn cursor(&self) -> usize {
        self.cursor_offset()
    }

    /// Splice `text` over `range` and put the caret after it. This is the
    /// autocompletion insert: unlike [`EntityInputHandler::replace_text_in_range`]
    /// it takes byte offsets and no window, so an action handler can call it.
    pub fn replace_range(&mut self, range: Range<usize>, text: &str, cx: &mut Context<Self>) {
        if self.read_only {
            return;
        }
        let range = range.start.min(self.content.len())..range.end.min(self.content.len());
        if !self.content.is_char_boundary(range.start)
            || !self.content.is_char_boundary(range.end)
            || range.start > range.end
        {
            return;
        }
        // A discrete undo step: picking a completion or replacing a match
        // must not coalesce with the typing around it.
        let range = self.path_range(range);
        self.history.seal();
        self.record_edit_history(&range, text, false);
        self.content =
            (self.content[..range.start].to_owned() + text + &self.content[range.end..]).into();
        let offset = range.start + text.len();
        self.selected_range = offset..offset;
        self.selection_reversed = false;
        self.marked_range = None;
        self.vertical_navigation = None;
        self.history.seal();
        self.refresh_highlight();
        self.set_hovered_path_tag(None, cx);
        self.pause_blink_cursor(cx);
        cx.emit(InputEvent::Edited);
        cx.notify();
    }

    /// Replace the painted find-match washes. Ranges must be sorted and
    /// non-overlapping; `active` indexes into `matches`. Purely visual — the
    /// content is untouched, so no [`InputEvent::Edited`] is emitted.
    pub fn set_search_matches(
        &mut self,
        matches: Vec<Range<usize>>,
        active: Option<usize>,
        cx: &mut Context<Self>,
    ) {
        if self.search_matches == matches && self.active_search_match == active {
            return;
        }
        self.search_matches = matches;
        self.active_search_match = active;
        cx.notify();
    }

    pub fn selected_range(&self) -> Range<usize> {
        self.selected_range.clone()
    }

    /// Move the selection to `range`, as find-next does when it lands on a
    /// match. Ignored unless the range sits on character boundaries, so a
    /// selection computed against stale content cannot split a code point.
    pub fn select_range(&mut self, range: Range<usize>, cx: &mut Context<Self>) {
        self.abandon_prompt_recall();
        if range.start > range.end
            || range.end > self.content.len()
            || !self.content.is_char_boundary(range.start)
            || !self.content.is_char_boundary(range.end)
        {
            return;
        }
        self.selected_range = range;
        self.selection_reversed = false;
        self.vertical_navigation = None;
        self.pause_blink_cursor(cx);
        cx.notify();
    }

    /// Select the whole content, the way reopening a find bar re-arms its
    /// query for retyping. Unlike the `SelectAll` action this needs no window.
    pub fn select_all_text(&mut self, cx: &mut Context<Self>) {
        self.abandon_prompt_recall();
        self.selected_range = 0..self.content.len();
        self.selection_reversed = false;
        self.vertical_navigation = None;
        self.pause_blink_cursor(cx);
        cx.notify();
    }

    /// Where `offset` sits in the window as of the last paint, with the line
    /// height, so a find bar can scroll a match into view. `None` until the
    /// field has painted once.
    pub fn position_for_offset(&self, offset: usize) -> Option<(Point<Pixels>, Pixels)> {
        let layout = self.last_layout.as_ref()?;
        let position =
            layout.position_for_index(self.display_offset(offset.min(self.content.len())))?;
        Some((position, layout.line_height()))
    }

    /// Logical line starts followed by a sentinel at the bottom of the file.
    /// GPUI clones every line in line_layouts(), so only call it once per
    /// reflow. Until new content has painted, estimate one row per line.
    pub fn wrapped_line_offsets(&self, fallback: Pixels) -> Rc<[Pixels]> {
        if let (Some(layout), Some(metrics)) = (&self.last_layout, &self.last_layout_metrics)
            && std::ptr::eq::<str>(&*metrics.content, &*self.content)
            && !metrics.is_placeholder
            && metrics.line_height == fallback
        {
            return metrics
                .gutter_offsets
                .get_or_init(|| {
                    let lines = layout.line_layouts();
                    let mut offsets = Vec::with_capacity(lines.len() + 1);
                    let mut y = Pixels::ZERO;
                    offsets.push(y);
                    for line in lines {
                        y += metrics.line_height * (line.wrap_boundaries().len() + 1) as f32;
                        offsets.push(y);
                    }
                    if offsets.len() == 1 {
                        offsets.push(fallback);
                    }
                    offsets.into()
                })
                .clone();
        }
        let count = self.content.split('\n').count();
        (0..=count).map(|index| fallback * index as f32).collect()
    }

    pub fn clear(&mut self, cx: &mut Context<Self>) {
        self.path_spans.clear();
        self.semantic_tags.clear();
        self.last_path_tag_layouts.clear();
        self.pressed_path_tag_id = None;
        self.set_hovered_path_tag(None, cx);
        self.abandon_prompt_recall();
        let changed = !self.content.is_empty();
        self.content = "".into();
        self.selected_range = 0..0;
        self.selection_reversed = false;
        self.marked_range = None;
        self.vertical_navigation = None;
        self.highlight.clear();
        // A programmatic clear is a new baseline, not an edit to step back
        // over — a submitted prompt should not resurface via the undo shortcut.
        if changed {
            self.history = EditHistory::default();
        }
        self.pause_blink_cursor(cx);
        if changed {
            cx.emit(InputEvent::Edited);
        }
        cx.notify();
    }

    pub fn set_content(&mut self, content: impl Into<SharedString>, cx: &mut Context<Self>) {
        self.path_spans.clear();
        self.semantic_tags.clear();
        self.last_path_tag_layouts.clear();
        self.pressed_path_tag_id = None;
        self.set_hovered_path_tag(None, cx);
        self.abandon_prompt_recall();
        let content = content.into();
        let changed = self.content != content;
        self.content = content;
        let offset = self.content.len();
        self.selected_range = offset..offset;
        self.selection_reversed = false;
        self.marked_range = None;
        self.vertical_navigation = None;
        // A load or reload from disk is a new baseline: undoing into text
        // from before an external change would silently revert that change.
        // An unchanged reload keeps the history alive.
        if changed {
            self.history = EditHistory::default();
        }
        self.refresh_highlight();
        self.pause_blink_cursor(cx);
        if changed {
            cx.emit(InputEvent::Edited);
        }
        cx.notify();
    }

    fn on_focus(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        // Regaining focus is a gesture boundary — Zed finalizes its last
        // transaction here too — so edits from separate visits never merge
        // into one undo step.
        self.history.seal();
        self.blink_cursor.update(cx, |cursor, cx| cursor.start(cx));
        cx.emit(InputEvent::Focus);
    }

    fn on_blur(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        // An armed focusing click dies with the focus it was tied to.
        self.focus_click_select_all = false;
        if self.context_menu_preserves_visual_focus() {
            cx.notify();
            return;
        }
        self.blink_cursor.update(cx, |cursor, cx| cursor.stop(cx));
    }

    fn pause_blink_cursor(&mut self, cx: &mut Context<Self>) {
        self.blink_cursor.update(cx, |cursor, cx| cursor.pause(cx));
    }

    fn left(&mut self, _: &Left, _: &mut Window, cx: &mut Context<Self>) {
        if self.selected_range.is_empty() {
            self.move_to(self.previous_boundary(self.cursor_offset()), cx);
        } else {
            self.move_to(self.selected_range.start, cx);
        }
    }

    fn right(&mut self, _: &Right, _: &mut Window, cx: &mut Context<Self>) {
        if self.selected_range.is_empty() {
            self.move_to(self.next_boundary(self.cursor_offset()), cx);
        } else {
            self.move_to(self.selected_range.end, cx);
        }
    }

    fn up(&mut self, _: &Up, _: &mut Window, cx: &mut Context<Self>) {
        self.move_vertically(false, false, cx);
    }

    fn down(&mut self, _: &Down, _: &mut Window, cx: &mut Context<Self>) {
        self.move_vertically(true, false, cx);
    }

    fn select_up(&mut self, _: &SelectUp, _: &mut Window, cx: &mut Context<Self>) {
        self.move_vertically(false, true, cx);
    }

    fn select_down(&mut self, _: &SelectDown, _: &mut Window, cx: &mut Context<Self>) {
        self.move_vertically(true, true, cx);
    }

    fn page_up(&mut self, _: &PageUp, _: &mut Window, cx: &mut Context<Self>) {
        self.scroll_page(false, cx);
    }

    fn page_down(&mut self, _: &PageDown, _: &mut Window, cx: &mut Context<Self>) {
        self.scroll_page(true, cx);
    }

    /// Scroll by one viewport. A field that is not capped, or that is already
    /// against the edge, propagates so the transcript can page.
    fn scroll_page(&mut self, down: bool, cx: &mut Context<Self>) {
        if !self.auto_height {
            cx.propagate();
            return;
        }
        let viewport = self.scroll_handle.bounds().size.height;
        let max_offset = self.scroll_handle.max_offset().y;
        let current = self.scroll_handle.offset().y;
        let Some(next) = page_scroll_y(current, viewport, max_offset, down) else {
            cx.propagate();
            return;
        };
        let offset = self.scroll_handle.offset();
        self.scroll_handle.set_offset(point(offset.x, next));
        cx.notify();
    }

    fn abandon_prompt_recall(&mut self) {
        self.prompt_recall = None;
    }

    /// Up at the start of the text recalls the previous sent prompt. While
    /// that walk is showing and the caret is still where the walk left it,
    /// Up and Down move through the prompts. Moving the caret, or stepping
    /// off either end, returns to ordinary vertical motion.
    fn handle_prompt_recall(&mut self, down: bool, cx: &mut Context<Self>) -> bool {
        if self.marked_range.is_some() {
            return false;
        }
        if let Some(walk) = self.prompt_recall.clone() {
            let caret_held = walk.placed == self.cursor_offset() && self.selected_range.is_empty();
            if !caret_held {
                self.prompt_recall = None;
                return false;
            }
            if down {
                if walk.index + 1 < walk.prompts.len() {
                    let index = walk.index + 1;
                    let text = walk.prompts[index].clone();
                    if let Some(walk) = self.prompt_recall.as_mut() {
                        walk.index = index;
                    }
                    self.show_recalled(text, cx);
                    return true;
                }
                let draft = walk.draft;
                self.prompt_recall = None;
                self.show_recalled(draft, cx);
                return true;
            }
            if walk.index == 0 {
                self.prompt_recall = None;
                return false;
            }
            let index = walk.index - 1;
            let text = walk.prompts[index].clone();
            if let Some(walk) = self.prompt_recall.as_mut() {
                walk.index = index;
            }
            self.show_recalled(text, cx);
            return true;
        }

        if down || self.cursor_offset() != 0 || !self.selected_range.is_empty() {
            return false;
        }
        let Some(history) = &self.prompt_history else {
            return false;
        };
        let prompts = history(cx);
        let Some(index) = prompts.len().checked_sub(1) else {
            return false;
        };
        let text = prompts[index].clone();
        self.prompt_recall = Some(PromptRecall {
            draft: path_tags::expand(&self.content, &self.path_spans, 0..self.content.len()),
            prompts,
            index,
            placed: 0,
        });
        self.show_recalled(text, cx);
        true
    }

    fn show_recalled(&mut self, draft: ComposerDraft, cx: &mut Context<Self>) {
        let (text, spans) = path_tags::project(draft);
        let text: SharedString = text.into();
        let changed = self.content != text || self.path_spans != spans;
        self.path_spans = spans;
        self.content = text;
        let offset = self.content.len();
        self.selected_range = offset..offset;
        self.selection_reversed = false;
        self.marked_range = None;
        self.vertical_navigation = None;
        if let Some(walk) = self.prompt_recall.as_mut() {
            walk.placed = offset;
        }
        // The replacement is a new baseline. Undoing into the text that was
        // on screen before the recall would mix two drafts.
        if changed {
            self.history = EditHistory::default();
            self.refresh_highlight();
            cx.emit(InputEvent::Edited);
        }
        self.pause_blink_cursor(cx);
        cx.notify();
    }

    /// Move or extend by one rendered row, not merely one newline-delimited
    /// line. This is the textarea convention: soft wraps count, and the
    /// original x goal survives a shorter row between two longer ones.
    fn move_vertically(&mut self, down: bool, extend: bool, cx: &mut Context<Self>) {
        if self.mode == FieldMode::SingleLine {
            self.vertical_navigation = None;
            if extend {
                // The field is one row, so there is no row to step to, but a
                // native one-line field still extends to its own end here.
                let edge = if down { self.content.len() } else { 0 };
                if self.cursor_offset() == edge {
                    cx.propagate();
                } else {
                    self.select_to(edge, cx);
                }
                return;
            }
            cx.propagate();
            return;
        }

        if extend {
            // Selecting is caret motion, so a prompt walk does not continue.
            self.abandon_prompt_recall();
        } else if self.handle_prompt_recall(down, cx) {
            return;
        }

        // Extending grows from the moving end of the selection; a plain move
        // collapses to the near edge of whatever is selected.
        let anchor = if extend {
            self.cursor_offset()
        } else if down {
            self.selected_range.end
        } else {
            self.selected_range.start
        };
        let Some(layout) = self
            .last_layout
            .as_ref()
            .filter(|layout| layout.len() == self.display_len())
        else {
            // The field normally has a current layout whenever it can receive
            // a key. If an edit and this action race the next paint, let an
            // enclosing surface handle the arrow rather than navigating with
            // stale geometry.
            self.vertical_navigation = None;
            cx.propagate();
            return;
        };
        let row_count = visual_row_count(layout);
        if row_count == 0 {
            cx.propagate();
            return;
        }

        let bounds = layout.bounds();
        let layout_width = bounds.size.width;
        let continuing = if extend || self.selected_range.is_empty() {
            self.vertical_navigation.filter(|navigation| {
                navigation.cursor_offset == anchor
                    && navigation.layout_width == layout_width
                    && navigation.visual_row < row_count
            })
        } else {
            None
        };
        let (current_row, goal_x) = if let Some(navigation) = continuing {
            (navigation.visual_row, navigation.goal_x)
        } else {
            let Some(position) = layout.position_for_index(self.display_offset(anchor)) else {
                self.vertical_navigation = None;
                cx.propagate();
                return;
            };
            let row = ((position.y - bounds.top()) / layout.line_height()) as usize;
            (row.min(row_count - 1), position.x - bounds.left())
        };
        let target_row = if down {
            (current_row + 1).min(row_count - 1)
        } else {
            current_row.saturating_sub(1)
        };

        // No further visual row. Down moves to the end of the content and Up
        // to the start, which is where `moveDown:` / `moveUp:` land. A
        // selection grows to that same edge. Already standing there, the key
        // propagates so an enclosing surface can use it.
        if target_row == current_row {
            let edge = if down { self.content.len() } else { 0 };
            if self.cursor_offset() == edge && (extend || self.selected_range.is_empty()) {
                cx.propagate();
            } else if extend {
                self.select_to(edge, cx);
            } else {
                self.move_to(edge, cx);
            }
            return;
        }

        let Some((display_offset, cursor_x)) = visual_row_offset_for_x(layout, target_row, goal_x)
        else {
            self.vertical_navigation = None;
            cx.propagate();
            return;
        };
        let offset = self.path_boundary(self.content_offset(display_offset), down);

        let previous_range = self.selected_range.clone();
        let previous_row = continuing.map(|navigation| navigation.visual_row);
        if extend {
            self.extend_selection_to(offset);
        } else {
            self.selected_range = offset..offset;
            self.selection_reversed = false;
        }
        self.vertical_navigation = Some(VerticalNavigation {
            goal_x,
            visual_row: target_row,
            cursor_x,
            cursor_offset: self.cursor_offset(),
            layout_width,
        });
        self.pause_blink_cursor(cx);
        cx.notify();

        // Match Zed/native controls at the boundary: if neither the text
        // selection nor its soft-wrap affinity moved, an enclosing surface
        // gets a chance to use the arrow.
        if previous_range == self.selected_range && previous_row == Some(target_row) {
            cx.propagate();
        }
    }

    fn line_start(&mut self, _: &LineStart, _: &mut Window, cx: &mut Context<Self>) {
        self.move_to_row_edge(false, false, cx);
    }

    fn line_end(&mut self, _: &LineEnd, _: &mut Window, cx: &mut Context<Self>) {
        self.move_to_row_edge(true, false, cx);
    }

    fn select_to_line_start(
        &mut self,
        _: &SelectToLineStart,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.move_to_row_edge(false, true, cx);
    }

    fn select_to_line_end(&mut self, _: &SelectToLineEnd, _: &mut Window, cx: &mut Context<Self>) {
        self.move_to_row_edge(true, true, cx);
    }

    /// Move or extend to the near end of the rendered row holding the caret,
    /// counting a soft wrap as a row the way the vertical motion above does.
    fn move_to_row_edge(&mut self, to_end: bool, extend: bool, cx: &mut Context<Self>) {
        let Some((offset, affinity)) = self.row_edge(to_end) else {
            // One row, or no layout to consult: fall back to the hard line
            // breaks, which need no geometry and are never wider than a row.
            let offset = if to_end {
                self.hard_line_end()
            } else {
                self.hard_line_start()
            };
            if extend {
                self.select_to(offset, cx);
            } else {
                self.move_to(offset, cx);
            }
            return;
        };
        if extend {
            self.select_to(offset, cx);
        } else {
            self.move_to(offset, cx);
        }
        // Both calls above drop the soft-wrap affinity, and a caret landing on
        // a wrap boundary belongs to the row it was sent to rather than the
        // one that boundary is shared with. Restore it for the paint.
        if self.cursor_offset() == offset {
            self.vertical_navigation = Some(affinity);
        }
    }

    /// Byte offset of one end of the caret's rendered row, with the affinity
    /// that pins it to that row. `None` when the row is the whole field.
    fn row_edge(&self, to_end: bool) -> Option<(usize, VerticalNavigation)> {
        if self.mode == FieldMode::SingleLine {
            return None;
        }
        let layout = self
            .last_layout
            .as_ref()
            .filter(|layout| layout.len() == self.display_len())?;
        let row_count = visual_row_count(layout);
        if row_count == 0 {
            return None;
        }
        let bounds = layout.bounds();
        let layout_width = bounds.size.width;
        let cursor = self.cursor_offset();
        // An earlier vertical motion already knows which row the caret is on,
        // which is the one answer a wrap boundary cannot be read back from.
        let row = self
            .vertical_navigation
            .filter(|navigation| {
                navigation.cursor_offset == cursor
                    && navigation.layout_width == layout_width
                    && navigation.visual_row < row_count
            })
            .map(|navigation| navigation.visual_row)
            .or_else(|| {
                let position = layout.position_for_index(self.display_offset(cursor))?;
                let row = ((position.y - bounds.top()) / layout.line_height()) as usize;
                Some(row.min(row_count - 1))
            })?;
        let goal_x = if to_end { layout_width } else { px(0.) };
        let (display_offset, cursor_x) = visual_row_offset_for_x(layout, row, goal_x)?;
        let offset = self.content_offset(display_offset);
        Some((
            offset,
            VerticalNavigation {
                goal_x: cursor_x,
                visual_row: row,
                cursor_x,
                cursor_offset: offset,
                layout_width,
            },
        ))
    }

    /// ctrl-a: AppKit's `moveToBeginningOfParagraph:`. It stops at the start
    /// of the caret's own paragraph and stays there on a repeat.
    fn paragraph_start(&mut self, _: &ParagraphStart, _: &mut Window, cx: &mut Context<Self>) {
        self.move_to(self.hard_line_start(), cx);
    }

    fn paragraph_end(&mut self, _: &ParagraphEnd, _: &mut Window, cx: &mut Context<Self>) {
        self.move_to(self.hard_line_end(), cx);
    }

    fn select_to_paragraph_start(
        &mut self,
        _: &SelectToParagraphStart,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.select_to(self.hard_line_start(), cx);
    }

    fn select_to_paragraph_end(
        &mut self,
        _: &SelectToParagraphEnd,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.select_to(self.hard_line_end(), cx);
    }

    /// alt-up: AppKit's `moveParagraphBackward:`, which steps to the previous
    /// paragraph when the caret already sits at a start.
    fn paragraph_backward(
        &mut self,
        _: &ParagraphBackward,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.move_to(self.paragraph_start_offset(), cx);
    }

    fn paragraph_forward(&mut self, _: &ParagraphForward, _: &mut Window, cx: &mut Context<Self>) {
        self.move_to(self.paragraph_end_offset(), cx);
    }

    fn select_paragraph_backward(
        &mut self,
        _: &SelectParagraphBackward,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.select_to(self.paragraph_start_offset(), cx);
    }

    fn select_paragraph_forward(
        &mut self,
        _: &SelectParagraphForward,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.select_to(self.paragraph_end_offset(), cx);
    }

    /// Start of the newline-delimited paragraph holding the caret, or of the
    /// one before it when the caret already sits at a start — repeating the
    /// chord has to keep moving.
    fn paragraph_start_offset(&self) -> usize {
        let cursor = self.cursor_offset();
        let before = &self.content[..cursor];
        match before.rfind('\n') {
            Some(index) if index + 1 < cursor => index + 1,
            Some(index) => before[..index].rfind('\n').map_or(0, |index| index + 1),
            None => 0,
        }
    }

    /// Start of the newline-delimited line holding the caret, with no
    /// stepping to the previous one: the kill and fallback bound.
    fn hard_line_start(&self) -> usize {
        self.content[..self.cursor_offset()]
            .rfind('\n')
            .map_or(0, |index| index + 1)
    }

    /// End of the newline-delimited line holding the caret, the offset of its
    /// `\n` or the end of the field.
    fn hard_line_end(&self) -> usize {
        let cursor = self.cursor_offset();
        self.content[cursor..]
            .find('\n')
            .map_or(self.content.len(), |index| cursor + index)
    }

    /// End of the paragraph holding the caret, or of the next one when the
    /// caret already sits at an end.
    fn paragraph_end_offset(&self) -> usize {
        let cursor = self.cursor_offset();
        match self.content[cursor..].find('\n') {
            Some(0) => {
                let next = cursor + 1;
                self.content[next..]
                    .find('\n')
                    .map_or(self.content.len(), |index| next + index)
            }
            Some(index) => cursor + index,
            None => self.content.len(),
        }
    }

    fn select_left(&mut self, _: &SelectLeft, _: &mut Window, cx: &mut Context<Self>) {
        self.select_to(self.previous_boundary(self.cursor_offset()), cx);
    }

    fn select_right(&mut self, _: &SelectRight, _: &mut Window, cx: &mut Context<Self>) {
        self.select_to(self.next_boundary(self.cursor_offset()), cx);
    }

    fn select_all(&mut self, _: &SelectAll, _: &mut Window, cx: &mut Context<Self>) {
        self.move_to(0, cx);
        self.select_to(self.content.len(), cx);
    }

    fn home(&mut self, _: &Home, _: &mut Window, cx: &mut Context<Self>) {
        self.move_to(0, cx);
    }

    fn end(&mut self, _: &End, _: &mut Window, cx: &mut Context<Self>) {
        self.move_to(self.content.len(), cx);
    }

    fn move_to_previous_word(
        &mut self,
        _: &MoveToPreviousWord,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let offset = if self.selected_range.is_empty() {
            previous_word_boundary(&self.content, self.cursor_offset())
        } else {
            self.selected_range.start
        };
        self.move_to(offset, cx);
    }

    fn move_to_next_word(&mut self, _: &MoveToNextWord, _: &mut Window, cx: &mut Context<Self>) {
        let offset = if self.selected_range.is_empty() {
            next_word_boundary(&self.content, self.cursor_offset())
        } else {
            self.selected_range.end
        };
        self.move_to(offset, cx);
    }

    fn select_to_start(&mut self, _: &SelectToStart, _: &mut Window, cx: &mut Context<Self>) {
        self.select_to(0, cx);
    }

    fn select_to_end(&mut self, _: &SelectToEnd, _: &mut Window, cx: &mut Context<Self>) {
        self.select_to(self.content.len(), cx);
    }

    fn select_to_previous_word(
        &mut self,
        _: &SelectToPreviousWord,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.select_to(
            previous_word_boundary(&self.content, self.cursor_offset()),
            cx,
        );
    }

    fn select_to_next_word(
        &mut self,
        _: &SelectToNextWord,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.select_to(next_word_boundary(&self.content, self.cursor_offset()), cx);
    }

    fn backspace(&mut self, _: &Backspace, window: &mut Window, cx: &mut Context<Self>) {
        if self.content.is_empty() {
            // Nothing to delete; owners with something staged behind the
            // field (the composer's attachments) listen for this instead.
            cx.emit(InputEvent::BackspaceOnEmpty);
            return;
        }
        if self.selected_range.is_empty() {
            self.select_to(self.previous_boundary(self.cursor_offset()), cx);
        }
        self.replace_text_in_range(None, "", window, cx);
    }

    fn delete(&mut self, _: &Delete, window: &mut Window, cx: &mut Context<Self>) {
        if self.selected_range.is_empty() {
            self.select_to(self.next_boundary(self.cursor_offset()), cx);
        }
        self.replace_text_in_range(None, "", window, cx);
    }

    fn delete_to_line_start(
        &mut self,
        _: &DeleteToLineStart,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.selected_range.is_empty() {
            // Without a trustworthy layout the hard line break is the bound:
            // a stale row must never cost more than the line.
            let offset = self
                .row_edge(false)
                .map_or_else(|| self.hard_line_start(), |(offset, _)| offset);
            self.select_to(offset, cx);
        }
        self.replace_text_in_range(None, "", window, cx);
    }

    fn delete_to_line_end(
        &mut self,
        _: &DeleteToLineEnd,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.selected_range.is_empty() {
            let offset = self
                .row_edge(true)
                .map_or_else(|| self.hard_line_end(), |(offset, _)| offset);
            self.select_to(self.kill_end_taking_the_break(offset), cx);
        }
        self.replace_text_in_range(None, "", window, cx);
    }

    /// ctrl-u: kill to the start of the logical line, readline's
    /// `unix-line-discard`. At the line start there is nothing to take.
    fn delete_to_paragraph_start(
        &mut self,
        _: &DeleteToParagraphStart,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.selected_range.is_empty() {
            self.select_to(self.hard_line_start(), cx);
        }
        self.replace_text_in_range(None, "", window, cx);
    }

    /// ctrl-k: AppKit's `deleteToEndOfParagraph:`, which ignores soft wraps.
    fn delete_to_paragraph_end(
        &mut self,
        _: &DeleteToParagraphEnd,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.selected_range.is_empty() {
            let offset = self.kill_end_taking_the_break(self.hard_line_end());
            self.select_to(offset, cx);
        }
        self.replace_text_in_range(None, "", window, cx);
    }

    /// Standing on the break itself, a forward kill takes it and joins the
    /// next line up, the way readline and NSTextView do.
    fn kill_end_taking_the_break(&self, offset: usize) -> usize {
        let cursor = self.cursor_offset();
        if offset == cursor && self.content[cursor..].starts_with('\n') {
            cursor + 1
        } else {
            offset
        }
    }

    fn delete_to_previous_word(
        &mut self,
        _: &DeleteToPreviousWord,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.selected_range.is_empty() {
            self.select_to(
                previous_word_boundary(&self.content, self.cursor_offset()),
                cx,
            );
        }
        self.replace_text_in_range(None, "", window, cx);
    }

    fn delete_to_next_word(
        &mut self,
        _: &DeleteToNextWord,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.selected_range.is_empty() {
            self.select_to(next_word_boundary(&self.content, self.cursor_offset()), cx);
        }
        self.replace_text_in_range(None, "", window, cx);
    }

    fn enter(&mut self, _: &Enter, window: &mut Window, cx: &mut Context<Self>) {
        if self.mode == FieldMode::MultiLine && !self.submit_on_enter {
            self.replace_text_in_range(None, "\n", window, cx);
            return;
        }
        // The content survives its own submission — a find bar's Enter means
        // "find next", not "send" — and goes out untrimmed because leading or
        // trailing spaces are part of what is searched for. An owner that
        // consumes what it submits (the composer wrapper) trims and clears.
        cx.emit(InputEvent::Submit(self.content.to_string()));
    }

    fn newline(&mut self, _: &Newline, window: &mut Window, cx: &mut Context<Self>) {
        if self.mode == FieldMode::SingleLine {
            // Find bars and picker fields assign Shift+Enter their own meaning.
            cx.propagate();
            return;
        }
        self.replace_text_in_range(None, "\n", window, cx);
    }

    fn clear_field(&mut self, _: &Clear, _: &mut Window, cx: &mut Context<Self>) {
        if !self.clear_on_escape || self.content.is_empty() {
            cx.propagate();
            return;
        }
        self.clear(cx);
    }

    fn submit_steer(&mut self, _: &SubmitSteer, _: &mut Window, cx: &mut Context<Self>) {
        match self.mode {
            // For a one-line field the forceful chord is just Enter.
            FieldMode::SingleLine => {
                cx.emit(InputEvent::Submit(self.content.to_string()));
            }
            // Steering is prompt vocabulary. The field only propagates the
            // action; the composer wrapper claims it from an outer handler.
            FieldMode::MultiLine => cx.propagate(),
        }
    }

    fn paste(&mut self, _: &Paste, window: &mut Window, cx: &mut Context<Self>) {
        let Some(clipboard) = cx.read_from_clipboard() else {
            return;
        };
        if self.accepts_media_paste
            && let Some(entries) = media_paste_entries(&clipboard)
        {
            cx.emit(MediaPaste(entries));
            return;
        }
        let Some(text) = clipboard.text() else {
            return;
        };
        let text = pasted_text_for_mode(self.mode, &text);
        // A paste is its own undo step, never part of the typing around it —
        // the native NSTextView boundary, stricter than Zed's time grouping.
        self.history.seal();
        self.replace_text_in_range(None, &text, window, cx);
        self.history.seal();
    }

    fn copy(&mut self, _: &Copy, _: &mut Window, cx: &mut Context<Self>) {
        if self.password {
            return;
        }
        if self.selected_range.is_empty() {
            // Nothing here to copy. The composer holds focus almost all the
            // time, so propagating lets an outer handler — the transcript's
            // text selection — answer the keystroke instead of swallowing it.
            cx.propagate();
            return;
        }
        cx.write_to_clipboard(ClipboardItem::new_string(self.path_selection()));
    }

    fn cut(&mut self, _: &Cut, window: &mut Window, cx: &mut Context<Self>) {
        if self.password {
            return;
        }
        if !self.selected_range.is_empty() {
            cx.write_to_clipboard(ClipboardItem::new_string(self.path_selection()));
            // Like paste, a cut never coalesces with surrounding deletions.
            self.history.seal();
            self.replace_text_in_range(None, "", window, cx);
            self.history.seal();
        }
    }

    /// Route a splice into the history before it is applied: composition
    /// splices amend the open composition step, everything else records —
    /// and possibly coalesces — normally.
    fn record_edit_history(&mut self, range: &Range<usize>, new_text: &str, composing: bool) {
        let previous = self.accepts_media_paste.then(|| self.path_spans.clone());
        self.move_paths(range, new_text.len());
        if composing {
            self.history.record_composition(
                &self.content,
                range,
                new_text,
                self.selected_range.clone(),
                self.selection_reversed,
                Instant::now(),
            );
        } else {
            self.history.record(
                &self.content,
                range,
                new_text,
                self.selected_range.clone(),
                self.selection_reversed,
                Instant::now(),
            );
        }
        if let Some(paths) = previous
            && let Some(edit) = self.history.undo.last_mut()
        {
            edit.paths.get_or_insert(paths);
        }
    }

    fn undo(&mut self, _: &Undo, _: &mut Window, cx: &mut Context<Self>) {
        // While text is marked the IME owns the field; undoing under an
        // active composition would desync it.
        if self.read_only || self.marked_range.is_some() {
            return;
        }
        if let Some(paths) = self
            .history
            .undo
            .last_mut()
            .and_then(|edit| edit.paths.as_mut())
        {
            std::mem::swap(&mut self.path_spans, paths);
        }
        let Some((content, selection, selection_reversed)) = self.history.undo(&self.content)
        else {
            return;
        };
        self.apply_history_step(content, selection, selection_reversed, cx);
    }

    fn redo(&mut self, _: &Redo, _: &mut Window, cx: &mut Context<Self>) {
        if self.read_only || self.marked_range.is_some() {
            return;
        }
        if let Some(paths) = self
            .history
            .redo
            .last_mut()
            .and_then(|edit| edit.paths.as_mut())
        {
            std::mem::swap(&mut self.path_spans, paths);
        }
        let Some((content, selection, selection_reversed)) = self.history.redo(&self.content)
        else {
            return;
        };
        self.apply_history_step(content, selection, selection_reversed, cx);
    }

    fn apply_history_step(
        &mut self,
        content: String,
        selection: Range<usize>,
        selection_reversed: bool,
        cx: &mut Context<Self>,
    ) {
        self.abandon_prompt_recall();
        self.content = content.into();
        self.semantic_tags.clear();
        self.selected_range = selection;
        self.selection_reversed = selection_reversed;
        self.marked_range = None;
        self.vertical_navigation = None;
        self.refresh_highlight();
        self.set_hovered_path_tag(None, cx);
        self.pause_blink_cursor(cx);
        cx.emit(InputEvent::Edited);
        cx.notify();
    }

    fn on_mouse_down(
        &mut self,
        event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.abandon_prompt_recall();
        self.vertical_navigation = None;
        self.pressed_path_tag_id = None;
        if event.click_count == 1
            && !event.modifiers.shift
            && let Some((layout, over_close)) = self.hit_path_tag(event.position)
        {
            if over_close {
                let source = layout.source;
                self.is_selecting = false;
                self.focus_click_select_all = false;
                self.remove_inline_tag(source, cx);
                return;
            }
            if let path_tags::InlineTagSource::Path(index) = layout.source
                && let Some((_, item)) = self.path_spans.get(index)
                && item.is_image
                && !path_tags::is_pending(item)
            {
                self.pressed_path_tag_id = Some(layout.id.clone());
            }
        }
        self.is_selecting = true;
        self.selection_granularity = SelectionGranularity::Character;
        self.selection_anchor_range = None;
        self.set_hovered_path_tag(None, cx);
        // A plain click that is also the focusing click arms select-all for
        // its release. This handler runs before gpui's focus-on-mouse-down
        // transfer (user listeners dispatch first in the bubble phase), so
        // the pre-click focus is still observable here.
        self.focus_click_select_all = self.select_all_on_focus_click
            && event.click_count == 1
            && !event.modifiers.shift
            && !self.is_visually_focused(window);
        let offset = self.index_for_mouse_position(event.position);

        if event.click_count >= 3 {
            let range = self.click_unit_range(offset, SelectionGranularity::Paragraph);
            self.selected_range = range.clone();
            self.selection_reversed = false;
            self.selection_granularity = SelectionGranularity::Paragraph;
            self.selection_anchor_range = Some(range);
            self.pause_blink_cursor(cx);
            cx.notify();
            return;
        }

        if event.click_count == 2 {
            let range = self.click_unit_range(offset, SelectionGranularity::Word);
            self.selected_range = range.clone();
            self.selection_reversed = false;
            self.selection_granularity = SelectionGranularity::Word;
            self.selection_anchor_range = Some(range);
            self.pause_blink_cursor(cx);
            cx.notify();
            return;
        }

        if event.modifiers.shift {
            self.select_to(offset, cx);
        } else {
            self.move_to(offset, cx);
        }
    }

    fn on_context_mouse_down(
        &mut self,
        _: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        window.focus(&self.focus_handle, cx);
    }

    fn on_mouse_up(&mut self, event: &MouseUpEvent, _: &mut Window, cx: &mut Context<Self>) {
        self.is_selecting = false;
        self.selection_granularity = SelectionGranularity::Character;
        self.selection_anchor_range = None;
        if let Some(pressed_id) = self.pressed_path_tag_id.take()
            && self.selected_range.is_empty()
            && let Some((layout, over_close)) = self.hit_path_tag(event.position)
            && !over_close
            && layout.id == pressed_id
            && let path_tags::InlineTagSource::Path(index) = layout.source
            && let Some((_, item)) = self.path_spans.get(index)
        {
            cx.emit(PathTagOpenEvent(item.clone()));
        }
        if self.focus_click_select_all {
            self.focus_click_select_all = false;
            self.select_all_text(cx);
        }
    }

    fn on_mouse_move(&mut self, event: &MouseMoveEvent, _: &mut Window, cx: &mut Context<Self>) {
        if self.is_selecting {
            let offset = self.index_for_mouse_position(event.position);
            self.drag_select_to(offset, cx);
            // Growing a real drag-selection turns the focusing click into a
            // range selection; releasing must keep it.
            if !self.selected_range.is_empty() {
                self.focus_click_select_all = false;
                self.pressed_path_tag_id = None;
            }
        }
    }

    fn click_unit_range(&self, offset: usize, granularity: SelectionGranularity) -> Range<usize> {
        if self.password {
            return 0..self.content.len();
        }
        match granularity {
            SelectionGranularity::Character => {
                let offset = self.path_boundary(offset, offset > self.cursor_offset());
                offset..offset
            }
            SelectionGranularity::Word => self.path_range(word_range_at(&self.content, offset)),
            SelectionGranularity::Paragraph => {
                self.path_range(paragraph_range_at(&self.content, offset))
            }
        }
    }

    fn drag_select_to(&mut self, offset: usize, cx: &mut Context<Self>) {
        if self.selection_granularity == SelectionGranularity::Character {
            self.select_to(offset, cx);
            return;
        }
        self.abandon_prompt_recall();
        self.vertical_navigation = None;
        let anchor = self
            .selection_anchor_range
            .clone()
            .unwrap_or(offset..offset);
        let head = self.click_unit_range(offset, self.selection_granularity);
        if head.start < anchor.start {
            self.selected_range = head.start..anchor.end;
            self.selection_reversed = true;
        } else if head.end > anchor.end {
            self.selected_range = anchor.start..head.end;
            self.selection_reversed = false;
        } else {
            self.selected_range = anchor;
            self.selection_reversed = false;
        }
        self.pause_blink_cursor(cx);
        cx.notify();
    }

    fn move_to(&mut self, offset: usize, cx: &mut Context<Self>) {
        let offset = self.path_boundary(offset, offset > self.cursor_offset());
        self.abandon_prompt_recall();
        self.selected_range = offset..offset;
        self.selection_reversed = false;
        self.vertical_navigation = None;
        self.pause_blink_cursor(cx);
        cx.notify();
    }

    fn cursor_offset(&self) -> usize {
        if self.selection_reversed {
            self.selected_range.start
        } else {
            self.selected_range.end
        }
    }

    fn index_for_mouse_position(&self, position: Point<Pixels>) -> usize {
        if self.content.is_empty() {
            return 0;
        }
        let Some(layout) = self.last_layout.as_ref() else {
            return 0;
        };
        self.content_offset(
            layout
                .index_for_position(position)
                .unwrap_or_else(|index| index),
        )
    }

    fn select_to(&mut self, offset: usize, cx: &mut Context<Self>) {
        self.abandon_prompt_recall();
        self.vertical_navigation = None;
        self.extend_selection_to(offset);
        self.pause_blink_cursor(cx);
        cx.notify();
    }

    /// Move the selection's live end to `offset`, keeping the soft-wrap
    /// affinity for callers that track a row themselves.
    fn extend_selection_to(&mut self, offset: usize) {
        let offset = self.path_boundary(offset, offset > self.cursor_offset());
        if self.selection_reversed {
            self.selected_range.start = offset;
        } else {
            self.selected_range.end = offset;
        }
        if self.selected_range.end < self.selected_range.start {
            self.selection_reversed = !self.selection_reversed;
            self.selected_range = self.selected_range.end..self.selected_range.start;
        }
    }

    fn offset_from_utf16(&self, offset: usize) -> usize {
        let mut utf8_offset = 0;
        let mut utf16_count = 0;
        for character in self.content.chars() {
            if utf16_count >= offset {
                break;
            }
            utf16_count += character.len_utf16();
            utf8_offset += character.len_utf8();
        }
        utf8_offset
    }

    fn offset_to_utf16(&self, offset: usize) -> usize {
        let mut utf16_offset = 0;
        let mut utf8_count = 0;
        for character in self.content.chars() {
            if utf8_count >= offset {
                break;
            }
            utf8_count += character.len_utf8();
            utf16_offset += character.len_utf16();
        }
        utf16_offset
    }

    fn range_to_utf16(&self, range: &Range<usize>) -> Range<usize> {
        self.offset_to_utf16(range.start)..self.offset_to_utf16(range.end)
    }

    fn range_from_utf16(&self, range: &Range<usize>) -> Range<usize> {
        self.offset_from_utf16(range.start)..self.offset_from_utf16(range.end)
    }

    /// Resolves a range whose endpoints count UTF-16 units from `base`, the
    /// form macOS uses for everything relative to the marked text. The offsets
    /// have to be added in UTF-16 before the conversion; converting first and
    /// adding to `base` overshoots once anything multi-byte precedes it.
    fn range_from_relative_utf16(&self, base: usize, range: &Range<usize>) -> Range<usize> {
        let base_utf16 = self.offset_to_utf16(base);
        self.range_from_utf16(&(base_utf16 + range.start..base_utf16 + range.end))
    }

    fn previous_boundary(&self, offset: usize) -> usize {
        self.content
            .grapheme_indices(true)
            .rev()
            .find_map(|(index, _)| (index < offset).then_some(index))
            .unwrap_or(0)
    }

    fn next_boundary(&self, offset: usize) -> usize {
        self.content
            .grapheme_indices(true)
            .find_map(|(index, _)| (index > offset).then_some(index))
            .unwrap_or(self.content.len())
    }
}

fn previous_word_boundary(content: &str, offset: usize) -> usize {
    content[..offset]
        .split_word_bound_indices()
        .rev()
        .find(|(_, segment)| !segment.chars().all(char::is_whitespace))
        .map(|(index, _)| index)
        .unwrap_or(0)
}

fn next_word_boundary(content: &str, offset: usize) -> usize {
    content[offset..]
        .split_word_bound_indices()
        .find(|(_, segment)| !segment.chars().all(char::is_whitespace))
        .map(|(index, segment)| offset + index + segment.len())
        .unwrap_or(content.len())
}

impl EventEmitter<InputEvent> for TextInput {}
impl EventEmitter<MediaPaste> for TextInput {}
impl EventEmitter<PathTagHoverEvent> for TextInput {}
impl EventEmitter<PathTagOpenEvent> for TextInput {}

impl EntityInputHandler for TextInput {
    fn text_for_range(
        &mut self,
        range_utf16: Range<usize>,
        actual_range: &mut Option<Range<usize>>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<String> {
        let range = self.range_from_utf16(&range_utf16);
        actual_range.replace(self.range_to_utf16(&range));
        Some(if self.password {
            "•".repeat(self.content[range].encode_utf16().count())
        } else {
            self.content[range].to_string()
        })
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

    fn unmark_text(&mut self, _: &mut Window, _: &mut Context<Self>) {
        self.marked_range = None;
        self.history.finalize_composition();
    }

    fn replace_text_in_range(
        &mut self,
        range_utf16: Option<Range<usize>>,
        new_text: &str,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.abandon_prompt_recall();
        if self.read_only {
            return;
        }
        // While text is marked, macOS reports replacement ranges relative to
        // the marked text, so the marked span itself is the commit target —
        // Zed's reading of the protocol. Absolute ranges only arrive outside
        // composition (e.g. the Accessibility Keyboard's completions).
        let composing = self.marked_range.is_some();
        let range = self.marked_range.clone().unwrap_or_else(|| {
            range_utf16
                .as_ref()
                .map(|range| self.range_from_utf16(range))
                .unwrap_or(self.selected_range.clone())
        });
        let range = self.path_range(range);
        self.record_edit_history(&range, new_text, composing);
        let previous = self.content.clone();
        self.content =
            (self.content[..range.start].to_owned() + new_text + &self.content[range.end..]).into();
        let offset = range.start + new_text.len();
        self.selected_range = offset..offset;
        self.marked_range = None;
        self.vertical_navigation = None;
        if composing {
            self.history.finalize_composition();
        }
        self.refresh_highlight();
        if self.hovered_path_tag.is_some() {
            self.set_hovered_path_tag(None, cx);
        }
        self.pause_blink_cursor(cx);
        if previous != self.content {
            cx.emit(InputEvent::Edited);
        }
        cx.notify();
    }

    fn replace_and_mark_text_in_range(
        &mut self,
        range_utf16: Option<Range<usize>>,
        new_text: &str,
        new_selected_range_utf16: Option<Range<usize>>,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.abandon_prompt_recall();
        if self.read_only {
            return;
        }
        // A range arriving while text is marked is relative to the marked
        // text, and clipped to it the way Zed clips; only without marked
        // text is it absolute.
        let range = match (range_utf16.as_ref(), self.marked_range.as_ref()) {
            (Some(range_utf16), Some(marked)) => {
                let absolute = self.range_from_relative_utf16(marked.start, range_utf16);
                absolute.start.clamp(marked.start, marked.end)
                    ..absolute.end.clamp(marked.start, marked.end)
            }
            (Some(range_utf16), None) => self.range_from_utf16(range_utf16),
            (None, Some(marked)) => marked.clone(),
            (None, None) => self.selected_range.clone(),
        };
        let range = self.path_range(range);
        self.record_edit_history(&range, new_text, true);
        let previous = self.content.clone();
        self.content =
            (self.content[..range.start].to_owned() + new_text + &self.content[range.end..]).into();
        self.marked_range =
            (!new_text.is_empty()).then_some(range.start..range.start + new_text.len());
        // Empty composition text is a cancel; close its undo step so a
        // netted-out composition leaves no trace.
        if self.marked_range.is_none() {
            self.history.finalize_composition();
        }
        // The composition's selection is also relative to the marked text,
        // which now starts at `range.start`.
        self.selected_range = new_selected_range_utf16
            .as_ref()
            .map(|new_range| self.range_from_relative_utf16(range.start, new_range))
            .unwrap_or_else(|| {
                let offset = range.start + new_text.len();
                offset..offset
            });
        self.vertical_navigation = None;
        self.pause_blink_cursor(cx);
        if previous != self.content {
            cx.emit(InputEvent::Edited);
        }
        cx.notify();
    }

    fn bounds_for_range(
        &mut self,
        range_utf16: Range<usize>,
        bounds: Bounds<Pixels>,
        window: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<Bounds<Pixels>> {
        let range = self.range_from_utf16(&range_utf16);
        let start_index = self.display_offset(range.start);
        let end_index = self.display_offset(range.end);

        let fallback_line_height = self
            .last_layout_metrics
            .as_ref()
            .map(|metrics| metrics.line_height)
            .or_else(|| self.last_layout.as_ref().map(TextLayout::line_height))
            .unwrap_or_else(|| window.line_height());

        let (start, end, line_height) = match (&self.last_layout, &self.last_layout_metrics) {
            (Some(layout), Some(metrics))
                if !metrics.is_placeholder && metrics.content == self.content =>
            {
                let max_index = layout.len();
                let start = layout
                    .position_for_index(start_index.min(max_index))
                    .unwrap_or(metrics.text_origin);
                let end = layout
                    .position_for_index(end_index.min(max_index))
                    .unwrap_or(start);
                (start, end, metrics.line_height)
            }
            (_, Some(metrics)) => {
                if self.content.is_empty() {
                    (bounds.origin, bounds.origin, metrics.line_height)
                } else {
                    let origin = if metrics.is_placeholder {
                        bounds.origin
                    } else {
                        metrics.text_origin
                    };
                    let display_text = self.display_text();
                    let run = TextRun {
                        len: display_text.len(),
                        font: metrics.font.clone(),
                        color: gpui::transparent_black(),
                        background_color: None,
                        underline: None,
                        strikethrough: None,
                    };
                    if let Ok(lines) = window.text_system().shape_text(
                        display_text,
                        metrics.font_size,
                        &[run],
                        metrics.wrap_width,
                        None,
                    ) {
                        let start = position_in_wrapped_lines(
                            &lines,
                            origin,
                            metrics.line_height,
                            start_index,
                        );
                        let end = position_in_wrapped_lines(
                            &lines,
                            origin,
                            metrics.line_height,
                            end_index,
                        );
                        (start, end, metrics.line_height)
                    } else if let Some(layout) = self.last_layout.as_ref()
                        && !metrics.is_placeholder
                    {
                        let max_index = layout.len();
                        let start = layout
                            .position_for_index(start_index.min(max_index))
                            .unwrap_or(origin);
                        let end = layout
                            .position_for_index(end_index.min(max_index))
                            .unwrap_or(start);
                        (start, end, metrics.line_height)
                    } else {
                        (origin, origin, metrics.line_height)
                    }
                }
            }
            _ => (bounds.origin, bounds.origin, fallback_line_height),
        };

        let clamp_single_line = |p: Point<Pixels>| {
            if self.mode == FieldMode::SingleLine {
                point(p.x.clamp(bounds.left(), bounds.right()), p.y)
            } else {
                p
            }
        };
        let start = clamp_single_line(start);
        let end = clamp_single_line(end);

        if start.y == end.y {
            Some(Bounds::from_corners(
                start,
                point(end.x, end.y + line_height),
            ))
        } else {
            Some(Bounds::from_corners(
                point(bounds.left(), start.y),
                point(bounds.right(), end.y + line_height),
            ))
        }
    }

    fn character_index_for_point(
        &mut self,
        point: Point<Pixels>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<usize> {
        let layout = self.last_layout.as_ref()?;
        let utf8_index = self.content_offset(
            layout
                .index_for_position(point)
                .unwrap_or_else(|index| index),
        );
        Some(self.offset_to_utf16(utf8_index))
    }
}

fn position_in_wrapped_lines(
    lines: &[WrappedLine],
    origin: Point<Pixels>,
    line_height: Pixels,
    index: usize,
) -> Point<Pixels> {
    let mut line_origin = origin;
    let mut line_start_ix = 0;

    for line in lines {
        let line_end_ix = line_start_ix + line.len();
        if index <= line_end_ix {
            let ix_within_line = index.saturating_sub(line_start_ix);
            return line
                .position_for_index(ix_within_line, line_height)
                .map_or(line_origin, |offset| line_origin + offset);
        }
        line_origin.y += line.size(line_height).height;
        line_start_ix = line_end_ix + 1;
    }

    if let Some(last) = lines.last() {
        let last_height = last.size(line_height).height;
        let last_origin = point(line_origin.x, line_origin.y - last_height);
        if let Some(offset) = last.position_for_index(last.len(), line_height) {
            return last_origin + offset;
        }
    }

    origin
}

/// One viewport of scroll, or `None` when the field cannot move that way.
/// `max_offset` is the positive distance the content extends past the
/// viewport; the offset itself is zero at the top and negative below that.
fn page_scroll_y(
    current: Pixels,
    viewport: Pixels,
    max_offset: Pixels,
    down: bool,
) -> Option<Pixels> {
    if viewport <= px(0.) || max_offset <= px(0.) {
        return None;
    }
    let delta = if down { -viewport } else { viewport };
    let next = (current + delta).clamp(-max_offset, px(0.));
    if (next - current).abs() <= px(0.5) {
        None
    } else {
        Some(next)
    }
}

fn visual_row_count(layout: &TextLayout) -> usize {
    layout
        .line_layouts()
        .iter()
        .map(|line| line.wrap_boundaries().len() + 1)
        .sum()
}

/// Resolve the closest caret offset on one rendered row for a desired x.
/// GPUI's whole-text `position_for_index` intentionally gives a soft-wrap
/// boundary to the preceding row, so this works against the concrete wrapped
/// row and returns its unambiguous caret x as well as the byte offset.
fn visual_row_offset_for_x(
    layout: &TextLayout,
    visual_row: usize,
    goal_x: Pixels,
) -> Option<(usize, Pixels)> {
    let line_height = layout.line_height();
    let mut first_visual_row = 0;
    let mut first_byte = 0;

    for line in layout.line_layouts() {
        let line_row_count = line.wrap_boundaries().len() + 1;
        if visual_row < first_visual_row + line_row_count {
            let row_in_line = visual_row - first_visual_row;
            let local_offset = line
                .closest_index_for_position(
                    point(goal_x, line_height * (row_in_line as f32 + 0.5)),
                    line_height,
                )
                .unwrap_or_else(|offset| offset);
            let row_start = row_in_line
                .checked_sub(1)
                .and_then(|boundary_index| line.wrap_boundaries().get(boundary_index))
                .map(|boundary| {
                    line.unwrapped_layout.runs[boundary.run_ix].glyphs[boundary.glyph_ix].index
                })
                .unwrap_or(0);
            let cursor_x = line.unwrapped_layout.x_for_index(local_offset)
                - line.unwrapped_layout.x_for_index(row_start);
            return Some((first_byte + local_offset, cursor_x));
        }
        first_visual_row += line_row_count;
        // TextLayout separates its newline-delimited shaped lines by the one
        // source byte occupied by `\n`.
        first_byte += line.len() + 1;
    }
    None
}

fn cursor_should_be_visible(
    window_active: bool,
    input_focused: bool,
    context_menu_preserves_focus: bool,
    blink_visible: bool,
) -> bool {
    window_active && (context_menu_preserves_focus || (input_focused && blink_visible))
}

/// Horizontal scroll for a focused single-line field, reconciled every frame
/// against the selection the way Zed's `autoscroll_horizontally` resolves an
/// autoscroll request. `start_x`/`head_x`/`end_x` are text-relative pixel
/// positions of the selection edges (all equal for a caret), `em` is one
/// character advance of lookahead kept past the caret, and `previous` is last
/// frame's scroll, moved as little as possible:
/// - a caret, or a selection that fits, is revealed whole plus the lookahead;
/// - a partial selection too wide to fit follows its head, the way a native
///   field tracks shift+End;
/// - a whole-content selection holds still — native `selectAll` never moves
///   the view, which keeps the focus shortcut on the address bar showing the host.
fn single_line_scroll(
    previous: Pixels,
    viewport: Pixels,
    em: Pixels,
    text_width: Pixels,
    (start_x, head_x, end_x): (Pixels, Pixels, Pixels),
    whole_content_selected: bool,
) -> Pixels {
    let max_scroll = (text_width + em - viewport).max(px(0.));
    let scroll = previous.min(max_scroll).max(px(0.));
    let (target_left, target_right) = if end_x - start_x + em <= viewport {
        (start_x, end_x + em)
    } else if whole_content_selected {
        return scroll;
    } else {
        (head_x, head_x + em)
    };
    if target_left < scroll {
        target_left
    } else if target_right > scroll + viewport {
        target_right - viewport
    } else {
        scroll
    }
}

/// Vertical analogue of [`single_line_scroll`] for a composer-mode field
/// capped at [`AUTO_HEIGHT_MAX`]: scroll the viewport the minimum needed
/// to keep the caret inside it. `caret_top` is the caret's window position in
/// this frame's already-scrolled layout, and the container consumed this
/// frame's offset before prepainting children, so a correction lands on the
/// next frame — which this requests.
fn follow_caret(
    caret_top: Point<Pixels>,
    line_height: Pixels,
    scroll_handle: &ScrollHandle,
    window: &mut Window,
) {
    let viewport = scroll_handle.bounds();
    if viewport.size.height <= px(0.) {
        return;
    }
    let offset = scroll_handle.offset();
    let mut y = offset.y;
    let caret_bottom = caret_top.y + line_height;
    if caret_bottom > viewport.bottom() {
        y -= caret_bottom - viewport.bottom();
    } else if caret_top.y < viewport.top() {
        y += viewport.top() - caret_top.y;
    }
    let y = y.clamp(-scroll_handle.max_offset().y, px(0.));
    if (y - offset.y).abs() > px(0.5) {
        scroll_handle.set_offset(point(offset.x, y));
        window.request_animation_frame();
    }
}

struct InputElement {
    input: Entity<TextInput>,
}

impl InputElement {
    /// For a single-line field, the bounds the text is actually laid out
    /// at: the unwrapped line anchored `scroll_offset` left of the
    /// clipped viewport so the caret stays in view. `None` for wrapping
    /// fields, which lay out at their element bounds. Also reconciles the
    /// scroll for this frame, so the caller must prepaint at the returned
    /// bounds for index↔position math to agree with what is painted.
    fn single_line_text_bounds(
        &self,
        bounds: Bounds<Pixels>,
        layout_state: &mut InputLayoutState,
        window: &mut Window,
        cx: &mut App,
    ) -> Option<Bounds<Pixels>> {
        let (focused, selection, whole_content_selected, previous_scroll) = {
            let input = self.input.read(cx);
            if input.mode != FieldMode::SingleLine {
                return None;
            }
            (
                input.is_visually_focused(window),
                (
                    input.display_offset(input.selected_range.start),
                    input.display_offset(input.cursor_offset()),
                    input.display_offset(input.selected_range.end),
                ),
                !input.content.is_empty() && input.selected_range == (0..input.content.len()),
                input.scroll_offset,
            )
        };
        // Anchor the line at the natural origin first so index → position
        // can measure it; the definitive prepaint happens at the scrolled
        // origin returned from here.
        layout_state.text.prepaint(
            None,
            None,
            bounds,
            &mut layout_state.text_layout_state,
            window,
            cx,
        );
        let layout = layout_state.text.layout().clone();
        let x_for_index = |index: usize| {
            layout
                .position_for_index(index)
                .map_or(px(0.), |position| position.x - bounds.origin.x)
        };
        let text_width = x_for_index(layout.len());
        let scroll = if focused {
            let style = window.text_style();
            let font_id = window.text_system().resolve_font(&style.font());
            let font_size = style.font_size.to_pixels(window.rem_size());
            let em = window
                .text_system()
                .em_advance(font_id, font_size)
                .unwrap_or(px(8.));
            single_line_scroll(
                previous_scroll,
                bounds.size.width,
                em,
                text_width,
                (
                    x_for_index(selection.0),
                    x_for_index(selection.1),
                    x_for_index(selection.2),
                ),
                whole_content_selected,
            )
        } else {
            px(0.)
        };
        self.input
            .update(cx, |input, _| input.scroll_offset = scroll);
        Some(Bounds::new(
            point(bounds.origin.x - scroll, bounds.origin.y),
            size(bounds.size.width.max(text_width), bounds.size.height),
        ))
    }
}

struct InputLayoutState {
    text: StyledText,
    text_layout_state: (),
    content: SharedString,
    is_placeholder: bool,
    font: Font,
    font_size: Pixels,
}

struct PrepaintState {
    cursor: Option<PaintQuad>,
}

/// Find-match washes layered into [`input_text_runs`]: every match gets
/// `match_color`, and the one navigation is on gets `active_color`, which also
/// wins over the selection wash so the current match keeps its identity while
/// selected — the way a find widget conventionally paints it.
struct SearchPaint<'a> {
    matches: &'a [Range<usize>],
    active: Option<&'a Range<usize>>,
    match_color: Hsla,
    active_color: Hsla,
}

impl SearchPaint<'static> {
    fn none() -> Self {
        Self {
            matches: &[],
            active: None,
            match_color: gpui::transparent_black(),
            active_color: gpui::transparent_black(),
        }
    }
}

#[cfg(test)]
#[allow(clippy::too_many_arguments)]
fn input_text_runs(
    display_len: usize,
    base_run: TextRun,
    selected_range: Option<&Range<usize>>,
    marked_range: Option<&Range<usize>>,
    selection_color: Hsla,
    highlight: &[(Range<usize>, TokenClass)],
    token_color: impl Fn(TokenClass) -> Hsla,
    search: SearchPaint,
) -> Vec<TextRun> {
    input_text_runs_with_tags(
        display_len,
        base_run,
        selected_range,
        marked_range,
        selection_color,
        highlight,
        token_color,
        search,
        &[],
    )
}

#[allow(clippy::too_many_arguments)]
fn input_text_runs_with_tags(
    display_len: usize,
    base_run: TextRun,
    selected_range: Option<&Range<usize>>,
    marked_range: Option<&Range<usize>>,
    selection_color: Hsla,
    highlight: &[(Range<usize>, TokenClass)],
    token_color: impl Fn(TokenClass) -> Hsla,
    search: SearchPaint,
    tag_colors: &[(Range<usize>, Hsla)],
) -> Vec<TextRun> {
    let mut boundaries = vec![0, display_len];
    for range in [selected_range, marked_range].into_iter().flatten() {
        boundaries.push(range.start.min(display_len));
        boundaries.push(range.end.min(display_len));
    }
    for (range, _) in highlight {
        boundaries.push(range.start.min(display_len));
        boundaries.push(range.end.min(display_len));
    }
    for (range, _) in tag_colors {
        boundaries.push(range.start.min(display_len));
        boundaries.push(range.end.min(display_len));
    }
    for range in search.matches {
        boundaries.push(range.start.min(display_len));
        boundaries.push(range.end.min(display_len));
    }
    boundaries.sort_unstable();
    boundaries.dedup();

    // Token and match lists are sorted and non-overlapping, and every one of
    // their edges is a boundary, so each window has exactly one candidate —
    // found by binary search, keeping this linear-ish in the token count
    // rather than quadratic.
    let covering_match = |start: usize, end: usize| -> bool {
        let index = search.matches.partition_point(|range| range.end <= start);
        search
            .matches
            .get(index)
            .is_some_and(|range| range.start <= start && range.end >= end)
    };

    boundaries
        .windows(2)
        .filter_map(|boundary| {
            let start = boundary[0];
            let end = boundary[1];
            let tag_color = tag_colors.get(
                tag_colors.partition_point(|(range, _)| range.end <= start),
            ).filter(|(range, _)| range.start <= start && range.end >= end)
            .map(|(_, color)| *color);
            let token_index = highlight.partition_point(|(range, _)| range.end <= start);
            let color = tag_color.unwrap_or_else(|| {
                highlight
                    .get(token_index)
                    .filter(|(range, _)| range.start <= start && range.end >= end)
                    .map_or(base_run.color, |(_, class)| token_color(*class))
            });
            let background_color = if search
                .active
                .is_some_and(|range| range.start <= start && range.end >= end)
            {
                Some(search.active_color)
            } else if selected_range.is_some_and(|range| range.start < end && range.end > start) {
                Some(selection_color)
            } else if covering_match(start, end) {
                Some(search.match_color)
            } else {
                None
            };
            (start < end).then(|| TextRun {
                len: end - start,
                color,
                background_color,
                underline: marked_range
                    .filter(|range| range.start < end && range.end > start)
                    .map(|_| UnderlineStyle {
                        color: Some(base_run.color),
                        thickness: px(1.0),
                        wavy: false,
                    }),
                ..base_run.clone()
            })
        })
        .collect()
}

impl Element for InputElement {
    type RequestLayoutState = InputLayoutState;
    type PrepaintState = PrepaintState;

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static core::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        id: Option<&GlobalElementId>,
        inspector_id: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        let input = self.input.read(cx);
        let content = input.content.clone();
        let content_snapshot = content.clone();
        let style = window.text_style();
        let font = style.font();
        let font_size = style.font_size.to_pixels(window.rem_size());
        let theme = Theme::current(cx);
        let content_is_empty = content.is_empty();
        let display_range =
            |r: &Range<usize>| input.display_offset(r.start)..input.display_offset(r.end);
        let selected = display_range(&input.selected_range);
        let marked = input.marked_range.as_ref().map(display_range);
        let (display_text, text_color, selected_range, marked_range) = if content_is_empty {
            (input.placeholder.clone(), theme.text_ghost, None, None)
        } else {
            (
                input.display_text(),
                style.color,
                Some(&selected),
                marked.as_ref(),
            )
        };
        let base_run = TextRun {
            len: display_text.len(),
            font: font.clone(),
            color: text_color,
            background_color: None,
            underline: None,
            strikethrough: None,
        };
        let palette = crate::md::render::Palette::from_theme(&theme);
        let search = if content_is_empty {
            SearchPaint::none()
        } else {
            SearchPaint {
                matches: &input.search_matches,
                active: input
                    .active_search_match
                    .and_then(|index| input.search_matches.get(index)),
                match_color: theme.warning.opacity(0.22),
                active_color: theme.warning.opacity(0.5),
            }
        };
        let mut tag_colors = Vec::new();
        if !content_is_empty && !input.password && input.has_inline_tags() {
            for (span, item) in &input.path_spans {
                let disp = display_range(span);
                let palette = theme.tag_palette(path_tags::attachment_tone(item));
                tag_colors.push((disp, palette.text));
            }
            for tag in &input.semantic_tags {
                let disp = display_range(&tag.range);
                let palette = theme.tag_palette(tag.tone);
                tag_colors.push((disp, palette.text));
            }
            tag_colors.sort_by_key(|(range, _)| range.start);
        }
        let runs = input_text_runs_with_tags(
            display_text.len(),
            base_run,
            selected_range,
            marked_range,
            theme.inverse.opacity(0.18),
            if content_is_empty {
                &[]
            } else {
                &input.highlight
            },
            |class| palette.token(class),
            search,
            &tag_colors,
        );
        let mut text = StyledText::new(display_text).with_runs(runs);
        let (layout_id, text_layout_state) = text.request_layout(id, inspector_id, window, cx);
        (
            layout_id,
            InputLayoutState {
                text,
                text_layout_state,
                content: content_snapshot,
                is_placeholder: content_is_empty,
                font,
                font_size,
            },
        )
    }

    fn prepaint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        layout_state: &mut Self::RequestLayoutState,
        window: &mut Window,
        cx: &mut App,
    ) -> Self::PrepaintState {
        let text_bounds = self
            .single_line_text_bounds(bounds, layout_state, window, cx)
            .unwrap_or(bounds);
        layout_state.text.prepaint(
            None,
            None,
            text_bounds,
            &mut layout_state.text_layout_state,
            window,
            cx,
        );
        let theme = Theme::current(cx);
        let layout = layout_state.text.layout().clone();
        let (cursor_position, cursor, follow) = {
            let input = self.input.read(cx);
            let cursor = input.cursor_offset();
            let cursor_visible = cursor_should_be_visible(
                window.is_window_active(),
                input.focus_handle.is_focused(window),
                input.context_menu_preserves_visual_focus(),
                input.blink_cursor.read(cx).visible(),
            );
            // The caret's position feeds both its painted quad and the capped
            // viewport's follow below, so resolve it regardless of blink
            // phase or selection.
            let cursor_position = input
                .vertical_navigation
                .filter(|navigation| {
                    navigation.cursor_offset == cursor
                        && navigation.layout_width == layout.bounds().size.width
                })
                .map(|navigation| {
                    point(
                        layout.bounds().left() + navigation.cursor_x,
                        layout.bounds().top() + layout.line_height() * navigation.visual_row as f32,
                    )
                })
                .or_else(|| layout.position_for_index(input.display_offset(cursor)));
            let quad = (input.selected_range.is_empty() && cursor_visible)
                .then_some(cursor_position)
                .flatten()
                .map(|cursor_position| {
                    fill(
                        Bounds::new(cursor_position, size(px(1.5), layout.line_height())),
                        theme.accent,
                    )
                });
            let follow = input.auto_height.then(|| {
                (
                    (cursor, input.content.len(), layout.bounds().size.width),
                    input.caret_reconciled,
                    input.scroll_handle.clone(),
                )
            });
            (cursor_position, quad, follow)
        };
        if let Some((follow_state, reconciled, scroll_handle)) = follow
            && reconciled != Some(follow_state)
        {
            if let Some(position) = cursor_position {
                follow_caret(position, layout.line_height(), &scroll_handle, window);
            }
            self.input
                .update(cx, |input, _| input.caret_reconciled = Some(follow_state));
        }
        PrepaintState { cursor }
    }

    fn paint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        layout_state: &mut Self::RequestLayoutState,
        prepaint: &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut App,
    ) {
        let (focus_handle, visually_focused, inline_tags_snapshot, hovered_tag) = {
            let input = self.input.read(cx);
            let mut tags = Vec::new();
            if !input.password && input.has_inline_tags() {
                for (index, (span, item)) in input.path_spans.iter().enumerate() {
                    let disp = input.display_offset(span.start)..input.display_offset(span.end);
                    let id = item
                        .tag
                        .as_ref()
                        .map(|tag| tag.id.clone())
                        .unwrap_or_else(|| format!("path-{index}-{}", span.start));
                    tags.push((
                        path_tags::InlineTagSource::Path(index),
                        id,
                        disp,
                        path_tags::attachment_tone(item),
                        path_tags::tag_icon(item),
                    ));
                }
                for (index, tag) in input.semantic_tags.iter().enumerate() {
                    let disp =
                        input.display_offset(tag.range.start)..input.display_offset(tag.range.end);
                    tags.push((
                        path_tags::InlineTagSource::Semantic(index),
                        tag.id.clone(),
                        disp,
                        tag.tone,
                        tag.icon,
                    ));
                }
                tags.sort_by_key(|(_, _, disp, _, _)| disp.start);
            }
            (
                input.focus_handle.clone(),
                input.is_visually_focused(window),
                tags,
                input.hovered_path_tag.clone(),
            )
        };
        window.handle_input(
            &focus_handle,
            ElementInputHandler::new(bounds, self.input.clone()),
            cx,
        );
        // Element-level mouse listeners are hitbox-gated, so a drag that
        // leaves the field would freeze the selection at the border. Track
        // the drag window-level instead — like a native text view, the
        // selection keeps extending outside the bounds because
        // index_for_mouse_position clamps an outside point to the nearest
        // line edge (above maps to the start, below to the end).
        window.on_mouse_event({
            let input = self.input.clone();
            move |event: &MouseMoveEvent, phase, window, cx| {
                if phase != DispatchPhase::Bubble {
                    return;
                }
                let (selecting, track_hover) = {
                    let state = input.read(cx);
                    (
                        state.is_selecting,
                        state.has_inline_tags() || state.hovered_path_tag.is_some(),
                    )
                };
                if selecting {
                    input.update(cx, |input, cx| input.on_mouse_move(event, window, cx));
                } else if track_hover {
                    input.update(cx, |input, cx| {
                        input.update_path_tag_hover(event.position, cx)
                    });
                }
            }
        });
        if !inline_tags_snapshot.is_empty() || hovered_tag.is_some() {
            window.on_mouse_event({
                let input = self.input.clone();
                move |_: &MouseExitEvent, phase, _, cx| {
                    if phase == DispatchPhase::Bubble && input.read(cx).hovered_path_tag.is_some() {
                        input.update(cx, |input, cx| input.set_hovered_path_tag(None, cx));
                    }
                }
            });
        }
        let text_layout = layout_state.text.layout().clone();
        let theme = Theme::current(cx);
        let mut tag_layouts = Vec::with_capacity(inline_tags_snapshot.len());
        if !inline_tags_snapshot.is_empty() {
            for (source, id, disp, tone, icon_path) in &inline_tags_snapshot {
                let rects = path_tags::pill_rects(&text_layout, disp.clone());
                if rects.is_empty() {
                    continue;
                }
                let close_bounds = path_tags::close_button_bounds(*rects.last().unwrap());
                let is_hovered = hovered_tag.as_ref().is_some_and(|tag| tag.id == *id);
                let palette = theme.tag_palette(*tone);
                let bg = if is_hovered {
                    palette.bg_hover
                } else {
                    palette.bg
                };
                let border = if is_hovered {
                    palette.border_hover
                } else {
                    palette.border
                };
                for &rect in &rects {
                    window.paint_quad(quad(
                        rect,
                        px(5.0),
                        bg,
                        px(1.0),
                        border,
                        BorderStyle::Solid,
                    ));
                }
                tag_layouts.push(path_tags::PathTagLayout {
                    source: *source,
                    id: id.clone(),
                    tone: *tone,
                    icon: icon_path,
                    rects,
                    close_bounds,
                });
            }
        }
        layout_state.text.paint(
            None,
            None,
            bounds,
            &mut layout_state.text_layout_state,
            &mut (),
            window,
            cx,
        );
        if !tag_layouts.is_empty() {
            let icon_size = px(11.5);
            let close_icon_size = px(8.5);
            for layout in &tag_layouts {
                let is_hovered = hovered_tag.as_ref().is_some_and(|tag| tag.id == layout.id);
                let over_close =
                    is_hovered && hovered_tag.as_ref().is_some_and(|tag| tag.over_close);
                let palette = theme.tag_palette(layout.tone);
                if let Some(&first) = layout.rects.first() {
                    let icon_bounds = Bounds::new(
                        point(
                            first.left() + px(5.5),
                            first.top() + (first.size.height - icon_size) * 0.5,
                        ),
                        size(icon_size, icon_size),
                    );
                    let _ = window.paint_svg(
                        icon_bounds,
                        SharedString::new_static(layout.icon),
                        None,
                        TransformationMatrix::unit(),
                        palette.icon,
                        cx,
                    );
                }
                if over_close {
                    window.paint_quad(quad(
                        layout.close_bounds,
                        px(crate::ui::tokens::radius::XS),
                        palette.close_hover_bg,
                        px(0.0),
                        gpui::transparent_black(),
                        BorderStyle::Solid,
                    ));
                }
                let close_svg_bounds = Bounds::new(
                    point(
                        layout.close_bounds.left()
                            + (layout.close_bounds.size.width - close_icon_size) * 0.5,
                        layout.close_bounds.top()
                            + (layout.close_bounds.size.height - close_icon_size) * 0.5,
                    ),
                    size(close_icon_size, close_icon_size),
                );
                let close_color = if over_close {
                    palette.close_hover
                } else if is_hovered {
                    palette.icon
                } else {
                    palette.close
                };
                let _ = window.paint_svg(
                    close_svg_bounds,
                    SharedString::new_static("icons/x.svg"),
                    None,
                    TransformationMatrix::unit(),
                    close_color,
                    cx,
                );
            }
        }
        if visually_focused && let Some(cursor) = prepaint.cursor.take() {
            window.paint_quad(cursor);
        }
        let text_bounds = text_layout.bounds();
        let line_height = text_layout.line_height();
        let viewport_bounds = window.content_mask().bounds;
        let wrap_width =
            (self.input.read(cx).mode == FieldMode::MultiLine).then_some(bounds.size.width);
        let mut metrics = LayoutMetrics {
            gutter_offsets: Default::default(),
            content: layout_state.content.clone(),
            is_placeholder: layout_state.is_placeholder,
            font: layout_state.font.clone(),
            font_size: layout_state.font_size,
            line_height,
            text_origin: text_bounds.origin,
            wrap_width,
        };
        self.input.update(cx, |input, _| {
            if let Some(previous) = &mut input.last_layout_metrics
                && previous.same_wrapping(&metrics)
            {
                metrics.gutter_offsets = std::mem::take(&mut previous.gutter_offsets);
            }
            input.last_layout = Some(text_layout);
            input.last_layout_metrics = Some(metrics);
            input.last_path_tag_layouts = tag_layouts;
            input.last_viewport_bounds = Some(viewport_bounds);
        });
    }
}

impl Render for TextInput {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = Theme::current(cx);
        let input = cx.entity();
        let context_menu_input = input.clone();
        let scroll_handle = self.scroll_handle.clone();
        let padding_x = self.padding_x;
        let scrollbar = self
            .auto_height
            .then(|| scrollbar::vertical(&self.scroll_handle, &self.scrollbar_state));
        let field = div()
            .key_context("TextInput")
            .id("composer-field")
            .track_focus(&self.focus_handle(cx))
            .role(if self.password {
                gpui::Role::PasswordInput
            } else if self.mode == FieldMode::MultiLine {
                gpui::Role::MultilineTextInput
            } else {
                gpui::Role::TextInput
            })
            .when(!self.placeholder.is_empty(), |field| {
                field
                    .aria_label(self.placeholder.clone())
                    .aria_placeholder(self.placeholder.clone())
            })
            // Never expose secrets or serialize an entire file on each repaint.
            .when(
                !self.password && self.mode == FieldMode::SingleLine,
                |field| field.aria_value(self.content.clone()),
            )
            .cursor(if self.hovered_path_tag.is_some() {
                CursorStyle::PointingHand
            } else {
                CursorStyle::IBeam
            })
            .on_action(cx.listener(Self::backspace))
            .on_action(cx.listener(Self::delete))
            .on_action(cx.listener(Self::left))
            .on_action(cx.listener(Self::right))
            .on_action(cx.listener(Self::up))
            .on_action(cx.listener(Self::down))
            .on_action(cx.listener(Self::select_left))
            .on_action(cx.listener(Self::select_right))
            .on_action(cx.listener(Self::select_up))
            .on_action(cx.listener(Self::select_down))
            .on_action(cx.listener(Self::page_up))
            .on_action(cx.listener(Self::page_down))
            .on_action(cx.listener(Self::select_all))
            .on_action(cx.listener(Self::home))
            .on_action(cx.listener(Self::end))
            .on_action(cx.listener(Self::line_start))
            .on_action(cx.listener(Self::line_end))
            .on_action(cx.listener(Self::paragraph_start))
            .on_action(cx.listener(Self::paragraph_end))
            .on_action(cx.listener(Self::paragraph_backward))
            .on_action(cx.listener(Self::paragraph_forward))
            .on_action(cx.listener(Self::move_to_previous_word))
            .on_action(cx.listener(Self::move_to_next_word))
            .on_action(cx.listener(Self::select_to_start))
            .on_action(cx.listener(Self::select_to_end))
            .on_action(cx.listener(Self::select_to_line_start))
            .on_action(cx.listener(Self::select_to_line_end))
            .on_action(cx.listener(Self::select_to_paragraph_start))
            .on_action(cx.listener(Self::select_to_paragraph_end))
            .on_action(cx.listener(Self::select_paragraph_backward))
            .on_action(cx.listener(Self::select_paragraph_forward))
            .on_action(cx.listener(Self::select_to_previous_word))
            .on_action(cx.listener(Self::select_to_next_word))
            .on_action(cx.listener(Self::delete_to_line_start))
            .on_action(cx.listener(Self::delete_to_line_end))
            .on_action(cx.listener(Self::delete_to_paragraph_start))
            .on_action(cx.listener(Self::delete_to_paragraph_end))
            .on_action(cx.listener(Self::delete_to_previous_word))
            .on_action(cx.listener(Self::delete_to_next_word))
            .on_action(cx.listener(Self::paste))
            .on_action(cx.listener(Self::cut))
            .on_action(cx.listener(Self::copy))
            .on_action(cx.listener(Self::undo))
            .on_action(cx.listener(Self::redo))
            .on_action(cx.listener(Self::enter))
            .on_action(cx.listener(Self::newline))
            .on_action(cx.listener(Self::submit_steer))
            .on_action(cx.listener(Self::clear_field))
            .on_mouse_down(MouseButton::Left, cx.listener(Self::on_mouse_down))
            .on_mouse_down(MouseButton::Right, cx.listener(Self::on_context_mouse_down))
            .on_mouse_up(MouseButton::Left, cx.listener(Self::on_mouse_up))
            .on_mouse_up_out(MouseButton::Left, cx.listener(Self::on_mouse_up))
            .w_full()
            .text_color(theme.text)
            // An auto-height field owns its metrics; any other multi-line
            // field inherits the caller's, so a gutter beside an editor can
            // rely on the same line height.
            .when(self.auto_height, |field| {
                field
                    .min_h(px(24.0))
                    .max_h(AUTO_HEIGHT_MAX)
                    .overflow_y_scroll()
                    .track_scroll(&scroll_handle)
                    .px(padding_x)
                    .line_height(sp(22.0))
                    .text_size(sp(13.5))
            })
            // A single-line field never wraps: the overlong remainder slides
            // horizontally under this clipped viewport to follow the caret —
            // no scrollbar.
            .when(self.mode == FieldMode::SingleLine, |field| {
                field.whitespace_nowrap().overflow_hidden()
            })
            .child(InputElement { input });

        context_menu(
            div().w_full().child(field).children(scrollbar),
            "composer-context-menu",
            &self.context_menu,
            move |cx| {
                let (has_selection, has_content, all_selected) = {
                    let input = context_menu_input.read(cx);
                    let has_selection = !input.selected_range.is_empty();
                    let has_content = !input.content.is_empty();
                    let all_selected = has_content
                        && input.selected_range.start == 0
                        && input.selected_range.end == input.content.len();
                    (has_selection, has_content, all_selected)
                };
                let can_paste = cx
                    .read_from_clipboard()
                    .and_then(|item| item.text())
                    .is_some();

                // Call the editing methods directly rather than dispatching the
                // actions: by the time an item runs, focus is still unwinding
                // from the menu card, so a dispatch would have nowhere to land.
                let run = |input: &Entity<TextInput>,
                           action: fn(
                    &mut TextInput,
                    &mut Window,
                    &mut Context<TextInput>,
                )| {
                    let input = input.clone();
                    move |window: &mut Window, cx: &mut App| {
                        let focus = input.read(cx).focus_handle.clone();
                        window.focus(&focus, cx);
                        input.update(cx, |input, cx| action(input, window, cx));
                    }
                };

                vec![
                    MenuItem::new(
                        tr!("menu.cut"),
                        run(&context_menu_input, |input, window, cx| {
                            input.cut(&Cut, window, cx)
                        }),
                    )
                    .disabled(!has_selection),
                    MenuItem::new(
                        tr!("menu.copy"),
                        run(&context_menu_input, |input, window, cx| {
                            input.copy(&Copy, window, cx)
                        }),
                    )
                    .disabled(!has_selection),
                    MenuItem::new(
                        tr!("menu.paste"),
                        run(&context_menu_input, |input, window, cx| {
                            input.paste(&Paste, window, cx)
                        }),
                    )
                    .disabled(!can_paste),
                    MenuItem::Separator,
                    MenuItem::new(
                        tr!("menu.select_all"),
                        run(&context_menu_input, |input, window, cx| {
                            input.select_all(&SelectAll, window, cx)
                        }),
                    )
                    .disabled(!has_content || all_selected),
                ]
            },
        )
    }
}

impl Focusable for TextInput {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

/// What the composer tells its owner. `Submit` and `SubmitSteer` carry the
/// trimmed prompt; the remaining events report composer-level interactions
/// or mirror [`InputEvent`] from the embedded field.
#[derive(Clone)]
pub enum ComposerEvent {
    /// Enter: send the prompt, or queue it behind the running turn.
    Submit(String),
    /// Primary modifier + Enter: deliver the prompt into the running turn
    /// instead of queueing it behind the turn.
    SubmitSteer(String),
    /// Primary modifier + Enter in an empty composer: activate the oldest
    /// queued follow-up's Steer control.
    SteerQueued,
    Focus,
    Edited,
    /// Backspace in an already-empty composer — the chat idiom for "remove
    /// the last staged attachment".
    BackspaceOnEmpty,
}

/// An image or file paste, re-emitted from the embedded field's
/// [`MediaPaste`]. The owning view persists the entries and presents them as
/// attachment chips.
#[derive(Clone)]
pub struct ComposerAttachmentPaste(pub Vec<ClipboardEntry>);

/// The prompt composer, built on [`TextInput`]: a self-sizing multi-line
/// field where Enter submits the trimmed prompt and clears, the primary
/// modifier + Enter steers it into the running turn instead, and image or
/// file pastes surface as attachments rather than text. Everything textual —
/// editing, IME, undo, selection — is the embedded field's; this component
/// owns only the prompt policy on top.
pub struct ComposerInput {
    input: Entity<TextInput>,
    /// Clone of the embedded field's handle, so `focus()` needs no `cx`.
    focus_handle: FocusHandle,
    _subscriptions: Vec<Subscription>,
}

impl ComposerInput {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let input = cx.new(|cx| {
            TextInput::new(window, cx)
                .multi_line()
                .submit_on_enter()
                .auto_height()
                .media_paste()
                .placeholder(tr!("input.do_anything"))
        });
        let focus_handle = input.read(cx).focus();
        let _subscriptions = vec![
            cx.subscribe(&input, |_, _, event: &InputEvent, cx| match event {
                InputEvent::Submit(raw) => {
                    // Only the receiver knows whether it can accept the
                    // submission. Until then preserve the field and undo stack.
                    let value = raw.trim().to_owned();
                    if !value.is_empty() {
                        cx.emit(ComposerEvent::Submit(value));
                    }
                }
                InputEvent::Focus => cx.emit(ComposerEvent::Focus),
                InputEvent::Edited => cx.emit(ComposerEvent::Edited),
                InputEvent::BackspaceOnEmpty => cx.emit(ComposerEvent::BackspaceOnEmpty),
            }),
            cx.subscribe(&input, |_, _, event: &MediaPaste, cx| {
                cx.emit(ComposerAttachmentPaste(event.0.clone()));
            }),
            cx.subscribe(&input, |_, _, event: &PathTagHoverEvent, cx| {
                cx.emit(event.clone());
            }),
            cx.subscribe(&input, |_, _, event: &PathTagOpenEvent, cx| {
                cx.emit(event.clone());
            }),
        ];
        Self {
            input,
            focus_handle,
            _subscriptions,
        }
    }

    /// Forwarded [`TextInput::set_padding_x`], for the embedded field the
    /// constructor already created.
    pub fn padding_x(self, padding: Pixels, cx: &mut Context<Self>) -> Self {
        self.input
            .update(cx, |input, _| input.set_padding_x(padding));
        self
    }

    pub fn focus(&self) -> FocusHandle {
        self.focus_handle.clone()
    }

    pub fn is_visually_focused(&self, window: &Window, cx: &App) -> bool {
        self.input.read(cx).is_visually_focused(window)
    }

    pub fn content<'a>(&self, cx: &'a App) -> &'a str {
        self.input.read(cx).content()
    }

    /// Caret byte offset, for the autocomplete's trigger detection.
    pub fn cursor(&self, cx: &App) -> usize {
        self.input.read(cx).cursor()
    }

    pub fn clear(&mut self, cx: &mut Context<Self>) {
        self.input.update(cx, |input, cx| input.clear(cx));
    }

    pub fn set_content(&mut self, content: impl Into<SharedString>, cx: &mut Context<Self>) {
        self.input
            .update(cx, |input, cx| input.set_content(content, cx));
    }

    /// Fetch a snapshot, oldest first, only on Up at the start of the draft.
    pub(crate) fn set_prompt_history_source(
        &mut self,
        history: impl Fn(&App) -> Rc<[ComposerDraft]> + 'static,
        cx: &mut Context<Self>,
    ) {
        self.input.update(cx, |input, _| {
            input.prompt_history = Some(Box::new(history))
        });
    }

    #[cfg(test)]
    fn set_prompt_history(&mut self, prompts: Vec<ComposerDraft>, cx: &mut Context<Self>) {
        let prompts: Rc<[ComposerDraft]> = prompts.into();
        self.set_prompt_history_source(move |_| prompts.clone(), cx);
    }

    #[cfg(test)]
    fn set_sent_prompts(&mut self, prompts: Vec<String>, cx: &mut Context<Self>) {
        self.set_prompt_history(
            prompts
                .into_iter()
                .map(|text| ComposerDraft {
                    text,
                    attachments: Vec::new(),
                })
                .collect(),
            cx,
        );
    }

    pub fn set_placeholder(
        &mut self,
        placeholder: impl Into<SharedString>,
        cx: &mut Context<Self>,
    ) {
        self.input
            .update(cx, |input, cx| input.set_placeholder(placeholder, cx));
    }

    /// Splice `text` over `range`, as the `@`/`/` autocomplete accepts a row.
    pub fn replace_range(&mut self, range: Range<usize>, text: &str, cx: &mut Context<Self>) {
        self.input
            .update(cx, |input, cx| input.replace_range(range, text, cx));
    }

    pub fn preserve_visual_focus_for_context_menu(
        &mut self,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> bool {
        self.input.update(cx, |input, cx| {
            input.preserve_visual_focus_for_context_menu(window, cx)
        })
    }

    pub fn release_visual_focus_for_context_menu(
        &mut self,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        self.input.update(cx, |input, cx| {
            input.release_visual_focus_for_context_menu(window, cx)
        });
    }

    /// Whether the embedded field's right-click menu is open.
    pub fn context_menu_open(&self, cx: &App) -> bool {
        self.input.read(cx).context_menu_open()
    }
}

impl Render for ComposerInput {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .w_full()
            // The embedded field propagates SubmitSteer; this ancestor
            // handler is where steering becomes a composer event.
            .on_action(cx.listener(|composer, _: &SubmitSteer, _, cx| {
                let value = composer.content(cx).trim().to_owned();
                if value.is_empty() {
                    cx.emit(ComposerEvent::SteerQueued);
                    return;
                }
                cx.emit(ComposerEvent::SubmitSteer(value));
            }))
            .child(self.input.clone())
    }
}

impl Focusable for ComposerInput {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl EventEmitter<ComposerEvent> for ComposerInput {}
impl EventEmitter<ComposerAttachmentPaste> for ComposerInput {}
impl EventEmitter<PathTagHoverEvent> for ComposerInput {}
impl EventEmitter<PathTagOpenEvent> for ComposerInput {}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::path::PathBuf;
    use std::rc::Rc;
    use std::time::{Duration, Instant};

    use gpui::{
        ClipboardEntry, ClipboardItem, Context, Entity, EntityInputHandler, ExternalPaths, Image,
        ImageFormat, Pixels, Render, TestAppContext, TextRun, Window, div, font, hsla, prelude::*,
        px,
    };

    use super::{ComposerDraft, TokenClass};
    use super::{
        ComposerEvent, ComposerInput, DeleteToLineEnd, DeleteToLineStart, DeleteToParagraphEnd,
        EditHistory, FieldMode, SearchPaint, TextInput, UNDO_GROUP_INTERVAL, UNDO_HISTORY_CAP,
        cursor_should_be_visible, input_text_runs, media_paste_entries, next_word_boundary,
        page_scroll_y, pasted_text_for_mode, previous_word_boundary, single_line_scroll,
        trimmed_splice, visual_row_count, word_range_at,
    };

    struct InputHarness {
        input: Entity<TextInput>,
        width: Pixels,
    }

    impl Render for InputHarness {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            div().w(self.width).child(self.input.clone())
        }
    }

    struct ComposerHarness {
        composer: Entity<ComposerInput>,
    }

    impl Render for ComposerHarness {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            div().w(px(300.)).child(self.composer.clone())
        }
    }

    fn setup_input<'a>(
        cx: &'a mut TestAppContext,
        content: &str,
        width: Pixels,
    ) -> (Entity<TextInput>, &'a mut gpui::VisualTestContext) {
        cx.update(super::init);
        let content = content.to_owned();
        let (harness, cx) = cx.add_window_view(move |window, cx| {
            let input = cx.new(|cx| {
                let mut input = TextInput::new(window, cx).multi_line().auto_height();
                input.set_content(content, cx);
                input
            });
            InputHarness { input, width }
        });
        let input = cx.read_entity(&harness, |harness, _| harness.input.clone());
        cx.update(|window, cx| window.focus(&input.read(cx).focus(), cx));
        cx.run_until_parked();
        (input, cx)
    }

    fn setup_composer<'a>(
        cx: &'a mut TestAppContext,
    ) -> (Entity<ComposerInput>, &'a mut gpui::VisualTestContext) {
        cx.update(super::init);
        let (harness, cx) = cx.add_window_view(|window, cx| {
            let composer = cx.new(|cx| ComposerInput::new(window, cx));
            ComposerHarness { composer }
        });
        let composer = cx.read_entity(&harness, |harness, _| harness.composer.clone());
        cx.update(|window, cx| window.focus(&composer.read(cx).focus(), cx));
        cx.run_until_parked();
        (composer, cx)
    }

    #[gpui::test]
    fn gutter_offsets_survive_repaint_and_expire_after_an_edit(cx: &mut TestAppContext) {
        let (input, cx) = setup_input(
            cx,
            "one two three four five six seven eight\nsecond\n",
            px(65.),
        );
        let read_offsets = |field: &TextInput, _: &gpui::App| {
            let height = field.last_layout.as_ref().unwrap().line_height();
            field.wrapped_line_offsets(height)
        };
        let original = cx.read_entity(&input, read_offsets);
        assert_eq!(original.len(), 4);
        assert!(original[1] > original[3] - original[2]);
        cx.update(|_, cx| input.update(cx, |_, cx| cx.notify()));
        cx.run_until_parked();
        assert!(Rc::ptr_eq(&original, &cx.read_entity(&input, read_offsets)));
        cx.update(|_, cx| {
            input.update(cx, |field, cx| {
                field.set_content("x\ny", cx);
                assert_eq!(field.wrapped_line_offsets(px(16.)).len(), 3);
            })
        });
        cx.run_until_parked();
        let changed = cx.read_entity(&input, read_offsets);
        assert_eq!(changed.len(), 3);
        assert_eq!(changed[2], changed[1] * 2.);
    }

    #[gpui::test]
    fn ordinary_and_password_fields_are_in_the_real_tab_order(cx: &mut TestAppContext) {
        struct Fields([Entity<TextInput>; 2]);
        impl Render for Fields {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                div().w(px(220.)).children(self.0.iter().cloned())
            }
        }
        cx.update(super::init);
        let (fields, cx) = cx.add_window_view(|window, cx| {
            Fields([
                cx.new(|cx| TextInput::new(window, cx).tab_stop().placeholder("Port")),
                cx.new(|cx| {
                    let mut field = TextInput::new(window, cx)
                        .password()
                        .placeholder("Password");
                    field.set_content("test-secret-marker", cx);
                    field
                }),
            ])
        });
        cx.simulate_accessibility_activation();
        cx.run_until_parked();
        let tree = cx
            .update(|window, _| window.debug_a11y_tree_json())
            .unwrap();
        assert!(tree.contains("Password") && tree.contains("Port"));
        assert!(!tree.contains("test-secret-marker"));
        cx.update(|window, cx| {
            let handles = fields
                .read(cx)
                .0
                .each_ref()
                .map(|input| input.read(cx).focus());
            window.focus_next(cx);
            assert!(handles[0].is_focused(window));
            window.focus_next(cx);
            assert!(handles[1].is_focused(window));
            window.focus_prev(cx);
            assert!(handles[0].is_focused(window));
        });
    }

    #[gpui::test]
    fn secondary_enter_steers_text_or_activates_the_queue(cx: &mut TestAppContext) {
        let (composer, cx) = setup_composer(cx);
        let events: Rc<RefCell<Vec<ComposerEvent>>> = Rc::default();
        let sink = events.clone();
        cx.update(|_, cx| {
            cx.subscribe(&composer, move |_, event: &ComposerEvent, _| {
                sink.borrow_mut().push(event.clone());
            })
            .detach();
        });

        cx.simulate_keystrokes("secondary-enter");
        assert!(matches!(
            events.borrow().last(),
            Some(ComposerEvent::SteerQueued)
        ));

        composer.update(cx, |composer, cx| composer.set_content("hold on", cx));
        events.borrow_mut().clear();
        cx.simulate_keystrokes("secondary-enter");
        assert!(
            events.borrow().iter().any(
                |event| matches!(event, ComposerEvent::SubmitSteer(text) if text == "hold on")
            )
        );
        cx.read_entity(&composer, |composer, cx| {
            assert_eq!(composer.content(cx), "hold on")
        });

        // An observer that declines the submission leaves the original input
        // intact, including whitespace absent from the event.
        composer.update(cx, |composer, cx| {
            composer.set_content("  still here  ", cx)
        });
        events.borrow_mut().clear();
        cx.simulate_keystrokes("enter");
        assert!(
            events
                .borrow()
                .iter()
                .any(|event| matches!(event, ComposerEvent::Submit(text) if text == "still here"))
        );
        cx.read_entity(&composer, |composer, cx| {
            assert_eq!(composer.content(cx), "  still here  ")
        });
    }

    #[gpui::test]
    fn shift_enter_inserts_a_newline_at_the_caret(cx: &mut TestAppContext) {
        let (input, cx) = setup_input(cx, "hello world", px(300.));
        cx.update(|_, cx| input.update(cx, |input, cx| input.select_range(5..5, cx)));

        cx.simulate_keystrokes("shift-enter");

        cx.read_entity(&input, |input, _| {
            assert_eq!(input.content(), "hello\n world");
            assert_eq!(input.cursor(), 6);
        });
    }

    #[gpui::test]
    fn vertical_arrows_keep_the_original_column_across_short_lines(cx: &mut TestAppContext) {
        let (input, cx) = setup_input(cx, "abcdef\nx\nabcdef", px(300.));
        cx.update(|_, cx| input.update(cx, |input, cx| input.select_range(5..5, cx)));

        cx.simulate_keystrokes("down");
        cx.read_entity(&input, |input, _| assert_eq!(input.cursor(), 8));

        cx.simulate_keystrokes("down");
        cx.read_entity(&input, |input, _| assert_eq!(input.cursor(), 14));

        cx.simulate_keystrokes("up");
        cx.read_entity(&input, |input, _| assert_eq!(input.cursor(), 8));
    }

    #[gpui::test]
    fn vertical_arrows_advance_across_soft_wrap_boundaries(cx: &mut TestAppContext) {
        let text = "one two three four five six seven eight nine ten eleven twelve";
        let (input, cx) = setup_input(cx, text, px(90.));
        cx.read_entity(&input, |input, _| {
            assert!(
                visual_row_count(input.last_layout.as_ref().unwrap()) >= 3,
                "fixture must wrap across at least three visual rows"
            );
        });
        cx.update(|_, cx| input.update(cx, |input, cx| input.select_range(0..0, cx)));

        cx.simulate_keystrokes("down");
        let first_boundary = cx.read_entity(&input, |input, _| input.cursor());
        assert!(first_boundary > 0);

        cx.simulate_keystrokes("down");
        cx.read_entity(&input, |input, _| {
            assert!(
                input.cursor() > first_boundary,
                "the wrap-boundary affinity must not leave the caret stuck"
            );
        });
    }

    #[gpui::test]
    fn vertical_arrows_move_to_the_ends_of_the_first_and_last_lines(cx: &mut TestAppContext) {
        let text = "hello\nworld";
        let (input, cx) = setup_input(cx, text, px(300.));

        cx.update(|_, cx| input.update(cx, |input, cx| input.select_range(2..2, cx)));
        cx.simulate_keystrokes("up");
        cx.read_entity(&input, |input, _| assert_eq!(input.cursor(), 0));

        cx.update(|_, cx| input.update(cx, |input, cx| input.select_range(8..8, cx)));
        cx.simulate_keystrokes("down");
        cx.read_entity(&input, |input, _| assert_eq!(input.cursor(), text.len()));

        // Already on the edge, another arrow stays put.
        cx.simulate_keystrokes("down");
        cx.read_entity(&input, |input, _| assert_eq!(input.cursor(), text.len()));
    }

    #[gpui::test]
    fn page_keys_do_not_move_the_caret_of_a_short_field(cx: &mut TestAppContext) {
        let (input, cx) = setup_input(cx, "hello", px(300.));
        cx.update(|_, cx| input.update(cx, |input, cx| input.select_range(2..2, cx)));
        cx.simulate_keystrokes("pageup pagedown");
        cx.read_entity(&input, |input, _| {
            assert_eq!(input.content(), "hello");
            assert_eq!(input.cursor(), 2);
        });
    }

    #[test]
    fn page_scroll_moves_by_a_viewport_and_stops_at_the_edge() {
        assert_eq!(
            page_scroll_y(px(0.), px(100.), px(250.), true),
            Some(px(-100.))
        );
        assert_eq!(
            page_scroll_y(px(-200.), px(100.), px(250.), true),
            Some(px(-250.))
        );
        assert_eq!(page_scroll_y(px(-250.), px(100.), px(250.), true), None);
        assert_eq!(
            page_scroll_y(px(-250.), px(100.), px(250.), false),
            Some(px(-150.))
        );
        assert_eq!(page_scroll_y(px(0.), px(0.), px(250.), true), None);
        assert_eq!(page_scroll_y(px(0.), px(100.), px(0.), true), None);
    }

    #[gpui::test]
    fn ctrl_left_on_this_platform_matches_its_text_binding(cx: &mut TestAppContext) {
        let (input, cx) = setup_input(cx, "hello world", px(300.));
        cx.update(|_, cx| input.update(cx, |input, cx| input.select_range(11..11, cx)));
        cx.simulate_keystrokes("ctrl-left");
        cx.read_entity(&input, |input, _| {
            // macOS `moveToLeftEndOfLine:` is the row start. Other desktops
            // move by a word, which stops at `world`.
            let expected = if cfg!(target_os = "macos") { 0 } else { 6 };
            assert_eq!(input.cursor(), expected);
        });
        cx.simulate_keystrokes("ctrl-right");
        cx.read_entity(&input, |input, _| {
            let expected = if cfg!(target_os = "macos") { 11 } else { 11 };
            assert_eq!(input.cursor(), expected);
        });
    }

    #[gpui::test]
    fn prompt_history_is_read_once_per_walk_and_refreshed_on_the_next(cx: &mut TestAppContext) {
        let (composer, cx) = setup_composer(cx);
        let calls = Rc::new(std::cell::Cell::new(0));
        composer.update(cx, |composer, cx| {
            let calls = calls.clone();
            composer.set_prompt_history_source(
                move |_| {
                    calls.set(calls.get() + 1);
                    ["first".to_owned(), format!("last-{}", calls.get())]
                        .into_iter()
                        .map(|text| ComposerDraft {
                            text,
                            attachments: Vec::new(),
                        })
                        .collect()
                },
                cx,
            );
        });
        cx.run_until_parked();
        cx.simulate_keystrokes("down");
        assert_eq!(calls.get(), 0);
        cx.simulate_keystrokes("up up down");
        assert_eq!(calls.get(), 1);
        cx.read_entity(&composer, |composer, cx| {
            assert_eq!(composer.content(cx), "last-1");
        });
        cx.simulate_keystrokes("down up");
        assert_eq!(calls.get(), 2);
        cx.read_entity(&composer, |composer, cx| {
            assert_eq!(composer.content(cx), "last-2");
        });
    }

    #[gpui::test]
    fn up_at_the_start_recalls_sent_prompts_until_the_caret_moves(cx: &mut TestAppContext) {
        let (composer, cx) = setup_composer(cx);
        composer.update(cx, |composer, cx| {
            composer.set_sent_prompts(vec!["first".into(), "second".into()], cx);
            composer.set_content("draft", cx);
        });
        composer.update(cx, |composer, cx| {
            composer
                .input
                .update(cx, |input, cx| input.select_range(0..0, cx));
        });

        cx.simulate_keystrokes("up");
        cx.read_entity(&composer, |composer, cx| {
            assert_eq!(composer.content(cx), "second");
            assert_eq!(composer.cursor(cx), "second".len());
        });

        // The caret is still where the recall left it, so Up walks older.
        cx.simulate_keystrokes("up");
        cx.read_entity(&composer, |composer, cx| {
            assert_eq!(composer.content(cx), "first");
            assert_eq!(composer.cursor(cx), "first".len());
        });

        // Oldest prompt: Up is ordinary motion, to the start of that line.
        cx.simulate_keystrokes("up");
        cx.read_entity(&composer, |composer, cx| {
            assert_eq!(composer.content(cx), "first");
            assert_eq!(composer.cursor(cx), 0);
        });
    }

    #[gpui::test]
    fn recalling_equal_labels_preserves_each_managed_path_and_restores_the_draft(
        cx: &mut TestAppContext,
    ) {
        let (composer, cx) = setup_composer(cx);
        let make = |id: &str| {
            let path = format!("/{id}/same.png");
            ComposerDraft {
                text: path.clone(),
                attachments: vec![crate::persistence::ComposerDraftAttachment {
                    path: path.clone().into(),
                    mention: path.clone(),
                    name: "same.png".into(),
                    is_dir: false,
                    is_image: true,
                    tag: Some(launcher_client::attachments::PathTag {
                        id: id.to_owned(),
                        start: 0,
                        end: path.len(),
                        source: launcher_client::attachments::PathSource::Managed,
                    }),
                    blob_reference: Some(format!("launcher-attachment:{id}")),
                }],
            }
        };
        composer.update(cx, |composer, cx| {
            composer.set_prompt_history(vec![make("sent")], cx);
            composer.set_path_draft(make("draft"), cx);
            composer
                .input
                .update(cx, |input, cx| input.select_range(0..0, cx));
        });
        cx.simulate_keystrokes("up");
        cx.read_entity(&composer, |composer, cx| {
            assert_eq!(composer.path_draft(cx), make("sent"))
        });
        cx.simulate_keystrokes("down");
        cx.read_entity(&composer, |composer, cx| {
            assert_eq!(composer.path_draft(cx), make("draft"))
        });
    }

    #[gpui::test]
    fn down_walks_forward_to_the_original_draft(cx: &mut TestAppContext) {
        let (composer, cx) = setup_composer(cx);
        composer.update(cx, |composer, cx| {
            composer.set_sent_prompts(vec!["first".into(), "second".into()], cx);
            composer.set_content("draft", cx);
        });
        composer.update(cx, |composer, cx| {
            composer
                .input
                .update(cx, |input, cx| input.select_range(0..0, cx));
        });

        cx.simulate_keystrokes("up up");
        cx.read_entity(&composer, |composer, cx| {
            assert_eq!(composer.content(cx), "first");
        });
        cx.simulate_keystrokes("down");
        cx.read_entity(&composer, |composer, cx| {
            assert_eq!(composer.content(cx), "second");
            assert_eq!(composer.cursor(cx), "second".len());
        });
        cx.simulate_keystrokes("down");
        cx.read_entity(&composer, |composer, cx| {
            assert_eq!(composer.content(cx), "draft");
            assert_eq!(composer.cursor(cx), "draft".len());
        });

        // Back on the draft, Down is ordinary motion and stays at the end.
        cx.simulate_keystrokes("down");
        cx.read_entity(&composer, |composer, cx| {
            assert_eq!(composer.content(cx), "draft");
            assert_eq!(composer.cursor(cx), "draft".len());
        });
    }

    #[gpui::test]
    fn moving_the_caret_leaves_prompt_recall(cx: &mut TestAppContext) {
        let (composer, cx) = setup_composer(cx);
        composer.update(cx, |composer, cx| {
            composer.set_sent_prompts(vec!["first".into(), "one\ntwo".into()], cx);
        });

        cx.simulate_keystrokes("up");
        cx.read_entity(&composer, |composer, cx| {
            assert_eq!(composer.content(cx), "one\ntwo");
            assert_eq!(composer.cursor(cx), "one\ntwo".len());
        });

        // Still on the walk: Up recalls, it does not climb to the previous line.
        cx.simulate_keystrokes("up");
        cx.read_entity(&composer, |composer, cx| {
            assert_eq!(composer.content(cx), "first");
        });

        cx.simulate_keystrokes("down");
        cx.simulate_keystrokes("left");
        cx.simulate_keystrokes("up");
        cx.read_entity(&composer, |composer, cx| {
            assert_eq!(composer.content(cx), "one\ntwo");
            assert!(composer.cursor(cx) < "one\ntwo".len());
        });
    }

    #[gpui::test]
    fn up_recalls_only_from_the_start_of_the_first_line(cx: &mut TestAppContext) {
        let (composer, cx) = setup_composer(cx);
        composer.update(cx, |composer, cx| {
            composer.set_sent_prompts(vec!["sent".into()], cx);
            composer.set_content("ab\ncd", cx);
        });
        composer.update(cx, |composer, cx| {
            composer
                .input
                .update(cx, |input, cx| input.select_range(3..3, cx));
        });

        cx.simulate_keystrokes("up");
        cx.read_entity(&composer, |composer, cx| {
            assert_eq!(composer.content(cx), "ab\ncd");
            assert!(composer.cursor(cx) < 3);
        });

        composer.update(cx, |composer, cx| {
            composer
                .input
                .update(cx, |input, cx| input.select_range(1..1, cx));
        });
        cx.simulate_keystrokes("up");
        cx.read_entity(&composer, |composer, cx| {
            assert_eq!(composer.content(cx), "ab\ncd");
            assert_eq!(composer.cursor(cx), 0);
        });
        cx.simulate_keystrokes("up");
        cx.read_entity(&composer, |composer, cx| {
            assert_eq!(composer.content(cx), "sent");
            assert_eq!(composer.cursor(cx), "sent".len());
        });
    }

    #[gpui::test]
    fn shift_arrows_extend_by_one_rendered_row(cx: &mut TestAppContext) {
        let (input, cx) = setup_input(cx, "abcdef\nx\nabcdef", px(300.));
        cx.update(|_, cx| input.update(cx, |input, cx| input.select_range(5..5, cx)));

        // The short middle row clamps the column, and the goal survives it.
        cx.simulate_keystrokes("shift-down");
        cx.read_entity(&input, |input, _| assert_eq!(input.selected_range, 5..8));

        cx.simulate_keystrokes("shift-down");
        cx.read_entity(&input, |input, _| assert_eq!(input.selected_range, 5..14));
    }

    #[gpui::test]
    fn shift_arrows_past_the_end_row_take_the_rest_of_the_field(cx: &mut TestAppContext) {
        let (input, cx) = setup_input(cx, "abcdef\nx\nabcdef", px(300.));

        cx.update(|_, cx| input.update(cx, |input, cx| input.select_range(5..5, cx)));
        cx.simulate_keystrokes("shift-up");
        cx.read_entity(&input, |input, _| assert_eq!(input.selected_range, 0..5));

        cx.update(|_, cx| input.update(cx, |input, cx| input.select_range(14..14, cx)));
        cx.simulate_keystrokes("shift-down");
        cx.read_entity(&input, |input, _| assert_eq!(input.selected_range, 14..15));
    }

    #[gpui::test]
    fn the_line_ends_are_the_row_ends_not_the_field_ends(cx: &mut TestAppContext) {
        let (input, cx) = setup_input(cx, "abcdef\nx\nabcdef", px(300.));
        cx.update(|_, cx| input.update(cx, |input, cx| input.select_range(12..12, cx)));

        cx.update(|_, cx| input.update(cx, |input, cx| input.move_to_row_edge(false, false, cx)));
        cx.read_entity(&input, |input, _| assert_eq!(input.cursor(), 9));

        cx.update(|_, cx| input.update(cx, |input, cx| input.move_to_row_edge(true, false, cx)));
        cx.read_entity(&input, |input, _| assert_eq!(input.cursor(), 15));
    }

    #[gpui::test]
    fn a_soft_wrapped_row_has_its_own_ends(cx: &mut TestAppContext) {
        let text = "one two three four five six seven eight nine ten eleven twelve";
        let (input, cx) = setup_input(cx, text, px(90.));
        cx.read_entity(&input, |input, _| {
            assert!(
                visual_row_count(input.last_layout.as_ref().unwrap()) >= 3,
                "fixture must wrap across at least three visual rows"
            );
        });
        cx.update(|_, cx| input.update(cx, |input, cx| input.select_range(0..0, cx)));

        cx.update(|_, cx| input.update(cx, |input, cx| input.move_to_row_edge(true, false, cx)));
        cx.read_entity(&input, |input, _| {
            let cursor = input.cursor();
            assert!(
                cursor > 0 && cursor < text.len(),
                "the end of a wrapped row is not the end of the field, got {cursor}"
            );
        });
    }

    #[gpui::test]
    fn paragraph_motion_steps_between_the_line_breaks(cx: &mut TestAppContext) {
        // "first" 0..5, break at 5, "second" 6..12, break at 12, "third" 13..18.
        let (input, cx) = setup_input(cx, "first\nsecond\nthird", px(300.));

        cx.update(|_, cx| input.update(cx, |input, cx| input.select_range(9..9, cx)));
        cx.read_entity(&input, |input, _| {
            assert_eq!(input.paragraph_start_offset(), 6);
            assert_eq!(input.paragraph_end_offset(), 12);
        });

        // Already parked on an end, the chord has to keep going.
        cx.update(|_, cx| input.update(cx, |input, cx| input.select_range(6..6, cx)));
        cx.read_entity(&input, |input, _| {
            assert_eq!(input.paragraph_start_offset(), 0)
        });

        cx.update(|_, cx| input.update(cx, |input, cx| input.select_range(12..12, cx)));
        cx.read_entity(&input, |input, _| {
            assert_eq!(input.paragraph_end_offset(), 18)
        });
    }

    #[gpui::test]
    fn killing_to_the_line_end_stops_there_and_then_takes_the_break(cx: &mut TestAppContext) {
        let (input, cx) = setup_input(cx, "first\nsecond", px(300.));

        // Both the row kill (cmd-delete) and the paragraph kill (ctrl-k)
        // behave the same on an unwrapped line.
        for paragraph_kill in [false, true] {
            let kill = |input: &mut TextInput, window: &mut Window, cx: &mut Context<TextInput>| {
                if paragraph_kill {
                    input.delete_to_paragraph_end(&DeleteToParagraphEnd, window, cx);
                } else {
                    input.delete_to_line_end(&DeleteToLineEnd, window, cx);
                }
            };
            cx.update(|_, cx| input.update(cx, |input, cx| input.set_content("first\nsecond", cx)));
            cx.run_until_parked();
            cx.update(|_, cx| input.update(cx, |input, cx| input.select_range(2..2, cx)));
            cx.update(|window, cx| input.update(cx, |input, cx| kill(input, window, cx)));
            cx.read_entity(&input, |input, _| assert_eq!(input.content(), "fi\nsecond"));

            // Standing on the break itself, the kill joins the next line up.
            cx.update(|window, cx| input.update(cx, |input, cx| kill(input, window, cx)));
            cx.read_entity(&input, |input, _| assert_eq!(input.content(), "fisecond"));
        }
    }

    #[gpui::test]
    fn the_paragraph_kill_ignores_a_soft_wrap(cx: &mut TestAppContext) {
        let text = "one two three four five six seven eight nine ten\nlast";
        let (input, cx) = setup_input(cx, text, px(90.));
        cx.read_entity(&input, |input, _| {
            assert!(
                visual_row_count(input.last_layout.as_ref().unwrap()) >= 4,
                "fixture must soft-wrap the first paragraph"
            );
        });
        cx.update(|_, cx| input.update(cx, |input, cx| input.select_range(4..4, cx)));

        // cmd-delete is row-scoped and stops at the wrap.
        cx.update(|window, cx| {
            input.update(cx, |input, cx| {
                input.delete_to_line_end(&DeleteToLineEnd, window, cx);
            })
        });
        cx.read_entity(&input, |input, _| {
            assert!(input.content().starts_with("one "));
            assert!(
                input.content().len() > "one \nlast".len(),
                "the row kill must leave the rest of the paragraph: {:?}",
                input.content()
            );
        });

        // ctrl-k is paragraph-scoped and runs to the hard break.
        cx.update(|_, cx| input.update(cx, |input, cx| input.set_content(text, cx)));
        cx.run_until_parked();
        cx.update(|_, cx| input.update(cx, |input, cx| input.select_range(4..4, cx)));
        cx.update(|window, cx| {
            input.update(cx, |input, cx| {
                input.delete_to_paragraph_end(&DeleteToParagraphEnd, window, cx);
            })
        });
        cx.read_entity(&input, |input, _| assert_eq!(input.content(), "one \nlast"));
    }

    #[gpui::test]
    fn a_row_kill_without_a_current_layout_stops_at_the_hard_break(cx: &mut TestAppContext) {
        let (input, cx) = setup_input(cx, "first\nsecond", px(300.));

        // Replace the content and kill before the next paint: the stale layout
        // must not send the kill to the start of the field.
        cx.update(|window, cx| {
            input.update(cx, |input, cx| {
                input.set_content("first\nsecond\nthird", cx);
                input.select_range(9..9, cx);
                assert_ne!(
                    input.last_layout.as_ref().unwrap().len(),
                    input.content.len()
                );
                input.delete_to_line_start(&DeleteToLineStart, window, cx);
            })
        });
        cx.read_entity(&input, |input, _| {
            assert_eq!(input.content(), "first\nond\nthird")
        });
    }

    #[cfg(target_os = "macos")]
    #[gpui::test]
    fn ctrl_a_stops_at_the_paragraph_start_while_alt_up_keeps_stepping(cx: &mut TestAppContext) {
        // "first" 0..5, break at 5, "second" 6..12.
        let (input, cx) = setup_input(cx, "first\nsecond\nthird", px(300.));
        cx.update(|_, cx| input.update(cx, |input, cx| input.select_range(9..9, cx)));

        cx.simulate_keystrokes("ctrl-a");
        cx.read_entity(&input, |input, _| assert_eq!(input.cursor(), 6));
        cx.simulate_keystrokes("ctrl-a");
        cx.read_entity(&input, |input, _| assert_eq!(input.cursor(), 6));

        cx.simulate_keystrokes("alt-up");
        cx.read_entity(&input, |input, _| assert_eq!(input.cursor(), 0));

        cx.update(|_, cx| input.update(cx, |input, cx| input.select_range(9..9, cx)));
        cx.simulate_keystrokes("ctrl-e");
        cx.read_entity(&input, |input, _| assert_eq!(input.cursor(), 12));
        cx.simulate_keystrokes("ctrl-e");
        cx.read_entity(&input, |input, _| assert_eq!(input.cursor(), 12));
        cx.simulate_keystrokes("alt-down");
        cx.read_entity(&input, |input, _| assert_eq!(input.cursor(), 18));
    }

    #[cfg(target_os = "macos")]
    #[gpui::test]
    fn the_emacs_line_chords_reach_the_paragraph_ends_across_a_soft_wrap(cx: &mut TestAppContext) {
        let text = "one two three four five six seven eight nine ten\nlast";
        let (input, cx) = setup_input(cx, text, px(90.));
        let break_at = text.find('\n').unwrap();
        cx.update(|_, cx| input.update(cx, |input, cx| input.select_range(4..4, cx)));

        cx.simulate_keystrokes("ctrl-e");
        cx.read_entity(&input, |input, _| assert_eq!(input.cursor(), break_at));

        cx.simulate_keystrokes("ctrl-a");
        cx.read_entity(&input, |input, _| assert_eq!(input.cursor(), 0));

        cx.update(|_, cx| input.update(cx, |input, cx| input.select_range(4..4, cx)));
        cx.simulate_keystrokes("ctrl-shift-e");
        cx.read_entity(&input, |input, _| {
            assert_eq!(input.selected_range, 4..break_at)
        });

        // cmd-right stays on the rendered row.
        cx.update(|_, cx| input.update(cx, |input, cx| input.select_range(0..0, cx)));
        cx.simulate_keystrokes("cmd-right");
        cx.read_entity(&input, |input, _| {
            assert!(input.cursor() > 0 && input.cursor() < break_at);
        });
    }

    #[test]
    fn image_and_file_first_clipboards_become_attachments() {
        let image = Image {
            format: ImageFormat::Png,
            bytes: vec![1, 2, 3],
            id: 7,
        };
        let image_clipboard = ClipboardItem::new_image(&image);
        assert!(matches!(
            media_paste_entries(&image_clipboard).as_deref(),
            Some([ClipboardEntry::Image(found)]) if found == &image
        ));

        let paths = ExternalPaths(vec![PathBuf::from("/tmp/reference.png")].into());
        let file_clipboard = ClipboardItem {
            entries: vec![
                ClipboardEntry::ExternalPaths(paths.clone()),
                ClipboardEntry::from("/tmp/reference.png".to_owned()),
            ],
        };
        assert!(matches!(
            media_paste_entries(&file_clipboard).as_deref(),
            Some([ClipboardEntry::ExternalPaths(found)]) if found == &paths
        ));
    }

    #[test]
    fn text_first_clipboard_keeps_text_paste_priority() {
        let clipboard = ClipboardItem {
            entries: vec![
                ClipboardEntry::from("keep this text".to_owned()),
                ClipboardEntry::Image(Image {
                    format: ImageFormat::Png,
                    bytes: vec![1, 2, 3],
                    id: 8,
                }),
            ],
        };
        assert!(media_paste_entries(&clipboard).is_none());
    }

    #[test]
    fn multi_line_paste_keeps_line_breaks() {
        assert_eq!(
            pasted_text_for_mode(FieldMode::MultiLine, "first\r\nsecond\rthird\nfourth"),
            "first\nsecond\nthird\nfourth"
        );
        // A one-line field is still one line.
        assert_eq!(
            pasted_text_for_mode(FieldMode::SingleLine, "first\r\nsecond"),
            "first  second"
        );
    }

    #[gpui::test]
    fn escape_clears_an_opted_in_field_first(cx: &mut TestAppContext) {
        cx.update(super::init);
        let (harness, cx) = cx.add_window_view(|window, cx| {
            let input = cx.new(|cx| {
                let mut input = TextInput::new(window, cx).clear_on_escape();
                input.set_content("abc", cx);
                input
            });
            InputHarness {
                input,
                width: px(300.),
            }
        });
        let input = cx.read_entity(&harness, |harness, _| harness.input.clone());
        cx.update(|window, cx| window.focus(&input.read(cx).focus(), cx));
        cx.run_until_parked();

        cx.simulate_keystrokes("escape");

        cx.read_entity(&input, |input, _| assert_eq!(input.content(), ""));
    }

    #[gpui::test]
    fn escape_leaves_a_field_that_did_not_opt_in(cx: &mut TestAppContext) {
        let (input, cx) = setup_input(cx, "abc", px(300.));

        cx.simulate_keystrokes("escape");

        cx.read_entity(&input, |input, _| assert_eq!(input.content(), "abc"));
    }

    /// Type each string in sequence at `at`, advancing the caret, the way
    /// keystrokes arrive: record first, then apply the splice.
    fn type_at(
        history: &mut EditHistory,
        content: &mut String,
        mut at: usize,
        keys: &[&str],
        start: Instant,
        gap: Duration,
    ) -> usize {
        for (index, key) in keys.iter().enumerate() {
            history.record(
                content,
                &(at..at),
                key,
                at..at,
                false,
                start + gap * index as u32,
            );
            content.insert_str(at, key);
            at += key.len();
        }
        at
    }

    #[test]
    fn a_typing_run_coalesces_into_one_undo_step() {
        let mut history = EditHistory::default();
        let mut content = String::from("fn main() {}");
        let start = Instant::now();
        type_at(
            &mut history,
            &mut content,
            3,
            &["a", "b", "c"],
            start,
            Duration::from_millis(50),
        );
        assert_eq!(content, "fn abcmain() {}");

        let (restored, selection, _) = history.undo(&content).unwrap();
        assert_eq!(restored, "fn main() {}");
        assert_eq!(selection, 3..3, "caret returns to where typing began");
        assert!(
            history.undo(&restored).is_none(),
            "the whole run is one step"
        );

        let (redone, selection, _) = history.redo(&restored).unwrap();
        assert_eq!(redone, "fn abcmain() {}");
        assert_eq!(selection, 6..6, "caret lands after the reapplied text");
    }

    #[test]
    fn a_pause_starts_a_new_undo_step() {
        let mut history = EditHistory::default();
        let mut content = String::new();
        let start = Instant::now();
        type_at(&mut history, &mut content, 0, &["a"], start, Duration::ZERO);
        type_at(
            &mut history,
            &mut content,
            1,
            &["b"],
            start + UNDO_GROUP_INTERVAL,
            Duration::ZERO,
        );
        assert_eq!(history.undo.len(), 2, "the group interval is exclusive");
    }

    #[test]
    fn a_backspace_run_undoes_as_one_step() {
        let mut history = EditHistory::default();
        let mut content = String::from("hello");
        let start = Instant::now();
        // Backspace twice: each records the extended selection it deletes.
        history.record(&content, &(4..5), "", 4..5, false, start);
        content.replace_range(4..5, "");
        history.record(
            &content,
            &(3..4),
            "",
            3..4,
            false,
            start + Duration::from_millis(50),
        );
        content.replace_range(3..4, "");
        assert_eq!(content, "hel");

        let (restored, selection, _) = history.undo(&content).unwrap();
        assert_eq!(restored, "hello");
        assert_eq!(selection, 4..5, "the first deletion's selection returns");
        assert!(history.undo(&restored).is_none());
    }

    #[test]
    fn typing_extends_a_replaced_selection_into_one_step() {
        let mut history = EditHistory::default();
        let mut content = String::from("abcdef");
        let start = Instant::now();
        // Type "x" over the selected "cde", then keep typing.
        history.record(&content, &(2..5), "x", 2..5, false, start);
        content.replace_range(2..5, "x");
        type_at(
            &mut history,
            &mut content,
            3,
            &["y"],
            start + Duration::from_millis(50),
            Duration::ZERO,
        );
        assert_eq!(content, "abxyf");

        let (restored, selection, _) = history.undo(&content).unwrap();
        assert_eq!(restored, "abcdef");
        assert_eq!(selection, 2..5, "the replaced selection comes back");
        assert!(history.undo(&restored).is_none());
    }

    #[test]
    fn sealed_steps_do_not_coalesce() {
        let mut history = EditHistory::default();
        let mut content = String::new();
        let start = Instant::now();
        type_at(&mut history, &mut content, 0, &["a"], start, Duration::ZERO);
        history.seal();
        type_at(
            &mut history,
            &mut content,
            1,
            &["b"],
            start + Duration::from_millis(10),
            Duration::ZERO,
        );
        assert_eq!(history.undo.len(), 2);
    }

    #[test]
    fn an_edit_after_undo_drops_the_redo_branch() {
        let mut history = EditHistory::default();
        let mut content = String::new();
        let start = Instant::now();
        type_at(&mut history, &mut content, 0, &["a"], start, Duration::ZERO);
        let (restored, ..) = history.undo(&content).unwrap();
        let mut content = restored;
        assert_eq!(history.redo.len(), 1);
        type_at(
            &mut history,
            &mut content,
            0,
            &["b"],
            start + UNDO_GROUP_INTERVAL * 2,
            Duration::ZERO,
        );
        assert!(history.redo.is_empty());
        assert!(history.redo(&content).is_none());
    }

    /// Replace All arrives as one whole-content splice; the record must keep
    /// only the span that changed, not two copies of the file.
    #[test]
    fn a_whole_content_replace_records_only_the_changed_span() {
        let mut history = EditHistory::default();
        let content = "xx aaa yy";
        let replaced = "xx bbb yy";
        history.record(
            content,
            &(0..content.len()),
            replaced,
            0..content.len(),
            false,
            Instant::now(),
        );
        let record = history.undo.last().unwrap();
        assert_eq!((record.start, record.old.as_str()), (3, "aaa"));
        assert_eq!(record.new, "bbb");

        let (restored, ..) = history.undo(replaced).unwrap();
        assert_eq!(restored, content);
    }

    #[test]
    fn trimmed_splices_respect_character_boundaries() {
        // "é" and "è" share their first UTF-8 byte; the shared byte must not
        // be trimmed off mid-character.
        assert_eq!(
            trimmed_splice("é", &(0..2), "è"),
            (0, "é".to_owned(), "è".to_owned())
        );
        assert_eq!(
            trimmed_splice("aé", &(0..3), "bé"),
            (0, "a".to_owned(), "b".to_owned())
        );
        assert_eq!(
            trimmed_splice("abc", &(0..3), "abcd"),
            (3, String::new(), "d".to_owned())
        );
    }

    /// Every marked-text revision and the final commit collapse into a
    /// single undo step, the way Zed groups everything since the first IME
    /// edit into one transaction.
    #[test]
    fn a_composition_undoes_as_one_step() {
        let mut history = EditHistory::default();
        let start = Instant::now();
        let mut content = String::from("ab");
        history.record_composition(&content, &(1..1), "k", 1..1, false, start);
        content.replace_range(1..1, "k");
        history.record_composition(&content, &(1..2), "か", 1..2, false, start);
        content.replace_range(1..2, "か");
        history.record_composition(&content, &(1..4), "漢字", 1..4, false, start);
        content.replace_range(1..4, "漢字");
        history.finalize_composition();
        assert_eq!(content, "a漢字b");
        assert_eq!(history.undo.len(), 1);

        let (restored, selection, _) = history.undo(&content).unwrap();
        assert_eq!(restored, "ab");
        assert_eq!(selection, 1..1);

        let (redone, ..) = history.redo(&restored).unwrap();
        assert_eq!(redone, "a漢字b");
    }

    #[test]
    fn a_canceled_composition_records_nothing() {
        let mut history = EditHistory::default();
        let start = Instant::now();
        let mut content = String::from("ab");
        history.record_composition(&content, &(1..1), "k", 1..1, false, start);
        content.replace_range(1..1, "k");
        history.record_composition(&content, &(1..2), "", 1..2, false, start);
        content.replace_range(1..2, "");
        history.finalize_composition();
        assert_eq!(content, "ab");
        assert!(history.undo.is_empty());
    }

    /// A step that no longer describes the content — the invariant only a
    /// bug could break — must drop the history rather than corrupt the text.
    #[test]
    fn a_stale_step_is_dropped_rather_than_applied() {
        let mut history = EditHistory::default();
        let mut content = String::new();
        type_at(
            &mut history,
            &mut content,
            0,
            &["abc"],
            Instant::now(),
            Duration::ZERO,
        );
        assert!(history.undo("unrelated content").is_none());
        assert!(history.undo.is_empty() && history.redo.is_empty());
    }

    #[test]
    fn history_is_capped() {
        let mut history = EditHistory::default();
        let mut content = String::new();
        let start = Instant::now();
        for step in 0..UNDO_HISTORY_CAP + 5 {
            let end = content.len();
            let at = type_at(
                &mut history,
                &mut content,
                end,
                &["x"],
                start + UNDO_GROUP_INTERVAL * step as u32,
                Duration::ZERO,
            );
            assert_eq!(at, content.len());
        }
        assert_eq!(history.undo.len(), UNDO_HISTORY_CAP);
    }

    #[test]
    fn word_navigation_matches_native_text_inputs() {
        let text = "hello, world  👋";

        assert_eq!(next_word_boundary(text, 0), 5);
        assert_eq!(next_word_boundary(text, 5), 6);
        assert_eq!(next_word_boundary(text, 6), 12);
        assert_eq!(next_word_boundary(text, 12), text.len());

        assert_eq!(previous_word_boundary(text, text.len()), 14);
        assert_eq!(previous_word_boundary(text, 14), 7);
        assert_eq!(previous_word_boundary(text, 7), 5);
        assert_eq!(previous_word_boundary(text, 5), 0);
    }

    #[test]
    fn double_click_ranges_follow_unicode_word_boundaries() {
        let text = "hello,  world 👋";

        assert_eq!(word_range_at(text, 1), 0..5);
        assert_eq!(word_range_at(text, 5), 5..6);
        assert_eq!(word_range_at(text, 6), 6..8);
        assert_eq!(word_range_at(text, 9), 8..13);
        assert_eq!(word_range_at(text, 14), 14..text.len());
        assert_eq!(word_range_at(text, text.len()), text.len()..text.len());
    }

    #[gpui::test]
    fn triple_click_selects_only_current_paragraph_and_drags_by_paragraph(cx: &mut TestAppContext) {
        let text = "first paragraph\nsecond paragraph\nthird paragraph";
        let (input, cx) = setup_input(cx, text, px(300.));
        let second_start = text.find("second").unwrap();
        let second_end = text.find("\nthird").unwrap();
        let first_mid = cx.read_entity(&input, |input, _| {
            let (pos, line_height) = input.position_for_offset(3).unwrap();
            gpui::point(pos.x + px(1.), pos.y + line_height * 0.5)
        });
        let second_mid = cx.read_entity(&input, |input, _| {
            let (pos, line_height) = input.position_for_offset(second_start + 3).unwrap();
            gpui::point(pos.x + px(1.), pos.y + line_height * 0.5)
        });
        let third_mid = cx.read_entity(&input, |input, _| {
            let (pos, line_height) = input.position_for_offset(second_end + 4).unwrap();
            gpui::point(pos.x + px(1.), pos.y + line_height * 0.5)
        });

        let click_at = |position, click_count| gpui::MouseDownEvent {
            button: gpui::MouseButton::Left,
            position,
            modifiers: gpui::Modifiers::default(),
            click_count,
            first_mouse: false,
        };
        let move_to = |position| gpui::MouseMoveEvent {
            position,
            pressed_button: Some(gpui::MouseButton::Left),
            modifiers: gpui::Modifiers::default(),
        };

        // Triple-clicking paragraph 2 selects only paragraph 2, not the whole field.
        cx.update(|window, cx| {
            input.update(cx, |input, cx| {
                input.on_mouse_down(&click_at(second_mid, 3), window, cx);
            });
        });
        cx.read_entity(&input, |input, _| {
            assert_eq!(input.selected_range, second_start..second_end);
        });

        // Dragging up into paragraph 1 extends to include paragraph 1 whole.
        cx.update(|window, cx| {
            input.update(cx, |input, cx| {
                input.on_mouse_move(&move_to(first_mid), window, cx);
            });
        });
        cx.read_entity(&input, |input, _| {
            assert_eq!(input.selected_range, 0..second_end);
            assert!(input.selection_reversed);
        });

        // Dragging down into paragraph 3 switches direction and includes paragraph 3 whole.
        cx.update(|window, cx| {
            input.update(cx, |input, cx| {
                input.on_mouse_move(&move_to(third_mid), window, cx);
            });
        });
        cx.read_entity(&input, |input, _| {
            assert_eq!(input.selected_range, second_start..text.len());
            assert!(!input.selection_reversed);
        });
    }

    #[gpui::test]
    fn double_click_drags_by_word(cx: &mut TestAppContext) {
        let text = "alpha beta gamma";
        let (input, cx) = setup_input(cx, text, px(300.));
        let pos_of = |offset| {
            cx.read_entity(&input, |input, _| {
                let (pos, line_height) = input.position_for_offset(offset).unwrap();
                gpui::point(pos.x + px(1.), pos.y + line_height * 0.5)
            })
        };
        let beta_pos = pos_of(7);
        let alpha_pos = pos_of(2);
        let gamma_pos = pos_of(13);

        cx.update(|window, cx| {
            input.update(cx, |input, cx| {
                input.on_mouse_down(
                    &gpui::MouseDownEvent {
                        button: gpui::MouseButton::Left,
                        position: beta_pos,
                        modifiers: gpui::Modifiers::default(),
                        click_count: 2,
                        first_mouse: false,
                    },
                    window,
                    cx,
                );
            });
        });
        cx.read_entity(&input, |input, _| {
            assert_eq!(input.selected_range, 6..10);
        });

        // Drag left into "alpha": extends to the start of "alpha" while keeping "beta".
        cx.update(|window, cx| {
            input.update(cx, |input, cx| {
                input.on_mouse_move(
                    &gpui::MouseMoveEvent {
                        position: alpha_pos,
                        pressed_button: Some(gpui::MouseButton::Left),
                        modifiers: gpui::Modifiers::default(),
                    },
                    window,
                    cx,
                );
            });
        });
        cx.read_entity(&input, |input, _| {
            assert_eq!(input.selected_range, 0..10);
            assert!(input.selection_reversed);
        });

        // Drag right into "gamma": snaps to the end of "gamma".
        cx.update(|window, cx| {
            input.update(cx, |input, cx| {
                input.on_mouse_move(
                    &gpui::MouseMoveEvent {
                        position: gamma_pos,
                        pressed_button: Some(gpui::MouseButton::Left),
                        modifiers: gpui::Modifiers::default(),
                    },
                    window,
                    cx,
                );
            });
        });
        cx.read_entity(&input, |input, _| {
            assert_eq!(input.selected_range, 6..16);
            assert!(!input.selection_reversed);
        });
    }

    #[gpui::test]
    fn double_click_inside_path_tag_selects_whole_tag(cx: &mut TestAppContext) {
        let (composer, cx) = setup_composer(cx);
        cx.update(|_, cx| {
            composer.update(cx, |composer, cx| {
                composer.set_content("check  end", cx);
                composer
                    .input
                    .update(cx, |input, cx| input.select_range(6..6, cx));
                composer.insert_pending_path("p1".into(), "foo.rs".into(), cx);
            });
        });
        cx.run_until_parked();
        let (tag_start, tag_end, inner_pos) = cx.read_entity(&composer, |composer, cx| {
            let input = composer.input.read(cx);
            let tag = input.path_spans[0].0.clone();
            let (pos, line_height) = input.position_for_offset(tag.start + 4).unwrap();
            (
                tag.start,
                tag.end,
                gpui::point(pos.x + px(1.), pos.y + line_height * 0.5),
            )
        });
        cx.update(|window, cx| {
            composer.read(cx).input.clone().update(cx, |input, cx| {
                input.on_mouse_down(
                    &gpui::MouseDownEvent {
                        button: gpui::MouseButton::Left,
                        position: inner_pos,
                        modifiers: gpui::Modifiers::default(),
                        click_count: 2,
                        first_mouse: false,
                    },
                    window,
                    cx,
                );
            });
        });
        cx.read_entity(&composer, |composer, cx| {
            assert_eq!(composer.input.read(cx).selected_range, tag_start..tag_end);
        });
    }

    #[gpui::test]
    fn path_tag_pill_hover_open_and_close_button_work(cx: &mut TestAppContext) {
        let (composer, cx) = setup_composer(cx);
        let hovers = Rc::new(RefCell::new(Vec::<Option<String>>::new()));
        let opened = Rc::new(RefCell::new(Vec::<String>::new()));
        let hovers_sink = hovers.clone();
        let opened_sink = opened.clone();
        cx.update(|_, cx| {
            cx.subscribe(&composer, move |_, event: &super::PathTagHoverEvent, _| {
                hovers_sink
                    .borrow_mut()
                    .push(event.0.as_ref().map(|tag| tag.id.clone()));
            })
            .detach();
            cx.subscribe(&composer, move |_, event: &super::PathTagOpenEvent, _| {
                opened_sink.borrow_mut().push(event.0.name.clone());
            })
            .detach();
            composer.update(cx, |composer, cx| {
                composer.set_content("check  end", cx);
                composer
                    .input
                    .update(cx, |input, cx| input.select_range(6..6, cx));
                composer.insert_pending_path("img-1".into(), "shot.png".into(), cx);
                composer.resolve_path(
                    "img-1",
                    crate::persistence::ComposerDraftAttachment {
                        path: PathBuf::from("/tmp/shot.png"),
                        mention: "/tmp/shot.png".into(),
                        name: "shot.png".into(),
                        is_dir: false,
                        is_image: true,
                        blob_reference: None,
                        tag: Some(launcher_client::attachments::PathTag {
                            id: "img-1".into(),
                            start: 0,
                            end: 0,
                            source: launcher_client::attachments::PathSource::Original,
                        }),
                    },
                    cx,
                );
            });
        });
        cx.run_until_parked();

        let (pill_center, close_center) = cx.read_entity(&composer, |composer, cx| {
            let input = composer.input.read(cx);
            let layout = &input.last_path_tag_layouts[0];
            (layout.anchor_bounds().center(), layout.close_bounds.center())
        });

        // Hovering the pill emits a hover event with its id and bounds.
        cx.update(|_, cx| {
            composer.read(cx).input.clone().update(cx, |input, cx| {
                input.update_path_tag_hover(pill_center, cx);
            });
        });
        cx.run_until_parked();
        assert_eq!(hovers.borrow().as_slice(), &[Some("img-1".to_owned())]);

        // Clean single-click on a resolved image pill body emits PathTagOpenEvent.
        cx.update(|window, cx| {
            composer.read(cx).input.clone().update(cx, |input, cx| {
                input.on_mouse_down(
                    &gpui::MouseDownEvent {
                        button: gpui::MouseButton::Left,
                        position: pill_center,
                        modifiers: gpui::Modifiers::default(),
                        click_count: 1,
                        first_mouse: false,
                    },
                    window,
                    cx,
                );
                input.on_mouse_up(
                    &gpui::MouseUpEvent {
                        button: gpui::MouseButton::Left,
                        position: pill_center,
                        modifiers: gpui::Modifiers::default(),
                        click_count: 1,
                    },
                    window,
                    cx,
                );
            });
        });
        cx.run_until_parked();
        assert_eq!(opened.borrow().as_slice(), &["shot.png"]);

        // Clicking the pill's `×` close button removes the tag without selecting text.
        cx.update(|window, cx| {
            composer.read(cx).input.clone().update(cx, |input, cx| {
                input.on_mouse_down(
                    &gpui::MouseDownEvent {
                        button: gpui::MouseButton::Left,
                        position: close_center,
                        modifiers: gpui::Modifiers::default(),
                        click_count: 1,
                        first_mouse: false,
                    },
                    window,
                    cx,
                );
            });
        });
        cx.read_entity(&composer, |composer, cx| {
            let input = composer.input.read(cx);
            assert!(input.path_spans.is_empty());
            assert_eq!(input.content(), "check end");
            assert!(input.hovered_path_tag.is_none());
        });
    }

    /// ASCII keeps UTF-16 and UTF-8 offsets in step, so composing after it has
    /// to land exactly where it always did.
    #[gpui::test]
    fn ime_composition_after_ascii_keeps_its_caret(cx: &mut TestAppContext) {
        let (input, cx) = setup_input(cx, "hi", px(300.));
        cx.update(|_, cx| input.update(cx, |input, cx| input.select_range(2..2, cx)));

        cx.update(|window, cx| {
            input.update(cx, |input, cx| {
                input.replace_and_mark_text_in_range(None, "k", Some(1..1), window, cx);
            })
        });

        cx.read_entity(&input, |input, _| {
            assert_eq!(input.content(), "hik");
            assert_eq!(input.marked_range, Some(2..3));
            assert_eq!(input.selected_range, 3..3);
        });
    }

    /// Multi-byte content ahead of the composition makes UTF-16 and UTF-8
    /// offsets diverge, which used to place the caret past the end of the
    /// content and abort the next slice.
    #[gpui::test]
    fn ime_selection_stays_inside_content_after_multibyte_text(cx: &mut TestAppContext) {
        let (input, cx) = setup_input(cx, "あ", px(300.));
        cx.update(|_, cx| input.update(cx, |input, cx| input.select_range(3..3, cx)));

        cx.update(|window, cx| {
            input.update(cx, |input, cx| {
                input.replace_and_mark_text_in_range(None, "k", Some(1..1), window, cx);
            })
        });

        cx.read_entity(&input, |input, _| {
            assert_eq!(input.content(), "あk");
            assert_eq!(input.marked_range, Some(3..4));
            assert_eq!(input.selected_range, 4..4);
        });
    }

    /// macOS's Chinese IME calls `firstRectForCharacterRange:` synchronously
    /// inside the same `handleEvent:` turn as `setMarkedText:`, before GPUI
    /// paints the next frame. `bounds_for_range` must reshape against the live
    /// content rather than returning `None` (which AppKit maps to `(0, 0)`,
    /// the bottom-left corner of the screen).
    #[gpui::test]
    fn ime_bounds_for_range_succeeds_before_repaint_when_marked_text_grows(
        cx: &mut TestAppContext,
    ) {
        let (input, cx) = setup_input(cx, "你好", px(300.));
        let element_bounds = cx.read_entity(&input, |input, _| {
            input.last_layout.as_ref().unwrap().bounds()
        });
        let before_end = cx.update(|window, cx| {
            input.update(cx, |input, cx| {
                input.bounds_for_range(2..2, element_bounds, window, cx)
            })
        });
        let before_end = before_end.expect("bounds before edit");

        // Mutate marked text and query bounds in the same turn without letting
        // GPUI repaint `last_layout`.
        let (stale_marked, stale_caret) = cx.update(|window, cx| {
            input.update(cx, |input, cx| {
                input.select_range(6..6, cx);
                input.replace_and_mark_text_in_range(None, "ni", Some(2..2), window, cx);
                assert_eq!(input.last_layout.as_ref().unwrap().len(), 6);
                let marked = input.bounds_for_range(2..4, element_bounds, window, cx);
                let caret = input.bounds_for_range(4..4, element_bounds, window, cx);
                (marked, caret)
            })
        });

        let stale_marked = stale_marked.expect("marked bounds must not fall back to None");
        let stale_caret = stale_caret.expect("caret bounds must not fall back to None");
        assert!(stale_marked.origin.x >= before_end.origin.x);
        assert!(stale_marked.size.width > px(0.));
        assert!(stale_caret.origin.x > before_end.origin.x);

        // Once the next frame paints, the freshly painted bounds must agree
        // with the on-demand bounds returned during the IME event.
        cx.run_until_parked();
        let (painted_marked, painted_caret) = cx.update(|window, cx| {
            input.update(cx, |input, cx| {
                let bounds = input.last_layout.as_ref().unwrap().bounds();
                (
                    input.bounds_for_range(2..4, bounds, window, cx).unwrap(),
                    input.bounds_for_range(4..4, bounds, window, cx).unwrap(),
                )
            })
        });
        assert_eq!(stale_marked, painted_marked);
        assert_eq!(stale_caret, painted_caret);
    }

    /// Starting from an empty input with a placeholder: the first keystroke
    /// replaces the placeholder (so `last_layout` still holds placeholder
    /// glyphs), and after the first frame paints `"n"` (`len == 1`), the second
    /// keystroke `"ni"` (`len == 2`) outgrows `last_layout`. Both must resolve
    /// against the live text.
    #[gpui::test]
    fn ime_bounds_for_range_handles_placeholder_and_second_keystroke(cx: &mut TestAppContext) {
        let (input, cx) = setup_input(cx, "", px(300.));
        cx.update(|_, cx| {
            input.update(cx, |input, cx| {
                input.set_placeholder("做什么都可以…", cx);
            });
        });
        cx.run_until_parked();
        let element_bounds = cx.read_entity(&input, |input, _| {
            input.last_layout.as_ref().unwrap().bounds()
        });

        // Keystroke 1: `last_layout` still holds the placeholder.
        let first_stale = cx.update(|window, cx| {
            input.update(cx, |input, cx| {
                input.replace_and_mark_text_in_range(None, "n", Some(1..1), window, cx);
                input.bounds_for_range(0..1, element_bounds, window, cx)
            })
        });
        let first_stale = first_stale.expect("first keystroke bounds");
        cx.run_until_parked();
        let first_painted = cx.update(|window, cx| {
            input.update(cx, |input, cx| {
                let bounds = input.last_layout.as_ref().unwrap().bounds();
                input.bounds_for_range(0..1, bounds, window, cx).unwrap()
            })
        });
        assert_eq!(first_stale, first_painted);

        // Keystroke 2: `last_layout` now has `"n"` (1 byte), while content
        // grows to `"ni"` (2 bytes) before repaint.
        let (second_marked, second_caret) = cx.update(|window, cx| {
            input.update(cx, |input, cx| {
                input.replace_and_mark_text_in_range(None, "ni", Some(2..2), window, cx);
                assert_eq!(input.last_layout.as_ref().unwrap().len(), 1);
                (
                    input.bounds_for_range(0..2, element_bounds, window, cx),
                    input.bounds_for_range(2..2, element_bounds, window, cx),
                )
            })
        });
        let second_marked = second_marked.expect("second keystroke marked bounds");
        let second_caret = second_caret.expect("second keystroke caret bounds");
        cx.run_until_parked();
        let (painted_marked, painted_caret) = cx.update(|window, cx| {
            input.update(cx, |input, cx| {
                let bounds = input.last_layout.as_ref().unwrap().bounds();
                (
                    input.bounds_for_range(0..2, bounds, window, cx).unwrap(),
                    input.bounds_for_range(2..2, bounds, window, cx).unwrap(),
                )
            })
        });
        assert_eq!(second_marked, painted_marked);
        assert_eq!(second_caret, painted_caret);
    }

    /// Partial candidate selection commits Chinese text (`insertText:`) and
    /// marks the remaining pinyin (`setMarkedText:`) in one event turn, growing
    /// UTF-8 byte length past `last_layout` before repaint.
    #[gpui::test]
    fn ime_bounds_for_range_handles_partial_commit_in_same_event(cx: &mut TestAppContext) {
        let (input, cx) = setup_input(cx, "", px(300.));
        cx.update(|window, cx| {
            input.update(cx, |input, cx| {
                input.replace_and_mark_text_in_range(None, "nihaoma", Some(7..7), window, cx);
            });
        });
        cx.run_until_parked();
        let element_bounds = cx.read_entity(&input, |input, _| {
            input.last_layout.as_ref().unwrap().bounds()
        });

        let stale_bounds = cx.update(|window, cx| {
            input.update(cx, |input, cx| {
                input.replace_text_in_range(None, "你好", window, cx);
                input.replace_and_mark_text_in_range(None, "ma", Some(2..2), window, cx);
                assert_eq!(input.content(), "你好ma");
                assert_eq!(input.last_layout.as_ref().unwrap().len(), 7);
                input.bounds_for_range(2..4, element_bounds, window, cx)
            })
        });
        let stale_bounds = stale_bounds.expect("partial commit bounds");

        cx.run_until_parked();
        let painted_bounds = cx.update(|window, cx| {
            input.update(cx, |input, cx| {
                let bounds = input.last_layout.as_ref().unwrap().bounds();
                input.bounds_for_range(2..4, bounds, window, cx).unwrap()
            })
        });
        assert_eq!(stale_bounds, painted_bounds);
    }

    /// Even before the first paint populates `last_layout`, `bounds_for_range`
    /// must fall back to the element bounds rather than returning `None`.
    #[gpui::test]
    fn ime_bounds_for_range_falls_back_before_first_paint(cx: &mut TestAppContext) {
        let (input, cx) = setup_input(cx, "", px(300.));
        let fallback_bounds = gpui::Bounds::new(
            gpui::point(px(40.), px(200.)),
            gpui::size(px(300.), px(24.)),
        );
        let resolved = cx.update(|window, cx| {
            input.update(cx, |input, cx| {
                input.last_layout = None;
                input.last_layout_metrics = None;
                input.bounds_for_range(0..0, fallback_bounds, window, cx)
            })
        });
        let resolved = resolved.expect("must fall back to element bounds");
        assert_eq!(resolved.origin, fallback_bounds.origin);
        assert!(resolved.size.height > px(0.));
    }

    #[test]
    fn context_menu_keeps_cursor_visible_while_it_owns_focus() {
        assert!(cursor_should_be_visible(true, false, true, false));
        assert!(!cursor_should_be_visible(true, false, false, true));
        assert!(!cursor_should_be_visible(false, false, true, true));
    }

    /// Syntax colours and the selection wash are independent layers over the
    /// same text, so their boundaries have to interleave without either losing
    /// coverage — the runs must still tile the content exactly.
    #[test]
    fn syntax_colours_and_selection_split_into_tiling_runs() {
        let selection = 4..12;
        let keyword = hsla(0.8, 0.5, 0.6, 1.0);
        let plain = hsla(0.0, 0.0, 1.0, 1.0);
        // "let" at 0..3 and "true" at 8..12, with a selection cutting across.
        let highlight = vec![(0..3, TokenClass::Keyword), (8..12, TokenClass::Literal)];
        let runs = input_text_runs(
            12,
            TextRun {
                len: 12,
                font: font(".SystemUIFont"),
                color: plain,
                background_color: None,
                underline: None,
                strikethrough: None,
            },
            Some(&selection),
            None,
            hsla(0.0, 0.0, 1.0, 0.18),
            &highlight,
            |class| match class {
                TokenClass::Keyword => keyword,
                _ => plain,
            },
            SearchPaint::none(),
        );

        assert_eq!(
            runs.iter().map(|run| run.len).sum::<usize>(),
            12,
            "runs must tile the content: {runs:?}"
        );
        // The keyword keeps its colour and stays outside the selection.
        assert_eq!(runs[0].len, 3);
        assert_eq!(runs[0].color, keyword);
        assert!(runs[0].background_color.is_none());
        // Everything inside the selection carries the wash.
        let selected_len: usize = runs
            .iter()
            .filter(|run| run.background_color.is_some())
            .map(|run| run.len)
            .sum();
        assert_eq!(selected_len, selection.len());
    }

    #[test]
    fn selection_and_ime_styles_survive_wrapped_text_run_splitting() {
        let selection = 2..8;
        let marked = 4..6;
        let runs = input_text_runs(
            10,
            TextRun {
                len: 10,
                font: font(".SystemUIFont"),
                color: hsla(0.0, 0.0, 1.0, 1.0),
                background_color: None,
                underline: None,
                strikethrough: None,
            },
            Some(&selection),
            Some(&marked),
            hsla(0.0, 0.0, 1.0, 0.18),
            &[],
            |_| hsla(0.0, 0.0, 1.0, 1.0),
            SearchPaint::none(),
        );

        assert_eq!(
            runs.iter().map(|run| run.len).collect::<Vec<_>>(),
            [2, 2, 2, 2, 2]
        );
        assert_eq!(
            runs.iter()
                .map(|run| run.background_color.is_some())
                .collect::<Vec<_>>(),
            [false, true, true, true, false]
        );
        assert_eq!(
            runs.iter()
                .map(|run| run.underline.is_some())
                .collect::<Vec<_>>(),
            [false, false, true, false, false]
        );
    }

    /// Find washes tile with everything else, and the active match keeps its
    /// own colour even while it is also the selection — otherwise navigating
    /// (which selects the match) would make the current match look like any
    /// drag-selection.
    #[test]
    fn search_match_washes_layer_under_selection_except_the_active_one() {
        let plain = hsla(0.0, 0.0, 1.0, 1.0);
        let selection_color = hsla(0.6, 1.0, 0.5, 0.4);
        let match_color = hsla(0.1, 1.0, 0.5, 0.2);
        let active_color = hsla(0.1, 1.0, 0.5, 0.5);
        let matches = vec![2..4, 8..10, 14..16];
        let active = 8..10;
        // Selection covers the active match exactly, as after find-next.
        let selection = 8..10;
        let runs = input_text_runs(
            20,
            TextRun {
                len: 20,
                font: font(".SystemUIFont"),
                color: plain,
                background_color: None,
                underline: None,
                strikethrough: None,
            },
            Some(&selection),
            None,
            selection_color,
            &[],
            |_| plain,
            SearchPaint {
                matches: &matches,
                active: Some(&active),
                match_color,
                active_color,
            },
        );

        assert_eq!(runs.iter().map(|run| run.len).sum::<usize>(), 20);
        let background_at = |offset: usize| {
            let mut cursor = 0;
            runs.iter()
                .find_map(|run| {
                    let range = cursor..cursor + run.len;
                    cursor += run.len;
                    range.contains(&offset).then_some(run.background_color)
                })
                .unwrap()
        };
        assert_eq!(background_at(2), Some(match_color));
        assert_eq!(background_at(8), Some(active_color));
        assert_eq!(background_at(14), Some(match_color));
        assert_eq!(background_at(6), None);
    }

    /// The single-line scroll follows the caret with an em of lookahead and
    /// otherwise moves as little as possible.
    #[test]
    fn single_line_scroll_follows_the_caret() {
        use gpui::px;
        let caret = |x: f32| (px(x), px(x), px(x));

        // Text narrower than the viewport never scrolls, whatever is stale.
        assert_eq!(
            single_line_scroll(px(40.), px(200.), px(8.), px(100.), caret(100.), false),
            px(0.)
        );
        // Caret at the end of long text: the end comes into view with the
        // lookahead, which is exactly the maximum scroll.
        assert_eq!(
            single_line_scroll(px(0.), px(200.), px(8.), px(1000.), caret(1000.), false),
            px(808.)
        );
        // Caret already visible: the view holds still.
        assert_eq!(
            single_line_scroll(px(300.), px(200.), px(8.), px(1000.), caret(400.), false),
            px(300.)
        );
        // Caret left of the view: align it at the left edge.
        assert_eq!(
            single_line_scroll(px(300.), px(200.), px(8.), px(1000.), caret(250.), false),
            px(250.)
        );
        // Stale scroll past the end of shrunk text clamps back into range.
        assert_eq!(
            single_line_scroll(px(900.), px(200.), px(8.), px(400.), caret(0.), false),
            px(0.)
        );
    }

    /// Selections reveal their whole span when it fits; a wider partial
    /// selection follows its head, and select-all holds the view still.
    #[test]
    fn single_line_scroll_reveals_selections_by_zed_rules() {
        use gpui::px;

        // A selection that fits scrolls just enough to show all of it.
        assert_eq!(
            single_line_scroll(
                px(0.),
                px(200.),
                px(8.),
                px(1000.),
                (px(300.), px(400.), px(400.)),
                false
            ),
            px(208.)
        );
        // A partial selection wider than the viewport tracks its head.
        assert_eq!(
            single_line_scroll(
                px(0.),
                px(200.),
                px(8.),
                px(1000.),
                (px(100.), px(600.), px(600.)),
                false
            ),
            px(408.)
        );
        // …including a reversed head extending left.
        assert_eq!(
            single_line_scroll(
                px(400.),
                px(200.),
                px(8.),
                px(1000.),
                (px(100.), px(100.), px(600.)),
                false
            ),
            px(100.)
        );
        // Select-all keeps whatever was shown, only clamped into range.
        assert_eq!(
            single_line_scroll(
                px(300.),
                px(200.),
                px(8.),
                px(1000.),
                (px(0.), px(1000.), px(1000.)),
                true
            ),
            px(300.)
        );
    }
}

mod path_tags;

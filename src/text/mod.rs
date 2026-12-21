//! Texts (currens#115): every text of a [`Doc`], the content and the
//! rest, each kept in a meitar [`Rope`] and equal to every other.
//!
//! A text is edited through its handle, a [`TextMut`], in UTF-8 byte
//! offsets, as an editor would a `str`: [`insert`](TextMut::insert),
//! [`delete`](TextMut::delete), [`replace`](TextMut::replace),
//! [`move_text`](TextMut::move_text), and sections with
//! [`mark_section`](TextMut::mark_section). Every edit is recorded in the
//! history as it's made, and returns what it did as [`Edit`]s, in
//! [`Changes`]. [`TextRef`] reads one.
//!
//! What stays put through other writers' edits: [`Anchor`]s (carets,
//! selections, bookmarks), and sections, by [`SectionId`]. A section is an
//! explicit mark on a character, not syntax in the text, so `#` in code or
//! `\section` in LaTeX mean nothing here.
//!
//! Things pinned to a text, strokes of ink, say, are in the history with
//! it: [`pin`](TextMut::pin) one to a span, in a set of the app's, and it
//! follows its characters, undone and synced with the text (see
//! `pins.rs`).
//!
//! Text can be set in a direction of its own, apart from what's round it:
//! an [`Isolate`], marked with [`mark_isolate`](TextMut::mark_isolate).
//! It's in the history as the text is, and it isn't text: see
//! `isolates.rs`.
//!
//! # What's not here yet
//!
//! - Peers aren't checked for honesty (#9): only talk to ones you trust.

use std::collections::HashMap;
use std::fmt;
use std::ops::Range;

pub use crate::Doc;
use crate::{Accountant, Change, Copied, Follow, Lv, Sequence};
use meitar::Measure;
pub use meitar::{Plain, Rope, Unit, Units};

mod containers;
mod isolates;
mod paragraphs;
mod piece;
mod pins;
mod units;

mod reconcile;

pub use containers::{Also, Changes, Held, ItemId, ListId, MapId, Parent, Stamp, TextId, TreeId, Written};
pub use isolates::{Direction, Isolate, IsolateId};
pub use crate::{Action, ContainerKind, Value, serde_json};
pub use paragraphs::{Kind, Paragraph};
pub use pins::Pin;
pub(crate) use piece::Piece;


/// What an edit did to the text, in byte offsets, in order: each as the
/// text was just before it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Edit {
    /// `text` went in at `at`.
    Insert { at: usize, text: String },
    /// The bytes in `range` went.
    Delete { range: Range<usize> },
    /// The character `section` names now starts a section at `level` (0:
    /// none). It's at `at`, if it shows. The text doesn't change.
    Section {
        section: SectionId,
        at: Option<usize>,
        level: u8,
    },
    /// The isolates changed: one was made, removed, or moved by what
    /// another writer did. The text doesn't change. Ask
    /// [`TextRef::isolates`] what they are now.
    Isolates,
    /// A section mark that was discarded: it lost to one made at the same
    /// time (or did nothing from the start). A range move from a history
    /// made before moves were a delete and an insert (#68) can be lost too. Where its
    /// text is now, as the text is at this point in the edits: none if
    /// it's all been deleted. The text doesn't change.
    Lost { ranges: Vec<Range<usize>> },
    /// A hint, safe to ignore: the text at `to` was just moved there from
    /// `from`, where a [`Delete`](Edit::Delete) before it took it out (an
    /// empty spot now). Positions are as the text is at this point in the
    /// edits. The text doesn't change: the delete and the insert already
    /// did it, so this is for showing it, as a move to follow with the eye,
    /// say (#68). Undo and redo of a move are moves back and forth.
    ///
    /// Moved text split up by others' edits made at the same time comes
    /// as a hint for each piece. Text two writers both moved has only the
    /// first copy a replica sees hinted, and typing that stays where moved
    /// text was is no part of any hint.
    Moved { from: usize, to: Range<usize> },
}

/// A place in the text that stays put through every edit, merge and
/// undo: a caret, the ends of a selection, a bookmark. Get one with
/// [`TextMut::anchor`]; let it go with [`TextMut::release`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Anchor {
    /// The character just before it, and just after.
    before: Option<Lv>,
    after: Option<Lv>,
}

/// Which character starts a section: its identity, through moves, merges
/// and edits to the heading. Only meaningful to the text it came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct SectionId(Lv);

/// A section, as the text shows it now.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Section {
    pub id: SectionId,
    /// The byte offset of the character that starts it, or (its heading
    /// deleted) of its place.
    pub at: usize,
    pub level: u8,
    /// Whether its heading shows, and if not, how it's shown (#19).
    pub start: crate::Start,
}

/// A step in the history (#84): one undo's worth of edits.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Step {
    /// Who made it, by writer name.
    pub writer: String,
    /// The user the writer writes for, if known.
    pub user: Option<String>,
    /// What the app said it was, if it said.
    pub action: Option<Action>,
}

/// What came of a message.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[must_use = "it says what changed, to redraw, and holds the reply to send back"]
pub struct Received {
    /// What to send back to the replica it came from, in order.
    pub reply: Vec<Vec<u8>>,
    /// What changed: in the text, and anywhere else in the document. Its
    /// `send` is `None`: nothing was made here.
    pub changes: Changes,
}

/// Why an edit couldn't be made. Nothing changes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TextError {
    /// `at` is past the end of the text.
    OutOfBounds { at: usize, len: usize },
    /// `start..end` runs backwards or past the end.
    RangeOutOfBounds {
        start: usize,
        end: usize,
        len: usize,
    },
    /// `at` falls inside a `char`'s UTF-8 encoding.
    NotCharBoundary { at: usize },
    /// There's no section with that id now.
    NoSuchSection(SectionId),
    /// There's no isolate with that id now, or it doesn't reach there.
    NoSuchIsolate(IsolateId),
    /// The range takes part of an isolate and not the rest.
    CrossesIsolate,
    /// The paragraph at `at` has no line break before it to carry a kind:
    /// it's the text before the first one.
    NoBreak { at: usize },
    /// There's no map with that id in this document.
    NoSuchMap(MapId),
    /// There's no text with that id in this document.
    NoSuchText(TextId),
    /// There's no list with that id in this document.
    NoSuchList(ListId),
    /// There's no tree with that id in this document.
    NoSuchTree(TreeId),
    /// `index` is past a list's `len` items.
    IndexOutOfBounds { index: usize, len: usize },
    /// A map is set to a reference or a new container: a new text or map
    /// is [`Doc::set_text`] or [`Doc::set_map`].
    NotAPlainValue,
    /// That map isn't a tree's node in this document (#71), or isn't in
    /// its tree now (it was deleted, or is under one that was).
    NotANode(MapId),
    /// The move would put a node under itself (#71).
    UnderItself,
    /// That map isn't a thing pinned to the text in this document (#6), or
    /// isn't in a set now.
    NotAPin(MapId),
    /// A thing is pinned to no bytes: it needs one character at least.
    EmptySpan,
    /// A pinned thing's field is keyed by one of currens's own: `start` or
    /// `end` (#6).
    ReservedKey(String),
    /// A heading's level is 1 to 15.
    NotAHeadingLevel(u8),
}

/// Why a message couldn't be read: damaged, or not one of ours. Nothing
/// changes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BadMessage;

/// Why a file couldn't be opened.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OpenError {
    /// It doesn't start like a currens file (or a mamre one), or its
    /// header is damaged.
    NotAFile,
    /// It's a format version this one can't read.
    Version(u8),
}

impl fmt::Display for TextError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            TextError::OutOfBounds { at, len } => {
                write!(f, "byte {at} is past the end of {len} bytes")
            }
            TextError::RangeOutOfBounds { start, end, len } => {
                write!(f, "range {start}..{end} is out of bounds for {len} bytes")
            }
            TextError::NotCharBoundary { at } => write!(f, "byte {at} is not a char boundary"),
            TextError::NoSuchSection(id) => write!(f, "no section {}", id.0),
            TextError::NoSuchIsolate(id) => write!(f, "no isolate {:x} there", id.0),
            TextError::CrossesIsolate => write!(f, "the range takes part of an isolate"),
            TextError::NoBreak { at } => {
                write!(f, "the paragraph at byte {at} has no line break before it")
            }
            TextError::NoSuchMap(_) => write!(f, "no such map in this document"),
            TextError::NoSuchText(_) => write!(f, "no such text in this document"),
            TextError::NoSuchList(_) => write!(f, "no such list in this document"),
            TextError::NoSuchTree(_) => write!(f, "no such tree in this document"),
            TextError::IndexOutOfBounds { index, len } => {
                write!(f, "index {index} is past the list's {len} items")
            }
            TextError::NotAPlainValue => {
                write!(f, "a reference or a new container, not a plain value")
            }
            TextError::NotANode(_) => write!(f, "no such node in this document's tree"),
            TextError::UnderItself => write!(f, "a node can't go under itself"),
            TextError::NotAPin(_) => write!(f, "no such pinned thing in this document"),
            TextError::EmptySpan => write!(f, "a thing is pinned to one character at least"),
            TextError::ReservedKey(key) => write!(f, "{key:?} is a pinned thing's own field"),
            TextError::NotAHeadingLevel(l) => write!(f, "{l} isn't a heading's level (1 to 15)"),
        }
    }
}

impl std::error::Error for TextError {}

impl fmt::Display for BadMessage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "a damaged or foreign message")
    }
}

impl std::error::Error for BadMessage {}

impl fmt::Display for OpenError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            OpenError::NotAFile => write!(f, "not a currens file"),
            OpenError::Version(v) => write!(f, "format version {v}, which this can't read"),
        }
    }
}

impl std::error::Error for OpenError {}

/// The rope and its markers, edited by the CRDT's changes, noting each
/// in bytes. Positions count items: characters and markers.
struct Applying<'a, M: Measure> {
    rope: &'a mut Rope<M>,
    markers: &'a mut isolates::Markers,
    edits: &'a mut Vec<Edit>,
    /// Whether a marker came, went or moved.
    isolates: bool,
}

impl<M: Measure> Applying<'_, M> {
    /// The byte offset of item position `pos`.
    fn byte(&self, pos: usize) -> usize {
        self.rope.char_to_offset(self.markers.to_char(pos))
    }

    /// Puts `pieces` in at `pos`. Returns the text among them.
    fn put(&mut self, pos: usize, pieces: &[Piece]) -> String {
        let at = self.byte(pos);
        let mut text = String::new();
        for (i, piece) in pieces.iter().enumerate() {
            match *piece {
                Piece::Char(c) => {
                    self.markers.inserted(pos + i, 1);
                    text.push(c);
                }
                marker => {
                    self.markers.insert(pos + i, marker);
                    self.isolates = true;
                }
            }
        }
        self.rope.insert(at, &text);
        text
    }

    /// Takes the items in `range` out. Returns them.
    fn take(&mut self, range: Range<usize>) -> Vec<Piece> {
        let bytes = self.byte(range.start)..self.byte(range.end);
        let mut chars = String::with_capacity(bytes.len());
        for chunk in self.rope.slice(bytes.clone()).chunks() {
            chars.push_str(chunk);
        }
        self.rope.remove(bytes);
        let gone = self.markers.deleted(range.clone());
        self.isolates |= !gone.is_empty();
        let mut chars = chars.chars();
        let mut gone = gone.into_iter().peekable();
        (0..range.len())
            .map(|i| match gone.next_if(|&(at, _)| at == i) {
                Some((_, marker)) => marker,
                None => Piece::Char(chars.next().expect("a character for every other item")),
            })
            .collect()
    }
}

impl<M: Measure> Sequence<Piece> for Applying<'_, M> {
    fn insert(&mut self, pos: usize, items: &[Piece]) {
        let at = self.byte(pos);
        let text = self.put(pos, items);
        if !text.is_empty() {
            self.edits.push(Edit::Insert { at, text });
        }
    }

    fn delete(&mut self, range: Range<usize>) {
        let bytes = self.byte(range.start)..self.byte(range.end);
        self.take(range);
        if !bytes.is_empty() {
            self.edits.push(Edit::Delete { range: bytes });
        }
    }

    fn move_range(&mut self, range: Range<usize>, to: usize) {
        let bytes = self.byte(range.start)..self.byte(range.end);
        let to_byte = self.byte(to);
        let moved = self.take(range.clone());
        let at = if to > range.start {
            to - range.len()
        } else {
            to
        };
        let text = self.put(at, &moved);
        // Markers alone moving, or text moving only past markers, leaves
        // the text as it was. Otherwise it's a delete and an insert, as a
        // move made now is (#68): this is a range move from a history made
        // before them.
        if bytes.is_empty() || (bytes.start..=bytes.end).contains(&to_byte) {
            self.isolates = true;
        } else {
            let at = if to_byte > bytes.start {
                to_byte - bytes.len()
            } else {
                to_byte
            };
            self.edits.push(Edit::Delete { range: bytes });
            self.edits.push(Edit::Insert { at, text });
        }
    }

    /// A move or mark discarded: where its text is now, in bytes. Only
    /// markers there is no text; everything deleted, no ranges.
    fn lost(&mut self, _op: Lv, _lost_to: Option<Lv>, ranges: &[Range<usize>]) {
        let ranges = ranges
            .iter()
            .map(|r| self.byte(r.start)..self.byte(r.end))
            .filter(|r| !r.is_empty())
            .collect();
        self.edits.push(Edit::Lost { ranges });
    }
}

/// The character `item` carries on: the first a chain of moves copied it
/// from (#68), or itself. A section's id is its heading's root, so it's the
/// same through every move.
fn root(books: &Accountant, item: Lv) -> Lv {
    let mut x = item;
    while let Some(source) = books.moved_from(x) {
        x = source;
    }
    x
}

/// Byte `at`, carried through `edits`: where that spot is after them. A
/// spot inside a delete goes to where the delete was; one an insert lands
/// on stays before it.
fn through(mut at: usize, edits: &[Edit]) -> usize {
    for edit in edits {
        match edit {
            Edit::Insert { at: i, text } if *i < at => at += text.len(),
            Edit::Delete { range } if range.start < at => {
                at = range.start.max(at.saturating_sub(range.len()));
            }
            _ => {}
        }
    }
    at
}

/// A run of copies' two sides: the copies, and their sources.
fn sides(r: Copied) -> [Range<Lv>; 2] {
    [r.copy..r.copy + r.len, r.source..r.source + r.len]
}

/// Which of `range`'s items `pieces` (sorted, apart) hold: offsets into
/// it, sorted and apart.
fn offsets(pieces: &[(Range<Lv>, usize)], range: &Range<Lv>) -> Vec<Range<usize>> {
    pieces
        .iter()
        .filter_map(|(p, _)| {
            let (a, b) = (p.start.max(range.start), p.end.min(range.end));
            (a < b).then(|| a - range.start..b - range.start)
        })
        .collect()
}

/// `a` without `b`: both sorted and apart.
fn minus(a: &[Range<usize>], b: &[Range<usize>]) -> Vec<Range<usize>> {
    let mut out = Vec::new();
    for r in a {
        let mut start = r.start;
        for x in b.iter().filter(|x| x.start < r.end && x.end > r.start) {
            if x.start > start {
                out.push(start..x.start);
            }
            start = start.max(x.end);
        }
        if start < r.end {
            out.push(start..r.end);
        }
    }
    out
}

/// What `a` and `b` (sorted, apart) both hold.
fn and(a: &[Range<usize>], b: &[Range<usize>]) -> Vec<Range<usize>> {
    let mut out = Vec::new();
    for r in a {
        for x in b {
            let (s, e) = (r.start.max(x.start), r.end.min(x.end));
            if s < e {
                out.push(s..e);
            }
        }
    }
    out.sort_unstable_by_key(|r| r.start);
    out
}

/// Puts the CRDT's `changes` into the rope and markers: the edits they
/// make.
fn apply<M: Measure>(
    rope: &mut Rope<M>,
    markers: &mut isolates::Markers,
    books: &Accountant,
    changes: &[Change<'_, Piece>],
) -> Vec<Edit> {
    let mut edits = Vec::new();
    let mut changed = false;
    for change in changes {
        if let Change::Mark { item, pos, level } = *change {
            let at = pos.map(|p| rope.char_to_offset(markers.to_char(p)));
            edits.push(Edit::Section {
                section: SectionId(root(books, item)),
                at,
                level,
            });
            continue;
        }
        let mut doc = Applying {
            rope,
            markers,
            edits: &mut edits,
            isolates: false,
        };
        change.apply(&mut doc);
        changed |= doc.isolates;
    }
    if changed {
        edits.push(Edit::Isolates);
    }
    edits
}

/// One text of a document, as it is now: its rope, the isolates' markers
/// the rope leaves out, its books, and how many anchors watch each of its
/// characters. The content's books are the document's, and hold every
/// writer's undo history.
pub(crate) struct TextState<M: Measure> {
    pub(crate) rope: Rope<M>,
    /// The sequence's markers, which the rope leaves out: where the
    /// isolates open and close.
    pub(crate) markers: isolates::Markers,
    pub(crate) books: Accountant,
    /// How many anchors watch each character.
    pub(crate) watchers: HashMap<Lv, usize>,
}

impl<M: Measure> TextState<M> {
    pub(crate) fn new() -> Self {
        TextState {
            rope: Rope::new(),
            markers: isolates::Markers::default(),
            books: Accountant::new(),
            watchers: HashMap::new(),
        }
    }

    fn len(&self) -> usize {
        self.rope.len()
    }

    pub(crate) fn check_at(&self, at: usize) -> Result<(), TextError> {
        if at > self.len() {
            return Err(TextError::OutOfBounds { at, len: self.len() });
        }
        if !self.rope.is_char_boundary(at) {
            return Err(TextError::NotCharBoundary { at });
        }
        Ok(())
    }

    pub(crate) fn check_range(&self, range: &Range<usize>) -> Result<(), TextError> {
        if range.start > range.end || range.end > self.len() {
            return Err(TextError::RangeOutOfBounds {
                start: range.start,
                end: range.end,
                len: self.len(),
            });
        }
        self.check_at(range.start)?;
        self.check_at(range.end)
    }

    pub(crate) fn chars(&self, range: &Range<usize>) -> Range<usize> {
        self.rope.offset_to_char(range.start)..self.rope.offset_to_char(range.end)
    }

    /// The byte offset of item position `pos`.
    pub(crate) fn byte_of(&self, pos: usize) -> usize {
        self.rope.char_to_offset(self.markers.to_char(pos))
    }

    /// The byte at `at`, if there's one.
    fn byte_at(&self, at: usize) -> Option<u8> {
        (at < self.len()).then(|| self.rope.slice(at..at + 1).to_string().as_bytes()[0])
    }
}

/// A text of a [`Doc`], to read: the content
/// ([`Doc::content`]) or another ([`Doc::text`]).
pub struct TextRef<'a, M: Measure = Plain> {
    pub(crate) doc: &'a Doc<M>,
    /// `None`: the content.
    pub(crate) text: Option<Lv>,
}

impl<M: Measure> Clone for TextRef<'_, M> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<M: Measure> Copy for TextRef<'_, M> {}

/// A text of a [`Doc`], to edit: the content
/// ([`Doc::content_mut`]) or another ([`Doc::text_mut`]). Every edit is
/// recorded in the history as it's made, and returns what it changed. Read
/// it, between edits, through [`read`](Self::read).
pub struct TextMut<'a, M: Measure = Plain> {
    pub(crate) doc: &'a mut Doc<M>,
    /// `None`: the content.
    pub(crate) text: Option<Lv>,
}

impl<'a, M: Measure> TextRef<'a, M> {
    fn st(&self) -> &'a TextState<M> {
        self.doc.st(self.text)
    }

    /// Its id: `None` for the content, which has none of its own.
    pub fn id(&self) -> Option<TextId> {
        self.text.map(TextId)
    }

    /// The text.
    pub fn rope(&self) -> &'a Rope<M> {
        &self.st().rope
    }

    /// Its length in bytes.
    pub fn len(&self) -> usize {
        self.st().len()
    }

    pub fn is_empty(&self) -> bool {
        self.st().rope.is_empty()
    }

    /// The text in `range`: a rope of its own, sharing this one's chunks.
    pub fn slice(&self, range: Range<usize>) -> Result<Rope<M>, TextError> {
        self.st().check_range(&range)?;
        Ok(self.st().rope.slice(range))
    }

    /// The sections the text shows, in order.
    pub fn sections(&self) -> Vec<Section> {
        self.doc.sections_of(self.text)
    }

    /// Where section `id` runs: from its first character to the next
    /// section at its level or above, or the end. `None` if it isn't a
    /// section now: unmarked, or its first character deleted and the
    /// outline's policy folds it (by default a section whose heading is
    /// deleted stays, headless, at its place).
    pub fn section_range(&self, id: SectionId) -> Option<Range<usize>> {
        self.doc.section_range_of(self.text, id)
    }

    /// Where `anchor` is now, in bytes: just before the character that was
    /// after it, or if that's gone, just after the one before; at the start
    /// or the end if it was there and its one neighbour is gone. `None` if
    /// both its characters are deleted (an undo can bring them back).
    pub fn position(&self, anchor: &Anchor) -> Option<usize> {
        self.doc.position_in(self.text, anchor)
    }
}

impl<M: Measure> fmt::Display for TextRef<'_, M> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for chunk in self.st().rope.chunks() {
            f.write_str(chunk)?;
        }
        Ok(())
    }
}

impl<'a, M: Measure> TextMut<'a, M> {
    /// The text as it is now, to read.
    pub fn read(&self) -> TextRef<'_, M> {
        TextRef { doc: self.doc, text: self.text }
    }

    /// Its id: `None` for the content, which has none of its own.
    pub fn id(&self) -> Option<TextId> {
        self.text.map(TextId)
    }

    /// Puts `text` in at byte `at`. Where an isolate starts or ends
    /// there, the text goes outside it: [`insert_in`](Self::insert_in)
    /// puts it inside.
    pub fn insert(&mut self, at: usize, text: &str) -> Result<Changes, TextError> {
        let t = self.text;
        self.doc.local_edits(t, |d| d.insert_step(t, at, text))
    }

    /// Takes out the text in `range`. An isolate goes with it if all of
    /// the isolate does; one that only starts or ends in the range keeps
    /// what's left of it.
    pub fn delete(&mut self, range: Range<usize>) -> Result<Changes, TextError> {
        let t = self.text;
        self.doc.local_edits(t, |d| d.delete_step(t, range))
    }

    /// Replaces the text in `range` with `text`.
    pub fn replace(&mut self, range: Range<usize>, text: &str) -> Result<Changes, TextError> {
        let t = self.text;
        self.doc.local_edits(t, |d| d.replace_step(t, range, text))
    }

    /// Moves the text in `range` to byte `to` (an offset before the move).
    /// A move is a delete and then an insert of the same text, one undo
    /// step, and that's what the edits say (#68). What's on the text goes
    /// with it: anchors in it, its sections (with their ids) and paragraph
    /// kinds, here and on every replica, by a record of where the new text
    /// came from. Undo brings back the original characters, and with them
    /// everything where it was.
    ///
    /// At the same time as someone else: their typing inside the range
    /// isn't lost, but stays where the text was (an editor might say so),
    /// and text two writers both moved shows twice. A move to inside
    /// itself, or to where it is, does nothing.
    ///
    /// An isolate goes along if all of it moves. Text that leaves its
    /// isolate behind keeps the direction it was set in: it's made an
    /// isolate of that direction where it lands, unless it lands in one.
    pub fn move_text(&mut self, range: Range<usize>, to: usize) -> Result<Changes, TextError> {
        let t = self.text;
        self.doc.local_edits(t, |d| d.move_text_step(t, range, to))
    }

    /// Makes the text `incoming`, edited outside currens (#35): its content
    /// is matched against the text (see `reconcile.rs`), what matches keeps
    /// its characters, so their anchors, sections and history, and the
    /// rest is ordinary edits, made here and recorded. A paragraph moved
    /// elsewhere is moved (a delete and an insert, with what's on it going
    /// along: see [`move_text`](Self::move_text)), not retyped. The edits
    /// say what it did.
    pub fn reconcile(&mut self, incoming: &str) -> Changes {
        let t = self.text;
        self.doc
            .local_edits(t, |d| Ok(d.reconcile_step(t, incoming)))
            .expect("reconciling always works")
    }

    /// Makes the character at byte `at` start a section at `level` (0: no
    /// section). Returns its id, the same through every edit and merge.
    pub fn mark_section(&mut self, at: usize, level: u8) -> Result<(SectionId, Changes), TextError> {
        let t = self.text;
        self.doc.local(t, |d| d.mark_section_step(t, at, level))
    }

    /// Moves section `id`, subsections and all, to byte `to`.
    ///
    /// Whole lines move, so lines never run together (#7, question 3):
    ///
    /// - Marked on a line's first letter, a section in a text that
    ///   doesn't end with a newline still ends with one, implied, as in
    ///   Vim. The last section moved earlier takes the newline before it
    ///   along to end it; a section moved to the end puts its newline
    ///   before itself. Two moves, in one step.
    /// - By paragraph kind, a section starts with its break. Moved to the
    ///   very start, before a first paragraph with no break of its own,
    ///   it gives that paragraph one, a plain one, in the same step.
    pub fn move_section(&mut self, id: SectionId, to: usize) -> Result<Changes, TextError> {
        let t = self.text;
        let range = self.doc.section_range_of(t, id).ok_or(TextError::NoSuchSection(id))?;
        self.doc.local_edits(t, |d| d.move_section_step(t, range, to))
    }

    /// Moves section `id`, subsections and all, to byte `to`, as a heading
    /// at `level` (1 to 15): its subsections keep their depth under it,
    /// going as many levels up or down, though none deeper than 15. For an
    /// outline that re-levels what it moves (#7, question 2: a setting of
    /// the editor's); [`move_section`](Self::move_section) keeps levels as
    /// they are. One step: one undo puts back both where it was and its
    /// levels. A move to where it is only re-levels it.
    pub fn move_section_at_level(&mut self, id: SectionId, to: usize, level: u8) -> Result<Changes, TextError> {
        if !Kind::of(level).is_heading() {
            return Err(TextError::NotAHeadingLevel(level));
        }
        let t = self.text;
        let range = self.doc.section_range_of(t, id).ok_or(TextError::NoSuchSection(id))?;
        let was = self
            .doc
            .sections_of(t)
            .into_iter()
            .find(|s| s.id == id)
            .map(|s| s.level)
            .filter(|&l| Kind::of(l).is_heading())
            .ok_or(TextError::NoSuchSection(id))?;
        self.doc.st(t).check_at(to)?;
        self.doc.local_edits(t, |d| {
            let mut edits = d.move_section_step(t, range, to)?;
            let moved = d.section_range_of(t, id).expect("a section moves whole");
            let shift = |l: u8| (l as i16 + level as i16 - was as i16).clamp(1, 15) as u8;
            let headings: Vec<(usize, u8)> = d
                .sections_of(t)
                .into_iter()
                .filter(|s| moved.contains(&s.at) && s.start == crate::Start::Heading)
                .filter(|s| Kind::of(s.level).is_heading() && shift(s.level) != s.level)
                .map(|s| (s.at, shift(s.level)))
                .collect();
            for (at, level) in headings {
                edits.extend(d.mark_section_step(t, at, level)?.1);
            }
            Ok(edits)
        })
    }

    /// An anchor at byte `at`: between the characters either side of it,
    /// wherever they go.
    pub fn anchor(&mut self, at: usize) -> Result<Anchor, TextError> {
        self.doc.anchor_in(self.text, at)
    }

    /// Lets `anchor` go.
    pub fn release(&mut self, anchor: Anchor) {
        for item in [anchor.before, anchor.after].into_iter().flatten() {
            self.doc.unwatch(self.text, item);
        }
    }
}

impl<M: Measure> Doc<M> {
    /// Brings text `t` and its books up to `to` (everything in the
    /// history, after a local event the CRDT decides the effect of),
    /// noting edits.
    pub(crate) fn catch_up(&mut self, t: Option<Lv>, to: &[Lv]) -> Vec<Edit> {
        let (st, log, _) = self.parts(t);
        let changes = st.books.merge(log.text_view(t), to);
        apply(&mut st.rope, &mut st.markers, &st.books, &changes)
    }

    /// As [`catch_up`](Self::catch_up), for events from `fresh` on, not
    /// merged yet: the moves among them, undone or redone, are hinted
    /// ([`Edit::Moved`]).
    pub(crate) fn catch_up_hinting(&mut self, t: Option<Lv>, fresh: Lv, to: &[Lv]) -> Vec<Edit> {
        let runs = self.st(t).books.moves_among(self.log.text_view(t), fresh..self.log.len());
        let sides: Vec<Range<Lv>> = runs.iter().flat_map(|&r| sides(r)).collect();
        let before = self.bytes_shown(t, &sides);
        let mut edits = self.catch_up(t, to);
        let hints = self.hints(t, &runs, &before, &edits);
        edits.extend(hints);
        edits
    }

    /// The pieces of `items` that show in text `t`, each with the byte it
    /// starts at.
    fn bytes_shown(&self, t: Option<Lv>, items: &[Range<Lv>]) -> Vec<(Range<Lv>, usize)> {
        if items.is_empty() {
            return Vec::new();
        }
        let st = self.st(t);
        st.books
            .identities()
            .shown(items)
            .into_iter()
            .map(|(r, pos)| (r, st.byte_of(pos)))
            .collect()
    }

    /// The bytes inserts `items` hold.
    fn item_bytes(&self, items: Range<Lv>) -> usize {
        items
            .map(|x| match self.log.view().op_raw(x) {
                crate::Op::Insert {
                    item: Piece::Char(c),
                    ..
                } => c.len_utf8(),
                _ => 0,
            })
            .sum()
    }

    /// The moves `runs` made in text `t`, now `edits` are made: of each
    /// run, a side that showed `before` (pieces, with their bytes) and
    /// doesn't now, whose other side shows now and didn't, went there. One
    /// hint for each stretch of what arrived, in the text as `edits` leave
    /// it.
    fn hints(&self, t: Option<Lv>, runs: &[Copied], before: &[(Range<Lv>, usize)], edits: &[Edit]) -> Vec<Edit> {
        if runs.is_empty() {
            return Vec::new();
        }
        let st = self.st(t);
        let all: Vec<Range<Lv>> = runs.iter().flat_map(|&r| sides(r)).collect();
        let now = st.books.identities().shown(&all);
        let mut out: Vec<(usize, Range<usize>)> = Vec::new();
        for &r in runs {
            let [cp, src] = sides(r);
            for (gone, came) in [(src.clone(), cp.clone()), (cp, src)] {
                let arrived = and(
                    &minus(&offsets(before, &gone), &offsets(&now, &gone)),
                    &minus(&offsets(&now, &came), &offsets(before, &came)),
                );
                for k in arrived {
                    let want = came.start + k.start..came.start + k.end;
                    for (piece, pos) in &now {
                        let (a, b) = (piece.start.max(want.start), piece.end.min(want.end));
                        if a >= b {
                            continue;
                        }
                        let first = pos + (a - piece.start);
                        let to = st.byte_of(first)..st.byte_of(first + (b - a));
                        // Where the side that went was: its piece's byte,
                        // and what of the piece came before it.
                        let x = gone.start + (a - came.start);
                        let (p, byte) = before
                            .iter()
                            .find(|(p, _)| p.contains(&x))
                            .expect("what went showed before");
                        let was = byte + self.item_bytes(p.start..x);
                        if !to.is_empty() {
                            out.push((through(was, edits), to));
                        }
                    }
                }
            }
        }
        // Pieces of one move, split into runs, join up.
        out.sort_unstable_by_key(|(from, to)| (to.start, to.end, *from));
        out.dedup();
        let mut joined: Vec<(usize, Range<usize>)> = Vec::new();
        for (from, to) in out {
            match joined.last_mut() {
                Some((f, t)) if t.end == to.start && *f == from => t.end = to.end,
                _ => joined.push((from, to)),
            }
        }
        joined
            .into_iter()
            .map(|(from, to)| Edit::Moved { from, to })
            .collect()
    }

    pub(crate) fn insert_step(&mut self, t: Option<Lv>, at: usize, text: &str) -> Result<Vec<Edit>, TextError> {
        let st = self.st(t);
        st.check_at(at)?;
        let c = st.rope.offset_to_char(at);
        let pos = st.markers.place(c, None).expect("somewhere at every offset");
        Ok(self.insert_at(t, pos, at, text))
    }

    /// Puts `text` in at item position `pos` of text `t`, which is byte
    /// `at`.
    pub(crate) fn insert_at(&mut self, t: Option<Lv>, pos: usize, at: usize, text: &str) -> Vec<Edit> {
        if text.is_empty() {
            return Vec::new();
        }
        let (st, log, me) = self.parts(t);
        st.rope.insert(at, text);
        st.markers.inserted(pos, text.chars().count());
        let v = log.add_insert(t, me, &log.version().to_vec(), pos, text.chars().map(Piece::Char));
        st.books.record(log.text_view(t), &v);
        vec![Edit::Insert {
            at,
            text: text.to_owned(),
        }]
    }

    pub(crate) fn delete_step(&mut self, t: Option<Lv>, range: Range<usize>) -> Result<Vec<Edit>, TextError> {
        let st = self.st(t);
        st.check_range(&range)?;
        if range.is_empty() {
            return Ok(Vec::new());
        }
        let chars = st.chars(&range);
        // Every item from the first marker at the range's start to the
        // last at its end, but for the markers of isolates that reach
        // outside it: runs of items, last first.
        let span = st.markers.first_at(chars.start)..st.markers.last_at(chars.end);
        let within = |pos: usize| span.start <= pos && pos < span.end;
        let mut stay: Vec<usize> = st
            .markers
            .unpaired(&span)
            .into_iter()
            .chain(
                st.markers
                    .shown()
                    .into_iter()
                    .filter(|s| within(s.open) != within(s.close))
                    .map(|s| if within(s.open) { s.open } else { s.close }),
            )
            .collect();
        stay.sort_unstable();
        stay.dedup();
        let mut runs = Vec::new();
        let mut from = span.start;
        for &pos in &stay {
            if pos > from {
                runs.push(from..pos);
            }
            from = pos + 1;
        }
        if span.end > from {
            runs.push(from..span.end);
        }
        let mut isolates = false;
        let (st, log, me) = self.parts(t);
        for run in runs.into_iter().rev() {
            let v = log.add_delete(t, me, &log.version().to_vec(), run.clone());
            st.books.record(log.text_view(t), &v);
            isolates |= !st.markers.deleted(run).is_empty();
        }
        st.rope.remove(range.clone());
        let mut edits = vec![Edit::Delete { range }];
        if isolates {
            edits.push(Edit::Isolates);
        }
        Ok(edits)
    }

    fn replace_step(&mut self, t: Option<Lv>, range: Range<usize>, text: &str) -> Result<Vec<Edit>, TextError> {
        self.st(t).check_range(&range)?;
        let mut edits = self.delete_step(t, range.clone())?;
        edits.extend(self.insert_step(t, range.start, text)?);
        Ok(edits)
    }

    fn move_text_step(&mut self, t: Option<Lv>, range: Range<usize>, to: usize) -> Result<Vec<Edit>, TextError> {
        let st = self.st(t);
        st.check_range(&range)?;
        st.check_at(to)?;
        if range.is_empty() || (range.start..=range.end).contains(&to) {
            return Ok(Vec::new());
        }
        let chars = st.chars(&range);
        let stretches = st.markers.stretches(&chars);
        let to = st.rope.offset_to_char(to);
        // Text all from one isolate, put at that isolate's edge, stays
        // in it.
        let home = match stretches.first() {
            Some(&(_, Some((id, _)))) if stretches.iter().all(|(_, from)| from.map(|f| f.0) == Some(id)) => Some(id),
            _ => None,
        };
        let to = home
            .and_then(|id| st.markers.place(to, Some(id)))
            .or_else(|| st.markers.place(to, None))
            .expect("somewhere at every offset");
        let there = st.markers.direction_at(to);
        let earlier = stretches.first().is_some_and(|(s, _)| to <= s.start);
        // The last stretch first, each to just before the one moved
        // before it, so they land in order. A marker between two of them
        // stays where it is.
        let mut edits = Vec::new();
        let mut at = to;
        let mut moved = 0;
        for (items, _) in stretches.iter().rev() {
            // Moved earlier, what's gone ahead has pushed this one along.
            let shift = if earlier { moved } else { 0 };
            let items = items.start + shift..items.end + shift;
            edits.extend(self.move_items(t, items.clone(), at));
            moved += items.len();
            if !earlier {
                at -= items.len();
            }
        }
        // They're together now, from `at`. Each that left an isolate
        // behind is made one of its direction, unless it's landed in one:
        // last first again, so the places of the ones before hold.
        let mut end = at + moved;
        let mut wrapped = false;
        for (items, direction) in stretches.iter().rev() {
            let landed = end - items.len()..end;
            end = landed.start;
            let Some((_, direction)) = *direction else {
                continue;
            };
            let markers = &self.st(t).markers;
            let text = markers.to_char(landed.start) < markers.to_char(landed.end);
            if there != Some(direction) && text {
                self.wrap(t, landed, direction);
                wrapped = true;
            }
        }
        if wrapped && edits.last() != Some(&Edit::Isolates) {
            edits.push(Edit::Isolates);
        }
        Ok(edits)
    }

    /// Moves the items at `items` of text `t` to item position `to`
    /// (before the move, outside them): a delete, and a paste of what it
    /// deleted, whose lineage is what's watched on them follows (#68).
    /// Section marks on them are taken off the originals and put on the
    /// copies. The caller makes it one step.
    fn move_items(&mut self, t: Option<Lv>, items: Range<usize>, to: usize) -> Vec<Edit> {
        let books = &self.st(t).books;
        let sources: Vec<Lv> = items.clone().map(|p| books.identities().item(p)).collect();
        let marks: Vec<(usize, u8)> = sources
            .iter()
            .enumerate()
            .filter_map(|(k, &s)| Some((k, books.level(s))).filter(|&(_, l)| l > 0))
            .collect();
        let before = self.bytes_shown(
            t,
            &Copied::runs(sources.iter().map(|&s| (s, s)))
                .into_iter()
                .map(|r| r.source..r.source + r.len)
                .collect::<Vec<_>>(),
        );
        let mut edits = Vec::new();
        for &(k, _) in &marks {
            let (log, me) = (&mut self.log, self.me);
            let v = log.add_mark(t, me, &log.version().to_vec(), items.start + k, 0);
            edits.extend(self.catch_up(t, &v));
        }
        let (log, me) = (&mut self.log, self.me);
        let v = log.add_delete(t, me, &log.version().to_vec(), items.clone());
        edits.extend(self.catch_up(t, &v));
        let at = if to > items.start { to - items.len() } else { to };
        let first = self.log.len();
        let (log, me) = (&mut self.log, self.me);
        let v = log.add_paste(t, me, &log.version().to_vec(), at, &sources);
        edits.extend(self.catch_up(t, &v));
        let runs = self.log.view().copied(first..first + items.len());
        for &(k, level) in &marks {
            let (log, me) = (&mut self.log, self.me);
            let v = log.add_mark(t, me, &log.version().to_vec(), at + k, level);
            edits.extend(self.catch_up(t, &v));
        }
        let hints = self.hints(t, &runs, &before, &edits);
        edits.extend(hints);
        edits
    }

    fn reconcile_step(&mut self, t: Option<Lv>, incoming: &str) -> Vec<Edit> {
        use reconcile::Piece;
        let old = self.st(t).rope.to_string();
        let pieces = reconcile::plan(&old, incoming);
        let mut edits = Vec::new();
        // What goes: what no piece keeps, from the end.
        let mut kept: Vec<Range<usize>> = pieces
            .iter()
            .filter_map(|p| match p {
                Piece::Old(r) => Some(r.clone()),
                Piece::New(_) => None,
            })
            .collect();
        kept.sort_unstable_by_key(|r| r.start);
        let mut gone = Vec::new();
        let mut at = 0;
        for r in &kept {
            if r.start > at {
                gone.push(at..r.start);
            }
            at = r.end;
        }
        if at < old.len() {
            gone.push(at..old.len());
        }
        for r in gone.iter().rev() {
            edits.extend(self.delete_step(t, r.clone()).expect("in the text"));
        }
        // The kept pieces as they are now, in the text's order, and as
        // they should be. Those in the longest run in both orders stay;
        // each other goes after the one that should come before it.
        let shift = |p: usize| p - gone.iter().filter(|g| g.end <= p).map(|g| g.len()).sum::<usize>();
        let now: Vec<(usize, usize)> = kept.iter().map(|r| (shift(r.start), r.len())).collect();
        let want: Vec<usize> = pieces
            .iter()
            .filter_map(|p| match p {
                Piece::Old(r) => Some(kept.binary_search_by_key(&r.start, |k| k.start).expect("kept")),
                Piece::New(_) => None,
            })
            .collect();
        let order: Vec<(usize, usize)> = want.iter().enumerate().map(|(t, &k)| (k, t)).collect();
        let stay: std::collections::HashSet<usize> = lis_by_first(&order).into_iter().map(|t| want[t]).collect();
        // Where each kept piece is in `now` (by its index in `kept`).
        let mut seq: Vec<usize> = (0..kept.len()).collect();
        for w in 0..want.len() {
            let k = want[w];
            if stay.contains(&k) {
                continue;
            }
            let from = seq.iter().position(|&x| x == k).expect("kept");
            let start: usize = seq[..from].iter().map(|&x| now[x].1).sum();
            let range = start..start + now[k].1;
            // After the piece that should come before it, or first.
            let to = match w.checked_sub(1).map(|p| want[p]) {
                Some(prev) => {
                    let i = seq.iter().position(|&x| x == prev).expect("kept");
                    seq[..=i].iter().map(|&x| now[x].1).sum::<usize>()
                }
                None => 0,
            };
            if to != range.start && to != range.end {
                edits.extend(self.move_text_step(t, range.clone(), to).expect("in the text"));
            }
            seq.remove(from);
            let at = match w.checked_sub(1).map(|p| want[p]) {
                Some(prev) => seq.iter().position(|&x| x == prev).expect("kept") + 1,
                None => 0,
            };
            seq.insert(at, k);
        }
        // What comes: the new text, where it goes.
        let mut at = 0;
        for p in &pieces {
            match p {
                Piece::Old(r) => at += r.len(),
                Piece::New(r) => {
                    edits.extend(self.insert_step(t, at, &incoming[r.clone()]).expect("in the text"));
                    at += r.len();
                }
            }
        }
        debug_assert_eq!(self.st(t).rope.to_string(), incoming);
        edits
    }

    pub(crate) fn mark_section_step(
        &mut self,
        t: Option<Lv>,
        at: usize,
        level: u8,
    ) -> Result<(SectionId, Vec<Edit>), TextError> {
        let st = self.st(t);
        st.check_at(at)?;
        if at == st.len() {
            return Err(TextError::OutOfBounds { at, len: st.len() });
        }
        let pos = st.markers.last_at(st.rope.offset_to_char(at));
        let item = st.books.identities().item(pos);
        let (st, log, me) = self.parts(t);
        let v = log.add_mark(t, me, &log.version().to_vec(), pos, level);
        let id = SectionId(root(&st.books, item));
        Ok((id, self.catch_up(t, &v)))
    }

    pub(crate) fn sections_of(&self, t: Option<Lv>) -> Vec<Section> {
        let st = self.st(t);
        self.section_items(t)
            .into_iter()
            .map(|(id, s)| Section {
                id,
                at: st.byte_of(s.pos),
                level: s.level,
                start: s.start,
            })
            .collect()
    }

    /// The outline's sections, each with its id: its heading's root (see
    /// [`root`]), so a moved section keeps it. Where two show with one
    /// root (two writers moved it at once), the first keeps it and the
    /// rest go by their headings.
    fn section_items(&self, t: Option<Lv>) -> Vec<(SectionId, crate::Section)> {
        let books = &self.st(t).books;
        let mut seen = std::collections::HashSet::new();
        books
            .sections()
            .into_iter()
            .map(|s| {
                let r = root(books, s.item);
                let id = if seen.insert(r) { r } else { s.item };
                (SectionId(id), s)
            })
            .collect()
    }

    pub(crate) fn section_range_of(&self, t: Option<Lv>, id: SectionId) -> Option<Range<usize>> {
        let item = self
            .section_items(t)
            .into_iter()
            .find(|(s, _)| *s == id)
            .map_or(id.0, |(_, s)| s.item);
        let st = self.st(t);
        let r = st.books.section_range(item)?;
        Some(st.byte_of(r.start)..st.byte_of(r.end))
    }

    /// Moves the section at bytes `range` of text `t` to byte `to`, whole
    /// lines, as [`TextMut::move_section`] says.
    fn move_section_step(&mut self, t: Option<Lv>, range: Range<usize>, to: usize) -> Result<Vec<Edit>, TextError> {
        let st = self.st(t);
        st.check_range(&range)?;
        st.check_at(to)?;
        let len = st.len();
        let ends_open = len > 0 && st.byte_at(len - 1) != Some(b'\n');
        let by_break = st.byte_at(range.start) == Some(b'\n');
        let mut edits = self.move_text_step(t, range.clone(), to)?;
        if edits.is_empty() {
            return Ok(edits);
        }
        let n = range.len();
        let byte_at = |d: &Self, at| d.st(t).byte_at(at);
        if by_break {
            // Its break leads: before a first paragraph with none, that
            // paragraph needs one.
            if to == 0 && byte_at(self, n).is_some_and(|b| b != b'\n') {
                edits.extend(self.insert_step(t, n, "\n")?);
            }
        } else if ends_open && byte_at(self, len - 1) == Some(b'\n') {
            if range.end == len && to < range.start {
                // The last line, its newline implied: the one before it,
                // now the text's last byte, goes to end it.
                edits.extend(self.move_text_step(t, len - 1..len, to + n)?);
            } else if to == len {
                // To the end of a text with its last newline implied: its
                // own newline, now the text's last byte, goes before it.
                edits.extend(self.move_text_step(t, len - 1..len, len - n)?);
            }
        }
        Ok(edits)
    }

    fn watch(&mut self, t: Option<Lv>, pos: usize) -> Lv {
        let st = self.st_mut(t);
        let item = st.books.watch(pos);
        *st.watchers.entry(item).or_default() += 1;
        item
    }

    fn unwatch(&mut self, t: Option<Lv>, item: Lv) {
        let st = self.st_mut(t);
        if let Some(n) = st.watchers.get_mut(&item) {
            *n -= 1;
            if *n == 0 {
                st.watchers.remove(&item);
                st.books.unwatch(item);
            }
        }
    }

    fn anchor_in(&mut self, t: Option<Lv>, at: usize) -> Result<Anchor, TextError> {
        let st = self.st(t);
        st.check_at(at)?;
        let pos = st.rope.offset_to_char(at);
        let chars = st.books.len() - st.markers.len();
        // The characters either side, wherever they are among the items.
        let before = pos.checked_sub(1).map(|p| st.markers.last_at(p));
        let after = (pos < chars).then(|| st.markers.last_at(pos));
        let before = before.map(|p| self.watch(t, p));
        let after = after.map(|p| self.watch(t, p));
        Ok(Anchor { before, after })
    }

    fn position_in(&self, t: Option<Lv>, anchor: &Anchor) -> Option<usize> {
        let st = self.st(t);
        // Where each side is, following moves (#68).
        let at = |item: Option<Lv>| {
            item.and_then(|i| match st.books.follow(i) {
                Follow::Here(p) | Follow::Moved(p) => Some(p),
                Follow::Ambiguous(_) | Follow::Gone => None,
            })
        };
        let pos = if let Some(p) = at(anchor.after) {
            st.markers.to_char(p)
        } else if let Some(p) = at(anchor.before) {
            st.markers.to_char(p) + 1
        } else {
            match (anchor.before, anchor.after) {
                // It was at the start: it still is.
                (None, _) => 0,
                // At the end.
                (Some(_), None) => st.books.len() - st.markers.len(),
                (Some(_), Some(_)) => return None,
            }
        };
        Some(st.rope.char_to_offset(pos))
    }
}

/// The longest run of `pairs` in order by their first: the seconds of its
/// pairs, which must be in order already.
fn lis_by_first(pairs: &[(usize, usize)]) -> Vec<usize> {
    let mut tops: Vec<usize> = Vec::new();
    let mut prev: Vec<Option<usize>> = vec![None; pairs.len()];
    for (k, &(i, _)) in pairs.iter().enumerate() {
        let p = tops.partition_point(|&t| pairs[t].0 < i);
        prev[k] = p.checked_sub(1).map(|q| tops[q]);
        if p == tops.len() {
            tops.push(k);
        } else {
            tops[p] = k;
        }
    }
    let mut out = Vec::new();
    let mut at = tops.last().copied();
    while let Some(k) = at {
        out.push(pairs[k].1);
        at = prev[k];
    }
    out.reverse();
    out
}

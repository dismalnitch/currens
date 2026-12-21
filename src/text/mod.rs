//! Collaborative text: a [`Rope`] that many writers edit at once, kept by
//! currens.
//!
//! A [`Text`] is one writer's replica of a document. The editor edits it in
//! UTF-8 byte offsets, as it would a `str`: [`insert`](Text::insert),
//! [`delete`](Text::delete), [`replace`](Text::replace),
//! [`move_text`](Text::move_text), and sections with
//! [`mark_section`](Text::mark_section). Every edit is recorded in the
//! history as it's made, and returns what it did to the text as
//! [`Edit`]s. [`undo`](Text::undo) and [`redo`](Text::redo) go a step
//! at a time: each edit is one, or the editor groups several with
//! [`begin_group`](Text::begin_group).
//!
//! Replicas talk in messages: plain bytes, carried however the editor
//! likes (a socket, a relay, a file). [`hello`](Text::hello) says what a
//! replica has; [`receive`](Text::receive) takes a message from another,
//! brings the text up to date, and hands back what to send in answer and
//! what changed, as [`Edit`]s, so the editor can update its layout and
//! carets. Messages can arrive late, twice, out of order or
//! not at all: saying hello again now and then is all it takes to catch
//! up. Every replica that has seen the same edits shows the same text.
//!
//! What stays put through other writers' edits: [`Anchor`]s (carets,
//! selections, bookmarks), and sections, by [`SectionId`]. A section is an
//! explicit mark on a character, not syntax in the text, so `#` in code or
//! `\section` in LaTeX mean nothing here.
//!
//! Things pinned to the text, strokes of ink, say, are in the history with
//! it: [`pin`](Text::pin) one to a span, in a set of the app's, and it
//! follows its characters, undone and synced with the text (see
//! `pins.rs`).
//!
//! Text can be set in a direction of its own, apart from what's round it:
//! an [`Isolate`], marked with [`mark_isolate`](Text::mark_isolate). It's
//! in the history as the text is, and it isn't text: see `isolates.rs`.
//!
//! [`save`](Text::save) appends to a file; [`open`](Text::open) reads one
//! back, history and all.
//!
//! # What's not here yet
//!
//! - Peers aren't checked for honesty (#9): only talk to ones you trust.

use std::collections::HashMap;
use std::fmt;
use std::ops::Range;

use crate::sync::Message;
use crate::{Accountant, AgentId, Change, Copied, Follow, Lv, OpLog, Sequence, file};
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
use piece::Piece;

/// One writer's replica of a document: the text, its history, and the
/// books that keep merges cheap.
///
/// What the text counts beyond bytes, chars and lines is its measure `M`,
/// chosen with its type: a plain `Text` counts nothing more, a
/// `Text<Units>` counts words, sentences and paragraphs (#31), so it can
/// count and seek by them (see [`count`](Text::count)) in O(log n). A
/// document that doesn't use them doesn't pay for bigger summaries.
pub struct Text<M: Measure = Plain> {
    rope: Rope<M>,
    log: OpLog<Piece>,
    books: Accountant,
    me: AgentId,
    /// How many of the history's events the file holds.
    saved: usize,
    /// Whether the text has a file it appends to ([`Text::append`]): it was
    /// opened from one, or has started one.
    in_file: bool,
    /// How many anchors watch each character.
    watchers: HashMap<Lv, usize>,
    /// The sequence's markers, which the rope leaves out: where the
    /// isolates open and close.
    markers: isolates::Markers,
    /// The document's other texts, by id (#69): each caught up with the
    /// log, as the text is.
    texts: HashMap<Lv, containers::Inner>,
    /// Where the history was when the editor's outermost group began.
    group_from: Lv,
    /// Every map's keys as they are now, kept as events land (currens#103),
    /// with what each step's writes replaced, for undo (currens#113).
    maps: crate::MapState,
    /// Every list's places as they are now, worked out again only from
    /// what's new (currens#103).
    lists: crate::ListState,
    /// Every tree as it is now (#71, currens#115).
    trees: crate::TreeState,
}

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
    /// [`Text::isolates`] what they are now.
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
/// [`Text::anchor`]; let it go with [`Text::release`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Anchor {
    /// The character just before it, and just after.
    before: Option<Lv>,
    after: Option<Lv>,
}

/// Which character starts a section: its identity, through moves, merges
/// and edits to the heading. Only meaningful to the [`Text`] it came from.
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
    /// is [`Text::set_text`] or [`Text::set_map`].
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
    /// It doesn't start like a mamre file.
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
            OpenError::NotAFile => write!(f, "not a mamre file"),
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

impl Text {
    /// An empty text, edited by `writer`. Writers must be unique: two
    /// replicas (two devices, two windows) never share a name. A user on a
    /// device, say, `"zach@aperol"`.
    pub fn new(writer: &str) -> Self {
        Text::with_measure(writer)
    }

    /// Opens a file `save` wrote, to be edited by `writer` (see
    /// [`new`](Self::new)). A save cut off partway is read up to where
    /// it's whole.
    pub fn open(writer: &str, bytes: &[u8]) -> Result<Text, OpenError> {
        Text::open_with_measure(writer, bytes)
    }

    /// Opens a file to keep appending to ([`append`](Self::append)): the
    /// text, and how many of the file's bytes are good. A save cut off
    /// partway leaves bytes after the good ones that loading stops at, so
    /// whatever's appended after them would never be read: cut the file to
    /// `good` before appending.
    pub fn open_to_append(writer: &str, bytes: &[u8]) -> Result<(Text, usize), OpenError> {
        Text::open_to_append_with_measure(writer, bytes)
    }

    /// The text a file holds, read from its last snapshot without reading
    /// its history: what [`open`](Self::open) would give, at the cost of
    /// the text's size, not the history's. `None` when that can't be
    /// told so cheaply (the file ends in a save cut off partway, or isn't
    /// a file): then open it.
    ///
    /// For showing a text straight away while it's opened elsewhere.
    pub fn saved_text(bytes: &[u8]) -> Option<String> {
        let doc = file::last_document::<Piece>(bytes).ok()??;
        Some(
            doc.into_iter()
                .filter_map(|p| match p {
                    Piece::Char(c) => Some(c),
                    _ => None,
                })
                .collect(),
        )
    }

    /// [`new`](Self::new), with the user `writer` writes for (#84): the
    /// app's id for them, sent with the writer's edits, as
    /// [`set_user`](Self::set_user).
    pub fn new_for(writer: &str, user: &str) -> Self {
        let mut t = Text::new(writer);
        t.set_user(user);
        t
    }

    /// [`open`](Self::open), with the user `writer` writes for (#84). If
    /// the file already says `writer` writes for someone, that stays.
    pub fn open_for(writer: &str, user: &str, bytes: &[u8]) -> Result<Text, OpenError> {
        let mut t = Text::open(writer, bytes)?;
        t.set_user(user);
        Ok(t)
    }
}

impl<M: Measure> Text<M> {
    /// An empty text counting what `M` counts, edited by `writer`: as
    /// [`Text::new`], say `Text::<Units>::with_measure("me")`.
    pub fn with_measure(writer: &str) -> Self {
        let mut log = OpLog::new();
        let me = log.agent(writer);
        Text {
            rope: Rope::new(),
            log,
            books: Accountant::new(),
            me,
            saved: 0,
            in_file: false,
            watchers: HashMap::new(),
            markers: isolates::Markers::default(),
            texts: HashMap::new(),
            group_from: 0,
            maps: crate::MapState::default(),
            lists: crate::ListState::new(),
            trees: crate::TreeState::new(),
        }
    }

    /// The text.
    pub fn rope(&self) -> &Rope<M> {
        &self.rope
    }

    /// Its length in bytes.
    pub fn len(&self) -> usize {
        self.rope.len()
    }

    pub fn is_empty(&self) -> bool {
        self.rope.is_empty()
    }

    /// The text in `range`: a rope of its own, sharing this one's chunks.
    pub fn slice(&self, range: Range<usize>) -> Result<Rope<M>, TextError> {
        self.check_range(&range)?;
        Ok(self.rope.slice(range))
    }

    fn check_at(&self, at: usize) -> Result<(), TextError> {
        if at > self.len() {
            return Err(TextError::OutOfBounds {
                at,
                len: self.len(),
            });
        }
        if !self.rope.is_char_boundary(at) {
            return Err(TextError::NotCharBoundary { at });
        }
        Ok(())
    }

    fn check_range(&self, range: &Range<usize>) -> Result<(), TextError> {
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

    fn chars(&self, range: &Range<usize>) -> Range<usize> {
        self.rope.offset_to_char(range.start)..self.rope.offset_to_char(range.end)
    }

    /// Brings the text and books up to `to` (everything in the history,
    /// after a local event the CRDT decides the effect of), noting edits.
    fn catch_up(&mut self, to: &[Lv]) -> Vec<Edit> {
        let changes = self.books.merge(self.log.view(), to);
        apply(&mut self.rope, &mut self.markers, &self.books, &changes)
    }

    /// As [`catch_up`](Self::catch_up), for events from `fresh` on, not
    /// merged yet: the moves among them, undone or redone, are hinted
    /// ([`Edit::Moved`]).
    fn catch_up_hinting(&mut self, fresh: Lv, to: &[Lv]) -> Vec<Edit> {
        let runs = self.books.moves_among(self.log.view(), fresh..self.log.len());
        let sides: Vec<Range<Lv>> = runs.iter().flat_map(|&r| sides(r)).collect();
        let before = self.bytes_shown(&sides);
        let mut edits = self.catch_up(to);
        let hints = self.hints(&runs, &before, &edits);
        edits.extend(hints);
        edits
    }

    /// The byte offset of item position `pos`.
    fn byte_of(&self, pos: usize) -> usize {
        self.rope.char_to_offset(self.markers.to_char(pos))
    }

    /// The pieces of `items` that show, each with the byte it starts at.
    fn bytes_shown(&self, items: &[Range<Lv>]) -> Vec<(Range<Lv>, usize)> {
        if items.is_empty() {
            return Vec::new();
        }
        self.books
            .identities()
            .shown(items)
            .into_iter()
            .map(|(r, pos)| (r, self.byte_of(pos)))
            .collect()
    }

    /// The bytes inserts `items` hold.
    fn item_bytes(&self, items: Range<Lv>) -> usize {
        items
            .map(|x| match self.log.view().event(x).op {
                crate::Op::Insert {
                    item: Piece::Char(c),
                    ..
                } => c.len_utf8(),
                _ => 0,
            })
            .sum()
    }

    /// The moves `runs` made, now `edits` are made: of each run, a side
    /// that showed `before` (pieces, with their bytes) and doesn't now,
    /// whose other side shows now and didn't, went there. One hint for
    /// each stretch of what arrived, in the text as `edits` leave it.
    fn hints(&self, runs: &[Copied], before: &[(Range<Lv>, usize)], edits: &[Edit]) -> Vec<Edit> {
        if runs.is_empty() {
            return Vec::new();
        }
        let all: Vec<Range<Lv>> = runs.iter().flat_map(|&r| sides(r)).collect();
        let now = self.books.identities().shown(&all);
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
                        let to = self.byte_of(first)..self.byte_of(first + (b - a));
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

    /// Runs `f` as one step: one undo, unless it's inside a group the
    /// editor began, which it's then part of.
    fn stepped<R>(&mut self, f: impl FnOnce(&mut Self) -> R) -> R {
        self.log.begin_group(self.me);
        let r = f(self);
        self.log.end_group(self.me);
        r
    }

    /// Runs `f` as a step, as [`stepped`](Self::stepped) does: what it
    /// did, with what changed elsewhere and the message to send (#83).
    fn local<R>(
        &mut self,
        f: impl FnOnce(&mut Self) -> Result<(R, Vec<Edit>), TextError>,
    ) -> Result<(R, Changes), TextError> {
        let fresh = self.log.len();
        let (r, edits) = self.stepped(f)?;
        Ok((r, self.changes(fresh, edits, true)))
    }

    /// [`local`](Self::local), for an edit that's only its edits.
    fn local_edits(
        &mut self,
        f: impl FnOnce(&mut Self) -> Result<Vec<Edit>, TextError>,
    ) -> Result<Changes, TextError> {
        self.local(|t| Ok(((), f(t)?))).map(|(_, c)| c)
    }

    /// Starts a group: every edit from here to the matching
    /// [`end_group`](Self::end_group) is one step, undone as one (a typed
    /// word, say, or whatever the editor calls a step). Groups nest, and
    /// only the outermost counts. Outside a group, each call that edits
    /// is a step of its own.
    pub fn begin_group(&mut self) {
        if !self.log.in_group(self.me) {
            self.group_from = self.log.len();
        }
        self.log.begin_group(self.me);
    }

    /// Ends the group [`begin_group`](Self::begin_group) started. Each
    /// edit in it sent its own events; ending the outermost group says to
    /// other replicas that the step is whole, in `send` (it carries the
    /// step's last event again, with its end). Nothing else changes.
    ///
    /// # Panics
    ///
    /// Without a `begin_group` to end.
    pub fn end_group(&mut self) -> Changes {
        self.log.end_group(self.me);
        if self.log.in_group(self.me) {
            return Changes::default();
        }
        let last = (self.group_from..self.log.len())
            .rev()
            .find(|&lv| self.log.view().event(lv).agent == self.me);
        Changes {
            send: last.map(|lv| self.message(lv..lv + 1)),
            ..Changes::default()
        }
    }

    /// Whether a group is open.
    pub fn in_group(&self) -> bool {
        self.log.in_group(self.me)
    }

    /// Starts a group, as [`begin_group`](Self::begin_group) does, whose
    /// step is `action` (#84): what the app says it was, by a stable code
    /// (`"highlight.add"`), and maybe display text and a little data. It's
    /// saved and sent with the step, the same on every replica, and never
    /// changes.
    pub fn begin_group_named(&mut self, action: Action) {
        self.begin_group();
        self.name_step(action);
    }

    /// Says what the step the open group makes is (see
    /// [`begin_group_named`](Self::begin_group_named)). Saying it again
    /// before the group ends replaces it. A step with nothing in it takes
    /// none.
    ///
    /// # Panics
    ///
    /// Outside a group.
    pub fn name_step(&mut self, action: Action) {
        assert!(self.in_group(), "a step is named inside its group");
        self.log.name_step(self.me, action);
    }

    /// The action of the step [`undo`](Self::undo) would undo next, if it
    /// has one: for an undo menu's "Undo Add highlight".
    pub fn undo_action(&self) -> Option<Action> {
        let seqs = self.books.next_undo(self.log.view(), self.me)?;
        self.log.step_name(self.me, seqs.end - 1).cloned()
    }

    /// The action of the step [`redo`](Self::redo) would redo next, if it
    /// has one.
    pub fn redo_action(&self) -> Option<Action> {
        let seqs = self.books.next_redo(self.log.view(), self.me)?;
        self.log.step_name(self.me, seqs.end - 1).cloned()
    }

    /// Says this writer writes for `user` (#84): the app's id for them,
    /// sent with this writer's edits. Said once: if it's already said
    /// (here, or in a file opened), that stays. Whether `user` is what's
    /// held now. A claim, until edits are signed (#9).
    pub fn set_user(&mut self, user: &str) -> bool {
        self.log.set_user(self.me, user)
    }

    /// The user `writer` writes for, if known here (#84).
    pub fn user_of(&self, writer: &str) -> Option<&str> {
        self.log.user(self.log.agent_by_name(writer)?)
    }

    /// Every whole step in the history, every writer's, in the order this
    /// replica has them: who made it, who for, and its action if it has
    /// one (#84). An undo or a redo is a step of its own, with no action.
    pub fn history(&self) -> Vec<Step> {
        self.log
            .step_history()
            .into_iter()
            .map(|(agent, _, action)| Step {
                writer: self.log.agent_name(agent).to_string(),
                user: self.log.user(agent).map(str::to_string),
                action: action.cloned(),
            })
            .collect()
    }

    /// Undoes this writer's latest step that isn't undone: the edits that
    /// do it, or `None` if there's nothing to undo. Only the step's own
    /// effects are reversed: what other writers did in the same text at
    /// the same time stays. Moves go back to where they came from (#30).
    /// The undo is a step of its own, in the history and sent to others
    /// like any edit.
    ///
    /// The undo and redo stacks are this replica's and aren't saved: after
    /// [`open`](Text::open), there's nothing to undo yet.
    ///
    /// # Panics
    ///
    /// Inside a group.
    pub fn undo(&mut self) -> Option<Changes> {
        let fresh = self.log.len();
        let v = self.books.make_undo_kept(&mut self.log, self.me, None, Some(crate::Kept { lists: &mut self.lists, maps: &mut self.maps, trees: &mut self.trees, texts: self.texts.iter().map(|(&c, t)| (c, &t.books)).collect() }))?;
        let edits = self.catch_up_hinting(fresh, &v);
        Some(self.changes(fresh, edits, true))
    }

    /// Redoes the step [`undo`](Self::undo) last undid, if this writer has
    /// made no step since: the edits that do it, or `None`.
    ///
    /// # Panics
    ///
    /// Inside a group.
    pub fn redo(&mut self) -> Option<Changes> {
        let fresh = self.log.len();
        let v = self.books.make_redo_kept(&mut self.log, self.me, None, Some(crate::Kept { lists: &mut self.lists, maps: &mut self.maps, trees: &mut self.trees, texts: self.texts.iter().map(|(&c, t)| (c, &t.books)).collect() }))?;
        let edits = self.catch_up_hinting(fresh, &v);
        Some(self.changes(fresh, edits, true))
    }

    /// Puts this writer's steps from its next on in `scope` (`None`:
    /// none): an app's page, say, so [`undo_in`](Self::undo_in) on one
    /// page takes back only that page's steps. A step is in the scope in
    /// force at its first edit. Local, as the stacks are: never saved or
    /// sent.
    pub fn set_scope(&mut self, scope: Option<&str>) {
        self.books.set_scope(self.log.view(), self.me, scope);
    }

    /// Undoes this writer's latest step in `scope` that isn't undone, as
    /// [`undo`](Self::undo) does, whatever it did since in other scopes:
    /// to this scope's history, those are someone else's, and stay. The
    /// undo is a step in `scope`. Use scoped undo or [`undo`](Self::undo)
    /// for a writer, not both: `undo` is every step's history.
    ///
    /// # Panics
    ///
    /// Inside a group.
    pub fn undo_in(&mut self, scope: &str) -> Option<Changes> {
        let fresh = self.log.len();
        let v = self.books.make_undo_kept(&mut self.log, self.me, Some(scope), Some(crate::Kept { lists: &mut self.lists, maps: &mut self.maps, trees: &mut self.trees, texts: self.texts.iter().map(|(&c, t)| (c, &t.books)).collect() }))?;
        let edits = self.catch_up_hinting(fresh, &v);
        Some(self.changes(fresh, edits, true))
    }

    /// Redoes the step [`undo_in`](Self::undo_in) last undid in `scope`, if
    /// this writer has made no step in `scope` since.
    ///
    /// # Panics
    ///
    /// Inside a group.
    pub fn redo_in(&mut self, scope: &str) -> Option<Changes> {
        let fresh = self.log.len();
        let v = self.books.make_redo_kept(&mut self.log, self.me, Some(scope), Some(crate::Kept { lists: &mut self.lists, maps: &mut self.maps, trees: &mut self.trees, texts: self.texts.iter().map(|(&c, t)| (c, &t.books)).collect() }))?;
        let edits = self.catch_up_hinting(fresh, &v);
        Some(self.changes(fresh, edits, true))
    }

    /// Whether [`undo_in`](Self::undo_in) has a step to undo in `scope`.
    pub fn can_undo_in(&self, scope: &str) -> bool {
        self.books.next_undo_in(self.log.view(), self.me, Some(scope)).is_some()
    }

    /// Whether [`redo_in`](Self::redo_in) has a step to redo in `scope`.
    pub fn can_redo_in(&self, scope: &str) -> bool {
        self.books.next_redo_in(self.log.view(), self.me, Some(scope)).is_some()
    }

    /// The action of the step [`undo_in`](Self::undo_in) would undo next in
    /// `scope`, if it has one.
    pub fn undo_action_in(&self, scope: &str) -> Option<Action> {
        let seqs = self.books.next_undo_in(self.log.view(), self.me, Some(scope))?;
        self.log.step_name(self.me, seqs.end - 1).cloned()
    }

    /// The action of the step [`redo_in`](Self::redo_in) would redo next in
    /// `scope`, if it has one.
    pub fn redo_action_in(&self, scope: &str) -> Option<Action> {
        let seqs = self.books.next_redo_in(self.log.view(), self.me, Some(scope))?;
        self.log.step_name(self.me, seqs.end - 1).cloned()
    }

    /// Starts `scope`'s history here: nothing this writer did in it so far
    /// is undone by [`undo_in`](Self::undo_in). For a history that holds
    /// only what's done after it starts (a page's, from when it's shown).
    pub fn start_undo_in(&mut self, scope: &str) {
        self.books.start_undo_in(self.log.view(), self.me, Some(scope));
    }

    /// Puts `text` in at byte `at`. Where an isolate starts or ends
    /// there, the text goes outside it: [`insert_in`](Self::insert_in)
    /// puts it inside.
    pub fn insert(&mut self, at: usize, text: &str) -> Result<Changes, TextError> {
        self.local_edits(|t| t.insert_step(at, text))
    }

    fn insert_step(&mut self, at: usize, text: &str) -> Result<Vec<Edit>, TextError> {
        self.check_at(at)?;
        let c = self.rope.offset_to_char(at);
        let pos = self
            .markers
            .place(c, None)
            .expect("somewhere at every offset");
        Ok(self.insert_at(pos, at, text))
    }

    /// Puts `text` in at item position `pos`, which is byte `at`.
    fn insert_at(&mut self, pos: usize, at: usize, text: &str) -> Vec<Edit> {
        if text.is_empty() {
            return Vec::new();
        }
        self.rope.insert(at, text);
        self.markers.inserted(pos, text.chars().count());
        let v = self.log.add_insert(None, 
            self.me,
            self.books.version(),
            pos,
            text.chars().map(Piece::Char),
        );
        self.books.record(self.log.view(), &v);
        vec![Edit::Insert {
            at,
            text: text.to_owned(),
        }]
    }

    /// Takes out the text in `range`. An isolate goes with it if all of
    /// the isolate does; one that only starts or ends in the range keeps
    /// what's left of it.
    pub fn delete(&mut self, range: Range<usize>) -> Result<Changes, TextError> {
        self.local_edits(|t| t.delete_step(range))
    }

    fn delete_step(&mut self, range: Range<usize>) -> Result<Vec<Edit>, TextError> {
        self.check_range(&range)?;
        if range.is_empty() {
            return Ok(Vec::new());
        }
        let chars = self.chars(&range);
        // Every item from the first marker at the range's start to the
        // last at its end, but for the markers of isolates that reach
        // outside it: runs of items, last first.
        let span = self.markers.first_at(chars.start)..self.markers.last_at(chars.end);
        let within = |pos: usize| span.start <= pos && pos < span.end;
        let mut stay: Vec<usize> = self
            .markers
            .unpaired(&span)
            .into_iter()
            .chain(
                self.markers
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
        for run in runs.into_iter().rev() {
            let v = self
                .log
                .add_delete(None, self.me, self.books.version(), run.clone());
            self.books.record(self.log.view(), &v);
            isolates |= !self.markers.deleted(run).is_empty();
        }
        self.rope.remove(range.clone());
        let mut edits = vec![Edit::Delete { range }];
        if isolates {
            edits.push(Edit::Isolates);
        }
        Ok(edits)
    }

    /// Replaces the text in `range` with `text`.
    pub fn replace(&mut self, range: Range<usize>, text: &str) -> Result<Changes, TextError> {
        self.local_edits(|t| t.replace_step(range, text))
    }

    fn replace_step(&mut self, range: Range<usize>, text: &str) -> Result<Vec<Edit>, TextError> {
        self.check_range(&range)?;
        let mut edits = self.delete_step(range.clone())?;
        edits.extend(self.insert_step(range.start, text)?);
        Ok(edits)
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
        self.local_edits(|t| t.move_text_step(range, to))
    }

    fn move_text_step(&mut self, range: Range<usize>, to: usize) -> Result<Vec<Edit>, TextError> {
        self.check_range(&range)?;
        self.check_at(to)?;
        if range.is_empty() || (range.start..=range.end).contains(&to) {
            return Ok(Vec::new());
        }
        let chars = self.chars(&range);
        let stretches = self.markers.stretches(&chars);
        let to = self.rope.offset_to_char(to);
        // Text all from one isolate, put at that isolate's edge, stays
        // in it.
        let home = match stretches.first() {
            Some(&(_, Some((id, _))))
                if stretches
                    .iter()
                    .all(|(_, from)| from.map(|f| f.0) == Some(id)) =>
            {
                Some(id)
            }
            _ => None,
        };
        let to = home
            .and_then(|id| self.markers.place(to, Some(id)))
            .or_else(|| self.markers.place(to, None))
            .expect("somewhere at every offset");
        let there = self.markers.direction_at(to);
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
            edits.extend(self.move_items(items.clone(), at));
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
            let text = self.markers.to_char(landed.start) < self.markers.to_char(landed.end);
            if there != Some(direction) && text {
                self.wrap(landed, direction);
                wrapped = true;
            }
        }
        if wrapped && edits.last() != Some(&Edit::Isolates) {
            edits.push(Edit::Isolates);
        }
        Ok(edits)
    }

    /// Moves the items at `items` to item position `to` (before the move,
    /// outside them): a delete, and a paste of what it deleted, whose
    /// lineage is what's watched on them follows (#68). Section
    /// marks on them are taken off the originals and put on the copies.
    /// The caller makes it one step.
    fn move_items(&mut self, items: Range<usize>, to: usize) -> Vec<Edit> {
        let sources: Vec<Lv> = items
            .clone()
            .map(|p| self.books.identities().item(p))
            .collect();
        let marks: Vec<(usize, u8)> = sources
            .iter()
            .enumerate()
            .filter_map(|(k, &s)| Some((k, self.books.level(s))).filter(|&(_, l)| l > 0))
            .collect();
        let before = self.bytes_shown(
            &Copied::runs(sources.iter().map(|&s| (s, s)))
                .into_iter()
                .map(|r| r.source..r.source + r.len)
                .collect::<Vec<_>>(),
        );
        let mut edits = Vec::new();
        for &(k, _) in &marks {
            let v = self
                .log
                .add_mark(None, self.me, self.books.version(), items.start + k, 0);
            edits.extend(self.catch_up(&v));
        }
        let v = self
            .log
            .add_delete(None, self.me, self.books.version(), items.clone());
        edits.extend(self.catch_up(&v));
        let at = if to > items.start {
            to - items.len()
        } else {
            to
        };
        let first = self.log.len();
        let v = self
            .log
            .add_paste(None, self.me, self.books.version(), at, &sources);
        edits.extend(self.catch_up(&v));
        let runs = self.log.view().copied(first..first + items.len());
        for &(k, level) in &marks {
            let v = self
                .log
                .add_mark(None, self.me, self.books.version(), at + k, level);
            edits.extend(self.catch_up(&v));
        }
        let hints = self.hints(&runs, &before, &edits);
        edits.extend(hints);
        edits
    }

    /// Makes the text `incoming`, edited outside currens (#35): its content
    /// is matched against the text (see `reconcile.rs`), what matches keeps
    /// its characters, so their anchors, sections and history, and the
    /// rest is ordinary edits, made here and recorded. A paragraph moved
    /// elsewhere is moved (a delete and an insert, with what's on it going
    /// along: see [`move_text`](Self::move_text)), not retyped. The edits say what it
    /// did.
    pub fn reconcile(&mut self, incoming: &str) -> Changes {
        self.local_edits(|t| Ok(t.reconcile_step(incoming)))
            .expect("reconciling always works")
    }

    fn reconcile_step(&mut self, incoming: &str) -> Vec<Edit> {
        use reconcile::Piece;
        let old = self.to_string();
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
            edits.extend(self.delete_step(r.clone()).expect("in the text"));
        }
        // The kept pieces as they are now, in the text's order, and as
        // they should be. Those in the longest run in both orders stay;
        // each other goes after the one that should come before it.
        let shift = |p: usize| {
            p - gone
                .iter()
                .filter(|g| g.end <= p)
                .map(|g| g.len())
                .sum::<usize>()
        };
        let now: Vec<(usize, usize)> = kept.iter().map(|r| (shift(r.start), r.len())).collect();
        let want: Vec<usize> = pieces
            .iter()
            .filter_map(|p| match p {
                Piece::Old(r) => Some(
                    kept.binary_search_by_key(&r.start, |k| k.start)
                        .expect("kept"),
                ),
                Piece::New(_) => None,
            })
            .collect();
        let order: Vec<(usize, usize)> = want.iter().enumerate().map(|(t, &k)| (k, t)).collect();
        let stay: std::collections::HashSet<usize> =
            lis_by_first(&order).into_iter().map(|t| want[t]).collect();
        // Where each kept piece is in `now` (by its index in `kept`).
        let mut seq: Vec<usize> = (0..kept.len()).collect();
        for t in 0..want.len() {
            let k = want[t];
            if stay.contains(&k) {
                continue;
            }
            let from = seq.iter().position(|&x| x == k).expect("kept");
            let start: usize = seq[..from].iter().map(|&x| now[x].1).sum();
            let range = start..start + now[k].1;
            // After the piece that should come before it, or first.
            let to = match t.checked_sub(1).map(|p| want[p]) {
                Some(prev) => {
                    let i = seq.iter().position(|&x| x == prev).expect("kept");
                    seq[..=i].iter().map(|&x| now[x].1).sum::<usize>()
                }
                None => 0,
            };
            if to != range.start && to != range.end {
                edits.extend(self.move_text_step(range.clone(), to).expect("in the text"));
            }
            seq.remove(from);
            let at = match t.checked_sub(1).map(|p| want[p]) {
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
                    edits.extend(self.insert_step(at, &incoming[r.clone()]).expect("in the text"));
                    at += r.len();
                }
            }
        }
        debug_assert_eq!(self.to_string(), incoming);
        edits
    }

    /// Makes the character at byte `at` start a section at `level` (0: no
    /// section). Returns its id, the same through every edit and merge.
    pub fn mark_section(
        &mut self,
        at: usize,
        level: u8,
    ) -> Result<(SectionId, Changes), TextError> {
        self.local(|t| t.mark_section_step(at, level))
    }

    fn mark_section_step(
        &mut self,
        at: usize,
        level: u8,
    ) -> Result<(SectionId, Vec<Edit>), TextError> {
        self.check_at(at)?;
        if at == self.len() {
            return Err(TextError::OutOfBounds {
                at,
                len: self.len(),
            });
        }
        let pos = self.markers.last_at(self.rope.offset_to_char(at));
        let item = self.books.identities().item(pos);
        let v = self.log.add_mark(None, self.me, self.books.version(), pos, level);
        Ok((SectionId(root(&self.books, item)), self.catch_up(&v)))
    }

    /// The sections the text shows, in order.
    pub fn sections(&self) -> Vec<Section> {
        self.section_items()
            .into_iter()
            .map(|(id, s)| Section {
                id,
                at: self.rope.char_to_offset(self.markers.to_char(s.pos)),
                level: s.level,
                start: s.start,
            })
            .collect()
    }

    /// The outline's sections, each with its id: its heading's root (see
    /// [`root`]), so a moved section keeps it. Where two show with one
    /// root (two writers moved it at once), the first keeps it and the
    /// rest go by their headings.
    fn section_items(&self) -> Vec<(SectionId, crate::Section)> {
        let mut seen = std::collections::HashSet::new();
        self.books
            .sections()
            .into_iter()
            .map(|s| {
                let r = root(&self.books, s.item);
                let id = if seen.insert(r) { r } else { s.item };
                (SectionId(id), s)
            })
            .collect()
    }

    /// Where section `id` runs: from its first character to the next
    /// section at its level or above, or the end. `None` if it isn't a
    /// section now: unmarked, or its first character deleted and the
    /// outline's policy folds it (by default a section whose heading is
    /// deleted stays, headless, at its place).
    pub fn section_range(&self, id: SectionId) -> Option<Range<usize>> {
        let item = self
            .section_items()
            .into_iter()
            .find(|(s, _)| *s == id)
            .map_or(id.0, |(_, s)| s.item);
        let r = self.books.section_range(item)?;
        let byte = |pos: usize| self.rope.char_to_offset(self.markers.to_char(pos));
        Some(byte(r.start)..byte(r.end))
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
        let range = self.section_range(id).ok_or(TextError::NoSuchSection(id))?;
        self.local_edits(|t| t.move_section_step(range, to))
    }

    /// Moves the section at bytes `range` to byte `to`, whole lines, as
    /// [`move_section`](Self::move_section) says.
    fn move_section_step(
        &mut self,
        range: Range<usize>,
        to: usize,
    ) -> Result<Vec<Edit>, TextError> {
        self.check_range(&range)?;
        self.check_at(to)?;
        let len = self.len();
        let ends_open = len > 0 && self.byte_at(len - 1) != Some(b'\n');
        let by_break = self.byte_at(range.start) == Some(b'\n');
        let mut edits = self.move_text_step(range.clone(), to)?;
        if edits.is_empty() {
            return Ok(edits);
        }
        let n = range.len();
        if by_break {
            // Its break leads: before a first paragraph with none, that
            // paragraph needs one.
            if to == 0 && self.byte_at(n).is_some_and(|b| b != b'\n') {
                edits.extend(self.insert_step(n, "\n")?);
            }
        } else if ends_open && self.byte_at(len - 1) == Some(b'\n') {
            if range.end == len && to < range.start {
                // The last line, its newline implied: the one before it,
                // now the text's last byte, goes to end it.
                edits.extend(self.move_text_step(len - 1..len, to + n)?);
            } else if to == len {
                // To the end of a text with its last newline implied: its
                // own newline, now the text's last byte, goes before it.
                edits.extend(self.move_text_step(len - 1..len, len - n)?);
            }
        }
        Ok(edits)
    }

    /// The byte at `at`, if there's one.
    fn byte_at(&self, at: usize) -> Option<u8> {
        (at < self.len()).then(|| self.rope.slice(at..at + 1).to_string().as_bytes()[0])
    }

    /// Moves section `id`, subsections and all, to byte `to`, as a heading
    /// at `level` (1 to 15): its subsections keep their depth under it,
    /// going as many levels up or down, though none deeper than 15. For an
    /// outline that re-levels what it moves (#7, question 2: a setting of
    /// the editor's); [`move_section`](Self::move_section) keeps levels as
    /// they are. One step: one undo puts back both where it was and its
    /// levels. A move to where it is only re-levels it.
    pub fn move_section_at_level(
        &mut self,
        id: SectionId,
        to: usize,
        level: u8,
    ) -> Result<Changes, TextError> {
        if !Kind::of(level).is_heading() {
            return Err(TextError::NotAHeadingLevel(level));
        }
        let range = self.section_range(id).ok_or(TextError::NoSuchSection(id))?;
        let was = self
            .sections()
            .into_iter()
            .find(|s| s.id == id)
            .map(|s| s.level)
            .filter(|&l| Kind::of(l).is_heading())
            .ok_or(TextError::NoSuchSection(id))?;
        self.check_at(to)?;
        self.local_edits(|t| {
            let mut edits = t.move_section_step(range, to)?;
            let moved = t.section_range(id).expect("a section moves whole");
            let shift = |l: u8| (l as i16 + level as i16 - was as i16).clamp(1, 15) as u8;
            let headings: Vec<(usize, u8)> = t
                .sections()
                .into_iter()
                .filter(|s| moved.contains(&s.at) && s.start == crate::Start::Heading)
                .filter(|s| Kind::of(s.level).is_heading() && shift(s.level) != s.level)
                .map(|s| (s.at, shift(s.level)))
                .collect();
            for (at, level) in headings {
                edits.extend(t.mark_section_step(at, level)?.1);
            }
            Ok(edits)
        })
    }

    fn watch(&mut self, pos: usize) -> Lv {
        let item = self.books.watch(pos);
        *self.watchers.entry(item).or_default() += 1;
        item
    }

    fn unwatch(&mut self, item: Lv) {
        if let Some(n) = self.watchers.get_mut(&item) {
            *n -= 1;
            if *n == 0 {
                self.watchers.remove(&item);
                self.books.unwatch(item);
            }
        }
    }

    /// An anchor at byte `at`: between the characters either side of it,
    /// wherever they go.
    pub fn anchor(&mut self, at: usize) -> Result<Anchor, TextError> {
        self.check_at(at)?;
        let pos = self.rope.offset_to_char(at);
        let chars = self.books.len() - self.markers.len();
        // The characters either side, wherever they are among the items.
        let before = pos
            .checked_sub(1)
            .map(|p| self.watch(self.markers.last_at(p)));
        let after = (pos < chars).then(|| self.watch(self.markers.last_at(pos)));
        Ok(Anchor { before, after })
    }

    /// Where `anchor` is now, in bytes: just before the character that was
    /// after it, or if that's gone, just after the one before; at the start
    /// or the end if it was there and its one neighbour is gone. `None` if
    /// both its characters are deleted (an undo can bring them back).
    pub fn position(&self, anchor: &Anchor) -> Option<usize> {
        // Where each side is, following moves (#68).
        let at = |item: Option<Lv>| {
            item.and_then(|i| match self.books.follow(i) {
                Follow::Here(p) | Follow::Moved(p) => Some(p),
                Follow::Ambiguous(_) | Follow::Gone => None,
            })
        };
        let pos = if let Some(p) = at(anchor.after) {
            self.markers.to_char(p)
        } else if let Some(p) = at(anchor.before) {
            self.markers.to_char(p) + 1
        } else {
            match (anchor.before, anchor.after) {
                // It was at the start: it still is.
                (None, _) => 0,
                // At the end.
                (Some(_), None) => self.books.len() - self.markers.len(),
                (Some(_), Some(_)) => return None,
            }
        };
        Some(self.rope.char_to_offset(pos))
    }

    /// Lets `anchor` go.
    pub fn release(&mut self, anchor: Anchor) {
        for item in [anchor.before, anchor.after].into_iter().flatten() {
            self.unwatch(item);
        }
    }

    /// A message saying what this replica has: send it to another, and it
    /// answers with what this one is missing (and asks for what it is).
    pub fn hello(&self) -> Vec<u8> {
        Message::Summary(self.log.view().summary()).encode()
    }

    /// Takes a message from another replica: brings the text up to date
    /// with what it has, and says what to send back and what changed. A
    /// message that comes too early (before something it builds on)
    /// changes nothing, and asks again.
    pub fn receive(&mut self, message: &[u8]) -> Result<Received, BadMessage> {
        let message = Message::decode(message).map_err(|_| BadMessage)?;
        let mut out = Received::default();
        match message {
            Message::Summary(theirs) => {
                let mut missing = self.log.view().missing(&theirs);
                // And each writer's last step end, which nothing else
                // would bring if its message was lost (#84).
                missing.extend(self.log.view().repairs(&theirs));
                missing.sort_by_key(|s| s.start);
                if !missing.is_empty() {
                    let mut chunk = Vec::new();
                    self.log.view().encode_events(&missing, &mut chunk);
                    out.reply.push(Message::Events(chunk).encode());
                }
                if !self.log.view().summary().covers(&theirs) {
                    out.reply.push(self.hello());
                }
            }
            Message::Events(chunk) => {
                let fresh = self.log.len();
                if self.log.decode_chunk(&chunk).is_err() {
                    out.reply.push(self.hello());
                    return Ok(out);
                }
                let to = self.log.version().to_vec();
                let edits = self.catch_up_hinting(fresh, &to);
                out.changes = self.changes(fresh, edits, false);
            }
        }
        Ok(out)
    }

    /// Appends a save to `file` (begin with an empty `Vec`): whatever
    /// history it doesn't hold yet, and the text as it is now.
    pub fn save(&mut self, file: &mut Vec<u8>) {
        if file.is_empty() {
            *file = file::create();
            self.saved = 0;
        }
        let doc = self.markers.pieces(self.rope.chars());
        self.saved = file::save(file, self.log.view(), self.saved, doc, &self.books);
        self.in_file = true;
    }

    /// What to append to the file this text was opened from
    /// ([`open_to_append`](Text::open_to_append)), or last saved or
    /// appended to: the history since, and with `snapshot`, the text as it
    /// is now. Without one, a save costs only what changed; opening then
    /// reads the history since the last snapshot again, so take one now
    /// and then (when the text is closed, say). A text with no file yet
    /// starts one: its first append is a whole file.
    pub fn append(&mut self, snapshot: bool) -> Vec<u8> {
        let mut out = Vec::new();
        if !self.in_file {
            out = file::create();
            self.saved = 0;
            self.in_file = true;
        }
        if snapshot {
            let doc = self.markers.pieces(self.rope.chars());
            self.saved = file::save(&mut out, self.log.view(), self.saved, doc, &self.books);
        } else {
            self.saved = file::save_events(&mut out, self.log.view(), self.saved);
        }
        out
    }

    /// Opens a file `save` wrote, counting what `M` counts: as
    /// [`Text::open`]. The measure isn't in the file: open it however the
    /// document wants it counted.
    pub fn open_with_measure(writer: &str, bytes: &[u8]) -> Result<Self, OpenError> {
        Self::open_to_append_with_measure(writer, bytes).map(|(t, _)| t)
    }

    /// [`Text::open_to_append`], counting what `M` counts.
    pub fn open_to_append_with_measure(writer: &str, bytes: &[u8]) -> Result<(Self, usize), OpenError> {
        let loaded = file::load::<Piece>(bytes).map_err(|e| match e {
            file::LoadError::NotAFile => OpenError::NotAFile,
            file::LoadError::Version(v) => OpenError::Version(v),
        })?;
        let loaded_good = loaded.good;
        let mut log = loaded.log;
        let me = log.agent(writer);
        let mut text = Text {
            rope: Rope::new(),
            log,
            books: Accountant::new(),
            me,
            saved: 0,
            in_file: false,
            watchers: HashMap::new(),
            markers: isolates::Markers::default(),
            texts: HashMap::new(),
            group_from: 0,
            maps: crate::MapState::default(),
            lists: crate::ListState::new(),
            trees: crate::TreeState::new(),
        };
        if let Some(snapshot) = loaded.snapshot {
            let mut doc = String::new();
            for (pos, piece) in snapshot.doc.into_iter().enumerate() {
                match piece {
                    Piece::Char(c) => doc.push(c),
                    marker => text.markers.insert(pos, marker),
                }
            }
            text.rope.push_str(&doc);
            text.books = snapshot.accountant;
        }
        let to = text.log.version().to_vec();
        text.catch_up(&to);
        let _ = text.elsewhere(0);
        text.saved = text.log.len();
        text.in_file = true;
        text.books.start_undo(text.log.view(), me);
        Ok((text, loaded_good))
    }
}

impl<M: Measure> fmt::Display for Text<M> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for chunk in self.rope.chunks() {
            f.write_str(chunk)?;
        }
        Ok(())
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

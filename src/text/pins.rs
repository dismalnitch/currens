//! Things pinned to the text (#6): strokes of ink, and later comments and
//! audio notes, in the one log with the text, so they're undone in the same
//! history as typing and synced in the same stream.
//!
//! A set of them is a list of the app's ([`Doc::set_list`]), one for ink,
//! say, and one for comments. A pinned thing is a node in it (#71): a map
//! made by the list's insert. **Its identity is that insert.** Its fields
//! are the app's (a stroke's points, width and colour), except two currens
//! writes: `start` and `end`, the first and last characters it's pinned to,
//! as references to them. Nothing here is new to the format: it's lists,
//! maps and references, as #71's trees are.
//!
//! So it behaves as a list's item does:
//!
//! - **Adding** one is the list's insert, its fields written in the same
//!   step. New ones go at the end: the newest on top.
//! - **Removing** one ([`Doc::unpin`]) is a delete naming the insert.
//! - **Undoing** the add removes it; **undoing** a remove brings it back as
//!   itself, an undelete naming the delete, and a redo is a new remove. As
//!   for any list item (#95), an undo puts back what its step took out,
//!   even where someone else removed it at the same time: undoing your
//!   erase brings the stroke back.
//!
//! Where it is follows its characters, as anchors do: through edits,
//! merges and undos, and through moves (#68), where they go with the moved
//! text. While either end's character is deleted with no copy of it
//! showing, it has no span, and the app hides it; an undo of the delete
//! brings the characters back as themselves, and the span with them. A
//! paste carries history, never attachments (#6's decision): what's pinned
//! stays on the original.
//!
//! A span changes whenever the text does, with nothing written: after any
//! [`Changes`] with edits, read the spans again.

use std::ops::Range;

use crate::{ContainerKind, Follow, Lv, Value};
use meitar::Measure;

use crate::text::containers::{Changes, ListId, MapId};
use crate::text::{Doc, TextError, TextMut, TextRef};

/// The fields currens writes on a pinned thing: its first and last
/// characters.
const ENDS: [&str; 2] = ["start", "end"];

/// A thing pinned to the text (#6), as the document shows it now.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Pin {
    /// Its id: a node in its set (#71), the same through every edit, merge,
    /// undo and redo. Its fields are a map's: read them with
    /// [`Doc::get`].
    pub id: MapId,
    /// The bytes it's pinned to now, from its first character to its last.
    /// `None` while either is deleted with no copy of it showing (an undo
    /// can bring it back), or while a move has put its last before its
    /// first.
    pub span: Option<Range<usize>>,
}

impl<M: Measure> TextMut<'_, M> {
    /// Pins a new thing to the bytes `span` (not empty) of this text, at
    /// the end of set `set`, with `fields`: plain values, as
    /// [`Doc::set`] takes, keyed by anything but `start` and `end`. Its
    /// id, and what changed. One step, with its fields: a stroke is one
    /// undo. Inside a group ([`Doc::begin_group_named`], say, for a
    /// stroke's pen-down to pen-up), it's part of that group's step.
    pub fn pin(
        &mut self,
        set: ListId,
        span: Range<usize>,
        fields: Vec<(&str, Value)>,
    ) -> Result<(MapId, Changes), TextError> {
        let len = self.doc.check_list(set)?.len();
        let (first, last) = self.read().span_ends(&span)?;
        check_fields(&fields)?;
        self.doc.write(|d| {
            let mut v = d.log.list_insert(
                set.0,
                d.me,
                &d.log.version().to_vec(),
                len,
                vec![Value::New(ContainerKind::Map)],
            );
            let node = v[0];
            let ends = [(ENDS[0], Value::Ref(first)), (ENDS[1], Value::Ref(last))];
            for (key, value) in fields.into_iter().chain(ends) {
                v = d.maps.set(&mut d.log, Some(node), d.me, key, value);
            }
            Ok((MapId(Some(node)), v))
        })
    }

    /// Pins `pin` to the bytes `span` (not empty) of this text instead:
    /// when the writer says it belongs elsewhere. Of re-pins made at once,
    /// the latest wins, as for any map key. A step of its own.
    pub fn repin(&mut self, pin: MapId, span: Range<usize>) -> Result<Changes, TextError> {
        let node = self.doc.pin_node(pin)?;
        let (first, last) = self.read().span_ends(&span)?;
        self.doc
            .write(|d| {
                d.maps.set(&mut d.log, Some(node), d.me, ENDS[0], Value::Ref(first));
                let v = d.maps.set(&mut d.log, Some(node), d.me, ENDS[1], Value::Ref(last));
                Ok(((), v))
            })
            .map(|(_, c)| c)
    }
}

impl<M: Measure> TextRef<'_, M> {
    /// Set `set`'s pinned things, in order, oldest first: each with where
    /// it is now in this text. `None` if `set` isn't one of this
    /// document's lists. Items that aren't pinned things are left out.
    pub fn pins(&self, set: ListId) -> Option<Vec<Pin>> {
        let items = self.doc.check_list(set).ok()?;
        Some(
            items
                .into_iter()
                .filter_map(|(item, _)| {
                    let (first, last) = self.doc.ends_of(item)?;
                    Some(Pin {
                        id: MapId(Some(item)),
                        span: self.span_of(first, last),
                    })
                })
                .collect(),
        )
    }

    /// The bytes of this text `pin` is pinned to now, as [`Pin::span`]
    /// says. `None` too if it isn't a pinned thing, or isn't in a set now.
    pub fn pin_span(&self, pin: MapId) -> Option<Range<usize>> {
        let (first, last) = self.doc.ends_of(pin.0?)?;
        self.doc.map_place(pin)?;
        self.span_of(first, last)
    }

    /// The first and last characters of the bytes `span`.
    fn span_ends(&self, span: &Range<usize>) -> Result<(Lv, Lv), TextError> {
        let st = self.st();
        st.check_range(span)?;
        if span.is_empty() {
            return Err(TextError::EmptySpan);
        }
        let ids = st.books.identities();
        let item = |c: usize| ids.item(st.markers.last_at(c));
        let first = st.rope.offset_to_char(span.start);
        let last = st.rope.offset_to_char(span.end) - 1;
        Ok((item(first), item(last)))
    }

    /// The bytes from character `first` to character `last`, wherever
    /// they are now.
    fn span_of(&self, first: Lv, last: Lv) -> Option<Range<usize>> {
        let st = self.st();
        let at = |item| match st.books.follow(item) {
            Follow::Here(p) | Follow::Moved(p) => Some(st.markers.to_char(p)),
            Follow::Ambiguous(_) | Follow::Gone => None,
        };
        let (first, last) = (at(first)?, at(last)?);
        (first <= last).then(|| st.rope.char_to_offset(first)..st.rope.char_to_offset(last + 1))
    }
}

impl<M: Measure> Doc<M> {
    /// Removes `pin` from its set. An undo brings it back as itself.
    pub fn unpin(&mut self, pin: MapId) -> Result<Changes, TextError> {
        self.pin_node(pin)?;
        let (set, index) = self.map_place(pin).ok_or(TextError::NotAPin(pin))?;
        self.list_remove(set, index)
    }

    /// The node `pin` is, if it's a pinned thing.
    fn pin_node(&self, pin: MapId) -> Result<Lv, TextError> {
        pin.0
            .filter(|&n| self.ends_of(n).is_some())
            .ok_or(TextError::NotAPin(pin))
    }

    /// Node `node`'s first and last characters, if it's a pinned thing.
    fn ends_of(&self, node: Lv) -> Option<(Lv, Lv)> {
        // A map made in a list: a set's item.
        let log = self.log.view();
        let in_list = log.target(node).is_some_and(|l| log.container_kind(l) == Some(ContainerKind::List));
        if !in_list || log.container_kind(node) != Some(ContainerKind::Map) {
            return None;
        }
        let end = |key| {
            let by = self.maps.get(Some(node), key)?.by;
            match self.log.view().write(by)?.2? {
                Value::Ref(item) => Some(*item),
                _ => None,
            }
        };
        Some((end(ENDS[0])?, end(ENDS[1])?))
    }
}

/// Whether `fields` are fit for a pinned thing: plain values, and none of
/// currens's own keys.
fn check_fields(fields: &[(&str, Value)]) -> Result<(), TextError> {
    for (key, value) in fields {
        if matches!(value, Value::Ref(_) | Value::New(_)) {
            return Err(TextError::NotAPlainValue);
        }
        if ENDS.contains(key) {
            return Err(TextError::ReservedKey(key.to_string()));
        }
    }
    Ok(())
}

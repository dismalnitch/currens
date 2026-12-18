//! The document beyond its text (#69, #70): a root map beside the text,
//! and texts and maps of their own, each made by a map key, edited in the
//! same history and the same steps as the text.
//!
//! And what every edit, merge and undo returns (#83): [`Changes`], what it
//! changed (the text's [`Edit`]s, each other text's, the maps' keys) and,
//! for an edit made here, the message that brings other replicas level.
//! mamre calls nothing back: the caller holds the answer when it needs it,
//! and passes it on.

use std::collections::{BTreeMap, BTreeSet};
use std::ops::Range;

use mamre_egg_walker::sync::Message;
use mamre_egg_walker::{Accountant, ContainerKind, Lv, Value};
use mamre_rope::{Measure, Plain, Rope};

use crate::piece::Piece;
use crate::{Edit, Text, TextError, apply, isolates};

/// A text of the document's own, apart from the text itself: one a map
/// key made ([`Text::set_text`]). The same through every edit and merge.
/// Only meaningful to the [`Text`] it came from and its replicas.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct TextId(pub(crate) Lv);

/// A map in the document: the root map every document has
/// ([`MapId::ROOT`]), or one a map key made ([`Text::set_map`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct MapId(pub(crate) Option<Lv>);

impl MapId {
    /// The document's root map: always there, empty at first.
    pub const ROOT: MapId = MapId(None);
}

/// What a map key or a list's item holds.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Held {
    /// A plain value: never [`Value::Ref`] or [`Value::New`].
    Value(Value),
    /// A text of its own.
    Text(TextId),
    /// A map of its own: in a list, a tree's node (#71).
    Map(MapId),
    /// A list of its own (#82).
    List(ListId),
}

/// A list in the document (#82): values in order, each item shown once
/// however it's moved. One a map key made ([`Text::set_list`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ListId(pub(crate) Lv);

/// An item in a list (#82): the same through every move, so a selection
/// or a reference to it can follow it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ItemId(pub(crate) Lv);

/// A key's latest write, who made it, and the writes made at the same
/// time that it beat (#70): what lets an editor say "Kat also set this".
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Written {
    /// What the key holds: `None` if the write removed it.
    pub value: Option<Held>,
    /// Who wrote it, by writer name.
    pub writer: String,
    /// The writes it beat that its writer hadn't seen, latest first. A
    /// write a writer made after seeing another replaced it, so it isn't
    /// here.
    pub also: Vec<Also>,
}

/// A write to a key that lost to one made at the same time.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Also {
    pub writer: String,
    /// What it set: `None` if it removed the key. A text or map it made
    /// is still there under its id, with whatever was put in it.
    pub value: Option<Held>,
}

/// What an edit, a merge or an undo changed, and for one made here, what
/// to send (#83). Nothing changes on its own: every change comes back as
/// one of these, from the call that made it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[must_use = "it says what changed, to redraw, and holds the message to send to other replicas"]
pub struct Changes {
    /// What changed in the text, in order.
    pub edits: Vec<Edit>,
    /// The document's other texts that changed, each with its edits in
    /// order, in bytes, as for the text.
    pub texts: Vec<(TextId, Vec<Edit>)>,
    /// The maps that had keys written, each with those keys, sorted: reread
    /// them ([`Text::get`]). A write that lost to a later one is listed
    /// too, since who also set a key changed.
    pub maps: Vec<(MapId, Vec<String>)>,
    /// The lists that changed, in order: reread them ([`Text::list`]).
    pub lists: Vec<ListId>,
    /// For an edit made here: its new events, as a message for every other
    /// replica (as [`Text::receive`] reads). Any replica that has
    /// everything else this one has is level with it once it reads this.
    /// `None` if nothing new was made, and after a merge.
    pub send: Option<Vec<u8>>,
}

impl Changes {
    /// Whether nothing changed and there's nothing to send.
    pub fn is_empty(&self) -> bool {
        self.edits.is_empty()
            && self.texts.is_empty()
            && self.maps.is_empty()
            && self.lists.is_empty()
            && self.send.is_none()
    }
}

/// A text container's own replica: its text and books, kept caught up
/// with the log as the root text is.
pub(crate) struct Inner {
    rope: Rope<Plain>,
    /// Always empty: a text container holds characters only.
    markers: isolates::Markers,
    books: Accountant,
}

impl Inner {
    fn new() -> Self {
        Inner {
            rope: Rope::new(),
            markers: isolates::Markers::default(),
            books: Accountant::new(),
        }
    }
}

fn check_at<N: Measure>(rope: &Rope<N>, at: usize) -> Result<(), TextError> {
    if at > rope.len() {
        return Err(TextError::OutOfBounds {
            at,
            len: rope.len(),
        });
    }
    if !rope.is_char_boundary(at) {
        return Err(TextError::NotCharBoundary { at });
    }
    Ok(())
}

fn check_range<N: Measure>(rope: &Rope<N>, range: &Range<usize>) -> Result<(), TextError> {
    if range.start > range.end || range.end > rope.len() {
        return Err(TextError::RangeOutOfBounds {
            start: range.start,
            end: range.end,
            len: rope.len(),
        });
    }
    check_at(rope, range.start)?;
    check_at(rope, range.end)
}

impl<M: Measure> Text<M> {
    /// What changed from event `fresh` on (all new since), with the text's
    /// `edits`, and for a `local` edit, the message to send.
    pub(crate) fn changes(&mut self, fresh: Lv, edits: Vec<Edit>, local: bool) -> Changes {
        let (texts, maps, lists) = self.elsewhere(fresh);
        let len = self.log.len();
        let send = (local && len > fresh).then(|| self.message(fresh..len));
        Changes {
            edits,
            texts,
            maps,
            lists,
            send,
        }
    }

    /// Events `events` as a message.
    pub(crate) fn message(&self, events: Range<Lv>) -> Vec<u8> {
        let mut chunk = Vec::new();
        self.log.encode_chunk(events, &mut chunk);
        Message::Events(chunk).encode()
    }

    /// Brings the text containers up to the log, for events from `fresh`
    /// on: what changed in each, and the keys written in each map.
    #[allow(clippy::type_complexity)]
    pub(crate) fn elsewhere(
        &mut self,
        fresh: Lv,
    ) -> (Vec<(TextId, Vec<Edit>)>, Vec<(MapId, Vec<String>)>, Vec<ListId>) {
        let mut dirty: BTreeSet<Lv> = BTreeSet::new();
        let mut lists: BTreeSet<Lv> = BTreeSet::new();
        let mut maps: BTreeMap<Option<Lv>, BTreeSet<String>> = BTreeMap::new();
        // Lists to work out again: the ones that changed, and new ones.
        let mut made_lists: BTreeSet<Lv> = BTreeSet::new();
        for lv in fresh..self.log.len() {
            if let Some((map, key, value)) = self.log.write(lv) {
                maps.entry(map).or_default().insert(key.to_string());
                self.keys.write(&self.log, map, key, lv);
                match value {
                    Some(Value::New(ContainerKind::Text)) => {
                        self.texts.entry(lv).or_insert_with(Inner::new);
                    }
                    Some(Value::New(ContainerKind::List)) => {
                        made_lists.insert(lv);
                    }
                    _ => {}
                }
            } else if let Some(t) = self.log.target(lv) {
                if self.log.container_kind(t) == Some(ContainerKind::List) {
                    lists.insert(t);
                    if self.log.is_node(lv) {
                        self.trees = true;
                    }
                } else {
                    dirty.insert(t);
                }
            }
        }
        // A node (#71) that moved, left or joined the tree changed the
        // lists it left and joined, whichever list the events were in.
        if self.trees && !lists.is_empty() {
            let placed = self.log.placement(self.log.version());
            for (node, at) in &placed {
                if self.placed.get(node) != Some(at) {
                    lists.insert(at.list);
                    if let Some(was) = self.placed.get(node) {
                        lists.insert(was.list);
                    }
                }
            }
            for (node, was) in &self.placed {
                if !placed.contains_key(node) {
                    lists.insert(was.list);
                }
            }
            self.placed = placed;
        }
        let version = self.books.version().to_vec();
        for &l in lists.iter().chain(&made_lists) {
            let items = self.log.list(l, &version);
            self.lists_now.insert(l, items);
        }
        let mut texts = Vec::new();
        for t in dirty {
            let log = self.log.container_log(t);
            let inner = self.texts.entry(t).or_insert_with(Inner::new);
            let changes = inner.books.merge(&log, self.log.version());
            let edits = apply(&mut inner.rope, &mut inner.markers, &inner.books, &changes);
            if !edits.is_empty() {
                texts.push((TextId(t), edits));
            }
        }
        let maps = maps
            .into_iter()
            .map(|(m, keys)| (MapId(m), keys.into_iter().collect()))
            .collect();
        (texts, maps, lists.into_iter().map(ListId).collect())
    }

    /// Runs `f`, which makes events in the log, as a step (see
    /// [`stepped`](Self::stepped)): the root text and the containers
    /// caught up with them, and what changed.
    pub(crate) fn write<R>(
        &mut self,
        f: impl FnOnce(&mut Self) -> Result<(R, Vec<Lv>), TextError>,
    ) -> Result<(R, Changes), TextError> {
        let fresh = self.log.len();
        let (r, v) = self.stepped(f)?;
        let edits = self.catch_up(&v);
        Ok((r, self.changes(fresh, edits, true)))
    }

    fn check_map(&self, map: MapId) -> Result<(), TextError> {
        match map.0 {
            Some(m) if self.log.container_kind(m) != Some(ContainerKind::Map) => {
                Err(TextError::NoSuchMap(map))
            }
            _ => Ok(()),
        }
    }

    fn inner(&self, text: TextId) -> Result<&Inner, TextError> {
        self.texts.get(&text.0).ok_or(TextError::NoSuchText(text))
    }

    fn held(&self, value: Value, by: Lv) -> Held {
        match value {
            Value::New(ContainerKind::Text) => Held::Text(TextId(by)),
            Value::New(ContainerKind::Map) => Held::Map(MapId(Some(by))),
            Value::New(ContainerKind::List) => Held::List(ListId(by)),
            Value::Ref(r) => match self.log.container_kind(r) {
                Some(ContainerKind::Text) => Held::Text(TextId(r)),
                Some(ContainerKind::Map) => Held::Map(MapId(Some(r))),
                Some(ContainerKind::List) => Held::List(ListId(r)),
                // Nothing here writes one, and a peer that does names an
                // event: show it as the reference it is.
                None => Held::Value(Value::Ref(r)),
            },
            v => Held::Value(v),
        }
    }

    /// Sets `key` in `map` to `value`, a plain value: for a text or a map
    /// of its own, [`set_text`](Self::set_text) or
    /// [`set_map`](Self::set_map). Of writes to a key made at once, the
    /// latest wins everywhere (#70). A step of its own, as any edit is.
    pub fn set(&mut self, map: MapId, key: &str, value: Value) -> Result<Changes, TextError> {
        if matches!(value, Value::Ref(_) | Value::New(_)) {
            return Err(TextError::NotAPlainValue);
        }
        self.check_map(map)?;
        self.write(|t| {
            Ok((
                (),
                t.log.add_set(map.0, t.me, t.books.version(), key, value),
            ))
        })
        .map(|(_, c)| c)
    }

    /// Sets `key` in `map` to a new, empty text of its own: its id, to edit
    /// it with [`insert_into`](Self::insert_into). Two writers making one
    /// key's text at once make two: the latest shows, and the other keeps
    /// its text, under its id.
    pub fn set_text(&mut self, map: MapId, key: &str) -> Result<(TextId, Changes), TextError> {
        self.check_map(map)?;
        self.write(|t| {
            let v = t.log.add_set(
                map.0,
                t.me,
                t.books.version(),
                key,
                Value::New(ContainerKind::Text),
            );
            Ok((TextId(v[0]), v))
        })
    }

    /// Sets `key` in `map` to a new, empty map of its own: its id. As
    /// [`set_text`](Self::set_text).
    pub fn set_map(&mut self, map: MapId, key: &str) -> Result<(MapId, Changes), TextError> {
        self.check_map(map)?;
        self.write(|t| {
            let v = t.log.add_set(
                map.0,
                t.me,
                t.books.version(),
                key,
                Value::New(ContainerKind::Map),
            );
            Ok((MapId(Some(v[0])), v))
        })
    }

    /// Sets `key` in `map` to a new, empty list of its own (#82): its id.
    /// As [`set_text`](Self::set_text).
    pub fn set_list(&mut self, map: MapId, key: &str) -> Result<(ListId, Changes), TextError> {
        self.check_map(map)?;
        self.write(|t| {
            let v = t.log.add_set(map.0, t.me, t.books.version(), key, Value::New(ContainerKind::List));
            Ok((ListId(v[0]), v))
        })
    }

    pub(crate) fn check_list(&self, list: ListId) -> Result<Vec<(Lv, Value)>, TextError> {
        if self.log.container_kind(list.0) != Some(ContainerKind::List) {
            return Err(TextError::NoSuchList(list));
        }
        Ok(match self.lists_now.get(&list.0) {
            Some(items) => items.clone(),
            None => self.log.list(list.0, self.books.version()),
        })
    }

    /// List `list`'s items, in order, each once: its id (the same through
    /// every move) and what it holds: a plain value, or a tree's node
    /// (#71), [`Held::Map`], whose item id is the same in every list.
    /// `None` if it isn't one of this document's.
    pub fn list(&self, list: ListId) -> Option<Vec<(ItemId, Held)>> {
        let items = self.check_list(list).ok()?;
        Some(
            items
                .into_iter()
                .map(|(i, v)| match v {
                    Value::New(_) | Value::Ref(_) if self.log.is_node(i) => (ItemId(i), Held::Map(MapId(Some(i)))),
                    v => (ItemId(i), Held::Value(v)),
                })
                .collect(),
        )
    }

    /// Puts a new tree node (#71) in list `list` at index `index`: an
    /// empty map, its id. Its fields are its keys; its children are the
    /// nodes in a list among them. A step of its own, as any edit is.
    pub fn add_node(&mut self, list: ListId, index: usize) -> Result<(MapId, Changes), TextError> {
        let len = self.check_list(list)?.len();
        if index > len {
            return Err(TextError::IndexOutOfBounds { index, len });
        }
        self.write(|t| {
            let v = t.log.list_insert(list.0, t.me, t.books.version(), index, vec![Value::New(ContainerKind::Map)]);
            Ok((MapId(Some(v[0])), v))
        })
    }

    /// Where tree node `node` is (#71): its list and its index there.
    /// `None` if it isn't in the tree.
    pub fn node_place(&self, node: MapId) -> Option<(ListId, usize)> {
        let n = node.0.filter(|&n| self.log.is_node(n))?;
        let version = self.books.version();
        let at = *self.log.placement(version).get(&n)?;
        let index = self
            .log
            .list_places(at.list, version)
            .iter()
            .filter(|p| p.shown)
            .position(|p| p.place == at.place)?;
        Some((ListId(at.list), index))
    }

    /// The node over list `list`'s nodes (#71): the node whose fields
    /// hold it. `None` for a list of roots, or no list.
    pub fn list_parent(&self, list: ListId) -> Option<MapId> {
        self.check_list(list).ok()?;
        self.log.list_owner(list.0).map(|n| MapId(Some(n)))
    }

    /// Moves tree node `node` to index `index` of list `list` (#71): to
    /// another parent, or within its own list as
    /// [`list_move`](Self::list_move) does (`index` counting the list
    /// without it). Never under itself. Of moves of one node made at once,
    /// the latest wins; one that would put a node under itself, made at
    /// once with others, is skipped everywhere, and the node stays where
    /// it was.
    pub fn move_node(&mut self, node: MapId, list: ListId, index: usize) -> Result<Changes, TextError> {
        let len = self.check_list(list)?.len();
        let (from, _) = self.node_place(node).ok_or(TextError::NotANode(node))?;
        let n = node.0.expect("a node is a map made in a list");
        if !self.log.can_place(n, list.0, self.books.version()) {
            return Err(TextError::UnderItself);
        }
        let len = if from == list { len - 1 } else { len };
        if index > len {
            return Err(TextError::IndexOutOfBounds { index, len });
        }
        self.write(|t| Ok(((), t.log.tree_move(n, t.me, t.books.version(), list.0, index))))
            .map(|(_, c)| c)
    }

    /// Puts `values` in list `list` at index `index`, before the item
    /// there (at the end if it's the length): plain values only, as
    /// [`set`](Self::set) takes. A step of its own, as any edit is.
    pub fn list_insert(&mut self, list: ListId, index: usize, values: Vec<Value>) -> Result<Changes, TextError> {
        let len = self.check_list(list)?.len();
        if index > len {
            return Err(TextError::IndexOutOfBounds { index, len });
        }
        if values.iter().any(|v| matches!(v, Value::Ref(_) | Value::New(_))) {
            return Err(TextError::NotAPlainValue);
        }
        self.write(|t| Ok(((), t.log.list_insert(list.0, t.me, t.books.version(), index, values))))
            .map(|(_, c)| c)
    }

    /// Takes item `index` out of list `list`. A tree's node (#71) is taken
    /// out of the tree, with what's under it.
    pub fn list_remove(&mut self, list: ListId, index: usize) -> Result<Changes, TextError> {
        let len = self.check_list(list)?.len();
        if index >= len {
            return Err(TextError::IndexOutOfBounds { index, len });
        }
        self.write(|t| Ok(((), t.log.list_remove(list.0, t.me, t.books.version(), index))))
            .map(|(_, c)| c)
    }

    /// Moves item `from` of list `list` to index `to` of the list without
    /// it (as `Vec::remove` then `insert`), keeping its id. Of moves of
    /// one item made at once, the latest wins. An undo of a move puts the
    /// item back where it was before it, over any move or remove made at
    /// once or since (#82); a redo, where it was before the undo.
    pub fn list_move(&mut self, list: ListId, from: usize, to: usize) -> Result<Changes, TextError> {
        let len = self.check_list(list)?.len();
        if from >= len {
            return Err(TextError::IndexOutOfBounds { index: from, len });
        }
        if to >= len {
            return Err(TextError::IndexOutOfBounds { index: to, len: len - 1 });
        }
        self.write(|t| Ok(((), t.log.list_move(list.0, t.me, t.books.version(), from, to))))
            .map(|(_, c)| c)
    }

    /// Removes `key` from `map`. A key that holds nothing here is left
    /// alone: nothing changes.
    pub fn remove(&mut self, map: MapId, key: &str) -> Result<Changes, TextError> {
        self.check_map(map)?;
        if self.get(map, key).is_none() {
            return Ok(Changes::default());
        }
        self.write(|t| Ok(((), t.log.add_remove(map.0, t.me, t.books.version(), key))))
            .map(|(_, c)| c)
    }

    /// What `key` in `map` holds, if anything.
    pub fn get(&self, map: MapId, key: &str) -> Option<Held> {
        let by = self.keys.get(map.0, key)?.by;
        Some(self.held(self.value_of(by)?, by))
    }

    /// What write `lv` set, or `None` if it removed its key.
    fn value_of(&self, lv: Lv) -> Option<Value> {
        self.log.write(lv).and_then(|(_, _, v)| v.cloned())
    }

    /// `key`'s latest write in `map`, with who made it and the writes made
    /// at the same time that it beat: `None` if the key was never written.
    /// Every replica that has seen the same writes says the same.
    pub fn written(&self, map: MapId, key: &str) -> Option<Written> {
        let e = self.keys.get(map.0, key)?;
        let one = |lv: Lv| {
            let writer = self.log.agent_name(self.log.event(lv).agent).to_string();
            (writer, self.value_of(lv).map(|v| self.held(v, lv)))
        };
        let (writer, value) = one(e.by);
        Some(Written {
            value,
            writer,
            also: self
                .log
                .unseen_by(e.by, &e.writes)
                .into_iter()
                .map(|lv| {
                    let (writer, value) = one(lv);
                    Also { writer, value }
                })
                .collect(),
        })
    }

    /// Every key `map` holds something under, in order, with what.
    pub fn entries(&self, map: MapId) -> Vec<(String, Held)> {
        self.keys
            .of(map.0)
            .into_iter()
            .filter_map(|e| Some((e.key.1.clone(), self.held(self.value_of(e.by)?, e.by))))
            .collect()
    }

    /// Text `text`, as it is now: `None` if it isn't one of this
    /// document's.
    pub fn text_of(&self, text: TextId) -> Option<&Rope<Plain>> {
        Some(&self.texts.get(&text.0)?.rope)
    }

    /// Puts `s` in at byte `at` of text `text`. A step of its own, as any
    /// edit is, and one undo with the rest of a group it's in.
    pub fn insert_into(&mut self, text: TextId, at: usize, s: &str) -> Result<Changes, TextError> {
        let inner = self.inner(text)?;
        check_at(&inner.rope, at)?;
        let pos = inner.rope.offset_to_char(at);
        self.write(|t| {
            let v = t.log.add_insert_in(
                text.0,
                t.me,
                t.books.version(),
                pos,
                s.chars().map(Piece::Char),
            );
            Ok(((), v))
        })
        .map(|(_, c)| c)
    }

    /// Takes the bytes in `range` out of text `text`.
    pub fn delete_from(&mut self, text: TextId, range: Range<usize>) -> Result<Changes, TextError> {
        let inner = self.inner(text)?;
        check_range(&inner.rope, &range)?;
        if range.is_empty() {
            return Ok(Changes::default());
        }
        let chars = inner.rope.offset_to_char(range.start)..inner.rope.offset_to_char(range.end);
        self.write(|t| {
            Ok((
                (),
                t.log.add_delete_in(text.0, t.me, t.books.version(), chars),
            ))
        })
        .map(|(_, c)| c)
    }
}

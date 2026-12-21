//! The document beyond its text (#69, #70): a root map beside the text,
//! and texts and maps of their own, each made by a map key, edited in the
//! same history and the same steps as the text.
//!
//! And what every edit, merge and undo returns (#83): [`Changes`], what it
//! changed (the text's [`Edit`]s, each other text's, the maps' keys) and,
//! for an edit made here, the message that brings other replicas level.
//! currens calls nothing back: the caller holds the answer when it needs it,
//! and passes it on.

use std::collections::{BTreeMap, BTreeSet};
use std::ops::Range;

use crate::sync::Message;
use crate::{Accountant, ContainerKind, Lv, TreeParent, Value};
use meitar::{Measure, Plain, Rope};

use crate::text::piece::Piece;
use crate::text::{Edit, Text, TextError, apply, isolates};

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
    /// A map of its own.
    Map(MapId),
    /// A list of its own (#82).
    List(ListId),
    /// A tree of its own (#71).
    Tree(TreeId),
}

/// A list in the document (#82): values in order, each item shown once
/// however it's moved. One a map key made ([`Text::set_list`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ListId(pub(crate) Lv);

/// A tree in the document (#71, currens#115): nodes, each a map of fields,
/// moved under one another. One a map key made ([`Text::set_tree`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct TreeId(pub(crate) Lv);

/// Where a tree's node is: at the top of its tree, or under another node.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Parent {
    Root,
    Node(MapId),
}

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
    /// Every write it beat that its writer hadn't seen, latest first,
    /// a writer's earlier ones too: Kat sets a, then b, and Maya's c wins
    /// without having seen either: `also` is b, then a (#103, ledger #3).
    /// A write the winner had seen, it replaced, so that isn't here.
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
    /// The trees that changed, in order: reread them
    /// ([`Text::children`]).
    pub trees: Vec<TreeId>,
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
            && self.trees.is_empty()
            && self.send.is_none()
    }
}

/// A text container's own replica: its text and books, kept caught up
/// with the log as the root text is.
pub(crate) struct Inner {
    rope: Rope<Plain>,
    /// Always empty: a text container holds characters only.
    markers: isolates::Markers,
    pub(crate) books: Accountant,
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
        let (texts, maps, lists, trees) = self.elsewhere(fresh);
        let len = self.log.len();
        let send = (local && len > fresh).then(|| self.message(fresh..len));
        Changes {
            edits,
            texts,
            maps,
            lists,
            trees,
            send,
        }
    }

    /// Events `events` as a message.
    pub(crate) fn message(&self, events: Range<Lv>) -> Vec<u8> {
        let mut chunk = Vec::new();
        self.log.view().encode_chunk(events, &mut chunk);
        Message::Events(chunk).encode()
    }

    /// Brings the text containers up to the log, for events from `fresh`
    /// on: what changed in each, and the keys written in each map.
    #[allow(clippy::type_complexity)]
    pub(crate) fn elsewhere(
        &mut self,
        fresh: Lv,
    ) -> (Vec<(TextId, Vec<Edit>)>, Vec<(MapId, Vec<String>)>, Vec<ListId>, Vec<TreeId>) {
        let mut dirty: BTreeSet<Lv> = BTreeSet::new();
        let mut maps: BTreeMap<Option<Lv>, BTreeSet<String>> = BTreeMap::new();
        for lv in fresh..self.log.len() {
            if let Some((map, key, value)) = self.log.view().write(lv) {
                maps.entry(map).or_default().insert(key.to_string());
                if let Some(Value::New(ContainerKind::Text)) = value {
                    self.texts.entry(lv).or_insert_with(Inner::new);
                }
            } else if let Some(t) = self.log.view().target(lv)
                && self.log.view().container_kind(t) == Some(ContainerKind::Text)
            {
                dirty.insert(t);
            }
        }
        self.maps.catch_up(self.log.view());
        // The lists events changed, and those a node (#71) moved out of or
        // into, whichever list the events were in.
        let lists = self.lists.catch_up(self.log.view());
        // The trees the new events moved in, or made: the writes here took
        // in their own already, so read them from the events.
        self.trees.catch_up(self.log.view());
        let mut trees: BTreeSet<Lv> = BTreeSet::new();
        for lv in fresh..self.log.len() {
            let log = self.log.view();
            if let Some(tree) = log.moved_in(lv) {
                trees.insert(tree);
            } else if let Some((_, _, Some(Value::New(ContainerKind::Tree)))) = log.write(lv) {
                trees.insert(lv);
            }
        }
        let mut texts = Vec::new();
        for t in dirty {
            let log = self.log.view().view_of(t);
            let inner = self.texts.entry(t).or_insert_with(Inner::new);
            let changes = inner.books.merge(log.view(), self.log.version());
            let edits = apply(&mut inner.rope, &mut inner.markers, &inner.books, &changes);
            if !edits.is_empty() {
                texts.push((TextId(t), edits));
            }
        }
        let maps = maps
            .into_iter()
            .map(|(m, keys)| (MapId(m), keys.into_iter().collect()))
            .collect();
        (texts, maps, lists.into_iter().map(ListId).collect(), trees.into_iter().map(TreeId).collect())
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
            Some(m) if self.log.view().container_kind(m) != Some(ContainerKind::Map) => {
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
            Value::New(ContainerKind::Tree) => Held::Tree(TreeId(by)),
            Value::Ref(r) => match self.log.view().container_kind(r) {
                Some(ContainerKind::Text) => Held::Text(TextId(r)),
                Some(ContainerKind::Map) => Held::Map(MapId(Some(r))),
                Some(ContainerKind::List) => Held::List(ListId(r)),
                Some(ContainerKind::Tree) => Held::Tree(TreeId(r)),
                // Nothing here writes one, and a peer that does names an
                // event: show it as the reference it is.
                _ => Held::Value(Value::Ref(r)),
            },
            v => Held::Value(v),
        }
    }

    /// Sets `key` in `map` to `value`, a plain value: for a text or a map
    /// of its own, [`set_text`](Self::set_text) or
    /// [`set_map`](Self::set_map). Of writes to a key made at once, the
    /// latest wins everywhere (#70). A step of its own, as any edit is.
    ///
    /// Setting the value `key` already holds here writes nothing and
    /// changes nothing, so it's no step for undo, as with
    /// [`remove`](Self::remove) (#103, ledger #5). Writes made at once
    /// that it lost to stay reported in [`written`](Self::written).
    pub fn set(&mut self, map: MapId, key: &str, value: Value) -> Result<Changes, TextError> {
        if matches!(value, Value::Ref(_) | Value::New(_)) {
            return Err(TextError::NotAPlainValue);
        }
        self.check_map(map)?;
        if self.get(map, key) == Some(Held::Value(value.clone())) {
            return Ok(Changes::default());
        }
        self.write(|t| {
            Ok((
                (),
                t.maps.set(&mut t.log, map.0, t.me, key, value),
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
            let v = t.maps.set(
                &mut t.log,
                map.0,
                t.me,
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
            let v = t.maps.set(
                &mut t.log,
                map.0,
                t.me,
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
            let v = t.maps.set(&mut t.log, map.0, t.me, key, Value::New(ContainerKind::List));
            Ok((ListId(v[0]), v))
        })
    }

    pub(crate) fn check_list(&self, list: ListId) -> Result<Vec<(Lv, Value)>, TextError> {
        if self.log.view().container_kind(list.0) != Some(ContainerKind::List) {
            return Err(TextError::NoSuchList(list));
        }
        Ok(self.lists.list(list.0).expect("every list is kept"))
    }

    /// List `list`'s items, in order, each once: its id (the same through
    /// every move) and what it holds: a plain value, or a map made in it
    /// ([`add_map`](Self::add_map)). `None` if it isn't one of this
    /// document's.
    pub fn list(&self, list: ListId) -> Option<Vec<(ItemId, Held)>> {
        let items = self.check_list(list).ok()?;
        Some(
            items
                .into_iter()
                .map(|(i, v)| match v {
                    Value::New(ContainerKind::Map) => (ItemId(i), Held::Map(MapId(Some(i)))),
                    v => (ItemId(i), Held::Value(v)),
                })
                .collect(),
        )
    }

    /// Puts a new, empty map in list `list` at index `index`: its id, which
    /// is its item's. Its fields are its keys. A step of its own, as any
    /// edit is.
    pub fn add_map(&mut self, list: ListId, index: usize) -> Result<(MapId, Changes), TextError> {
        let len = self.check_list(list)?.len();
        if index > len {
            return Err(TextError::IndexOutOfBounds { index, len });
        }
        self.write(|t| {
            let v = t.lists.insert(&mut t.log, list.0, t.me, index, vec![Value::New(ContainerKind::Map)]);
            Ok((MapId(Some(v[0])), v))
        })
    }

    /// Where map `map`, made in a list ([`add_map`](Self::add_map)), is:
    /// its list and its index there. `None` if it isn't one, or isn't in
    /// its list now.
    pub fn map_place(&self, map: MapId) -> Option<(ListId, usize)> {
        let m = map.0?;
        let list = self.log.view().target(m)?;
        if self.log.view().container_kind(list) != Some(ContainerKind::List) {
            return None;
        }
        Some((ListId(list), self.lists.index_of(list, m)?))
    }

    /// Sets `key` in `map` to a new, empty tree of its own (#71): its id.
    /// As [`set_text`](Self::set_text).
    pub fn set_tree(&mut self, map: MapId, key: &str) -> Result<(TreeId, Changes), TextError> {
        self.check_map(map)?;
        self.write(|t| {
            let v = t.maps.set(&mut t.log, map.0, t.me, key, Value::New(ContainerKind::Tree));
            Ok((TreeId(v[0]), v))
        })
    }

    fn check_tree(&self, tree: TreeId) -> Result<(), TextError> {
        if self.log.view().container_kind(tree.0) != Some(ContainerKind::Tree) {
            return Err(TextError::NoSuchTree(tree));
        }
        Ok(())
    }

    /// Node `node`, if it's in its tree now: its id, and its tree's.
    fn live_node(&self, node: MapId) -> Result<(Lv, Lv), TextError> {
        let n = node.0.filter(|&n| self.trees.is_live(self.log.view(), n)).ok_or(TextError::NotANode(node))?;
        Ok((n, self.log.view().node_tree(n).expect("a node is in a tree")))
    }

    /// `parent` as the tree keeps it: the top, or a node in `tree` now.
    fn tree_parent(&self, tree: Lv, parent: Parent) -> Result<TreeParent, TextError> {
        match parent {
            Parent::Root => Ok(TreeParent::Root),
            Parent::Node(p) => {
                let (n, t) = self.live_node(p)?;
                if t != tree {
                    return Err(TextError::NotANode(p));
                }
                Ok(TreeParent::Node(n))
            }
        }
    }

    /// Makes a node in tree `tree` at index `index` of `parent`'s
    /// children: its id. Its fields are a map: [`set`](Self::set) and
    /// [`get`](Self::get) them. A step of its own.
    pub fn create_node(&mut self, tree: TreeId, parent: Parent, index: usize) -> Result<(MapId, Changes), TextError> {
        self.check_tree(tree)?;
        let p = self.tree_parent(tree.0, parent)?;
        let len = self.trees.children(tree.0, p).len();
        if index > len {
            return Err(TextError::IndexOutOfBounds { index, len });
        }
        self.write(|t| {
            let v = t.trees.create(&mut t.log, tree.0, t.me, p, index);
            Ok((MapId(Some(v[0])), v))
        })
    }

    /// Moves node `node` to index `index` of `parent`'s children, counting
    /// them without it: in its own tree, never under itself. Of moves of
    /// one node made at once, the latest wins; one that would put a node
    /// under itself, made at once with others, is skipped everywhere.
    pub fn move_node(&mut self, node: MapId, parent: Parent, index: usize) -> Result<Changes, TextError> {
        let (n, tree) = self.live_node(node)?;
        let p = self.tree_parent(tree, parent)?;
        if self.trees.would_cycle(self.log.view(), n, p) {
            return Err(TextError::UnderItself);
        }
        let len = self.trees.children(tree, p).into_iter().filter(|&c| c != n).count();
        if index > len {
            return Err(TextError::IndexOutOfBounds { index, len });
        }
        self.write(|t| Ok(((), t.trees.move_node(&mut t.log, n, t.me, p, index)))).map(|(_, c)| c)
    }

    /// Deletes node `node`, with what's under it: an undo puts it back,
    /// itself, where it was. Of a delete and a move made at once, the
    /// later wins.
    pub fn delete_node(&mut self, node: MapId) -> Result<Changes, TextError> {
        let (n, _) = self.live_node(node)?;
        self.write(|t| Ok(((), t.trees.delete(&mut t.log, n, t.me)))).map(|(_, c)| c)
    }

    /// `parent`'s children in tree `tree`, in order. `None` if there's no
    /// such tree, or `parent` isn't in it now.
    pub fn children(&self, tree: TreeId, parent: Parent) -> Option<Vec<MapId>> {
        self.check_tree(tree).ok()?;
        let p = self.tree_parent(tree.0, parent).ok()?;
        Some(self.trees.children(tree.0, p).into_iter().map(|n| MapId(Some(n))).collect())
    }

    /// Where node `node` is: its parent, and its index among the parent's
    /// children. `None` if it isn't in its tree now.
    pub fn node_parent(&self, node: MapId) -> Option<(Parent, usize)> {
        let (n, _) = self.live_node(node).ok()?;
        let parent = match self.trees.parent(self.log.view(), n)? {
            TreeParent::Node(p) => Parent::Node(MapId(Some(p))),
            _ => Parent::Root,
        };
        Some((parent, self.trees.index(self.log.view(), n)?))
    }

    /// The tree node `node` is in, deleted or not. `None` if it isn't a
    /// node.
    pub fn node_tree(&self, node: MapId) -> Option<TreeId> {
        self.log.view().node_tree(node.0?).map(TreeId)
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
        self.write(|t| {
            Ok(((), t.lists.insert(&mut t.log, list.0, t.me, index, values)))
        })
            .map(|(_, c)| c)
    }

    /// Takes item `index` out of list `list`. A tree's node (#71) is taken
    /// out of the tree, with what's under it.
    pub fn list_remove(&mut self, list: ListId, index: usize) -> Result<Changes, TextError> {
        let len = self.check_list(list)?.len();
        if index >= len {
            return Err(TextError::IndexOutOfBounds { index, len });
        }
        self.write(|t| {
            Ok(((), t.lists.remove(&mut t.log, list.0, t.me, index)))
        })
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
        self.write(|t| {
            Ok(((), t.lists.move_item(&mut t.log, list.0, t.me, from, to)))
        })
            .map(|(_, c)| c)
    }

    /// Removes `key` from `map`. A key that holds nothing here is left
    /// alone: nothing changes.
    pub fn remove(&mut self, map: MapId, key: &str) -> Result<Changes, TextError> {
        self.check_map(map)?;
        if self.get(map, key).is_none() {
            return Ok(Changes::default());
        }
        self.write(|t| Ok(((), t.maps.remove(&mut t.log, map.0, t.me, key))))
            .map(|(_, c)| c)
    }

    /// When map `map` was made (a tree's node, say), comparably on every
    /// replica: for putting things in the order they were made, the same
    /// everywhere, whatever their place in a list. It stays the same
    /// through undo and redo, which keep a thing's identity. `None` for
    /// the root map, or no map of this document's.
    pub fn made_at(&self, map: MapId) -> Option<Stamp> {
        let lv = map.0?;
        if self.log.view().container_kind(lv) != Some(ContainerKind::Map) {
            return None;
        }
        let (lamport, (writer, seq)) = self.log.stamp(lv);
        Some(Stamp {
            lamport,
            writer: writer.to_string(),
            seq,
        })
    }

    /// What `key` in `map` holds, if anything.
    pub fn get(&self, map: MapId, key: &str) -> Option<Held> {
        let by = self.maps.get(map.0, key)?.by;
        Some(self.held(self.value_of(by)?, by))
    }

    /// What write `lv` set, or `None` if it removed its key.
    fn value_of(&self, lv: Lv) -> Option<Value> {
        self.log.view().write(lv).and_then(|(_, _, v)| v.cloned())
    }

    /// `key`'s latest write in `map`, with who made it and the writes made
    /// at the same time that it beat: `None` if the key was never written.
    /// Every replica that has seen the same writes says the same.
    pub fn written(&self, map: MapId, key: &str) -> Option<Written> {
        let e = self.maps.get(map.0, key)?;
        let one = |lv: Lv| {
            let writer = self.log.agent_name(self.log.view().event(lv).agent).to_string();
            (writer, self.value_of(lv).map(|v| self.held(v, lv)))
        };
        let (writer, value) = one(e.by);
        Some(Written {
            value,
            writer,
            also: self
                .log
                .view().unseen_by(e.by, &e.writes)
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
        self.maps
            .keys(map.0)
            .filter_map(|(k, e)| Some((k.to_string(), self.held(self.value_of(e.by)?, e.by))))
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
            let v = t.log.add_insert(
                Some(text.0),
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
                t.log.add_delete(Some(text.0), t.me, t.books.version(), chars),
            ))
        })
        .map(|(_, c)| c)
    }
}

/// When something was made, comparably on every replica (see
/// [`Text::made_at`]): ordered by Lamport time, then by writer and seq.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Stamp {
    pub lamport: u64,
    pub writer: String,
    pub seq: u64,
}

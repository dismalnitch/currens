//! Anchors: where watched items are, as the document changes.
//!
//! An anchor is an item: the insert it came from, which undo and redo
//! never change (see `oplog.rs`). Whatever is pinned to it, a stroke of ink
//! to a paragraph's identifying item, say, finds it again after any edit,
//! merge or undo, here or elsewhere.
//!
//! Only watched items are tracked, so it stays small. Each visible one is a
//! mark in a meitar `SumTree`, in document order, holding how many items
//! lie between it and the mark before; anything after the last mark is the
//! tail. An insert grows the gap it lands in. A delete takes items out of
//! gaps, and parks the watched items it removes: their marks go, and they
//! wait by identity. An undo brings an item back as itself (its change
//! names the insert), so a parked item's mark comes back exactly where the
//! change puts it. Marks only ever sit at visible items, so their order is
//! just where they are.

use std::cmp::Ordering;
use std::collections::{BTreeSet, HashMap};
use std::ops::Range;

use crate::items::Element;
use meitar::sumtree::cursor::Bias;
use meitar::sumtree::{Item, SeekTarget, SumTree, Summary};

use crate::key::Key;
use crate::oplog::Lv;
use crate::walk::Change;

/// A watched item that's visible, and the items since the mark before.
#[derive(Clone, Debug)]
struct Mark {
    key: Key,
    item: Lv,
    before: usize,
}

/// How many items a stretch of marks covers (theirs and the gaps before
/// them), and the key of the last.
#[derive(Clone, Debug, Default)]
struct Span {
    items: usize,
    last: Option<Key>,
}

impl Summary for Span {
    fn empty() -> Self {
        Span::default()
    }
    fn concat(&mut self, other: &Self) {
        self.items += other.items;
        if other.last.is_some() {
            self.last.clone_from(&other.last);
        }
    }
}

impl Item for Mark {
    type Summary = Span;
    fn summary(&self) -> Span {
        Span {
            items: self.before + 1,
            last: Some(self.key.clone()),
        }
    }
}

/// Seeks, with `Bias::Right`, the mark whose gap holds position `0` or
/// whose item is there.
struct Pos(usize);

impl SeekTarget<Span, Span> for Pos {
    fn cmp_position(&self, position: &Span) -> Ordering {
        self.0.cmp(&position.items)
    }
}

/// Seeks the mark with this key: with `Bias::Left`, the first whose last
/// key reaches it.
struct At<'k>(&'k Key);

impl SeekTarget<Span, Span> for At<'_> {
    fn cmp_position(&self, position: &Span) -> Ordering {
        match &position.last {
            Some(last) => self.0.cmp(last),
            None => Ordering::Greater,
        }
    }
}

/// Where watched items are in a replica's document, kept beside it by the
/// same edits: local ones with [`insert`](Self::insert) and
/// [`delete`](Self::delete), merges and undos with [`apply`](Self::apply).
#[derive(Clone, Default)]
pub struct Anchors {
    marks: SumTree<Mark>,
    /// Items after the last mark.
    tail: usize,
    /// Each visible watched item's mark, and the watched items deleted now.
    keys: HashMap<Lv, Key>,
    parked: BTreeSet<Lv>,
}

impl Anchors {
    /// For a document of `len` items, watching none.
    pub fn new(len: usize) -> Self {
        Anchors {
            tail: len,
            ..Anchors::default()
        }
    }

    /// How many items the document has.
    pub fn len(&self) -> usize {
        self.marks.summary().items + self.tail
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Starts watching `item`, the one at `pos` now (as
    /// [`Identities::item`](crate::Identities::item) names it).
    pub fn watch(&mut self, pos: usize, item: Lv) {
        assert!(pos < self.len(), "item {pos} is past the end");
        if self.keys.contains_key(&item) {
            debug_assert_eq!(self.position(item), Some(pos), "watched elsewhere");
            return;
        }
        self.parked.remove(&item);
        self.place(pos, item);
    }

    /// Starts watching `item`, which is deleted now: it comes back where
    /// an undo puts it. For anchors restored beside a document, say.
    pub fn watch_deleted(&mut self, item: Lv) {
        if !self.keys.contains_key(&item) {
            self.parked.insert(item);
        }
    }

    /// Stops watching `item`.
    pub fn unwatch(&mut self, item: Lv) {
        self.parked.remove(&item);
        if let Some(key) = self.keys.remove(&item) {
            self.unmark(&key, true);
        }
    }

    /// Where `item` is: `None` while it's deleted, or if it isn't watched.
    pub fn position(&self, item: Lv) -> Option<usize> {
        let key = self.keys.get(&item)?;
        let mut cursor = self.marks.cursor::<Span>();
        cursor.seek(&At(key), Bias::Left);
        let mark = cursor.item().expect("a watched item has a mark");
        Some(cursor.start().items + mark.before)
    }

    /// Whether `item` is watched and deleted now, waiting to come back.
    pub fn is_parked(&self, item: Lv) -> bool {
        self.parked.contains(&item)
    }

    /// A change from a merge or an undo.
    pub fn apply<T: Element>(&mut self, change: &Change<'_, T>) {
        match change {
            Change::Insert { pos, items, first } => {
                self.insert(*pos, items.len());
                // Undone items come back as themselves.
                let back: Vec<Lv> = self
                    .parked
                    .range(*first..*first + items.len())
                    .copied()
                    .collect();
                for item in back {
                    self.revive(pos + (item - first), item);
                }
            }
            Change::Delete { range } => self.delete(range.clone()),
            Change::Mark { .. } | Change::Lost { .. } => {}
        }
    }

    /// Parked `item` shows again, at `pos`.
    fn revive(&mut self, pos: usize, item: Lv) {
        self.parked.remove(&item);
        self.place(pos, item);
    }

    /// `n` new items go in at `pos`.
    pub fn insert(&mut self, pos: usize, n: usize) {
        if n == 0 {
            return;
        }
        let grown = self
            .marks
            .update_at::<Span, _>(&Pos(pos), Bias::Right, |m| m.before += n);
        if grown.is_none() {
            self.tail += n;
        }
    }

    /// The items in `range` go. Watched ones among them are parked.
    pub fn delete(&mut self, range: Range<usize>) {
        let at = range.start;
        let mut left = range.len();
        while left > 0 {
            let found = {
                let mut cursor = self.marks.cursor::<Span>();
                cursor.seek(&Pos(at), Bias::Right);
                cursor
                    .item()
                    .map(|m| (m.key.clone(), m.item, at - cursor.start().items))
            };
            let Some((key, item, offset)) = found else {
                self.tail -= left;
                break;
            };
            // From the gap first, then the mark's own item.
            let mut taken = 0;
            self.marks.update_at::<Span, _>(&At(&key), Bias::Left, |m| {
                taken = (m.before - offset).min(left);
                m.before -= taken;
            });
            left -= taken;
            if left > 0 {
                left -= 1;
                self.parked.insert(item);
                self.keys.remove(&item);
                self.unmark(&key, false);
            }
        }
    }

    /// Makes a mark for `item` at `pos`, out of the gap that counts it.
    fn place(&mut self, pos: usize, item: Lv) {
        let found = {
            let mut cursor = self.marks.cursor::<Span>();
            cursor.seek(&Pos(pos), Bias::Right);
            let before = cursor.start().items;
            let prev = cursor.start().last.clone();
            cursor.item().map(|m| (m.key.clone(), before, prev))
        };
        match found {
            Some((next, start, prev)) => {
                let key = Key::between(prev.as_ref(), Some(&next));
                let before = pos - start;
                let mark = Mark {
                    key: key.clone(),
                    item,
                    before,
                };
                self.marks
                    .splice_at::<Span, _, _>(&At(&next), Bias::Left, |m| {
                        let mut old = std::mem::replace(m, mark);
                        old.before -= before + 1;
                        ((), [old])
                    });
                self.keys.insert(item, key);
            }
            None => {
                let start = self.marks.summary().items;
                let key = Key::between(self.marks.summary().last.as_ref(), None);
                let before = pos - start;
                self.tail -= before + 1;
                self.marks.push(Mark {
                    key: key.clone(),
                    item,
                    before,
                });
                self.keys.insert(item, key);
            }
        }
    }

    /// Takes the mark with `key` away: the items its gap counted go to the
    /// next gap, and its own too if it's still in the document (`kept`).
    fn unmark(&mut self, key: &Key, kept: bool) {
        let (before, next) = {
            let mut cursor = self.marks.cursor::<Span>();
            cursor.seek(&At(key), Bias::Left);
            let before = cursor.item().expect("the mark is there").before;
            cursor.next();
            (
                before + usize::from(kept),
                cursor.item().map(|m| m.key.clone()),
            )
        };
        self.marks.remove_at::<Span>(&At(key), Bias::Left);
        match next {
            Some(next) => {
                self.marks
                    .update_at::<Span, _>(&At(&next), Bias::Left, |m| m.before += before);
            }
            None => self.tail += before,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    #[derive(Clone, Debug)]
    enum Step {
        Insert(prop::sample::Index, usize),
        Watch(prop::sample::Index),
        Delete(prop::sample::Index, usize),
        Revive(prop::sample::Index, prop::sample::Index),
        Unwatch(prop::sample::Index),
    }

    fn step() -> impl Strategy<Value = Step> {
        let i = || any::<prop::sample::Index>();
        prop_oneof![
            3 => (i(), 1usize..4).prop_map(|(p, n)| Step::Insert(p, n)),
            3 => i().prop_map(Step::Watch),
            3 => (i(), 1usize..4).prop_map(|(p, n)| Step::Delete(p, n)),
            2 => (i(), i()).prop_map(|(g, p)| Step::Revive(g, p)),
            1 => i().prop_map(Step::Unwatch),
        ]
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(1000))]

        /// Every watched item is where a plain list has it, and a deleted
        /// one is nowhere, till it comes back.
        #[test]
        fn watched_items_are_where_a_list_has_them(steps in prop::collection::vec(step(), 1..60)) {
            let mut a = Anchors::new(3);
            // Each item, by name if it's watched; and the watched ones gone.
            let mut model: Vec<Option<Lv>> = vec![None; 3];
            let mut gone: Vec<Lv> = Vec::new();
            let mut next_item: Lv = 100;
            for s in steps {
                let len = a.len();
                match s {
                    Step::Insert(p, n) => {
                        let pos = p.index(len + 1);
                        a.insert(pos, n);
                        model.splice(pos..pos, vec![None; n]);
                    }
                    Step::Watch(p) if len > 0 => {
                        let pos = p.index(len);
                        if model[pos].is_none() {
                            a.watch(pos, next_item);
                            model[pos] = Some(next_item);
                            next_item += 1;
                        }
                    }
                    Step::Delete(p, n) if len > 0 => {
                        let pos = p.index(len);
                        let end = (pos + n).min(len);
                        a.delete(pos..end);
                        gone.extend(model.drain(pos..end).flatten());
                    }
                    Step::Revive(g, p) if !gone.is_empty() => {
                        let item = gone.remove(g.index(gone.len()));
                        let pos = p.index(len + 1);
                        // As an undo's insert brings it back: one item, itself.
                        let held = vec!['x'];
                        a.apply(&Change::Insert { pos, items: crate::items::Items::<char>::new(&held, 0..1), first: item });
                        model.insert(pos, Some(item));
                    }
                    Step::Unwatch(k) => {
                        let watched: Vec<Lv> = model.iter().flatten().chain(&gone).copied().collect();
                        if !watched.is_empty() {
                            let item = watched[k.index(watched.len())];
                            a.unwatch(item);
                            model.iter_mut().filter(|m| **m == Some(item)).for_each(|m| *m = None);
                            gone.retain(|&g| g != item);
                            prop_assert_eq!(a.position(item), None);
                        }
                    }
                    _ => {}
                }
                prop_assert_eq!(a.len(), model.len());
                for (pos, item) in model.iter().enumerate() {
                    if let Some(item) = *item {
                        prop_assert_eq!(a.position(item), Some(pos));
                        prop_assert!(!a.is_parked(item));
                    }
                }
                for &item in &gone {
                    prop_assert_eq!(a.position(item), None);
                    prop_assert!(a.is_parked(item));
                }
            }
        }
    }
}

//! A list's live places (#82, #115): the sequence its books keep, each
//! place with its item, when it came alive, and whether it shows, in a
//! sum tree that counts places and shown places. So the n-th item shown,
//! where a place is, and how many show before it are each a seek, O(log
//! n), and a merge's changes are applied to it, not worked out again.
//!
//! Each place has an order key (as anchors' marks do, see `anchors.rs`),
//! found from the place by a persistent map, so a place is found by its
//! key. Everything here is persistent: a clone, one of the versions
//! [`ListState`](crate::ListState) keeps for undo, shares all of it.

use std::cmp::Ordering;
use std::ops::Range;

use mamre::cursor::Bias;
use mamre::{Item, SeekTarget, SumTree, Summary};

use crate::key::Key;
use crate::list::Place;
use crate::oplog::Lv;
use crate::pmap::PMap;
use crate::value::Value;

/// One live place.
#[derive(Clone, Debug)]
pub(crate) struct Slot {
    key: Key,
    /// The insert that's here.
    pub(crate) place: Lv,
    /// The item it's a place of (see [`Place::item`]).
    pub(crate) item: Lv,
    /// The event it came alive by: its insert, or the latest undelete that
    /// brought it back, if that's later.
    pub(crate) came: Lv,
    /// Whether the list shows it: by the list alone, the item's latest
    /// place to come alive; for a tree's node, where the tree puts it.
    pub(crate) shown: bool,
    /// Whether its item is a tree's node (#71).
    pub(crate) node: bool,
    pub(crate) value: Value,
}

/// A place to put in: a [`Slot`] before it has its key.
pub(crate) struct NewPlace {
    pub(crate) place: Lv,
    pub(crate) item: Lv,
    pub(crate) came: Lv,
    pub(crate) shown: bool,
    pub(crate) node: bool,
    pub(crate) value: Value,
}

/// How many places a stretch holds, how many show, how many are nodes',
/// and the last one's key.
#[derive(Clone, Debug, Default)]
pub(crate) struct Count {
    places: usize,
    shown: usize,
    nodes: usize,
    last: Option<Key>,
}

impl Summary for Count {
    fn empty() -> Self {
        Count::default()
    }
    fn concat(&mut self, other: &Self) {
        self.places += other.places;
        self.shown += other.shown;
        self.nodes += other.nodes;
        if other.last.is_some() {
            self.last.clone_from(&other.last);
        }
    }
}

impl Item for Slot {
    type Summary = Count;
    fn summary(&self) -> Count {
        Count {
            places: 1,
            shown: usize::from(self.shown),
            nodes: usize::from(self.node),
            last: Some(self.key.clone()),
        }
    }
}

/// Place `n` (with [`Bias::Right`]).
struct Nth(usize);

impl SeekTarget<Count, Count> for Nth {
    fn cmp_position(&self, position: &Count) -> Ordering {
        self.0.cmp(&position.places)
    }
}

/// The `n`-th place shown (with [`Bias::Right`]).
struct NthShown(usize);

impl SeekTarget<Count, Count> for NthShown {
    fn cmp_position(&self, position: &Count) -> Ordering {
        self.0.cmp(&position.shown)
    }
}

/// The place with key `k` (with [`Bias::Left`]).
struct At<'k>(&'k Key);

impl SeekTarget<Count, Count> for At<'_> {
    fn cmp_position(&self, position: &Count) -> Ordering {
        match &position.last {
            Some(last) => self.0.cmp(last),
            None => Ordering::Greater,
        }
    }
}

/// Where a place is: its position among all the places, and among those
/// shown before it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Spot {
    pub(crate) pos: usize,
    pub(crate) shown_before: usize,
}

#[derive(Clone, Default)]
pub(crate) struct Live {
    tree: SumTree<Slot>,
    /// Each live place's key.
    keys: PMap<Lv, Key>,
    /// Each item's live places, in the order they went in.
    items: PMap<Lv, Vec<Lv>>,
}

impl Live {
    /// A list's places worked out some other way (from the history), kept
    /// as a live list is, to be read the same way.
    pub(crate) fn from_places(places: &[Place]) -> Live {
        let mut live = Live::default();
        let new = places
            .iter()
            .map(|p| NewPlace {
                place: p.place,
                item: p.item,
                came: p.place,
                shown: p.shown,
                node: false,
                value: p.value.clone(),
            })
            .collect();
        live.insert(0, new);
        live
    }

    /// How many places, shown or hidden.
    pub(crate) fn len(&self) -> usize {
        self.tree.summary().places
    }

    /// How many places show: one for each item shown.
    pub(crate) fn shown_len(&self) -> usize {
        self.tree.summary().shown
    }

    /// Whether any place is a tree's node's.
    pub(crate) fn has_nodes(&self) -> bool {
        self.tree.summary().nodes > 0
    }

    /// Puts `new` in at `pos`, in order.
    pub(crate) fn insert(&mut self, pos: usize, new: Vec<NewPlace>) {
        if new.is_empty() {
            return;
        }
        let (mut prev, next) = {
            let mut cursor = self.tree.cursor::<Count>();
            cursor.seek(&Nth(pos), Bias::Right);
            (cursor.start().last.clone(), cursor.item().map(|s| s.key.clone()))
        };
        let mut slots = Vec::with_capacity(new.len());
        for n in new {
            let key = Key::between(prev.as_ref(), next.as_ref());
            self.keys.insert(n.place, key.clone());
            let mut places = self.items.get(&n.item).cloned().unwrap_or_default();
            places.push(n.place);
            self.items.insert(n.item, places);
            prev = Some(key.clone());
            slots.push(Slot {
                key,
                place: n.place,
                item: n.item,
                came: n.came,
                shown: n.shown,
                node: n.node,
                value: n.value,
            });
        }
        self.tree.insert::<Count>(&Nth(pos), Bias::Right, slots);
    }

    /// Takes out the places at `range`, and returns them.
    pub(crate) fn remove(&mut self, range: Range<usize>) -> Vec<Slot> {
        let gone: Vec<Slot> = {
            let mut cursor = self.tree.cursor::<Count>();
            cursor.seek(&Nth(range.start), Bias::Right);
            let mut gone = Vec::with_capacity(range.len());
            for _ in range.clone() {
                gone.push(cursor.item().expect("the range is in the list").clone());
                cursor.next();
            }
            gone
        };
        self.tree.remove::<Count>(&Nth(range.start), &Nth(range.end), Bias::Right);
        for s in &gone {
            self.keys.remove(&s.place);
            let left = self.items.update(&s.item, |places| {
                places.retain(|&p| p != s.place);
                places.is_empty()
            });
            if left == Some(true) {
                self.items.remove(&s.item);
            }
        }
        gone
    }

    /// Where live place `place` is, and its slot.
    pub(crate) fn find(&self, place: Lv) -> Option<(Spot, &Slot)> {
        let key = self.keys.get(&place)?;
        let mut cursor = self.tree.cursor::<Count>();
        cursor.seek(&At(key), Bias::Left);
        let slot = cursor.item().expect("a live place has a slot");
        let spot = Spot { pos: cursor.start().places, shown_before: cursor.start().shown };
        Some((spot, slot))
    }

    /// Changes live place `place`'s slot in place.
    pub(crate) fn update<R>(&mut self, place: Lv, f: impl FnOnce(&mut Slot) -> R) -> Option<R> {
        let key = self.keys.get(&place)?.clone();
        self.tree.update_at::<Count, _>(&At(&key), Bias::Left, f)
    }

    /// The place at `pos`.
    pub(crate) fn at(&self, pos: usize) -> Option<&Slot> {
        let mut cursor = self.tree.cursor::<Count>();
        cursor.seek(&Nth(pos), Bias::Right);
        cursor.item()
    }

    /// The `n`-th place shown, and where it is.
    pub(crate) fn nth_shown(&self, n: usize) -> Option<(usize, &Slot)> {
        let mut cursor = self.tree.cursor::<Count>();
        cursor.seek(&NthShown(n), Bias::Right);
        let slot = cursor.item()?;
        Some((cursor.start().places, slot))
    }

    /// `item`'s live places, in the order they went in.
    pub(crate) fn places_of(&self, item: Lv) -> &[Lv] {
        self.items.get(&item).map_or(&[], |p| p)
    }

    /// The place showing `item`, if one does.
    pub(crate) fn shown_place_of(&self, item: Lv) -> Option<(Spot, &Slot)> {
        self.places_of(item).iter().filter_map(|&p| self.find(p)).find(|(_, s)| s.shown)
    }

    /// Every place, in order.
    pub(crate) fn iter(&self) -> impl Iterator<Item = &Slot> {
        self.tree.iter()
    }

    /// Every place, in order, as [`Place`]s.
    pub(crate) fn places(&self) -> Vec<Place> {
        self.iter().enumerate().map(|(pos, s)| s.as_place(pos)).collect()
    }
}

impl Slot {
    pub(crate) fn as_place(&self, pos: usize) -> Place {
        Place {
            pos,
            place: self.place,
            item: self.item,
            shown: self.shown,
            value: self.value.clone(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn new(place: Lv, shown: bool) -> NewPlace {
        NewPlace { place, item: place % 5, came: place, shown, node: false, value: Value::Null }
    }

    #[test]
    fn matches_a_vec() {
        let mut live = Live::default();
        let mut want: Vec<(Lv, bool)> = Vec::new();
        let mut x: usize = 11;
        let mut next = 0;
        for _ in 0..1500 {
            x = x.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            let r = x >> 33;
            if want.is_empty() || r % 3 != 0 {
                let pos = r % (want.len() + 1);
                let n = 1 + (r >> 8) % 3;
                let added: Vec<(Lv, bool)> = (0..n).map(|k| (next + k, (next + k) % 2 == 0)).collect();
                next += n;
                live.insert(pos, added.iter().map(|&(p, s)| new(p, s)).collect());
                want.splice(pos..pos, added);
            } else {
                let a = r % want.len();
                let b = (a + 1 + (r >> 8) % 3).min(want.len());
                let gone: Vec<Lv> = live.remove(a..b).iter().map(|s| s.place).collect();
                let w: Vec<Lv> = want.drain(a..b).map(|(p, _)| p).collect();
                assert_eq!(gone, w);
            }
            assert_eq!(live.len(), want.len());
            let shown: Vec<usize> = (0..want.len()).filter(|&i| want[i].1).collect();
            assert_eq!(live.shown_len(), shown.len());
            for (n, &i) in shown.iter().enumerate().step_by(7) {
                assert_eq!(live.nth_shown(n).map(|(pos, s)| (pos, s.place)), Some((i, want[i].0)));
            }
            for (i, &(p, _)) in want.iter().enumerate().step_by(5) {
                let (spot, slot) = live.find(p).expect("live");
                assert_eq!((spot.pos, slot.place), (i, p));
                assert_eq!(spot.shown_before, want[..i].iter().filter(|w| w.1).count());
                assert!(live.places_of(p % 5).contains(&p));
            }
        }
        let got: Vec<Lv> = live.iter().map(|s| s.place).collect();
        assert_eq!(got, want.iter().map(|w| w.0).collect::<Vec<_>>());
    }
}

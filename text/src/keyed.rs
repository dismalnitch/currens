//! Every map's keys as they are now (mamre#103): kept as events land, so
//! reading a key is a seek, not a walk of the whole history.
//!
//! One [`SumTree`] holds every map's entries, ordered by map and then key,
//! with "the largest key so far" as its summary: an ordered map on the tree,
//! as `SeekTarget`'s docs describe. Its nodes are shared through `Arc`, so a
//! clone of every map's state at once costs a pointer, and a write to a
//! shared tree copies only the path down to its entry. That's what a step's
//! "before", or a keyframe of history, can be kept as.
//!
//! Each entry keeps its key's winning write and every write to it: the
//! winner is decided as writes arrive ([`OpLog::write_beats`]); the writes
//! it hadn't seen are worked out only when asked ([`OpLog::unseen_by`]),
//! since only [`Text::written`](crate::Text::written) reports them.

use std::cmp::Ordering;

use mamre::cursor::Bias;
use mamre::{Item, SeekTarget, SumTree, Summary};
use mamre_egg_walker::{Lv, OpLog};

/// A map's key: the map (`None` for the root map) and the key's name.
pub(crate) type Key = (Option<Lv>, String);

/// One key of one map: its winning write, and every write to it.
#[derive(Clone, Debug)]
pub(crate) struct Entry {
    pub key: Key,
    /// The winning write: it may remove the key.
    pub by: Lv,
    /// Every write to the key, in the order they arrived.
    pub writes: Vec<Lv>,
}

/// The largest key in a stretch of entries: the last one, since they're in
/// order.
#[derive(Clone, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct Last(Option<Key>);

impl Summary for Last {
    fn empty() -> Self {
        Last(None)
    }
    fn concat(&mut self, other: &Self) {
        if other.0.is_some() {
            self.0.clone_from(&other.0);
        }
    }
}

impl Item for Entry {
    type Summary = Last;
    fn summary(&self) -> Last {
        Last(Some(self.key.clone()))
    }
}

/// A key to seek, borrowed: where a position (the largest key so far)
/// stands against it.
struct Find<'a>(Option<Lv>, &'a str);

impl SeekTarget<Last, Last> for Find<'_> {
    fn cmp_position(&self, position: &Last) -> Ordering {
        match &position.0 {
            None => Ordering::Greater,
            Some((map, key)) => (self.0, self.1).cmp(&(*map, key.as_str())),
        }
    }
}

/// Every map's keys, as they are now.
#[derive(Clone, Default)]
pub(crate) struct Keys {
    tree: SumTree<Entry>,
}

impl Keys {
    /// Key `key` of `map`, if it's ever been written.
    pub fn get(&self, map: Option<Lv>, key: &str) -> Option<&Entry> {
        let mut c = self.tree.cursor::<Last>();
        c.seek(&Find(map, key), Bias::Left);
        c.item().filter(|e| e.key.0 == map && e.key.1 == key)
    }

    /// Every key of `map` ever written, in order.
    pub fn of(&self, map: Option<Lv>) -> Vec<&Entry> {
        let mut c = self.tree.cursor::<Last>();
        c.seek(&Find(map, ""), Bias::Left);
        let mut out = Vec::new();
        while let Some(e) = c.item() {
            if e.key.0 != map {
                break;
            }
            out.push(e);
            c.next();
        }
        out
    }

    /// Takes write `lv` to `key` of `map`: the key's winner if it beats the
    /// one there.
    pub fn write<T: Clone>(&mut self, log: &OpLog<T>, map: Option<Lv>, key: &str, lv: Lv) {
        let find = Find(map, key);
        let fresh = || Entry { key: (map, key.to_string()), by: lv, writes: vec![lv] };
        let here = {
            let mut c = self.tree.cursor::<Last>();
            c.seek(&find, Bias::Left);
            c.item().map(|e| e.key.0 == map && e.key.1 == key)
        };
        match here {
            Some(true) => {
                self.tree.update_at::<Last, _>(&find, Bias::Left, |e| {
                    e.writes.push(lv);
                    if log.write_beats(lv, e.by) {
                        e.by = lv;
                    }
                });
            }
            // The first key past it: the new one goes before it.
            Some(false) => {
                self.tree.splice_at::<Last, _, _>(&find, Bias::Left, |e| {
                    let after = std::mem::replace(e, fresh());
                    ((), std::iter::once(after))
                });
            }
            None => self.tree.push(fresh()),
        }
    }
}

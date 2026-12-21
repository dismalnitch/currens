//! Every map's keys as they are now (mamre#103): kept as events land, so
//! reading a key is a lookup, not a walk of the whole history.
//!
//! The maps by id, each one's keys in order: a `HashMap`, as maps are only
//! ever looked up, of `BTreeMap`s, so a map's keys come out in the same
//! order on every replica. Only the state now: what came before is in the
//! log, and undo reads what each step replaced from what it noted (#113),
//! not from a copy of this.
//!
//! Each entry keeps its key's winning write and every write to it: the
//! winner is decided as writes arrive ([`OpLog::write_beats`]); the writes
//! it hadn't seen are worked out only when asked ([`OpLog::unseen_by`]),
//! since only [`Text::written`](crate::Text::written) reports them.

use std::collections::{BTreeMap, HashMap};

use currens::{Lv, OpLog};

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

/// Every map's keys, as they are now.
#[derive(Clone, Default)]
pub(crate) struct Keys {
    maps: HashMap<Option<Lv>, BTreeMap<String, Entry>>,
}

impl Keys {
    /// Key `key` of `map`, if it's ever been written.
    pub fn get(&self, map: Option<Lv>, key: &str) -> Option<&Entry> {
        self.maps.get(&map)?.get(key)
    }

    /// Every key of `map` ever written, in order.
    pub fn of(&self, map: Option<Lv>) -> Vec<&Entry> {
        self.maps.get(&map).map(|keys| keys.values().collect()).unwrap_or_default()
    }

    /// Takes write `lv` to `key` of `map`: the key's winner if it beats the
    /// one there.
    pub fn write<T: Clone>(&mut self, log: &OpLog<T>, map: Option<Lv>, key: &str, lv: Lv) {
        let keys = self.maps.entry(map).or_default();
        match keys.get_mut(key) {
            Some(e) => {
                e.writes.push(lv);
                if log.view().write_beats(lv, e.by) {
                    e.by = lv;
                }
            }
            None => {
                keys.insert(key.to_string(), Entry { key: (map, key.to_string()), by: lv, writes: vec![lv] });
            }
        }
    }
}

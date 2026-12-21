//! Every map's keys as they are now (#70, #103, #115): kept as events
//! land, so reading a key is a lookup, not a walk of the whole history.
//!
//! The maps by id, each one's keys in order: a `HashMap`, as maps are only
//! ever looked up, of `BTreeMap`s, so a map's keys come out in the same
//! order on every replica. Only the state now: what came before is in the
//! log.
//!
//! Each key keeps its winning write and every write to it: the winner is
//! decided as writes arrive ([`Log::write_beats`]); the writes it hadn't
//! seen are worked out only when asked ([`Log::unseen_by`]).
//!
//! Undo (#113): a write made here notes, for its step, the write its key
//! held when the step began, so the step's undo puts that back without
//! reading the history. A note is taken only when nothing but the step
//! itself has landed since it began; without one, undo reads the history.
//! Notes are memory only, as the undo stacks are.

use std::collections::{BTreeMap, HashMap};

use crate::lists::ListState;
use crate::oplog::{AgentId, Log, Lv, OpLog};
use crate::value::Value;

/// One key of one map: its winning write, and every write to it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KeyWrites {
    /// The winning write: it may remove the key.
    pub by: Lv,
    /// Every write to the key, in the order they arrived.
    pub writes: Vec<Lv>,
}

/// Every map of a document, at the log's latest version.
#[derive(Clone, Default)]
pub struct MapState {
    maps: HashMap<Option<Lv>, BTreeMap<String, KeyWrites>>,
    /// The events taken in: the log's first `seen`.
    seen: usize,
    /// For each step (by its first event), map and key it wrote, the
    /// write the key held when the step began: `None` if none had.
    notes: HashMap<(Lv, Option<Lv>, String), Option<Lv>>,
}

impl MapState {
    pub fn new() -> Self {
        Self::default()
    }

    /// Key `key` of `map` (`None`: the root map), if it's ever been
    /// written.
    pub fn get(&self, map: Option<Lv>, key: &str) -> Option<&KeyWrites> {
        self.maps.get(&map)?.get(key)
    }

    /// Every key of `map` ever written, in order.
    pub fn keys(&self, map: Option<Lv>) -> impl Iterator<Item = (&str, &KeyWrites)> {
        self.maps.get(&map).into_iter().flat_map(|keys| keys.iter().map(|(k, w)| (k.as_str(), w)))
    }

    /// Takes in the log's writes since last time: the keys they wrote, by
    /// map, in the order they landed.
    pub fn catch_up<T: Clone>(&mut self, log: Log<'_, T>) -> Vec<(Option<Lv>, String)> {
        let mut written = Vec::new();
        for lv in self.seen..log.len() {
            if let Some((map, key, _)) = log.write(lv) {
                self.take(log, map, key, lv);
                written.push((map, key.to_string()));
            }
        }
        self.seen = log.len();
        written
    }

    /// Whether every write in `log` is taken in.
    pub(crate) fn caught_up<T>(&self, log: Log<'_, T>) -> bool {
        self.seen == log.len()
    }

    /// Takes write `lv` to `key` of `map`: the key's winner if it beats the
    /// one there.
    fn take<T: Clone>(&mut self, log: Log<'_, T>, map: Option<Lv>, key: &str, lv: Lv) {
        let keys = self.maps.entry(map).or_default();
        match keys.get_mut(key) {
            Some(e) => {
                e.writes.push(lv);
                if log.write_beats(lv, e.by) {
                    e.by = lv;
                }
            }
            None => {
                keys.insert(key.to_string(), KeyWrites { by: lv, writes: vec![lv] });
            }
        }
    }

    /// Sets `key` in `map` to `value`, at the log's version: as
    /// [`OpLog::add_set`].
    pub fn set<T: Clone>(&mut self, log: &mut OpLog<T>, map: Option<Lv>, agent: AgentId, key: &str, value: Value) -> Vec<Lv> {
        self.note(log.view(), agent, map, key);
        let parents = log.version().to_vec();
        let v = log.add_set(map, agent, &parents, key, value);
        self.catch_up(log.view());
        v
    }

    /// Removes `key` from `map`, at the log's version: as
    /// [`OpLog::add_remove`].
    pub fn remove<T: Clone>(&mut self, log: &mut OpLog<T>, map: Option<Lv>, agent: AgentId, key: &str) -> Vec<Lv> {
        self.note(log.view(), agent, map, key);
        let parents = log.version().to_vec();
        let v = log.add_remove(map, agent, &parents, key);
        self.catch_up(log.view());
        v
    }

    /// Notes what `key` of `map` held when the step `agent`'s next write
    /// belongs to began, if it can tell: everything since is the step's
    /// own, and the key's winner now isn't.
    fn note<T: Clone>(&mut self, log: Log<'_, T>, agent: AgentId, map: Option<Lv>, key: &str) {
        self.catch_up(log);
        let (step, _) = ListState::step_of(log, agent, false);
        let id = (step, map, key.to_string());
        if self.notes.contains_key(&id) {
            return;
        }
        if (step..log.len()).any(|e| log.event(e).agent != agent) {
            return;
        }
        let held = self.get(map, key).map(|e| e.by);
        if held.is_some_and(|by| by >= step) {
            return;
        }
        self.notes.insert(id, held);
    }

    /// What the step whose first event is `step` noted `key` of `map` held
    /// when it began: `Some(None)` if nothing; `None` if it didn't note.
    pub(crate) fn noted(&self, step: Lv, map: Option<Lv>, key: &str) -> Option<Option<Lv>> {
        self.notes.get(&(step, map, key.to_string())).copied()
    }

    /// Notes, for the step whose first event is `step`, that `key` of `map`
    /// held `held` when it began: an undo's own step, for its redo.
    pub(crate) fn note_held(&mut self, step: Lv, map: Option<Lv>, key: &str, held: Option<Lv>) {
        self.notes.entry((step, map, key.to_string())).or_insert(held);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Accountant;

    fn value(log: &OpLog<char>, maps: &MapState, key: &str) -> Option<Value> {
        let by = maps.get(None, key)?.by;
        log.view().write(by).and_then(|(_, _, v)| v.cloned())
    }

    #[test]
    fn undo_and_redo_read_the_notes() {
        let mut log = OpLog::<char>::new();
        let a = log.agent("a");
        let mut maps = MapState::new();
        let mut books = Accountant::new();
        let mut lists = crate::ListState::new();
        let mut trees = crate::TreeState::new();
        let one = maps.set(&mut log, None, a, "k", Value::Int(1))[0];
        log.end_step(a);
        let two = maps.set(&mut log, None, a, "k", Value::Int(2))[0];
        log.end_step(a);
        assert_eq!(maps.noted(one, None, "k"), Some(None));
        assert_eq!(maps.noted(two, None, "k"), Some(Some(one)));

        let version = log.version().to_vec();
        books.merge(log.view(), &version);
        let undo = log.len();
        books.make_undo_kept(&mut log, a, None, Some(crate::Kept { lists: &mut lists, maps: &mut maps, trees: &mut trees })).expect("an undo");
        maps.catch_up(log.view());
        assert_eq!(value(&log, &maps, "k"), Some(Value::Int(1)));
        // The undo's own step noted what it replaced, for its redo.
        assert_eq!(maps.noted(undo, None, "k"), Some(Some(two)));

        let version = log.version().to_vec();
        books.merge(log.view(), &version);
        books.make_redo_kept(&mut log, a, None, Some(crate::Kept { lists: &mut lists, maps: &mut maps, trees: &mut trees })).expect("a redo");
        maps.catch_up(log.view());
        assert_eq!(value(&log, &maps, "k"), Some(Value::Int(2)));
    }

    #[test]
    fn no_note_once_someone_else_lands_in_the_step() {
        let mut log = OpLog::<char>::new();
        let a = log.agent("a");
        let b = log.agent("b");
        let mut maps = MapState::new();
        log.begin_group(a);
        let first = maps.set(&mut log, None, a, "x", Value::Int(1))[0];
        maps.set(&mut log, None, b, "y", Value::Int(1));
        maps.set(&mut log, None, a, "k", Value::Int(1));
        log.end_group(a);
        assert_eq!(maps.noted(first, None, "x"), Some(None));
        assert_eq!(maps.noted(first, None, "k"), None);
    }
}

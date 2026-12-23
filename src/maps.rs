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

use crate::items::Element;
use crate::container::{Container, Reversal};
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

    /// Every map ever written to: `None` is the root map.
    pub(crate) fn written(&self) -> impl Iterator<Item = Option<Lv>> + '_ {
        self.maps.keys().copied()
    }

    /// Takes in the log's writes since last time: the keys they wrote, by
    /// map, in the order they landed.
    pub fn catch_up<T: Element>(&mut self, log: Log<'_, T>) -> Vec<(Option<Lv>, String)> {
        let mut written = Vec::new();
        // A write is a run of its own.
        for (lv, ..) in log.run_pieces(self.seen..log.len()) {
            if let Some((map, key, _)) = log.write(lv) {
                self.take(log, map, key, lv);
                written.push((map, key.to_string()));
            }
        }
        self.seen = log.len();
        written
    }

    /// Takes write `lv` to `key` of `map`: the key's winner if it beats the
    /// one there.
    fn take<T: Element>(&mut self, log: Log<'_, T>, map: Option<Lv>, key: &str, lv: Lv) {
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
    pub fn set<T: Element>(&mut self, log: &mut OpLog<T>, map: Option<Lv>, agent: AgentId, key: &str, value: Value) -> Vec<Lv> {
        self.note(log.view(), agent, map, key);
        let parents = log.version().to_vec();
        let v = log.add_set(map, agent, &parents, key, value);
        self.catch_up(log.view());
        v
    }

    /// Removes `key` from `map`, at the log's version: as
    /// [`OpLog::add_remove`].
    pub fn remove<T: Element>(&mut self, log: &mut OpLog<T>, map: Option<Lv>, agent: AgentId, key: &str) -> Vec<Lv> {
        self.note(log.view(), agent, map, key);
        let parents = log.version().to_vec();
        let v = log.add_remove(map, agent, &parents, key);
        self.catch_up(log.view());
        v
    }

    /// Notes what `key` of `map` held when the step `agent`'s next write
    /// belongs to began, if it can tell: everything since is the step's
    /// own, and the key's winner now isn't.
    fn note<T: Element>(&mut self, log: Log<'_, T>, agent: AgentId, map: Option<Lv>, key: &str) {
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

impl Container for MapState {
    type Id = Option<Lv>;
    type Changed = (Option<Lv>, String);

    fn catch_up<T: Element>(&mut self, log: Log<'_, T>) -> Vec<(Option<Lv>, String)> {
        MapState::catch_up(self, log)
    }

    fn seen(&self) -> usize {
        self.seen
    }

    fn container_of<T: Element>(log: Log<'_, T>, e: Lv) -> Option<Option<Lv>> {
        log.write(e).map(|(map, _, _)| map)
    }

    /// Puts back what a step's map writes its writes to map `id` changed (#70): each key
    /// they wrote whose winning write at `now` is still the step's (`in_step`)
    /// goes back to what it held at `before`, the step's start. A container it
    /// held comes back by reference, so it's the same container. Returns the
    /// version after, from `v`.
    ///
    /// With `kept` (trusted), the winners now and the writes noted
    /// when the step began are read from it, not the history (#113), and the
    /// undo's own step notes what each key it writes held, for its redo.
    fn reverse<T: Element>(
        kept: Option<&mut Self>,
        log: &mut OpLog<T>,
        agent: AgentId,
        r: &Reversal<'_>,
        id: Self::Id,
        evs: &[Lv],
        v: Vec<Lv>,
    ) -> Vec<Lv> {
        let _ = id;
        let (now, before, in_step) = (r.now, r.before, r.in_step);
        let writes = evs;
        let mut maps = kept;
        let mut v = v;
        // The step's last write to each key.
        let mut keys: BTreeMap<Option<Lv>, BTreeMap<String, Lv>> = BTreeMap::new();
        for &w in writes {
            let (map, key, _) = log.view().write(w).expect("a map's write");
            let last = keys.entry(map).or_default().entry(key.to_string()).or_insert(w);
            *last = (*last).max(w);
        }
        // What a write set, a new container named by its write.
        let set = |log: Log<'_, T>, w: Lv| match log.write(w).expect("a map's write").2 {
            Some(Value::New(_)) => Some(Value::Ref(w)),
            other => other.cloned(),
        };
        // Each key's winner now and when the step began, from the kept maps
        // where they have it, else from the history (read once per map).
        let mut puts: Vec<(Option<Lv>, String, Option<Lv>)> = Vec::new();
        for (map, keys) in keys {
            // Each key's winner now and at `before`, by the history.
            let mut history: Option<(BTreeMap<String, Lv>, BTreeMap<String, Lv>)> = None;
            for (key, mine) in keys {
                let kept = maps.as_deref().map(|ms| (ms.get(map, &key).map(|e| e.by), ms.noted(r.step, map, &key)));
                if !matches!(kept, Some((_, Some(_)))) && history.is_none() {
                    history = Some((winners(log.view(), map, now), winners(log.view(), map, before)));
                }
                let (then, was) = match kept {
                    Some((then, Some(was))) => {
                        debug_assert_eq!(then, winners(log.view(), map, now).get(&key).copied(), "kept maps differ from the history");
                        debug_assert_eq!(was, winners(log.view(), map, before).get(&key).copied(), "a map note differs from the history");
                        (then, was)
                    }
                    Some((then, None)) => (then, history.as_ref().expect("read").1.get(&key).copied()),
                    None => {
                        let (t, w) = history.as_ref().expect("read");
                        (t.get(&key).copied(), w.get(&key).copied())
                    }
                };
                // Put back only what's still the step's: its write wins, or this
                // person's own undo or redo since put the step's value back (an
                // undo of the step after it). Anyone else's write since stays.
                let still = then.is_some_and(|by| {
                    in_step.contains(&by) || (log.same_person(log.view().event(by).agent, agent) && set(log.view(), by) == set(log.view(), mine))
                });
                if still {
                    if let Some(ms) = maps.as_deref_mut() {
                        ms.note_held(r.undo, map, &key, then);
                    }
                    puts.push((map, key, was));
                }
            }
        }
        for (map, key, was) in puts {
            v = match was.map(|w| (w, log.view().write(w).expect("a map's write").2.cloned())) {
                Some((w, Some(Value::New(_)))) => log.add_set(map, agent, &v, &key, Value::Ref(w)),
                Some((_, Some(value))) => log.add_set(map, agent, &v, &key, value),
                Some((_, None)) | None => log.add_remove(map, agent, &v, &key),
            };
        }
        v
    }

    fn check<T: Element>(&self, log: Log<'_, T>, id: Option<Lv>) {
        let kept: BTreeMap<String, Lv> = self.keys(id).map(|(k, w)| (k.to_string(), w.by)).collect();
        assert_eq!(kept, winners(log, id, log.version()), "a kept map differs from the history");
    }

    fn growth(&self) -> usize {
        self.notes
            .keys()
            .map(|(_, _, key)| std::mem::size_of::<((Lv, Option<Lv>, String), Option<Lv>)>() + key.len())
            .sum()
    }
}

/// Each key of `map` written by `version`, with its winning write.
fn winners<T: Element>(log: Log<'_, T>, map: Option<Lv>, version: &[Lv]) -> BTreeMap<String, Lv> {
    log.map_writes(map, version).into_iter().map(|(k, w)| (k, w.by)).collect()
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
        books.make_undo_kept(&mut log, a, None, Some(crate::Kept { lists: &mut lists, maps: &mut maps, trees: &mut trees, texts: Default::default() })).expect("an undo");
        maps.catch_up(log.view());
        assert_eq!(value(&log, &maps, "k"), Some(Value::Int(1)));
        // The undo's own step noted what it replaced, for its redo.
        assert_eq!(maps.noted(undo, None, "k"), Some(Some(two)));

        let version = log.version().to_vec();
        books.merge(log.view(), &version);
        books.make_redo_kept(&mut log, a, None, Some(crate::Kept { lists: &mut lists, maps: &mut maps, trees: &mut trees, texts: Default::default() })).expect("a redo");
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

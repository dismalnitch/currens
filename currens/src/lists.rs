//! Every list's items, and where the tree puts each node, kept as the log
//! grows (mamre#103): what [`OpLog::list_places`] and
//! [`OpLog::placement`] work out from the whole history, worked out here
//! from what's new.
//!
//! Each list keeps its own log (as [`OpLog::list_log`] makes it, grown
//! run by run), its books, merged only with what's new, and when each of
//! its places came back. A list nothing new touched is left as it was:
//! its places don't change with other lists' events. The tree's
//! placement is worked out again from the kept places, and only when a
//! node's place changed.
//!
//! It reads the log's latest version only, so the writes here are for
//! a replica writing at its latest, as an editor does. An undo or redo
//! (mamre#113) reads the lists now from here, and the lists before the
//! step it reverses from the recent versions kept here, in memory: a step
//! older than those is still worked out from the history.

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::sync::Arc;

use crate::accountant::Accountant;
use crate::list::Place;
use crate::oplog::{AgentId, Lv, OpLog, RunOp};
use crate::tree::Placed;
use crate::value::{ContainerKind, Value};

/// One list, kept.
struct Kept {
    /// The list's own log, up to [`ListState::seen`] when last touched.
    log: OpLog<Value>,
    books: Accountant,
    /// When each place came back: the latest undelete that did.
    alive: HashMap<Lv, Lv>,
    /// Its places by this list alone, each with the event it came alive
    /// by, and whether it's a tree's node's. Shared with the versions
    /// [`ListState`] keeps from before.
    places: Arc<Vec<(Place, Lv, bool)>>,
}

/// Every list's places and the tree's placement at one earlier version:
/// what an undo asks about the version before the step it reverses.
#[derive(Clone)]
#[allow(clippy::type_complexity)]
struct Past {
    lists: BTreeMap<Lv, Arc<Vec<(Place, Lv, bool)>>>,
    placed: Arc<HashMap<Lv, Placed>>,
}

/// How many earlier versions are kept for undo and redo: one is kept each
/// time the lists take in events, so this is about how many recent edits
/// an undo or redo can reverse without working out the history again.
const KEPT_VERSIONS: usize = 256;

/// Every list of a document, and the tree, at the log's latest version.
#[derive(Default)]
pub struct ListState {
    lists: BTreeMap<Lv, Kept>,
    placed: Arc<HashMap<Lv, Placed>>,
    /// The events taken in: the log's first `seen`.
    seen: usize,
    /// The log's version when they were last taken in.
    version: Vec<Lv>,
    /// Whether any node has had a place: until one has, there's no tree.
    trees: bool,
    /// The latest earlier versions, latest last, each with its lists as
    /// they were then: memory only, never saved (an undo of an older step
    /// works its version out from the history, as before).
    past: VecDeque<(Vec<Lv>, Past)>,
    /// Lists changed by events taken in for an undo or redo, which the
    /// next [`catch_up`](Self::catch_up) reports too.
    pending: BTreeSet<Lv>,
}

impl ListState {
    pub fn new() -> Self {
        Self::default()
    }

    /// Takes in the log's events since last time: the lists they changed,
    /// in order, counting the lists a node moved out of and into.
    pub fn catch_up<T: Clone>(&mut self, log: &OpLog<T>) -> Vec<Lv> {
        let mut touched = self.take_in(log);
        touched.append(&mut self.pending);
        touched.into_iter().collect()
    }

    /// [`catch_up`](Self::catch_up) for an undo or redo partway through:
    /// what changed is reported by the next `catch_up`.
    pub(crate) fn catch_up_quietly<T: Clone>(&mut self, log: &OpLog<T>) {
        let mut touched = self.take_in(log);
        self.pending.append(&mut touched);
    }

    /// Takes in the log's new events, keeping the version they move on
    /// from: the lists they changed.
    fn take_in<T: Clone>(&mut self, log: &OpLog<T>) -> BTreeSet<Lv> {
        if self.seen == log.len() {
            return BTreeSet::new();
        }
        let past = Past {
            lists: self.lists.iter().map(|(&l, k)| (l, k.places.clone())).collect(),
            placed: self.placed.clone(),
        };
        self.past.push_back((std::mem::take(&mut self.version), past));
        if self.past.len() > KEPT_VERSIONS {
            self.past.pop_front();
        }
        let touched = self.take_in_new(log);
        self.version = log.version().to_vec();
        touched
    }

    fn take_in_new<T: Clone>(&mut self, log: &OpLog<T>) -> BTreeSet<Lv> {
        let fresh = self.seen;
        let mut touched: BTreeSet<Lv> = BTreeSet::new();
        for lv in fresh..log.len() {
            if let Some((_, _, Some(Value::New(ContainerKind::List)))) = log.write(lv) {
                self.lists.insert(
                    lv,
                    Kept {
                        log: OpLog::new(),
                        books: Accountant::new(),
                        alive: HashMap::new(),
                        places: Arc::new(Vec::new()),
                    },
                );
            } else if let Some(t) = log.target(lv)
                && self.lists.contains_key(&t)
            {
                touched.insert(t);
                if log.is_node(lv) {
                    self.trees = true;
                }
            }
        }
        self.seen = log.len();
        for &l in &touched {
            let kept = self.lists.get_mut(&l).expect("a list made before its events");
            let from = kept.log.len();
            log.project_list(l, &mut kept.log);
            kept.books.merge(&kept.log, log.version());
            // The undeletes it hadn't taken in: all seen, at the latest.
            let first = kept.log.runs.partition_point(|r| r.start + r.len() <= from);
            for run in kept.log.runs[first..].iter().filter(|r| r.target.is_none()) {
                if let RunOp::Undelete { target, len } = run.op {
                    for k in 0..len {
                        let u = run.start + k;
                        if u >= from {
                            let place = kept.books.deleted_by(&kept.log, target + k);
                            log.revived(&mut kept.alive, place, u);
                        }
                    }
                }
            }
            kept.places = Arc::new(
                log.places_of(&kept.books, &kept.alive)
                    .into_iter()
                    .map(|(p, came)| {
                        let node = log.is_node(p.item);
                        (p, came, node)
                    })
                    .collect(),
            );
        }
        // A node that moved, left or joined the tree changed the lists it
        // left and joined, whichever list the events were in.
        if self.trees && !touched.is_empty() {
            let mut all = Vec::new();
            for (&l, kept) in &self.lists {
                for (p, came, node) in kept.places.iter() {
                    if *node {
                        all.push(((log.lamport(*came), log.order_key(*came)), l, p.place, p.item));
                    }
                }
            }
            let placed = log.place_nodes(all);
            for (node, at) in &placed {
                if self.placed.get(node) != Some(at) {
                    touched.insert(at.list);
                    if let Some(was) = self.placed.get(node) {
                        touched.insert(was.list);
                    }
                }
            }
            for (node, was) in self.placed.iter() {
                if !placed.contains_key(node) {
                    touched.insert(was.list);
                }
            }
            self.placed = Arc::new(placed);
        }
        touched
    }

    /// Where the tree puts each node, as [`OpLog::placement`] says.
    pub fn placement(&self) -> &HashMap<Lv, Placed> {
        &self.placed
    }

    /// The lists and placement at `version`, if it's the latest taken in
    /// or one kept from before: `None` if it's neither.
    #[allow(clippy::type_complexity)]
    fn at(&self, version: &[Lv]) -> Option<(BTreeMap<Lv, &[(Place, Lv, bool)]>, &HashMap<Lv, Placed>)> {
        if same_version(version, &self.version) {
            let lists = self.lists.iter().map(|(&l, k)| (l, k.places.as_slice())).collect();
            return Some((lists, &self.placed));
        }
        let (_, past) = self.past.iter().rev().find(|(v, _)| same_version(v, version))?;
        let lists = past.lists.iter().map(|(&l, p)| (l, p.as_slice())).collect();
        Some((lists, &past.placed))
    }

    /// As [`OpLog::list_places`] at `version`, if [`at`](Self::at) has it:
    /// `Some(None)` if `list` isn't a list then.
    pub(crate) fn places_at(&self, list: Lv, version: &[Lv]) -> Option<Option<Vec<Place>>> {
        let (lists, placed) = self.at(version)?;
        Some(lists.get(&list).map(|kept| shown_places(kept, placed)))
    }

    /// As [`OpLog::placement`] at `version`, if [`at`](Self::at) has it.
    pub(crate) fn placement_at(&self, version: &[Lv]) -> Option<&HashMap<Lv, Placed>> {
        self.at(version).map(|(_, placed)| placed)
    }

    /// Whether the latest events taken in are all of `log`'s.
    pub(crate) fn caught_up<T>(&self, log: &OpLog<T>) -> bool {
        self.seen == log.len()
    }

    /// List `list`'s live places, as [`OpLog::list_places`] says: `None`
    /// if it isn't a list. A tree's node shows in the one list the tree
    /// puts it in, at the place it puts it.
    pub fn places(&self, list: Lv) -> Option<Vec<Place>> {
        let kept = self.lists.get(&list)?;
        Some(shown_places(&kept.places, &self.placed))
    }

    /// The places of list `list` that show, in order.
    fn shown(&self, list: Lv) -> Vec<Place> {
        self.places(list).expect("a list").into_iter().filter(|p| p.shown).collect()
    }

    /// List `list`'s items, as [`OpLog::list`] says.
    pub fn list(&self, list: Lv) -> Option<Vec<(Lv, Value)>> {
        Some(
            self.places(list)?
                .into_iter()
                .filter(|p| p.shown)
                .map(|p| (p.item, p.value))
                .collect(),
        )
    }
}

/// Writes at the latest version, as [`OpLog`]'s list writes make them,
/// reading the kept places instead of the history: `parents` must be the
/// log's version, with every event taken in.
impl ListState {
    fn check<T>(&self, log: &OpLog<T>, parents: &[Lv]) {
        assert_eq!(self.seen, log.len(), "the lists are caught up with the log");
        debug_assert_eq!(parents, log.version(), "a write at the latest version");
    }

    /// As [`OpLog::list_insert`].
    pub fn insert<T: Clone>(
        &self,
        log: &mut OpLog<T>,
        list: Lv,
        agent: AgentId,
        parents: &[Lv],
        index: usize,
        values: Vec<Value>,
    ) -> Vec<Lv> {
        self.check(log, parents);
        let pos = self.pos(list, index, None);
        log.add_list_insert(list, agent, parents, pos, values)
    }

    /// Where an insert at index `index` of the items `list` shows goes in
    /// its sequence, with `item`'s places in it deleted first if given.
    fn pos(&self, list: Lv, index: usize, without: Option<Lv>) -> usize {
        let places = self.places(list).expect("a list");
        let gone: Vec<usize> = places.iter().filter(|p| Some(p.item) == without).map(|p| p.pos).collect();
        let shown: Vec<&Place> = places.iter().filter(|p| p.shown && Some(p.item) != without).collect();
        assert!(index <= shown.len(), "index {index} is past the list's {} items", shown.len());
        match shown.get(index) {
            Some(p) => p.pos - gone.iter().filter(|&&g| g < p.pos).count(),
            None => places.len() - gone.len(),
        }
    }

    /// As [`OpLog::list_remove`].
    pub fn remove<T: Clone>(&self, log: &mut OpLog<T>, list: Lv, agent: AgentId, parents: &[Lv], index: usize) -> Vec<Lv> {
        self.check(log, parents);
        let item = self.shown(list).get(index).expect("an item at the index").item;
        if !log.is_node(item) {
            return log.delete_places(agent, parents, &self.places_in(list, item));
        }
        let mut places: Vec<(Lv, Place)> = Vec::new();
        for &l in self.lists.keys() {
            places.extend(self.places_in(l, item));
        }
        places.sort_by_key(|(_, p)| p.shown);
        log.begin_group(agent);
        let v = log.delete_places(agent, parents, &places);
        log.end_group(agent);
        v
    }

    /// `item`'s live places in `list` alone, the one shown last.
    fn places_in(&self, list: Lv, item: Lv) -> Vec<(Lv, Place)> {
        let mut places: Vec<(Lv, Place)> = self
            .places(list)
            .expect("a list")
            .into_iter()
            .filter(|p| p.item == item)
            .map(|p| (list, p))
            .collect();
        places.sort_by_key(|(_, p)| p.shown);
        places
    }

    /// As [`OpLog::list_move`]: taking the item's places out of the list
    /// leaves every other item showing as it did, so where it goes is read
    /// from the places before.
    pub fn move_item<T: Clone>(
        &self,
        log: &mut OpLog<T>,
        list: Lv,
        agent: AgentId,
        parents: &[Lv],
        from: usize,
        to: usize,
    ) -> Vec<Lv> {
        self.check(log, parents);
        let shown = self.shown(list).get(from).expect("an item at the index").clone();
        let pos = self.pos(list, to, Some(shown.item));
        log.begin_group(agent);
        let v = log.delete_places(agent, parents, &self.places_in(list, shown.item));
        let v = log.add_list_paste(list, agent, &v, pos, &[shown.place]);
        log.end_group(agent);
        v
    }

    /// As [`OpLog::can_place`].
    pub fn can_place<T: Clone>(&self, log: &OpLog<T>, node: Lv, list: Lv) -> bool {
        !log.would_cycle(node, list, &self.placed)
    }

    /// As [`OpLog::tree_move`].
    pub fn move_node<T: Clone>(
        &self,
        log: &mut OpLog<T>,
        node: Lv,
        agent: AgentId,
        parents: &[Lv],
        list: Lv,
        index: usize,
    ) -> Vec<Lv> {
        self.check(log, parents);
        let at = *self.placed.get(&node).expect("a node in the tree");
        assert!(self.can_place(log, node, list), "a node under itself");
        if at.list == list {
            let from = self
                .shown(list)
                .iter()
                .position(|p| p.place == at.place)
                .expect("a node shows where it's placed");
            return self.move_item(log, list, agent, parents, from, index);
        }
        self.insert(log, list, agent, parents, index, vec![Value::Ref(node)])
    }
}

/// A list's places, kept, with a node showing where the tree puts it.
fn shown_places(kept: &[(Place, Lv, bool)], placed: &HashMap<Lv, Placed>) -> Vec<Place> {
    kept.iter()
        .map(|(p, _, node)| {
            let mut p = p.clone();
            if *node {
                p.shown = placed.get(&p.item).is_some_and(|at| at.place == p.place);
            }
            p
        })
        .collect()
}

/// Whether two versions name the same events, whatever their order.
fn same_version(a: &[Lv], b: &[Lv]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let (mut a, mut b) = (a.to_vec(), b.to_vec());
    a.sort_unstable();
    b.sort_unstable();
    a == b
}

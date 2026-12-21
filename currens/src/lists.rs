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
//! (mamre#113) reads the lists now from here. For the lists before the
//! step it reverses, each step notes an [`Anchor`] for every list item it
//! touches as it's made: where the item was, and its neighbours, taken
//! from the version the step began at, which the recent versions kept
//! here still have. Anchors are memory only, as the undo stacks are, until
//! undo is saved with the file (mamre#110). A step with no anchors (made
//! without a `ListState`) is worked out from the history, as before.

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::sync::Arc;

use crate::accountant::Accountant;
use crate::oplog::Log;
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

/// Where a step found a list item when it began (mamre#113): what its undo
/// or redo needs to put the item back there, without the history. Noted
/// as the step is made, from the version it began at, and kept for as
/// long as the replica runs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Anchor {
    /// The item didn't show anywhere then: there's nothing to put back.
    Absent,
    /// It showed at `place` in `list`, between these places: up to
    /// [`NEIGHBOURS`] each side, nearest first.
    Showed {
        list: Lv,
        place: Lv,
        before: Vec<Lv>,
        after: Vec<Lv>,
        /// Whether `before` (or `after`) is every place on that side, so
        /// finding none of them means the list's start (or end).
        all_before: bool,
        all_after: bool,
    },
}

/// How many neighbours each side an [`Anchor`] keeps: if every one of them
/// is gone, the undo works the list out from the history.
const NEIGHBOURS: usize = 8;

/// How many earlier versions are kept: one each time the lists take in
/// events. A step's anchors are taken from the version it began at, so
/// this is how many writes one step can span and still be noted; an undo
/// also reads the version just before its step from here when it's this
/// recent.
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
    /// Where each step found the list items it touched, by the step's first
    /// event and the item: memory only, as the undo stacks are.
    anchors: HashMap<(Lv, Lv), Anchor>,
}

impl ListState {
    pub fn new() -> Self {
        Self::default()
    }

    /// Takes in the log's events since last time: the lists they changed,
    /// in order, counting the lists a node moved out of and into.
    pub fn catch_up<T: Clone>(&mut self, log: Log<'_, T>) -> Vec<Lv> {
        let mut touched = self.take_in(log);
        touched.append(&mut self.pending);
        touched.into_iter().collect()
    }

    /// [`catch_up`](Self::catch_up) for an undo or redo partway through:
    /// what changed is reported by the next `catch_up`.
    pub(crate) fn catch_up_quietly<T: Clone>(&mut self, log: Log<'_, T>) {
        let mut touched = self.take_in(log);
        self.pending.append(&mut touched);
    }

    /// Takes in the log's new events, keeping the version they move on
    /// from: the lists they changed.
    fn take_in<T: Clone>(&mut self, log: Log<'_, T>) -> BTreeSet<Lv> {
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

    fn take_in_new<T: Clone>(&mut self, log: Log<'_, T>) -> BTreeSet<Lv> {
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
            kept.books.merge(kept.log.view(), log.version());
            // The undeletes it hadn't taken in: all seen, at the latest.
            let first = kept.log.graph.entries.partition_point(|e| e.end() <= from);
            for run in (first..kept.log.ops.len()).map(|i| kept.log.view().run(i)).filter(|r| r.target.is_none()) {
                if let RunOp::Undelete { target, len } = *run.op {
                    for k in 0..len {
                        let u = run.start + k;
                        if u >= from {
                            let place = kept.books.deleted_by(kept.log.view(), target + k);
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
    pub(crate) fn caught_up<T>(&self, log: Log<'_, T>) -> bool {
        self.seen == log.len()
    }

    /// Where the step whose first event is `step` found `item`, if that
    /// was noted.
    pub(crate) fn anchor(&self, step: Lv, item: Lv) -> Option<&Anchor> {
        self.anchors.get(&(step, item))
    }

    /// The step `agent`'s next write belongs to: its first event and the
    /// version it began at. A write that `groups` (begins a group of its
    /// own) starts a new step unless it's inside a group already.
    fn step_of<T: Clone>(log: Log<'_, T>, agent: AgentId, groups: bool) -> (Lv, Vec<Lv>) {
        let a = agent.index();
        let start = log.step_ends[a].last().map_or(0, |e| e + 1);
        let open = log.next_seq[a] > start && (log.in_group(agent) || !groups);
        match open.then(|| log.find(agent, start)).flatten() {
            Some(first) => (first, log.event(first).parents),
            None => (log.len(), log.version().to_vec()),
        }
    }

    /// Notes where the step `agent`'s next write belongs to found each of
    /// `items`, for its undo: an item already noted for the step keeps
    /// what was noted, as it's from the same version.
    fn note<T: Clone>(&mut self, log: Log<'_, T>, agent: AgentId, groups: bool, items: &[Lv]) {
        let (step, version) = Self::step_of(log, agent, groups);
        self.note_at(log, step, &version, items);
    }

    /// Notes where `items` were at `version`, for the step whose first
    /// event is `step`, where this has `version` ([`at`](Self::at)).
    pub(crate) fn note_at<T: Clone>(&mut self, log: Log<'_, T>, step: Lv, version: &[Lv], items: &[Lv]) {
        for &item in items {
            if self.anchors.contains_key(&(step, item)) {
                continue;
            }
            if let Some(anchor) = self.anchor_at(log, item, version) {
                self.anchors.insert((step, item), anchor);
            }
        }
    }

    /// Where `item` was at `version`, if this has `version`.
    fn anchor_at<T: Clone>(&self, log: Log<'_, T>, item: Lv, version: &[Lv]) -> Option<Anchor> {
        let (lists, placed) = self.at(version)?;
        let showing = if log.is_node(item) {
            placed.get(&item).map(|at| (at.list, at.place))
        } else {
            log.target(item).filter(|l| lists.contains_key(l)).and_then(|list| {
                shown_places(lists[&list], placed)
                    .into_iter()
                    .find(|p| p.shown && p.item == item)
                    .map(|p| (list, p.place))
            })
        };
        let Some((list, place)) = showing else {
            return Some(Anchor::Absent);
        };
        let then = shown_places(lists[&list], placed);
        let i = then.iter().position(|p| p.place == place).expect("it shows there");
        Some(Anchor::Showed {
            list,
            place,
            before: then[..i].iter().rev().take(NEIGHBOURS).map(|p| p.place).collect(),
            after: then[i + 1..].iter().take(NEIGHBOURS).map(|p| p.place).collect(),
            all_before: i <= NEIGHBOURS,
            all_after: then.len() - i - 1 <= NEIGHBOURS,
        })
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
    fn check<T>(&self, log: Log<'_, T>, parents: &[Lv]) {
        assert_eq!(self.seen, log.len(), "the lists are caught up with the log");
        debug_assert_eq!(parents, log.version(), "a write at the latest version");
    }

    /// As [`OpLog::list_insert`].
    pub fn insert<T: Clone>(
        &mut self,
        log: &mut OpLog<T>,
        list: Lv,
        agent: AgentId,
        parents: &[Lv],
        index: usize,
        values: Vec<Value>,
    ) -> Vec<Lv> {
        self.check(log.view(), parents);
        // The items it touches: each new one, which didn't show before
        // the step, or the node a reference to it puts here.
        let first = log.len();
        let nodes: Vec<Lv> = values
            .iter()
            .filter_map(|v| match v {
                Value::Ref(node) if log.view().is_node(*node) => Some(*node),
                _ => None,
            })
            .collect();
        self.note(log.view(), agent, false, &nodes);
        let (step, _) = Self::step_of(log.view(), agent, false);
        for (k, v) in values.iter().enumerate() {
            if !matches!(v, Value::Ref(node) if log.view().is_node(*node)) {
                self.anchors.entry((step, first + k)).or_insert(Anchor::Absent);
            }
        }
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
    pub fn remove<T: Clone>(&mut self, log: &mut OpLog<T>, list: Lv, agent: AgentId, parents: &[Lv], index: usize) -> Vec<Lv> {
        self.check(log.view(), parents);
        let item = self.shown(list).get(index).expect("an item at the index").item;
        self.note(log.view(), agent, log.view().is_node(item), &[item]);
        if !log.view().is_node(item) {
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
        &mut self,
        log: &mut OpLog<T>,
        list: Lv,
        agent: AgentId,
        parents: &[Lv],
        from: usize,
        to: usize,
    ) -> Vec<Lv> {
        self.check(log.view(), parents);
        let shown = self.shown(list).get(from).expect("an item at the index").clone();
        self.note(log.view(), agent, true, &[shown.item]);
        let pos = self.pos(list, to, Some(shown.item));
        log.begin_group(agent);
        let v = log.delete_places(agent, parents, &self.places_in(list, shown.item));
        let v = log.add_list_paste(list, agent, &v, pos, &[shown.place]);
        log.end_group(agent);
        v
    }

    /// As [`OpLog::can_place`].
    pub fn can_place<T: Clone>(&self, log: Log<'_, T>, node: Lv, list: Lv) -> bool {
        !log.would_cycle(node, list, &self.placed)
    }

    /// As [`OpLog::tree_move`].
    pub fn move_node<T: Clone>(
        &mut self,
        log: &mut OpLog<T>,
        node: Lv,
        agent: AgentId,
        parents: &[Lv],
        list: Lv,
        index: usize,
    ) -> Vec<Lv> {
        self.check(log.view(), parents);
        let at = *self.placed.get(&node).expect("a node in the tree");
        assert!(self.can_place(log.view(), node, list), "a node under itself");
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

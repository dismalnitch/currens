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
use crate::list::Place;
use crate::live::{Live, NewPlace};
use crate::oplog::{AgentId, Log, Lv, OpLog, RunOp};
use crate::tree::Placed;
use crate::value::{ContainerKind, Value};
use crate::walk::Change;

/// One list, kept.
struct Kept {
    /// How many of the log's events its books have taken in: up to
    /// [`ListState::seen`] when last touched.
    upto: Lv,
    books: Accountant,
    /// When each place came back: the latest undelete that did.
    alive: HashMap<Lv, Lv>,
    /// Its live places, kept as its books' merges change them. Shared
    /// with the versions [`ListState`] keeps from before.
    live: Live,
}

/// Every list's places and the tree's placement at one earlier version:
/// what an undo asks about the version before the step it reverses.
#[derive(Clone)]
struct Past {
    lists: BTreeMap<Lv, Live>,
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
            lists: self.lists.iter().map(|(&l, k)| (l, k.live.clone())).collect(),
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
                        upto: 0,
                        books: Accountant::new(),
                        alive: HashMap::new(),
                        live: Live::default(),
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
        let key = |lv: Lv| (log.lamport(lv), log.order_key(lv));
        for &l in &touched {
            let kept = self.lists.get_mut(&l).expect("a list made before its events");
            let from = kept.upto;
            kept.upto = log.len();
            let own = log.list_view(l);
            let changes = kept.books.merge(own, log.version());
            // The undeletes it hadn't taken in: all seen, at the latest.
            let mut revived = Vec::new();
            for run in own.own_runs_from(from) {
                if let RunOp::Undelete { target, len } = *run.op {
                    for k in 0..len {
                        let u = run.start + k;
                        if u >= from {
                            let place = kept.books.deleted_by(own, target + k);
                            log.revived(&mut kept.alive, place, u);
                            revived.push(place);
                        }
                    }
                }
            }
            let alive = &kept.alive;
            let came = |place: Lv| alive.get(&place).copied().filter(|&u| key(u) > key(place)).unwrap_or(place);
            // The items whose places changed: which of them shows may too.
            let mut changed: BTreeSet<Lv> = BTreeSet::new();
            for change in &changes {
                match change {
                    Change::Insert { pos, items, first } => {
                        let new = items
                            .iter()
                            .enumerate()
                            .map(|(k, value)| {
                                let place = first + k;
                                let item = log.list_item(place);
                                changed.insert(item);
                                NewPlace {
                                    place,
                                    item,
                                    came: came(place),
                                    shown: false,
                                    node: log.is_node(item),
                                    value: value.clone(),
                                }
                            })
                            .collect();
                        kept.live.insert(*pos, new);
                    }
                    Change::Delete { range } => {
                        changed.extend(kept.live.remove(range.clone()).into_iter().map(|s| s.item));
                    }
                    _ => unreachable!("a list's merge only inserts and deletes"),
                }
            }
            // A place brought back that was live already (two undeletes
            // of one delete) may have come alive later.
            for place in revived {
                let now = came(place);
                if let Some((_, slot)) = kept.live.find(place)
                    && slot.came != now
                {
                    let item = slot.item;
                    kept.live.update(place, |s| s.came = now);
                    changed.insert(item);
                }
            }
            for item in changed {
                if !log.is_node(item) {
                    show_latest(&mut kept.live, item, key);
                }
            }
        }
        // A node that moved, left or joined the tree changed the lists it
        // left and joined, whichever list the events were in.
        if self.trees && !touched.is_empty() {
            let mut all = Vec::new();
            for (&l, kept) in &self.lists {
                if kept.live.has_nodes() {
                    for s in kept.live.iter().filter(|s| s.node) {
                        all.push((key(s.came), l, s.place, s.item));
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
            // A node shows in the one list the tree puts it in, at the
            // place it puts it.
            for (&l, kept) in self.lists.iter_mut() {
                if !kept.live.has_nodes() {
                    continue;
                }
                let flips: Vec<(Lv, bool)> = kept
                    .live
                    .iter()
                    .filter(|s| s.node)
                    .filter_map(|s| {
                        let want = placed.get(&s.item).is_some_and(|at| at.list == l && at.place == s.place);
                        (s.shown != want).then_some((s.place, want))
                    })
                    .collect();
                for (place, want) in flips {
                    kept.live.update(place, |s| s.shown = want);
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

    /// List `list` at `version`, if that's the latest taken in or one
    /// kept from before: `Some(None)` if `list` isn't a list then, `None`
    /// if this hasn't the version.
    pub(crate) fn live_at(&self, list: Lv, version: &[Lv]) -> Option<Option<&Live>> {
        if same_version(version, &self.version) {
            return Some(self.lists.get(&list).map(|k| &k.live));
        }
        let (_, past) = self.past.iter().rev().find(|(v, _)| same_version(v, version))?;
        Some(past.lists.get(&list))
    }

    /// As [`OpLog::placement`] at `version`, if this has the version.
    pub(crate) fn placement_at(&self, version: &[Lv]) -> Option<&HashMap<Lv, Placed>> {
        if same_version(version, &self.version) {
            return Some(&self.placed);
        }
        let (_, past) = self.past.iter().rev().find(|(v, _)| same_version(v, version))?;
        Some(&past.placed)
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
    pub(crate) fn step_of<T: Clone>(log: Log<'_, T>, agent: AgentId, groups: bool) -> (Lv, Vec<Lv>) {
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
        let placed = self.placement_at(version)?;
        let showing = if log.is_node(item) {
            placed.get(&item).map(|at| (at.list, at.place))
        } else {
            match log.target(item) {
                Some(list) => self
                    .live_at(list, version)?
                    .and_then(|live| live.shown_place_of(item))
                    .map(|(_, slot)| (list, slot.place)),
                None => None,
            }
        };
        let Some((list, place)) = showing else {
            return Some(Anchor::Absent);
        };
        let live = self.live_at(list, version)?.expect("it shows in the list");
        let (spot, _) = live.find(place).expect("it shows there");
        // Its neighbours are the places either side, shown or not.
        let i = spot.pos;
        let at = |j: usize| live.at(j).expect("in the list").place;
        let all = live.len();
        Some(Anchor::Showed {
            list,
            place,
            before: (0..i).rev().take(NEIGHBOURS).map(at).collect(),
            after: (i + 1..all).take(NEIGHBOURS).map(at).collect(),
            all_before: i <= NEIGHBOURS,
            all_after: all - i - 1 <= NEIGHBOURS,
        })
    }

    /// List `list`'s live places, as [`OpLog::list_places`] says: `None`
    /// if it isn't a list. A tree's node shows in the one list the tree
    /// puts it in, at the place it puts it.
    pub fn places(&self, list: Lv) -> Option<Vec<Place>> {
        Some(self.lists.get(&list)?.live.places())
    }

    /// List `list`'s items, as [`OpLog::list`] says.
    pub fn list(&self, list: Lv) -> Option<Vec<(Lv, Value)>> {
        Some(
            self.lists
                .get(&list)?
                .live
                .iter()
                .filter(|s| s.shown)
                .map(|s| (s.item, s.value.clone()))
                .collect(),
        )
    }

    /// List `list`, kept.
    fn live(&self, list: Lv) -> &Live {
        &self.lists.get(&list).expect("a list").live
    }
}

/// Writes at the latest version (#106), as [`OpLog`]'s list writes make
/// them, reading the kept places instead of the history: they always
/// write at the log's version, with every event taken in.
impl ListState {
    /// The log's version, which the lists are caught up with.
    fn latest<T>(&self, log: Log<'_, T>) -> Vec<Lv> {
        assert_eq!(self.seen, log.len(), "the lists are caught up with the log");
        log.version().to_vec()
    }

    /// As [`OpLog::list_insert`].
    pub fn insert<T: Clone>(&mut self, log: &mut OpLog<T>, list: Lv, agent: AgentId, index: usize, values: Vec<Value>) -> Vec<Lv> {
        let parents = self.latest(log.view());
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
        log.add_list_insert(list, agent, &parents, pos, values)
    }

    /// Where an insert at index `index` of the items `list` shows goes in
    /// its sequence, with `item`'s places in it deleted first if given.
    fn pos(&self, list: Lv, index: usize, without: Option<Lv>) -> usize {
        let live = self.live(list);
        let mut gone: Vec<usize> = without
            .map(|item| live.places_of(item).iter().map(|&p| live.find(p).expect("live").0.pos).collect())
            .unwrap_or_default();
        gone.sort_unstable();
        let skipped = without.and_then(|item| live.shown_place_of(item)).map(|(spot, _)| spot.shown_before);
        let shown = live.shown_len() - usize::from(skipped.is_some());
        assert!(index <= shown, "index {index} is past the list's {shown} items");
        if index == shown {
            return live.len() - gone.len();
        }
        let n = match skipped {
            Some(s) if s <= index => index + 1,
            _ => index,
        };
        let (pos, _) = live.nth_shown(n).expect("shown");
        pos - gone.partition_point(|&g| g < pos)
    }

    /// The item shown at index `index` of `list`, as a place.
    fn shown_at(&self, list: Lv, index: usize) -> Place {
        let (pos, slot) = self.live(list).nth_shown(index).expect("an item at the index");
        slot.as_place(pos)
    }

    /// As [`OpLog::list_remove`].
    pub fn remove<T: Clone>(&mut self, log: &mut OpLog<T>, list: Lv, agent: AgentId, index: usize) -> Vec<Lv> {
        let parents = self.latest(log.view());
        let item = self.shown_at(list, index).item;
        self.note(log.view(), agent, log.view().is_node(item), &[item]);
        if !log.view().is_node(item) {
            return log.delete_places(agent, &parents, &self.places_in(list, item));
        }
        let mut places: Vec<(Lv, Place)> = Vec::new();
        for &l in self.lists.keys() {
            places.extend(self.places_in(l, item));
        }
        places.sort_by_key(|(_, p)| p.shown);
        log.begin_group(agent);
        let v = log.delete_places(agent, &parents, &places);
        log.end_group(agent);
        v
    }

    /// `item`'s live places in `list` alone, the one shown last.
    fn places_in(&self, list: Lv, item: Lv) -> Vec<(Lv, Place)> {
        let live = self.live(list);
        let mut places: Vec<(Lv, Place)> = live
            .places_of(item)
            .iter()
            .map(|&p| {
                let (spot, slot) = live.find(p).expect("live");
                (list, slot.as_place(spot.pos))
            })
            .collect();
        places.sort_by_key(|(_, p)| (p.shown, p.pos));
        places
    }

    /// As [`OpLog::list_move`]: taking the item's places out of the list
    /// leaves every other item showing as it did, so where it goes is read
    /// from the places before.
    pub fn move_item<T: Clone>(&mut self, log: &mut OpLog<T>, list: Lv, agent: AgentId, from: usize, to: usize) -> Vec<Lv> {
        let parents = self.latest(log.view());
        let shown = self.shown_at(list, from);
        self.note(log.view(), agent, true, &[shown.item]);
        let pos = self.pos(list, to, Some(shown.item));
        log.begin_group(agent);
        let v = log.delete_places(agent, &parents, &self.places_in(list, shown.item));
        let v = log.add_list_paste(list, agent, &v, pos, &[shown.place]);
        log.end_group(agent);
        v
    }

    /// As [`OpLog::can_place`].
    pub fn can_place<T: Clone>(&self, log: Log<'_, T>, node: Lv, list: Lv) -> bool {
        !log.would_cycle(node, list, &self.placed)
    }

    /// As [`OpLog::tree_move`].
    pub fn move_node<T: Clone>(&mut self, log: &mut OpLog<T>, node: Lv, agent: AgentId, list: Lv, index: usize) -> Vec<Lv> {
        self.latest(log.view());
        let at = *self.placed.get(&node).expect("a node in the tree");
        assert!(self.can_place(log.view(), node, list), "a node under itself");
        if at.list == list {
            let (spot, _) = self.live(list).find(at.place).expect("a node shows where it's placed");
            return self.move_item(log, list, agent, spot.shown_before, index);
        }
        self.insert(log, list, agent, index, vec![Value::Ref(node)])
    }
}

/// Shows the one of `item`'s live places that came alive latest (by
/// `key`; the first in the list, of two that came alive at once), and
/// hides the rest: a moved item shows once (#82).
fn show_latest<K: Ord>(live: &mut Live, item: Lv, key: impl Fn(Lv) -> K) {
    let places: Vec<(Lv, usize, bool, Lv)> = live
        .places_of(item)
        .iter()
        .map(|&p| {
            let (spot, slot) = live.find(p).expect("live");
            (p, spot.pos, slot.shown, slot.came)
        })
        .collect();
    let best = places
        .iter()
        .max_by(|a, b| key(a.3).cmp(&key(b.3)).then(b.1.cmp(&a.1)))
        .map(|p| p.0);
    for (place, _, shown, _) in places {
        let want = Some(place) == best;
        if shown != want {
            live.update(place, |s| s.shown = want);
        }
    }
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

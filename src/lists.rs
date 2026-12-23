//! Every list's items, kept as the log grows (currens#103): what
//! [`OpLog::list_places`] works out from the whole history, worked out
//! here from what's new.
//!
//! Each list keeps its books, merged only with what's new, when each of
//! its places came back, and its live places ([`Live`]). A list nothing
//! new touched is left as it was: its places don't change with other
//! lists' events.
//!
//! It reads the log's latest version only, so the writes here are for
//! a replica writing at its latest, as an editor does. An undo or redo
//! (currens#113) reads the lists now from here. For the lists before the
//! step it reverses, each step notes an [`Anchor`] for every list item it
//! touches as it's made: where the item was, and its neighbours, taken
//! from the version the step began at, which the recent versions kept
//! here still have. Anchors are memory only, until
//! undo is saved with the file (currens#110). A step with no anchors (made
//! without a `ListState`) is worked out from the history, as before.

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};

use crate::items::Element;
use crate::accountant::Accountant;
use crate::container::{Container, Reversal};
use crate::list::Place;
use crate::live::{Live, NewPlace};
use crate::oplog::{AgentId, Log, Lv, OpLog, RunOp};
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

/// Every list's places at one earlier version: what an undo asks about
/// the version before the step it reverses.
#[derive(Clone)]
struct Past {
    lists: BTreeMap<Lv, Live>,
}

/// Where a step found a list item when it began (currens#113): what its undo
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

/// Every list of a document at the log's latest version.
#[derive(Default)]
pub struct ListState {
    lists: BTreeMap<Lv, Kept>,
    /// The events taken in: the log's first `seen`.
    seen: usize,
    /// The log's version when they were last taken in.
    version: Vec<Lv>,
    /// The latest earlier versions, latest last, each with its lists as
    /// they were then: memory only, never saved (an undo of an older step
    /// works its version out from the history, as before).
    past: VecDeque<(Vec<Lv>, Past)>,
    /// Lists changed by events taken in for an undo or redo, which the
    /// next [`catch_up`](Self::catch_up) reports too.
    pending: BTreeSet<Lv>,
    /// Where each step found the list items it touched, by the step's first
    /// event and the item: memory only.
    anchors: HashMap<(Lv, Lv), Anchor>,
}

impl ListState {
    pub fn new() -> Self {
        Self::default()
    }

    /// Takes in the log's events since last time: the lists they changed,
    /// in order, counting the lists a node moved out of and into.
    pub fn catch_up<T: Element>(&mut self, log: Log<'_, T>) -> Vec<Lv> {
        let mut touched = self.take_in(log);
        touched.append(&mut self.pending);
        touched.into_iter().collect()
    }

    /// [`catch_up`](Self::catch_up) for an undo or redo partway through:
    /// what changed is reported by the next `catch_up`.
    pub(crate) fn catch_up_quietly<T: Element>(&mut self, log: Log<'_, T>) {
        let mut touched = self.take_in(log);
        self.pending.append(&mut touched);
    }

    /// Takes in the log's new events, keeping the version they move on
    /// from: the lists they changed.
    fn take_in<T: Element>(&mut self, log: Log<'_, T>) -> BTreeSet<Lv> {
        if self.seen == log.len() {
            return BTreeSet::new();
        }
        let past = Past {
            lists: self.lists.iter().map(|(&l, k)| (l, k.live.clone())).collect(),
        };
        self.past.push_back((std::mem::take(&mut self.version), past));
        if self.past.len() > KEPT_VERSIONS {
            self.past.pop_front();
        }
        let touched = self.take_in_new(log);
        self.version = log.version().to_vec();
        touched
    }

    fn take_in_new<T: Element>(&mut self, log: Log<'_, T>) -> BTreeSet<Lv> {
        let fresh = self.seen;
        let mut touched: BTreeSet<Lv> = BTreeSet::new();
        for (lv, ..) in log.run_pieces(fresh..log.len()) {
            // A write that makes a list is a run of its own.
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
                show_latest(&mut kept.live, item, key);
            }
        }
        touched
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

    /// Where the step whose first event is `step` found `item`, if that
    /// was noted.
    pub(crate) fn anchor(&self, step: Lv, item: Lv) -> Option<&Anchor> {
        self.anchors.get(&(step, item))
    }

    /// The step `agent`'s next write belongs to: its first event and the
    /// version it began at. A write that `groups` (begins a group of its
    /// own) starts a new step unless it's inside a group already.
    pub(crate) fn step_of<T: Element>(log: Log<'_, T>, agent: AgentId, groups: bool) -> (Lv, Vec<Lv>) {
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
    fn note<T: Element>(&mut self, log: Log<'_, T>, agent: AgentId, groups: bool, items: &[Lv]) {
        let (step, version) = Self::step_of(log, agent, groups);
        self.note_at(log, step, &version, items);
    }

    /// Notes where `items` were at `version`, for the step whose first
    /// event is `step`, where this has `version` ([`at`](Self::at)).
    pub(crate) fn note_at<T: Element>(&mut self, log: Log<'_, T>, step: Lv, version: &[Lv], items: &[Lv]) {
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
    fn anchor_at<T: Element>(&self, log: Log<'_, T>, item: Lv, version: &[Lv]) -> Option<Anchor> {
        let showing = match log.target(item) {
            Some(list) => self
                .live_at(list, version)?
                .and_then(|live| live.shown_place_of(item))
                .map(|(_, slot)| (list, slot.place)),
            None => None,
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

    /// Every list.
    pub(crate) fn all(&self) -> impl Iterator<Item = Lv> + '_ {
        self.lists.keys().copied()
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

    /// The index `item` shows at in list `list`, if it shows there.
    pub fn index_of(&self, list: Lv, item: Lv) -> Option<usize> {
        let (spot, _) = self.lists.get(&list)?.live.shown_place_of(item)?;
        Some(spot.shown_before)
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
    fn latest<T: Element>(&self, log: Log<'_, T>) -> Vec<Lv> {
        assert_eq!(self.seen, log.len(), "the lists are caught up with the log");
        log.version().to_vec()
    }

    /// As [`OpLog::list_insert`].
    pub fn insert<T: Element>(&mut self, log: &mut OpLog<T>, list: Lv, agent: AgentId, index: usize, values: Vec<Value>) -> Vec<Lv> {
        let parents = self.latest(log.view());
        // The items it touches: each new one, which didn't show before
        // the step.
        let first = log.len();
        let (step, _) = Self::step_of(log.view(), agent, false);
        for k in 0..values.len() {
            self.anchors.entry((step, first + k)).or_insert(Anchor::Absent);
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
    pub fn remove<T: Element>(&mut self, log: &mut OpLog<T>, list: Lv, agent: AgentId, index: usize) -> Vec<Lv> {
        let parents = self.latest(log.view());
        let item = self.shown_at(list, index).item;
        self.note(log.view(), agent, false, &[item]);
        log.delete_places(agent, &parents, &self.places_in(list, item))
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
    pub fn move_item<T: Element>(&mut self, log: &mut OpLog<T>, list: Lv, agent: AgentId, from: usize, to: usize) -> Vec<Lv> {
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

impl Container for ListState {
    type Id = Lv;
    type Changed = Lv;

    fn catch_up<T: Element>(&mut self, log: Log<'_, T>) -> Vec<Lv> {
        ListState::catch_up(self, log)
    }

    fn seen(&self) -> usize {
        self.seen
    }

    fn container_of<T: Element>(log: Log<'_, T>, e: Lv) -> Option<Lv> {
        if log.write(e).is_some() || log.tree_move(e).is_some() {
            return None;
        }
        log.target(e).filter(|&c| log.container_kind(c) == Some(ContainerKind::List))
    }

    /// Reverses a step's events in list `id`, as a text's are (its inserts
    /// deleted where they show, its deletes undone), then puts the items it
    /// touched back where they showed before it: from the step's notes
    /// when `kept` has them, else from the history.
    fn reverse<T: Element>(
        kept: Option<&mut Self>,
        log: &mut OpLog<T>,
        agent: AgentId,
        r: &Reversal<'_>,
        id: Self::Id,
        evs: &[Lv],
        v: Vec<Lv>,
    ) -> Vec<Lv> {
        let items = log.view().items_touched(id, evs, r.now);
        let (at, to_undo) = r.books.list_reversal(log.view().list_view(id), r.now, evs);
        let mut v = crate::undo::reverse_text(log, agent, v, id, at, to_undo);
        if !items.is_empty() {
            let mut lists = kept;
            if let Some(ls) = lists.as_deref_mut() {
                ls.note_at(log.view(), r.undo, r.undo_from, &items);
            }
            v = log.put_back(agent, v, r.before, &items, r.step, lists);
        }
        v
    }

    fn check<T: Element>(&self, log: Log<'_, T>, id: Lv) {
        if let Some(kept) = self.places(id) {
            assert_eq!(kept, log.list_places(id, log.version()), "a kept list differs from the history");
        }
    }

    fn growth(&self) -> usize {
        self.anchors
            .values()
            .map(|a| {
                std::mem::size_of::<((Lv, Lv), Anchor)>()
                    + match a {
                        Anchor::Absent => 0,
                        Anchor::Showed { before, after, .. } => (before.len() + after.len()) * std::mem::size_of::<Lv>(),
                    }
            })
            .sum()
    }
}

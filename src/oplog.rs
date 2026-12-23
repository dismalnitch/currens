//! The operation log: every edit any replica has made, as events in a graph.
//!
//! An event is one insert or delete of one item, at a position in the
//! document *as it was at the event's parents*: plain positions, no IDs in
//! the document. Or it undoes a delete: an *undelete* names the delete it
//! undoes, and an item is visible while every delete of it is undone. Undo
//! and redo never make new items, so anything keyed to an item (an anchor)
//! finds it again. Its parents are the events it came after, so concurrent
//! edits are siblings. Events are numbered locally (`Lv`) in the order this
//! log learned them, which is always a topological order: parents first.
//!
//! Across replicas an event is named by its agent and sequence number.
//!
//! A paste (#36) is inserts like any other, with new ids; each also
//! remembers the insert it copies (its lineage, which history reads and
//! the merge never does). A move (#68) is a delete and a paste of what it
//! deleted, in one step.
//!
//! Events are stored as runs: one agent's consecutive events, each right
//! after the last, typing forward or deleting forward, are one entry with
//! their items, not one event (and one list of parents) per item. That's
//! how a document's whole history stays small. Single events are rebuilt
//! when asked for; nothing about their numbering changes.

use std::collections::BTreeMap;
use std::ops::Range;

use crate::items::{Element, Held, Items, push};
use crate::graph::{Entry, Graph, Slot};
use crate::steps::{StepId, StepKind, StepNote};
use crate::value::{ContainerKind, Value};

/// What an event does, without its details.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Kind {
    Insert,
    Delete,
    Undelete,
    Mark,
    /// A map's write (#70): a key set, or removed.
    Set,
    Remove,
    /// A list's insert of a value (#82).
    Values,
    /// A tree's move (#115).
    Tree,
    /// An event that changes nothing: see [`RunOp::Nothing`].
    Nothing,
    /// Not the root text's (#69): an event in another container, or in the
    /// root map. The root text's walk passes over it.
    Elsewhere,
}

/// A local version: an event's number in this log. Parents always have
/// smaller numbers than their children.
pub type Lv = usize;

/// An agent, numbered in this log. Agents are named; names are what other
/// logs know them by, and what concurrent inserts are ordered by.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct AgentId(pub(crate) u32);

impl AgentId {
    pub(crate) fn index(self) -> usize {
        self.0 as usize
    }
}

/// What an event does, to one item.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Op<T> {
    /// Puts `item` in at `pos`.
    Insert { pos: usize, item: T },
    /// Removes the item at `pos`.
    Delete { pos: usize },
    /// Undoes delete `target`, an earlier event this one includes. Once any
    /// undelete of a delete exists, that delete is undone for good; a redo
    /// is a new delete.
    Undelete { target: Lv },
    /// Marks the item at `pos` as starting a section at `level`; level 0
    /// unmarks it. The mark is the item's, wherever it goes; the latest
    /// mark of an item wins (see `reference.rs`).
    Mark { pos: usize, level: u8 },
    /// Not this text's (#69): an edit of another container, or a write to
    /// the root map. The walk passes over it. See
    /// [`OpLog::container_log`] for a container's own events.
    Elsewhere,
}

/// A run of pasted inserts (#36), as a move makes them too (#68): inserts
/// `copy..copy + len` are copies of inserts `source..source + len`, in
/// order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Copied {
    pub copy: Lv,
    pub source: Lv,
    pub len: usize,
}

impl Copied {
    /// Each copy and its source.
    pub fn pairs(self) -> impl Iterator<Item = (Lv, Lv)> {
        (0..self.len).map(move |k| (self.copy + k, self.source + k))
    }

    /// `pairs` (each copy and its source) as runs: pairs that go on from
    /// the one before join its run.
    pub fn runs(pairs: impl IntoIterator<Item = (Lv, Lv)>) -> Vec<Copied> {
        let mut out: Vec<Copied> = Vec::new();
        for (copy, source) in pairs {
            match out.last_mut() {
                Some(r) if r.copy + r.len == copy && r.source + r.len == source => r.len += 1,
                _ => out.push(Copied { copy, source, len: 1 }),
            }
        }
        out
    }
}

/// One event, as a log hands it out.
#[derive(Clone, Debug)]
pub struct Event<T: Element> {
    pub agent: AgentId,
    /// This agent's count of events before this one.
    pub seq: u64,
    /// The events this one came after: the version its position refers to.
    pub parents: Vec<Lv>,
    pub op: Op<T>,
}

/// One run of events (#115): its entry in the graph, the container it
/// edits, and what its events do.
pub(crate) struct Run<'a> {
    pub(crate) entry: &'a Entry,
    /// The container the run edits (#69): the event that made it. `None`
    /// is the root that suits the op: the root text, or the root map.
    pub(crate) target: Option<Lv>,
    pub(crate) op: &'a RunOp<usize>,
    /// A list's run, read from the root (#115): its op, from the list's
    /// own store. `op` is then [`RunOp::List`].
    pub(crate) list: Option<&'a RunOp<usize>>,
}

impl Clone for Run<'_> {
    fn clone(&self) -> Self {
        *self
    }
}

impl Copy for Run<'_> {}

impl std::ops::Deref for Run<'_> {
    type Target = Entry;
    fn deref(&self) -> &Entry {
        self.entry
    }
}

#[derive(Clone, Debug)]
pub(crate) enum RunOp<I> {
    /// Item `k` goes in at `pos + k`: typing forward. `items` are the
    /// items of a run on its way into a log, and for one a log holds,
    /// where among its store's items the run's start (#122).
    Insert { pos: usize, items: I },
    /// `len` items removed, the first at `pos`: each next at `pos` too,
    /// deleting forward, or if `back`, one before the last: backspacing.
    /// One alone isn't `back`.
    Delete { pos: usize, len: usize, back: bool },
    /// Deletes `target..target + len` undone, in order: undoing a run of
    /// deletes.
    Undelete { target: Lv, len: usize },
    /// One mark: marks don't run together.
    Mark { pos: usize, level: u8 },
    /// One write to a map (#70): `key` set to `value`.
    Set { key: Box<str>, value: Box<Value> },
    /// One write to a map: `key` removed.
    Remove { key: Box<str> },
    /// One move in a tree (#115): `node` (`None`: a new one, this event)
    /// put under the parent, at the key, in `at`.
    Tree { node: Option<Lv>, at: Box<(crate::trees::TreeParent, crate::key::Key)> },
    /// An event that changes nothing: the step of an undo that found
    /// nothing left to change, so that it's in the history all the same.
    Nothing,
    /// A list's run (#82, #115), as the root keeps it: its op, typed by
    /// the list's values, is in the list's own store.
    List,
    /// Events that aren't a container's own, in a view of it
    /// ([`Log::view_of`], [`Log::list_view`]): only their numbers matter.
    Foreign,
}

impl<T> RunOp<Vec<T>> {
    /// How many events it is.
    pub(crate) fn len(&self) -> usize {
        match self {
            RunOp::Insert { items, .. } => items.len(),
            RunOp::Delete { len, .. } | RunOp::Undelete { len, .. } => *len,
            RunOp::Mark { .. }
            | RunOp::Set { .. }
            | RunOp::Remove { .. }
            | RunOp::Tree { .. }
            | RunOp::Nothing => 1,
            RunOp::List | RunOp::Foreign => unreachable!("a placeholder's length is its entry's"),
        }
    }

    /// A run with no items, as a container of another item type keeps it.
    pub(crate) fn retype<U>(self) -> RunOp<Vec<U>> {
        match self {
            RunOp::Delete { pos, len, back } => RunOp::Delete { pos, len, back },
            RunOp::Undelete { target, len } => RunOp::Undelete { target, len },
            _ => unreachable!("only deletes and undeletes change item type"),
        }
    }
}

/// Whether run `op`, a decoded run's or a list's, carries on run `last`,
/// of `n` events: typing forward, deleting forward, or backspacing.
fn run_joins<T>(last: &RunOp<usize>, n: usize, op: &RunOp<Vec<T>>) -> bool {
    matches!((last, op), (RunOp::Insert { .. }, RunOp::Insert { .. }) | (RunOp::Delete { .. }, RunOp::Delete { .. }))
        && joins(last, n, op)
}

/// Whether `op` carries on run `last`, of `n` events, one item on: typing
/// forward, deleting forward, backspacing, or undoing a run of deletes
/// forward.
fn joins<T>(last: &RunOp<usize>, n: usize, op: &RunOp<Vec<T>>) -> bool {
    match (last, op) {
        (RunOp::Insert { pos: p, .. }, RunOp::Insert { pos, .. }) => *pos == p + n,
        (&RunOp::Delete { pos: p, len, back }, &RunOp::Delete { pos, len: more, back: b }) => {
            let forward = !(back || b) && pos == p;
            forward || ((back || len == 1) && (b || more == 1) && pos + len == p)
        }
        (RunOp::Undelete { target: t, len }, RunOp::Undelete { target, .. }) => *target == t + len,
        _ => false,
    }
}

/// A container's store of runs (#115): each run's op, with the index of
/// the graph's entry it is, in order. The entry's [`Slot`] says which
/// store, and where in it.
#[derive(Clone, Debug)]
pub(crate) struct Store<T: Element> {
    pub(crate) runs: Vec<(usize, RunOp<usize>)>,
    /// What the runs' inserts put in, end to end.
    pub(crate) held: T::Held,
}

impl<T: Element> Default for Store<T> {
    fn default() -> Self {
        Store { runs: Vec::new(), held: T::Held::default() }
    }
}

/// The runs of a list that has none.
static NO_RUNS: Store<Value> = Store { runs: Vec::new(), held: Vec::new() };

impl<T: Element> Store<T> {
    /// Carries on the last run with `op`, which [`joins`] it. Only the
    /// last run is ever carried on, so its items are always side by side.
    fn extend(&mut self, op: RunOp<Vec<T>>) {
        let last = &mut self.runs.last_mut().expect("a run to carry on").1;
        match (last, op) {
            (RunOp::Insert { .. }, RunOp::Insert { items, .. }) => items.into_iter().for_each(|i| self.held.put(i)),
            (RunOp::Delete { pos: p, len: l, back }, RunOp::Delete { pos, len, .. }) => {
                *back = pos != *p;
                *l += len;
            }
            (RunOp::Undelete { len: l, .. }, RunOp::Undelete { len, .. }) => *l += len,
            _ => unreachable!("they join"),
        }
    }

    /// Adds `op`, the graph's entry `entry`.
    fn push(&mut self, entry: usize, op: RunOp<Vec<T>>) {
        let op = match op {
            RunOp::Insert { pos, items } => {
                let at = self.held.count();
                items.into_iter().for_each(|i| self.held.put(i));
                RunOp::Insert { pos, items: at }
            }
            RunOp::Delete { pos, len, back } => RunOp::Delete { pos, len, back },
            RunOp::Undelete { target, len } => RunOp::Undelete { target, len },
            RunOp::Mark { pos, level } => RunOp::Mark { pos, level },
            RunOp::Set { key, value } => RunOp::Set { key, value },
            RunOp::Remove { key } => RunOp::Remove { key },
            RunOp::Tree { node, at } => RunOp::Tree { node, at },
            RunOp::Nothing => RunOp::Nothing,
            RunOp::List | RunOp::Foreign => unreachable!("a placeholder isn't kept"),
        };
        push(&mut self.runs, (entry, op));
    }
}

/// Every event a replica knows: the causal [`Graph`], and beside each of
/// its entries, what those events do.
#[derive(Clone, Debug)]
pub struct OpLog<T: Element> {
    pub(crate) graph: Graph,
    /// The root's runs: the root text's, the maps', the text containers'.
    pub(crate) ops: Store<T>,
    /// Each list's own runs (#115), by the event that made the list.
    pub(crate) lists: BTreeMap<Lv, Store<Value>>,
    /// Where pasted characters came from (#36), in pieces: the paste's
    /// inserts `first..first + len` came from inserts `source..source +
    /// len`, which lie in one run. A paste is an insert in every other
    /// way: this is lineage, which the merge never reads.
    pub(crate) lineage: BTreeMap<Lv, (Lv, usize)>,
}

impl<T: Element> Default for OpLog<T> {
    fn default() -> Self {
        OpLog { graph: Graph::default(), ops: Store::default(), lists: BTreeMap::new(), lineage: BTreeMap::new() }
    }
}

/// A log as one container reads it (#115): the graph, every run's op, and
/// which container's own events count as the text's. Borrowed, so a view
/// of a container costs nothing; what reads the log takes one.
pub struct Log<'a, T: Element> {
    pub(crate) graph: &'a Graph,
    /// The runs this view's own are among: the root's store, or its
    /// list's.
    pub(crate) ops: &'a Store<T>,
    pub(crate) lists: &'a BTreeMap<Lv, Store<Value>>,
    pub(crate) lineage: &'a BTreeMap<Lv, (Lv, usize)>,
    /// The container whose events are this view's own: `None` for the
    /// root text.
    pub(crate) me: Option<Lv>,
}

impl<T: Element> Clone for Log<'_, T> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<T: Element> Copy for Log<'_, T> {}

impl<'a, T: Element> Log<'a, T> {
    /// Itself: so code that reads a log reads a view the same way.
    pub fn view(&self) -> Log<'a, T> {
        *self
    }

    // The graph's answers that borrow from it, for as long as the view's
    // borrow, not the view's own.
    pub(crate) fn order_key(&self, lv: Lv) -> (&'a str, u64) {
        self.graph.order_key(lv)
    }

    pub fn stamp(&self, lv: Lv) -> (u64, (&'a str, u64)) {
        self.graph.stamp(lv)
    }

    pub fn agent_name(&self, agent: AgentId) -> &'a str {
        self.graph.agent_name(agent)
    }
}

impl<T: Element> std::ops::Deref for Log<'_, T> {
    type Target = Graph;
    fn deref(&self) -> &Graph {
        self.graph
    }
}

impl<T: Element> OpLog<T> {
    /// The log as the root text reads it.
    pub fn view(&self) -> Log<'_, T> {
        Log { graph: &self.graph, ops: &self.ops, lists: &self.lists, lineage: &self.lineage, me: None }
    }
}

// The graph's own questions (versions, steps, agents), asked of the log.
// While #115 splits the log, the log reads as its graph.
impl<T: Element> std::ops::Deref for OpLog<T> {
    type Target = Graph;
    fn deref(&self) -> &Graph {
        &self.graph
    }
}

impl<T: Element> std::ops::DerefMut for OpLog<T> {
    fn deref_mut(&mut self) -> &mut Graph {
        &mut self.graph
    }
}

impl<T: Element> OpLog<T> {





    /// Adds `op`'s events, editing `target`, to the graph and beside it:
    /// carrying on the last run if they're its agent's next and do the
    /// same thing one on, as `joins` says.
    fn push_op(
        &mut self,
        target: Option<Lv>,
        agent: AgentId,
        seq: u64,
        parents: Vec<Lv>,
        op: RunOp<Vec<T>>,
        joins: impl FnOnce(&RunOp<usize>, usize, &RunOp<Vec<T>>) -> bool,
    ) -> Lv {
        let len = op.len();
        let last = self.graph.entries.len().checked_sub(1);
        let carries = self.graph.continues(agent, seq, &parents)
            && self.ops.runs.last().is_some_and(|(j, o)| {
                let e = &self.graph.entries[*j];
                Some(*j) == last && e.target == target && joins(o, e.len, &op)
            });
        let lv = self.graph.add(agent, seq, parents, len, carries);
        if carries {
            self.ops.extend(op);
        } else {
            let i = self.graph.entries.len() - 1;
            let entry = &mut self.graph.entries[i];
            entry.target = target;
            entry.slot = Slot::Root(self.ops.runs.len());
            self.ops.push(i, op);
        }
        lv
    }

    /// Adds `op`'s events, editing list `list`, to the graph and to the
    /// list's own runs, carrying on its last run as [`push_op`](Self::push_op)
    /// does; the root keeps a [`RunOp::List`].
    fn push_list_op(
        &mut self,
        list: Lv,
        agent: AgentId,
        seq: u64,
        parents: Vec<Lv>,
        op: RunOp<Vec<Value>>,
        joins: impl FnOnce(&RunOp<usize>, usize, &RunOp<Vec<Value>>) -> bool,
    ) -> Lv {
        let len = op.len();
        let own = self.lists.entry(list).or_default();
        let last = self.graph.entries.len().checked_sub(1);
        let carries = self.graph.continues(agent, seq, &parents)
            && own.runs.last().is_some_and(|(j, o)| Some(*j) == last && joins(o, self.graph.entries[*j].len, &op));
        let lv = self.graph.add(agent, seq, parents, len, carries);
        if carries {
            own.extend(op);
        } else {
            let i = self.graph.entries.len() - 1;
            let entry = &mut self.graph.entries[i];
            entry.target = Some(list);
            entry.slot = Slot::List(own.runs.len());
            own.push(i, op);
        }
        lv
    }

    /// Whether `target` is a list, so its runs go in its own store.
    fn is_list(&self, target: Option<Lv>) -> bool {
        target.is_some_and(|c| self.view().container_kind(c) == Some(ContainerKind::List))
    }
}

impl<'a, T: Element> Log<'a, T> {
    /// Run `i`, as the graph numbers its entries. In a view of a
    /// container, its own runs are the text's (no target), and every
    /// other is foreign: only its numbers count.
    pub(crate) fn run(&self, i: usize) -> Run<'a> {
        let entry = &self.graph.entries[i];
        let target = entry.target;
        match self.me {
            None => match entry.slot {
                Slot::Root(k) => Run { entry, target, op: &self.ops.runs[k].1, list: None },
                Slot::List(k) => {
                    let own = &self.lists[&target.expect("a list's run has its list")];
                    Run { entry, target, op: &RunOp::List, list: Some(&own.runs[k].1) }
                }
            },
            Some(_) if target == self.me => Run { entry, target: None, op: &self.ops.runs[entry.slot.index()].1, list: None },
            Some(me) => Run { entry, target: Some(me), op: &RunOp::Foreign, list: None },
        }
    }

    /// The ops of the runs this view reads in its own store, each with its
    /// entry's index: every one of the root's, from the root; a
    /// container's own, from its view. A list's runs are never among the
    /// root's, so a scan for an op the root keeps skips them, unread.
    pub(crate) fn ops_seen(&self) -> impl Iterator<Item = (usize, &'a RunOp<usize>)> + 'a {
        let (graph, me) = (self.graph, self.me);
        self.ops
            .runs
            .iter()
            .filter(move |&&(j, _)| me.is_none() || graph.entries[j].target == me)
            .map(|(j, op)| (*j, op))
    }

    /// This view's own runs (the root text's, or its container's), from
    /// the one holding event `from` on.
    pub(crate) fn own_runs_from(&self, from: Lv) -> impl Iterator<Item = Run<'a>> + 'a {
        let log = *self;
        let first = self.graph.entries.partition_point(|e| e.end() <= from);
        let k = self.ops.runs.partition_point(|&(j, _)| j < first);
        let me = self.me;
        self.ops.runs[k..]
            .iter()
            .map(|&(j, _)| j)
            .filter(move |&j| log.graph.entries[j].target == me)
            .map(move |j| log.run(j))
    }

    /// List `list` as a text is read (#82, #115): its value inserts are
    /// inserts, every other event is [`Op::Elsewhere`], with the same
    /// numbers, parents, agents and Lamport times. A view of the list's
    /// own runs: it copies nothing.
    pub fn list_view(&self, list: Lv) -> Log<'a, Value> {
        let own: &'a Store<Value> = self.lists.get(&list).unwrap_or(&NO_RUNS);
        Log { graph: self.graph, ops: own, lists: self.lists, lineage: self.lineage, me: Some(list) }
    }


    /// Whether lineage starting at `first` is this view's own: all of it
    /// for the root's view, as the root's log holds every container's.
    fn own_lineage(&self, first: Lv) -> bool {
        self.me.is_none() || self.graph.entry_of(first).target == self.me
    }

    pub(crate) fn run_get(&self, i: usize) -> Option<Run<'a>> {
        (i < self.graph.entries.len()).then(|| self.run(i))
    }

    /// Every run, in order.
    pub(crate) fn runs_iter(&self) -> impl Iterator<Item = Run<'a>> + 'a {
        let log = *self;
        (0..self.graph.entries.len()).map(move |i| log.run(i))
    }

    /// What a merge of `to` into `from` must replay, and the base it can
    /// start from: `(old, new, base)`, where `old` is replayed events
    /// `from` already holds, `new` the ones it doesn't (both in order), and
    /// `base` a version every replayed event includes whole, so replaying
    /// never retreats anything in it.
    ///
    /// Walks back from both versions at once, latest event first, marking
    /// which side reached each. Once everything left to visit was reached
    /// by both, what's left is a candidate base: it's taken if every event
    /// visited includes all of it, and otherwise the walk goes one step
    /// further and tries again. So it costs what's happened since the two
    /// versions met, not the whole history; unmerged branches elsewhere
    /// don't count, and the base can be several events (two people's work,
    /// merged). An undelete's delete is always replayed with it, so the item
    /// it brings back is known to the walk.
    pub(crate) fn conflict(
        &self,
        from: &[Lv],
        to: &[Lv],
    ) -> (Vec<Range<Lv>>, Vec<Range<Lv>>, Vec<Lv>) {
        // From nothing: everything in `to` is new, and there's no base.
        if from.is_empty() {
            return (Vec::new(), self.closure_spans(to), Vec::new());
        }
        const FROM: u8 = 1;
        const TO: u8 = 2;
        const BOTH: u8 = FROM | TO;
        // What's left to visit, latest first, with which sides reached it:
        // an event reached by both is queued once.
        let mut queue: BTreeMap<Lv, u8> = BTreeMap::new();
        // How many queued events one side alone has reached.
        let mut one_sided = 0usize;
        fn reach(queue: &mut BTreeMap<Lv, u8>, one_sided: &mut usize, lv: Lv, side: u8) {
            let sides = queue.entry(lv).or_insert(0);
            let was = *sides;
            *sides |= side;
            match (was, *sides) {
                (0, BOTH) | (BOTH, _) => {}
                (0, _) => *one_sided += 1,
                (_, BOTH) => *one_sided -= 1,
                _ => {}
            }
        }
        for &lv in from {
            reach(&mut queue, &mut one_sided, lv, FROM);
        }
        for &lv in to {
            reach(&mut queue, &mut one_sided, lv, TO);
        }
        let mut visited: Vec<(Lv, u8)> = Vec::new();
        // An undelete needs the delete it undoes replayed too, so the item
        // it brings back is known: the base can't hold it. Events are
        // visited latest first, and a delete comes before its undelete, so
        // they're all replayed once the earliest one needed is visited.
        let mut earliest_needed: Option<Lv> = None;
        loop {
            let undoes_replayed = match (earliest_needed, visited.last()) {
                (Some(d), Some(&(last, _))) => last <= d,
                _ => true,
            };
            if one_sided == 0 && undoes_replayed {
                let base: Vec<Lv> = queue.keys().copied().collect();
                let mut replayed: Vec<Lv> = visited.iter().map(|&(lv, _)| lv).collect();
                replayed.sort_unstable();
                if self.all_include(&replayed, &base) {
                    let mut old = Vec::new();
                    let mut new = Vec::new();
                    for &(lv, side) in &visited {
                        if side & FROM != 0 {
                            old.push(lv);
                        } else {
                            new.push(lv);
                        }
                    }
                    old.sort_unstable();
                    new.sort_unstable();
                    return (self.spans_of(&old), self.spans_of(&new), base);
                }
            }
            let Some((lv, side)) = queue.pop_last() else {
                unreachable!("an empty base is included by everything")
            };
            if side != BOTH {
                one_sided -= 1;
            }
            visited.push((lv, side));
            if let Some(d) = (self.kind(lv) == Kind::Undelete).then(|| self.undeleted(lv)) {
                earliest_needed = Some(earliest_needed.map_or(d, |e| e.min(d)));
            }
            for p in self.parents(lv) {
                reach(&mut queue, &mut one_sided, p, side);
            }
        }
    }

    pub(crate) fn run_of(&self, lv: Lv) -> Run<'a> {
        self.run(self.graph.entry_index(lv))
    }
}

impl<T: Element> OpLog<T> {
    pub fn new() -> Self {
        Self::default()
    }











    /// Puts `items` in at `pos` of text `text` (`None`: the content, the
    /// text with no container; else the event that made a text container),
    /// in a document at `parents`, as `agent`: one event per item, each
    /// after the last. Returns the version after.
    ///
    /// Every text takes every text event (#115): inserts, deletes, pastes,
    /// and marks. Undos go to the text of what they undo.
    pub fn add_insert(
        &mut self,
        text: Option<Lv>,
        agent: AgentId,
        parents: &[Lv],
        pos: usize,
        items: impl IntoIterator<Item = T>,
    ) -> Vec<Lv> {
        let target = text;
        let mut version = normalize(parents.to_vec());
        for (k, item) in items.into_iter().enumerate() {
            let seq = self.next_seq[agent.0 as usize];
            let lv = self.push_in(target, agent, seq, version, Op::Insert { pos: pos + k, item });
            version = vec![lv];
        }
        version
    }

    /// Sets `key` to `value` in map `map` (#70; `None`: the root map), in a
    /// document at `parents`, as `agent`. A [`Value::New`] makes a
    /// container, whose id is this event. Returns the version after: this
    /// event.
    pub fn add_set(&mut self, map: Option<Lv>, agent: AgentId, parents: &[Lv], key: &str, value: Value) -> Vec<Lv> {
        let op = RunOp::Set { key: key.into(), value: Box::new(value) };
        self.add_write(map, agent, parents, op)
    }

    /// Removes `key` from map `map` (#70; `None`: the root map).
    pub fn add_remove(&mut self, map: Option<Lv>, agent: AgentId, parents: &[Lv], key: &str) -> Vec<Lv> {
        let op = RunOp::Remove { key: key.into() };
        self.add_write(map, agent, parents, op)
    }

    /// Puts `values` in at `pos` of list `list` (#82), in a document at
    /// `parents`, as `agent`: one event per value, each after the last. A
    /// [`Value::New`] map makes a tree's node (#71), whose id is its
    /// event. Returns the version after.
    pub fn add_list_insert(
        &mut self,
        list: Lv,
        agent: AgentId,
        parents: &[Lv],
        pos: usize,
        values: Vec<Value>,
    ) -> Vec<Lv> {
        assert_eq!(self.view().container_kind(list), Some(ContainerKind::List), "{list} isn't a list");
        let lv = self.len();
        for v in &values {
            match v {
                Value::New(ContainerKind::Map) => {}
                Value::New(_) => panic!("a list makes maps (#71), not other containers"),
                Value::Ref(r) => assert!(*r < lv, "a value names an earlier event"),
                _ => {}
            }
        }
        if values.is_empty() {
            return normalize(parents.to_vec());
        }
        let seq = self.next_seq[agent.index()];
        let n = values.len();
        self.push_list_run(list, agent, seq, normalize(parents.to_vec()), RunOp::Insert { pos, items: values });
        vec![lv + n - 1]
    }

    /// Removes the items in `range` of list `list` (#82): one event per
    /// item.
    pub fn add_list_delete(&mut self, list: Lv, agent: AgentId, parents: &[Lv], range: Range<usize>) -> Vec<Lv> {
        assert_eq!(self.view().container_kind(list), Some(ContainerKind::List), "{list} isn't a list");
        self.delete_from(Some(list), agent, parents, range)
    }

    /// Pastes into list `list` at `pos` copies of its inserts `sources`
    /// (#82): new inserts of the same values, each remembering its source,
    /// as a text's paste does. A move is a delete and a paste of what it
    /// deleted, in one step.
    pub fn add_list_paste(&mut self, list: Lv, agent: AgentId, parents: &[Lv], pos: usize, sources: &[Lv]) -> Vec<Lv> {
        let values: Vec<Value> = sources
            .iter()
            .map(|&s| {
                assert!(s < self.len() && self.view().target(s) == Some(list), "a paste's source {s} isn't in list {list}");
                self.view().list_value(s).expect("a list's insert").clone()
            })
            .collect();
        let first = self.len();
        let version = self.add_list_insert(list, agent, parents, pos, values);
        for (k, &s) in sources.iter().enumerate() {
            self.note_source(first + k, s);
        }
        version
    }




    fn add_write(&mut self, map: Option<Lv>, agent: AgentId, parents: &[Lv], op: RunOp<Vec<T>>) -> Vec<Lv> {
        let lv = self.len();
        if let Some(m) = map {
            assert!(
                m < lv && self.view().container_kind(m) == Some(ContainerKind::Map),
                "a write to {m}, which isn't a map"
            );
        }
        if let RunOp::Set { value, .. } = &op
            && let Value::Ref(r) = **value
        {
            assert!(r < lv, "a value names an earlier event");
        }
        let seq = self.next_seq[agent.0 as usize];
        vec![self.push_run(map, agent, seq, normalize(parents.to_vec()), op)]
    }

    /// Pastes (#36): puts in at `pos`, in a document at `parents`, as
    /// `agent`, copies of the inserts `sources`, in order (what the
    /// document had at the copied positions: see
    /// [`Identities::item`](crate::Identities::item)). The copies are new
    /// inserts, with ids of their own; each remembers its source, which
    /// [`source`](Self::source) gives. Returns the version after.
    ///
    /// The sources can be any earlier inserts, deleted ones too: text
    /// copied from an older version.
    pub fn add_paste(&mut self, text: Option<Lv>, agent: AgentId, parents: &[Lv], pos: usize, sources: &[Lv]) -> Vec<Lv> {
        let items: Vec<T> = sources
            .iter()
            .map(|&s| {
                assert!(
                    s < self.len() && matches!(self.view().run_of(s).op, RunOp::Insert { .. }),
                    "a paste's source {s} isn't an insert"
                );
                assert!(self.view().target(s) == text, "a paste's source {s} is in another text");
                self.view().item(s)
            })
            .collect();
        debug_assert!(
            {
                let seen = self.closure(parents);
                sources.iter().all(|&s| seen[s])
            },
            "a paste's sources are in its document's history"
        );
        let first = self.len();
        let version = self.add_insert(text, agent, parents, pos, items);
        for (k, &s) in sources.iter().enumerate() {
            self.note_source(first + k, s);
        }
        version
    }


    /// Removes the items in `range`, in a document at `parents`, as `agent`:
    /// one event per item. Returns the version after.
    pub fn add_delete(&mut self, text: Option<Lv>, agent: AgentId, parents: &[Lv], range: Range<usize>) -> Vec<Lv> {
        self.delete_from(text, agent, parents, range)
    }

    pub(crate) fn delete_from(&mut self, target: Option<Lv>, agent: AgentId, parents: &[Lv], range: Range<usize>) -> Vec<Lv> {
        let mut version = normalize(parents.to_vec());
        for _ in range.clone() {
            let seq = self.next_seq[agent.0 as usize];
            // Each delete leaves the next item where this one was.
            let lv = self.push_in(target, agent, seq, version, Op::Delete { pos: range.start });
            version = vec![lv];
        }
        version
    }

    /// Undoes `deletes`, in a document at `parents`, as `agent`: one
    /// undelete each, in order. Each must be a delete `parents` includes.
    /// Returns the version after.
    pub fn add_undelete(
        &mut self,
        agent: AgentId,
        parents: &[Lv],
        deletes: impl IntoIterator<Item = Lv>,
    ) -> Vec<Lv> {
        let mut version = normalize(parents.to_vec());
        for target in deletes {
            debug_assert!(
                self.contains(parents, target),
                "an undelete undoes a delete it includes"
            );
            let seq = self.next_seq[agent.0 as usize];
            let lv = self.push(agent, seq, version, Op::Undelete { target });
            version = vec![lv];
        }
        version
    }

    /// Undoes `targets`, in a document at `parents`, as `agent`: one event
    /// each, in order: deletes, each undone by an undelete. Each must be an
    /// event `parents` includes. Returns the version after.
    pub fn add_undo(
        &mut self,
        agent: AgentId,
        parents: &[Lv],
        targets: impl IntoIterator<Item = Lv>,
    ) -> Vec<Lv> {
        let mut version = normalize(parents.to_vec());
        for target in targets {
            debug_assert!(
                self.contains(parents, target),
                "an undo undoes an event it includes"
            );
            let op = Op::Undelete { target };
            let seq = self.next_seq[agent.0 as usize];
            let lv = self.push(agent, seq, version, op);
            version = vec![lv];
        }
        version
    }

    /// An event that changes nothing, in a document at `parents`, as
    /// `agent`: the step of an undo that found nothing left to change.
    pub(crate) fn add_nothing(&mut self, agent: AgentId, parents: &[Lv]) -> Vec<Lv> {
        let seq = self.next_seq[agent.index()];
        vec![self.push_run(None, agent, seq, normalize(parents.to_vec()), RunOp::Nothing)]
    }

    /// Marks the item at `pos` as starting a section at `level` (0 to
    /// unmark), in a document at `parents`, as `agent`. Returns the version
    /// after.
    pub fn add_mark(&mut self, text: Option<Lv>, agent: AgentId, parents: &[Lv], pos: usize, level: u8) -> Vec<Lv> {
        let seq = self.next_seq[agent.0 as usize];
        let op = Op::Mark { pos, level };
        vec![self.push_in(text, agent, seq, normalize(parents.to_vec()), op)]
    }

    /// Adds an event made elsewhere: `agent`'s event number `seq`, after
    /// `parents`. Returns its local version. For logs decoded or synced from
    /// outside; local edits go through `add_insert` and `add_delete`.
    pub fn add_event(&mut self, agent: AgentId, seq: u64, parents: &[Lv], op: Op<T>) -> Lv {
        self.push(agent, seq, normalize(parents.to_vec()), op)
    }













    /// Adds every event `other` knows and this log doesn't, in `other`'s
    /// order (so parents first). Returns how many were new.
    pub fn pull(&mut self, other: Log<'_, T>) -> usize {
        let mut added = 0;
        for lv in 0..other.len() {
            if self.view().local(other, lv).is_some() {
                continue;
            }
            let run = other.run_of(lv);
            let seq = run.seq + (lv - run.start) as u64;
            let agent = self.agent(other.agent_name(run.agent));
            let parents: Vec<Lv> = other
                .parents(lv)
                .map(|p| {
                    self.view().local(other, p)
                        .expect("parents arrive before children")
                })
                .collect();
            let target = run
                .target
                .map(|c| self.view().local(other, c).expect("a container arrives before its edits"));
            if let Some(RunOp::Insert { pos, .. }) = run.list {
                let k = lv - run.start;
                let value = other.list_value(lv).expect("a list's insert").clone().map(|r| {
                    self.view().local(other, r).expect("what a value names arrives before it")
                });
                let list = target.expect("a list's insert has its list");
                let new = self.push_list_run(list, agent, seq, normalize(parents), RunOp::Insert { pos: pos + k, items: vec![value] });
                if let Some(s) = other.source(lv) {
                    let s = self.view().local(other, s).expect("a paste's source arrives before it");
                    self.note_source(new, s);
                }
                added += 1;
                continue;
            }
            let write = match run.op {
                RunOp::Set { key, value } => Some(RunOp::Set {
                    key: key.clone(),
                    value: Box::new(value.as_ref().clone().map(|r| {
                        self.view().local(other, r).expect("what a value names arrives before it")
                    })),
                }),
                RunOp::Remove { key } => Some(RunOp::Remove { key: key.clone() }),
                RunOp::Nothing => Some(RunOp::Nothing),
                RunOp::Tree { node, at } => {
                    let local = |r: Lv| self.view().local(other, r).expect("a move's node arrives before it");
                    Some(RunOp::Tree {
                        node: node.map(local),
                        at: Box::new((
                            match at.0 {
                                crate::trees::TreeParent::Node(p) => crate::trees::TreeParent::Node(local(p)),
                                p => p,
                            },
                            at.1.clone(),
                        )),
                    })
                }
                _ => None,
            };
            if let Some(op) = write {
                self.push_run(target, agent, seq, normalize(parents), op);
                added += 1;
                continue;
            }
            let op = match other.op_raw(lv) {
                Op::Undelete { target } => Op::Undelete {
                    target: self
                        .view().local(other, target)
                        .expect("an undelete's target arrives before it"),
                },
                op => op,
            };
            let new = self.push_in(target, agent, seq, parents, op);
            if let Some(s) = other.source(lv) {
                let s = self.view().local(other, s).expect("a paste's source arrives before it");
                self.note_source(new, s);
            }
            added += 1;
        }
        self.pull_steps(other);
        added
    }



    /// The step ends, actions and users of `other`'s that this log has the
    /// events for.
    fn pull_steps(&mut self, other: Log<'_, T>) {
        let ids: Vec<AgentId> = other.agents.iter().map(|name| self.agent(name)).collect();
        for (a, user) in other.users.iter().enumerate() {
            if let Some(user) = user
                && self.next_seq[ids[a].index()] > 0
            {
                self.set_user(ids[a], user);
            }
        }
        let here = |s: StepId| StepId { agent: ids[s.agent.index()], end: s.end };
        for (step, action) in other.step_history() {
            let mine = here(step);
            if mine.end >= self.next_seq[mine.agent.index()] {
                continue;
            }
            let note = other.steps.note(step).cloned().unwrap_or_default();
            let all = |steps: Vec<StepId>| steps.into_iter().map(here).collect::<Vec<_>>();
            let note = StepNote {
                kind: match note.kind {
                    StepKind::Edit => StepKind::Edit,
                    StepKind::Undo(of) => StepKind::Undo(here(of)),
                    StepKind::Redo(of) => StepKind::Redo(here(of)),
                },
                before: note.before.map(all),
                label: note.label.map(|(l, before)| {
                    let l = self.steps.label_id(&other.steps.labels[l as usize]);
                    (l, all(before))
                }),
            };
            if self.add_step(mine, note)
                && let Some(action) = action
            {
                self.step_names[mine.agent.index()].insert(mine.end, action.clone());
            }
        }
    }

    fn push(&mut self, agent: AgentId, seq: u64, parents: Vec<Lv>, op: Op<T>) -> Lv {
        self.push_in(None, agent, seq, parents, op)
    }

    /// Adds one event editing `target` (#69; `None`: the root text). An
    /// undo's target is its delete's container, whatever
    /// `target` says.
    fn push_in(&mut self, target: Option<Lv>, agent: AgentId, seq: u64, parents: Vec<Lv>, op: Op<T>) -> Lv {
        // An event that names an earlier one goes to that one's text.
        let named = match &op {
            Op::Undelete { target: t } => Some(*t),
            _ => None,
        };
        let target = match named {
            Some(t) if t < self.len() => self.view().target(t),
            _ => target,
        };
        if let Some(c) = target {
            match self.view().container_kind(c) {
                // Every text takes every text event (#115).
                Some(ContainerKind::Text) => {}
                // A list's inserts are values (`add_list_insert`).
                Some(ContainerKind::List) => assert!(
                    matches!(op, Op::Delete { .. } | Op::Undelete { .. }),
                    "a list's own events are value inserts, deletes and undeletes"
                ),
                _ => panic!("event edits {c}, which isn't a text or a list"),
            }
        }
        let lv = self.len();
        assert!(
            parents.iter().all(|&p| p < lv),
            "an event's parents must already be known"
        );
        assert!(
            self.find(agent, seq).is_none(),
            "two events can't share an agent and seq"
        );
        if let Op::Undelete { target } = op {
            assert!(
                target < lv && self.view().raw_kind(target) == Kind::Delete,
                "an undelete undoes an earlier delete"
            );
        }
        let op = match op {
            Op::Insert { pos, item } => RunOp::Insert { pos, items: vec![item] },
            Op::Delete { pos } => RunOp::Delete { pos, len: 1, back: false },
            Op::Undelete { target } => RunOp::Undelete { target, len: 1 },
            Op::Mark { pos, level } => RunOp::Mark { pos, level },
            Op::Elsewhere => panic!("an event elsewhere is added where it's made"),
        };
        // Carry on the last run if this is its agent's next event, right
        // after it, doing the same thing one item on.
        match target {
            Some(list) if self.is_list(target) => self.push_list_op(list, agent, seq, parents, op.retype(), joins),
            _ => self.push_op(target, agent, seq, parents, op, joins),
        }
    }
}

impl<T: Element> OpLog<T> {
    /// Text `text` as its own history: the content's (`None`) is the log
    /// itself, a text container's its [`view_of`](Log::view_of).
    pub fn text_view(&self, text: Option<Lv>) -> Log<'_, T> {
        match text {
            Some(c) => self.view().view_of(c),
            None => self.view(),
        }
    }
}

impl<'a, T: Element> Log<'a, T> {
    /// Text container `text` as the root text is read (#69): its events
    /// are the text's, every other is [`Op::Elsewhere`], with the same
    /// numbers, parents, agents and Lamport times, so it merges and walks
    /// exactly as the root does. A view: it copies nothing.
    pub fn view_of(&self, text: Lv) -> Log<'a, T> {
        assert_eq!(self.container_kind(text), Some(ContainerKind::Text), "{text} isn't a text container");
        Log { me: Some(text), ..*self }
    }

    /// Event `lv`, as the root text sees it: an event elsewhere (another
    /// container's, or the root map's) is [`Op::Elsewhere`].
    pub fn event(&self, lv: Lv) -> Event<T> {
        let run = self.run_of(lv);
        let k = lv - run.start;
        Event {
            agent: run.agent,
            seq: run.seq + k as u64,
            parents: self.parents(lv).collect(),
            op: self.op(lv),
        }
    }

    /// The items of inserts `first..first + len`, if they're one run here:
    /// typed one after another, so they lie side by side.
    pub(crate) fn items(&self, first: Lv, len: usize) -> Option<Items<'a, T>> {
        let run = self.run_of(first);
        let k = first - run.start;
        match run.op {
            RunOp::Insert { items, .. } if k + len <= run.len => {
                Some(Items::new(&self.ops.held, items + k..items + k + len))
            }
            _ => None,
        }
    }

    /// Just the operation of event `lv`, as the root text sees it: see
    /// [`event`](Self::event).
    pub(crate) fn op(&self, lv: Lv) -> Op<T> {
        if self.run_of(lv).target.is_some() {
            return Op::Elsewhere;
        }
        self.op_raw(lv)
    }

    /// Whether event `lv` is one of a run of backspaces: each deletes the
    /// item before the last one's.
    pub(crate) fn backspaces(&self, lv: Lv) -> bool {
        let run = self.run_of(lv);
        matches!(run.list.unwrap_or(&RunOp::Foreign), RunOp::Delete { back: true, .. })
            || matches!(run.op, RunOp::Delete { back: true, .. })
    }

    /// The operation of event `lv` in whichever text it edits: its
    /// container's, if it has one (#69). A map's write is
    /// [`Op::Elsewhere`]: see [`write`](Self::write).
    pub(crate) fn op_raw(&self, lv: Lv) -> Op<T> {
        let run = self.run_of(lv);
        let k = lv - run.start;
        match run.op {
            RunOp::Insert { pos, items } => Op::Insert {
                pos: pos + k,
                item: self.ops.held.item(items + k),
            },
            RunOp::Delete { pos, back, .. } => Op::Delete { pos: if *back { pos - k } else { *pos } },
            RunOp::Undelete { target, .. } => Op::Undelete { target: target + k },
            &RunOp::Mark { pos, level } => Op::Mark { pos, level },
            RunOp::List => match run.list.expect("a list's run") {
                RunOp::Insert { .. } => Op::Elsewhere,
                op => op_of(op, k),
            },
            RunOp::Set { .. } | RunOp::Remove { .. } | RunOp::Tree { .. } | RunOp::Nothing | RunOp::Foreign => Op::Elsewhere,
        }
    }

    /// The container event `lv` edits (#69): `None` for a root.
    pub fn target(&self, lv: Lv) -> Option<Lv> {
        self.run_of(lv).target
    }

    /// Map write `lv` (#70): its map (`None`: the root map), its key, and
    /// the value set (`None`: removed). `None` if `lv` isn't a map's write.
    pub fn write(&self, lv: Lv) -> Option<(Option<Lv>, &'a str, Option<&'a Value>)> {
        let run = self.run_of(lv);
        match run.op {
            RunOp::Set { key, value } => Some((run.target, key, Some(&**value))),
            RunOp::Remove { key } => Some((run.target, key, None)),
            _ => None,
        }
    }

    /// The item insert `lv` put in, in whichever text.
    pub(crate) fn item(&self, lv: Lv) -> T {
        match self.op_raw(lv) {
            Op::Insert { item, .. } => item,
            _ => unreachable!("event {lv} isn't an insert"),
        }
    }

    /// Events `range`, in pieces that each lie in one run: each piece's
    /// first event, its length, and its run.
    pub(crate) fn run_pieces(&self, range: Range<Lv>) -> impl Iterator<Item = (Lv, usize, Run<'a>)> + 'a {
        let mut lv = range.start;
        let log = *self;
        std::iter::from_fn(move || {
            (lv < range.end).then(|| {
                let run = log.run_of(lv);
                let end = run.end().min(range.end);
                let piece = (lv, end - lv, run);
                lv = end;
                piece
            })
        })
    }

    /// `other`'s `version`, in this log's numbering; `None` if this log is
    /// missing any of it.
    pub fn translate(&self, other: Log<'_, T>, version: &[Lv]) -> Option<Vec<Lv>> {
        let lvs = version
            .iter()
            .map(|&lv| self.local(other, lv))
            .collect::<Option<Vec<_>>>()?;
        Some(normalize(lvs))
    }

    /// This log's number for `other`'s event `lv`.
    fn local(&self, other: Log<'_, T>, lv: Lv) -> Option<Lv> {
        let run = other.run_of(lv);
        let seq = run.seq + (lv - run.start) as u64;
        let agent = *self.by_name.get(other.agent_name(run.agent))?;
        self.find(agent, seq)
    }
}

impl<T: Element> OpLog<T> {
    /// Adds a run of `agent`'s events from `seq` on, each the only child of
    /// the one before (inserts typing forward, or deletes deleting
    /// forward); the first has `parents`. For a decoded chunk, which has
    /// checked them: parents known, seqs new. Returns the first's number.
    pub(crate) fn push_run(
        &mut self,
        target: Option<Lv>,
        agent: AgentId,
        seq: u64,
        parents: Vec<Lv>,
        op: RunOp<Vec<T>>,
    ) -> Lv {
        debug_assert!(
            !matches!(op, RunOp::Undelete { .. }),
            "undos go one at a time"
        );
        match target {
            Some(list) if self.is_list(target) => self.push_list_run(list, agent, seq, parents, op.retype()),
            _ => self.push_op(target, agent, seq, parents, op, run_joins),
        }
    }

    /// [`push_run`](Self::push_run) for list `list`'s own run: its value
    /// inserts, or its deletes.
    pub(crate) fn push_list_run(&mut self, list: Lv, agent: AgentId, seq: u64, parents: Vec<Lv>, op: RunOp<Vec<Value>>) -> Lv {
        debug_assert!(
            !matches!(op, RunOp::Undelete { .. }),
            "undos go one at a time"
        );
        self.push_list_op(list, agent, seq, parents, op, run_joins)
    }




    /// Notes that new insert `lv` (the log's last) copies insert `source`,
    /// extending the last piece of lineage if it can: a piece's sources
    /// are all before its first event, and in one run.
    pub(crate) fn note_source(&mut self, lv: Lv, source: Lv) {
        debug_assert!(source < lv && matches!(self.view().raw_kind(source), Kind::Insert | Kind::Values));
        if let Some((&first, &(from, len))) = self.lineage.iter().next_back()
            && first + len == lv
            && from + len == source
            && source < first
            && self.entry_index(from) == self.entry_index(source)
        {
            self.lineage.insert(first, (from, len + 1));
            return;
        }
        self.lineage.insert(lv, (source, 1));
    }





























}

impl<'a, T: Element> Log<'a, T> {
    /// The kind of container event `lv` made (#69), if it made one: a map
    /// write of a new container, or a list's insert of a new map (a tree's
    /// node, #71; not a copy of one, which is a place of the same node).
    /// `None` for an event this log doesn't have.
    pub fn container_kind(&self, lv: Lv) -> Option<ContainerKind> {
        if lv >= self.len() {
            return None;
        }
        let run = self.run_of(lv);
        match run.op {
            RunOp::Set { value, .. } => match **value {
                Value::New(kind) => Some(kind),
                _ => None,
            },
            // A tree's node: its fields are a map, whose id is the node.
            RunOp::Tree { node: None, .. } => Some(ContainerKind::Map),
            RunOp::List if self.source(lv).is_none() => match self.list_value(lv) {
                Some(Value::New(kind)) => Some(*kind),
                _ => None,
            },
            _ => None,
        }
    }

    /// The value list insert `lv` put in, if it's one.
    pub fn list_value(&self, lv: Lv) -> Option<&'a Value> {
        let run = self.run_of(lv);
        match run.list {
            Some(RunOp::Insert { items, .. }) => {
                let own = &self.lists[&run.target.expect("a list's run has its list")];
                Some(&own.held[items + (lv - run.start)])
            }
            _ => None,
        }
    }

    /// Where pasted insert `lv` came from (#36): the insert it copies.
    /// `None` for anything else, typed text included.
    pub fn source(&self, lv: Lv) -> Option<Lv> {
        let (&first, &(source, len)) = self.lineage.range(..=lv).next_back()?;
        (lv < first + len && self.own_lineage(first)).then(|| source + (lv - first))
    }

    /// The pastes' copies among events `range` (#36), in runs: a move's
    /// too, since a move is a delete and a paste (#68).
    pub fn copied(&self, range: Range<Lv>) -> Vec<Copied> {
        self.sources_in(range)
            .into_iter()
            .map(|(copy, source, len)| Copied { copy, source, len })
            .collect()
    }

    /// The pieces of lineage over events `range`, clipped to it: each
    /// `(first, source, len)`.
    pub(crate) fn sources_in(&self, range: Range<Lv>) -> Vec<(Lv, Lv, usize)> {
        let start = self
            .lineage
            .range(..=range.start)
            .next_back()
            .map_or(range.start, |(&first, _)| first);
        self.lineage
            .range(start..range.end)
            .filter(|&(&first, _)| self.own_lineage(first))
            .filter_map(|(&first, &(source, len))| {
                let from = first.max(range.start);
                let to = (first + len).min(range.end);
                (from < to).then(|| (from, source + (from - first), to - from))
            })
            .collect()
    }

    /// Whether event `lv` is an insert in the root text.
    pub(crate) fn is_insert(&self, lv: Lv) -> bool {
        let run = self.run_of(lv);
        run.target.is_none() && matches!(run.op, RunOp::Insert { .. })
    }

    /// What kind of event `lv` is, as the root text sees it: see
    /// [`event`](Self::event).
    pub(crate) fn kind(&self, lv: Lv) -> Kind {
        if self.run_of(lv).target.is_some() {
            return Kind::Elsewhere;
        }
        match self.raw_kind(lv) {
            Kind::Set | Kind::Remove | Kind::Nothing => Kind::Elsewhere,
            kind => kind,
        }
    }

    /// What kind of event `lv` is, in whichever container.
    pub(crate) fn raw_kind(&self, lv: Lv) -> Kind {
        let run = self.run_of(lv);
        match run.list {
            Some(RunOp::Insert { .. }) => return Kind::Values,
            Some(op) => return kind_of(op),
            None => {}
        }
        kind_of(run.op)
    }

    /// The delete undelete `lv` undoes.
    pub(crate) fn undeleted(&self, lv: Lv) -> Lv {
        let run = self.run_of(lv);
        match (run.list, run.op) {
            (Some(RunOp::Undelete { target, .. }), _) | (None, RunOp::Undelete { target, .. }) => target + (lv - run.start),
            _ => panic!("event {lv} isn't an undelete"),
        }
    }
}

/// What kind of events run `op` makes.
fn kind_of(op: &RunOp<usize>) -> Kind {
    match op {
        RunOp::Insert { .. } => Kind::Insert,
        RunOp::Delete { .. } => Kind::Delete,
        RunOp::Undelete { .. } => Kind::Undelete,
        RunOp::Mark { .. } => Kind::Mark,
        RunOp::Set { .. } => Kind::Set,
        RunOp::Remove { .. } => Kind::Remove,
        RunOp::Tree { .. } => Kind::Tree,
        RunOp::Nothing => Kind::Nothing,
        RunOp::List | RunOp::Foreign => Kind::Elsewhere,
    }
}

/// Event `k` of a list's run `op` that has no items: a delete or an
/// undelete.
fn op_of<T: Element>(op: &RunOp<usize>, k: usize) -> Op<T> {
    match *op {
        RunOp::Delete { pos, back, .. } => Op::Delete { pos: if back { pos - k } else { pos } },
        RunOp::Undelete { target, .. } => Op::Undelete { target: target + k },
        _ => unreachable!("a list's run is value inserts, deletes or undeletes"),
    }
}

pub(crate) fn normalize(mut version: Vec<Lv>) -> Vec<Lv> {
    version.sort_unstable();
    version.dedup();
    version
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn typing_is_one_run() {
        let mut log: OpLog<char> = OpLog::new();
        let alice = log.agent("alice");
        let mut v = Vec::new();
        for (i, c) in "hello world".chars().enumerate() {
            v = log.add_insert(None, alice, &v, i, [c]);
        }
        v = log.add_delete(None, alice, &v, 0..6);
        assert_eq!(log.len(), 17);
        assert_eq!(log.runs(), 2, "one run of typing, one of deleting");
        assert_eq!(log.view().event(4).op, Op::Insert { pos: 4, item: 'o' });
        assert_eq!(log.view().event(4).parents, [3]);
        assert_eq!(log.view().event(11).parents, [10]);
        assert_eq!(log.view().event(12).op, Op::Delete { pos: 0 });
        assert_eq!(log.view().checkout(&v).into_iter().collect::<String>(), "world");
    }

    #[test]
    fn a_jump_or_another_agent_starts_a_run() {
        let mut log: OpLog<char> = OpLog::new();
        let (alice, bob) = (log.agent("alice"), log.agent("bob"));
        let v = log.add_insert(None, alice, &[], 0, "abc".chars());
        let v = log.add_insert(None, alice, &v, 0, "x".chars()); // jumped back
        let v = log.add_insert(None, bob, &v, 4, "yz".chars());
        assert_eq!(log.runs(), 3);
        assert_eq!(log.view().checkout(&v).into_iter().collect::<String>(), "xabcyz");
    }

    #[test]
    fn pulling_keeps_runs() {
        let mut a: OpLog<char> = OpLog::new();
        let alice = a.agent("alice");
        let mut v = Vec::new();
        for (i, c) in "hello".chars().enumerate() {
            v = a.add_insert(None, alice, &v, i, [c]);
        }
        let mut b: OpLog<char> = OpLog::new();
        b.pull(a.view());
        assert_eq!(b.runs(), 1);
        let v = b.view().translate(a.view(), &v).unwrap();
        assert_eq!(b.view().checkout(&v).into_iter().collect::<String>(), "hello");
    }
}

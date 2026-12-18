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

use std::collections::{BTreeMap, BTreeSet, BinaryHeap, HashMap, HashSet};
use std::ops::Range;

use crate::action::Action;
use crate::value::{ContainerKind, Value};

/// What an event does, without its details.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Kind {
    Insert,
    Delete,
    Undelete,
    Move,
    Mark,
    Undo,
    /// Beside the text, not in it: see [`Aside`].
    Aside,
    /// A map's write (#70): a key set, or removed.
    Set,
    Remove,
    /// A list's insert of a value (#82).
    Values,
    /// Not the root text's (#69): an event in another container, or in the
    /// root map. The root text's walk passes over it, as over an aside.
    Elsewhere,
}

/// A local version: an event's number in this log. Parents always have
/// smaller numbers than their children.
pub type Lv = usize;

/// An agent, numbered in this log. Agents are named; names are what other
/// logs know them by, and what concurrent inserts are ordered by.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct AgentId(u32);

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
    /// Moves the `len` items at `pos` to `to` (a position in the document
    /// as it is, outside them or at either end), keeping their identities:
    /// the same items, somewhere else. See `reference.rs` for what a move
    /// does when others edit or move at the same time.
    Move { pos: usize, len: usize, to: usize },
    /// Marks the item at `pos` as starting a section at `level`; level 0
    /// unmarks it. The mark is the item's, wherever it goes; the latest
    /// mark of an item wins (see `reference.rs`).
    Mark { pos: usize, level: u8 },
    /// Undoes `target`, an earlier event this one includes: a move, or an
    /// undo of one (#30). A move is cancelled while an undo of it is in
    /// force: its originals come back where they were, its copies go. An
    /// undo is in force unless an undo of it is: so a redo is an undo of
    /// the undo, and brings back the same copies. (Deletes are undone by
    /// [`Op::Undelete`]; in a chunk, both are kind 2.)
    Undo { target: Lv },
    /// Something beside the text, not in it: the walk passes over it, and
    /// the [`Accountant`](crate::Accountant) keeps it.
    Aside(Aside),
    /// Not this text's (#69): an edit of another container, or a write to
    /// the root map. The walk passes over it. See
    /// [`OpLog::container_log`] for a container's own events.
    Elsewhere,
}

/// What sits beside the text, in the one log, so it shares the text's
/// order and its undo history: ranges the author defines (#32), and
/// comments (#33).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Aside {
    /// Adds a comment on items `start` to `end` (both included; insert
    /// events this one includes). The comment is this event. Its body is a
    /// small text of its own: see [`OpLog::comment_body`].
    CommentAdd { start: Lv, end: Lv },
    /// Sets comment `comment`'s state. The latest set wins, as a range's.
    CommentSet { comment: Lv, state: CommentState },
    /// Puts `item` in comment `comment`'s body at `pos`, in the body as
    /// this event's version has it.
    BodyInsert { comment: Lv, pos: usize, item: char },
    /// Removes the item at `pos` from comment `comment`'s body.
    BodyDelete { comment: Lv, pos: usize },
    /// Adds a range from item `start` to item `end` (both included; insert
    /// events this one includes), tagged `tag`. The range is this event.
    RangeAdd { start: Lv, end: Lv, tag: String },
    /// Sets range `range`'s tag (`None`: removed). The latest set of a
    /// range wins, in Lamport time, then the order concurrent inserts use.
    RangeSet { range: Lv, tag: Option<String> },
    /// Pins comment or range `link` (the event that added it) to items
    /// `start` to `end` instead (both included; insert events this one
    /// includes): an editor's answer to where it goes after a move (#79,
    /// #85). The latest re-pin of a link wins, as a range's sets do.
    Repin { link: Lv, start: Lv, end: Lv },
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

/// Where a comment stands.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CommentState {
    Open,
    Resolved,
    /// Taken back: an undo of its adding, say. It shows nowhere.
    Removed,
}

impl Aside {
    /// The comment this event is about, if it's one's.
    pub(crate) fn comment(&self) -> Option<Lv> {
        match *self {
            Aside::CommentSet { comment, .. }
            | Aside::BodyInsert { comment, .. }
            | Aside::BodyDelete { comment, .. } => Some(comment),
            _ => None,
        }
    }

    /// The same, with every event it names renamed by `f`: for another
    /// log's numbering.
    pub(crate) fn map(self, f: impl Fn(Lv) -> Lv) -> Aside {
        match self {
            Aside::CommentAdd { start, end } => Aside::CommentAdd {
                start: f(start),
                end: f(end),
            },
            Aside::CommentSet { comment, state } => Aside::CommentSet {
                comment: f(comment),
                state,
            },
            Aside::BodyInsert { comment, pos, item } => Aside::BodyInsert {
                comment: f(comment),
                pos,
                item,
            },
            Aside::BodyDelete { comment, pos } => Aside::BodyDelete {
                comment: f(comment),
                pos,
            },
            Aside::RangeAdd { start, end, tag } => Aside::RangeAdd {
                start: f(start),
                end: f(end),
                tag,
            },
            Aside::RangeSet { range, tag } => Aside::RangeSet {
                range: f(range),
                tag,
            },
            Aside::Repin { link, start, end } => Aside::Repin {
                link: f(link),
                start: f(start),
                end: f(end),
            },
        }
    }
}

/// One event, as a log hands it out.
#[derive(Clone, Debug)]
pub struct Event<T> {
    pub agent: AgentId,
    /// This agent's count of events before this one.
    pub seq: u64,
    /// The events this one came after: the version its position refers to.
    pub parents: Vec<Lv>,
    pub op: Op<T>,
}

/// One agent's consecutive events, each right after the last: the first
/// has `parents`, every other has the one before it.
#[derive(Clone, Debug)]
pub(crate) struct Run<T> {
    pub(crate) agent: AgentId,
    pub(crate) seq: u64,
    pub(crate) start: Lv,
    pub(crate) parents: Vec<Lv>,
    pub(crate) op: RunOp<T>,
    /// The first event's Lamport time; each after it is one more.
    pub(crate) lamport: u64,
    /// The container the run edits (#69): the event that made it. `None`
    /// is the root that suits the op: the root text, or the root map.
    pub(crate) target: Option<Lv>,
}

#[derive(Clone, Debug)]
pub(crate) enum RunOp<T> {
    /// Item `k` goes in at `pos + k`: typing forward.
    Insert { pos: usize, items: Vec<T> },
    /// `len` items each removed at `pos`: deleting forward.
    Delete { pos: usize, len: usize },
    /// Deletes `target..target + len` undone, in order: undoing a run of
    /// deletes.
    Undelete { target: Lv, len: usize },
    /// One move: moves don't run together.
    Move { pos: usize, len: usize, to: usize },
    /// One mark: marks don't run together either.
    Mark { pos: usize, level: u8 },
    /// One undo of a move, or of an undo of one.
    Undo { target: Lv },
    /// One event beside the text.
    Aside(Aside),
    /// One write to a map (#70): `key` set to `value`.
    Set { key: String, value: Value },
    /// One write to a map: `key` removed.
    Remove { key: String },
    /// Value `k` goes in at `pos + k` of a list (#82): typing forward, as
    /// an insert's items do.
    Values { pos: usize, values: Vec<Value> },
    /// `len` events that aren't a container's own, in its
    /// [`container_log`](OpLog::container_log): only their numbers matter.
    Foreign { len: usize },
}

impl<T> Run<T> {
    pub(crate) fn len(&self) -> usize {
        match &self.op {
            RunOp::Insert { items, .. } => items.len(),
            RunOp::Values { values, .. } => values.len(),
            RunOp::Delete { len, .. } | RunOp::Undelete { len, .. } => *len,
            RunOp::Move { .. }
            | RunOp::Mark { .. }
            | RunOp::Undo { .. }
            | RunOp::Aside(_)
            | RunOp::Set { .. }
            | RunOp::Remove { .. } => 1,
            RunOp::Foreign { len } => *len,
        }
    }

    pub(crate) fn end(&self) -> Lv {
        self.start + self.len()
    }
}

/// Every event a replica knows, in a graph.
#[derive(Clone, Debug)]
pub struct OpLog<T> {
    pub(crate) agents: Vec<String>,
    by_name: HashMap<String, AgentId>,
    pub(crate) next_seq: Vec<u64>,
    /// In local-version order, covering every event.
    pub(crate) runs: Vec<Run<T>>,
    /// Per agent, by the seq each stretch starts at: where in this log the
    /// agent's events are, as `(first local version, how many)`.
    pub(crate) spans: Vec<BTreeMap<u64, (Lv, usize)>>,
    /// The events nothing else came after: the version of everything.
    frontier: Vec<Lv>,
    /// Per agent, the seqs where a step ends (#14): the events from just
    /// after one end to the next are one step, undone as one. An agent's
    /// events after its last end are an open step.
    pub(crate) step_ends: Vec<BTreeSet<u64>>,
    /// Per agent, the actions of its steps (#84), by the seq each ends at:
    /// what the app says each was, set when the step is made, never
    /// changed.
    pub(crate) step_names: Vec<BTreeMap<u64, Action>>,
    /// Per agent, the action its open step takes when it ends: this
    /// replica's, never sent until then.
    naming: Vec<Option<Action>>,
    /// Per agent, the user it writes for (#84), once known: the first one
    /// held, never changed.
    pub(crate) users: Vec<Option<String>>,
    /// Per agent, how deep in [`begin_group`](Self::begin_group)s it is
    /// here: this replica's, never sent.
    depth: Vec<u32>,
    /// Where pasted characters came from (#36), in pieces: the paste's
    /// inserts `first..first + len` came from inserts `source..source +
    /// len`, which lie in one run. A paste is an insert in every other
    /// way: this is lineage, which the merge never reads.
    pub(crate) lineage: BTreeMap<Lv, (Lv, usize)>,
}

impl<T> Default for OpLog<T> {
    fn default() -> Self {
        OpLog {
            agents: Vec::new(),
            by_name: HashMap::new(),
            next_seq: Vec::new(),
            runs: Vec::new(),
            spans: Vec::new(),
            frontier: Vec::new(),
            step_ends: Vec::new(),
            step_names: Vec::new(),
            naming: Vec::new(),
            users: Vec::new(),
            depth: Vec::new(),
            lineage: BTreeMap::new(),
        }
    }
}

impl<T: Clone> OpLog<T> {
    pub fn new() -> Self {
        Self::default()
    }

    /// The agent with this name, added if new.
    pub fn agent(&mut self, name: &str) -> AgentId {
        if let Some(&id) = self.by_name.get(name) {
            return id;
        }
        let id = AgentId(self.agents.len() as u32);
        self.agents.push(name.to_string());
        self.by_name.insert(name.to_string(), id);
        self.next_seq.push(0);
        self.spans.push(BTreeMap::new());
        self.step_ends.push(BTreeSet::new());
        self.step_names.push(BTreeMap::new());
        self.naming.push(None);
        self.users.push(None);
        self.depth.push(0);
        id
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
    pub(crate) fn items(&self, first: Lv, len: usize) -> Option<&[T]> {
        let run = self.run_of(first);
        let k = first - run.start;
        match &run.op {
            RunOp::Insert { items, .. } => items.get(k..k + len),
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

    /// The operation of event `lv` in whichever text it edits: its
    /// container's, if it has one (#69). A map's write is
    /// [`Op::Elsewhere`]: see [`write`](Self::write).
    pub(crate) fn op_raw(&self, lv: Lv) -> Op<T> {
        let run = self.run_of(lv);
        let k = lv - run.start;
        match &run.op {
            RunOp::Insert { pos, items } => Op::Insert {
                pos: pos + k,
                item: items[k].clone(),
            },
            RunOp::Delete { pos, .. } => Op::Delete { pos: *pos },
            RunOp::Undelete { target, .. } => Op::Undelete { target: target + k },
            &RunOp::Move { pos, len, to } => Op::Move { pos, len, to },
            &RunOp::Mark { pos, level } => Op::Mark { pos, level },
            &RunOp::Undo { target } => Op::Undo { target },
            RunOp::Aside(a) => Op::Aside(a.clone()),
            RunOp::Set { .. } | RunOp::Remove { .. } | RunOp::Values { .. } | RunOp::Foreign { .. } => {
                Op::Elsewhere
            }
        }
    }

    /// The container event `lv` edits (#69): `None` for a root.
    pub fn target(&self, lv: Lv) -> Option<Lv> {
        self.run_of(lv).target
    }

    /// Map write `lv` (#70): its map (`None`: the root map), its key, and
    /// the value set (`None`: removed). `None` if `lv` isn't a map's write.
    pub fn write(&self, lv: Lv) -> Option<(Option<Lv>, &str, Option<&Value>)> {
        let run = self.run_of(lv);
        match &run.op {
            RunOp::Set { key, value } => Some((run.target, key, Some(value))),
            RunOp::Remove { key } => Some((run.target, key, None)),
            _ => None,
        }
    }

    /// Text container `text`'s own log (#69), to read it as the root text
    /// is read: its events are the root text's here, and every other event
    /// is [`Op::Elsewhere`], with the same numbers, parents, agents and
    /// Lamport times, so it merges and walks exactly as the root does.
    /// Read it, check it out, keep an [`Accountant`](crate::Accountant) of
    /// it; never add to it: add to this log with the `_in` functions.
    pub fn container_log(&self, text: Lv) -> OpLog<T> {
        assert_eq!(self.container_kind(text), Some(ContainerKind::Text), "{text} isn't a text container");
        let runs = self
            .runs
            .iter()
            .map(|run| {
                let (target, op) = if run.target == Some(text) {
                    (None, run.op.clone())
                } else {
                    (Some(text), RunOp::Foreign { len: run.len() })
                };
                Run {
                    agent: run.agent,
                    seq: run.seq,
                    start: run.start,
                    parents: run.parents.clone(),
                    op,
                    lamport: run.lamport,
                    target,
                }
            })
            .collect();
        let lineage = self
            .lineage
            .iter()
            .filter(|&(&first, _)| self.target(first) == Some(text))
            .map(|(&k, &v)| (k, v))
            .collect();
        OpLog {
            agents: self.agents.clone(),
            by_name: self.by_name.clone(),
            next_seq: self.next_seq.clone(),
            runs,
            spans: self.spans.clone(),
            frontier: self.frontier.clone(),
            step_ends: self.step_ends.clone(),
            step_names: self.step_names.clone(),
            naming: self.naming.clone(),
            users: self.users.clone(),
            depth: self.depth.clone(),
            lineage,
        }
    }

    /// The kind of container event `lv` made (#69), if it made one: a map
    /// write of a new container, or a list's insert of a new map (a tree's
    /// node, #71; not a copy of one, which is a place of the same node).
    /// `None` for an event this log doesn't have.
    pub fn container_kind(&self, lv: Lv) -> Option<ContainerKind> {
        if lv >= self.len() {
            return None;
        }
        let run = self.run_of(lv);
        match &run.op {
            RunOp::Set { value: Value::New(kind), .. } => Some(*kind),
            RunOp::Values { values, .. } if self.source(lv).is_none() => match values[lv - run.start] {
                Value::New(kind) => Some(kind),
                _ => None,
            },
            _ => None,
        }
    }

    /// Whether `lv` made a tree's node (#71): a map, made by a list's
    /// insert.
    pub fn is_node(&self, lv: Lv) -> bool {
        self.container_kind(lv) == Some(ContainerKind::Map) && matches!(self.run_of(lv).op, RunOp::Values { .. })
    }

    /// Puts `items` in at `pos`, in a document at `parents`, as `agent`:
    /// one event per item, each after the last. Returns the version after.
    pub fn add_insert(
        &mut self,
        agent: AgentId,
        parents: &[Lv],
        pos: usize,
        items: impl IntoIterator<Item = T>,
    ) -> Vec<Lv> {
        self.insert_into(None, agent, parents, pos, items)
    }

    /// [`add_insert`](Self::add_insert), into text container `text` (#69):
    /// `pos` is in that text.
    pub fn add_insert_in(
        &mut self,
        text: Lv,
        agent: AgentId,
        parents: &[Lv],
        pos: usize,
        items: impl IntoIterator<Item = T>,
    ) -> Vec<Lv> {
        self.insert_into(Some(text), agent, parents, pos, items)
    }

    fn insert_into(
        &mut self,
        target: Option<Lv>,
        agent: AgentId,
        parents: &[Lv],
        pos: usize,
        items: impl IntoIterator<Item = T>,
    ) -> Vec<Lv> {
        let mut version = normalize(parents.to_vec());
        for (k, item) in items.into_iter().enumerate() {
            let seq = self.next_seq[agent.0 as usize];
            let lv = self.push_in(target, agent, seq, version, Op::Insert { pos: pos + k, item });
            version = vec![lv];
        }
        version
    }

    /// [`add_delete`](Self::add_delete), in text container `text` (#69).
    pub fn add_delete_in(&mut self, text: Lv, agent: AgentId, parents: &[Lv], range: Range<usize>) -> Vec<Lv> {
        self.delete_from(Some(text), agent, parents, range)
    }

    /// Sets `key` to `value` in map `map` (#70; `None`: the root map), in a
    /// document at `parents`, as `agent`. A [`Value::New`] makes a
    /// container, whose id is this event. Returns the version after: this
    /// event.
    pub fn add_set(&mut self, map: Option<Lv>, agent: AgentId, parents: &[Lv], key: &str, value: Value) -> Vec<Lv> {
        let op = RunOp::Set { key: key.to_string(), value };
        self.add_write(map, agent, parents, op)
    }

    /// Removes `key` from map `map` (#70; `None`: the root map).
    pub fn add_remove(&mut self, map: Option<Lv>, agent: AgentId, parents: &[Lv], key: &str) -> Vec<Lv> {
        let op = RunOp::Remove { key: key.to_string() };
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
        assert_eq!(self.container_kind(list), Some(ContainerKind::List), "{list} isn't a list");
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
        self.push_run(Some(list), agent, seq, normalize(parents.to_vec()), RunOp::Values { pos, values });
        vec![lv + n - 1]
    }

    /// Removes the items in `range` of list `list` (#82): one event per
    /// item.
    pub fn add_list_delete(&mut self, list: Lv, agent: AgentId, parents: &[Lv], range: Range<usize>) -> Vec<Lv> {
        assert_eq!(self.container_kind(list), Some(ContainerKind::List), "{list} isn't a list");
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
                assert!(s < self.len() && self.target(s) == Some(list), "a paste's source {s} isn't in list {list}");
                self.list_value(s).expect("a list's insert").clone()
            })
            .collect();
        let first = self.len();
        let version = self.add_list_insert(list, agent, parents, pos, values);
        for (k, &s) in sources.iter().enumerate() {
            self.note_source(first + k, s);
        }
        version
    }

    /// The value list insert `lv` put in, if it's one.
    pub fn list_value(&self, lv: Lv) -> Option<&Value> {
        let run = self.run_of(lv);
        match &run.op {
            RunOp::Values { values, .. } => Some(&values[lv - run.start]),
            _ => None,
        }
    }

    /// List `list`'s own log (#82), as [`container_log`](Self::container_log)
    /// gives a text's: its inserts are inserts of values, and every other
    /// event is [`Op::Elsewhere`], with the same numbers, parents, agents
    /// and Lamport times.
    pub fn list_log(&self, list: Lv) -> OpLog<Value> {
        assert_eq!(self.container_kind(list), Some(ContainerKind::List), "{list} isn't a list");
        let runs = self.runs.iter().map(|run| Self::list_run(list, run)).collect();
        let lineage = self
            .lineage
            .iter()
            .filter(|&(&first, _)| self.target(first) == Some(list))
            .map(|(&k, &v)| (k, v))
            .collect();
        OpLog {
            agents: self.agents.clone(),
            by_name: self.by_name.clone(),
            next_seq: self.next_seq.clone(),
            runs,
            spans: self.spans.clone(),
            frontier: self.frontier.clone(),
            step_ends: self.step_ends.clone(),
            step_names: self.step_names.clone(),
            naming: self.naming.clone(),
            users: self.users.clone(),
            depth: self.depth.clone(),
            lineage,
        }
    }

    /// Brings `into`, list `list`'s own log as [`list_log`](Self::list_log)
    /// made it (or an empty log), up to this one, projecting only the runs
    /// it hasn't: its last again, as it may have grown since. What a merge
    /// reads is kept whole; the steps (#14, #84), which it doesn't, aren't
    /// copied.
    pub(crate) fn project_list(&self, list: Lv, into: &mut OpLog<Value>) {
        let from = into.runs.len().saturating_sub(1);
        into.runs.truncate(from);
        let start = self.runs.get(from).map_or(self.len(), |r| r.start);
        into.runs.extend(self.runs[from..].iter().map(|run| Self::list_run(list, run)));
        into.spans.resize_with(self.spans.len(), Default::default);
        for (a, spans) in self.spans.iter().enumerate() {
            // The stretch each agent had going at `start`, and every after:
            // an agent's events are numbered in the order of its seqs, so
            // this looks back only over what's new.
            let first = spans
                .iter()
                .rev()
                .find(|(_, (lv, _))| *lv < start)
                .map_or(0, |(&seq, _)| seq);
            for (&seq, &span) in spans.range(first..) {
                into.spans[a].insert(seq, span);
            }
        }
        for (&k, &v) in self.lineage.range(start..) {
            if self.target(k) == Some(list) {
                into.lineage.insert(k, v);
            }
        }
        into.agents.clone_from(&self.agents);
        into.by_name.clone_from(&self.by_name);
        into.next_seq.clone_from(&self.next_seq);
        into.frontier.clone_from(&self.frontier);
        into.naming.clone_from(&self.naming);
        into.users.clone_from(&self.users);
        into.depth.clone_from(&self.depth);
        into.step_ends.resize_with(self.step_ends.len(), Default::default);
        into.step_names.resize_with(self.step_names.len(), Default::default);
    }

    /// Run `run` as list `list`'s own log has it.
    fn list_run(list: Lv, run: &Run<T>) -> Run<Value> {
        let own = |op: RunOp<Value>| (None, op);
        let (target, op) = match &run.op {
            _ if run.target != Some(list) => (Some(list), RunOp::Foreign { len: run.len() }),
            RunOp::Values { pos, values } => own(RunOp::Insert {
                pos: *pos,
                items: values.clone(),
            }),
            &RunOp::Delete { pos, len } => own(RunOp::Delete { pos, len }),
            &RunOp::Undelete { target, len } => own(RunOp::Undelete { target, len }),
            &RunOp::Undo { target } => own(RunOp::Undo { target }),
            _ => unreachable!("a list holds value inserts, deletes and undeletes"),
        };
        Run {
            agent: run.agent,
            seq: run.seq,
            start: run.start,
            parents: run.parents.clone(),
            op,
            lamport: run.lamport,
            target,
        }
    }

    fn add_write(&mut self, map: Option<Lv>, agent: AgentId, parents: &[Lv], op: RunOp<T>) -> Vec<Lv> {
        let lv = self.len();
        if let Some(m) = map {
            assert!(
                m < lv && self.container_kind(m) == Some(ContainerKind::Map),
                "a write to {m}, which isn't a map"
            );
        }
        if let RunOp::Set { value: Value::Ref(r), .. } = &op {
            assert!(*r < lv, "a value names an earlier event");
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
    pub fn add_paste(&mut self, agent: AgentId, parents: &[Lv], pos: usize, sources: &[Lv]) -> Vec<Lv> {
        let items: Vec<T> = sources
            .iter()
            .map(|&s| {
                assert!(
                    s < self.len() && matches!(self.run_of(s).op, RunOp::Insert { .. }),
                    "a paste's source {s} isn't an insert"
                );
                self.item(s)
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
        let version = self.add_insert(agent, parents, pos, items);
        for (k, &s) in sources.iter().enumerate() {
            self.note_source(first + k, s);
        }
        version
    }

    /// The item insert `lv` put in, in whichever text.
    pub(crate) fn item(&self, lv: Lv) -> T {
        match self.op_raw(lv) {
            Op::Insert { item, .. } => item,
            _ => unreachable!("event {lv} isn't an insert"),
        }
    }

    /// Removes the items in `range`, in a document at `parents`, as `agent`:
    /// one event per item. Returns the version after.
    pub fn add_delete(&mut self, agent: AgentId, parents: &[Lv], range: Range<usize>) -> Vec<Lv> {
        self.delete_from(None, agent, parents, range)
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
    /// each, in order. A delete is undone by an undelete; a move, or an
    /// undo of one (a redo), by an undo (#30). Each must be an event
    /// `parents` includes. Returns the version after.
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
            let op = match self.raw_kind(target) {
                Kind::Delete => Op::Undelete { target },
                Kind::Move | Kind::Undo => Op::Undo { target },
                kind => panic!("event {target} is a {kind:?}: nothing to undo"),
            };
            let seq = self.next_seq[agent.0 as usize];
            let lv = self.push(agent, seq, version, op);
            version = vec![lv];
        }
        version
    }

    /// Adds a range (#32) from item `start` to item `end`, both included,
    /// tagged `tag`, in a document at `parents`, as `agent`. Its items are
    /// named by who they are (their inserts), not where, so it follows them
    /// through any edit, move or merge. Returns the version after; the range
    /// is the event that made it, the version's only entry.
    pub fn add_range(
        &mut self,
        agent: AgentId,
        parents: &[Lv],
        start: Lv,
        end: Lv,
        tag: &str,
    ) -> Vec<Lv> {
        let seq = self.next_seq[agent.0 as usize];
        let op = Op::Aside(Aside::RangeAdd {
            start,
            end,
            tag: tag.to_string(),
        });
        vec![self.push(agent, seq, normalize(parents.to_vec()), op)]
    }

    /// Sets range `range`'s tag, or removes it (`None`), in a document at
    /// `parents`, as `agent`. Returns the version after.
    pub fn set_range(
        &mut self,
        agent: AgentId,
        parents: &[Lv],
        range: Lv,
        tag: Option<&str>,
    ) -> Vec<Lv> {
        let seq = self.next_seq[agent.0 as usize];
        let op = Op::Aside(Aside::RangeSet {
            range,
            tag: tag.map(str::to_string),
        });
        vec![self.push(agent, seq, normalize(parents.to_vec()), op)]
    }

    /// Pins comment or range `link` to items `start` to `end` instead, both
    /// included, in a document at `parents`, as `agent` (#85): what an
    /// editor writes when it's asked where something pinned to moved text
    /// goes, in the move's step. Returns the version after.
    pub fn add_repin(&mut self, agent: AgentId, parents: &[Lv], link: Lv, start: Lv, end: Lv) -> Vec<Lv> {
        self.add_aside(agent, parents, Aside::Repin { link, start, end })
    }

    /// Adds a comment (#33) on items `start` to `end`, both included, in a
    /// document at `parents`, as `agent`. Returns the version after: its
    /// only entry is the comment.
    pub fn add_comment(&mut self, agent: AgentId, parents: &[Lv], start: Lv, end: Lv) -> Vec<Lv> {
        self.add_aside(agent, parents, Aside::CommentAdd { start, end })
    }

    /// Events `range`, in pieces that each lie in one run: each piece's
    /// first event, its length, and its run.
    pub(crate) fn run_pieces(&self, range: Range<Lv>) -> impl Iterator<Item = (Lv, usize, &Run<T>)> {
        let mut lv = range.start;
        std::iter::from_fn(move || {
            (lv < range.end).then(|| {
                let run = self.run_of(lv);
                let end = run.end().min(range.end);
                let piece = (lv, end - lv, run);
                lv = end;
                piece
            })
        })
    }

    /// Sets comment `comment`'s state, in a document at `parents`.
    pub fn set_comment(
        &mut self,
        agent: AgentId,
        parents: &[Lv],
        comment: Lv,
        state: CommentState,
    ) -> Vec<Lv> {
        self.add_aside(agent, parents, Aside::CommentSet { comment, state })
    }

    /// Types `text` into comment `comment`'s body at `pos` (in the body as
    /// `parents` has it): one event a character, each after the last.
    pub fn add_body_insert(
        &mut self,
        agent: AgentId,
        parents: &[Lv],
        comment: Lv,
        pos: usize,
        text: &str,
    ) -> Vec<Lv> {
        let mut v = normalize(parents.to_vec());
        for (k, item) in text.chars().enumerate() {
            let pos = pos + k;
            v = self.add_aside(agent, &v, Aside::BodyInsert { comment, pos, item });
        }
        v
    }

    /// Deletes `range` from comment `comment`'s body (as `parents` has it).
    pub fn add_body_delete(
        &mut self,
        agent: AgentId,
        parents: &[Lv],
        comment: Lv,
        range: Range<usize>,
    ) -> Vec<Lv> {
        let mut v = normalize(parents.to_vec());
        for _ in range.clone() {
            let pos = range.start;
            v = self.add_aside(agent, &v, Aside::BodyDelete { comment, pos });
        }
        v
    }

    fn add_aside(&mut self, agent: AgentId, parents: &[Lv], aside: Aside) -> Vec<Lv> {
        let seq = self.next_seq[agent.0 as usize];
        vec![self.push(agent, seq, normalize(parents.to_vec()), Op::Aside(aside))]
    }

    /// Comment `comment`'s body at `version`: its body's events, as a log
    /// of their own, checked out. Each body event's parents there are the
    /// latest body events it came after. It costs the history since the
    /// comment was made.
    pub fn comment_body(&self, comment: Lv, version: &[Lv]) -> String {
        let holds = self.closure(version);
        let mut body: OpLog<char> = OpLog::new();
        // Each event's place in the body's history: its body event, or the
        // latest ones it came after.
        let mut at: HashMap<Lv, Vec<Lv>> = HashMap::new();
        for lv in (comment..self.len()).filter(|&lv| holds[lv]) {
            let mut before: Vec<Lv> = Vec::new();
            for p in self.parents(lv).filter(|&p| p >= comment) {
                before.extend(at.get(&p).into_iter().flatten().copied());
            }
            let before = body.union(&before, &[]);
            let event = self.event(lv);
            let agent = || self.agent_name(event.agent).to_string();
            let mine = match event.op {
                Op::Aside(Aside::BodyInsert {
                    comment: c,
                    pos,
                    item,
                }) if c == comment => {
                    let a = body.agent(&agent());
                    Some(body.add_insert(a, &before, pos, [item]))
                }
                Op::Aside(Aside::BodyDelete { comment: c, pos }) if c == comment => {
                    let a = body.agent(&agent());
                    Some(body.add_delete(a, &before, pos..pos + 1))
                }
                _ => None,
            };
            at.insert(lv, mine.unwrap_or(before));
        }
        let mut end: Vec<Lv> = Vec::new();
        for &v in version.iter().filter(|&&v| v >= comment) {
            end.extend(at.get(&v).into_iter().flatten().copied());
        }
        let end = body.union(&end, &[]);
        body.checkout(&end).into_iter().collect()
    }

    /// Moves the items in `range` to `to` (a position in the document as
    /// it is, outside `range`), in a document at `parents`, as `agent`,
    /// keeping their identities. Returns the version after.
    ///
    /// **Research, off the path to shipping (#68).** Range moves with
    /// identity under concurrency are an open problem, and every known
    /// divergence lives here (#61). A move to ship is a delete, an insert
    /// a paste ([`add_paste`](Self::add_paste)) of what it deleted, in one step: what
    /// `mamre-text` does. This stays so older histories read, and for the
    /// research (their tests: `--features range-moves`).
    pub fn add_move(
        &mut self,
        agent: AgentId,
        parents: &[Lv],
        range: Range<usize>,
        to: usize,
    ) -> Vec<Lv> {
        assert!(
            to <= range.start || to >= range.end,
            "can't move {range:?} into itself, to {to}"
        );
        let seq = self.next_seq[agent.0 as usize];
        let op = Op::Move {
            pos: range.start,
            len: range.len(),
            to,
        };
        vec![self.push(agent, seq, normalize(parents.to_vec()), op)]
    }

    /// Marks the item at `pos` as starting a section at `level` (0 to
    /// unmark), in a document at `parents`, as `agent`. Returns the version
    /// after.
    pub fn add_mark(&mut self, agent: AgentId, parents: &[Lv], pos: usize, level: u8) -> Vec<Lv> {
        let seq = self.next_seq[agent.0 as usize];
        let op = Op::Mark { pos, level };
        vec![self.push(agent, seq, normalize(parents.to_vec()), op)]
    }

    /// Adds an event made elsewhere: `agent`'s event number `seq`, after
    /// `parents`. Returns its local version. For logs decoded or synced from
    /// outside; local edits go through `add_insert` and `add_delete`.
    pub fn add_event(&mut self, agent: AgentId, seq: u64, parents: &[Lv], op: Op<T>) -> Lv {
        self.push(agent, seq, normalize(parents.to_vec()), op)
    }

    /// Starts a group (#14): `agent`'s events from here to the matching
    /// [`end_group`](Self::end_group) are one step, undone as one. Groups
    /// nest; only the outermost counts. Anything `agent` did since its last
    /// step ended is a step of its own, ended here.
    pub fn begin_group(&mut self, agent: AgentId) {
        let a = agent.index();
        if self.depth[a] == 0 {
            self.end_step(agent);
        }
        self.depth[a] += 1;
    }

    /// Ends a group [`begin_group`](Self::begin_group) started: at the
    /// outermost, `agent`'s events since are one step. Groups never span
    /// writers: each agent's are its own.
    pub fn end_group(&mut self, agent: AgentId) {
        let a = agent.index();
        assert!(self.depth[a] > 0, "an end_group without a begin_group");
        self.depth[a] -= 1;
        if self.depth[a] == 0 {
            self.end_step(agent);
        }
    }

    /// Says what `agent`'s open step is (#84): the step its events from
    /// its last step end on make, which takes the action when it ends (at
    /// the end of a group, say). A step that ends with no events in it
    /// takes none. Saying it again before it ends replaces it; once it's
    /// ended, it never changes.
    pub fn name_step(&mut self, agent: AgentId, action: Action) {
        self.naming[agent.index()] = Some(action);
    }

    /// Every writer's whole steps (#84), in this log's order of their last
    /// events: who made each, its seqs, and its action if it has one. What
    /// a history view lists ("Zach: Add highlight").
    pub fn step_history(&self) -> Vec<(AgentId, Range<u64>, Option<&Action>)> {
        let mut out: Vec<(Lv, AgentId, Range<u64>, Option<&Action>)> = Vec::new();
        for a in 0..self.agents.len() {
            let agent = AgentId(a as u32);
            for seqs in self.steps(agent) {
                let last = self.find(agent, seqs.end - 1).expect("a step ends at an event");
                let action = self.step_name(agent, seqs.end - 1);
                out.push((last, agent, seqs, action));
            }
        }
        out.sort_by_key(|&(last, ..)| last);
        out.into_iter().map(|(_, a, s, n)| (a, s, n)).collect()
    }

    /// The action of `agent`'s step that ends at seq `end`, if it has one.
    pub fn step_name(&self, agent: AgentId, end: u64) -> Option<&Action> {
        self.step_names[agent.index()].get(&end)
    }

    /// Says `agent` writes for `user` (#84), if nothing's said so yet:
    /// whether this is what's held now. The first one held stays, here
    /// and wherever this log's events go.
    pub fn set_user(&mut self, agent: AgentId, user: &str) -> bool {
        let held = self.users[agent.index()].get_or_insert_with(|| user.to_string());
        held == user
    }

    /// The user `agent` writes for, if known (#84).
    pub fn user(&self, agent: AgentId) -> Option<&str> {
        self.users[agent.index()].as_deref()
    }

    /// Whether `agent` is inside a group here.
    pub fn in_group(&self, agent: AgentId) -> bool {
        self.depth[agent.index()] > 0
    }

    /// Ends `agent`'s open step at its latest event, if it has one.
    pub(crate) fn end_step(&mut self, agent: AgentId) {
        let a = agent.index();
        let Some(last) = self.next_seq[a].checked_sub(1) else {
            return;
        };
        let name = self.naming[a].take();
        if self.step_ends[a].last().is_none_or(|&e| e < last) {
            self.step_ends[a].insert(last);
            if let Some(name) = name {
                self.step_names[a].insert(last, name);
            }
        }
    }

    /// `agent`'s whole steps, in order, as ranges of its seqs.
    pub fn steps(&self, agent: AgentId) -> Vec<Range<u64>> {
        let mut out = Vec::new();
        let mut start = 0;
        for &end in &self.step_ends[agent.index()] {
            out.push(start..end + 1);
            start = end + 1;
        }
        out
    }

    /// The events of `agent`'s seqs `seqs`, in order.
    pub fn events_of(&self, agent: AgentId, seqs: Range<u64>) -> Vec<Lv> {
        seqs.map(|s| self.find(agent, s).expect("an event this log has"))
            .collect()
    }

    /// The history a step at a time (#14): the versions after each step,
    /// in this log's order, each holding only whole steps. Where the
    /// events of a step need part of another (it saw that one half done),
    /// the timeline waits until that one is whole too. Open steps never
    /// show.
    pub fn timeline(&self) -> Vec<Vec<Lv>> {
        let n = self.len();
        // Where each event's step ends, if it has.
        let mut ends_at: Vec<Option<Lv>> = vec![None; n];
        for (a, ends) in self.step_ends.iter().enumerate() {
            let agent = AgentId(a as u32);
            let mut start = 0;
            for &end in ends {
                let end_lv = self.find(agent, end).expect("a step ends at an event");
                for s in start..=end {
                    ends_at[self.find(agent, s).expect("an event")] = Some(end_lv);
                }
                start = end + 1;
            }
        }
        let mut by_end: BTreeMap<Lv, Vec<Lv>> = BTreeMap::new();
        for (lv, e) in ends_at.iter().enumerate() {
            if let Some(e) = e {
                by_end.entry(*e).or_default().push(lv);
            }
        }
        let mut children: Vec<Vec<Lv>> = vec![Vec::new(); n];
        for lv in 0..n {
            for p in self.parents(lv) {
                children[p].push(lv);
            }
        }
        let mut inside = vec![false; n];
        // Parents of events inside that aren't.
        let mut missing = 0usize;
        let mut out: Vec<Vec<Lv>> = Vec::new();
        for (_, step) in by_end {
            for &x in &step {
                inside[x] = true;
                missing += self.parents(x).filter(|&p| !inside[p]).count();
                missing -= children[x].iter().filter(|&&c| inside[c]).count();
            }
            if missing == 0 {
                let version: Vec<Lv> = (0..n)
                    .filter(|&x| inside[x] && !children[x].iter().any(|&c| inside[c]))
                    .collect();
                if out.last() != Some(&version) {
                    out.push(version);
                }
            }
        }
        out
    }

    /// Adds every event `other` knows and this log doesn't, in `other`'s
    /// order (so parents first). Returns how many were new.
    pub fn pull(&mut self, other: &OpLog<T>) -> usize {
        let mut added = 0;
        for lv in 0..other.len() {
            if self.local(other, lv).is_some() {
                continue;
            }
            let run = other.run_of(lv);
            let seq = run.seq + (lv - run.start) as u64;
            let agent = self.agent(other.agent_name(run.agent));
            let parents: Vec<Lv> = other
                .parents(lv)
                .map(|p| {
                    self.local(other, p)
                        .expect("parents arrive before children")
                })
                .collect();
            let target = run
                .target
                .map(|c| self.local(other, c).expect("a container arrives before its edits"));
            let write = match &run.op {
                RunOp::Set { key, value } => Some(RunOp::Set {
                    key: key.clone(),
                    value: value.clone().map(|r| {
                        self.local(other, r).expect("what a value names arrives before it")
                    }),
                }),
                RunOp::Remove { key } => Some(RunOp::Remove { key: key.clone() }),
                RunOp::Values { pos, values } => {
                    let value = values[lv - run.start].clone().map(|r| {
                        self.local(other, r).expect("what a value names arrives before it")
                    });
                    Some(RunOp::Values {
                        pos: pos + (lv - run.start),
                        values: vec![value],
                    })
                }
                _ => None,
            };
            if let Some(op) = write {
                let new = self.push_run(target, agent, seq, normalize(parents), op);
                if let Some(s) = other.source(lv) {
                    let s = self.local(other, s).expect("a paste's source arrives before it");
                    self.note_source(new, s);
                }
                added += 1;
                continue;
            }
            let op = match other.op_raw(lv) {
                Op::Undelete { target } => Op::Undelete {
                    target: self
                        .local(other, target)
                        .expect("an undelete's target arrives before it"),
                },
                Op::Undo { target } => Op::Undo {
                    target: self
                        .local(other, target)
                        .expect("an undo's target arrives before it"),
                },
                Op::Aside(a) => Op::Aside(a.map(|lv| {
                    self.local(other, lv)
                        .expect("what an aside names arrives before it")
                })),
                op => op,
            };
            let new = self.push_in(target, agent, seq, parents, op);
            if let Some(s) = other.source(lv) {
                let s = self.local(other, s).expect("a paste's source arrives before it");
                self.note_source(new, s);
            }
            added += 1;
        }
        for (a, ends) in other.step_ends.iter().enumerate() {
            let agent = self.agent(&other.agents[a]);
            let have = self.next_seq[agent.index()];
            self.step_ends[agent.index()].extend(ends.iter().copied().filter(|&s| s < have));
            for (&end, name) in other.step_names[a].range(..have) {
                self.step_names[agent.index()].entry(end).or_insert_with(|| name.clone());
            }
            if let Some(user) = &other.users[a]
                && have > 0
            {
                self.set_user(agent, user);
            }
        }
        added
    }

    /// `other`'s `version`, in this log's numbering; `None` if this log is
    /// missing any of it.
    pub fn translate(&self, other: &OpLog<T>, version: &[Lv]) -> Option<Vec<Lv>> {
        let lvs = version
            .iter()
            .map(|&lv| self.local(other, lv))
            .collect::<Option<Vec<_>>>()?;
        Some(normalize(lvs))
    }

    /// This log's number for `other`'s event `lv`.
    fn local(&self, other: &OpLog<T>, lv: Lv) -> Option<Lv> {
        let run = other.run_of(lv);
        let seq = run.seq + (lv - run.start) as u64;
        let agent = *self.by_name.get(other.agent_name(run.agent))?;
        self.find(agent, seq)
    }

    fn push(&mut self, agent: AgentId, seq: u64, parents: Vec<Lv>, op: Op<T>) -> Lv {
        self.push_in(None, agent, seq, parents, op)
    }

    /// Adds one event editing `target` (#69; `None`: the root text). An
    /// undo's target is its delete's or move's container, whatever
    /// `target` says.
    fn push_in(&mut self, target: Option<Lv>, agent: AgentId, seq: u64, parents: Vec<Lv>, op: Op<T>) -> Lv {
        let target = match op {
            Op::Undelete { target: t } | Op::Undo { target: t } if t < self.len() => self.target(t),
            _ => target,
        };
        if let Some(c) = target {
            match self.container_kind(c) {
                Some(ContainerKind::Text) => assert!(
                    matches!(op, Op::Insert { .. } | Op::Delete { .. } | Op::Undelete { .. }),
                    "only inserts, deletes and undeletes edit a text container so far"
                ),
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
                target < lv && matches!(self.run_of(target).op, RunOp::Delete { .. }),
                "an undelete undoes an earlier delete"
            );
        }
        if let Op::Undo { target } = op {
            assert!(
                target < lv
                    && matches!(
                        self.run_of(target).op,
                        RunOp::Move { .. } | RunOp::Undo { .. }
                    ),
                "an undo undoes an earlier move, or an undo of one"
            );
        }
        match &op {
            Op::Aside(Aside::RangeAdd { start, end, .. }) => assert!(
                [start, end]
                    .iter()
                    .all(|&&i| i < lv && matches!(self.run_of(i).op, RunOp::Insert { .. })),
                "a range's ends are earlier inserts"
            ),
            Op::Aside(Aside::RangeSet { range, .. }) => assert!(
                *range < lv
                    && matches!(self.run_of(*range).op, RunOp::Aside(Aside::RangeAdd { .. })),
                "a range set sets an earlier range"
            ),
            Op::Aside(Aside::CommentAdd { start, end }) => assert!(
                [start, end]
                    .iter()
                    .all(|&&i| i < lv && matches!(self.run_of(i).op, RunOp::Insert { .. })),
                "a comment's ends are earlier inserts"
            ),
            Op::Aside(Aside::Repin { link, start, end }) => assert!(
                *link < lv
                    && matches!(
                        self.run_of(*link).op,
                        RunOp::Aside(Aside::CommentAdd { .. } | Aside::RangeAdd { .. })
                    )
                    && [start, end]
                        .iter()
                        .all(|&&i| i < lv && matches!(self.run_of(i).op, RunOp::Insert { .. })),
                "a re-pin pins an earlier comment or range to earlier inserts"
            ),
            Op::Aside(a) if a.comment().is_some() => {
                let c = a.comment().unwrap();
                assert!(
                    c < lv && matches!(self.run_of(c).op, RunOp::Aside(Aside::CommentAdd { .. })),
                    "a comment's events follow its adding"
                );
            }
            _ => {}
        }
        let next = &mut self.next_seq[agent.0 as usize];
        *next = (*next).max(seq + 1);
        // A frontier entry is a parent of this event or still a frontier
        // entry: it has nothing after it, so it can't be a deeper ancestor.
        self.frontier.retain(|f| !parents.contains(f));
        self.frontier.push(lv);
        self.frontier.sort_unstable();

        // Carry on the last run if this is its agent's next event, right
        // after it, doing the same thing one item on.
        let extends = self.runs.last().is_some_and(|run| {
            run.agent == agent
                && run.target == target
                && run.seq + run.len() as u64 == seq
                && parents == [lv - 1]
                && match (&run.op, &op) {
                    (RunOp::Insert { pos: p, items }, Op::Insert { pos, .. }) => {
                        *pos == p + items.len()
                    }
                    (RunOp::Delete { pos: p, .. }, Op::Delete { pos }) => pos == p,
                    (RunOp::Undelete { target: t, len }, Op::Undelete { target }) => {
                        *target == t + len
                    }
                    _ => false,
                }
        });
        if extends {
            let run = self.runs.last_mut().expect("checked above");
            match (&mut run.op, op) {
                (RunOp::Insert { items, .. }, Op::Insert { item, .. }) => items.push(item),
                (RunOp::Delete { len, .. }, Op::Delete { .. })
                | (RunOp::Undelete { len, .. }, Op::Undelete { .. }) => *len += 1,
                _ => unreachable!("checked above"),
            }
            let span = self.spans[agent.0 as usize]
                .get_mut(&run.seq)
                .expect("a run's agent has a span for it");
            span.1 += 1;
        } else {
            let lamport = self.lamport_after(&parents);
            self.runs.push(Run {
                agent,
                seq,
                start: lv,
                parents,
                lamport,
                target,
                op: match op {
                    Op::Insert { pos, item } => RunOp::Insert {
                        pos,
                        items: vec![item],
                    },
                    Op::Delete { pos } => RunOp::Delete { pos, len: 1 },
                    Op::Undelete { target } => RunOp::Undelete { target, len: 1 },
                    Op::Move { pos, len, to } => RunOp::Move { pos, len, to },
                    Op::Mark { pos, level } => RunOp::Mark { pos, level },
                    Op::Undo { target } => RunOp::Undo { target },
                    Op::Aside(a) => RunOp::Aside(a),
                    Op::Elsewhere => panic!("an event elsewhere is added where it's made"),
                },
            });
            self.spans[agent.0 as usize].insert(seq, (lv, 1));
        }
        lv
    }
}

impl<T> OpLog<T> {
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
        op: RunOp<T>,
    ) -> Lv {
        let lv = self.len();
        let len = match &op {
            RunOp::Insert { items, .. } => items.len(),
            RunOp::Values { values, .. } => values.len(),
            RunOp::Delete { len, .. } | RunOp::Foreign { len } => *len,
            RunOp::Move { .. } | RunOp::Mark { .. } | RunOp::Set { .. } | RunOp::Remove { .. } => 1,
            RunOp::Undelete { .. } | RunOp::Undo { .. } => {
                unreachable!("undos go one at a time")
            }
            RunOp::Aside(_) => 1,
        };
        debug_assert!(len > 0 && parents.iter().all(|&p| p < lv));
        debug_assert!(self.find(agent, seq).is_none(), "new events");
        let next = &mut self.next_seq[agent.index()];
        *next = (*next).max(seq + len as u64);
        self.frontier.retain(|f| !parents.contains(f));
        self.frontier.push(lv + len - 1);
        self.frontier.sort_unstable();
        let extends = self.runs.last().is_some_and(|run| {
            run.agent == agent
                && run.target == target
                && run.seq + run.len() as u64 == seq
                && parents == [lv - 1]
                && match (&run.op, &op) {
                    (RunOp::Insert { pos: p, items }, RunOp::Insert { pos, .. }) => {
                        *pos == p + items.len()
                    }
                    (RunOp::Delete { pos: p, .. }, RunOp::Delete { pos, .. }) => pos == p,
                    (RunOp::Values { pos: p, values }, RunOp::Values { pos, .. }) => *pos == p + values.len(),
                    _ => false,
                }
        });
        if extends {
            let run = self.runs.last_mut().expect("checked above");
            match (&mut run.op, op) {
                (RunOp::Insert { items, .. }, RunOp::Insert { items: more, .. }) => {
                    items.extend(more)
                }
                (RunOp::Delete { len: l, .. }, RunOp::Delete { .. }) => *l += len,
                (RunOp::Values { values, .. }, RunOp::Values { values: more, .. }) => values.extend(more),
                _ => unreachable!("checked above"),
            }
            let span = self.spans[agent.index()]
                .get_mut(&run.seq)
                .expect("a run's agent has a span for it");
            span.1 += len;
        } else {
            let lamport = self.lamport_after(&parents);
            self.runs.push(Run {
                agent,
                seq,
                start: lv,
                parents,
                op,
                lamport,
                target,
            });
            self.spans[agent.index()].insert(seq, (lv, len));
        }
        lv
    }

    /// Where pasted insert `lv` came from (#36): the insert it copies.
    /// `None` for anything else, typed text included.
    pub fn source(&self, lv: Lv) -> Option<Lv> {
        let (&first, &(source, len)) = self.lineage.range(..=lv).next_back()?;
        (lv < first + len).then(|| source + (lv - first))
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
            .filter_map(|(&first, &(source, len))| {
                let from = first.max(range.start);
                let to = (first + len).min(range.end);
                (from < to).then(|| (from, source + (from - first), to - from))
            })
            .collect()
    }

    /// Notes that new insert `lv` (the log's last) copies insert `source`,
    /// extending the last piece of lineage if it can: a piece's sources
    /// are all before its first event, and in one run.
    pub(crate) fn note_source(&mut self, lv: Lv, source: Lv) {
        debug_assert!(source < lv && matches!(self.run_of(source).op, RunOp::Insert { .. } | RunOp::Values { .. }));
        if let Some((&first, &(from, len))) = self.lineage.iter().next_back()
            && first + len == lv
            && from + len == source
            && source < first
            && self.run_index(from) == self.run_index(source)
        {
            self.lineage.insert(first, (from, len + 1));
            return;
        }
        self.lineage.insert(lv, (source, 1));
    }

    /// The agent with this name, if this log has one.
    pub fn agent_by_name(&self, name: &str) -> Option<AgentId> {
        self.by_name.get(name).copied()
    }

    pub fn agent_name(&self, agent: AgentId) -> &str {
        &self.agents[agent.0 as usize]
    }

    /// How many events this log knows.
    pub fn len(&self) -> usize {
        self.runs.last().map_or(0, Run::end)
    }

    pub fn is_empty(&self) -> bool {
        self.runs.is_empty()
    }

    /// How many runs the events are stored as.
    pub fn runs(&self) -> usize {
        self.runs.len()
    }

    /// The version holding every event this log knows.
    pub fn version(&self) -> &[Lv] {
        &self.frontier
    }

    pub(crate) fn run_of(&self, lv: Lv) -> &Run<T> {
        &self.runs[self.run_index(lv)]
    }

    pub(crate) fn run_index(&self, lv: Lv) -> usize {
        let i = self.runs.partition_point(|r| r.start <= lv) - 1;
        debug_assert!(lv < self.runs[i].end(), "event {lv} isn't in the log");
        i
    }

    /// Sorted events as spans, each inside one run.
    pub(crate) fn spans_of(&self, events: &[Lv]) -> Vec<Range<Lv>> {
        let mut spans: Vec<Range<Lv>> = Vec::new();
        let mut end = 0;
        for &lv in events {
            match spans.last_mut() {
                Some(span) if span.end == lv && lv < end => span.end += 1,
                _ => {
                    end = self.run_of(lv).end();
                    spans.push(lv..lv + 1);
                }
            }
        }
        spans
    }

    /// Everything `version` includes, as spans, each inside one run. A run
    /// is included up to some event, so this costs what the runs do, not
    /// the events.
    pub(crate) fn closure_spans(&self, version: &[Lv]) -> Vec<Range<Lv>> {
        // How far into each run is included.
        let mut upto = vec![0; self.runs.len()];
        let mut stack: Vec<Lv> = version.to_vec();
        while let Some(lv) = stack.pop() {
            let r = self.run_index(lv);
            let run = &self.runs[r];
            let want = lv - run.start + 1;
            if want <= upto[r] {
                continue;
            }
            if upto[r] == 0 {
                stack.extend(&run.parents);
            }
            upto[r] = want;
        }
        self.runs
            .iter()
            .zip(upto)
            .filter(|&(_, n)| n > 0)
            .map(|(run, n)| run.start..run.start + n)
            .collect()
    }

    /// This log's number for the event `agent` numbered `seq`.
    pub(crate) fn find(&self, agent: AgentId, seq: u64) -> Option<Lv> {
        let (&first, &(lv, len)) = self.spans[agent.0 as usize].range(..=seq).next_back()?;
        let k = (seq - first) as usize;
        (k < len).then_some(lv + k)
    }

    /// Event `lv`'s parents.
    pub(crate) fn parents(&self, lv: Lv) -> impl Iterator<Item = Lv> + '_ {
        let run = self.run_of(lv);
        let (first, previous) = if lv == run.start {
            (&run.parents[..], None)
        } else {
            (&[][..], Some(lv - 1))
        };
        first.iter().copied().chain(previous)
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
            Kind::Set | Kind::Remove => Kind::Elsewhere,
            kind => kind,
        }
    }

    /// What kind of event `lv` is, in whichever container.
    pub(crate) fn raw_kind(&self, lv: Lv) -> Kind {
        match self.run_of(lv).op {
            RunOp::Insert { .. } => Kind::Insert,
            RunOp::Delete { .. } => Kind::Delete,
            RunOp::Undelete { .. } => Kind::Undelete,
            RunOp::Move { .. } => Kind::Move,
            RunOp::Mark { .. } => Kind::Mark,
            RunOp::Undo { .. } => Kind::Undo,
            RunOp::Aside(_) => Kind::Aside,
            RunOp::Set { .. } => Kind::Set,
            RunOp::Remove { .. } => Kind::Remove,
            RunOp::Values { .. } => Kind::Values,
            RunOp::Foreign { .. } => Kind::Elsewhere,
        }
    }

    /// What undo `lv` undoes: a move, or an undo of one.
    pub(crate) fn undone(&self, lv: Lv) -> Lv {
        match self.run_of(lv).op {
            RunOp::Undo { target } => target,
            _ => panic!("event {lv} isn't an undo"),
        }
    }

    /// The move at the end of undo `lv`'s chain of targets.
    pub(crate) fn undone_move(&self, mut lv: Lv) -> Lv {
        while self.kind(lv) == Kind::Undo {
            lv = self.undone(lv);
        }
        lv
    }

    /// What an undo-like event needs replayed with it, so the merge knows
    /// what it brings back: an undelete's delete, an undo's move.
    pub(crate) fn needs_replayed(&self, lv: Lv) -> Option<Lv> {
        match self.kind(lv) {
            Kind::Undelete => Some(self.undeleted(lv)),
            Kind::Undo => Some(self.undone_move(lv)),
            _ => None,
        }
    }

    /// The delete undelete `lv` undoes.
    pub(crate) fn undeleted(&self, lv: Lv) -> Lv {
        let run = self.run_of(lv);
        match run.op {
            RunOp::Undelete { target, .. } => target + (lv - run.start),
            _ => panic!("event {lv} isn't an undelete"),
        }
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
            if let Some(d) = self.needs_replayed(lv) {
                earliest_needed = Some(earliest_needed.map_or(d, |e| e.min(d)));
            }
            for p in self.parents(lv) {
                reach(&mut queue, &mut one_sided, p, side);
            }
        }
    }

    /// Whether every event in `events` (in order, parents first) includes
    /// every event in `base`. Each event's share of `base` is what its
    /// parents include, so one pass in order settles it.
    fn all_include(&self, events: &[Lv], base: &[Lv]) -> bool {
        if base.is_empty() {
            return true;
        }
        let words = base.len().div_ceil(64);
        let full: Vec<u64> = (0..words)
            .map(|w| {
                let bits = (base.len() - w * 64).min(64);
                if bits == 64 {
                    u64::MAX
                } else {
                    (1 << bits) - 1
                }
            })
            .collect();
        let index: HashMap<Lv, usize> = base.iter().enumerate().map(|(i, &lv)| (lv, i)).collect();
        let mut includes: HashMap<Lv, Vec<u64>> = HashMap::new();
        for &lv in events {
            let mut set = vec![0u64; words];
            for p in self.parents(lv) {
                // Every parent of a visited event was reached when it was
                // visited: it's still queued, so in the base, or visited too.
                if let Some(&i) = index.get(&p) {
                    set[i / 64] |= 1 << (i % 64);
                } else {
                    for (s, t) in set.iter_mut().zip(&includes[&p]) {
                        *s |= t;
                    }
                }
            }
            if set != full {
                return false;
            }
            includes.insert(lv, set);
        }
        true
    }

    /// What's in `a` but not `b`, and in `b` but not `a`, latest first.
    ///
    /// Walks back from both at once, latest event first, marking which side
    /// reached each, and stops once everything still to visit was reached
    /// by both: so it costs what the two differ by, not the whole history.
    pub(crate) fn diff(&self, a: &[Lv], b: &[Lv]) -> (Vec<Lv>, Vec<Lv>) {
        const A: u8 = 1;
        const B: u8 = 2;
        let mut queue: BinaryHeap<(Lv, u8)> = a
            .iter()
            .map(|&lv| (lv, A))
            .chain(b.iter().map(|&lv| (lv, B)))
            .collect();
        // How many queued entries one side alone reached.
        let mut one_sided = queue.len();
        let (mut only_a, mut only_b) = (Vec::new(), Vec::new());
        while one_sided > 0 {
            let (lv, mut side) = queue.pop().expect("one-sided entries are queued");
            if side != A | B {
                one_sided -= 1;
            }
            while let Some(&(next, more)) = queue.peek()
                && next == lv
            {
                queue.pop();
                if more != A | B {
                    one_sided -= 1;
                }
                side |= more;
            }
            match side {
                A => only_a.push(lv),
                B => only_b.push(lv),
                _ => {}
            }
            for p in self.parents(lv) {
                if side != A | B {
                    one_sided += 1;
                }
                queue.push((p, side));
            }
        }
        (only_a, only_b)
    }

    /// Every event in `version` and before it, as a set by local version.
    pub(crate) fn closure(&self, version: &[Lv]) -> Vec<bool> {
        let mut seen = vec![false; self.len()];
        let mut stack: Vec<Lv> = version.to_vec();
        while let Some(lv) = stack.pop() {
            // Down its run, each event the only parent of the next, to the
            // start or to what's already seen.
            let run = self.run_of(lv);
            let mut x = lv;
            while !seen[x] {
                seen[x] = true;
                if x == run.start {
                    stack.extend(&run.parents);
                    break;
                }
                x -= 1;
            }
        }
        seen
    }

    /// Event `lv`'s Lamport time: one more than its latest parent's. What
    /// decides which moves are active (see `reference.rs`): a time every
    /// replica gives an event alike. Kept as events are added.
    pub(crate) fn lamport(&self, lv: Lv) -> u64 {
        let run = self.run_of(lv);
        run.lamport + (lv - run.start) as u64
    }

    /// The Lamport time of an event after `parents`.
    fn lamport_after(&self, parents: &[Lv]) -> u64 {
        parents.iter().map(|&p| self.lamport(p)).max().unwrap_or(0) + 1
    }

    /// Whether `version` includes event `lv`.
    pub fn contains(&self, version: &[Lv], lv: Lv) -> bool {
        self.closure(version)[lv]
    }

    /// Both versions together, as a frontier: only entries no other entry
    /// already includes.
    pub fn union(&self, a: &[Lv], b: &[Lv]) -> Vec<Lv> {
        let all = normalize(a.iter().chain(b).copied().collect());
        if all.len() < 2 {
            return all;
        }
        // An entry another includes is before that one: in what all the
        // entries' parents include, as nothing includes itself. One walk
        // back from all the parents at once finds them, latest first, a run
        // at a time; as events come after their parents, it stops below the
        // earliest entry.
        let mut dropped = vec![false; all.len()];
        let mut next: BinaryHeap<Lv> = all.iter().flat_map(|&lv| self.parents(lv)).collect();
        let mut seen: HashSet<Lv> = HashSet::new();
        while let Some(x) = next.pop() {
            if x < all[0] {
                break;
            }
            // Latest first, so the first time a run is reached is from
            // its latest event reached at all.
            let run = self.run_of(x);
            if !seen.insert(run.start) {
                continue;
            }
            let (i, j) = (
                all.partition_point(|&e| e < run.start),
                all.partition_point(|&e| e <= x),
            );
            dropped[i..j].fill(true);
            next.extend(&run.parents);
        }
        all.into_iter()
            .zip(dropped)
            .filter_map(|(lv, gone)| (!gone).then_some(lv))
            .collect()
    }

    /// How an event's inserts are ordered against concurrent ones at the
    /// same place: by agent name, then sequence number.
    /// When event `lv` was made, comparably on every replica that has it:
    /// its Lamport time, then its writer's name and seq, the order
    /// concurrent writes are decided by. Later events have larger stamps;
    /// concurrent ones, some order every replica agrees on.
    pub fn stamp(&self, lv: Lv) -> (u64, (&str, u64)) {
        (self.lamport(lv), self.order_key(lv))
    }

    pub(crate) fn order_key(&self, lv: Lv) -> (&str, u64) {
        let run = self.run_of(lv);
        (
            &self.agents[run.agent.0 as usize],
            run.seq + (lv - run.start) as u64,
        )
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
            v = log.add_insert(alice, &v, i, [c]);
        }
        v = log.add_delete(alice, &v, 0..6);
        assert_eq!(log.len(), 17);
        assert_eq!(log.runs(), 2, "one run of typing, one of deleting");
        assert_eq!(log.event(4).op, Op::Insert { pos: 4, item: 'o' });
        assert_eq!(log.event(4).parents, [3]);
        assert_eq!(log.event(11).parents, [10]);
        assert_eq!(log.event(12).op, Op::Delete { pos: 0 });
        assert_eq!(log.checkout(&v).into_iter().collect::<String>(), "world");
    }

    #[test]
    fn a_jump_or_another_agent_starts_a_run() {
        let mut log: OpLog<char> = OpLog::new();
        let (alice, bob) = (log.agent("alice"), log.agent("bob"));
        let v = log.add_insert(alice, &[], 0, "abc".chars());
        let v = log.add_insert(alice, &v, 0, "x".chars()); // jumped back
        let v = log.add_insert(bob, &v, 4, "yz".chars());
        assert_eq!(log.runs(), 3);
        assert_eq!(log.checkout(&v).into_iter().collect::<String>(), "xabcyz");
    }

    #[test]
    fn pulling_keeps_runs() {
        let mut a: OpLog<char> = OpLog::new();
        let alice = a.agent("alice");
        let mut v = Vec::new();
        for (i, c) in "hello".chars().enumerate() {
            v = a.add_insert(alice, &v, i, [c]);
        }
        let mut b: OpLog<char> = OpLog::new();
        b.pull(&a);
        assert_eq!(b.runs(), 1);
        let v = b.translate(&a, &v).unwrap();
        assert_eq!(b.checkout(&v).into_iter().collect::<String>(), "hello");
    }
}

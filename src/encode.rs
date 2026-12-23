//! Chunks: a stretch of a log's history as bytes. One chunk is what a
//! save appends to a file, and what a replica sends another to sync, so a
//! chunk stands alone: it names its own agents, and refers to events before
//! it by agent and sequence number.
//!
//! ```text
//! chunk     = users, agents, runs, [containers], [steps]
//! users     = count, then each user's id (length, UTF-8), the app's own
//! agents    = count, then each name (length, UTF-8), and who it writes for:
//!             an index into users, plus one, or 0 if that isn't known (#84).
//!             The first said stays
//! runs      = count, then each run
//! run       = agent (index into agents)
//!             seq   (zigzag: this run's first seq minus where the agent's
//!                    last run in the chunk ended, or 0)
//!             parents (count, then each a ref)
//!             tag   (varint: the op's kind times 2, plus 1 if a target follows)
//!             target (only if the tag says so: which structure the run edits)
//!             op
//! op        = 0 insert:   pos, count, items (as a run: text is one UTF-8 string)
//!             1 delete:   pos, count          (each removes the item at pos)
//!             2 undo:     count, then each target, a ref: a delete
//!                         (undone for good) that its event saw (#9)
//!             4 mark:     pos, level       (one event)
//!             5 copy:     pos, count, then sources until their counts
//!                         add up to count, each a ref and a count: a
//!                         paste (#36), inserts at pos like op 0, of copies
//!                         of the source inserts' items. A source is the
//!                         ref's event and the next count - 1 of its
//!                         agent's (by seq), all earlier inserts. Pasted
//!                         item k copies the k-th source event: that's
//!                         its lineage, which the merge never reads.
//!                         A move (#68) is a delete and a copy of what
//!                         it deleted, in one step.
//!             7 set:      key (length, UTF-8), value (see `value.rs`):
//!                         one write to a map (#70), one event per run
//!             8 remove:   key: one write to a map
//!             9 values:   pos, count, then each value (see `value.rs`): a
//!                         list's inserts (#82), as op 0 is a text's;
//!                         only with a list target. A new map among them
//!                         (tag 9, kind 1) is a tree's node (#71), made by
//!                         its insert; no other new container
//!             10 tree:    flags, [node], [parent], key: a tree's move
//!                         (#115), one event per run. Flags: 1 if it moves
//!                         a node the tree has (a ref; else it makes one),
//!                         plus 2 times where to: 0 the root, 1 under
//!                         another node (a ref), 2 the trash. The key, its
//!                         place among its siblings, is its digits' count,
//!                         then each
//!             11 nothing: an event that changes nothing: the step of an
//!                         undo that found nothing left to change
//!             12 backspace: pos, count: the first removes the item at pos,
//!                         each next the one before the last
//!             (other kinds are reserved for other kinds of event)
//! containers = only if a run has a target (#69): count, then each the
//!             event that made the container, as a table ref
//! table ref = varint v: v even, the chunk's (v / 2)-th event, counting
//!             from its first; v odd, agent v / 2 (into agents), then its
//!             seq
//! steps     = only if the chunk carries a step's end (#14): labels, then
//!             how many agents have ends here, then for each: agent, count,
//!             then each end in order. The ends are those of the agent's
//!             events in the chunk, and the one just before them (a step
//!             left open by the last save, closed since). An agent's events
//!             after its last end are an open step
//! labels    = count, then each (length, UTF-8): what the app put on steps
//! end       = varint: the end's seq, less the last end's here (less 0 for
//!             the first), times 2, plus 1 if a note follows
//! note      = flags (byte): 1 it undid a step, or 2 redid one; plus 4 if it
//!             names the steps before; 8 a label; 16 an action. Then what
//!             there is, in that order:
//!             the step undone or redone, a step ref;
//!             the steps before, count, then each a step ref: the person's
//!             latest when it was made (see `steps.rs`). Not named: the one
//!             before by the same agent, if there is one;
//!             the label, an index into labels, then the steps before with
//!             that label, as above;
//!             the action (#84), what the app says it was: a code (length,
//!             UTF-8), flags (byte: 1 text, 2 data), then each there is
//!             after its length. currens never reads it
//! step ref  = an agent, then the seq of the step's last event, less this
//!             end's (zigzag)
//! target    = varint, never 0: an index into the chunk's container table,
//!             plus one (#69). With no target, a run edits the document's
//!             root that suits its op: the root text (ops 0–5), or the root
//!             map (7, 8). So text costs nothing for this. A target is an
//!             earlier event that made a container (a set of a new one),
//!             which the run's first event saw; a text container takes
//!             inserts, deletes and undos of its own deletes, a map sets and
//!             removes, a list (#82) values (op 9), deletes, undos of its
//!             own deletes, and copies of its own values (op 5: a move is a
//!             delete and a copy). (Versions before #69 refused any target,
//!             and before #82 any list.)
//! ref       = varint v:
//!             v even: an event in this chunk, v / 2 events before this
//!                     run's first
//!             v odd:  an event from before: agent v / 2 (into agents),
//!                     then its seq
//! ```
//!
//! Every number is a LEB128 varint. A run's events after the first each
//! have the one before as their only parent, inserts move one position
//! along, deletes stay put: the same runs the log keeps.
//!
//! Decoding checks everything before adding anything: every reference
//! names an event this log has or the chunk brings, earlier than the event
//! referring to it; an undo's target is a delete. Events the log already
//! has are skipped, so a chunk can be applied twice. Checking that
//! an event's position fits its document is left to the walk (adversarial
//! peers are M4's later work).

use std::collections::{BTreeMap, BTreeSet};
use std::ops::Range;

use crate::items::{Element, Held};
use crate::codec::{
    Codec, DecodeError, get_str, get_usize, get_varint, put_str, put_usize, put_varint,
};

use crate::oplog::Log;
use crate::chunk::Had;
use crate::fast::{FastMap, FastSet};
use crate::steps::{StepId, StepKind, StepNote};
use crate::oplog::{AgentId, Kind, Lv, Op, OpLog, RunOp, normalize};
use crate::key::Key;
use crate::trees::TreeParent;
use crate::value::{ContainerKind, Value};

const INSERT: u64 = 0;
const DELETE: u64 = 1;
const UNDO: u64 = 2;
const MARK: u64 = 4;
const COPY: u64 = 5;
const SET: u64 = 7;
const REMOVE: u64 = 8;
const VALUES: u64 = 9;
const TREE: u64 = 10;
const NOTHING: u64 = 11;
const BACKSPACE: u64 = 12;

// Encoding and decoding mirror each other, step by step:
//
// | step                    | writes              | reads               |
// |-------------------------|---------------------|---------------------|
// | the whole chunk         | `encode_events`     | `parse_chunk`       |
// | users and agents        | `put_agents`        | `get_names`         |
// | one run                 | `Writer::put_run`   | `get_run`           |
// | a run's seq             | `Seqs::put`         | `Seqs::get`         |
// | one reference           | `Writer::put_ref`   | `get_ref`           |
// | one run's op, by kind   | `Writer::put_op`    | `get_op`            |
// | the target              | `Writer::put_tag`   | `get_target`        |
// | the steps               | `put_steps`         | `get_steps`         |
//
// `decode_chunk` then checks the parsed runs against this log
// (`Planner`) before it adds anything (`apply`).

/// A reference to an event, as read: in this chunk, or from before it.
#[derive(Clone, Copy)]
pub(crate) enum Ref {
    Back(usize),
    Before { agent: usize, seq: u64 },
}

enum RawOp<T: Element> {
    Insert { pos: usize, items: Vec<T> },
    Delete { pos: usize, len: usize, back: bool },
    Undo { targets: Vec<Ref> },
    Mark { pos: usize, level: u8 },
    /// Sources as (the first, how many of its agent's from there).
    Copy { pos: usize, len: usize, sources: Vec<(Ref, usize)> },
    Set { key: String, value: RawValue },
    Remove { key: String },
    Values { pos: usize, values: Vec<RawValue> },
    /// A tree's move (#115): its node (`None`: a new one), its parent, and
    /// its key's digits.
    Tree { node: Option<Ref>, parent: RawParent, key: Vec<u64> },
    Nothing,
}

/// A tree move's parent, as read.
enum RawParent {
    Root,
    Node(Ref),
    Trash,
}

/// A value as read: a reference not yet resolved.
pub(crate) enum RawValue<R = Ref> {
    Value(Value),
    Ref(R),
}

struct RawRun<T: Element> {
    agent: usize,
    seq: u64,
    parents: Vec<Ref>,
    /// The container it edits, as an index into the chunk's table.
    target: Option<usize>,
    op: RawOp<T>,
}

impl<T: Element> RawRun<T> {
    fn len(&self) -> usize {
        match &self.op {
            RawOp::Insert { items, .. } => items.len(),
            RawOp::Values { values, .. } => values.len(),
            RawOp::Delete { len, .. } | RawOp::Copy { len, .. } => *len,
            RawOp::Undo { targets } => targets.len(),
            RawOp::Mark { .. }
            | RawOp::Set { .. }
            | RawOp::Remove { .. }
            | RawOp::Nothing
            | RawOp::Tree { .. } => 1,
        }
    }
}

/// The events a chunk carries: spans of the log (sorted, apart, none
/// empty), and where each starts in the chunk's own order.
struct Spans {
    spans: Vec<Range<Lv>>,
    offsets: Vec<usize>,
}

impl Spans {
    fn new(spans: &[Range<Lv>], log_len: usize) -> Self {
        let spans: Vec<Range<Lv>> = spans.iter().filter(|s| !s.is_empty()).cloned().collect();
        assert!(
            spans.windows(2).all(|w| w[0].end <= w[1].start)
                && spans.last().is_none_or(|s| s.end <= log_len),
            "spans {spans:?} aren't sorted, apart and in the log"
        );
        let offsets = spans
            .iter()
            .scan(0, |n, s| {
                let at = *n;
                *n += s.len();
                Some(at)
            })
            .collect();
        Spans { spans, offsets }
    }

    /// Where `lv` is in the chunk, if the chunk carries it.
    fn index(&self, lv: Lv) -> Option<usize> {
        let k = self.spans.partition_point(|s| s.end <= lv);
        self.spans
            .get(k)
            .filter(|s| s.start <= lv)
            .map(|s| self.offsets[k] + lv - s.start)
    }
}

/// A stretch of one of the log's runs that a chunk carries: the run's
/// index, and the events.
type Piece = (usize, Range<Lv>);

/// The agents a chunk names, in the order it names them.
#[derive(Default)]
struct AgentTable {
    agents: Vec<AgentId>,
    index: FastMap<AgentId, usize>,
    /// How many of each agent's events what the chunk refers to outside
    /// it takes.
    follows: FastMap<AgentId, u64>,
}

/// Who a chunk names: its agents, and the user each writes for, if known.
#[derive(Clone, Debug, Default)]
pub(crate) struct Names {
    pub(crate) names: Vec<String>,
    pub(crate) users: Vec<Option<String>>,
}

/// A chunk of events in parts, for the label before its contents (see
/// `chunk.rs`).
pub(crate) struct Parts {
    /// The users and agents, written.
    pub(crate) names: Vec<u8>,
    /// Which of each agent's events there are.
    pub(crate) edits: Vec<Had>,
    /// How many of each agent's events must be there first, beside its own
    /// before those.
    pub(crate) follows: Vec<(usize, u64)>,
    /// All the rest: the runs, containers and steps.
    pub(crate) contents: Vec<u8>,
}

impl AgentTable {
    /// `agent`'s index in the table, adding it if it's new.
    fn name(&mut self, agent: AgentId) -> usize {
        *self.index.entry(agent).or_insert_with(|| {
            self.agents.push(agent);
            self.agents.len() - 1
        })
    }
}

/// The containers a chunk's runs edit (#69), in order of first mention:
/// each named by the event that made it.
#[derive(Default)]
struct ContainerTable {
    containers: Vec<Lv>,
    index: FastMap<Lv, usize>,
}

impl ContainerTable {
    fn name(&mut self, c: Lv) -> usize {
        *self.index.entry(c).or_insert_with(|| {
            self.containers.push(c);
            self.containers.len() - 1
        })
    }
}

/// Each agent's seq where its last run so far in the chunk ended (0 before
/// its first): a run's seq is written as its difference from that.
#[derive(Default)]
struct Seqs(FastMap<usize, u64>);

impl Seqs {
    fn expected(&self, agent: usize) -> u64 {
        self.0.get(&agent).copied().unwrap_or(0)
    }

    fn put(&self, out: &mut Vec<u8>, agent: usize, seq: u64) {
        (seq as i64 - self.expected(agent) as i64).encode(out);
    }

    fn get(&self, input: &mut &[u8], agent: usize) -> Result<u64, DecodeError> {
        let delta = i64::decode(input)?;
        (self.expected(agent) as i64)
            .checked_add(delta)
            .and_then(|s| u64::try_from(s).ok())
            .ok_or(DecodeError::Overflow)
    }

    /// Notes that `agent`'s run ended just before `end`.
    fn ran(&mut self, agent: usize, end: u64) {
        self.0.insert(agent, end);
    }
}

impl<T: Element + Codec> OpLog<T> {









    /// Adds the events of a chunk (one [`encode_chunk`](Self::encode_chunk)
    /// wrote) that this log doesn't have yet. Returns how many were new.
    ///
    /// Everything is checked first: if the chunk is malformed, or refers
    /// to events this log doesn't have, nothing is added.
    pub fn decode_chunk(&mut self, mut bytes: &[u8]) -> Result<usize, DecodeError> {
        let names = get_names(&mut bytes)?;
        self.decode_contents(&names, bytes)
    }

    /// [`decode_chunk`](Self::decode_chunk), what comes after its names.
    pub(crate) fn decode_contents(&mut self, names: &Names, contents: &[u8]) -> Result<usize, DecodeError> {
        let Names { names, users } = names;
        let Parsed { runs, table, labels, steps } = parse_contents::<T>(contents, names.len())?;
        let mut planner = Planner::new(self.view(), names, table);
        let mut planned = Vec::new();
        for run in runs {
            planned.extend(planner.plan_run(run)?);
        }
        // A step ends at an event this log has, or the chunk brings.
        for (agent, ends) in &steps {
            if ends.iter().any(|e| e.end >= planner.next_seq[*agent]) {
                return Err(DecodeError::Invalid("a step end past the agent's events"));
            }
        }
        let next = planner.next;
        let added = next - self.len();
        self.apply(names, planned);
        debug_assert_eq!(self.len(), next, "planned numbering");
        // Who each writes for first: it says whose steps they are.
        for (name, user) in names.iter().zip(users) {
            if let Some(user) = user {
                let id = self.agent(name);
                self.set_user(id, user);
            }
        }
        for (agent, ends) in steps {
            for RawStep { end, kind, before, label, action } in ends {
                let mut here = |(a, end): (usize, u64)| StepId { agent: self.agent(&names[a]), end };
                let step = here((agent, end));
                let kind = match kind {
                    RawKind::Edit => StepKind::Edit,
                    RawKind::Undo(of) => StepKind::Undo(here(of)),
                    RawKind::Redo(of) => StepKind::Redo(here(of)),
                };
                let before = before.map(|b| b.into_iter().map(&mut here).collect());
                let label = label.map(|(l, b)| (l, b.into_iter().map(&mut here).collect()));
                let label = label.map(|(l, b)| (self.steps.label_id(&labels[l]), b));
                // Set when the step was made, never changed: the first wins.
                if self.add_step(step, StepNote { kind, before, label })
                    && let Some(action) = action
                {
                    self.step_names[step.agent.index()].insert(end, action);
                }
            }
        }
        Ok(added)
    }

    /// Adds a chunk's planned runs, everything checked.
    fn apply(&mut self, names: &[String], planned: Vec<PlannedRun<T>>) {
        let ids: Vec<AgentId> = names.iter().map(|n| self.agent(n)).collect();
        for PlannedRun {
            agent,
            seq,
            parents,
            target,
            op,
        } in planned
        {
            match op {
                PlannedOp::Run(op) => {
                    self.push_run(target, ids[agent], seq, normalize(parents), op);
                }
                PlannedOp::Values { pos, values } => {
                    let list = target.expect("values are a list's");
                    self.push_list_run(list, ids[agent], seq, normalize(parents), RunOp::Insert { pos, items: values });
                }
                PlannedOp::Undos(ops) => {
                    let mut parents = parents;
                    for (k, op) in ops.into_iter().enumerate() {
                        let lv = self.add_event(ids[agent], seq + k as u64, &parents, op);
                        parents = vec![lv];
                    }
                }
                PlannedOp::Copy { pos, sources } => {
                    // The sources are earlier, so here by now.
                    let list = target.filter(|&c| self.view().container_kind(c) == Some(ContainerKind::List));
                    let first = if let Some(list) = list {
                        let items = sources
                            .iter()
                            .map(|&s| self.view().list_value(s).expect("a list's insert").clone())
                            .collect();
                        self.push_list_run(list, ids[agent], seq, normalize(parents), RunOp::Insert { pos, items })
                    } else {
                        let items = sources.iter().map(|&s| self.view().item(s)).collect();
                        self.push_run(target, ids[agent], seq, normalize(parents), RunOp::Insert { pos, items })
                    };
                    for (k, s) in sources.into_iter().enumerate() {
                        self.note_source(first + k, s);
                    }
                }
            }
        }
    }
}

impl<'a, T: Element + Codec> Log<'a, T> {
    /// Appends the events in `events` (in this log's order) as a chunk.
    /// Events before `events.start` are referred to by agent and sequence
    /// number, so whoever reads it needs to have them already.
    pub fn encode_chunk(&self, events: Range<Lv>, out: &mut Vec<u8>) {
        self.encode_events(&[events], out);
    }

    /// Appends the events in `spans` (sorted, apart, in this log's order)
    /// as one chunk: what a replica that has everything else is missing,
    /// say. Events outside the spans are referred to by agent and sequence
    /// number. For one span, the same bytes as
    /// [`encode_chunk`](Self::encode_chunk).
    pub fn encode_events(&self, spans: &[Range<Lv>], out: &mut Vec<u8>) {
        let parts = self.encode_parts(spans);
        out.extend_from_slice(&parts.names);
        out.extend_from_slice(&parts.contents);
    }

    /// [`encode_events`](Self::encode_events), in parts.
    pub(crate) fn encode_parts(&self, spans: &[Range<Lv>]) -> Parts {
        let spans = Spans::new(spans, self.len());
        let pieces = self.pieces(&spans);
        let mut agents = self.chunk_agents(&pieces, &spans);
        let mut steps = self.chunk_steps(&pieces);
        // As the chunk names their agents, not as this log numbers them:
        // the same events are the same bytes from any replica.
        steps.sort_by_key(|(agent, _)| agents.index[agent]);
        for (_, ends) in &steps {
            for &s in ends {
                self.for_steps_named(s, |b| {
                    agents.name(b.agent);
                });
            }
        }
        let mut containers = ContainerTable::default();
        for (r, _) in &pieces {
            if let Some(c) = self.run(*r).target {
                containers.name(c);
            }
        }
        let mut names = Vec::new();
        self.put_agents(&mut names, &agents.agents);
        let mut contents = Vec::new();
        let out = &mut contents;
        put_usize(out, pieces.len());
        let writer = Writer {
            log: self.view(),
            spans: &spans,
            agents: &agents,
            containers: &containers,
        };
        let mut seqs = Seqs::default();
        for piece in &pieces {
            writer.put_run(out, piece, &mut seqs);
        }
        // The container table, only if a run has a target: text alone is
        // what it was before containers.
        if !containers.containers.is_empty() {
            put_usize(out, containers.containers.len());
            for &c in &containers.containers {
                writer.put_table_ref(out, c);
            }
        }
        if !steps.is_empty() {
            self.put_steps(out, &steps, &agents);
        }
        // Each agent's events are in order, so its pieces join up unless
        // some between them were left out.
        let mut edits: Vec<Had> = Vec::new();
        for (r, range) in &pieces {
            let run = self.run(*r);
            let agent = agents.index[&run.agent];
            let from = run.seq + (range.start - run.start) as u64;
            let n = range.len() as u64;
            let ended = self.step_ends[run.agent.index()].contains(&(from + n - 1));
            match edits.iter_mut().rev().find(|e| e.0 == agent) {
                Some(e) if e.1 + e.2 == from => (e.2, e.3) = (e.2 + n, ended),
                _ => edits.push((agent, from, n, ended)),
            }
        }
        let first = |agent: usize| edits.iter().find(|e| e.0 == agent).map_or(0, |e| e.1);
        let follows = agents.agents.iter().enumerate().filter_map(|(i, a)| {
            let n = *agents.follows.get(a)?;
            (n > first(i)).then_some((i, n))
        });
        let follows = follows.collect();
        Parts { names, edits, follows, contents }
    }

    /// The step ends of the chunk's events (and the one just before each
    /// agent's first, a step left open by the last save), by agent, in
    /// order.
    fn chunk_steps(&self, pieces: &[Piece]) -> Vec<(AgentId, Vec<StepId>)> {
        let mut steps: BTreeMap<AgentId, BTreeSet<u64>> = BTreeMap::new();
        for (r, range) in pieces {
            let run = self.run(*r);
            let first = run.seq + (range.start - run.start) as u64;
            let last = first + range.len() as u64 - 1;
            let mut ends = self.step_ends[run.agent.index()].range(first.saturating_sub(1)..=last).peekable();
            if ends.peek().is_some() {
                steps.entry(run.agent).or_default().extend(ends);
            }
        }
        steps
            .into_iter()
            .map(|(agent, ends)| (agent, ends.into_iter().map(|end| StepId { agent, end }).collect()))
            .collect()
    }

    /// Calls `f` with each step that `s`'s note names.
    fn for_steps_named(&self, s: StepId, mut f: impl FnMut(StepId)) {
        let Some(note) = self.steps.note(s) else { return };
        if let StepKind::Undo(of) | StepKind::Redo(of) = note.kind {
            f(of);
        }
        note.before.iter().flatten().copied().for_each(&mut f);
        note.label.iter().flat_map(|(_, before)| before).copied().for_each(f);
    }

    /// Writes the steps' ends, with the labels they have. Mirrors
    /// [`get_steps`].
    fn put_steps(&self, out: &mut Vec<u8>, steps: &[(AgentId, Vec<StepId>)], agents: &AgentTable) {
        let mut labels: Vec<u32> = Vec::new();
        for (_, ends) in steps {
            for &s in ends {
                if let Some(l) = self.step_label_id(s)
                    && !labels.contains(&l)
                {
                    labels.push(l);
                }
            }
        }
        put_usize(out, labels.len());
        for &l in &labels {
            put_str(out, &self.steps.labels[l as usize]);
        }
        put_usize(out, steps.len());
        for (agent, ends) in steps {
            put_usize(out, agents.index[agent]);
            put_usize(out, ends.len());
            let mut last = 0;
            for &s in ends {
                let note = self.steps.note(s);
                let action = self.step_name(s.agent, s.end);
                let noted = note.is_some() || action.is_some();
                put_varint(out, (s.end - last) << 1 | u64::from(noted));
                last = s.end;
                if !noted {
                    continue;
                }
                let put_ref = |out: &mut Vec<u8>, b: StepId| {
                    put_usize(out, agents.index[&b.agent]);
                    (b.end as i64 - s.end as i64).encode(out);
                };
                let put_refs = |out: &mut Vec<u8>, before: &[StepId]| {
                    put_usize(out, before.len());
                    before.iter().for_each(|&b| put_ref(out, b));
                };
                let kind = note.map_or(StepKind::Edit, |n| n.kind);
                let before = note.and_then(|n| n.before.as_deref());
                let label = note.and_then(|n| n.label.as_ref());
                let mut flags = match kind {
                    StepKind::Edit => 0,
                    StepKind::Undo(_) => NOTE_UNDO,
                    StepKind::Redo(_) => NOTE_REDO,
                };
                flags |= if before.is_some() { NOTE_BEFORE } else { 0 };
                flags |= if label.is_some() { NOTE_LABEL } else { 0 };
                flags |= if action.is_some() { NOTE_ACTION } else { 0 };
                out.push(flags);
                if let StepKind::Undo(of) | StepKind::Redo(of) = kind {
                    put_ref(out, of);
                }
                if let Some(before) = before {
                    put_refs(out, before);
                }
                if let Some((l, before)) = label {
                    put_usize(out, labels.iter().position(|x| x == l).expect("listed"));
                    put_refs(out, before);
                }
                if let Some(action) = action {
                    action.encode(out);
                }
            }
        }
    }

    /// The stretches of runs in `spans`, in order.
    fn pieces(&self, spans: &Spans) -> Vec<Piece> {
        let mut pieces = Vec::new();
        for span in &spans.spans {
            let mut r = self.entry_index(span.start);
            while let Some(run) = self.run_get(r)
                && run.start < span.end
            {
                let range = run.start.max(span.start)..run.end().min(span.end);
                if matches!(run.op, RunOp::Insert { .. }) || matches!(run.list, Some(RunOp::Insert { .. })) {
                    pieces.extend(self.split_pasted(range).into_iter().map(|p| (r, p)));
                } else {
                    pieces.push((r, range));
                }
                r += 1;
            }
        }
        pieces
    }

    /// Inserts `range`, one run's, split where pastes start and end: each
    /// stretch all typed or all pasted, to be written as an insert or a
    /// copy. A pasted stretch's sources are all before its first event,
    /// since a chunk names them from there (a paste of what was pasted just
    /// before it, in the same run, starts a stretch of its own).
    fn split_pasted(&self, range: Range<Lv>) -> Vec<Range<Lv>> {
        let mut out = Vec::new();
        let mut at = range.start;
        for (first, source, len) in self.sources_in(range.clone()) {
            if first > at {
                out.push(at..first);
            }
            match out.last_mut() {
                // Pasted right after pasted, of what's before both: one copy.
                Some(last)
                    if last.end == first
                        && self.source(last.start).is_some()
                        && source + len <= last.start =>
                {
                    last.end = first + len
                }
                _ => out.push(first..first + len),
            }
            at = first + len;
        }
        if at < range.end {
            out.push(at..range.end);
        }
        out
    }

    /// The sources of pasted inserts `range`, as a chunk names them: each
    /// the first source event and how many of its agent's follow it by
    /// seq. Mirrors the decoder's reading of them in [`Planner::plan_op`].
    fn copy_sources(&self, range: Range<Lv>) -> Vec<(Lv, usize)> {
        let mut out: Vec<(Lv, usize)> = Vec::new();
        let mut end: Option<(AgentId, u64)> = None;
        for (_, source, len) in self.sources_in(range) {
            let run = self.run_of(source);
            let seq = run.seq + (source - run.start) as u64;
            match out.last_mut() {
                Some(last) if end == Some((run.agent, seq)) => last.1 += len,
                _ => out.push((source, len)),
            }
            end = Some((run.agent, seq + len as u64));
        }
        out
    }

    /// The agents a chunk names: those of its own events, and those of
    /// events it refers to from outside, in order of first mention.
    fn chunk_agents(&self, pieces: &[Piece], spans: &Spans) -> AgentTable {
        let mut agents = AgentTable::default();
        for (r, range) in pieces {
            let run = self.run(*r);
            agents.name(run.agent);
            let mut outside = |lv: Lv| {
                if spans.index(lv).is_none() {
                    let run = self.run_of(lv);
                    agents.name(run.agent);
                    let n = agents.follows.entry(run.agent).or_default();
                    *n = (*n).max(run.seq + (lv - run.start) as u64 + 1);
                }
            };
            for p in self.piece_parents(*r, range.start) {
                outside(p);
            }
            if let Some(c) = run.target {
                outside(c);
            }
            match *run.op {
                RunOp::Undelete { target, .. } => {
                    for t in target + (range.start - run.start)..target + (range.end - run.start) {
                        outside(t);
                    }
                }
                RunOp::Insert { .. } => {
                    for (source, _) in self.copy_sources(range.clone()) {
                        outside(source);
                    }
                }
                RunOp::List => match *run.list.expect("a list's run") {
                    RunOp::Insert { .. } => {
                        for (source, _) in self.copy_sources(range.clone()) {
                            outside(source);
                        }
                        for lv in range.clone() {
                            if let Some(Value::Ref(lv)) = self.list_value(lv) {
                                outside(*lv);
                            }
                        }
                    }
                    RunOp::Undelete { target, .. } => {
                        for t in target + (range.start - run.start)..target + (range.end - run.start) {
                            outside(t);
                        }
                    }
                    _ => {}
                },
                RunOp::Set { ref value, .. } => {
                    if let Value::Ref(lv) = **value {
                        outside(lv);
                    }
                }
                RunOp::Tree { node, ref at } => {
                    if let Some(n) = node {
                        outside(n);
                    }
                    if let TreeParent::Node(p) = at.0 {
                        outside(p);
                    }
                }
                _ => {}
            }
        }
        agents
    }

    /// Writes the users, then the agents: each name, and its user.
    pub(crate) fn put_agents(&self, out: &mut Vec<u8>, agents: &[AgentId]) {
        let mut users: Vec<&str> = Vec::new();
        for user in agents.iter().filter_map(|&a| self.user(a)) {
            if !users.contains(&user) {
                users.push(user);
            }
        }
        put_usize(out, users.len());
        for user in &users {
            put_str(out, user);
        }
        put_usize(out, agents.len());
        for &agent in agents {
            put_str(out, self.agent_name(agent));
            let user = self.user(agent).and_then(|u| users.iter().position(|x| *x == u));
            put_usize(out, user.map_or(0, |i| i + 1));
        }
    }

    /// The parents of event `first`, the first of a piece of run `r`.
    fn piece_parents(&self, r: usize, first: Lv) -> Vec<Lv> {
        let run = self.run(r);
        if first == run.start {
            run.parents.to_vec()
        } else {
            vec![first - 1]
        }
    }
}

/// Writes a chunk's runs: the log, the events the chunk carries, and the
/// agents it names.
struct Writer<'a, T: Element> {
    log: Log<'a, T>,
    spans: &'a Spans,
    agents: &'a AgentTable,
    containers: &'a ContainerTable,
}

impl<T: Element + Codec> Writer<'_, T> {
    /// Writes one piece: agent, seq, parents, then the op. Mirrors
    /// [`get_run`].
    fn put_run(&self, out: &mut Vec<u8>, (r, range): &Piece, seqs: &mut Seqs) {
        let run = self.log.run(*r);
        let k = range.start - run.start;
        let first = self
            .spans
            .index(range.start)
            .expect("a piece is in the chunk");
        let agent = self.agents.index[&run.agent];
        put_usize(out, agent);
        let seq = run.seq + k as u64;
        seqs.put(out, agent, seq);
        seqs.ran(agent, seq + range.len() as u64);
        let parents = self.log.piece_parents(*r, range.start);
        put_usize(out, parents.len());
        for p in parents {
            self.put_ref(out, p, first);
        }
        let target = run.target.map(|c| self.containers.index[&c]);
        if self.log.source(range.start).is_some() {
            let pos = match (run.list, run.op) {
                (Some(RunOp::Insert { pos, .. }), _) | (None, RunOp::Insert { pos, .. }) => *pos,
                _ => unreachable!("only inserts are pasted"),
            };
            self.put_copy(out, pos, k, range.clone(), first, target);
        } else if let Some(op) = run.list {
            self.put_list_op(out, op, k..k + range.len(), range.start, first, target);
        } else {
            self.put_op(out, run.op, k..k + range.len(), first, target);
        }
    }

    /// Writes a run's tag: its op's kind, and its target if it has one
    /// (an index into the chunk's container table, plus one). Mirrors
    /// [`get_op`].
    fn put_tag(&self, out: &mut Vec<u8>, kind: u64, target: Option<usize>) {
        match target {
            None => put_varint(out, kind << 1),
            Some(t) => {
                put_varint(out, (kind << 1) | 1);
                put_usize(out, t + 1);
            }
        }
    }

    /// Writes a container table entry: an event of the chunk by its place
    /// in it (`2k`), one from before by agent and seq (`2a + 1`, seq).
    /// Mirrors [`get_table`].
    fn put_table_ref(&self, out: &mut Vec<u8>, lv: Lv) {
        match self.spans.index(lv) {
            Some(at) => put_usize(out, at << 1),
            None => {
                let run = self.log.run_of(lv);
                put_usize(out, (self.agents.index[&run.agent] << 1) | 1);
                put_varint(out, run.seq + (lv - run.start) as u64);
            }
        }
    }

    /// Writes pasted inserts `range`, from `k` in their run: a copy.
    /// Mirrors the copy in [`get_op`].
    fn put_copy(
        &self,
        out: &mut Vec<u8>,
        pos: usize,
        k: usize,
        range: Range<Lv>,
        first: usize,
        target: Option<usize>,
    ) {
        self.put_tag(out, COPY, target);
        put_usize(out, pos + k);
        put_usize(out, range.len());
        for (source, len) in self.log.copy_sources(range) {
            self.put_ref(out, source, first);
            put_usize(out, len);
        }
    }

    /// Writes events `ks` of a list's run (#82), from event `lv` on: its
    /// value inserts, or as [`put_op`](Self::put_op) does, its deletes,
    /// undeletes and undos.
    fn put_list_op(&self, out: &mut Vec<u8>, op: &RunOp<usize>, ks: Range<usize>, lv: Lv, first: usize, target: Option<usize>) {
        match op {
            RunOp::Insert { pos, .. } => {
                self.put_tag(out, VALUES, target);
                put_usize(out, pos + ks.start);
                put_usize(out, ks.len());
                for lv in lv..lv + ks.len() {
                    let v = self.log.list_value(lv).expect("a list's insert");
                    put_value(out, v, |out, lv| self.put_ref(out, lv, first));
                }
            }
            op => self.put_op(out, op, ks, first, target),
        }
    }

    /// Writes events `ks` (counted from the run's first) of a run's op: its
    /// tag, then its fields. Mirrors [`get_op`].
    fn put_op(&self, out: &mut Vec<u8>, op: &RunOp<usize>, ks: Range<usize>, first: usize, target: Option<usize>) {
        match op {
            RunOp::Insert { pos, items } => {
                self.put_tag(out, INSERT, target);
                put_usize(out, pos + ks.start);
                put_usize(out, ks.len());
                T::encode_iter(self.log.ops.held.items(items + ks.start..items + ks.end), out);
            }
            RunOp::Delete { pos, back, .. } => {
                self.put_tag(out, if *back { BACKSPACE } else { DELETE }, target);
                put_usize(out, if *back { pos - ks.start } else { *pos });
                put_usize(out, ks.len());
            }
            RunOp::Undelete { target: undone, .. } => {
                self.put_tag(out, UNDO, target);
                put_usize(out, ks.len());
                for k in ks {
                    self.put_ref(out, undone + k, first);
                }
            }
            RunOp::Set { key, value } => {
                self.put_tag(out, SET, target);
                put_str(out, key);
                put_value(out, value, |out, lv| self.put_ref(out, lv, first));
            }
            RunOp::Remove { key } => {
                self.put_tag(out, REMOVE, target);
                put_str(out, key);
            }
            RunOp::Tree { node, at } => {
                let (parent, key) = &**at;
                self.put_tag(out, TREE, target);
                let kind = match parent {
                    TreeParent::Root => 0,
                    TreeParent::Node(_) => 1,
                    TreeParent::Trash => 2,
                };
                put_usize(out, usize::from(node.is_some()) | (kind << 1));
                if let Some(n) = node {
                    self.put_ref(out, *n, first);
                }
                if let TreeParent::Node(p) = parent {
                    self.put_ref(out, *p, first);
                }
                put_usize(out, key.digits().len());
                for &d in key.digits() {
                    put_varint(out, d);
                }
            }
            RunOp::Nothing => self.put_tag(out, NOTHING, target),
            RunOp::List | RunOp::Foreign => unreachable!("a placeholder is never written"),
            RunOp::Mark { pos, level } => {
                self.put_tag(out, MARK, target);
                put_usize(out, *pos);
                put_usize(out, *level as usize);
            }
        }
    }

    /// Writes a reference to `lv` from a run whose first event is `first`
    /// in the chunk: by distance if `lv` is in the chunk too, by agent and
    /// seq if not. Mirrors [`get_ref`].
    fn put_ref(&self, out: &mut Vec<u8>, lv: Lv, first: usize) {
        match self.spans.index(lv) {
            Some(at) => {
                debug_assert!(at < first, "a reference is to an earlier event");
                put_usize(out, (first - at) << 1);
            }
            None => {
                let run = self.log.run_of(lv);
                put_usize(out, (self.agents.index[&run.agent] << 1) | 1);
                put_varint(out, run.seq + (lv - run.start) as u64);
            }
        }
    }
}

/// What a new run of a chunk adds: a run as the log keeps it, or undos,
/// one target each (they needn't be side by side here, nor of one kind):
/// undeletes and undos of moves.
enum PlannedOp<T: Element> {
    Run(RunOp<Vec<T>>),
    /// A list's value inserts (#82), at `pos`.
    Values { pos: usize, values: Vec<Value> },
    Undos(Vec<Op<T>>),
    /// A paste: inserts at `pos`, each copying its source.
    Copy { pos: usize, sources: Vec<Lv> },
}

/// A run of a chunk with the events this log has already left out: the
/// agent (into the chunk's names), its first new seq, its parents, its op.
struct PlannedRun<T: Element> {
    agent: usize,
    seq: u64,
    parents: Vec<Lv>,
    /// The container it edits (#69), checked.
    target: Option<Lv>,
    op: PlannedOp<T>,
}

/// Checks a chunk's runs against a log, run by run: which events the log
/// has already (a prefix of each agent's), the numbers the new ones get,
/// and their parents.
struct Planner<'a, T: Element> {
    log: Log<'a, T>,
    /// The log's agent for each name, if it has one.
    agents: Vec<Option<AgentId>>,
    /// Each agent's next seq in the log before this chunk.
    have: Vec<u64>,
    /// Each agent's next new seq: what the log has, then what the chunk
    /// adds. A new event must be exactly that: every event includes the
    /// one before, so a replica has a prefix of each agent's events, and a
    /// summary can say so.
    next_seq: Vec<u64>,
    /// Each of the chunk's events so far, as numbered in the log.
    lvs: Vec<Lv>,
    /// Each of the chunk's events so far, as (agent, seq).
    ids: Vec<(usize, u64)>,
    /// The kinds of the new events so far.
    new_kinds: Vec<Kind>,
    /// The parents of each new event so far.
    new_parents: Vec<Vec<Lv>>,
    /// The number the next new event gets.
    next: Lv,
    /// Each agent's new runs so far: first seq, first number, length.
    planned: Vec<Vec<(u64, Lv, usize)>>,
    /// The chunk's container table (#69), as read.
    table: Vec<TableRef>,
    /// The container each new event edits so far.
    new_targets: Vec<Option<Lv>>,
    /// The new events that make a container, and its kind.
    new_containers: FastMap<Lv, ContainerKind>,
    /// The tree nodes the chunk makes (#115).
    new_nodes: FastSet<Lv>,
}

impl<'a, T: Element> Planner<'a, T> {
    fn new(log: Log<'a, T>, names: &'a [String], table: Vec<TableRef>) -> Self {
        let agents: Vec<Option<AgentId>> = names.iter().map(|n| log.agent_by_name(n)).collect();
        let have: Vec<u64> = agents
            .iter()
            .map(|a| a.map_or(0, |a| log.next_seq[a.index()]))
            .collect();
        Planner {
            log,
            agents,
            next_seq: have.clone(),
            have,
            lvs: Vec::new(),
            ids: Vec::new(),
            new_kinds: Vec::new(),
            new_parents: Vec::new(),
            next: log.len(),
            planned: vec![Vec::new(); names.len()],
            table,
            new_targets: Vec::new(),
            new_containers: FastMap::default(),
            new_nodes: FastSet::default(),
        }
    }

    /// The container a run's target names, from a run whose first event
    /// is `first` in the chunk: an earlier event that made one, which the
    /// run's first event saw.
    fn container(&self, index: usize, first: usize, parents: &[Lv]) -> Result<(Lv, ContainerKind), DecodeError> {
        let bad = DecodeError::Invalid("a target that isn't an earlier container its run saw");
        let c = match *self.table.get(index).ok_or(DecodeError::Invalid("a target past the container table"))? {
            TableRef::Chunk(k) => *self.lvs[..first].get(k).ok_or(bad.clone())?,
            TableRef::Before { agent, seq } => {
                let a = self
                    .agents
                    .get(agent)
                    .ok_or(DecodeError::Invalid("an agent the chunk doesn't name"))?;
                a.and_then(|a| self.log.find(a, seq))
                    .ok_or(DecodeError::Invalid("an event this log doesn't have"))?
            }
        };
        let kind = self.container_kind(c).ok_or(bad.clone())?;
        if !self.saw(parents, c) {
            return Err(bad);
        }
        Ok((c, kind))
    }

    /// The kind of container event `lv` made, in the log or planned.
    fn container_kind(&self, lv: Lv) -> Option<ContainerKind> {
        if lv < self.log.len() {
            self.log.container_kind(lv)
        } else {
            self.new_containers.get(&lv).copied()
        }
    }

    /// The container event `lv` edits, in the log or planned.
    fn target_of(&self, lv: Lv) -> Option<Lv> {
        if lv < self.log.len() {
            self.log.target(lv)
        } else {
            self.new_targets[lv - self.log.len()]
        }
    }

    /// Plans one run: `None` if the log has all of it already.
    fn plan_run(&mut self, run: RawRun<T>) -> Result<Option<PlannedRun<T>>, DecodeError> {
        if run.agent >= self.agents.len() {
            return Err(DecodeError::Invalid("an agent the chunk doesn't name"));
        }
        let len = run.len();
        run.seq
            .checked_add(len as u64)
            .ok_or(DecodeError::Overflow)?;
        let first = self.lvs.len();
        self.ids.extend((0..len as u64).map(|k| (run.agent, run.seq + k)));
        let known = self.known(&run);
        if known == len {
            return Ok(None);
        }
        let seq = run.seq + known as u64;
        if seq != self.next_seq[run.agent] {
            return Err(DecodeError::Invalid("a gap in an agent's events"));
        }
        let n = len - known;
        self.next_seq[run.agent] += n as u64;
        let parents = if known == 0 {
            run.parents
                .iter()
                .map(|&p| self.resolve(p, first))
                .collect::<Result<Vec<_>, _>>()?
        } else {
            vec![self.lvs[first + known - 1]]
        };
        // What the run edits (#69): its container, which must suit its op.
        let target = match run.target {
            None if matches!(run.op, RawOp::Values { .. }) => {
                return Err(DecodeError::Invalid("a list's insert with no list"));
            }
            None if matches!(run.op, RawOp::Tree { .. }) => {
                return Err(DecodeError::Invalid("a tree's move with no tree"));
            }
            None => None,
            Some(i) => {
                let first_parents = if known == 0 { parents.clone() } else { vec![self.lvs[first]] };
                let (c, kind) = self.container(i, first, &first_parents)?;
                let suits = match kind {
                    // Every text takes every text op (currens#115).
                    ContainerKind::Text => matches!(
                        run.op,
                        RawOp::Insert { .. }
                            | RawOp::Delete { .. }
                            | RawOp::Undo { .. }
                            | RawOp::Mark { .. }
                            | RawOp::Copy { .. }
                    ),
                    ContainerKind::Map => matches!(run.op, RawOp::Set { .. } | RawOp::Remove { .. }),
                    ContainerKind::Tree => matches!(run.op, RawOp::Tree { .. }),
                    ContainerKind::List => matches!(
                        run.op,
                        RawOp::Values { .. } | RawOp::Delete { .. } | RawOp::Undo { .. } | RawOp::Copy { .. }
                    ),
                };
                if !suits {
                    return Err(DecodeError::Invalid("an op that doesn't suit its container"));
                }
                Some(c)
            }
        };
        let start = self.next;
        self.lvs.extend(start..start + n);
        self.next += n;
        self.planned[run.agent].push((seq, start, n));
        self.new_parents.push(parents.clone());
        self.new_parents.extend((start..start + n - 1).map(|p| vec![p]));
        self.new_targets.extend(std::iter::repeat_n(target, n));
        let op = self.plan_op(run.op, known, n, first, target)?;
        // An undo names something its event saw (currens#9): a peer could
        // send one that doesn't, and the walk would take it back where it
        // never was.
        // Each event of a run after its first has the one before it as its
        // parent, so saw what the first saw, and the run's events before
        // it: one walk back from the first answers for all of them.
        if let PlannedOp::Undos(ops) = &op {
            let targets: Vec<Lv> = ops
                .iter()
                .map(|op| match *op {
                    Op::Undelete { target } => target,
                    _ => unreachable!("an undo's op"),
                })
                .collect();
            let before: Vec<Lv> = targets.iter().copied().filter(|&t| t < start).collect();
            let seen = self.saw_each(&self.new_parents[start - self.log.len()], &before);
            for (k, &target) in targets.iter().enumerate() {
                if !(seen.contains(&target) || (start..start + k).contains(&target)) {
                    return Err(DecodeError::Invalid("an undo of something its event didn't see"));
                }
            }
        }
        Ok(Some(PlannedRun {
            agent: run.agent,
            seq,
            parents,
            target,
            op,
        }))
    }

    /// Whether an event after `parents` saw container `target`: from the
    /// chunk's new events back into the log. Parents come before their
    /// events, so nothing before `target` can lead to it.
    ///
    /// An event that edits `target` saw it (that's checked of every event
    /// a chunk brings, here; an event made here edits a container its
    /// document has, or the caller made a mistake), so the walk stops at
    /// one. Without that, each run
    /// walked back to its container's making, and opening a file cost the
    /// square of its history.
    fn saw(&self, parents: &[Lv], target: Lv) -> bool {
        let base = self.log.len();
        let mut todo: Vec<Lv> = parents.to_vec();
        let mut seen: FastSet<Lv> = FastSet::default();
        while let Some(v) = todo.pop() {
            if v == target {
                return true;
            }
            if v < target || !seen.insert(v) {
                continue;
            }
            if self.target_of(v) == Some(target) {
                return true;
            }
            if v >= base {
                todo.extend(&self.new_parents[v - base]);
            } else {
                todo.extend(self.log.event(v).parents.iter());
            }
        }
        false
    }

    /// Which of `targets` an event after `parents` saw, as
    /// [`saw`](Self::saw) says for each, in one walk back.
    fn saw_each(&self, parents: &[Lv], targets: &[Lv]) -> FastSet<Lv> {
        let mut found = FastSet::default();
        let Some(&low) = targets.iter().min() else {
            return found;
        };
        let want: FastSet<Lv> = targets.iter().copied().collect();
        let base = self.log.len();
        let mut todo: Vec<Lv> = parents.to_vec();
        let mut seen: FastSet<Lv> = FastSet::default();
        while let Some(v) = todo.pop() {
            if v < low || !seen.insert(v) {
                continue;
            }
            if want.contains(&v) {
                found.insert(v);
                if found.len() == want.len() {
                    break;
                }
            }
            if v >= base {
                todo.extend(&self.new_parents[v - base]);
            } else {
                todo.extend(self.log.parents(v));
            }
        }
        found
    }

    /// How many of `run`'s events, from its first, the log has already.
    /// Numbers them.
    fn known(&mut self, run: &RawRun<T>) -> usize {
        let known = self.have[run.agent]
            .saturating_sub(run.seq)
            .min(run.len() as u64) as usize;
        for k in 0..known {
            let a = self.agents[run.agent].expect("a known event's agent is known");
            self.lvs.push(
                self.log
                    .find(a, run.seq + k as u64)
                    .expect("a prefix of the agent's events"),
            );
        }
        known
    }

    /// The op for the `n` new events of a run, after the `known` the log
    /// has. The run's first event is `first` in the chunk.
    fn plan_op(
        &mut self,
        op: RawOp<T>,
        known: usize,
        n: usize,
        first: usize,
        target: Option<Lv>,
    ) -> Result<PlannedOp<T>, DecodeError> {
        Ok(match op {
            RawOp::Insert { pos, mut items } => {
                let pos = pos.checked_add(known).ok_or(DecodeError::Overflow)?;
                self.new_kinds.extend(std::iter::repeat_n(Kind::Insert, n));
                PlannedOp::Run(RunOp::Insert {
                    pos,
                    items: items.split_off(known),
                })
            }
            RawOp::Delete { pos, back, .. } => {
                self.new_kinds.extend(std::iter::repeat_n(Kind::Delete, n));
                let pos = if back { pos - known } else { pos };
                PlannedOp::Run(RunOp::Delete { pos, len: n, back: back && n > 1 })
            }
            RawOp::Mark { pos, level } => {
                self.new_kinds.push(Kind::Mark);
                PlannedOp::Run(RunOp::Mark { pos, level })
            }
            RawOp::Copy { pos, sources, .. } => {
                let pos = pos.checked_add(known).ok_or(DecodeError::Overflow)?;
                let list = target.is_some_and(|c| self.container_kind(c) == Some(ContainerKind::List));
                let kind = if list { Kind::Values } else { Kind::Insert };
                // The run's first event, which every source is before.
                let before = self.lvs[first];
                let mut each = Vec::with_capacity(n);
                for (r, len) in sources {
                    let (agent, seq) = match r {
                        Ref::Back(d) => *first
                            .checked_sub(d)
                            .filter(|_| d > 0)
                            .and_then(|i| self.ids.get(i))
                            .ok_or(DecodeError::Invalid("a reference past the chunk's start"))?,
                        Ref::Before { agent, seq } => (agent, seq),
                    };
                    for j in 0..len as u64 {
                        let seq = seq.checked_add(j).ok_or(DecodeError::Overflow)?;
                        let at = self.lv_of(agent, seq)?;
                        // A list copies its own items (#82), a text its
                        // own inserts.
                        if at >= before || self.kind(at) != Some(kind) || self.target_of(at) != target {
                            return Err(DecodeError::Invalid(
                                "a copy of something not an earlier insert",
                            ));
                        }
                        each.push(at);
                    }
                }
                self.new_kinds.extend(std::iter::repeat_n(kind, n));
                PlannedOp::Copy {
                    pos,
                    sources: each.split_off(known),
                }
            }
            RawOp::Set { key, value } => {
                let lv = self.next - 1;
                let value = match value {
                    RawValue::Value(v) => v,
                    RawValue::Ref(r) => Value::Ref(self.resolve(r, first)?),
                };
                if let Value::New(kind) = value {
                    self.new_containers.insert(lv, kind);
                }
                self.new_kinds.push(Kind::Set);
                PlannedOp::Run(RunOp::Set { key: key.into(), value: Box::new(value) })
            }
            RawOp::Nothing => {
                self.new_kinds.push(Kind::Nothing);
                PlannedOp::Run(RunOp::Nothing)
            }
            RawOp::Remove { key } => {
                self.new_kinds.push(Kind::Remove);
                PlannedOp::Run(RunOp::Remove { key: key.into() })
            }
            RawOp::Tree { node, parent, key } => {
                let lv = self.next - 1;
                let tree = target.expect("a tree's move has its tree");
                let of_tree = |p: &Self, at: Lv| {
                    let made = if at < p.log.len() { p.log.view().is_tree_node(at) } else { p.new_nodes.contains(&at) };
                    made && p.target_of(at) == Some(tree)
                };
                let node = match node {
                    Some(r) => {
                        let at = self.resolve(r, first)?;
                        if !of_tree(self, at) {
                            return Err(DecodeError::Invalid("a move of something that isn't a node of its tree"));
                        }
                        Some(at)
                    }
                    None => {
                        self.new_nodes.insert(lv);
                        self.new_containers.insert(lv, ContainerKind::Map);
                        None
                    }
                };
                let parent = match parent {
                    RawParent::Root => TreeParent::Root,
                    RawParent::Trash => TreeParent::Trash,
                    RawParent::Node(r) => {
                        let at = self.resolve(r, first)?;
                        if !of_tree(self, at) {
                            return Err(DecodeError::Invalid("a move under something that isn't a node of its tree"));
                        }
                        TreeParent::Node(at)
                    }
                };
                let key = Key::from_digits(key).ok_or(DecodeError::Invalid("a tree key that isn't one"))?;
                self.new_kinds.push(Kind::Tree);
                PlannedOp::Run(RunOp::Tree { node, at: Box::new((parent, key)) })
            }
            RawOp::Values { pos, values } => {
                let pos = pos.checked_add(known).ok_or(DecodeError::Overflow)?;
                let mut out = Vec::with_capacity(n);
                let start = self.next - n;
                for (j, v) in values.into_iter().skip(known).enumerate() {
                    out.push(match v {
                        // A tree's node (#71): a map, made by its insert.
                        RawValue::Value(Value::New(ContainerKind::Map)) => {
                            self.new_containers.insert(start + j, ContainerKind::Map);
                            Value::New(ContainerKind::Map)
                        }
                        RawValue::Value(Value::New(_)) => {
                            return Err(DecodeError::Invalid("a new container other than a map in a list"));
                        }
                        RawValue::Value(v) => v,
                        RawValue::Ref(r) => Value::Ref(self.resolve(r, first)?),
                    });
                }
                self.new_kinds.extend(std::iter::repeat_n(Kind::Values, n));
                PlannedOp::Values { pos, values: out }
            }
            RawOp::Undo { targets } => {
                let mut ops = Vec::with_capacity(n);
                for &t in &targets[known..] {
                    let undone = self.resolve(t, first)?;
                    if self.target_of(undone) != target {
                        return Err(DecodeError::Invalid("an undo of something in another container"));
                    }
                    let target = undone;
                    if self.kind(target) != Some(Kind::Delete) {
                        return Err(DecodeError::Invalid("an undo of something not a delete"));
                    }
                    self.new_kinds.push(Kind::Undelete);
                    ops.push(Op::Undelete { target });
                }
                PlannedOp::Undos(ops)
            }
        })
    }

    /// The event `r` names, from a run whose first event is `at` in the
    /// chunk.
    fn resolve(&self, r: Ref, at: usize) -> Result<Lv, DecodeError> {
        match r {
            Ref::Back(d) => {
                let i = at
                    .checked_sub(d)
                    .filter(|_| d > 0)
                    .ok_or(DecodeError::Invalid("a reference past the chunk's start"))?;
                Ok(self.lvs[i])
            }
            Ref::Before { agent, seq } => {
                let a = self
                    .agents
                    .get(agent)
                    .ok_or(DecodeError::Invalid("an agent the chunk doesn't name"))?;
                a.and_then(|a| self.log.find(a, seq))
                    .ok_or(DecodeError::Invalid("an event this log doesn't have"))
            }
        }
    }

    /// Event `seq` of agent `i` (into the chunk's names): in the log, or
    /// new in this chunk so far.
    fn lv_of(&self, i: usize, seq: u64) -> Result<Lv, DecodeError> {
        let unknown = DecodeError::Invalid("an event this log doesn't have");
        let Some(&have) = self.have.get(i) else {
            return Err(DecodeError::Invalid("an agent the chunk doesn't name"));
        };
        if seq < have {
            let a = self.agents[i].expect("a known event's agent is known");
            return self.log.find(a, seq).ok_or(unknown);
        }
        let runs = &self.planned[i];
        let k = runs.partition_point(|&(s, _, _)| s <= seq);
        k.checked_sub(1)
            .map(|k| runs[k])
            .filter(|&(s, _, n)| seq < s + n as u64)
            .map(|(s, lv, _)| lv + (seq - s) as usize)
            .ok_or(unknown)
    }

    /// The kind of event `lv`, in the log or planned.
    fn kind(&self, lv: Lv) -> Option<Kind> {
        if lv < self.log.len() {
            Some(self.log.raw_kind(lv))
        } else {
            self.new_kinds.get(lv - self.log.len()).copied()
        }
    }
}

/// A chunk as read.
struct Parsed<T: Element> {
    runs: Vec<RawRun<T>>,
    table: Vec<TableRef>,
    labels: Vec<String>,
    /// The step ends it carries, by agent.
    steps: Vec<(usize, Vec<RawStep>)>,
}

/// A step as a chunk names it: its agent, into the chunk's names, and the
/// seq of its last event.
type RawStepRef = (usize, u64);

/// A step's end, as read.
struct RawStep {
    end: u64,
    kind: RawKind,
    before: Option<Vec<RawStepRef>>,
    /// Its label, into the chunk's, and the steps before with it.
    label: Option<(usize, Vec<RawStepRef>)>,
    action: Option<crate::Action>,
}

enum RawKind {
    Edit,
    Undo(RawStepRef),
    Redo(RawStepRef),
}

const NOTE_UNDO: u8 = 1;
const NOTE_REDO: u8 = 2;
const NOTE_BEFORE: u8 = 4;
const NOTE_LABEL: u8 = 8;
const NOTE_ACTION: u8 = 16;

/// A container table entry, as read: an event of the chunk by its place
/// in it, or one from before.
#[derive(Clone, Copy)]
enum TableRef {
    Chunk(usize),
    Before { agent: usize, seq: u64 },
}

/// Reads a chunk's runs, containers and steps: all but its names, of which
/// there are `agents`. Mirrors [`Log::encode_parts`].
fn parse_contents<T: Element + Codec>(mut contents: &[u8], agents: usize) -> Result<Parsed<T>, DecodeError> {
    let input = &mut contents;
    let n = get_usize(input)?;
    let mut runs = Vec::with_capacity(n.min(input.len()));
    let mut seqs = Seqs::default();
    for _ in 0..n {
        runs.push(get_run(input, &mut seqs)?);
    }
    let table = if runs.iter().any(|r| r.target.is_some()) {
        get_table(input)?
    } else {
        Vec::new()
    };
    let (labels, steps) = if input.is_empty() { Default::default() } else { get_steps(input, agents)? };
    if !input.is_empty() {
        return Err(DecodeError::Invalid("bytes after the chunk"));
    }
    Ok(Parsed { runs, table, labels, steps })
}

/// Reads the container table (#69). Mirrors [`Writer::put_table_ref`].
fn get_table(input: &mut &[u8]) -> Result<Vec<TableRef>, DecodeError> {
    let n = get_usize(input)?;
    let mut table = Vec::with_capacity(n.min(input.len()));
    for _ in 0..n {
        let v = get_usize(input)?;
        table.push(if v & 1 == 0 {
            TableRef::Chunk(v >> 1)
        } else {
            TableRef::Before {
                agent: v >> 1,
                seq: get_varint(input)?,
            }
        });
    }
    Ok(table)
}

/// Writes a value (see `value.rs`), what it refers to by `put_ref`. Mirrors [`get_value`].
pub(crate) fn put_value(out: &mut Vec<u8>, value: &Value, put_ref: impl FnOnce(&mut Vec<u8>, Lv)) {
    match value {
        Value::Null => out.push(0),
        Value::Bool(false) => out.push(1),
        Value::Bool(true) => out.push(2),
        Value::Int(n) => {
            out.push(3);
            n.encode(out);
        }
        Value::Float(f) => {
            out.push(4);
            out.extend_from_slice(&f.to_le_bytes());
        }
        Value::Str(s) => {
            out.push(5);
            put_str(out, s);
        }
        Value::Bytes(b) => {
            out.push(6);
            put_usize(out, b.len());
            out.extend_from_slice(b);
        }
        Value::Blob(h) => {
            out.push(7);
            out.extend_from_slice(h);
        }
        Value::Ref(lv) => {
            out.push(8);
            put_ref(out, *lv);
        }
        Value::New(kind) => {
            out.push(9);
            put_varint(out, kind.code());
        }
    }
}

/// Reads a value, what it refers to by `get_ref`. Mirrors [`put_value`].
pub(crate) fn get_value<R>(
    input: &mut &[u8],
    get_ref: impl FnOnce(&mut &[u8]) -> Result<R, DecodeError>,
) -> Result<RawValue<R>, DecodeError> {
    let tag = u8::decode(input)?;
    let fixed = |input: &mut &[u8], n: usize| -> Result<Vec<u8>, DecodeError> {
        if input.len() < n {
            return Err(DecodeError::UnexpectedEnd);
        }
        let (bytes, rest) = input.split_at(n);
        *input = rest;
        Ok(bytes.to_vec())
    };
    Ok(RawValue::Value(match tag {
        0 => Value::Null,
        1 => Value::Bool(false),
        2 => Value::Bool(true),
        3 => Value::Int(i64::decode(input)?),
        4 => Value::Float(f64::from_le_bytes(fixed(input, 8)?.try_into().expect("8 bytes"))),
        5 => Value::Str(get_str(input)?.to_string()),
        6 => {
            let n = get_usize(input)?;
            Value::Bytes(fixed(input, n)?)
        }
        7 => Value::Blob(fixed(input, 32)?.try_into().expect("32 bytes")),
        8 => return Ok(RawValue::Ref(get_ref(input)?)),
        9 => Value::New(
            ContainerKind::from_code(get_varint(input)?)
                .ok_or(DecodeError::Invalid("a container kind this version doesn't know"))?,
        ),
        _ => return Err(DecodeError::Invalid("a value kind this version doesn't know")),
    }))
}

/// A chunk as JSON, for reading by people: each run with its agent, seq,
/// parents and op, references spelled out as agent and seq. Mirrors
/// [`parse_chunk`]; nothing is checked against a log.
pub(crate) fn dump_chunk<T: Element + Codec + serde::Serialize>(
    names: &Names,
    contents: &[u8],
) -> Result<serde_json::Value, DecodeError> {
    use serde_json::{Value, json};
    let Names { names, users } = names;
    let Parsed { runs, table, labels, steps } = parse_contents::<T>(contents, names.len())?;
    let name = |agent: usize| {
        names
            .get(agent)
            .cloned()
            .ok_or(DecodeError::Invalid("an agent the chunk doesn't name"))
    };
    // Each event of the chunk so far, as (agent, seq), for back references.
    let mut events: Vec<(usize, u64)> = Vec::new();
    // And all of them, for the container table, which names any.
    let all_events: Vec<(usize, u64)> = runs
        .iter()
        .flat_map(|run| (0..run.len() as u64).map(move |k| (run.agent, run.seq + k)))
        .collect();
    let mut out = Vec::new();
    for run in &runs {
        let first = events.len();
        let spell = |r: &Ref| -> Result<Value, DecodeError> {
            let (agent, seq) = match *r {
                Ref::Back(d) => *first
                    .checked_sub(d)
                    .and_then(|k| events.get(k))
                    .ok_or(DecodeError::Invalid("a reference before the chunk's start"))?,
                Ref::Before { agent, seq } => (agent, seq),
            };
            Ok(json!({"agent": name(agent)?, "seq": seq}))
        };
        let parents = run.parents.iter().map(spell).collect::<Result<Vec<_>, _>>()?;
        let op = match &run.op {
            RawOp::Insert { pos, items } => json!({"insert": {"pos": pos, "items": items_json(items)}}),
            RawOp::Delete { pos, len, back: false } => json!({"delete": {"pos": pos, "count": len}}),
            RawOp::Delete { pos, len, back: true } => json!({"backspace": {"pos": pos, "count": len}}),
            RawOp::Undo { targets } => json!({"undo": {
                "targets": targets.iter().map(spell).collect::<Result<Vec<_>, _>>()?
            }}),
            RawOp::Mark { pos, level } => json!({"mark": {"pos": pos, "level": level}}),
            RawOp::Copy { pos, len, sources } => {
                let sources = sources
                    .iter()
                    .map(|(r, n)| {
                        let mut v = spell(r)?;
                        v["count"] = json!(n);
                        Ok(v)
                    })
                    .collect::<Result<Vec<_>, DecodeError>>()?;
                json!({"copy": {"pos": pos, "count": len, "sources": sources}})
            }
            RawOp::Set { key, value } => json!({"set": {"key": key, "value": match value {
                RawValue::Ref(r) => json!({"ref": spell(r)?}),
                RawValue::Value(v) => value_json(v),
            }}}),
            RawOp::Nothing => json!("nothing"),
            RawOp::Remove { key } => json!({"remove": {"key": key}}),
            RawOp::Tree { node, parent, key } => json!({"tree": {
                "node": node.as_ref().map(spell).transpose()?,
                "parent": match parent {
                    RawParent::Root => json!("root"),
                    RawParent::Trash => json!("trash"),
                    RawParent::Node(r) => json!({"node": spell(r)?}),
                },
                "key": key,
            }}),
            RawOp::Values { pos, values } => json!({"values": {"pos": pos, "values": values
                .iter()
                .map(|v| Ok(match v {
                    RawValue::Ref(r) => json!({"ref": spell(r)?}),
                    RawValue::Value(v) => value_json(v),
                }))
                .collect::<Result<Vec<_>, DecodeError>>()?}}),
        };
        let mut run_json = json!({"agent": name(run.agent)?, "seq": run.seq, "parents": parents, "op": op});
        if let Some(t) = run.target {
            run_json["target"] = match table.get(t) {
                Some(TableRef::Chunk(k)) => {
                    let &(agent, seq) = all_events
                        .get(*k)
                        .ok_or(DecodeError::Invalid("a container table entry past the chunk"))?;
                    json!({"agent": name(agent)?, "seq": seq})
                }
                Some(&TableRef::Before { agent, seq }) => json!({"agent": name(agent)?, "seq": seq}),
                None => return Err(DecodeError::Invalid("a target past the container table")),
            };
        }
        out.push(run_json);
        events.extend((0..run.len() as u64).map(|k| (run.agent, run.seq + k)));
    }
    let agents: Vec<Value> = names
        .iter()
        .zip(users)
        .map(|(name, user)| match user {
            Some(user) => json!({"name": name, "user": user}),
            None => json!(name),
        })
        .collect();
    let mut chunk = json!({"agents": agents, "runs": out});
    if !steps.is_empty() {
        let mut all = Vec::new();
        for (agent, ends) in &steps {
            for s in ends {
                let step = |&(a, end): &RawStepRef| json!({"agent": names[a], "end": end});
                let mut v = step(&(*agent, s.end));
                match &s.kind {
                    RawKind::Edit => {}
                    RawKind::Undo(of) => v["undoes"] = step(of),
                    RawKind::Redo(of) => v["redoes"] = step(of),
                }
                if let Some(before) = &s.before {
                    v["before"] = before.iter().map(step).collect();
                }
                if let Some((l, before)) = &s.label {
                    v["label"] = json!({"name": labels[*l], "before": before.iter().map(step).collect::<Vec<_>>()});
                }
                if let Some(a) = &s.action {
                    v["action"] = json!({"code": a.code, "text": a.text, "data": a.data});
                }
                all.push(v);
            }
        }
        chunk["steps"] = all.into();
    }
    Ok(chunk)
}

/// A value as JSON, for reading by people.
fn value_json(value: &Value) -> serde_json::Value {
    use serde_json::json;
    match value {
        Value::Null => json!(null),
        Value::Bool(b) => json!(b),
        Value::Int(n) => json!(n),
        Value::Float(f) => json!({"float": f}),
        Value::Str(s) => json!(s),
        Value::Bytes(b) => json!({"bytes": b}),
        Value::Blob(h) => json!({"blob": h.iter().map(|b| format!("{b:02x}")).collect::<String>()}),
        Value::Ref(lv) => json!({"ref": lv}),
        Value::New(kind) => json!({"new": format!("{kind:?}").to_lowercase()}),
    }
}

/// Items as JSON: text as one string, anything else as a list.
pub(crate) fn items_json<T: serde::Serialize>(items: &[T]) -> serde_json::Value {
    let value = serde_json::to_value(items).expect("items serialize");
    let text: Option<String> = value.as_array().and_then(|all| {
        all.iter()
            .map(|v| v.as_str().filter(|s| s.chars().count() == 1))
            .collect()
    });
    match text {
        Some(text) if !items.is_empty() => serde_json::Value::String(text),
        _ => value,
    }
}

/// The steps a chunk carries, as read: its labels, and each agent's ends.
type RawSteps = (Vec<String>, Vec<(usize, Vec<RawStep>)>);

/// Reads the steps' ends, checked against the chunk's `agents` agents.
/// Mirrors [`Log::put_steps`].
fn get_steps(input: &mut &[u8], agents: usize) -> Result<RawSteps, DecodeError> {
    let labels = (0..get_usize(input)?)
        .map(|_| Ok(get_str(input)?.to_string()))
        .collect::<Result<Vec<_>, DecodeError>>()?;
    let agent = |input: &mut &[u8]| {
        get_usize(input).and_then(|a| {
            (a < agents).then_some(a).ok_or(DecodeError::Invalid("a step of an agent the chunk doesn't name"))
        })
    };
    let mut steps: Vec<(usize, Vec<RawStep>)> = Vec::new();
    for _ in 0..get_usize(input)? {
        let a = agent(input)?;
        let mut ends: Vec<RawStep> = Vec::new();
        for k in 0..get_usize(input)? {
            let v = get_varint(input)?;
            let last = ends.last().map_or(0, |s| s.end);
            if k > 0 && v >> 1 == 0 {
                return Err(DecodeError::Invalid("step ends out of order"));
            }
            let end = last.checked_add(v >> 1).ok_or(DecodeError::Overflow)?;
            let mut step = RawStep { end, kind: RawKind::Edit, before: None, label: None, action: None };
            if v & 1 == 1 {
                let step_ref = |input: &mut &[u8]| -> Result<RawStepRef, DecodeError> {
                    let a = agent(input)?;
                    let seq = i64::decode(input)?.checked_add_unsigned(end).and_then(|s| u64::try_from(s).ok());
                    Ok((a, seq.ok_or(DecodeError::Overflow)?))
                };
                let step_refs = |input: &mut &[u8]| {
                    (0..get_usize(input)?).map(|_| step_ref(input)).collect::<Result<Vec<_>, _>>()
                };
                let flags = u8::decode(input)?;
                step.kind = match flags & 3 {
                    0 => RawKind::Edit,
                    NOTE_UNDO => RawKind::Undo(step_ref(input)?),
                    NOTE_REDO => RawKind::Redo(step_ref(input)?),
                    _ => return Err(DecodeError::Invalid("a step that both undid and redid")),
                };
                if flags > 31 {
                    return Err(DecodeError::Invalid("a step's note with parts this version doesn't know"));
                }
                if flags & NOTE_BEFORE != 0 {
                    step.before = Some(step_refs(input)?);
                }
                if flags & NOTE_LABEL != 0 {
                    let l = get_usize(input)?;
                    if l >= labels.len() {
                        return Err(DecodeError::Invalid("a label the chunk doesn't have"));
                    }
                    step.label = Some((l, step_refs(input)?));
                }
                if flags & NOTE_ACTION != 0 {
                    step.action = Some(crate::Action::decode(input)?);
                }
            }
            ends.push(step);
        }
        steps.push((a, ends));
    }
    Ok((labels, steps))
}

/// Reads the users and the agents: the names, and each one's user. Mirrors
/// [`Log::put_agents`].
pub(crate) fn get_names(input: &mut &[u8]) -> Result<Names, DecodeError> {
    let known = (0..get_usize(input)?)
        .map(|_| Ok(get_str(input)?.to_string()))
        .collect::<Result<Vec<_>, DecodeError>>()?;
    let n = get_usize(input)?;
    let mut names = Vec::with_capacity(n.min(input.len()));
    let mut users = Vec::with_capacity(n.min(input.len()));
    for _ in 0..n {
        names.push(get_str(input)?.to_string());
        users.push(match get_usize(input)? {
            0 => None,
            u => Some(known.get(u - 1).ok_or(DecodeError::Invalid("a user the chunk doesn't have"))?.clone()),
        });
    }
    Ok(Names { names, users })
}

/// Reads one run. Mirrors [`Writer::put_run`].
fn get_run<T: Element + Codec>(input: &mut &[u8], seqs: &mut Seqs) -> Result<RawRun<T>, DecodeError> {
    let agent = get_usize(input)?;
    let seq = seqs.get(input, agent)?;
    let parents = get_refs(input)?;
    let (target, op) = get_op(input)?;
    let run = RawRun {
        agent,
        seq,
        parents,
        target,
        op,
    };
    if run.len() == 0 {
        return Err(DecodeError::Invalid("an empty run"));
    }
    let end = seq
        .checked_add(run.len() as u64)
        .ok_or(DecodeError::Overflow)?;
    seqs.ran(agent, end);
    Ok(run)
}

/// Reads one run's op: its tag, its target if any, then its fields.
/// Mirrors [`Writer::put_op`].
fn get_op<T: Element + Codec>(input: &mut &[u8]) -> Result<(Option<usize>, RawOp<T>), DecodeError> {
    let tag = get_varint(input)?;
    let target = if tag & 1 == 1 { Some(get_target(input)?) } else { None };
    Ok((target, match tag >> 1 {
        INSERT => {
            let pos = get_usize(input)?;
            let len = get_usize(input)?;
            RawOp::Insert {
                pos,
                items: T::decode_run(len, input)?,
            }
        }
        DELETE => RawOp::Delete {
            pos: get_usize(input)?,
            len: get_usize(input)?,
            back: false,
        },
        BACKSPACE => {
            let (pos, len) = (get_usize(input)?, get_usize(input)?);
            if len > pos.saturating_add(1) {
                return Err(DecodeError::Invalid("backspaces past the start"));
            }
            RawOp::Delete { pos, len, back: true }
        }
        UNDO => RawOp::Undo {
            targets: get_refs(input)?,
        },
        MARK => RawOp::Mark {
            pos: get_usize(input)?,
            level: u8::try_from(get_usize(input)?)
                .map_err(|_| DecodeError::Invalid("a section level past 255"))?,
        },
        COPY => {
            let pos = get_usize(input)?;
            let len = get_usize(input)?;
            let mut sources = Vec::new();
            let mut got = 0usize;
            while got < len {
                let r = get_ref(input)?;
                let n = get_usize(input)?;
                got = got.checked_add(n).filter(|&g| n > 0 && g <= len).ok_or(
                    DecodeError::Invalid("a copy's sources that don't add up to its count"),
                )?;
                sources.push((r, n));
            }
            RawOp::Copy { pos, len, sources }
        }
        SET => RawOp::Set {
            key: get_str(input)?.to_string(),
            value: get_value(input, get_ref)?,
        },
        NOTHING => RawOp::Nothing,
        REMOVE => RawOp::Remove {
            key: get_str(input)?.to_string(),
        },
        TREE => {
            let flags = get_usize(input)?;
            let node = if flags & 1 == 1 { Some(get_ref(input)?) } else { None };
            let parent = match flags >> 1 {
                0 => RawParent::Root,
                1 => RawParent::Node(get_ref(input)?),
                2 => RawParent::Trash,
                _ => return Err(DecodeError::Invalid("a tree move's parent of a kind this version doesn't know")),
            };
            let len = get_usize(input)?;
            if len > input.len() {
                return Err(DecodeError::UnexpectedEnd);
            }
            let mut key = Vec::with_capacity(len);
            for _ in 0..len {
                key.push(get_varint(input)?);
            }
            RawOp::Tree { node, parent, key }
        }
        VALUES => {
            let pos = get_usize(input)?;
            let len = get_usize(input)?;
            // Each value is at least a byte: a count past what's left is
            // damage, not a reason to allocate.
            if len > input.len() {
                return Err(DecodeError::UnexpectedEnd);
            }
            let mut values = Vec::with_capacity(len);
            for _ in 0..len {
                values.push(get_value(input, get_ref)?);
            }
            RawOp::Values { pos, values }
        }
        _ => {
            return Err(DecodeError::Invalid(
                "an event kind this version doesn't know",
            ));
        }
    }))
}

/// Reads a run's target: an index into the chunk's container table, plus
/// one (#69), checked once the table's read.
fn get_target(input: &mut &[u8]) -> Result<usize, DecodeError> {
    match get_usize(input)? {
        0 => Err(DecodeError::Invalid("a target of 0, which is written as none")),
        t => Ok(t - 1),
    }
}

/// Reads a count, then that many references.
fn get_refs(input: &mut &[u8]) -> Result<Vec<Ref>, DecodeError> {
    let n = get_usize(input)?;
    let mut refs = Vec::with_capacity(n.min(input.len()));
    for _ in 0..n {
        refs.push(get_ref(input)?);
    }
    Ok(refs)
}

/// Reads one reference. Mirrors [`Writer::put_ref`].
fn get_ref(input: &mut &[u8]) -> Result<Ref, DecodeError> {
    let v = get_usize(input)?;
    if v & 1 == 0 {
        Ok(Ref::Back(v >> 1))
    } else {
        Ok(Ref::Before {
            agent: v >> 1,
            seq: get_varint(input)?,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// One insert of "x" by "a": the chunk byte for byte, so the tests below
    /// can change exactly the tag.
    fn one_insert() -> Vec<u8> {
        let mut log = OpLog::<char>::new();
        let a = log.agent("a");
        log.add_insert(None, a, &[], 0, "x".chars());
        let mut out = Vec::new();
        log.view().encode_chunk(0..1, &mut out);
        // users, agents, "a", its user, runs, agent, seq, parents, tag, pos, count, "x"
        assert_eq!(out, [0, 1, 1, b'a', 0, 1, 0, 0, 0, 0, 0, 1, 1, b'x']);
        out
    }

    const TAG: usize = 9;

    #[test]
    fn text_runs_carry_no_target() {
        let bytes = one_insert();
        let mut log = OpLog::<char>::new();
        assert_eq!(log.decode_chunk(&bytes), Ok(1));
    }

    /// A run with a target (#69) needs the container table after the runs,
    /// and a target in it that made a container. (Versions before #69
    /// refused any target, so they refuse chunks with containers cleanly.)
    #[test]
    fn a_run_editing_another_structure_needs_a_container() {
        let mut bytes = one_insert();
        bytes[TAG] = 1; // insert, with a target
        bytes.insert(TAG + 1, 1);
        let mut log = OpLog::<char>::new();
        assert_eq!(log.decode_chunk(&bytes), Err(DecodeError::UnexpectedEnd), "no table");
        // A table naming the insert itself: not an earlier container.
        bytes.extend([1, 0]);
        assert_eq!(
            log.decode_chunk(&bytes),
            Err(DecodeError::Invalid(
                "a target that isn't an earlier container its run saw"
            ))
        );
        assert_eq!(log.len(), 0);
    }

    #[test]
    fn bytes_after_a_chunk_are_refused() {
        let mut bytes = one_insert();
        // No labels, and no agents with steps; then one more.
        bytes.extend([0, 0, 0]);
        let mut log = OpLog::<char>::new();
        assert_eq!(
            log.decode_chunk(&bytes),
            Err(DecodeError::Invalid("bytes after the chunk"))
        );
    }

    /// A step's end past the agent's events, of an agent the chunk doesn't
    /// name, or out of order, is refused.
    #[test]
    fn a_step_end_that_cant_be_is_refused() {
        let with = |steps: &[u8]| {
            let mut bytes = one_insert();
            bytes.extend(steps);
            OpLog::<char>::new().decode_chunk(&bytes)
        };
        // Labels, agents, agent, ends, end.
        assert_eq!(with(&[0, 1, 0, 1, 0]), Ok(1));
        assert!(with(&[0, 1, 0, 1, 2]).is_err(), "past its events");
        assert!(with(&[0, 1, 1, 1, 0]).is_err(), "no such agent");
        assert!(with(&[0, 1, 0, 2, 0, 0]).is_err(), "twice");
        // A note: a label the chunk doesn't have, then flags that aren't any.
        assert!(with(&[0, 1, 0, 1, 1, 8, 0, 0]).is_err(), "no such label");
        assert!(with(&[0, 1, 0, 1, 1, 32]).is_err(), "no such part");
        // An undo can name any step, one not here yet too.
        assert_eq!(with(&[0, 1, 0, 1, 1, 1, 0, 0]), Ok(1));
    }

    #[test]
    fn a_target_of_zero_is_refused() {
        let mut bytes = one_insert();
        bytes[TAG] = 1;
        bytes.insert(TAG + 1, 0);
        let mut log = OpLog::<char>::new();
        assert!(log.decode_chunk(&bytes).is_err());
        assert_eq!(log.len(), 0);
    }

    /// a types "x" and deletes it; b undeletes it, after `parents` (refs).
    fn an_undelete_by_b(parents: &[u8]) -> Vec<u8> {
        let mut c = vec![0, 2, 1, b'a', 0, 1, b'b', 0, 3];
        // a: insert "x" at 0.
        c.extend([0, 0, 0, 0, 0, 1, 1, b'x']);
        // a: delete at 0, after the insert (back 1).
        c.extend([0, 0, 1, 2, 2, 0, 1]);
        // b: an undo of the delete (back 1).
        c.extend([1, 0, parents.len() as u8]);
        c.extend(parents);
        c.extend([4, 1, 2]);
        c
    }

    #[test]
    fn an_undelete_after_its_delete_reads() {
        let mut log = OpLog::<char>::new();
        assert_eq!(log.decode_chunk(&an_undelete_by_b(&[2])), Ok(3));
    }

    /// A peer could send an undo of something its event never saw (#9):
    /// refused, as nothing there could have undone it.
    #[test]
    fn an_undelete_of_a_delete_it_didnt_see_is_refused() {
        let refused = Err(DecodeError::Invalid(
            "an undo of something its event didn't see",
        ));
        let mut log = OpLog::<char>::new();
        assert_eq!(log.decode_chunk(&an_undelete_by_b(&[])), refused);
        assert_eq!(log.len(), 0);
        // After only the insert (back 2).
        assert_eq!(log.decode_chunk(&an_undelete_by_b(&[4])), refused);
        assert_eq!(log.len(), 0);
    }
}

#[cfg(test)]
mod golden {
    use crate::oplog::{Log, Lv, OpLog};

    /// Two agents, concurrent, every kind of event, and runs split by
    /// spans: the chunks for all of it, and for spans with gaps in.
    fn log() -> OpLog<char> {
        let mut log = OpLog::<char>::new();
        let a = log.agent("alice");
        let b = log.agent("bob");
        let v = log.add_insert(None, a, &[], 0, "hello world".chars());
        let va = log.add_delete(None, a, &v, 2..5);
        let vb = log.add_insert(None, b, &v, 11, "!?".chars());
        let vb = log.add_mark(None, b, &vb, 0, 2);
        let both = log.union(&va, &vb);
        let v = log.add_delete(None, a, &both, 0..3);
        let dels: Vec<Lv> = (11..14).collect();
        let v = log.add_undelete(b, &v, dels);
        let v = log.add_insert(None, b, &v, 1, "é".chars());
        log.add_delete(None, a, &v, 0..1);
        log
    }

    fn chunk(log: Log<'_, char>, spans: &[std::ops::Range<Lv>]) -> Vec<u8> {
        let mut out = Vec::new();
        log.encode_events(spans, &mut out);
        out
    }

    /// The bytes, as the encoder wrote them before #24 split it into
    /// steps: the format didn't change.
    #[test]
    fn the_bytes_are_pinned() {
        let log = log();
        let n = log.len();
        let mut all = Vec::new();
        log.view().encode_chunk(0..n, &mut all);
        let gaps = chunk(log.view(), &[3..9, 12..15, n - 2..n]);
        assert_eq!(all, ALL);
        assert_eq!(gaps, GAPS);
        // And they read back as the same events.
        let mut back = OpLog::<char>::new();
        assert_eq!(back.decode_chunk(&all), Ok(n));
        assert_eq!(back.view().checkout(back.version()), log.view().checkout(log.version()));
    }

    #[rustfmt::skip]
    const ALL: &[u8] = &[0, 2, 5, 97, 108, 105, 99, 101, 0, 3, 98, 111, 98, 0, 8, 0, 0, 0, 0, 0, 11, 11, 104, 101, 108, 108, 111, 32, 119, 111, 114, 108, 100, 0, 0, 1, 2, 2, 2, 3, 1, 0, 1, 8, 0, 11, 2, 2, 33, 63, 1, 0, 1, 2, 8, 0, 2, 0, 0, 2, 8, 2, 2, 0, 3, 1, 0, 1, 2, 4, 3, 18, 16, 14, 1, 0, 1, 2, 0, 1, 1, 2, 195, 169, 0, 0, 1, 2, 2, 0, 1];
    #[rustfmt::skip]
    const GAPS: &[u8] = &[0, 2, 5, 97, 108, 105, 99, 101, 0, 3, 98, 111, 98, 0, 5, 0, 6, 1, 1, 2, 0, 3, 6, 6, 108, 111, 32, 119, 111, 114, 0, 6, 1, 1, 11, 2, 2, 2, 1, 0, 1, 1, 10, 0, 11, 1, 1, 33, 1, 10, 1, 3, 5, 0, 1, 1, 2, 195, 169, 0, 6, 1, 2, 2, 0, 1];
}

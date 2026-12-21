//! Chunks: a stretch of a log's history as bytes. One chunk is what a
//! save appends to a file, and what a replica sends another to sync, so a
//! chunk stands alone: it names its own agents, and refers to events before
//! it by agent and sequence number.
//!
//! ```text
//! chunk     = compression (byte, 0: none), agents, runs, [containers],
//!             [extension]
//! agents    = count, then each name (length, UTF-8)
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
//!                         (undone for good), a move, or an undo of a
//!                         move (a redo) (#30), that its event saw (#9)
//!             3 move:     pos, count, to   (one event: moves don't run)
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
//!             6 aside:    an extension (see `ext.rs`): the event as JSON,
//!                         one event per run, the events it names by
//!                         agent name and seq. Ranges (#32): {"range_add":
//!                         {"start", "end", "tag"}} or {"range_set":
//!                         {"range", "tag"}}. Comments (#33):
//!                         {"comment_add": {"start", "end"}},
//!                         {"comment_set": {"comment", "state"}}, and a
//!                         body's edits, a character each:
//!                         {"body_insert": {"comment", "pos", "item"}},
//!                         {"body_delete": {"comment", "pos"}}. A
//!                         re-pin (#85): {"repin": {"link", "start",
//!                         "end"}}, a comment or range pinned to other
//!                         inserts
//!             7 set:      key (length, UTF-8), value (see `value.rs`):
//!                         one write to a map (#70), one event per run
//!             8 remove:   key: one write to a map
//!             9 values:   pos, count, then each value (see `value.rs`): a
//!                         list's inserts (#82), as op 0 is a text's;
//!                         only with a list target. A new map among them
//!                         (tag 9, kind 1) is a tree's node (#71), made by
//!                         its insert; no other new container
//!             (other kinds are reserved for other kinds of event)
//! containers = only if a run has a target (#69): count, then each the
//!             event that made the container, as a table ref
//! table ref = varint v: v even, the chunk's (v / 2)-th event, counting
//!             from its first; v odd, agent v / 2 (into agents), then its
//!             seq
//! extension = what the chunk carries beside its runs, as JSON (see
//!             `ext.rs`); only when there's something in it. So far:
//!             "steps" (#14): for each agent, by name, the seqs where its
//!             steps end, in order. The ends listed are those of the
//!             agent's events in the chunk, and the one just before them
//!             (a step left open by the last save, closed since). An
//!             agent's events after its last end are an open step.
//!             "labels" (#84): for each agent, by name, the actions of
//!             the steps whose ends "steps" carries, by end seq, each
//!             {"code", "text"?, "data"?}: a stable id the app picks
//!             (currens never reads it), display text, and a small JSON
//!             object. Set when the step was made; one already held never
//!             changes. "agents" (#84): for each agent with events in the
//!             chunk, by name, {"user"}: the app's id for who it writes
//!             for; the first held stays. Older readers ignore both.
//! target    = varint, never 0: an index into the chunk's container table,
//!             plus one (#69). With no target, a run edits the document's
//!             root that suits its op: the root text (ops 0–6), or the root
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
//! referring to it; an undo's target is a delete, a move, or an undo of a
//! move. (Older readers refuse an undo of anything but a delete, so they
//! refuse chunks that undo moves cleanly.) Events the log
//! already has are skipped, so a chunk can be applied twice. Checking that
//! an event's position fits its document is left to the walk (adversarial
//! peers are M4's later work).

use std::collections::{BTreeMap, BTreeSet};
use std::ops::Range;

use crate::codec::{
    Codec, DecodeError, get_str, get_usize, get_varint, put_str, put_usize, put_varint,
};

use crate::ext::{self, AsideJson, ChunkExt, Named};
use crate::oplog::Log;
use crate::fast::{FastMap, FastSet};
use crate::oplog::{AgentId, Aside, Kind, Lv, Op, OpLog, RunOp, normalize};
use crate::key::Key;
use crate::trees::TreeParent;
use crate::value::{ContainerKind, Value};

const INSERT: u64 = 0;
const DELETE: u64 = 1;
const UNDO: u64 = 2;
const MOVE: u64 = 3;
const MARK: u64 = 4;
const COPY: u64 = 5;
const ASIDE: u64 = 6;
const SET: u64 = 7;
const REMOVE: u64 = 8;
const VALUES: u64 = 9;
const TREE: u64 = 10;

// Encoding and decoding mirror each other, step by step:
//
// | step                    | writes              | reads               |
// |-------------------------|---------------------|---------------------|
// | the whole chunk         | `encode_events`     | `parse_chunk`       |
// | compression byte        | (a 0)               | `get_compression`   |
// | the agent table         | `put_agents`        | `get_agents`        |
// | one run                 | `Writer::put_run`   | `get_run`           |
// | a run's seq             | `Seqs::put`         | `Seqs::get`         |
// | one reference           | `Writer::put_ref`   | `get_ref`           |
// | one run's op, by kind   | `Writer::put_op`    | `get_op`            |
// | the target              | (none: text only)   | `get_target`        |
//
// `decode_chunk` then checks the parsed runs against this log
// (`Planner`) before it adds anything (`apply`).

/// A reference to an event, as read: in this chunk, or from before it.
#[derive(Clone, Copy)]
enum Ref {
    Back(usize),
    Before { agent: usize, seq: u64 },
}

enum RawOp<T> {
    Insert { pos: usize, items: Vec<T> },
    Delete { pos: usize, len: usize },
    Undo { targets: Vec<Ref> },
    Move { pos: usize, len: usize, to: usize },
    Mark { pos: usize, level: u8 },
    /// Sources as (the first, how many of its agent's from there).
    Copy { pos: usize, len: usize, sources: Vec<(Ref, usize)> },
    Aside(AsideJson),
    Set { key: String, value: RawValue },
    Remove { key: String },
    Values { pos: usize, values: Vec<RawValue> },
    /// A tree's move (#115): its node (`None`: a new one), its parent, and
    /// its key's digits.
    Tree { node: Option<Ref>, parent: RawParent, key: Vec<u64> },
}

/// A tree move's parent, as read.
enum RawParent {
    Root,
    Node(Ref),
    Trash,
}

/// A value as read: a reference not yet resolved.
enum RawValue {
    Value(Value),
    Ref(Ref),
}

struct RawRun<T> {
    agent: usize,
    seq: u64,
    parents: Vec<Ref>,
    /// The container it edits, as an index into the chunk's table.
    target: Option<usize>,
    op: RawOp<T>,
}

impl<T> RawRun<T> {
    fn len(&self) -> usize {
        match &self.op {
            RawOp::Insert { items, .. } => items.len(),
            RawOp::Values { values, .. } => values.len(),
            RawOp::Delete { len, .. } | RawOp::Copy { len, .. } => *len,
            RawOp::Undo { targets } => targets.len(),
            RawOp::Move { .. }
            | RawOp::Mark { .. }
            | RawOp::Aside(_)
            | RawOp::Set { .. }
            | RawOp::Remove { .. }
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

impl<T: Clone + Codec> OpLog<T> {









    /// Adds the events of a chunk (one [`encode_chunk`](Self::encode_chunk)
    /// wrote) that this log doesn't have yet. Returns how many were new.
    ///
    /// Everything is checked first: if the chunk is malformed, or refers
    /// to events this log doesn't have, nothing is added.
    pub fn decode_chunk(&mut self, mut bytes: &[u8]) -> Result<usize, DecodeError> {
        let input = &mut bytes;
        let (names, runs, table, side) = parse_chunk::<T>(input)?;
        let steps = get_steps(&side, &names)?;
        // A name (#84) is for a step end the chunk carries.
        let mut labels: Vec<(usize, u64, crate::Action)> = Vec::new();
        for (agent, named) in &side.labels {
            let a = names
                .iter()
                .position(|n| n == agent)
                .ok_or(DecodeError::Invalid("a step's name for an agent the chunk doesn't name"))?;
            let ends = steps.iter().find(|(x, _)| *x == a).map(|(_, e)| e.as_slice()).unwrap_or(&[]);
            for (&end, name) in named {
                if !ends.contains(&end) {
                    return Err(DecodeError::Invalid("a step's name for an end the chunk doesn't carry"));
                }
                labels.push((a, end, name.clone()));
            }
        }
        // Who an agent writes for (#84), for an agent the chunk names.
        for agent in side.agents.keys() {
            if !names.contains(agent) {
                return Err(DecodeError::Invalid("a user for an agent the chunk doesn't name"));
            }
        }
        let mut planner = Planner::new(self.view(), &names, table);
        let mut planned = Vec::new();
        for run in runs {
            planned.extend(planner.plan_run(run)?);
        }
        // A step ends at an event this log has, or the chunk brings.
        for (agent, ends) in &steps {
            if ends.iter().any(|&e| e >= planner.next_seq[*agent]) {
                return Err(DecodeError::Invalid("a step end past the agent's events"));
            }
        }
        let next = planner.next;
        let added = next - self.len();
        self.apply(&names, planned);
        debug_assert_eq!(self.len(), next, "planned numbering");
        for (agent, ends) in steps {
            let id = self.agent(&names[agent]);
            self.step_ends[id.index()].extend(ends);
        }
        for (agent, end, name) in labels {
            let id = self.agent(&names[agent]);
            // Set when the step was made, never changed: the first wins.
            self.step_names[id.index()].entry(end).or_insert(name);
        }
        for (agent, about) in &side.agents {
            let id = self.agent(agent);
            self.set_user(id, &about.user);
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

impl<'a, T: Clone + Codec> Log<'a, T> {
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
        let spans = Spans::new(spans, self.len());
        let pieces = self.pieces(&spans);
        let agents = self.chunk_agents(&pieces, &spans);
        let mut containers = ContainerTable::default();
        for (r, _) in &pieces {
            if let Some(c) = self.run(*r).target {
                containers.name(c);
            }
        }
        out.push(0); // No compression.
        self.put_agents(out, &agents.agents);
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
        let steps = self.chunk_steps(&pieces, &agents);
        // Each carried end's action (#84), beside it.
        let names = steps
            .iter()
            .filter_map(|(agent, ends)| {
                let id = self.agent_by_name(agent).expect("a named agent");
                let named: BTreeMap<u64, crate::Action> = ends
                    .iter()
                    .filter_map(|&e| Some((e, self.step_name(id, e)?.clone())))
                    .collect();
                (!named.is_empty()).then(|| (agent.clone(), named))
            })
            .collect();
        // Who each agent with events here writes for (#84), if known.
        let users = pieces
            .iter()
            .map(|(r, _)| self.run(*r).agent)
            .filter_map(|a| {
                let user = self.user(a)?;
                Some((self.agent_name(a).to_string(), ext::AgentExt { user: user.to_string() }))
            })
            .collect();
        let side = ChunkExt { steps, labels: names, agents: users };
        if !side.is_empty() {
            ext::put_json(out, &side);
        }
    }

    /// The step ends of the chunk's events (and the one just before each
    /// agent's first, a step left open by the last save), by agent name:
    /// what the chunk's extension carries for #14. Mirrors [`get_steps`].
    fn chunk_steps(&self, pieces: &[Piece], agents: &AgentTable) -> BTreeMap<String, Vec<u64>> {
        let mut steps: BTreeMap<String, BTreeSet<u64>> = BTreeMap::new();
        for (r, range) in pieces {
            let run = self.run(*r);
            let first = run.seq + (range.start - run.start) as u64;
            let last = first + range.len() as u64 - 1;
            let ends = &self.step_ends[run.agent.index()];
            let found: Vec<u64> = ends.range(first.saturating_sub(1)..=last).copied().collect();
            if !found.is_empty() {
                steps
                    .entry(self.agent_name(agents.agents[agents.index[&run.agent]]).to_string())
                    .or_default()
                    .extend(found);
            }
        }
        steps.into_iter().map(|(name, ends)| (name, ends.into_iter().collect())).collect()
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
                    agents.name(self.run_of(lv).agent);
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
                RunOp::Undo { target } => outside(target),
                RunOp::Insert { .. } => {
                    for (source, _) in self.copy_sources(range.clone()) {
                        outside(source);
                    }
                }
                RunOp::List => match *run.list.expect("a list's run") {
                    RunOp::Insert { ref items, .. } => {
                        for (source, _) in self.copy_sources(range.clone()) {
                            outside(source);
                        }
                        for v in &items[range.start - run.start..range.end - run.start] {
                            if let Value::Ref(lv) = v {
                                outside(*lv);
                            }
                        }
                    }
                    RunOp::Undelete { target, .. } => {
                        for t in target + (range.start - run.start)..target + (range.end - run.start) {
                            outside(t);
                        }
                    }
                    RunOp::Undo { target } => outside(target),
                    _ => {}
                },
                RunOp::Set { value: Value::Ref(lv), .. } => outside(lv),
                RunOp::Tree { node, parent, .. } => {
                    if let Some(n) = node {
                        outside(n);
                    }
                    if let TreeParent::Node(p) = parent {
                        outside(p);
                    }
                }
                _ => {}
            }
        }
        agents
    }

    /// Writes the agent table: a count, then each name.
    fn put_agents(&self, out: &mut Vec<u8>, agents: &[AgentId]) {
        put_usize(out, agents.len());
        for &agent in agents {
            put_str(out, self.agent_name(agent));
        }
    }

    /// The parents of event `first`, the first of a piece of run `r`.
    fn piece_parents(&self, r: usize, first: Lv) -> Vec<Lv> {
        let run = self.run(r);
        if first == run.start {
            run.parents.clone()
        } else {
            vec![first - 1]
        }
    }
}

/// Writes a chunk's runs: the log, the events the chunk carries, and the
/// agents it names.
struct Writer<'a, T> {
    log: Log<'a, T>,
    spans: &'a Spans,
    agents: &'a AgentTable,
    containers: &'a ContainerTable,
}

impl<T: Clone + Codec> Writer<'_, T> {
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
            self.put_list_op(out, op, k..k + range.len(), first, target);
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

    /// Writes a value (see `value.rs`). Mirrors [`get_value`].
    fn put_value(&self, out: &mut Vec<u8>, value: &Value, first: usize) {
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
                self.put_ref(out, *lv, first);
            }
            Value::New(kind) => {
                out.push(9);
                put_varint(out, kind.code());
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

    /// Writes events `ks` of a list's run (#82): its value inserts, or as
    /// [`put_op`](Self::put_op) does, its deletes, undeletes and undos.
    fn put_list_op(&self, out: &mut Vec<u8>, op: &RunOp<Value>, ks: Range<usize>, first: usize, target: Option<usize>) {
        match op {
            RunOp::Insert { pos, items } => {
                self.put_tag(out, VALUES, target);
                put_usize(out, pos + ks.start);
                put_usize(out, ks.len());
                for v in &items[ks] {
                    self.put_value(out, v, first);
                }
            }
            op => self.put_op(out, &op.clone().retype(), ks, first, target),
        }
    }

    /// Writes events `ks` (counted from the run's first) of a run's op: its
    /// tag, then its fields. Mirrors [`get_op`].
    fn put_op(&self, out: &mut Vec<u8>, op: &RunOp<T>, ks: Range<usize>, first: usize, target: Option<usize>) {
        match op {
            RunOp::Insert { pos, items } => {
                self.put_tag(out, INSERT, target);
                put_usize(out, pos + ks.start);
                put_usize(out, ks.len());
                T::encode_run(&items[ks], out);
            }
            RunOp::Delete { pos, .. } => {
                self.put_tag(out, DELETE, target);
                put_usize(out, *pos);
                put_usize(out, ks.len());
            }
            RunOp::Undelete { target: undone, .. } => {
                self.put_tag(out, UNDO, target);
                put_usize(out, ks.len());
                for k in ks {
                    self.put_ref(out, undone + k, first);
                }
            }
            RunOp::Undo { target: undone } => {
                self.put_tag(out, UNDO, target);
                put_usize(out, 1);
                self.put_ref(out, *undone, first);
            }
            RunOp::Aside(aside) => {
                self.put_tag(out, ASIDE, target);
                ext::put_json(out, &self.aside_json(aside));
            }
            RunOp::Set { key, value } => {
                self.put_tag(out, SET, target);
                put_str(out, key);
                self.put_value(out, value, first);
            }
            RunOp::Remove { key } => {
                self.put_tag(out, REMOVE, target);
                put_str(out, key);
            }
            RunOp::Tree { node, parent, key } => {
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
            RunOp::List | RunOp::Foreign => unreachable!("a placeholder is never written"),
            RunOp::Move { pos, len, to } => {
                self.put_tag(out, MOVE, target);
                put_usize(out, *pos);
                put_usize(out, *len);
                put_usize(out, *to);
            }
            RunOp::Mark { pos, level } => {
                self.put_tag(out, MARK, target);
                put_usize(out, *pos);
                put_usize(out, *level as usize);
            }
        }
    }

    /// `lv` named for side data: its agent's name and seq.
    fn named(&self, lv: Lv) -> Named {
        let run = self.log.run_of(lv);
        Named {
            agent: self.log.agent_name(run.agent).to_string(),
            seq: run.seq + (lv - run.start) as u64,
        }
    }

    /// An aside as its run carries it. Mirrors [`Planner::aside`].
    fn aside_json(&self, aside: &Aside) -> AsideJson {
        match aside {
            Aside::RangeAdd { start, end, tag } => AsideJson::RangeAdd {
                start: self.named(*start),
                end: self.named(*end),
                tag: tag.clone(),
            },
            Aside::RangeSet { range, tag } => AsideJson::RangeSet {
                range: self.named(*range),
                tag: tag.clone(),
            },
            Aside::CommentAdd { start, end } => AsideJson::CommentAdd {
                start: self.named(*start),
                end: self.named(*end),
            },
            Aside::CommentSet { comment, state } => AsideJson::CommentSet {
                comment: self.named(*comment),
                state: *state,
            },
            Aside::BodyInsert { comment, pos, item } => AsideJson::BodyInsert {
                comment: self.named(*comment),
                pos: *pos,
                item: *item,
            },
            Aside::Repin { link, start, end } => AsideJson::Repin {
                link: self.named(*link),
                start: self.named(*start),
                end: self.named(*end),
            },
            Aside::BodyDelete { comment, pos } => AsideJson::BodyDelete {
                comment: self.named(*comment),
                pos: *pos,
            },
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
enum PlannedOp<T> {
    Run(RunOp<T>),
    /// A list's value inserts (#82), at `pos`.
    Values { pos: usize, values: Vec<Value> },
    Undos(Vec<Op<T>>),
    /// A paste: inserts at `pos`, each copying its source.
    Copy { pos: usize, sources: Vec<Lv> },
}

/// A run of a chunk with the events this log has already left out: the
/// agent (into the chunk's names), its first new seq, its parents, its op.
struct PlannedRun<T> {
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
struct Planner<'a, T> {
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
    /// The chunk's agents' names, for events side data names.
    names: &'a [String],
    /// Each agent's new runs so far: first seq, first number, length.
    planned: Vec<Vec<(u64, Lv, usize)>>,
    /// The new events that add a range, for a range set to name.
    new_ranges: FastSet<Lv>,
    /// The new events that add a comment, for its later events to name.
    new_comments: FastSet<Lv>,
    /// The chunk's container table (#69), as read.
    table: Vec<TableRef>,
    /// The container each new event edits so far.
    new_targets: Vec<Option<Lv>>,
    /// The new events that make a container, and its kind.
    new_containers: FastMap<Lv, ContainerKind>,
    /// The tree nodes the chunk makes (#115).
    new_nodes: FastSet<Lv>,
}

impl<'a, T: Clone> Planner<'a, T> {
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
            names,
            planned: vec![Vec::new(); names.len()],
            new_ranges: Default::default(),
            new_comments: Default::default(),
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
                            | RawOp::Move { .. }
                            | RawOp::Mark { .. }
                            | RawOp::Copy { .. }
                            | RawOp::Aside(_)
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
                    Op::Undelete { target } | Op::Undo { target } => target,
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
            RawOp::Delete { pos, .. } => {
                self.new_kinds.extend(std::iter::repeat_n(Kind::Delete, n));
                PlannedOp::Run(RunOp::Delete { pos, len: n })
            }
            RawOp::Move { pos, len, to } => {
                self.new_kinds.push(Kind::Move);
                PlannedOp::Run(RunOp::Move { pos, len, to })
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
            RawOp::Aside(json) => {
                let lv = self.next - 1;
                let aside = self.aside(json, lv, target)?;
                match aside {
                    Aside::RangeAdd { .. } => {
                        self.new_ranges.insert(lv);
                    }
                    Aside::CommentAdd { .. } => {
                        self.new_comments.insert(lv);
                    }
                    _ => {}
                }
                self.new_kinds.push(Kind::Aside);
                PlannedOp::Run(RunOp::Aside(aside))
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
                PlannedOp::Run(RunOp::Set { key, value })
            }
            RawOp::Remove { key } => {
                self.new_kinds.push(Kind::Remove);
                PlannedOp::Run(RunOp::Remove { key })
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
                PlannedOp::Run(RunOp::Tree { node, parent, key })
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
                    let (op, kind) = match self.kind(target) {
                        Some(Kind::Delete) => (Op::Undelete { target }, Kind::Undelete),
                        Some(Kind::Move | Kind::Undo) => (Op::Undo { target }, Kind::Undo),
                        _ => {
                            return Err(DecodeError::Invalid(
                                "an undo of something not a delete, a move or an undo of a move",
                            ));
                        }
                    };
                    self.new_kinds.push(kind);
                    ops.push(op);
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

    /// The event side data names: in the log, or new in this chunk.
    fn named(&self, named: &Named) -> Result<Lv, DecodeError> {
        let Some(i) = self.names.iter().position(|n| *n == named.agent) else {
            // An agent the chunk doesn't name: one the log has.
            return self
                .log
                .agent_by_name(&named.agent)
                .and_then(|a| self.log.find(a, named.seq))
                .ok_or(DecodeError::Invalid("an event this log doesn't have"));
        };
        self.lv_of(i, named.seq)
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

    /// An aside as event `lv` in text `text`, from its JSON: what it names
    /// must be earlier and in the same text, a range's ends inserts, a
    /// range set's range a range. Mirrors [`Writer::aside_json`].
    fn aside(&self, json: AsideJson, lv: Lv, text: Option<Lv>) -> Result<Aside, DecodeError> {
        let earlier = |named: &Named, ok: &dyn Fn(Lv) -> bool, what| {
            let at = self.named(named)?;
            if at < lv && ok(at) && self.target_of(at) == text { Ok(at) } else { Err(DecodeError::Invalid(what)) }
        };
        let insert = |at: Lv| self.kind(at) == Some(Kind::Insert);
        let range = |at: Lv| {
            if at < self.log.len() {
                matches!(self.log.run_of(at).op, RunOp::Aside(Aside::RangeAdd { .. }))
            } else {
                self.new_ranges.contains(&at)
            }
        };
        let comment = |at: Lv| {
            if at < self.log.len() {
                matches!(self.log.run_of(at).op, RunOp::Aside(Aside::CommentAdd { .. }))
            } else {
                self.new_comments.contains(&at)
            }
        };
        let not_comment = "an event about a comment that isn't an earlier comment";
        Ok(match json {
            AsideJson::RangeAdd { start, end, tag } => Aside::RangeAdd {
                start: earlier(&start, &insert, "a range's end that isn't an earlier insert")?,
                end: earlier(&end, &insert, "a range's end that isn't an earlier insert")?,
                tag,
            },
            AsideJson::RangeSet { range: r, tag } => Aside::RangeSet {
                range: earlier(&r, &range, "a range set of something not an earlier range")?,
                tag,
            },
            AsideJson::CommentAdd { start, end } => Aside::CommentAdd {
                start: earlier(&start, &insert, "a comment's end that isn't an earlier insert")?,
                end: earlier(&end, &insert, "a comment's end that isn't an earlier insert")?,
            },
            AsideJson::CommentSet { comment: c, state } => Aside::CommentSet {
                comment: earlier(&c, &comment, not_comment)?,
                state,
            },
            AsideJson::BodyInsert { comment: c, pos, item } => Aside::BodyInsert {
                comment: earlier(&c, &comment, not_comment)?,
                pos,
                item,
            },
            AsideJson::BodyDelete { comment: c, pos } => Aside::BodyDelete {
                comment: earlier(&c, &comment, not_comment)?,
                pos,
            },
            AsideJson::Repin { link, start, end } => Aside::Repin {
                link: earlier(
                    &link,
                    &|at| comment(at) || range(at),
                    "a re-pin of something not an earlier comment or range",
                )?,
                start: earlier(&start, &insert, "a re-pin's end that isn't an earlier insert")?,
                end: earlier(&end, &insert, "a re-pin's end that isn't an earlier insert")?,
            },
        })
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

/// A chunk as read: its agents' names, its runs, and what it carries
/// beside them.
type Parsed<T> = (Vec<String>, Vec<RawRun<T>>, Vec<TableRef>, ChunkExt);

/// A container table entry, as read: an event of the chunk by its place
/// in it, or one from before.
#[derive(Clone, Copy)]
enum TableRef {
    Chunk(usize),
    Before { agent: usize, seq: u64 },
}

/// Reads a chunk's agents and runs. Mirrors
/// [`encode_events`](OpLog::encode_events).
fn parse_chunk<T: Codec>(input: &mut &[u8]) -> Result<Parsed<T>, DecodeError> {
    get_compression(input)?;
    let names = get_agents(input)?;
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
    let side = ext::get_trailing(input, "bytes after the chunk")?;
    Ok((names, runs, table, side))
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

/// Reads a value. Mirrors [`Writer::put_value`].
fn get_value(input: &mut &[u8]) -> Result<RawValue, DecodeError> {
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
pub(crate) fn dump_chunk<T: Codec + serde::Serialize>(
    mut body: &[u8],
) -> Result<serde_json::Value, DecodeError> {
    use serde_json::{Value, json};
    let (names, runs, table, side) = parse_chunk::<T>(&mut body)?;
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
            RawOp::Delete { pos, len } => json!({"delete": {"pos": pos, "count": len}}),
            RawOp::Undo { targets } => json!({"undo": {
                "targets": targets.iter().map(spell).collect::<Result<Vec<_>, _>>()?
            }}),
            RawOp::Move { pos, len, to } => json!({"move": {"pos": pos, "count": len, "to": to}}),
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
            RawOp::Aside(aside) => json!({"aside": aside}),
            RawOp::Set { key, value } => json!({"set": {"key": key, "value": match value {
                RawValue::Ref(r) => json!({"ref": spell(r)?}),
                RawValue::Value(v) => value_json(v),
            }}}),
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
    let mut chunk = json!({"agents": names, "runs": out});
    if !side.is_empty() {
        chunk["extension"] = serde_json::to_value(&side).expect("side data is JSON");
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

/// The step ends a chunk carries, checked against its agents: each named
/// in the chunk, in order. Mirrors [`OpLog::chunk_steps`].
fn get_steps(side: &ChunkExt, names: &[String]) -> Result<Vec<(usize, Vec<u64>)>, DecodeError> {
    side.steps
        .iter()
        .map(|(name, ends)| {
            let agent = names
                .iter()
                .position(|n| n == name)
                .ok_or(DecodeError::Invalid("step ends for an agent the chunk doesn't name"))?;
            if !ends.windows(2).all(|w| w[0] < w[1]) {
                return Err(DecodeError::Invalid("step ends out of order"));
            }
            Ok((agent, ends.clone()))
        })
        .collect()
}

/// Reads the compression byte: only 0, none, so far.
fn get_compression(input: &mut &[u8]) -> Result<(), DecodeError> {
    match u8::decode(input)? {
        0 => Ok(()),
        _ => Err(DecodeError::Invalid("an unknown compression")),
    }
}

/// Reads the agent table. Mirrors [`OpLog::put_agents`].
fn get_agents(input: &mut &[u8]) -> Result<Vec<String>, DecodeError> {
    let n = get_usize(input)?;
    let mut names = Vec::with_capacity(n.min(input.len()));
    for _ in 0..n {
        names.push(get_str(input)?.to_string());
    }
    Ok(names)
}

/// Reads one run. Mirrors [`Writer::put_run`].
fn get_run<T: Codec>(input: &mut &[u8], seqs: &mut Seqs) -> Result<RawRun<T>, DecodeError> {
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
fn get_op<T: Codec>(input: &mut &[u8]) -> Result<(Option<usize>, RawOp<T>), DecodeError> {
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
        },
        UNDO => RawOp::Undo {
            targets: get_refs(input)?,
        },
        MOVE => RawOp::Move {
            pos: get_usize(input)?,
            len: get_usize(input)?,
            to: get_usize(input)?,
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
        ASIDE => RawOp::Aside(ext::get_json(input)?),
        SET => RawOp::Set {
            key: get_str(input)?.to_string(),
            value: get_value(input)?,
        },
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
                values.push(get_value(input)?);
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
        // compression, agents, "a", runs, agent, seq, parents, tag, pos, count, "x"
        assert_eq!(out, [0, 1, 1, b'a', 1, 0, 0, 0, 0, 0, 1, 1, b'x']);
        out
    }

    const TAG: usize = 8;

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

    /// A chunk carrying side data a later version wrote still reads.
    #[test]
    fn a_chunks_unknown_side_data_is_ignored() {
        let mut bytes = one_insert();
        ext::put_json(&mut bytes, &serde_json::json!({"later": true}));
        let mut log = OpLog::<char>::new();
        assert_eq!(log.decode_chunk(&bytes), Ok(1));
    }

    #[test]
    fn bytes_after_a_chunks_extension_are_refused() {
        let mut bytes = one_insert();
        ext::put_json(&mut bytes, &serde_json::json!({}));
        bytes.push(0);
        let mut log = OpLog::<char>::new();
        assert_eq!(
            log.decode_chunk(&bytes),
            Err(DecodeError::Invalid("bytes after the chunk"))
        );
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
        let mut c = vec![0, 2, 1, b'a', 1, b'b', 3];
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
mod move_tests {
    use crate::oplog::OpLog;

    /// A chunk holding a move reads back as the same events.
    #[test]
    fn a_move_round_trips() {
        let mut log = OpLog::<char>::new();
        let a = log.agent("a");
        let v = log.add_insert(None, a, &[], 0, "abcdef".chars());
        let v = log.add_move(None, a, &v, 1..3, 5);
        log.add_insert(None, a, &v, 0, "x".chars());
        let mut bytes = Vec::new();
        log.view().encode_chunk(0..log.len(), &mut bytes);
        let mut back = OpLog::<char>::new();
        assert_eq!(back.decode_chunk(&bytes), Ok(log.len()));
        for lv in 0..log.len() {
            assert_eq!(
                format!("{:?}", back.view().event(lv)),
                format!("{:?}", log.view().event(lv))
            );
        }
        assert_eq!(back.view().checkout(back.version()), log.view().checkout(log.version()));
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
        let v = log.add_move(None, a, &both, 0..3, 7);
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
    const ALL: &[u8] = &[0, 2, 5, 97, 108, 105, 99, 101, 3, 98, 111, 98, 8, 0, 0, 0, 0, 0, 11, 11, 104, 101, 108, 108, 111, 32, 119, 111, 114, 108, 100, 0, 0, 1, 2, 2, 2, 3, 1, 0, 1, 8, 0, 11, 2, 2, 33, 63, 1, 0, 1, 2, 8, 0, 2, 0, 0, 2, 8, 2, 6, 0, 3, 7, 1, 0, 1, 2, 4, 3, 14, 12, 10, 1, 0, 1, 2, 0, 1, 1, 2, 195, 169, 0, 0, 1, 2, 2, 0, 1];
    #[rustfmt::skip]
    const GAPS: &[u8] = &[0, 2, 5, 97, 108, 105, 99, 101, 3, 98, 111, 98, 5, 0, 6, 1, 1, 2, 0, 3, 6, 6, 108, 111, 32, 119, 111, 114, 0, 6, 1, 1, 11, 2, 2, 2, 1, 0, 1, 1, 10, 0, 11, 1, 1, 33, 1, 10, 1, 3, 5, 0, 1, 1, 2, 195, 169, 0, 2, 1, 2, 2, 0, 1];
}

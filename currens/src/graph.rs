//! The causal graph (#115): every event a replica knows, by who made it
//! and what it came after, and nothing about what it does. Who wrote
//! what, the version, what's concurrent with what, and each writer's undo
//! steps all live here; what an event does is its container's.
//!
//! Events are numbered locally (`Lv`) in the order this replica learned
//! them, always parents first, and kept as runs: one agent's consecutive
//! events, each the only child of the one before, are one entry.

use std::collections::{BTreeMap, BTreeSet, BinaryHeap, HashMap, HashSet};
use std::ops::Range;

use crate::action::Action;
use crate::oplog::{AgentId, Lv, normalize};

/// One agent's consecutive events, each right after the last: the first
/// has `parents`, every other has the one before it.
#[derive(Clone, Debug)]
pub(crate) struct Entry {
    pub(crate) agent: AgentId,
    pub(crate) seq: u64,
    pub(crate) start: Lv,
    pub(crate) len: usize,
    pub(crate) parents: Vec<Lv>,
    /// The first event's Lamport time; each after it is one more.
    pub(crate) lamport: u64,
}

impl Entry {
    pub(crate) fn len(&self) -> usize {
        self.len
    }

    pub(crate) fn end(&self) -> Lv {
        self.start + self.len
    }
}

/// Every event a replica knows, as a graph: see the module docs.
#[derive(Clone, Debug, Default)]
pub struct Graph {
    pub(crate) agents: Vec<String>,
    pub(crate) by_name: HashMap<String, AgentId>,
    pub(crate) next_seq: Vec<u64>,
    /// In local-version order, covering every event.
    pub(crate) entries: Vec<Entry>,
    /// Per agent, by the seq each stretch starts at: where in this graph
    /// the agent's events are, as `(first local version, how many)`.
    pub(crate) spans: Vec<BTreeMap<u64, (Lv, usize)>>,
    /// The events nothing else came after: the version of everything.
    pub(crate) frontier: Vec<Lv>,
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
    pub(crate) naming: Vec<Option<Action>>,
    /// Per agent, the user it writes for (#84), once known: the first one
    /// held, never changed.
    pub(crate) users: Vec<Option<String>>,
    /// Per agent, how deep in [`begin_group`](Self::begin_group)s it is
    /// here: this replica's, never sent.
    pub(crate) depth: Vec<u32>,
}

impl Graph {
    pub fn new() -> Self {
        Self::default()
    }

    /// Brings this graph, a copy of `other` up to its entry `from` (as a
    /// container's projected log keeps one), up to `other`: the entries
    /// from `from` on, again, as the last may have grown since. What a
    /// merge reads is kept whole; the steps (#14, #84), which it doesn't,
    /// aren't copied.
    pub(crate) fn catch_up(&mut self, other: &Graph, from: usize) {
        self.entries.truncate(from);
        self.entries.extend_from_slice(&other.entries[from..]);
        let start = other.entries.get(from).map_or(other.len(), |e| e.start);
        self.spans.resize_with(other.spans.len(), Default::default);
        for (a, spans) in other.spans.iter().enumerate() {
            // The stretch each agent had going at `start`, and every after:
            // an agent's events are numbered in the order of its seqs, so
            // this looks back only over what's new.
            let first = spans
                .iter()
                .rev()
                .find(|(_, (lv, _))| *lv < start)
                .map_or(0, |(&seq, _)| seq);
            for (&seq, &span) in spans.range(first..) {
                self.spans[a].insert(seq, span);
            }
        }
        self.agents.clone_from(&other.agents);
        self.by_name.clone_from(&other.by_name);
        self.next_seq.clone_from(&other.next_seq);
        self.frontier.clone_from(&other.frontier);
        self.naming.clone_from(&other.naming);
        self.users.clone_from(&other.users);
        self.depth.clone_from(&other.depth);
        self.step_ends.resize_with(other.step_ends.len(), Default::default);
        self.step_names.resize_with(other.step_names.len(), Default::default);
    }

    pub(crate) fn entry_of(&self, lv: Lv) -> &Entry {
        &self.entries[self.entry_index(lv)]
    }

    /// Whether `agent`'s event `seq`, after `parents`, carries on the last
    /// entry: its agent's next, right after it.
    pub(crate) fn continues(&self, agent: AgentId, seq: u64, parents: &[Lv]) -> bool {
        self.entries.last().is_some_and(|e| {
            e.agent == agent && e.seq + e.len as u64 == seq && parents.len() == 1 && parents[0] + 1 == e.end()
        })
    }

    /// Adds `len` events of `agent`'s from `seq` on, each the only child
    /// of the one before, the first after `parents`: carrying on the last
    /// entry if `extend` (see [`continues`](Self::continues)). Returns the
    /// first's number.
    pub(crate) fn add(&mut self, agent: AgentId, seq: u64, parents: Vec<Lv>, len: usize, extend: bool) -> Lv {
        let lv = self.len();
        debug_assert!(len > 0 && parents.iter().all(|&p| p < lv));
        debug_assert!(self.find(agent, seq).is_none(), "new events");
        let next = &mut self.next_seq[agent.index()];
        *next = (*next).max(seq + len as u64);
        // A frontier entry is a parent of these events or still a
        // frontier entry: it has nothing after it, so it can't be a deeper
        // ancestor.
        self.frontier.retain(|f| !parents.contains(f));
        self.frontier.push(lv + len - 1);
        self.frontier.sort_unstable();
        if extend {
            debug_assert!(self.continues(agent, seq, &parents));
            let e = self.entries.last_mut().expect("checked by continues");
            e.len += len;
            let span = self.spans[agent.index()]
                .get_mut(&e.seq)
                .expect("an entry's agent has a span for it");
            span.1 += len;
        } else {
            let lamport = self.lamport_after(&parents);
            self.entries.push(Entry { agent, seq, start: lv, len, parents, lamport });
            self.spans[agent.index()].insert(seq, (lv, len));
        }
        lv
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

    /// The agent with this name, if this log has one.
    pub fn agent_by_name(&self, name: &str) -> Option<AgentId> {
        self.by_name.get(name).copied()
    }

    pub fn agent_name(&self, agent: AgentId) -> &str {
        &self.agents[agent.0 as usize]
    }

    /// How many events this log knows.
    pub fn len(&self) -> usize {
        self.entries.last().map_or(0, Entry::end)
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// How many runs the events are stored as.
    pub fn runs(&self) -> usize {
        self.entries.len()
    }

    /// The version holding every event this log knows.
    pub fn version(&self) -> &[Lv] {
        &self.frontier
    }

    pub(crate) fn entry_index(&self, lv: Lv) -> usize {
        let i = self.entries.partition_point(|r| r.start <= lv) - 1;
        debug_assert!(lv < self.entries[i].end(), "event {lv} isn't in the log");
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
                    end = self.entry_of(lv).end();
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
        let mut upto = vec![0; self.entries.len()];
        let mut stack: Vec<Lv> = version.to_vec();
        while let Some(lv) = stack.pop() {
            let r = self.entry_index(lv);
            let run = &self.entries[r];
            let want = lv - run.start + 1;
            if want <= upto[r] {
                continue;
            }
            if upto[r] == 0 {
                stack.extend(&run.parents);
            }
            upto[r] = want;
        }
        self.entries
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
        let run = self.entry_of(lv);
        let (first, previous) = if lv == run.start {
            (&run.parents[..], None)
        } else {
            (&[][..], Some(lv - 1))
        };
        first.iter().copied().chain(previous)
    }


    /// Whether every event in `events` (in order, parents first) includes
    /// every event in `base`. Each event's share of `base` is what its
    /// parents include, so one pass in order settles it.
    pub(crate) fn all_include(&self, events: &[Lv], base: &[Lv]) -> bool {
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
            let run = self.entry_of(lv);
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
        let run = self.entry_of(lv);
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
            let run = self.entry_of(x);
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
        let run = self.entry_of(lv);
        (
            &self.agents[run.agent.0 as usize],
            run.seq + (lv - run.start) as u64,
        )
    }
}

//! Steps (#14): what a person undoes and redoes, one at a time, and the
//! order they're undone in, all read from the history (#121).
//!
//! A step is a writer's events from just after its last step's end to an
//! end of its own, which is the seq of its last event. An end can say more:
//! that the step undid another, or redid one; the label the app put on it;
//! and which steps of the same person's came just before.
//!
//! **A person** is everyone a writer writes for: writers with the same
//! user ([`Graph::set_user`]) are one person, on another device, say, or in
//! another session. A writer with no user is a person of its own.
//!
//! **The steps before.** Each step names the person's latest steps when it
//! was made: nearly always one, and more after two devices wrote without
//! seeing each other. So a person's steps are a graph of their own, and
//! undo walks back along it, never through anyone else's. Where it forks,
//! the walk takes the latest first ([`Graph::stamp`]'s order), which every
//! replica agrees on. A labelled step names the latest with its label too,
//! so undo within a label walks only those.
//!
//! Nothing is kept of what can be undone: walking back from the latest
//! step says it. A step is next to undo if no later one undid it, or redid
//! it (a redo's step stands for the one it brought back). A step is next
//! to redo if a later one undid it, and nothing redid it or was newly done
//! since. If the walk comes to a step that isn't here, there's nothing to
//! undo until it is: [`Doc::needs`](crate::Doc::needs) asks for it.

use std::collections::{BinaryHeap, HashMap, HashSet};
use std::ops::Range;

use crate::chunk::Span;
use crate::graph::Graph;
use crate::oplog::{AgentId, Lv};

/// A step, named: its writer, and the seq of its last event.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct StepId {
    pub agent: AgentId,
    pub end: u64,
}

/// What a step did.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum StepKind {
    /// Something new.
    #[default]
    Edit,
    /// Undid a step.
    Undo(StepId),
    /// Redid a step: undid what undid it.
    Redo(StepId),
}

/// An app's label on steps, numbered in this log.
pub(crate) type LabelId = u32;

/// What a step's end says beyond where it is: kept only for those that say
/// something.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct StepNote {
    pub(crate) kind: StepKind,
    /// The person's latest steps when this was made. `None`: the one
    /// before by the same writer, if there is one.
    pub(crate) before: Option<Vec<StepId>>,
    /// The step's label, and the person's latest steps with it.
    pub(crate) label: Option<(LabelId, Vec<StepId>)>,
}

/// A person: numbered by the first of their writers known here.
type Person = u32;

/// Which steps of a person's: all of them, or those with a label.
type Chain = (Person, Option<LabelId>);

/// The steps of a log, beside each agent's ends: see the module docs.
#[derive(Clone, Debug, Default)]
pub(crate) struct Steps {
    /// Per agent, by the step's end.
    notes: Vec<std::collections::BTreeMap<u64, StepNote>>,
    /// The labels apps have put on steps, as numbered here.
    pub(crate) labels: Vec<String>,
    label_ids: HashMap<String, LabelId>,
    /// Per agent, its person.
    person: Vec<Person>,
    /// The person each user is.
    of_user: HashMap<String, Person>,
    /// Each chain's latest steps: those no other step here names as before.
    heads: HashMap<Chain, Vec<StepId>>,
    /// Steps named as before by one that's here, and not here yet.
    awaited: HashSet<(StepId, Option<LabelId>)>,
    /// Steps the app can't get: by agent, where they end.
    lost: Vec<(AgentId, Range<u64>)>,
    /// Per agent, the labels its next steps take, by the seq each starts
    /// at: this replica's, until a step ends.
    labelling: Vec<std::collections::BTreeMap<u64, Option<LabelId>>>,
    /// Per agent, what its open step is, if it's an undo or a redo, and the
    /// label it takes then.
    pub(crate) marking: Vec<Option<(StepKind, Option<LabelId>)>>,
}

impl Steps {
    pub(crate) fn add_agent(&mut self) {
        self.person.push(self.notes.len() as Person);
        self.notes.push(Default::default());
        self.labelling.push(Default::default());
        self.marking.push(None);
    }

    /// The number of `label`, given one if it's new.
    pub(crate) fn label_id(&mut self, label: &str) -> LabelId {
        if let Some(&id) = self.label_ids.get(label) {
            return id;
        }
        let id = self.labels.len() as LabelId;
        self.labels.push(label.to_string());
        self.label_ids.insert(label.to_string(), id);
        id
    }

    /// Puts `agent`, which had no user, with the others who write for
    /// `user`.
    pub(crate) fn join(&mut self, agent: AgentId, user: &str) {
        let own = self.person[agent.index()];
        let them = *self.of_user.entry(user.to_string()).or_insert(own);
        if them == own {
            return;
        }
        self.person[agent.index()] = them;
        let mine: Vec<Chain> = self.heads.keys().copied().filter(|c| c.0 == own).collect();
        for chain in mine {
            let heads = self.heads.remove(&chain).expect("listed");
            self.heads.entry((them, chain.1)).or_default().extend(heads);
        }
    }

    pub(crate) fn note(&self, step: StepId) -> Option<&StepNote> {
        self.notes[step.agent.index()].get(&step.end)
    }

    /// Puts a step that's new here at the head of `chain`, over `before`.
    fn link(&mut self, step: StepId, chain: Chain, before: &[StepId], here: impl Fn(StepId) -> bool) {
        let heads = self.heads.entry(chain).or_default();
        heads.retain(|h| !before.contains(h));
        for &b in before {
            if !here(b) {
                self.awaited.insert((b, chain.1));
            }
        }
        if !self.awaited.remove(&(step, chain.1)) {
            heads.push(step);
        }
    }
}

/// A step the walk has yet to visit: the latest first.
type Waiting<'a> = (u64, &'a str, u64, StepId);

/// A walk back along a person's steps, the latest first.
struct Walk<'a> {
    graph: &'a Graph,
    label: Option<LabelId>,
    waiting: BinaryHeap<Waiting<'a>>,
    seen: HashSet<StepId>,
    /// Whether it came to a step that isn't here yet, and may be the next.
    blocked: bool,
    /// Whether it has forked: until it has, each step saw every one still
    /// to come.
    forked: bool,
}

impl<'a> Walk<'a> {
    fn new(graph: &'a Graph, label: Option<LabelId>, from: &[StepId]) -> Self {
        let mut walk = Walk { graph, label, waiting: BinaryHeap::new(), seen: HashSet::new(), blocked: false, forked: false };
        walk.wait_for(from);
        walk
    }

    fn wait_for(&mut self, steps: &[StepId]) {
        for &s in steps {
            if !self.graph.has_step(s) {
                let lost = &self.graph.steps.lost;
                self.blocked |= !lost.iter().any(|(a, ends)| *a == s.agent && ends.contains(&s.end));
            } else if self.seen.insert(s) {
                let (lamport, (name, _)) = self.graph.stamp(self.graph.end_of(s));
                self.waiting.push((lamport, name, s.end, s));
            }
        }
        self.forked |= self.waiting.len() > 1;
    }

    /// The next step: none if one that isn't here yet might come before
    /// it. Those before it are visited only if [`past`](Self::past) says
    /// so.
    fn next(&mut self) -> Option<StepId> {
        if self.blocked {
            return None;
        }
        self.waiting.pop().map(|w| w.3)
    }

    fn past(&mut self, step: StepId) {
        let before = self.graph.steps_before(step, self.label);
        self.wait_for(&before);
    }
}

impl Graph {
    /// The last events of steps that others name as before them, whose ends
    /// aren't here: a step's end can come after its events, and be lost.
    pub(crate) fn steps_awaited(&self) -> impl Iterator<Item = Span> + '_ {
        let of = |s: &StepId| Span::new(self.agent_name(s.agent), s.end..s.end + 1);
        self.steps.awaited.iter().map(move |(s, _)| of(s))
    }

    /// Notes that the end of the step at `end` can't be got: undo stops
    /// there, rather than waiting for it.
    pub(crate) fn without_steps(&mut self, span: &Span) {
        if let Some(agent) = self.agent_by_name(&span.writer) {
            self.steps.lost.push((agent, span.from..span.to));
        }
    }

    /// Whether step `s` is here.
    pub(crate) fn has_step(&self, s: StepId) -> bool {
        self.step_ends[s.agent.index()].contains(&s.end)
    }

    /// Step `s`'s last event.
    fn end_of(&self, s: StepId) -> Lv {
        self.find(s.agent, s.end).expect("a step ends at an event")
    }

    /// The seqs of step `s`'s events.
    pub fn step_seqs(&self, s: StepId) -> Range<u64> {
        let start = self.step_ends[s.agent.index()].range(..s.end).next_back().map_or(0, |e| e + 1);
        start..s.end + 1
    }

    /// What step `s` did: something new, or undid or redid a step.
    pub fn step_kind(&self, s: StepId) -> StepKind {
        self.steps.note(s).map_or(StepKind::Edit, |n| n.kind)
    }

    /// The label on step `s`, if the app put one on it.
    pub fn step_label(&self, s: StepId) -> Option<&str> {
        let (label, _) = self.steps.note(s)?.label.as_ref()?;
        Some(&self.steps.labels[*label as usize])
    }

    /// The person's latest steps when `s` was made: with `label`, those
    /// with that label, which is `s`'s.
    fn steps_before(&self, s: StepId, label: Option<LabelId>) -> Vec<StepId> {
        let note = self.steps.note(s);
        if label.is_some() {
            return note.and_then(|n| n.label.as_ref()).map_or_else(Vec::new, |(_, before)| before.clone());
        }
        match note.and_then(|n| n.before.as_ref()) {
            Some(before) => before.clone(),
            None => self.own_step_before(s).into_iter().collect(),
        }
    }

    /// The step before `s` by the same writer.
    fn own_step_before(&self, s: StepId) -> Option<StepId> {
        let ends = &self.step_ends[s.agent.index()];
        ends.range(..s.end).next_back().map(|&end| StepId { agent: s.agent, end })
    }

    /// Whether two writers are one person: the same writer, or both said
    /// to write for the same user.
    pub fn same_person(&self, a: AgentId, b: AgentId) -> bool {
        self.steps.person[a.index()] == self.steps.person[b.index()]
    }

    /// Adds a step's end, if it isn't here: once it's here, what it says
    /// never changes. Whether it was new.
    pub(crate) fn add_step(&mut self, s: StepId, note: StepNote) -> bool {
        let a = s.agent.index();
        if !self.step_ends[a].insert(s.end) {
            return false;
        }
        let before = match &note.before {
            Some(before) => before.clone(),
            None => self.own_step_before(s).into_iter().collect(),
        };
        let person = self.steps.person[a];
        let ends = &self.step_ends;
        let here = |b: StepId| ends[b.agent.index()].contains(&b.end);
        self.steps.link(s, (person, None), &before, here);
        if let Some((label, before)) = &note.label {
            self.steps.link(s, (person, Some(*label)), before, here);
        }
        if note != StepNote::default() {
            self.steps.notes[a].insert(s.end, note);
        }
        true
    }

    /// Ends `agent`'s open step at its latest event, if it has one.
    pub(crate) fn end_step(&mut self, agent: AgentId) {
        let a = agent.index();
        let name = self.naming[a].take();
        let Some(last) = self.next_seq[a].checked_sub(1) else {
            return;
        };
        let own = self.step_ends[a].last().copied();
        if own.is_some_and(|e| e >= last) {
            return;
        }
        let start = own.map_or(0, |e| e + 1);
        let (kind, label) = match self.steps.marking[a].take() {
            Some((kind, label)) => (kind, label),
            // The label in force at its first event.
            None => (StepKind::Edit, self.steps.labelling[a].range(..=start).next_back().and_then(|(_, &l)| l)),
        };
        let person = self.steps.person[a];
        let heads = |label| self.steps.heads.get(&(person, label)).cloned().unwrap_or_default();
        let before = heads(None);
        let implied: Vec<StepId> = own.map(|end| StepId { agent, end }).into_iter().collect();
        let note = StepNote {
            kind,
            before: (before != implied).then_some(before),
            label: label.map(|l| (l, heads(Some(l)))),
        };
        // Labels before the one the next step starts in are done with.
        let labelling = &mut self.steps.labelling[a];
        if let Some((&from, _)) = labelling.range(..=last + 1).next_back() {
            *labelling = labelling.split_off(&from);
        }
        let step = StepId { agent, end: last };
        self.add_step(step, note);
        if let Some(name) = name {
            self.step_names[a].insert(last, name);
        }
    }

    /// Puts `agent`'s steps from its next event on under `label` (`None`:
    /// none): what the app says they were about, a page, say, so undo can
    /// take back only those. A step takes the label in force at its first
    /// event. It's saved and sent with the step, and never read here.
    pub fn set_label(&mut self, agent: AgentId, label: Option<&str>) {
        let label = label.map(|l| self.steps.label_id(l));
        let next = self.next_seq[agent.index()];
        let labelling = &mut self.steps.labelling[agent.index()];
        if labelling.range(..=next).next_back().and_then(|(_, &l)| l) != label {
            labelling.insert(next, label);
        }
    }

    /// The chain undo in `label` walks: `None` if nothing here has it.
    fn chain(&self, agent: AgentId, label: Option<&str>) -> Option<(Option<LabelId>, &[StepId])> {
        let label = match label {
            Some(l) => Some(*self.steps.label_ids.get(l)?),
            None => None,
        };
        Some((label, self.steps.heads.get(&(self.steps.person[agent.index()], label))?))
    }

    /// The step undo takes back next for the person `agent` writes for,
    /// among those with `label` if there is one, and those that end from
    /// event `floor` on.
    pub(crate) fn step_to_undo(&self, agent: AgentId, label: Option<&str>, floor: Lv) -> Option<StepId> {
        let (label, heads) = self.chain(agent, label)?;
        let mut walk = Walk::new(self, label, heads);
        let mut done: HashSet<StepId> = HashSet::new();
        while let Some(s) = walk.next() {
            if self.end_of(s) < floor {
                continue;
            }
            match self.step_kind(s) {
                StepKind::Undo(of) => {
                    done.insert(of);
                }
                // Past a redo that's undone, the undo before it still
                // passes over the step it had brought back.
                StepKind::Edit | StepKind::Redo(_) if !done.contains(&s) => return Some(s),
                _ => {}
            }
            walk.past(s);
        }
        None
    }

    /// The step redo brings back next, as [`step_to_undo`](Self::step_to_undo),
    /// and the steps that undid it, latest first: more than one if two
    /// devices did without seeing each other.
    pub(crate) fn step_to_redo(&self, agent: AgentId, label: Option<&str>, floor: Lv) -> Option<(StepId, Vec<StepId>)> {
        let (label, heads) = self.chain(agent, label)?;
        let mut walk = Walk::new(self, label, heads);
        // The redos passed, by the step each brought back.
        let mut redone: HashMap<StepId, Vec<StepId>> = HashMap::new();
        let mut found: Option<(StepId, Vec<StepId>)> = None;
        while let Some(s) = walk.next() {
            if found.as_ref().is_some_and(|(of, _)| *of == s) {
                break;
            }
            if self.end_of(s) < floor {
                continue;
            }
            match self.step_kind(s) {
                StepKind::Edit if found.is_none() => return None,
                StepKind::Edit => {}
                StepKind::Redo(of) => redone.entry(of).or_default().push(s),
                StepKind::Undo(of) => {
                    let redos = redone.get(&of).map_or(&[][..], |r| r);
                    // A redo that didn't know of this undo didn't reverse it.
                    let reversed = redos.iter().any(|&r| !walk.forked || self.led_to(s, r, label));
                    match &mut found {
                        _ if reversed => {}
                        None => found = Some((of, vec![s])),
                        Some((step, undos)) if *step == of => undos.push(s),
                        Some(_) => {}
                    }
                }
            }
            walk.past(s);
        }
        found.filter(|_| !walk.blocked)
    }

    /// Whether step `later` came after `s`, along the same chain.
    fn led_to(&self, s: StepId, later: StepId, label: Option<LabelId>) -> bool {
        let mut walk = Walk::new(self, label, &[later]);
        let stop = self.stamp(self.end_of(s));
        while let Some(x) = walk.next() {
            if x == s {
                return true;
            }
            if self.stamp(self.end_of(x)) > stop {
                walk.past(x);
            }
        }
        false
    }

    /// The label step `s` has, as numbered here.
    pub(crate) fn step_label_id(&self, s: StepId) -> Option<LabelId> {
        self.steps.note(s)?.label.as_ref().map(|(l, _)| *l)
    }
}

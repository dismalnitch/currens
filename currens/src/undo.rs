//! Undo groups (#14): a writer's steps, undone and redone one at a time.
//!
//! The editor decides what a step is, with
//! [`OpLog::begin_group`]/[`OpLog::end_group`] (a typed word, a paste, a
//! section move's two events); groups never span writers. Undoing a step
//! makes a step of its own that reverses only the step's own effects:
//! - its inserts are deleted, where they show;
//! - its deletes are undone, and its moves (or undos of moves) undone in
//!   turn (#30): one kind-2 run;
//! - an undelete in it is reversed by a new delete (deletes stay undone
//!   for good);
//! - its marks go back to the levels their items had before it, where the
//!   step's mark is still the latest.
//!
//! What cancels out inside the step (a delete it also undid, a move it
//! also undid) is left alone. Concurrent edits by others inside what it
//! touched survive, as they do with undelete. A redo reverses the undo's
//! step the same way, so a move comes back with the same copies.
//!
//! The undo and redo stacks are this replica's, kept in its
//! [`Accountant`] for each local writer, and not saved: after a load, undo
//! starts from nothing (steps themselves are in the log), once
//! [`Accountant::start_undo`] says so.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::ops::Range;

use crate::accountant::Accountant;
use crate::oplog::Log;
use crate::oplog::{AgentId, Aside, CommentState, Kind, Lv, Op, OpLog};
use crate::value::{ContainerKind, Value};
use crate::walk::Change;

/// A local writer's undo and redo stacks, by its steps' first seqs.
#[derive(Clone, Default)]
pub(crate) struct History {
    /// Steps undone and not redone, and the step that undid each.
    undone: BTreeMap<u64, Range<u64>>,
    /// Steps an undo made: never undone themselves (a redo reverses them).
    undos: HashSet<u64>,
    /// Steps a redo brought back: the redo's step stands for them now.
    retired: HashSet<u64>,
    /// What redo brings back, latest last.
    redo: Vec<u64>,
    /// Where the steps an undo or redo made end: a step from here on that
    /// they didn't make is a new edit, and clears `redo`.
    seen: u64,
    /// Where undo starts: steps before it are never undone.
    floor: u64,
}

/// Every local writer's histories: one for all its steps, and one for
/// each scope its steps were made in (an app's page, say), each undoing
/// only its own scope's steps. This replica's, never saved or sent.
#[derive(Clone, Default)]
pub(crate) struct Histories {
    /// By writer and scope: `None` is every step's.
    by: HashMap<(AgentId, Option<String>), History>,
    /// Each writer's scopes, by the seq each starts at: a step is in the
    /// scope in force at its first seq. Absent, or `None`: no scope.
    scopes: HashMap<AgentId, BTreeMap<u64, Option<String>>>,
    /// Where each writer's undo starts ([`Accountant::start_undo`]), for
    /// a history made after.
    floors: HashMap<AgentId, u64>,
}

impl Histories {
    fn get(&mut self, agent: AgentId, scope: Option<&str>) -> &mut History {
        let floor = self.floors.get(&agent).copied().unwrap_or(0);
        self.by.entry((agent, scope.map(str::to_string))).or_insert_with(|| History {
            seen: floor,
            floor,
            ..Default::default()
        })
    }

    /// The scope `agent`'s seq `seq` was made in.
    fn scope_of(&self, agent: AgentId, seq: u64) -> Option<&str> {
        self.scopes.get(&agent)?.range(..=seq).next_back()?.1.as_deref()
    }

    /// Whether a step starting at `start` is one `scope`'s history holds:
    /// every step is the unscoped history's.
    fn holds(&self, agent: AgentId, scope: Option<&str>, start: u64) -> bool {
        scope.is_none() || self.scope_of(agent, start) == scope
    }

    /// Puts `agent`'s seqs from `from` on in `scope`.
    fn set(&mut self, agent: AgentId, from: u64, scope: Option<&str>) {
        let scopes = self.scopes.entry(agent).or_default();
        let now = scopes.range(..=from).next_back().and_then(|(_, s)| s.as_deref());
        if now != scope {
            scopes.insert(from, scope.map(str::to_string));
        }
    }
}

impl Accountant {
    /// Undoes `agent`'s latest step that isn't undone, as a step of its
    /// own, made at [`version`](Self::version) and merged: returns the
    /// changes that bring the document there. `None` if there's nothing to
    /// undo. Its open step, if any, is ended first.
    pub fn undo_group<'a, T: Clone>(
        &mut self,
        log: &'a mut OpLog<T>,
        agent: AgentId,
    ) -> Option<Vec<Change<'a, T>>> {
        let version = self.make_undo(log, agent)?;
        let log: Log<'a, T> = log.view();
        Some(self.merge(log, &version))
    }

    /// Makes the step [`undo_group`](Self::undo_group) makes, in the log,
    /// without merging it: the version to [`merge`](Self::merge) to next,
    /// before anything else. For looking at its events first.
    pub fn make_undo<T: Clone>(&mut self, log: &mut OpLog<T>, agent: AgentId) -> Option<Vec<Lv>> {
        self.make_undo_in(log, agent, None)
    }

    /// Puts `agent`'s steps from its next on in `scope` (`None`: none),
    /// for [`make_undo_in`](Self::make_undo_in): an app's page, say, so
    /// undo on one page takes back only that page's steps. A step is in
    /// the scope in force at its first edit: changing it inside a step
    /// changes the next. Local, as the stacks are: never saved or sent.
    pub fn set_scope<T: Clone>(&mut self, log: Log<'_, T>, agent: AgentId, scope: Option<&str>) {
        let next = log.next_seq[agent.index()];
        self.history.set(agent, next, scope);
    }

    /// As [`make_undo`](Self::make_undo), but only among `agent`'s steps
    /// in `scope` (see [`set_scope`](Self::set_scope)), whatever it did
    /// since in other scopes: to this scope's history, those are someone
    /// else's, and what they did stays, as another writer's would. The
    /// undo's own step is in `scope`. `None` is every step's history, as
    /// `make_undo`'s: use one or the other for a writer, not both.
    pub fn make_undo_in<T: Clone>(
        &mut self,
        log: &mut OpLog<T>,
        agent: AgentId,
        scope: Option<&str>,
    ) -> Option<Vec<Lv>> {
        self.make_undo_kept(log, agent, scope, None)
    }

    /// As [`make_undo_in`](Self::make_undo_in), reading the lists from
    /// `lists` (caught up with `log`) where it can, not working them out
    /// from the history (mamre#113). `lists` takes in the undo's events;
    /// its next [`catch_up`](crate::ListState::catch_up) reports what they
    /// changed.
    pub fn make_undo_kept<T: Clone>(
        &mut self,
        log: &mut OpLog<T>,
        agent: AgentId,
        scope: Option<&str>,
        kept: Option<Kept<'_>>,
    ) -> Option<Vec<Lv>> {
        assert!(!log.in_group(agent), "an undo inside a group");
        log.end_step(agent);
        self.note_new_edits(log.view(), agent, scope);
        let step = self.next_undo_in(log.view(), agent, scope)?;
        let (made, version) = self.reverse_in(log, agent, scope, step.clone(), kept);
        let h = self.history.get(agent, scope);
        h.undone.insert(step.start, made.clone());
        // An undo that made nothing (everything it would put back was
        // written over since) is no step: its start is where this agent's
        // next step starts, which mustn't be taken for an undo.
        if !made.is_empty() {
            h.undos.insert(made.start);
        }
        h.redo.push(step.start);
        h.seen = made.end;
        Some(version)
    }

    /// [`reverse`](Self::reverse), its step in `scope`, and what follows it
    /// in the scope that was in force.
    fn reverse_in<T: Clone>(
        &mut self,
        log: &mut OpLog<T>,
        agent: AgentId,
        scope: Option<&str>,
        seqs: Range<u64>,
        kept: Option<Kept<'_>>,
    ) -> (Range<u64>, Vec<Lv>) {
        let next = log.next_seq[agent.index()];
        let was = self.history.scope_of(agent, next).map(str::to_string);
        if scope.is_some() {
            self.history.set(agent, next, scope);
        }
        let made = self.reverse(log, agent, seqs, kept);
        if scope.is_some() {
            let after = log.next_seq[agent.index()];
            self.history.set(agent, after, was.as_deref());
        }
        made
    }

    /// Redoes the step `agent` last undid, if nothing new came since: the
    /// undo's step reversed, as a step of its own. `None` if there's
    /// nothing to redo.
    pub fn redo_group<'a, T: Clone>(
        &mut self,
        log: &'a mut OpLog<T>,
        agent: AgentId,
    ) -> Option<Vec<Change<'a, T>>> {
        let version = self.make_redo(log, agent)?;
        let log: Log<'a, T> = log.view();
        Some(self.merge(log, &version))
    }

    /// Makes the step [`redo_group`](Self::redo_group) makes, without
    /// merging it, as [`make_undo`](Self::make_undo).
    pub fn make_redo<T: Clone>(&mut self, log: &mut OpLog<T>, agent: AgentId) -> Option<Vec<Lv>> {
        self.make_redo_in(log, agent, None)
    }

    /// As [`make_redo`](Self::make_redo), in `scope`'s history: nothing
    /// to redo once `agent` made a new step in `scope`, whatever it did
    /// in others.
    pub fn make_redo_in<T: Clone>(
        &mut self,
        log: &mut OpLog<T>,
        agent: AgentId,
        scope: Option<&str>,
    ) -> Option<Vec<Lv>> {
        self.make_redo_kept(log, agent, scope, None)
    }

    /// As [`make_redo_in`](Self::make_redo_in), with `lists` as
    /// [`make_undo_kept`](Self::make_undo_kept) takes it.
    pub fn make_redo_kept<T: Clone>(
        &mut self,
        log: &mut OpLog<T>,
        agent: AgentId,
        scope: Option<&str>,
        kept: Option<Kept<'_>>,
    ) -> Option<Vec<Lv>> {
        assert!(!log.in_group(agent), "a redo inside a group");
        log.end_step(agent);
        self.note_new_edits(log.view(), agent, scope);
        let (step, undo) = {
            let h = self.history.get(agent, scope);
            let step = h.redo.pop()?;
            (
                step,
                h.undone
                    .remove(&step)
                    .expect("a step on the redo stack is undone"),
            )
        };
        let (made, version) = self.reverse_in(log, agent, scope, undo, kept);
        let h = self.history.get(agent, scope);
        h.retired.insert(step);
        h.seen = made.end;
        Some(version)
    }

    /// The step [`make_undo`](Self::make_undo) would undo next for
    /// `agent`, as a range of its seqs, without undoing it: for an undo
    /// menu's "Undo Add highlight" (#84). Its open step, if any, isn't one
    /// yet.
    pub fn next_undo<T: Clone>(&self, log: Log<'_, T>, agent: AgentId) -> Option<Range<u64>> {
        self.next_undo_in(log, agent, None)
    }

    /// As [`next_undo`](Self::next_undo), in `scope`'s history.
    pub fn next_undo_in<T: Clone>(&self, log: Log<'_, T>, agent: AgentId, scope: Option<&str>) -> Option<Range<u64>> {
        let hs = &self.history;
        let floor = hs.floors.get(&agent).copied().unwrap_or(0);
        let fresh = History {
            seen: floor,
            floor,
            ..Default::default()
        };
        let h = hs.by.get(&(agent, scope.map(str::to_string))).unwrap_or(&fresh);
        log.steps(agent).into_iter().rev().find(|s| {
            s.start >= h.floor
                && hs.holds(agent, scope, s.start)
                && !h.undone.contains_key(&s.start)
                && !h.undos.contains(&s.start)
                && !h.retired.contains(&s.start)
        })
    }

    /// The step [`make_redo`](Self::make_redo) would redo next for
    /// `agent`, as a range of its seqs: the step an undo undid, not the
    /// undo. `None` if there's nothing to redo, as after a new edit.
    pub fn next_redo<T: Clone>(&self, log: Log<'_, T>, agent: AgentId) -> Option<Range<u64>> {
        self.next_redo_in(log, agent, None)
    }

    /// As [`next_redo`](Self::next_redo), in `scope`'s history.
    pub fn next_redo_in<T: Clone>(&self, log: Log<'_, T>, agent: AgentId, scope: Option<&str>) -> Option<Range<u64>> {
        let hs = &self.history;
        let h = hs.by.get(&(agent, scope.map(str::to_string)))?;
        let steps = log.steps(agent);
        if steps.iter().any(|s| s.start >= h.seen && hs.holds(agent, scope, s.start)) {
            return None;
        }
        let start = *h.redo.last()?;
        steps.into_iter().find(|s| s.start == start)
    }

    /// Starts `agent`'s undo here: none of its steps so far is undone, in
    /// any scope. For a log opened from a file: the stacks weren't saved,
    /// so which of its steps were undos, or are undone, isn't known, and
    /// undoing one might undo an undo.
    pub fn start_undo<T: Clone>(&mut self, log: Log<'_, T>, agent: AgentId) {
        let floor = log.next_seq[agent.index()];
        self.history.floors.insert(agent, floor);
        for ((a, _), h) in self.history.by.iter_mut() {
            if *a == agent {
                h.floor = floor;
                h.seen = floor;
                h.redo.clear();
            }
        }
    }

    /// Starts `scope`'s history for `agent` here: none of its steps so far
    /// is undone in it. For a history that holds only what's done after
    /// it starts (an app's page, from when it's shown).
    pub fn start_undo_in<T: Clone>(&mut self, log: Log<'_, T>, agent: AgentId, scope: Option<&str>) {
        let floor = log.next_seq[agent.index()];
        let h = self.history.get(agent, scope);
        h.floor = floor;
        h.seen = floor;
        h.redo.clear();
    }

    /// Clears `scope`'s redo stack for `agent` if it made a step of its
    /// own in `scope` since the last undo or redo there.
    fn note_new_edits<T: Clone>(&mut self, log: Log<'_, T>, agent: AgentId, scope: Option<&str>) {
        let fresh = {
            let hs = &mut self.history;
            let seen = hs.get(agent, scope).seen;
            log.steps(agent).iter().any(|s| s.start >= seen && hs.holds(agent, scope, s.start))
        };
        if fresh {
            let h = self.history.get(agent, scope);
            h.redo.clear();
            h.seen = log.next_seq[agent.index()];
        }
    }

    /// Makes the step that reverses `agent`'s step `seqs`, at this
    /// version: its seqs, and the version after it.
    fn reverse<T: Clone>(
        &mut self,
        log: &mut OpLog<T>,
        agent: AgentId,
        seqs: Range<u64>,
        kept: Option<Kept<'_>>,
    ) -> (Range<u64>, Vec<Lv>) {
        // Kept lists help only if they're at the log's latest now.
        let (lists, maps, trees) = match kept {
            Some(k) => (Some(k.lists), Some(k.maps), Some(k.trees)),
            None => (None, None, None),
        };
        let mut lists = lists.filter(|ls| ls.caught_up(log.view()));
        // Kept maps, likewise: the undo's own events below aren't writes
        // until its map writes, which come last.
        let maps = maps.filter(|ms| ms.caught_up(log.view()));
        let trees = trees.filter(|ts| ts.caught_up(log.view()));
        // This undo's own step: its first event, and the version it begins
        // at, where its redo finds what it touched (mamre#113).
        let undo_first = log.len();
        let undo_from = log.version().to_vec();
        let events = log.events_of(agent, seqs);
        let in_step: HashSet<Lv> = events.iter().copied().collect();
        // What the step undid itself, inside it: left alone, and so is
        // what undid it.
        let mut cancelled: HashSet<Lv> = HashSet::new();
        for &e in &events {
            // In whichever text (#69).
            let target = match log.view().op_raw(e) {
                Op::Undelete { target } | Op::Undo { target } => target,
                _ => continue,
            };
            if in_step.contains(&target) {
                cancelled.insert(target);
                // Deletes are undone for good: the pair cancels.
                if log.view().raw_kind(target) == Kind::Delete {
                    cancelled.insert(e);
                }
            }
        }
        let mut to_delete: BTreeSet<Lv> = BTreeSet::new();
        let mut to_undo: Vec<Lv> = Vec::new();
        let mut marks: Vec<(Lv, Vec<Lv>)> = Vec::new();
        // Ranges: the step's own removed; its sets put back, where they're
        // still the latest.
        let mut ranges: Vec<(Lv, Option<String>)> = Vec::new();
        let added: HashSet<Lv> = events
            .iter()
            .copied()
            .filter(|&e| matches!(log.view().event(e).op, Op::Aside(Aside::RangeAdd { .. })))
            .collect();
        let mut sets: Vec<(Lv, Lv)> = Vec::new();
        // Comments: the step's own taken back; its states put back.
        let mut comments: Vec<(Lv, CommentState)> = Vec::new();
        let mut states: Vec<Lv> = Vec::new();
        // Re-pins (#85): put back to the ends before the step, where
        // they're still the latest.
        let mut repins: Vec<Lv> = Vec::new();
        let mut repinned: Vec<(Lv, Lv, Lv)> = Vec::new();
        // Events elsewhere (#69): each text container's, and map writes.
        let mut texts: BTreeMap<Lv, Vec<Lv>> = BTreeMap::new();
        let mut writes: Vec<Lv> = Vec::new();
        // And tree moves (#115).
        let mut moves: Vec<Lv> = Vec::new();
        let commented: HashSet<Lv> = events
            .iter()
            .copied()
            .filter(|&e| matches!(log.view().event(e).op, Op::Aside(Aside::CommentAdd { .. })))
            .collect();
        // What the step's undeletes brought back, read all at once.
        let undeleted: Vec<Lv> = events
            .iter()
            .filter(|e| !cancelled.contains(e))
            .filter_map(|&e| match log.view().op(e) {
                Op::Undelete { target } => Some(target),
                _ => None,
            })
            .collect();
        let brought: HashMap<Lv, Lv> = undeleted
            .iter()
            .copied()
            .zip(self.deleted_by_each(log.view(), &undeleted))
            .collect();
        for &e in &events {
            if cancelled.contains(&e) {
                continue;
            }
            match log.view().event(e).op {
                Op::Insert { .. } => {
                    to_delete.insert(e);
                }
                Op::Delete { .. } => to_undo.push(e),
                // The latest of a chain of undos in the step (or a move
                // nothing in it undid): undone, so the chain's state goes
                // back to what it was. But a chain from a move the step
                // made, left cancelled, is as if never made: nothing to do.
                Op::Move { .. } | Op::Undo { .. } => {
                    let mut x = e;
                    let mut hops = 0;
                    while let Op::Undo { target } = log.view().event(x).op
                        && in_step.contains(&target)
                    {
                        x = target;
                        hops += 1;
                    }
                    if !(log.view().kind(x) == Kind::Move && hops % 2 == 1) {
                        to_undo.push(e);
                    }
                }
                Op::Undelete { target } => {
                    to_delete.insert(brought[&target]);
                }
                Op::Mark { .. } => marks.push((e, log.view().event(e).parents)),
                Op::Aside(Aside::RangeAdd { .. }) => {
                    if self.ranges.tag(e).is_some_and(|t| t.is_some()) {
                        ranges.push((e, None));
                    }
                }
                Op::Aside(Aside::RangeSet { range, .. }) => {
                    if !added.contains(&range) && self.ranges.set_by(range) == Some(e) {
                        sets.push((range, e));
                    }
                }
                Op::Aside(Aside::CommentAdd { .. }) => {
                    if self
                        .comments
                        .state(e)
                        .is_some_and(|s| s != CommentState::Removed)
                    {
                        comments.push((e, CommentState::Removed));
                    }
                }
                Op::Aside(Aside::CommentSet { comment, .. }) => {
                    if !commented.contains(&comment) && self.comments.set_by(comment) == Some(e) {
                        states.push(comment);
                    }
                }
                // A body's edits aren't undone with the step yet: its
                // undo needs undeletes of body deletes (a follow-up).
                Op::Aside(Aside::BodyInsert { .. } | Aside::BodyDelete { .. }) => {}
                Op::Aside(Aside::Repin { link, .. }) => {
                    let latest = self.ranges.pinned_by(link).or(self.comments.pinned_by(link));
                    if !added.contains(&link) && !commented.contains(&link) && latest == Some(e) {
                        repins.push(link);
                    }
                }
                Op::Elsewhere => match log.view().target(e) {
                    _ if log.view().write(e).is_some() => writes.push(e),
                    _ if log.view().tree_move(e).is_some() => moves.push(e),
                    Some(c) => texts.entry(c).or_default().push(e),
                    None => unreachable!("only a map's writes are elsewhere without a target"),
                },
            }
        }
        let start = log.next_seq[agent.index()];
        let mut v = self.version().to_vec();
        let now = v.clone();
        log.begin_group(agent);
        // Marks back where they were before the step: positions don't move.
        // An item that's deleted now (a move's original, #68) gets its
        // mark back once the undo below has revived it.
        let mut revived_marks = Vec::new();
        for (item, level) in self.old_levels(log.view(), &events, &marks) {
            match self.identities().positions(&[item].into()).first() {
                Some(&(_, pos)) => v = log.add_mark(agent, &v, pos, level),
                None => revived_marks.push((item, level)),
            }
        }
        // Its items out, from the end, so the positions stay put.
        let mut at: Vec<usize> = self
            .identities()
            .positions(&to_delete)
            .into_iter()
            .map(|(_, p)| p)
            .collect();
        at.sort_unstable();
        while let Some(&last) = at.last() {
            let mut first = last;
            while at.len() > 1 && at[at.len() - 2] + 1 == first {
                at.pop();
                first -= 1;
            }
            at.pop();
            v = log.add_delete(agent, &v, first..last + 1);
        }
        // Deletes and moves undone, by identity: one kind-2 run.
        if !to_undo.is_empty() {
            v = log.add_undo(agent, &v, to_undo);
        }
        if !revived_marks.is_empty() {
            let items: BTreeSet<Lv> = revived_marks.iter().map(|&(item, _)| item).collect();
            let at: HashMap<Lv, usize> = self.shown_after(log.view(), &v, &items).into_iter().collect();
            for (item, level) in revived_marks {
                if let Some(&pos) = at.get(&item) {
                    v = log.add_mark(agent, &v, pos, level);
                }
            }
        }
        // Sets and states put back to what they were before the step: the
        // books there.
        if !sets.is_empty() || !states.is_empty() || !repins.is_empty() {
            let mut before = Accountant::new();
            before.merge(log.view(), &log.view().event(events[0]).parents);
            for (range, _) in sets {
                ranges.push((range, before.ranges.tag(range).flatten()));
            }
            for comment in states {
                let was = before
                    .comments
                    .state(comment)
                    .unwrap_or(CommentState::Removed);
                comments.push((comment, was));
            }
            for link in repins {
                if let Some((s, e)) = before.ranges.ends(link).or(before.comments.ends(link)) {
                    repinned.push((link, s, e));
                }
            }
        }
        for (comment, state) in comments {
            v = log.set_comment(agent, &v, comment, state);
        }
        for (range, tag) in ranges {
            v = log.set_range(agent, &v, range, tag.as_deref());
        }
        for (link, s, e) in repinned {
            v = log.add_repin(agent, &v, link, s, e);
        }
        // Each container's reversed in the order the step last touched
        // them, so what the step did last is put back last: the place a
        // remove of a tree's node took last (#71) comes alive last, and
        // shows again.
        let mut texts: Vec<(Lv, Vec<Lv>)> = texts.into_iter().collect();
        texts.sort_by_key(|(_, evs)| *evs.last().expect("a container the step touched"));
        // The list items the step touched, to put back where they showed
        // before it, once the step's own events are reversed.
        let mut items = Vec::new();
        for (c, evs) in &texts {
            if log.view().container_kind(*c) == Some(ContainerKind::List) {
                items.extend(log.view().items_touched(*c, evs, &now));
            }
        }
        for (c, evs) in texts {
            v = match log.view().container_kind(c) {
                Some(ContainerKind::List) => {
                    let (at, to_undo) = self.text_reversal(log.view().list_view(c), &now, &evs);
                    reverse_text(log, agent, v, c, at, to_undo)
                }
                _ => {
                    let (at, to_undo) = self.text_reversal(log.view().view_of(c), &now, &evs);
                    reverse_text(log, agent, v, c, at, to_undo)
                }
            };
        }
        if !items.is_empty() {
            if let Some(ls) = lists.as_deref_mut() {
                ls.note_at(log.view(), undo_first, &undo_from, &items);
            }
            let before = log.view().event(events[0]).parents;
            v = log.put_back(agent, v, &before, &items, events[0], lists);
        }
        if !moves.is_empty() {
            let before = log.view().event(events[0]).parents;
            v = reverse_moves(log, agent, &before, v, &moves, &in_step, Steps { step: events[0], undo: undo_first }, trees);
        }
        if !writes.is_empty() {
            let before = log.view().event(events[0]).parents;
            v = reverse_writes(log, agent, &now, &before, v, &writes, &in_step, Steps { step: events[0], undo: undo_first }, maps);
        }
        log.end_group(agent);
        (start..log.next_seq[agent.index()], v)
    }

    /// Reverses a step's events `evs` in text container `text` (#69), as
    /// the root text's are: its inserts deleted where they show, its
    /// deletes undone, its undeletes deleted again. Over the container's own
    /// books at `now`, the version before the undo. Returns the version
    /// after, from `v`.
    #[allow(clippy::too_many_arguments)]
    /// What undoing `evs`, one container's events of a step, takes there:
    /// the positions (as of `now`) to delete again, and the deletes to
    /// undo. Read from `own`, the container's own view.
    fn text_reversal<U: Clone>(&self, own: Log<'_, U>, now: &[Lv], evs: &[Lv]) -> (Vec<usize>, Vec<Lv>) {
        let mut books = Accountant::new();
        books.merge(own, now);
        let mut to_delete: BTreeSet<Lv> = BTreeSet::new();
        let mut to_undo: Vec<Lv> = Vec::new();
        let undeleted: Vec<Lv> = evs
            .iter()
            .filter_map(|&e| match own.op(e) {
                Op::Undelete { target } => Some(target),
                _ => None,
            })
            .collect();
        let mut brought = books.deleted_by_each(own, &undeleted).into_iter();
        for &e in evs {
            match own.op(e) {
                Op::Insert { .. } => {
                    to_delete.insert(e);
                }
                Op::Delete { .. } => to_undo.push(e),
                Op::Undelete { .. } => {
                    to_delete.insert(brought.next().expect("one for each undelete"));
                }
                _ => unreachable!("a text container holds only inserts, deletes and undeletes"),
            }
        }
        let mut at: Vec<usize> = books
            .identities()
            .positions(&to_delete)
            .into_iter()
            .map(|(_, p)| p)
            .collect();
        at.sort_unstable();
        (at, to_undo)
    }

    /// Where each of `items` shows at version `v`, a line of this
    /// replica's own from the books' version: laid onto the graves, if
    /// they're kept and hold what it brings back (see `graves.rs`), or else
    /// a merge on a copy of the books.
    fn shown_after<T: Clone>(&self, log: Log<'_, T>, v: &[Lv], items: &BTreeSet<Lv>) -> Vec<(Lv, usize)> {
        if let Some(graves) = &self.identities().graves {
            let (_, mut new) = log.diff(self.version(), v);
            new.sort_unstable();
            if let Some(line) = log.line(self.version(), &new) {
                let mut graves = graves.clone();
                if log.lay(&line, self.identities(), &mut graves, None).is_ok() {
                    return graves.positions(items);
                }
            }
        }
        let mut after = self.clone();
        after.merge(log, v);
        after.identities().positions(items)
    }

    /// The items deletes `ds` removed, in order: [`deleted_by`](Self::deleted_by)
    /// for each, but deletes the books no longer remember, each made just
    /// after the one before (a run of them, as deleting or moving a
    /// chapter makes), are read from one copy of the books, not one each:
    /// the books kept at a recent version if the run's start is one, or
    /// else rebuilt.
    pub(crate) fn deleted_by_each<T: Clone>(&self, log: Log<'_, T>, ds: &[Lv]) -> Vec<Lv> {
        let mut sorted = ds.to_vec();
        sorted.sort_unstable();
        sorted.dedup();
        let mut found: HashMap<Lv, Lv> = HashMap::new();
        // The identities just after the last delete read, and which it was.
        let mut after: Option<(Lv, crate::ids::Ids)> = None;
        for d in sorted {
            if let Some(item) = self.identities().removed(d) {
                found.insert(d, item);
                continue;
            }
            let event = log.event(d);
            let Op::Delete { pos } = event.op else {
                unreachable!("{d} is a delete")
            };
            let mut ids = match after.take() {
                Some((prev, ids)) if event.parents == [prev] => ids,
                // The books at a recent version, kept, or rebuilt.
                _ => match self.recent.at(&event.parents) {
                    Some(kept) => kept.ids.clone(),
                    None => {
                        let mut books = Accountant::new();
                        books.merge(log, &event.parents);
                        books.identities().ids.clone()
                    }
                },
            };
            found.insert(d, ids.get(pos));
            ids.remove(pos..pos + 1);
            after = Some((d, ids));
        }
        ds.iter().map(|d| found[d]).collect()
    }

    /// The item delete `d` removed.
    pub(crate) fn deleted_by<T: Clone>(&self, log: Log<'_, T>, d: Lv) -> Lv {
        if let Some(item) = self.identities().removed(d) {
            return item;
        }
        let event = log.event(d);
        let Op::Delete { pos } = event.op else {
            unreachable!("{d} is a delete")
        };
        let mut books = Accountant::new();
        books.merge(log, &event.parents);
        books.identities().item(pos)
    }

    /// For the step's marks (each with its parents): each item they marked
    /// whose level is still the step's last for it, and the level it had
    /// before the step.
    fn old_levels<T: Clone>(
        &self,
        log: Log<'_, T>,
        events: &[Lv],
        marks: &[(Lv, Vec<Lv>)],
    ) -> Vec<(Lv, u8)> {
        if marks.is_empty() {
            return Vec::new();
        }
        let mut last: HashMap<Lv, u8> = HashMap::new();
        let mut order: Vec<Lv> = Vec::new();
        // Each mark's item and the level it replaced, noted as it was
        // merged, if the step's events made a line: each saw the one
        // before, so the first mark of an item replaced its level before
        // the step.
        let noted: Option<Vec<(Lv, u8)>> = marks.iter().map(|(m, _)| self.marked.get(m).copied()).collect();
        if let Some(noted) = noted
            && log.line(&log.event(events[0]).parents, events).is_some()
        {
            let mut was: HashMap<Lv, u8> = HashMap::new();
            for ((m, _), (item, old)) in marks.iter().zip(noted) {
                let Op::Mark { level, .. } = log.event(*m).op else {
                    unreachable!("a mark")
                };
                if last.insert(item, level).is_none() {
                    order.push(item);
                    was.insert(item, old);
                }
            }
            let got: Vec<(Lv, u8)> = order
                .into_iter()
                .filter(|item| self.level(*item) == last[item])
                .map(|item| (item, was[&item]))
                .filter(|&(item, old)| old != last[&item])
                .collect();
            // The notes say what a replay of the step would: checked for
            // steps small enough not to slow a debug build down.
            #[cfg(all(debug_assertions, not(feature = "perf")))]
            if events.len() <= 1000 {
                assert_eq!(got, self.old_levels_replayed(log, events, marks));
            }
            return got;
        }
        self.old_levels_replayed(log, events, marks)
    }

    /// [`old_levels`](Self::old_levels), by a replay of the step from
    /// books rebuilt at its start.
    fn old_levels_replayed<T: Clone>(
        &self,
        log: Log<'_, T>,
        events: &[Lv],
        marks: &[(Lv, Vec<Lv>)],
    ) -> Vec<(Lv, u8)> {
        let mut last: HashMap<Lv, u8> = HashMap::new();
        let mut order: Vec<Lv> = Vec::new();
        let mut before = Accountant::new();
        before.merge(log, &log.event(events[0]).parents);
        // Each item's last level in the step. The books at each mark are
        // the ones at the mark before, brought up to it: one replay of
        // the step, not a rebuild for each mark.
        let mut at = before.clone();
        for (m, parents) in marks {
            let Op::Mark { pos, level } = log.event(*m).op else {
                unreachable!("a mark")
            };
            // A step is one writer's, made here: each of its events saw
            // the one before.
            debug_assert!(at.version().iter().all(|&v| log.contains(parents, v)));
            at.merge(log, parents);
            let item = at.identities().item(pos);
            if last.insert(item, level).is_none() {
                order.push(item);
            }
        }
        order
            .into_iter()
            .filter(|item| self.level(*item) == last[item])
            .map(|item| (item, before.level(item)))
            .filter(|&(item, old)| old != last[&item])
            .collect()
    }
}

/// The kept states an undo or redo reads instead of the history
/// (mamre#113), each caught up with the log; each takes in the undo's
/// events.
pub struct Kept<'a> {
    pub lists: &'a mut crate::ListState,
    pub maps: &'a mut crate::MapState,
    pub trees: &'a mut crate::TreeState,
}

/// Puts back where a step's tree moves `moves` took their nodes (#115):
/// each node whose latest move is still the step's (or this agent's own
/// undo or redo putting it where the step did) goes back where it was at
/// `before`, the step's start, and a node the step made goes to the
/// trash. With `trees` (caught up), where it is now and where it was are
/// read from it, not the history, and the undo's own step notes where each
/// node it moves was, for its redo. Returns the version after, from `v`.
#[allow(clippy::too_many_arguments)]
fn reverse_moves<T: Clone>(
    log: &mut OpLog<T>,
    agent: AgentId,
    before: &[Lv],
    mut v: Vec<Lv>,
    moves: &[Lv],
    in_step: &HashSet<Lv>,
    steps: Steps,
    mut trees: Option<&mut crate::TreeState>,
) -> Vec<Lv> {
    use crate::trees::TreeParent;
    // The step's last move of each node, in order.
    let mut last: BTreeMap<Lv, Lv> = BTreeMap::new();
    for &m in moves {
        let (node, _, _) = log.view().tree_move(m).expect("a tree's move");
        let e = last.entry(node).or_insert(m);
        *e = (*e).max(m);
    }
    let mut last: Vec<(Lv, Lv)> = last.into_iter().collect();
    last.sort_by_key(|&(_, m)| m);
    // Each tree as it was and is, from the history, when needed.
    let mut history: HashMap<Lv, (crate::trees::Tree, crate::trees::Tree)> = HashMap::new();
    let now_v = log.version().to_vec();
    let mut puts = Vec::new();
    for (node, mine) in last {
        let tree = log.view().node_tree(node).expect("a node");
        let kept = trees.as_deref().map(|ts| (ts.now(log.view(), node), ts.noted(steps.step, node)));
        let mut hist = |log: Log<'_, T>| {
            history
                .entry(tree)
                .or_insert_with(|| (log.tree_at(tree, &now_v), log.tree_at(tree, before)))
                .clone()
        };
        let (then, was) = match kept {
            Some((then, Some(was))) => {
                debug_assert_eq!(was, hist(log.view()).1.place_of(node), "a tree note differs from the history");
                (then, was)
            }
            Some((then, None)) => (then, hist(log.view()).1.place_of(node)),
            None => {
                let (t, w) = hist(log.view());
                (t.now_of(node), w.place_of(node))
            }
        };
        let Some((at, by)) = then else { continue };
        let mine_at = log.view().tree_move(mine).map(|(_, p, k)| (p, k.clone()));
        let still = in_step.contains(&by) || (log.view().event(by).agent == agent && Some(&at) == mine_at.as_ref());
        if !still {
            continue;
        }
        if let Some(ts) = trees.as_deref_mut() {
            ts.note_held(steps.undo, node, Some(at.clone()));
        }
        puts.push((tree, node, was.unwrap_or((TreeParent::Trash, at.1))));
    }
    for (tree, node, (parent, key)) in puts {
        v = log.add_tree_move(tree, agent, &v, Some(node), parent, key);
    }
    v
}

/// The step an undo reverses and the undo's own step, each by its first
/// event: where map notes are read and made.
struct Steps {
    step: Lv,
    undo: Lv,
}

/// Puts back what a step's map writes `writes` changed (#70): each key
/// they wrote whose winning write at `now` is still the step's (`in_step`)
/// goes back to what it held at `before`, the step's start. A container it
/// held comes back by reference, so it's the same container. Returns the
/// version after, from `v`.
///
/// With `maps` (caught up at `now`), the winners now and the writes noted
/// when the step began are read from it, not the history (#113), and the
/// undo's own step notes what each key it writes held, for its redo.
#[allow(clippy::too_many_arguments)]
fn reverse_writes<T: Clone>(
    log: &mut OpLog<T>,
    agent: AgentId,
    now: &[Lv],
    before: &[Lv],
    mut v: Vec<Lv>,
    writes: &[Lv],
    in_step: &HashSet<Lv>,
    steps: Steps,
    mut maps: Option<&mut crate::MapState>,
) -> Vec<Lv> {
    // The step's last write to each key.
    let mut keys: BTreeMap<Option<Lv>, BTreeMap<String, Lv>> = BTreeMap::new();
    for &w in writes {
        let (map, key, _) = log.view().write(w).expect("a map's write");
        let last = keys.entry(map).or_default().entry(key.to_string()).or_insert(w);
        *last = (*last).max(w);
    }
    // What a write set, a new container named by its write.
    let set = |log: Log<'_, T>, w: Lv| match log.write(w).expect("a map's write").2 {
        Some(Value::New(_)) => Some(Value::Ref(w)),
        other => other.cloned(),
    };
    // Each key's winner now and when the step began, from the kept maps
    // where they have it, else from the history (read once per map).
    let mut puts: Vec<(Option<Lv>, String, Option<Lv>)> = Vec::new();
    for (map, keys) in keys {
        // Each key's winner now and at `before`, by the history.
        let mut history: Option<(BTreeMap<String, Lv>, BTreeMap<String, Lv>)> = None;
        for (key, mine) in keys {
            let kept = maps.as_deref().map(|ms| (ms.get(map, &key).map(|e| e.by), ms.noted(steps.step, map, &key)));
            if !matches!(kept, Some((_, Some(_)))) && history.is_none() {
                history = Some((winners(log.view(), map, now), winners(log.view(), map, before)));
            }
            let (then, was) = match kept {
                Some((then, Some(was))) => {
                    debug_assert_eq!(then, winners(log.view(), map, now).get(&key).copied(), "kept maps differ from the history");
                    debug_assert_eq!(was, winners(log.view(), map, before).get(&key).copied(), "a map note differs from the history");
                    (then, was)
                }
                Some((then, None)) => (then, history.as_ref().expect("read").1.get(&key).copied()),
                None => {
                    let (t, w) = history.as_ref().expect("read");
                    (t.get(&key).copied(), w.get(&key).copied())
                }
            };
            // Put back only what's still the step's: its write wins, or this
            // agent's own undo or redo since put the step's value back (an
            // undo of the step after it). Anyone else's write since stays.
            let still = then.is_some_and(|by| {
                in_step.contains(&by) || (log.view().event(by).agent == agent && set(log.view(), by) == set(log.view(), mine))
            });
            if still {
                if let Some(ms) = maps.as_deref_mut() {
                    ms.note_held(steps.undo, map, &key, then);
                }
                puts.push((map, key, was));
            }
        }
    }
    for (map, key, was) in puts {
        v = match was.map(|w| (w, log.view().write(w).expect("a map's write").2.cloned())) {
            Some((w, Some(Value::New(_)))) => log.add_set(map, agent, &v, &key, Value::Ref(w)),
            Some((_, Some(value))) => log.add_set(map, agent, &v, &key, value),
            Some((_, None)) | None => log.add_remove(map, agent, &v, &key),
        };
    }
    v
}

/// Each key of `map` written by `version`, with its winning write.
fn winners<T: Clone>(log: Log<'_, T>, map: Option<Lv>, version: &[Lv]) -> BTreeMap<String, Lv> {
    log.map_writes(map, version).into_iter().map(|(k, w)| (k, w.by)).collect()
}

/// Undoes one container's part of a step, as [`Accountant::text_reversal`]
/// read it: deletes `at` again, in runs from the end, and undoes
/// `to_undo`.
fn reverse_text<T: Clone>(
    log: &mut OpLog<T>,
    agent: AgentId,
    mut v: Vec<Lv>,
    text: Lv,
    mut at: Vec<usize>,
    to_undo: Vec<Lv>,
) -> Vec<Lv> {
    while let Some(&last) = at.last() {
        let mut first = last;
        while at.len() > 1 && at[at.len() - 2] + 1 == first {
            at.pop();
            first -= 1;
        }
        at.pop();
        v = log.delete_from(Some(text), agent, &v, first..last + 1);
    }
    if !to_undo.is_empty() {
        v = log.add_undo(agent, &v, to_undo);
    }
    v
}

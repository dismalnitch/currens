//! Undo groups (#14): a person's steps, undone and redone one at a time.
//!
//! The editor decides what a step is, with
//! [`OpLog::begin_group`]/[`OpLog::end_group`] (a typed word, a paste, a
//! section move's delete and paste); groups never span writers. Undoing a step
//! makes a step of its own that reverses only the step's own effects:
//! - its inserts are deleted, where they show;
//! - its deletes are undone: one kind-2 run;
//! - an undelete in it is reversed by a new delete (deletes stay undone
//!   for good);
//! - its marks go back to the levels their items had before it, where the
//!   step's mark is still the latest.
//!
//! What cancels out inside the step (a delete it also undid) is left alone. Concurrent edits by others inside what it
//! touched survive, as they do with undelete. A redo reverses the undo's
//! step the same way, so a move comes back with the same copies.
//!
//! Which step is next to undo or redo is read from the history: an undo's
//! step says which step it undid, a redo's which it redid, and each step
//! which came before (see `steps.rs`). So undo carries on after a document
//! is closed and opened again, and across a person's devices.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::ops::Range;

use crate::items::Element;
use crate::accountant::Accountant;
use crate::container::{Container, Reversal};
use crate::{ListState, MapState, TreeState};
use crate::oplog::Log;
use crate::oplog::{AgentId, Kind, Lv, Op, OpLog};
use crate::steps::{StepId, StepKind};
use crate::value::ContainerKind;
use crate::walk::Change;

/// Where undo starts here: events before it are never undone. This
/// replica's, never saved or sent.
#[derive(Clone, Default)]
pub(crate) struct Floors {
    by: HashMap<(AgentId, Option<String>), Lv>,
}

impl Floors {
    fn get(&self, agent: AgentId, label: Option<&str>) -> Lv {
        let of = |l: Option<&str>| self.by.get(&(agent, l.map(str::to_string))).copied().unwrap_or(0);
        of(None).max(if label.is_some() { of(label) } else { 0 })
    }
}

impl Accountant {
    /// Undoes the latest step that isn't undone of the person `agent`
    /// writes for, as a step of its own, by `agent`, made at
    /// [`version`](Self::version) and merged: returns the changes that
    /// bring the document there. `None` if there's nothing to undo.
    /// `agent`'s open step, if any, is ended first.
    pub fn undo_group<'a, T: Element>(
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
    pub fn make_undo<T: Element>(&mut self, log: &mut OpLog<T>, agent: AgentId) -> Option<Vec<Lv>> {
        self.make_undo_in(log, agent, None)
    }

    /// As [`make_undo`](Self::make_undo), but only among the steps with
    /// `label` (see [`Graph::set_label`](crate::Graph::set_label)),
    /// whatever was done since under others: that stays, as another
    /// person's would. The undo's own step takes the label of the step it
    /// undoes, so undoing with a label and without can be mixed.
    pub fn make_undo_in<T: Element>(
        &mut self,
        log: &mut OpLog<T>,
        agent: AgentId,
        label: Option<&str>,
    ) -> Option<Vec<Lv>> {
        self.make_undo_kept(log, agent, label, None)
    }

    /// As [`make_undo_in`](Self::make_undo_in), reading the lists, maps,
    /// trees and texts from `kept` (caught up with `log`) where it can, not
    /// working them out from the history (currens#113). They take in the
    /// undo's events; the next [`catch_up`](crate::ListState::catch_up)
    /// reports what those changed.
    pub fn make_undo_kept<T: Element>(
        &mut self,
        log: &mut OpLog<T>,
        agent: AgentId,
        label: Option<&str>,
        kept: Option<Kept<'_>>,
    ) -> Option<Vec<Lv>> {
        assert!(!log.in_group(agent), "an undo inside a group");
        log.end_step(agent);
        let step = self.next_undo_in(log.view(), agent, label)?;
        Some(self.reverse_steps(log, agent, StepKind::Undo(step), &[step], kept))
    }

    /// Redoes the step last undone for the person `agent` writes for, if
    /// they did nothing new since: the undo's step reversed, as a step of
    /// its own. `None` if there's nothing to redo.
    pub fn redo_group<'a, T: Element>(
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
    pub fn make_redo<T: Element>(&mut self, log: &mut OpLog<T>, agent: AgentId) -> Option<Vec<Lv>> {
        self.make_redo_in(log, agent, None)
    }

    /// As [`make_redo`](Self::make_redo), among the steps with `label`:
    /// nothing to redo once there's a new step with it, whatever was done
    /// under others.
    pub fn make_redo_in<T: Element>(
        &mut self,
        log: &mut OpLog<T>,
        agent: AgentId,
        label: Option<&str>,
    ) -> Option<Vec<Lv>> {
        self.make_redo_kept(log, agent, label, None)
    }

    /// As [`make_redo_in`](Self::make_redo_in), with `kept` as
    /// [`make_undo_kept`](Self::make_undo_kept) takes it.
    pub fn make_redo_kept<T: Element>(
        &mut self,
        log: &mut OpLog<T>,
        agent: AgentId,
        label: Option<&str>,
        kept: Option<Kept<'_>>,
    ) -> Option<Vec<Lv>> {
        assert!(!log.in_group(agent), "a redo inside a group");
        log.end_step(agent);
        let (step, undos) = log.step_to_redo(agent, label, self.floors.get(agent, label))?;
        Some(self.reverse_steps(log, agent, StepKind::Redo(step), &undos, kept))
    }

    /// Reverses `steps`, the latest first, as one step by `agent`, which is
    /// `kind`: the version after. With nothing to change, the step is an
    /// event that changes nothing, so the history still says it was made.
    fn reverse_steps<T: Element>(
        &mut self,
        log: &mut OpLog<T>,
        agent: AgentId,
        kind: StepKind,
        steps: &[StepId],
        mut kept: Option<Kept<'_>>,
    ) -> Vec<Lv> {
        let (StepKind::Undo(of) | StepKind::Redo(of)) = kind else {
            unreachable!("only an undo or a redo reverses steps")
        };
        let label = log.step_label_id(of);
        let start = log.len();
        log.begin_group(agent);
        log.steps.marking[agent.index()] = Some((kind, label));
        let mut v = self.version().to_vec();
        // The first over these books. Two devices can each have undone a
        // step without seeing the other: the rest, over the books after it.
        let mut after: Option<Accountant> = None;
        for &s in steps {
            let seqs = log.step_seqs(s);
            v = match &mut after {
                None => self.reverse(log, agent, s.agent, seqs, kept.take()),
                Some(books) => books.reverse(log, agent, s.agent, seqs, None),
            };
            if steps.len() > 1 {
                after.get_or_insert_with(|| self.clone()).merge(log.view(), &v);
            }
        }
        if log.len() == start {
            v = log.add_nothing(agent, &v);
        }
        log.end_group(agent);
        v
    }

    /// The step [`make_undo`](Self::make_undo) would undo next for
    /// `agent`'s person, without undoing it: for an undo menu's "Undo Add
    /// highlight" (#84). `agent`'s open step, if any, isn't one yet.
    pub fn next_undo<T: Element>(&self, log: Log<'_, T>, agent: AgentId) -> Option<StepId> {
        self.next_undo_in(log, agent, None)
    }

    /// As [`next_undo`](Self::next_undo), among the steps with `label`.
    pub fn next_undo_in<T: Element>(&self, log: Log<'_, T>, agent: AgentId, label: Option<&str>) -> Option<StepId> {
        log.step_to_undo(agent, label, self.floors.get(agent, label))
    }

    /// The step [`make_redo`](Self::make_redo) would redo next for
    /// `agent`'s person: the step an undo undid, not the undo. `None` if
    /// there's nothing to redo, as after a new edit.
    pub fn next_redo<T: Element>(&self, log: Log<'_, T>, agent: AgentId) -> Option<StepId> {
        self.next_redo_in(log, agent, None)
    }

    /// As [`next_redo`](Self::next_redo), among the steps with `label`.
    pub fn next_redo_in<T: Element>(&self, log: Log<'_, T>, agent: AgentId, label: Option<&str>) -> Option<StepId> {
        log.step_to_redo(agent, label, self.floors.get(agent, label)).map(|(step, _)| step)
    }

    /// Starts undo by `agent` here: no step so far is undone by it, under
    /// any label. For an app that wants undo to reach back only so far.
    pub fn start_undo<T: Element>(&mut self, log: Log<'_, T>, agent: AgentId) {
        self.start_undo_in(log, agent, None);
    }

    /// Starts undo by `agent` in `label` here: none of the steps so far
    /// is undone in it. For a history that holds only what's done after it
    /// starts (an app's page, from when it's shown).
    pub fn start_undo_in<T: Element>(&mut self, log: Log<'_, T>, agent: AgentId, label: Option<&str>) {
        self.floors.by.insert((agent, label.map(str::to_string)), log.len());
    }

    /// Makes the events that reverse step `seqs` of `of`'s, as `agent`, at
    /// this version, in the step that's open: the version after.
    fn reverse<T: Element>(
        &mut self,
        log: &mut OpLog<T>,
        agent: AgentId,
        of: AgentId,
        seqs: Range<u64>,
        kept: Option<Kept<'_>>,
    ) -> Vec<Lv> {
        // Kept lists help only if they're at the log's latest now.
        // Kept states are read container by container, each only while
        // it's trusted: caught up when the undo began, and nothing of its
        // own landed since (see `container.rs`).
        let (mut lists, mut maps, mut trees, texts) = match kept {
            Some(k) => (Some(k.lists), Some(k.maps), Some(k.trees), k.texts),
            None => (None, None, None, HashMap::new()),
        };
        // This undo's own step: its first event, and the version it begins
        // at, where its redo finds what it touched (currens#113).
        let undo_first = log.len();
        let undo_from = log.version().to_vec();
        let events = log.events_of(of, seqs);
        let in_step: HashSet<Lv> = events.iter().copied().collect();
        // What the step undid itself, inside it: left alone, and so is
        // what undid it.
        let mut cancelled: HashSet<Lv> = HashSet::new();
        for &e in &events {
            // In whichever text (#69).
            let target = match log.view().op_raw(e) {
                Op::Undelete { target } => target,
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
        // Each container's share of the step: every text's (the content's
        // too, `None`), each list's, the maps' writes and the trees' moves.
        let mut texts_of: BTreeMap<Option<Lv>, Vec<Lv>> = BTreeMap::new();
        let mut lists_of: BTreeMap<Lv, Vec<Lv>> = BTreeMap::new();
        let mut writes: Vec<Lv> = Vec::new();
        let mut moves: Vec<Lv> = Vec::new();
        for &e in &events {
            if cancelled.contains(&e) {
                continue;
            }
            let log = log.view();
            match log.event(e).op {
                Op::Elsewhere => match log.target(e) {
                    _ if log.write(e).is_some() => writes.push(e),
                    _ if log.tree_move(e).is_some() => moves.push(e),
                    Some(c) if log.container_kind(c) == Some(ContainerKind::List) => lists_of.entry(c).or_default().push(e),
                    Some(c) => texts_of.entry(Some(c)).or_default().push(e),
                    // An undo that changed nothing: nothing to reverse.
                    None => debug_assert_eq!(log.raw_kind(e), Kind::Nothing),
                },
                _ => texts_of.entry(None).or_default().push(e),
            }
        }
        let mut v = self.version().to_vec();
        let now = v.clone();
        // Each container the step touched reverses its own events. They
        // commute (see `container.rs`): any order makes the same document,
        // and this one, the order the step last touched them, is the one
        // the step's own events are in.
        let mut units: Vec<(Lv, Unit)> = Vec::new();
        for (t, evs) in texts_of {
            units.push((*evs.last().expect("an event"), Unit::Text(t, evs)));
        }
        for (c, evs) in lists_of {
            units.push((*evs.last().expect("an event"), Unit::List(c, evs)));
        }
        let mut by_map: BTreeMap<Option<Lv>, Vec<Lv>> = BTreeMap::new();
        for w in writes {
            by_map.entry(MapState::container_of(log.view(), w).expect("a map's write")).or_default().push(w);
        }
        units.extend(by_map.into_iter().map(|(m, evs)| (*evs.last().expect("a write"), Unit::Map(m, evs))));
        let mut by_tree: BTreeMap<Lv, Vec<Lv>> = BTreeMap::new();
        for m in moves {
            by_tree.entry(TreeState::container_of(log.view(), m).expect("a tree's move")).or_default().push(m);
        }
        units.extend(by_tree.into_iter().map(|(t, evs)| (*evs.last().expect("a move"), Unit::Tree(t, evs))));
        units.sort_by_key(|&(last, _)| last);
        if self.units_backwards {
            units.reverse();
        }
        // A step whose events all cancelled has no first event to read.
        let before = events.first().map(|&e| log.view().event(e).parents).unwrap_or_default();
        let r = Reversal {
            in_step: &in_step,
            step: events.first().copied().unwrap_or(undo_first),
            undo: undo_first,
            now: &now,
            undo_from: &undo_from,
            before: &before,
            books: self,
        };
        for (_, unit) in units {
            v = match unit {
                Unit::Text(None, evs) => self.reverse_in_text(log, agent, v, None, &evs),
                Unit::Text(Some(c), evs) => {
                    // The text's own books, if they're at the undo's start;
                    // else built there.
                    let built;
                    let books = match texts.get(&c) {
                        Some(&b) if b.version() == now.as_slice() => b,
                        _ => {
                            let mut b = Accountant::new();
                            b.merge(log.view().view_of(c), &now);
                            built = b;
                            &built
                        }
                    };
                    books.reverse_in_text(log, agent, v, Some(c), &evs)
                }
                Unit::List(c, evs) => {
                    let kept = trusted(lists.as_deref_mut(), log.view(), &r, c);
                    ListState::reverse(kept, log, agent, &r, c, &evs, v)
                }
                Unit::Map(m, evs) => {
                    let kept = trusted(maps.as_deref_mut(), log.view(), &r, m);
                    MapState::reverse(kept, log, agent, &r, m, &evs, v)
                }
                Unit::Tree(t, evs) => {
                    let kept = trusted(trees.as_deref_mut(), log.view(), &r, t);
                    TreeState::reverse(kept, log, agent, &r, t, &evs, v)
                }
            };
        }
        v
    }

    /// Reverses `evs`, a step's events in text `text` (`None`: the
    /// content), over these books, that text's at the undo's start: its
    /// marks put back, its inserts deleted where they show, its deletes
    /// undone. Returns the version after, from `v`.
    #[allow(clippy::too_many_arguments)]
    fn reverse_in_text<T: Element>(
        &self,
        log: &mut OpLog<T>,
        agent: AgentId,
        mut v: Vec<Lv>,
        text: Option<Lv>,
        evs: &[Lv],
    ) -> Vec<Lv> {
        let mut to_delete: BTreeSet<Lv> = BTreeSet::new();
        let mut to_undo: Vec<Lv> = Vec::new();
        let mut marks: Vec<(Lv, Vec<Lv>)> = Vec::new();
        // What the step's undeletes brought back, read all at once.
        let undeleted: Vec<Lv> = evs
            .iter()
                        .filter_map(|&e| match log.text_view(text).op(e) {
                Op::Undelete { target } => Some(target),
                _ => None,
            })
            .collect();
        let brought: HashMap<Lv, Lv> = undeleted
            .iter()
            .copied()
            .zip(self.deleted_by_each(log.text_view(text), &undeleted))
            .collect();
        for &e in evs {
            match log.text_view(text).event(e).op {
                Op::Insert { .. } => {
                    to_delete.insert(e);
                }
                Op::Delete { .. } => to_undo.push(e),
                Op::Undelete { target } => {
                    to_delete.insert(brought[&target]);
                }
                Op::Mark { .. } => marks.push((e, log.text_view(text).event(e).parents)),
                // Another container's: not in this text's own history.
                Op::Elsewhere => unreachable!("a text's own events"),
            }
        }
        let to_undo = self.not_the_steps_own(log.text_view(text), evs, &to_delete, to_undo);
        // Marks back where they were before the step: positions don't move.
        // An item that's deleted now (a move's original, #68) gets its
        // mark back once the undo below has revived it.
        let mut revived_marks = Vec::new();
        for (item, level) in self.old_levels(log.text_view(text), evs, &marks) {
            match self.identities().positions(&[item].into()).first() {
                Some(&(_, pos)) => v = log.add_mark(text, agent, &v, pos, level),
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
            v = log.add_delete(text, agent, &v, first..last + 1);
        }
        // Deletes undone, by identity: one kind-2 run.
        if !to_undo.is_empty() {
            v = log.add_undo(agent, &v, to_undo);
        }
        if !revived_marks.is_empty() {
            let items: BTreeSet<Lv> = revived_marks.iter().map(|&(item, _)| item).collect();
            let at: HashMap<Lv, usize> = self.shown_after(log.text_view(text), &v, &items).into_iter().collect();
            for (item, level) in revived_marks {
                if let Some(&pos) = at.get(&item) {
                    v = log.add_mark(text, agent, &v, pos, level);
                }
            }
        }
        v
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
    pub(crate) fn list_reversal<U: Element>(&self, own: Log<'_, U>, now: &[Lv], evs: &[Lv]) -> (Vec<usize>, Vec<Lv>) {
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
                _ => unreachable!("a list holds only inserts, deletes and undeletes"),
            }
        }
        let to_undo = books.not_the_steps_own(own, evs, &to_delete, to_undo);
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
    fn shown_after<T: Element>(&self, log: Log<'_, T>, v: &[Lv], items: &BTreeSet<Lv>) -> Vec<(Lv, usize)> {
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

    /// Of a step's `deletes`, those of items that were there before it:
    /// one the step put in and took out again (`put_in`: a letter typed and
    /// backspaced) stays out when the step is undone.
    fn not_the_steps_own<T: Element>(
        &self,
        log: Log<'_, T>,
        evs: &[Lv],
        put_in: &BTreeSet<Lv>,
        mut deletes: Vec<Lv>,
    ) -> Vec<Lv> {
        // Only a delete after the step first put something in can be one,
        // so a move (a delete, then a paste) reads nothing here.
        let Some(&first) = evs.iter().find(|&&e| !matches!(log.op(e), Op::Delete { .. } | Op::Mark { .. })) else {
            return deletes;
        };
        let after = deletes.split_off(deletes.partition_point(|&d| d < first));
        let items = self.deleted_by_each(log, &after);
        deletes.extend(after.into_iter().zip(items).filter(|(_, item)| !put_in.contains(item)).map(|(d, _)| d));
        deletes
    }

    /// The items deletes `ds` removed, in order: [`deleted_by`](Self::deleted_by)
    /// for each, but deletes the books no longer remember, each made just
    /// after the one before (a run of them, as deleting or moving a
    /// chapter makes), are read from one copy of the books, not one each:
    /// the books kept at a recent version if the run's start is one, or
    /// else rebuilt.
    pub(crate) fn deleted_by_each<T: Element>(&self, log: Log<'_, T>, ds: &[Lv]) -> Vec<Lv> {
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
    pub(crate) fn deleted_by<T: Element>(&self, log: Log<'_, T>, d: Lv) -> Lv {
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
    fn old_levels<T: Element>(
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
    fn old_levels_replayed<T: Element>(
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
/// (currens#113), each caught up with the log; each takes in the undo's
/// events.
/// One container's share of a step being undone: its events.
enum Unit {
    Text(Option<Lv>, Vec<Lv>),
    List(Lv, Vec<Lv>),
    Map(Option<Lv>, Vec<Lv>),
    Tree(Lv, Vec<Lv>),
}

/// `kept`, if it's trusted for container `id` now: caught up when the undo
/// began, and nothing of its own landed since. Debug builds check it
/// against the history.
fn trusted<'k, C: Container, T: Element>(kept: Option<&'k mut C>, log: Log<'_, T>, r: &Reversal<'_>, id: C::Id) -> Option<&'k mut C> {
    let kept = kept.filter(|k| k.seen() >= r.undo && k.trusted(log, id))?;
    if cfg!(debug_assertions) {
        kept.check(log, id);
    }
    Some(kept)
}

pub struct Kept<'a> {
    pub lists: &'a mut crate::ListState,
    pub maps: &'a mut crate::MapState,
    pub trees: &'a mut crate::TreeState,
    /// Each text container's own books, by the event that made it (the
    /// content's are the books the undo is made on).
    pub texts: HashMap<Lv, &'a Accountant>,
}





/// Undoes one container's part of a step, as [`Accountant::list_reversal`]
/// read it: deletes `at` again, in runs from the end, and undoes
/// `to_undo`.
pub(crate) fn reverse_text<T: Element>(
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


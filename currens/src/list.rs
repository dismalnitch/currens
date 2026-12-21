//! Lists (#82): values in order, edited as a text is, in the one log with
//! everything else (#69).
//!
//! A list's events are a text's: inserts (of values), deletes, undeletes,
//! and copies, so a move is a delete and a copy of what it deleted, in one
//! step (#68). What's new is how a list shows them, as decided on #82: a
//! moved item shows **once**. Its places are its original and every copy
//! moves made of it: every insert sharing one came-from root. The one
//! shown is the live place that came alive latest, by its insert or by
//! the latest undelete that brought it back (Lamport time, then the order
//! concurrent inserts use). Two people moving one item at once: the later
//! move wins, everywhere. An undo of a move brings the original back as
//! itself, and that's the latest, so the undo wins, even over a move made
//! since. The others are still in the sequence, hidden.
//!
//! And undo and redo put every item their step touched back where it
//! showed just before that step (decided 2026-11-30), even where someone
//! else's move or remove won in between: where reviving the place doesn't
//! do it, a copy of it goes there.

use std::collections::HashMap;

use crate::accountant::Accountant;
use crate::live::Live;
use crate::oplog::Log;
use crate::oplog::{Lv, OpLog, RunOp};
use crate::value::Value;

/// One live place in a list's sequence (#82): a value's insert that's
/// there now.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Place {
    /// Where it is in the sequence, counting hidden places too: what
    /// [`OpLog::add_list_insert`] and [`OpLog::add_list_delete`] take.
    pub pos: usize,
    /// The insert that's here.
    pub place: Lv,
    /// The item it's a place of: the root of its copies, the same through
    /// every move.
    pub item: Lv,
    /// Whether the list shows it: the item's latest place to come alive.
    pub shown: bool,
    pub value: Value,
}

impl<T: Clone> OpLog<T> {






    /// Puts `values` in list `list` at index `index` of the items it shows
    /// at `parents`, as `agent`. Returns the version after.
    pub fn list_insert(
        &mut self,
        list: Lv,
        agent: crate::AgentId,
        parents: &[Lv],
        index: usize,
        values: Vec<Value>,
    ) -> Vec<Lv> {
        let pos = self.view().list_pos(list, parents, index);
        self.add_list_insert(list, agent, parents, pos, values)
    }

    /// Takes item `index` (of those shown at `parents`) out of list
    /// `list`: every live place of it, so no other shows instead. A tree's
    /// node (#71) is taken out of every list it has a place in, the one it
    /// shows at last, so an undo brings that one back last and it shows
    /// there again. Returns the version after.
    pub fn list_remove(
        &mut self,
        list: Lv,
        agent: crate::AgentId,
        parents: &[Lv],
        index: usize,
    ) -> Vec<Lv> {
        let item = self.view().shown_item(list, parents, index);
        if !self.view().is_node(item) {
            return self.remove_places(list, agent, parents, item);
        }
        let mut places: Vec<(Lv, Place)> = Vec::new();
        for l in self.view().lists(parents) {
            places.extend(
                self.view().list_places(l, parents)
                    .into_iter()
                    .filter(|p| p.item == item)
                    .map(|p| (l, p)),
            );
        }
        places.sort_by_key(|(_, p)| p.shown);
        self.begin_group(agent);
        let v = self.delete_places(agent, parents, &places);
        self.end_group(agent);
        v
    }


    /// Takes every live place of `item` out of `list` alone, the one shown
    /// last.
    fn remove_places(&mut self, list: Lv, agent: crate::AgentId, parents: &[Lv], item: Lv) -> Vec<Lv> {
        let mut places: Vec<(Lv, Place)> = self
            .view().list_places(list, parents)
            .into_iter()
            .filter(|p| p.item == item)
            .map(|p| (list, p))
            .collect();
        places.sort_by_key(|(_, p)| p.shown);
        self.delete_places(agent, parents, &places)
    }

    /// Deletes `places` (each in its list, at its position at `parents`),
    /// in that order: an undo brings them back in the same order, so the
    /// last comes alive last.
    pub(crate) fn delete_places(&mut self, agent: crate::AgentId, parents: &[Lv], places: &[(Lv, Place)]) -> Vec<Lv> {
        let mut v = parents.to_vec();
        let mut gone: Vec<(Lv, usize)> = Vec::new();
        for (l, p) in places {
            let before = gone.iter().filter(|&&(gl, gp)| gl == *l && gp < p.pos).count();
            let pos = p.pos - before;
            v = self.add_list_delete(*l, agent, &v, pos..pos + 1);
            gone.push((*l, p.pos));
        }
        v
    }

    /// Moves item `from` of list `list` (of those shown at `parents`) to
    /// index `to` of the list without it, as `agent`, in one step (#82): a
    /// delete of its every live place, and a copy of the one shown.
    /// Returns the version after.
    pub fn list_move(
        &mut self,
        list: Lv,
        agent: crate::AgentId,
        parents: &[Lv],
        from: usize,
        to: usize,
    ) -> Vec<Lv> {
        let places = self.view().list_places(list, parents);
        let shown = places
            .iter()
            .filter(|p| p.shown)
            .nth(from)
            .expect("an item at the index")
            .place;
        let item = self.view().shown_item(list, parents, from);
        self.begin_group(agent);
        let v = self.remove_places(list, agent, parents, item);
        let pos = self.view().list_pos(list, &v, to);
        let v = self.add_list_paste(list, agent, &v, pos, &[shown]);
        self.end_group(agent);
        v
    }






    /// Puts each of `items` back where it showed at `before`, after an undo
    /// or redo made up to `v` (#82, as decided 2026-11-30): undo and redo
    /// put every item their step touched where it showed just before the
    /// step they reverse, even where someone else's move or remove won in
    /// between. Where reviving didn't do it (another writer deleted the
    /// place too, or a later place shows), a copy of the place goes where
    /// it was, and shows, being the latest. Returns the version after.
    ///
    /// With `lists` (caught up with the log when the undo began), the
    /// lists then and now are read from it where it has them, not worked
    /// out from the history (mamre#113): it takes in the undo's own events
    /// as they're made, and reports them at its next `catch_up`.
    pub(crate) fn put_back(
        &mut self,
        agent: crate::AgentId,
        mut v: Vec<Lv>,
        before: &[Lv],
        items: &[Lv],
        step: Lv,
        mut lists: Option<&mut crate::ListState>,
    ) -> Vec<Lv> {
        let mut done = std::collections::HashSet::new();
        for &item in items {
            if !done.insert(item) {
                continue;
            }
            if let Some(ls) = lists.as_deref_mut() {
                ls.catch_up_quietly(self.view());
            }
            let ls = lists.as_deref();
            // Where the step found it, if that was noted as it was made.
            if let Some(anchor) = ls.and_then(|ls| ls.anchor(step, item)) {
                let pos = match anchor {
                    crate::lists::Anchor::Absent => {
                        debug_assert_eq!(self.view().showing(item, before), None, "an anchor differs from the history");
                        continue;
                    }
                    crate::lists::Anchor::Showed { list, place, .. } => {
                        debug_assert_eq!(self.view().showing(item, before), Some((*list, *place)), "an anchor differs from the history");
                        if self.view().showing_kept(item, &v, ls) == Some((*list, *place)) {
                            continue;
                        }
                        let now = self.view().list_live(*list, &v, ls);
                        let pos = self.view().anchored_pos(anchor, &now).unwrap_or_else(|| self.view().put_back_pos(*list, *place, before, &now));
                        debug_assert_eq!(pos, self.view().put_back_pos(*list, *place, before, &now), "an anchor differs from the history");
                        (*list, *place, pos)
                    }
                };
                v = self.add_list_paste(pos.0, agent, &v, pos.2, &[pos.1]);
                continue;
            }
            let Some((list, place)) = self.view().showing_kept(item, before, ls) else {
                continue;
            };
            if self.view().showing_kept(item, &v, ls) == Some((list, place)) {
                continue;
            }
            let now = self.view().list_live(list, &v, ls);
            let then = self.view().list_live(list, before, ls);
            let pos = put_back_among(place, &then, &now);
            v = self.add_list_paste(list, agent, &v, pos, &[place]);
        }
        v
    }


}

impl<'a, T: Clone> Log<'a, T> {
    /// The item `place` is a place of: the insert its chain of copies
    /// started from. For a tree's node (#71), the node, in whichever list:
    /// the insert that made it, which a reference to it names.
    pub fn list_item(&self, mut place: Lv) -> Lv {
        while let Some(s) = self.source(place) {
            place = s;
        }
        match self.list_value(place) {
            Some(&Value::Ref(node)) if self.is_node(node) => node,
            _ => place,
        }
    }

    /// Every live place of list `list` at `version`, in order (#82), each
    /// saying whether it shows. A tree's node (#71) shows in the one list
    /// the tree puts it in, at the place it puts it.
    pub fn list_places(&self, list: Lv, version: &[Lv]) -> Vec<Place> {
        let mut places: Vec<Place> = self.places_by_list(list, version).into_iter().map(|(p, _)| p).collect();
        if places.iter().any(|p| self.is_node(p.item)) {
            let tree = self.placement(version);
            for p in places.iter_mut().filter(|p| self.is_node(p.item)) {
                p.shown = tree.get(&p.item).is_some_and(|at| at.place == p.place);
            }
        }
        places
    }

    /// [`list_places`](Self::list_places) by this list alone, each with
    /// when it came alive: a node shows here as any item does.
    #[allow(clippy::type_complexity)]
    pub(crate) fn places_by_list(&self, list: Lv, version: &[Lv]) -> Vec<(Place, (u64, (&str, u64)))> {
        let own = self.list_view(list);
        let mut books = Accountant::new();
        books.merge(own, version);
        let seen = self.closure(version);
        let mut alive: HashMap<Lv, Lv> = HashMap::new();
        for run in own.own_runs_from(0) {
            if let RunOp::Undelete { target, len } = *run.op {
                for k in 0..len {
                    let u = run.start + k;
                    if seen[u] {
                        self.revived(&mut alive, books.deleted_by(own.view(), target + k), u);
                    }
                }
            }
        }
        self.places_of(&books, &alive)
            .into_iter()
            .map(|(p, came)| (p, (self.lamport(came), self.order_key(came))))
            .collect()
    }

    /// Notes that undelete `u` brought `place` back: when each place came
    /// alive is its insert, or the latest undelete that brought it back.
    pub(crate) fn revived(&self, alive: &mut HashMap<Lv, Lv>, place: Lv, u: Lv) {
        let key = |lv: Lv| (self.lamport(lv), self.order_key(lv));
        let e = alive.entry(place).or_insert(u);
        if key(u) > key(*e) {
            *e = u;
        }
    }

    /// A list's places from its books and when each came back (`alive`,
    /// by [`revived`](Self::revived)): each with the event it came alive
    /// by, and whether it shows by this list alone.
    pub(crate) fn places_of(&self, books: &Accountant, alive: &HashMap<Lv, Lv>) -> Vec<(Place, Lv)> {
        let ids = books.identities();
        let key = |lv: Lv| (self.lamport(lv), self.order_key(lv));
        let mut places: Vec<(Place, Lv)> = (0..ids.len())
            .map(|pos| {
                let place = ids.item(pos);
                let came = alive
                    .get(&place)
                    .copied()
                    .filter(|&u| key(u) > key(place))
                    .unwrap_or(place);
                let p = Place {
                    pos,
                    place,
                    item: self.list_item(place),
                    shown: false,
                    value: self.list_value(place).expect("a list's insert").clone(),
                };
                (p, came)
            })
            .collect();
        let mut best: HashMap<Lv, usize> = HashMap::new();
        for (i, (p, came)) in places.iter().enumerate() {
            match best.get(&p.item) {
                Some(&j) if key(places[j].1) >= key(*came) => {}
                _ => {
                    best.insert(p.item, i);
                }
            }
        }
        for i in best.into_values() {
            places[i].0.shown = true;
        }
        places
    }

    /// Where an insert at index `index` of the items shown at `version`
    /// goes in the sequence: before the item there, or at the end.
    fn list_pos(&self, list: Lv, version: &[Lv], index: usize) -> usize {
        let places = self.list_places(list, version);
        let shown: Vec<&Place> = places.iter().filter(|p| p.shown).collect();
        assert!(
            index <= shown.len(),
            "index {index} is past the list's {} items",
            shown.len()
        );
        shown.get(index).map_or(places.len(), |p| p.pos)
    }

    /// The item shown at `index` of `list`.
    fn shown_item(&self, list: Lv, version: &[Lv], index: usize) -> Lv {
        self.list_places(list, version)
            .iter()
            .filter(|p| p.shown)
            .nth(index)
            .expect("an item at the index")
            .item
    }

    /// List `list`'s items at `version`, in order, each once (#82): its
    /// item (the same through every move) and its value.
    pub fn list(&self, list: Lv, version: &[Lv]) -> Vec<(Lv, Value)> {
        self.list_places(list, version)
            .into_iter()
            .filter(|p| p.shown)
            .map(|p| (p.item, p.value))
            .collect()
    }

    /// The items a step's events `evs` in list `list` touched (#82): what
    /// they put in, took out or brought back. Read at `now`, the version
    /// before the undo or redo reversing them.
    pub(crate) fn items_touched(&self, list: Lv, evs: &[Lv], now: &[Lv]) -> Vec<Lv> {
        let own = self.list_view(list);
        let mut books = Accountant::new();
        books.merge(own, now);
        // The items each delete or undelete names, read all at once.
        let deletes: Vec<Lv> = evs
            .iter()
            .filter_map(|&e| match own.view().op(e) {
                crate::oplog::Op::Delete { .. } => Some(e),
                crate::oplog::Op::Undelete { target } => Some(target),
                _ => None,
            })
            .collect();
        let mut removed = books.deleted_by_each(own.view(), &deletes).into_iter();
        evs.iter()
            .map(|&e| match own.view().op(e) {
                crate::oplog::Op::Insert { .. } => self.list_item(e),
                crate::oplog::Op::Delete { .. } | crate::oplog::Op::Undelete { .. } => {
                    self.list_item(removed.next().expect("one for each"))
                }
                _ => unreachable!("a list holds value inserts, deletes and undeletes"),
            })
            .collect()
    }

    /// Where `item` shows at `version`: its list and the place there.
    fn showing(&self, item: Lv, version: &[Lv]) -> Option<(Lv, Lv)> {
        if self.is_node(item) {
            let at = *self.placement(version).get(&item)?;
            return Some((at.list, at.place));
        }
        let list = self.target(item)?;
        if !self.closure(version)[list] {
            return None;
        }
        let p = self.list_places(list, version).into_iter().find(|p| p.shown && p.item == item)?;
        Some((list, p.place))
    }

    /// Where `item` shows at `version`, asking `lists` first: its kept
    /// versions answer without the history. Checked against the history
    /// in debug builds.
    fn showing_kept(&self, item: Lv, version: &[Lv], lists: Option<&crate::ListState>) -> Option<(Lv, Lv)> {
        let kept = lists.and_then(|ls| {
            if self.is_node(item) {
                let placed = ls.placement_at(version)?;
                return Some(placed.get(&item).map(|at| (at.list, at.place)));
            }
            let Some(list) = self.target(item) else {
                return Some(None);
            };
            let live = ls.live_at(list, version)?;
            Some(live.and_then(|live| live.shown_place_of(item)).map(|(_, slot)| (list, slot.place)))
        });
        match kept {
            Some(at) => {
                debug_assert_eq!(at, self.showing(item, version), "kept lists differ from the history");
                at
            }
            None => self.showing(item, version),
        }
    }

    /// List `list`'s live places at `version`, from `lists` where it has
    /// them, as [`showing_kept`](Self::showing_kept) does: otherwise worked
    /// out from the history.
    fn list_live(&self, list: Lv, version: &[Lv], lists: Option<&crate::ListState>) -> Live {
        match lists.and_then(|ls| ls.live_at(list, version)).flatten() {
            Some(live) => {
                debug_assert_eq!(live.places(), self.list_places(list, version), "kept lists differ from the history");
                live.clone()
            }
            None => Live::from_places(&self.list_places(list, version)),
        }
    }

    /// Where [`put_back`](Self::put_back) puts `place` back in `list`,
    /// among the places `now`, with the list at `before` worked out from
    /// the history.
    fn put_back_pos(&self, list: Lv, place: Lv, before: &[Lv], now: &Live) -> usize {
        put_back_among(place, &Live::from_places(&self.list_places(list, before)), now)
    }

    /// [`put_back_among`] from an anchor's neighbours alone: `None` if none
    /// of them is here and there were more than it kept on that side.
    fn anchored_pos(&self, anchor: &crate::lists::Anchor, now: &Live) -> Option<usize> {
        let crate::lists::Anchor::Showed { place, before, after, all_before, all_after, .. } = anchor else {
            return None;
        };
        let at = |lv: Lv| now.find(lv).map(|(spot, _)| spot.pos);
        if let Some(pos) = at(*place).or_else(|| after.iter().find_map(|&p| at(p))) {
            return Some(pos);
        }
        if !all_after {
            return None;
        }
        if let Some(pos) = before.iter().find_map(|&p| at(p).map(|x| x + 1)) {
            return Some(pos);
        }
        all_before.then_some(now.len())
    }
}

/// Where `place` goes back among the places `now`, from the places `then`
/// it was among: where it is, or before the first place after it then
/// that's still here, or after the last one before it, or at the end.
fn put_back_among(place: Lv, then: &Live, now: &Live) -> usize {
    let at = |lv: Lv| now.find(lv).map(|(spot, _)| spot.pos);
    let (spot, _) = then.find(place).expect("it showed there");
    let i = spot.pos;
    at(place)
        .or_else(|| (i + 1..then.len()).find_map(|j| at(then.at(j).expect("in the list").place)))
        .or_else(|| (0..i).rev().find_map(|j| at(then.at(j).expect("in the list").place).map(|x| x + 1)))
        .unwrap_or(now.len())
}

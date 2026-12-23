//! The slow, obviously-correct version: a plain list CRDT with tombstones,
//! replaying the whole history and rebuilding each event's own version of
//! the document from scratch, by definition, before applying it.
//!
//! No retreating, advancing or effect positions: an item exists at a
//! version if its insert is in it, and is visible if every delete in it that
//! removed it is undone there too (some undelete of it is in the version).
//! The walk must agree with this on every history. They share only the
//! ordering rule for concurrent inserts.
//!
//! # Marks
//!
//! A mark names an item, by position at its own version as a delete does,
//! and gives it a level: it starts a section at that level, or (0) not.
//! An item's level at a version is that of the latest of its marks there,
//! in Lamport time, then the order concurrent inserts use. It's the item's,
//! and stays while it's deleted.

use std::collections::HashMap;

use crate::items::Element;
use crate::oplog::Log;
use crate::oplog::{Lv, Op};
use crate::order::{Placed, place};
use crate::walk::tie_break;

/// One inserted item, for good: deletes only mark it.
struct Rec<T: Element> {
    id: Lv,
    left: Option<Lv>,
    right: Option<Lv>,
    deleted_by: Vec<Lv>,
    /// The mark events naming it.
    marks: Vec<Lv>,
    value: T,
}

impl<T: Element> Placed for Rec<T> {
    fn id(&self) -> Lv {
        self.id
    }
    fn left(&self) -> Option<Lv> {
        self.left
    }
    fn right(&self) -> Option<Lv> {
        self.right
    }
}

/// The document at `version`, the slow way.
pub fn checkout<T: Element>(log: Log<'_, T>, version: &[Lv]) -> Vec<T> {
    let state = replay(log);
    let visible = state.visible(&log.closure(version));
    visible.into_iter().map(|i| state.list[i].value.clone()).collect()
}

/// Which insert each item visible at `version` came from, in order: the
/// identities a replica's [`Identities`](crate::Identities) must hold.
#[doc(hidden)]
pub fn identities<T: Element>(log: Log<'_, T>, version: &[Lv]) -> Vec<Lv> {
    visible_ids(log, &log.closure(version))
}

/// Which insert each item visible at `at` (a version, as a set) came
/// from, in order: their identities.
pub(crate) fn visible_ids<T: Element>(log: Log<'_, T>, at: &[bool]) -> Vec<Lv> {
    let state = replay(log);
    state.visible(at).into_iter().map(|i| state.list[i].id).collect()
}

/// Each item in `version` whose level isn't 0 there, deleted or not, and
/// its level: what an outline must hold.
#[doc(hidden)]
pub fn levels<T: Element>(log: Log<'_, T>, version: &[Lv]) -> std::collections::BTreeMap<Lv, u8> {
    let at = log.closure(version);
    let state = replay(log);
    let key = |lv: Lv| (state.lamport[lv], log.order_key(lv));
    state
        .list
        .iter()
        .filter(|r| at[r.id])
        .filter_map(|r| {
            let latest = r.marks.iter().filter(|&&m| at[m]).max_by_key(|&&m| key(m))?;
            match log.event(*latest).op {
                Op::Mark { level, .. } if level > 0 => Some((r.id, level)),
                _ => None,
            }
        })
        .collect()
}

/// Every item ever inserted, in order.
struct State<T: Element> {
    list: Vec<Rec<T>>,
    /// Each delete's undeletes.
    undone_by: HashMap<Lv, Vec<Lv>>,
    lamport: Vec<u64>,
}

impl<T: Element> State<T> {
    fn index_of(&self, id: Lv) -> usize {
        self.list.iter().position(|r| r.id == id).unwrap()
    }

    /// Whether delete `d` is undone at `at`.
    fn undone(&self, d: Lv, at: &[bool]) -> bool {
        self.undone_by.get(&d).is_some_and(|us| us.iter().any(|&u| at[u]))
    }

    /// Where in the list the items visible at `at` are.
    fn visible(&self, at: &[bool]) -> Vec<usize> {
        let shows = |r: &Rec<T>| at[r.id] && r.deleted_by.iter().all(|&d| !at[d] || self.undone(d, at));
        (0..self.list.len()).filter(|&i| shows(&self.list[i])).collect()
    }

    /// The origins for an insert at visible position `pos` of version
    /// `at`: the visible item just before it, and whatever comes next in
    /// that version, deleted or not.
    fn origins(&self, at: &[bool], pos: usize) -> (Option<Lv>, Option<Lv>) {
        let visible = self.visible(at);
        assert!(pos <= visible.len(), "position {pos} is past the end");
        let left = pos.checked_sub(1).map(|p| visible[p]);
        let after = left.map_or(0, |i| i + 1);
        let right = self.list[after..].iter().find(|r| at[r.id]);
        (left.map(|i| self.list[i].id), right.map(|r| r.id))
    }
}

fn replay<T: Element>(log: Log<'_, T>) -> State<T> {
    let mut state = State {
        list: Vec::new(),
        undone_by: HashMap::new(),
        lamport: Vec::with_capacity(log.len()),
    };
    for lv in 0..log.len() {
        let event = log.event(lv);
        let before = event.parents.iter().map(|&p| state.lamport[p]).max();
        state.lamport.push(1 + before.unwrap_or(0));
        let at = log.closure(&event.parents);
        match event.op {
            Op::Insert { pos, item } => {
                let (left, right) = state.origins(&at, pos);
                let dest = place(
                    &state.list,
                    left,
                    right,
                    |id| state.index_of(id),
                    |other| tie_break(log, lv, other),
                );
                let rec = Rec {
                    id: lv,
                    left,
                    right,
                    deleted_by: Vec::new(),
                    marks: Vec::new(),
                    value: item,
                };
                state.list.insert(dest, rec);
            }
            Op::Delete { pos } => {
                let i = *state.visible(&at).get(pos).expect("a delete is of an item its version shows");
                state.list[i].deleted_by.push(lv);
            }
            Op::Mark { pos, .. } => {
                let i = *state.visible(&at).get(pos).expect("a mark is of an item its version shows");
                state.list[i].marks.push(lv);
            }
            Op::Undelete { target } => {
                assert!(at[target], "undelete {lv} undoes a delete it includes");
                state.undone_by.entry(target).or_default().push(lv);
            }
            // Not the text's.
            Op::Elsewhere => {}
        }
    }
    state
}

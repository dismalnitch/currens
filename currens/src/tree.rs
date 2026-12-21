//! Trees (#71), made of maps in lists, as decided on #71 (B, then A).
//!
//! A tree's **node** is a map made by a list's insert of
//! [`Value::New`] map: its id is that insert, its fields are its keys,
//! and its children are the nodes in a list among its keys. The roots are
//! the nodes in a list of a map that isn't a node (the root map's, say).
//! Nothing here is a container kind of its own.
//!
//! A node has **places**: the insert that made it, a reference to it
//! ([`Value::Ref`]) put in another list by a move there, and copies of
//! either that a move within one list makes (#82). Its parent is where its
//! places say, by Kleppmann's rule for moves: the places alive now are
//! taken in the order they came alive (#82's: by insert, or by the latest
//! undelete that revived it), each putting the node in its list, except one
//! that would make the node its own ancestor, which is skipped. Every
//! replica with the same events takes the same places in the same order,
//! so they agree, and no node is ever its own ancestor.
//!
//! A move to another list puts a reference there, and leaves the old place
//! alive, hidden: it's what the node falls back to if the move is skipped
//! (two people moving two nodes each under the other at once) or undone.
//! So a move either happens or doesn't: it never takes a node away
//! without putting it somewhere. An undo of it puts the node back where
//! it was, even over someone else's move at once (as for any list item). A move within one list is #82's, a delete
//! and a copy. Removing a node removes every place it has.

use std::collections::HashMap;

use crate::oplog::{Lv, OpLog, RunOp};
use crate::oplog::Log;
use crate::value::{ContainerKind, Value};

/// Where a tree puts a node (#71): its list, and the place in it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Placed {
    pub list: Lv,
    pub place: Lv,
}

impl<T: Clone> OpLog<T> {







    /// Moves `node` to index `index` of the items `list` shows at
    /// `parents`, as `agent` (#71). Within the list it's in, as
    /// [`list_move`](Self::list_move) (`index` counting the list without
    /// it); to another, a reference to it put there, its old place left
    /// alive, hidden. Panics if it would make the node its own ancestor
    /// ([`can_place`](Self::can_place)) or the node isn't in the tree.
    /// Returns the version after.
    pub fn tree_move(
        &mut self,
        node: Lv,
        agent: crate::AgentId,
        parents: &[Lv],
        list: Lv,
        index: usize,
    ) -> Vec<Lv> {
        let placed = self.view().placement(parents);
        let at = *placed.get(&node).expect("a node in the tree");
        assert!(
            !self.view().would_cycle(node, list, &placed),
            "a node under itself"
        );
        if at.list == list {
            let from = self
                .view().list_places(list, parents)
                .iter()
                .filter(|p| p.shown)
                .position(|p| p.place == at.place)
                .expect("a node shows where it's placed");
            return self.list_move(list, agent, parents, from, index);
        }
        self.list_insert(list, agent, parents, index, vec![Value::Ref(node)])
    }
}

impl<'a, T: Clone> Log<'a, T> {
    /// Every list in the document at `version`, in the order made.
    pub(crate) fn lists(&self, version: &[Lv]) -> Vec<Lv> {
        let seen = self.closure(version);
        self.runs_iter()
            .filter(|r| {
                matches!(
                    r.op,
                    RunOp::Set {
                        value: Value::New(ContainerKind::List),
                        ..
                    }
                )
            })
            .map(|r| r.start)
            .filter(|&l| seen[l])
            .collect()
    }

    /// Where the tree puts each node at `version` (#71): a node with no
    /// live place isn't in it.
    pub fn placement(&self, version: &[Lv]) -> HashMap<Lv, Placed> {
        let mut all = Vec::new();
        for list in self.lists(version) {
            for (p, came) in self.places_by_list(list, version) {
                if self.is_node(p.item) {
                    all.push((came, list, p.place, p.item));
                }
            }
        }
        self.place_nodes(all)
    }

    /// Where the tree puts each node, from every live place of one, with
    /// when it came alive: the latest wins, unless it would put the node
    /// under itself.
    pub(crate) fn place_nodes<K: Ord>(&self, mut all: Vec<(K, Lv, Lv, Lv)>) -> HashMap<Lv, Placed> {
        all.sort_by(|a, b| a.0.cmp(&b.0));
        let mut placed = HashMap::new();
        for (_, list, place, node) in all {
            if !self.would_cycle(node, list, &placed) {
                placed.insert(node, Placed { list, place });
            }
        }
        placed
    }

    /// The map container `c` was made in, if a map write made it: `None`
    /// for the root map's.
    fn home(&self, c: Lv) -> Option<Lv> {
        self.write(c).and_then(|(map, _, _)| map)
    }

    /// Whether putting `node` in `list` would make it its own ancestor,
    /// with the nodes `placed` as they are.
    pub(crate) fn would_cycle(&self, node: Lv, list: Lv, placed: &HashMap<Lv, Placed>) -> bool {
        let mut map = self.home(list);
        while let Some(m) = map {
            if m == node {
                return true;
            }
            map = if self.is_node(m) {
                match placed.get(&m) {
                    Some(at) => self.home(at.list),
                    // Not in the tree: nothing above it.
                    None => None,
                }
            } else {
                self.home(m)
            };
        }
        false
    }

    /// The node whose map holds `list` (or holds a map that holds it, and
    /// so on): its parent's, for the nodes in it. `None` for a list of
    /// roots.
    pub fn list_owner(&self, list: Lv) -> Option<Lv> {
        let mut map = self.home(list);
        while let Some(m) = map {
            if self.is_node(m) {
                return Some(m);
            }
            map = self.home(m);
        }
        None
    }

    /// Whether `node` may go in `list` at `version`: not if `list` is
    /// among its own, or its descendants'.
    pub fn can_place(&self, node: Lv, list: Lv, version: &[Lv]) -> bool {
        !self.would_cycle(node, list, &self.placement(version))
    }
}

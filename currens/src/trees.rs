//! Trees (#71, #115 question 2, C): a container of its own, done the
//! proven way (Kleppmann et al., "A highly-available move operation for
//! replicated trees", 2021).
//!
//! **Events.** One kind: a move, `(node, parent, key)`. Creating a node is
//! a move from nowhere (the event is the node's id); deleting one is a move
//! to the trash, which keeps it, and what's under it, for an undo. A key is
//! a fractional position among the parent's children ([`Key`]), so where a
//! node goes needs no other node's index.
//!
//! **State.** A plain tree: each node's parent and key, in a `HashMap`, and
//! each parent's children in a `BTreeMap` by key. Two nodes given one key
//! at once (two people adding at one spot) are ordered by the node's id,
//! the same everywhere: the accepted cost is that such siblings can
//! interleave.
//!
//! **Merge.** Moves take effect in one order everywhere: Lamport time, then
//! the order concurrent inserts use. A move that would put a node under
//! itself is skipped. A move that arrives late undoes the moves after it,
//! takes effect, and redoes them: so every replica with the same events has
//! the same tree, and no node is ever its own ancestor.
//!
//! A node's fields are a map, whose id is the node: [`MapState`] keeps
//! them, as any map's.
//!
//! **Undo** (#113): a move made here notes, for its step, where its node
//! was when the step began, so the step's undo puts it back without the
//! history, as map writes do ([`MapState`]).
//!
//! [`MapState`]: crate::MapState

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::Arc;

use crate::key::Key;
use crate::lists::ListState;
use crate::oplog::{AgentId, Log, Lv, OpLog, RunOp, normalize};
use crate::value::{ContainerKind, Value};

/// Where a move puts a node: at the top of its tree, under another node of
/// the tree, or in the trash.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum TreeParent {
    Root,
    Node(Lv),
    Trash,
}

/// A node's place among its parent's children: its key, then its id (agent
/// and seq), so siblings given one key at once still sort alike everywhere.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Spot {
    key: Key,
    agent: Arc<str>,
    seq: u64,
}

/// Where a node is: its parent, its spot there, and the move that put it
/// there.
#[derive(Clone, Debug, PartialEq, Eq)]
struct At {
    parent: TreeParent,
    spot: Spot,
    by: Lv,
}

/// A move taken in, in 16 bytes: the move, and what it did. Its node, and
/// where the node was before, are read back from the log when it's undone,
/// and putting moves in order reads only the log: so none is ever
/// decompressed to be sorted.
#[derive(Clone, Copy, Debug)]
struct Applied {
    lv: Lv,
    was: Was,
}

/// What a move did, packed in one word: skipped it (it would have put its
/// node under itself), made its node, or moved it from where the move `lv`
/// had put it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Was(Lv);

impl Was {
    const SKIPPED: Was = Was(Lv::MAX);
    const MADE: Was = Was(Lv::MAX - 1);

    fn moved(by: Lv) -> Was {
        debug_assert!(by < Lv::MAX - 1, "no event's local version is that high");
        Was(by)
    }

    /// The move that had put the node where it was, if any.
    fn by(self) -> Option<Lv> {
        (self.0 < Lv::MAX - 1).then_some(self.0)
    }
}

/// One tree, as its moves so far make it.
#[derive(Clone, Default, Debug)]
pub(crate) struct Tree {
    nodes: HashMap<Lv, At>,
    children: HashMap<TreeParent, BTreeMap<Spot, Lv>>,
    /// Every move, in the order they take effect: what a late one undoes
    /// and redoes. Compressed ([`Applied`]).
    applied: Vec<Applied>,
}

impl Tree {
    /// Takes in move `lv`, in its place in the order.
    fn take<T: Clone>(&mut self, log: Log<'_, T>, lv: Lv) {
        let order = |x: Lv| (log.lamport(x), log.order_key(x));
        let at = self.applied.partition_point(|a| order(a.lv) < order(lv));
        for k in (at..self.applied.len()).rev() {
            let a = self.applied[k];
            self.unapply(log, a);
        }
        let was = self.apply(log, lv);
        self.applied.insert(at, Applied { lv, was });
        for k in at + 1..self.applied.len() {
            self.applied[k].was = self.apply(log, self.applied[k].lv);
        }
    }

    /// Moves a node as move `lv` says, unless that would put it under
    /// itself: what it did.
    fn apply<T: Clone>(&mut self, log: Log<'_, T>, lv: Lv) -> Was {
        let (node, parent, _) = log.tree_move(lv).expect("a tree's move");
        if let TreeParent::Node(p) = parent
            && self.is_under(p, node)
        {
            return Was::SKIPPED;
        }
        let was = match self.nodes.remove(&node) {
            Some(w) => {
                self.unlink(w.parent, &w.spot);
                Was::moved(w.by)
            }
            None => Was::MADE,
        };
        self.put(log, lv);
        was
    }

    /// Puts a node where move `by` says.
    fn put<T: Clone>(&mut self, log: Log<'_, T>, by: Lv) {
        let (node, parent, key) = log.tree_move(by).expect("a tree's move");
        let (agent, seq) = log.order_key(node);
        let spot = Spot { key: key.clone(), agent: agent.into(), seq };
        self.children.entry(parent).or_default().insert(spot.clone(), node);
        self.nodes.insert(node, At { parent, spot, by });
    }

    /// Undoes applied move `a`, the latest still in effect.
    fn unapply<T: Clone>(&mut self, log: Log<'_, T>, a: Applied) {
        if a.was == Was::SKIPPED {
            return;
        }
        let (node, _, _) = log.tree_move(a.lv).expect("a tree's move");
        let now = self.nodes.remove(&node).expect("a moved node is somewhere");
        debug_assert_eq!(now.by, a.lv, "moves are undone latest first");
        self.unlink(now.parent, &now.spot);
        if let Some(by) = a.was.by() {
            self.put(log, by);
        }
    }

    fn unlink(&mut self, parent: TreeParent, spot: &Spot) {
        let kids = self.children.get_mut(&parent).expect("a node's parent has it");
        kids.remove(spot);
        if kids.is_empty() {
            self.children.remove(&parent);
        }
    }

    /// Whether `x` is `node` or under it.
    fn is_under(&self, mut x: Lv, node: Lv) -> bool {
        loop {
            if x == node {
                return true;
            }
            match self.nodes.get(&x).map(|a| a.parent) {
                Some(TreeParent::Node(p)) => x = p,
                _ => return false,
            }
        }
    }

    /// Whether `node` is in the tree: made, and not in the trash, nor
    /// under a node that is.
    fn is_live(&self, mut node: Lv) -> bool {
        loop {
            match self.nodes.get(&node).map(|a| a.parent) {
                Some(TreeParent::Root) => return true,
                Some(TreeParent::Node(p)) => node = p,
                Some(TreeParent::Trash) | None => return false,
            }
        }
    }

    /// `parent`'s children, in order, with their spots.
    fn kids(&self, parent: TreeParent) -> impl Iterator<Item = (&Spot, Lv)> {
        self.children.get(&parent).into_iter().flat_map(|k| k.iter().map(|(s, &n)| (s, n)))
    }

    /// Where `node` is: its parent and key.
    fn place(&self, node: Lv) -> Option<(TreeParent, Key)> {
        self.nodes.get(&node).map(|a| (a.parent, a.spot.key.clone()))
    }

    /// The key that puts a node at `index` among `parent`'s children, not
    /// counting `node` itself.
    fn key_at(&self, parent: TreeParent, index: usize, node: Option<Lv>) -> Key {
        let kids: Vec<&Spot> = self.kids(parent).filter(|&(_, n)| Some(n) != node).map(|(s, _)| s).collect();
        assert!(index <= kids.len(), "index {index} is past the parent's {} children", kids.len());
        let before = index.checked_sub(1).map(|i| &kids[i].key);
        // Siblings given one key at once: after all of them.
        let after = kids[index..].iter().map(|s| &s.key).find(|k| before.is_none_or(|b| *k > b));
        Key::between(before, after)
    }
}

/// Every tree of a document, at the log's latest version.
#[derive(Clone, Default)]
pub struct TreeState {
    trees: HashMap<Lv, Tree>,
    /// The events taken in: the log's first `seen`.
    seen: usize,
    /// For each step (by its first event) and node it moved, where the node
    /// was when the step began: `None` if nowhere (the step made it).
    notes: HashMap<(Lv, Lv), Option<(TreeParent, Key)>>,
}

impl TreeState {
    pub fn new() -> Self {
        Self::default()
    }

    /// Takes in the log's events since last time: the trees they changed,
    /// in order.
    pub fn catch_up<T: Clone>(&mut self, log: Log<'_, T>) -> Vec<Lv> {
        let mut touched = BTreeSet::new();
        for lv in self.seen..log.len() {
            if log.tree_move(lv).is_some() {
                let tree = log.target(lv).expect("a move is in its tree");
                self.trees.entry(tree).or_default().take(log, lv);
                touched.insert(tree);
            } else if let Some((_, _, Some(Value::New(ContainerKind::Tree)))) = log.write(lv) {
                self.trees.entry(lv).or_default();
                touched.insert(lv);
            }
        }
        self.seen = log.len();
        touched.into_iter().collect()
    }

    /// Whether every event in `log` is taken in.
    pub(crate) fn caught_up<T>(&self, log: Log<'_, T>) -> bool {
        self.seen == log.len()
    }

    fn tree(&self, tree: Lv) -> Option<&Tree> {
        self.trees.get(&tree)
    }

    /// Where `node` is: its parent, in the trash too. `None` if it isn't a
    /// node.
    pub fn parent<T: Clone>(&self, log: Log<'_, T>, node: Lv) -> Option<TreeParent> {
        Some(self.tree(log.node_tree(node)?)?.nodes.get(&node)?.parent)
    }

    /// Whether `node` is in its tree: not in the trash, nor under a node
    /// that is.
    pub fn is_live<T: Clone>(&self, log: Log<'_, T>, node: Lv) -> bool {
        log.node_tree(node).and_then(|t| self.tree(t)).is_some_and(|t| t.is_live(node))
    }

    /// `parent`'s children in tree `tree`, in order.
    pub fn children(&self, tree: Lv, parent: TreeParent) -> Vec<Lv> {
        self.tree(tree).map(|t| t.kids(parent).map(|(_, n)| n).collect()).unwrap_or_default()
    }

    /// `node`'s index among its parent's children.
    pub fn index<T: Clone>(&self, log: Log<'_, T>, node: Lv) -> Option<usize> {
        let tree = self.tree(log.node_tree(node)?)?;
        let parent = tree.nodes.get(&node)?.parent;
        tree.kids(parent).position(|(_, n)| n == node)
    }

    /// Whether moving `node` under `parent` would put it under itself.
    pub fn would_cycle<T: Clone>(&self, log: Log<'_, T>, node: Lv, parent: TreeParent) -> bool {
        match (parent, log.node_tree(node).and_then(|t| self.tree(t))) {
            (TreeParent::Node(p), Some(tree)) => tree.is_under(p, node),
            _ => false,
        }
    }

    /// Makes a node at `index` of `parent`'s children in tree `tree`, at
    /// the log's version: its id is the event. Returns the version after.
    pub fn create<T: Clone>(&mut self, log: &mut OpLog<T>, tree: Lv, agent: AgentId, parent: TreeParent, index: usize) -> Vec<Lv> {
        self.catch_up(log.view());
        let key = self.trees.entry(tree).or_default().key_at(parent, index, None);
        let node = log.len();
        self.note(log.view(), agent, node, None);
        let parents = log.version().to_vec();
        let v = log.add_tree_move(tree, agent, &parents, None, parent, key);
        self.catch_up(log.view());
        v
    }

    /// Moves `node` to `index` of `parent`'s children (counting them
    /// without it), at the log's version. Panics if that would put it
    /// under itself. Returns the version after.
    pub fn move_node<T: Clone>(&mut self, log: &mut OpLog<T>, node: Lv, agent: AgentId, parent: TreeParent, index: usize) -> Vec<Lv> {
        self.catch_up(log.view());
        assert!(!self.would_cycle(log.view(), node, parent), "a node under itself");
        let tree_id = log.view().node_tree(node).expect("a node");
        let tree = self.tree(tree_id).expect("a node's tree");
        let key = tree.key_at(parent, index, Some(node));
        let held = tree.place(node);
        self.note(log.view(), agent, node, held);
        let parents = log.version().to_vec();
        let v = log.add_tree_move(tree_id, agent, &parents, Some(node), parent, key);
        self.catch_up(log.view());
        v
    }

    /// Moves `node` to the trash, with what's under it, at the log's
    /// version: an undo puts it back. Returns the version after.
    pub fn delete<T: Clone>(&mut self, log: &mut OpLog<T>, node: Lv, agent: AgentId) -> Vec<Lv> {
        self.catch_up(log.view());
        let tree_id = log.view().node_tree(node).expect("a node");
        let held = self.tree(tree_id).expect("a node's tree").place(node);
        let key = held.as_ref().map_or_else(|| Key::between(None, None), |(_, k)| k.clone());
        self.note(log.view(), agent, node, held);
        let parents = log.version().to_vec();
        let v = log.add_tree_move(tree_id, agent, &parents, Some(node), TreeParent::Trash, key);
        self.catch_up(log.view());
        v
    }

    /// Notes where `node` was (`held`) when the step `agent`'s next write
    /// belongs to began, if it can tell: everything since is the step's
    /// own, and `node` hasn't moved in it yet.
    fn note<T: Clone>(&mut self, log: Log<'_, T>, agent: AgentId, node: Lv, held: Option<(TreeParent, Key)>) {
        let (step, _) = ListState::step_of(log, agent, false);
        if self.notes.contains_key(&(step, node)) {
            return;
        }
        if (step..log.len()).any(|e| log.event(e).agent != agent) {
            return;
        }
        let moved = log
            .node_tree(node)
            .and_then(|t| self.tree(t))
            .and_then(|t| t.nodes.get(&node))
            .is_some_and(|a| a.by >= step);
        if moved {
            return;
        }
        self.notes.insert((step, node), held);
    }

    /// What the step whose first event is `step` noted about where `node`
    /// was when it began: `Some(None)` if nowhere; `None` if it didn't
    /// note.
    pub(crate) fn noted(&self, step: Lv, node: Lv) -> Option<Option<(TreeParent, Key)>> {
        self.notes.get(&(step, node)).cloned()
    }

    /// Notes, for the step whose first event is `step`, that `node` was at
    /// `held` when it began: an undo's own step, for its redo.
    pub(crate) fn note_held(&mut self, step: Lv, node: Lv, held: Option<(TreeParent, Key)>) {
        self.notes.entry((step, node)).or_insert(held);
    }

    /// Where `node` is now, and the move that put it there.
    pub(crate) fn now<T: Clone>(&self, log: Log<'_, T>, node: Lv) -> Option<((TreeParent, Key), Lv)> {
        let a = self.tree(log.node_tree(node)?)?.nodes.get(&node)?;
        Some(((a.parent, a.spot.key.clone()), a.by))
    }
}

impl<T: Clone> OpLog<T> {
    /// Moves `node` (`None`: a new one, this event) under `parent` at
    /// `key` in tree `tree`, in a document at `parents`, as `agent`.
    /// Returns the version after: this event.
    pub(crate) fn add_tree_move(
        &mut self,
        tree: Lv,
        agent: AgentId,
        parents: &[Lv],
        node: Option<Lv>,
        parent: TreeParent,
        key: Key,
    ) -> Vec<Lv> {
        let lv = self.len();
        assert!(
            tree < lv && self.view().container_kind(tree) == Some(ContainerKind::Tree),
            "a move in {tree}, which isn't a tree"
        );
        for n in node.into_iter().chain(match parent {
            TreeParent::Node(p) => Some(p),
            _ => None,
        }) {
            assert_eq!(self.view().node_tree(n), Some(tree), "{n} isn't a node of tree {tree}");
        }
        let seq = self.next_seq[agent.0 as usize];
        vec![self.push_run(Some(tree), agent, seq, normalize(parents.to_vec()), RunOp::Tree { node, parent, key })]
    }
}

impl<'a, T: Clone> Log<'a, T> {
    /// What move `lv` does, if it's one: its node (itself, if it made
    /// one), where it puts it, and the key there.
    pub(crate) fn tree_move(&self, lv: Lv) -> Option<(Lv, TreeParent, &'a Key)> {
        match self.run_of(lv).op {
            RunOp::Tree { node, parent, key } => Some((node.unwrap_or(lv), *parent, key)),
            _ => None,
        }
    }

    /// Whether `lv` is a tree's move: the tree it's in.
    pub fn moved_in(&self, lv: Lv) -> Option<Lv> {
        self.tree_move(lv).and_then(|_| self.target(lv))
    }

    /// Whether `lv` made a tree's node.
    pub fn is_tree_node(&self, lv: Lv) -> bool {
        lv < self.len() && matches!(self.run_of(lv).op, RunOp::Tree { node: None, .. })
    }

    /// The tree node `node` is in: `None` if it isn't a node.
    pub fn node_tree(&self, node: Lv) -> Option<Lv> {
        self.is_tree_node(node).then(|| self.target(node)).flatten()
    }

    /// Tree `tree` at `version`, from the history: its moves `version` saw,
    /// taken in afresh. What undo falls back on without a note.
    pub(crate) fn tree_at(&self, tree: Lv, version: &[Lv]) -> Tree {
        let seen = self.closure(version);
        let mut moves: Vec<Lv> = (0..self.len()).filter(|&lv| seen[lv] && self.target(lv) == Some(tree) && self.tree_move(lv).is_some()).collect();
        moves.sort_by_key(|&lv| (self.lamport(lv), self.order_key(lv)));
        let mut t = Tree::default();
        for lv in moves {
            t.take(*self, lv);
        }
        t
    }
}

impl Tree {
    /// Where `node` is in this tree, as [`TreeState`] notes it.
    pub(crate) fn place_of(&self, node: Lv) -> Option<(TreeParent, Key)> {
        self.place(node)
    }

    /// Where `node` is, and the move that put it there.
    pub(crate) fn now_of(&self, node: Lv) -> Option<((TreeParent, Key), Lv)> {
        self.nodes.get(&node).map(|a| ((a.parent, a.spot.key.clone()), a.by))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_move_taken_in_is_kept_in_sixteen_bytes() {
        assert_eq!(std::mem::size_of::<Applied>(), 16);
    }

    fn kids(ts: &TreeState, tree: Lv, parent: TreeParent) -> Vec<Lv> {
        ts.children(tree, parent)
    }

    #[test]
    fn nodes_go_where_they_are_put() {
        let mut log = OpLog::<char>::new();
        let a = log.agent("a");
        let tree = log.add_set(None, a, &[], "t", Value::New(ContainerKind::Tree))[0];
        let mut ts = TreeState::new();
        let x = ts.create(&mut log, tree, a, TreeParent::Root, 0)[0];
        let y = ts.create(&mut log, tree, a, TreeParent::Root, 0)[0];
        let z = ts.create(&mut log, tree, a, TreeParent::Root, 1)[0];
        assert_eq!(kids(&ts, tree, TreeParent::Root), [y, z, x]);
        ts.move_node(&mut log, y, a, TreeParent::Node(x), 0);
        assert_eq!(kids(&ts, tree, TreeParent::Root), [z, x]);
        assert_eq!(kids(&ts, tree, TreeParent::Node(x)), [y]);
        assert!(ts.would_cycle(log.view(), x, TreeParent::Node(y)));
        ts.move_node(&mut log, z, a, TreeParent::Root, 1);
        assert_eq!(kids(&ts, tree, TreeParent::Root), [x, z]);
        ts.delete(&mut log, x, a);
        assert!(!ts.is_live(log.view(), y));
        assert_eq!(kids(&ts, tree, TreeParent::Root), [z]);
        // The history agrees.
        let t = log.view().tree_at(tree, log.version());
        assert_eq!(t.kids(TreeParent::Root).map(|(_, n)| n).collect::<Vec<_>>(), [z]);
    }

    #[test]
    fn a_late_move_takes_its_place_and_a_cycle_is_skipped() {
        // Two replicas move x under y and y under x at once.
        let mut one = OpLog::<char>::new();
        let a = one.agent("a");
        let tree = one.add_set(None, a, &[], "t", Value::New(ContainerKind::Tree))[0];
        let mut ts1 = TreeState::new();
        let x = ts1.create(&mut one, tree, a, TreeParent::Root, 0)[0];
        let y = ts1.create(&mut one, tree, a, TreeParent::Root, 1)[0];
        let mut two = one.clone();
        let b = two.agent("b");
        let mut ts2 = ts1.clone();
        ts1.move_node(&mut one, x, a, TreeParent::Node(y), 0);
        ts2.move_node(&mut two, y, b, TreeParent::Node(x), 0);
        let mut out = Vec::new();
        two.view().encode_chunk(0..two.len(), &mut out);
        one.decode_chunk(&out).expect("decodes");
        let mut out = Vec::new();
        one.view().encode_chunk(0..one.len(), &mut out);
        two.decode_chunk(&out).expect("decodes");
        ts1.catch_up(one.view());
        ts2.catch_up(two.view());
        let shape = |ts: &TreeState, log: &OpLog<char>| {
            let name = |n: Lv| {
                let (agent, seq) = log.view().order_key(n);
                (agent.to_string(), seq)
            };
            let parent = |n: Lv| match ts.parent(log.view(), n) {
                Some(TreeParent::Node(p)) => Some(name(p)),
                _ => None,
            };
            (parent(x), parent(y))
        };
        assert_eq!(shape(&ts1, &one), shape(&ts2, &two));
        // One of the two moves happened, never both.
        let (px, py) = shape(&ts1, &one);
        assert!(px.is_some() != py.is_some());
    }

    #[test]
    fn undo_puts_nodes_back_and_redo_moves_them_again() {
        use crate::{Accountant, Kept, ListState, MapState};
        let mut log = OpLog::<char>::new();
        let a = log.agent("a");
        let mut ts = TreeState::new();
        let (mut lists, mut maps) = (ListState::new(), MapState::new());
        let mut books = Accountant::new();
        let tree = log.add_set(None, a, &[], "t", Value::New(ContainerKind::Tree))[0];
        log.end_step(a);
        let x = ts.create(&mut log, tree, a, TreeParent::Root, 0)[0];
        log.end_step(a);
        let y = ts.create(&mut log, tree, a, TreeParent::Root, 1)[0];
        log.end_step(a);
        let move_y = log.len();
        ts.move_node(&mut log, y, a, TreeParent::Node(x), 0);
        log.end_step(a);
        assert_eq!(ts.noted(move_y, y).map(|n| n.map(|(p, _)| p)), Some(Some(TreeParent::Root)));
        let mut step = |log: &mut OpLog<char>, ts: &mut TreeState, undo: bool| {
            lists.catch_up(log.view());
            maps.catch_up(log.view());
            let version = log.version().to_vec();
            books.merge(log.view(), &version);
            let kept = Some(Kept { lists: &mut lists, maps: &mut maps, trees: ts });
            if undo {
                books.make_undo_kept(log, a, None, kept).expect("an undo");
            } else {
                books.make_redo_kept(log, a, None, kept).expect("a redo");
            }
            ts.catch_up(log.view());
        };
        step(&mut log, &mut ts, true);
        assert_eq!(kids(&ts, tree, TreeParent::Root), [x, y]);
        step(&mut log, &mut ts, false);
        assert_eq!(kids(&ts, tree, TreeParent::Root), [x]);
        assert_eq!(kids(&ts, tree, TreeParent::Node(x)), [y]);
        // A delete, undone, puts the node back with what's under it.
        ts.delete(&mut log, x, a);
        log.end_step(a);
        assert!(kids(&ts, tree, TreeParent::Root).is_empty());
        step(&mut log, &mut ts, true);
        assert_eq!(kids(&ts, tree, TreeParent::Root), [x]);
        assert!(ts.is_live(log.view(), y));
        // Undoing a create puts the node in the trash.
        let z = ts.create(&mut log, tree, a, TreeParent::Root, 0)[0];
        log.end_step(a);
        step(&mut log, &mut ts, true);
        assert!(!ts.is_live(log.view(), z));
        assert_eq!(kids(&ts, tree, TreeParent::Root), [x]);
    }
}

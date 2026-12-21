//! Trees (#71, currens#115) on `Text`: a container of its own, whose nodes
//! are maps moved under one another by Kleppmann's rule. Of moves at once,
//! the latest wins; a move that would put a node under itself is skipped
//! everywhere; a delete is a move to the trash.

use currens::text::{Changes, Held, MapId, Parent, Text, TextError, TreeId, Value};

fn send(made: &Changes, to: &mut Text) -> Changes {
    to.receive(made.send.as_ref().expect("something to send"))
        .unwrap()
        .changes
}

fn talk(a: &mut Text, b: &mut Text) {
    let mut to_b = vec![a.hello()];
    let mut to_a = vec![b.hello()];
    while !to_a.is_empty() || !to_b.is_empty() {
        for m in std::mem::take(&mut to_b) {
            to_a.extend(b.receive(&m).unwrap().reply);
        }
        for m in std::mem::take(&mut to_a) {
            to_b.extend(a.receive(&m).unwrap().reply);
        }
    }
}

fn tree_of(t: &Text) -> TreeId {
    match t.get(MapId::ROOT, "tree") {
        Some(Held::Tree(tr)) => tr,
        other => panic!("the tree is {other:?}"),
    }
}

/// A node's name.
fn name(t: &Text, node: MapId) -> String {
    match t.get(node, "name") {
        Some(Held::Value(Value::Str(s))) => s,
        other => panic!("{other:?}"),
    }
}

/// The tree under `parent`, as names: `a(b c) d`.
fn outline_under(t: &Text, tree: TreeId, parent: Parent) -> String {
    let mut out = Vec::new();
    for m in t.children(tree, parent).unwrap() {
        let mut s = name(t, m);
        let below = outline_under(t, tree, Parent::Node(m));
        if !below.is_empty() {
            s.push_str(&format!("({below})"));
        }
        out.push(s);
    }
    out.join(" ")
}

fn outline(t: &Text) -> String {
    outline_under(t, tree_of(t), Parent::Root)
}

/// A node named `n` last under `parent`.
fn node(t: &mut Text, parent: Parent, n: &str) -> MapId {
    let tree = tree_of(t);
    t.begin_group();
    let len = t.children(tree, parent).unwrap().len();
    let (m, _) = t.create_node(tree, parent, len).unwrap();
    let _ = t.set(m, "name", Value::Str(n.into())).unwrap();
    let _ = t.end_group();
    m
}

/// The node named `n`, anywhere in the tree.
fn named(t: &Text, n: &str) -> MapId {
    let tree = tree_of(t);
    let mut todo = vec![Parent::Root];
    while let Some(p) = todo.pop() {
        for m in t.children(tree, p).unwrap() {
            if name(t, m) == n {
                return m;
            }
            todo.push(Parent::Node(m));
        }
    }
    panic!("no node {n}")
}

/// A document with roots `a` and `b`, and `c` under `a`.
fn abc() -> (Text, [MapId; 3]) {
    let mut t = Text::new("w");
    let _ = t.set_tree(MapId::ROOT, "tree").unwrap();
    let a = node(&mut t, Parent::Root, "a");
    let b = node(&mut t, Parent::Root, "b");
    let c = node(&mut t, Parent::Node(a), "c");
    (t, [a, b, c])
}

/// Another replica with what `t` has.
fn other(t: &mut Text) -> Text {
    let mut u = Text::new("u");
    talk(t, &mut u);
    u
}

#[test]
fn nodes_nest_and_say_where_they_are() {
    let (t, [a, b, c]) = abc();
    assert_eq!(outline(&t), "a(c) b");
    assert_eq!(t.node_parent(a), Some((Parent::Root, 0)));
    assert_eq!(t.node_parent(b), Some((Parent::Root, 1)));
    assert_eq!(t.node_parent(c), Some((Parent::Node(a), 0)));
    assert_eq!(t.node_tree(c), Some(tree_of(&t)));
    assert_eq!(t.node_parent(MapId::ROOT), None);
}

#[test]
fn a_move_to_another_parent_shows_everywhere() {
    let (mut t, [_, b, c]) = abc();
    let mut u = other(&mut t);
    let made = t.move_node(c, Parent::Node(b), 0).unwrap();
    assert_eq!(made.trees, [tree_of(&t)]);
    assert_eq!(outline(&t), "a b(c)");
    let got = send(&made, &mut u);
    assert_eq!(got.trees, [tree_of(&u)]);
    assert_eq!(outline(&u), "a b(c)");
    // Within its parent, and across again.
    let _ = t.move_node(b, Parent::Root, 0).unwrap();
    assert_eq!(outline(&t), "b(c) a");
    let _ = t.move_node(c, Parent::Root, 1).unwrap();
    assert_eq!(outline(&t), "b c a");
    talk(&mut t, &mut u);
    assert_eq!(outline(&u), "b c a");
}

#[test]
fn moves_refused() {
    let (mut t, [a, _, c]) = abc();
    // Under itself, or under what's under it.
    assert_eq!(t.move_node(a, Parent::Node(a), 0), Err(TextError::UnderItself));
    assert_eq!(t.move_node(a, Parent::Node(c), 0), Err(TextError::UnderItself));
    // A map that isn't a node.
    let (m, _) = t.set_map(MapId::ROOT, "m").unwrap();
    assert_eq!(t.move_node(m, Parent::Root, 0), Err(TextError::NotANode(m)));
    assert_eq!(t.move_node(a, Parent::Node(m), 0), Err(TextError::NotANode(m)));
    // A node of another tree.
    let (other, _) = t.set_tree(MapId::ROOT, "other").unwrap();
    let (x, _) = t.create_node(other, Parent::Root, 0).unwrap();
    assert_eq!(t.move_node(a, Parent::Node(x), 0), Err(TextError::NotANode(x)));
    // Past the end: counting the parent's children without it.
    assert_eq!(t.move_node(a, Parent::Root, 2), Err(TextError::IndexOutOfBounds { index: 2, len: 1 }));
    assert_eq!(t.move_node(c, Parent::Root, 3), Err(TextError::IndexOutOfBounds { index: 3, len: 2 }));
    assert_eq!(
        t.create_node(tree_of(&t), Parent::Root, 3).map(|_| ()),
        Err(TextError::IndexOutOfBounds { index: 3, len: 2 })
    );
    // A deleted node, and one under it.
    let _ = t.delete_node(a).unwrap();
    assert_eq!(t.move_node(c, Parent::Root, 0), Err(TextError::NotANode(c)));
    assert_eq!(t.delete_node(a), Err(TextError::NotANode(a)));
    assert_eq!(outline(&t), "b");
}

#[test]
fn moves_under_each_other_at_once_skip_one_and_lose_nothing() {
    let (mut t, [a, b, _]) = abc();
    let mut u = other(&mut t);
    let (ua, ub) = (named(&u, "a"), named(&u, "b"));
    // a under b here; b under a there.
    let _ = t.move_node(a, Parent::Node(b), 0).unwrap();
    let _ = u.move_node(ub, Parent::Node(ua), 0).unwrap();
    talk(&mut t, &mut u);
    let ours = outline(&t);
    assert_eq!(ours, outline(&u));
    // One move went through, the other was skipped.
    assert!(ours == "a(b c)" || ours == "b(a(c))", "{ours}");
}

#[test]
fn moves_of_one_node_at_once_the_latest_wins() {
    let (mut t, [a, b, c]) = abc();
    let mut u = other(&mut t);
    let uc = named(&u, "c");
    let _ = t.move_node(c, Parent::Node(b), 0).unwrap();
    let _ = u.move_node(uc, Parent::Root, 0).unwrap();
    talk(&mut t, &mut u);
    let ours = outline(&t);
    assert_eq!(ours, outline(&u));
    assert!(ours == "a b(c)" || ours == "c a b", "{ours}");
    assert!(t.children(tree_of(&t), Parent::Node(a)).unwrap().is_empty());
}

#[test]
fn undo_puts_a_moved_node_back_and_redo_moves_it_again() {
    let (mut t, [_, b, c]) = abc();
    let _ = t.move_node(c, Parent::Node(b), 0).unwrap();
    assert_eq!(outline(&t), "a b(c)");
    let undone = t.undo().unwrap();
    assert_eq!(undone.trees, [tree_of(&t)]);
    assert_eq!(outline(&t), "a(c) b");
    let _ = t.redo().unwrap();
    assert_eq!(outline(&t), "a b(c)");
    let _ = t.undo().unwrap();
    assert_eq!(outline(&t), "a(c) b");
}

#[test]
fn undo_of_a_move_puts_the_node_back_among_its_old_neighbours() {
    let mut t = Text::new("w");
    let _ = t.set_tree(MapId::ROOT, "tree").unwrap();
    for n in ["a", "b", "c", "d"] {
        node(&mut t, Parent::Root, n);
    }
    let b = named(&t, "b");
    let _ = t.move_node(b, Parent::Root, 3).unwrap();
    assert_eq!(outline(&t), "a c d b");
    let _ = t.undo().unwrap();
    assert_eq!(outline(&t), "a b c d");
}

#[test]
fn undo_of_a_move_that_lost_leaves_the_winner() {
    let (mut t, [_, b, c]) = abc();
    let mut u = other(&mut t);
    let uc = named(&u, "c");
    // At once: t moves c under b; u moves it to the roots twice, later.
    let _ = t.move_node(c, Parent::Node(b), 0).unwrap();
    let _ = u.move_node(uc, Parent::Root, 0).unwrap();
    let _ = u.move_node(uc, Parent::Root, 2).unwrap();
    talk(&mut t, &mut u);
    assert_eq!(outline(&t), "a b c");
    // t's move lost: its undo leaves u's move, as for any write.
    let _ = t.undo();
    talk(&mut t, &mut u);
    assert_eq!(outline(&t), "a b c");
    assert_eq!(outline(&u), "a b c");
}

#[test]
fn a_deleted_node_goes_with_what_is_under_it_and_undo_brings_it_back_where_it_was() {
    let (mut t, [_, b, c]) = abc();
    let _ = t.move_node(c, Parent::Node(b), 0).unwrap();
    let d = node(&mut t, Parent::Node(c), "d");
    assert_eq!(outline(&t), "a b(c(d))");
    let made = t.delete_node(c).unwrap();
    assert_eq!(made.trees, [tree_of(&t)]);
    assert_eq!(outline(&t), "a b");
    assert_eq!(t.node_parent(c), None);
    assert_eq!(t.node_parent(d), None, "under a deleted node");
    let _ = t.undo().unwrap();
    assert_eq!(outline(&t), "a b(c(d))");
    // Its fields came back with it: they never went.
    assert_eq!(name(&t, d), "d");
}

#[test]
fn undo_of_a_create_deletes_the_node_and_redo_brings_it_back() {
    let (mut t, _) = abc();
    let e = node(&mut t, Parent::Root, "e");
    assert_eq!(outline(&t), "a(c) b e");
    let _ = t.undo().unwrap();
    assert_eq!(outline(&t), "a(c) b");
    assert_eq!(t.node_parent(e), None);
    let _ = t.redo().unwrap();
    assert_eq!(outline(&t), "a(c) b e");
}

#[test]
fn a_move_and_a_delete_at_once_the_later_wins() {
    let (mut t, [_, b, c]) = abc();
    let mut u = other(&mut t);
    let _ = t.move_node(c, Parent::Node(b), 0).unwrap();
    let _ = u.delete_node(named(&u, "c")).unwrap();
    talk(&mut t, &mut u);
    let ours = outline(&t);
    assert_eq!(ours, outline(&u));
    assert!(ours == "a b(c)" || ours == "a b", "{ours}");
    // A delete made after seeing the move wins.
    let _ = t.move_node(c, Parent::Root, 0).unwrap();
    talk(&mut t, &mut u);
    let uc = u.children(tree_of(&u), Parent::Root).unwrap()[0];
    let _ = u.delete_node(uc).unwrap();
    talk(&mut t, &mut u);
    assert_eq!(outline(&t), "a b");
    assert_eq!(outline(&u), "a b");
}

#[test]
fn a_tree_survives_a_file() {
    let (mut t, [_, b, c]) = abc();
    let _ = t.move_node(c, Parent::Node(b), 0).unwrap();
    let mut file = Vec::new();
    t.save(&mut file);
    let mut u = Text::open("u", &file).unwrap();
    assert_eq!(outline(&u), outline(&t));
    // And edits on: a node made after opening.
    let ub = named(&u, "b");
    let _ = node(&mut u, Parent::Node(ub), "e");
    talk(&mut t, &mut u);
    assert_eq!(outline(&t), "a b(c e)");
}

/// `made_at` orders nodes by when they were made, the same on every
/// replica, and an undo and redo of a node's create keep its stamp.
#[test]
fn made_at_orders_nodes_as_made_through_undo_and_redo() {
    let mut a = Text::new("a");
    let (tree, _) = a.set_tree(MapId::ROOT, "tree").unwrap();
    let mut b = Text::new("b");
    let (x, _) = a.create_node(tree, Parent::Root, 0).unwrap();
    talk(&mut a, &mut b);
    let was = a.made_at(x).unwrap();
    assert_eq!(b.made_at(x), Some(was.clone()));
    assert!(a.undo().is_some());
    talk(&mut a, &mut b);
    let len = b.children(tree, Parent::Root).unwrap().len();
    let (y, _) = b.create_node(tree, Parent::Root, len).unwrap();
    talk(&mut a, &mut b);
    assert!(a.redo().is_some());
    talk(&mut a, &mut b);
    assert_eq!(a.made_at(x), Some(was.clone()));
    assert!(a.made_at(x) < a.made_at(y), "x was made first");
    assert_eq!(b.made_at(y), a.made_at(y));
}

// Three replicas growing, moving and deleting one tree over a bad network
// (lost, late, repeated and reordered messages, hello now and then), with
// undo and redo. Always: every node shows once, where it says it is, never
// under itself, and each replica's copy of the tree, kept only from what
// its calls return, is the tree. Once they've all talked, they're the same
// tree, as is a file of it.

use std::collections::HashSet;

use proptest::prelude::*;

#[derive(Clone, Debug)]
enum Act {
    Add(usize, usize, usize),
    Move(usize, usize, usize, usize),
    Delete(usize, usize),
    Undo(usize),
    Redo(usize),
    Deliver(usize, bool),
    Drop(usize),
    Hello(usize, usize),
}

fn act() -> impl Strategy<Value = Act> {
    let w = 0..3usize;
    let n = any::<usize>();
    prop_oneof![
        3 => (w.clone(), n, n).prop_map(|(w, k, at)| Act::Add(w, k, at)),
        4 => (w.clone(), n, n, n).prop_map(|(w, x, k, at)| Act::Move(w, x, k, at)),
        1 => (w.clone(), n).prop_map(|(w, k)| Act::Delete(w, k)),
        1 => w.clone().prop_map(Act::Undo),
        1 => w.clone().prop_map(Act::Redo),
        6 => (n, any::<bool>()).prop_map(|(i, twice)| Act::Deliver(i, twice)),
        1 => n.prop_map(Act::Drop),
        1 => (w.clone(), w).prop_map(|(a, b)| Act::Hello(a, b)),
    ]
}

struct Replica {
    t: Text,
    /// The tree's shape, kept from what calls return: reread when one says
    /// the tree or a map changed.
    copy: Option<String>,
}

/// Every node in the tree now, parents before children.
fn nodes(t: &Text) -> Vec<MapId> {
    let tree = tree_of(t);
    let mut out: Vec<MapId> = t.children(tree, Parent::Root).unwrap();
    let mut i = 0;
    while i < out.len() {
        out.extend(t.children(tree, Parent::Node(out[i])).unwrap());
        i += 1;
    }
    out
}

/// The tree, by its nodes' names (the order they were made in): the same on
/// every replica, whose ids differ. A node whose name hasn't come yet shows
/// as `?`.
fn shape(t: &Text) -> String {
    fn under(t: &Text, tree: TreeId, p: Parent) -> String {
        let mut out = String::from("[");
        for m in t.children(tree, p).unwrap() {
            let n = match t.get(m, "name") {
                Some(Held::Value(v)) => format!("{v:?}"),
                _ => "?".into(),
            };
            out.push_str(&format!("{n}{} ", under(t, tree, Parent::Node(m))));
        }
        out.push(']');
        out
    }
    under(t, tree_of(t), Parent::Root)
}

impl Replica {
    fn take(&mut self, c: &Changes) {
        if !c.trees.is_empty() || !c.maps.is_empty() {
            self.copy = Some(shape(&self.t));
        }
    }

    fn check(&self) -> Result<(), TestCaseError> {
        let tree = tree_of(&self.t);
        prop_assert!(nodes(&self.t).len() < 1000, "a node under itself");
        let mut seen = HashSet::new();
        let mut todo = vec![Parent::Root];
        while let Some(p) = todo.pop() {
            for (i, m) in self.t.children(tree, p).unwrap().into_iter().enumerate() {
                prop_assert!(seen.insert(m), "{:?} shows twice", m);
                prop_assert_eq!(self.t.node_parent(m), Some((p, i)));
                todo.push(Parent::Node(m));
            }
        }
        prop_assert_eq!(self.copy.clone().unwrap_or_else(|| "[]".into()), shape(&self.t));
        Ok(())
    }
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 200, ..ProptestConfig::default() })]

    #[test]
    fn trees_converge_over_a_bad_network(acts in prop::collection::vec(act(), 1..120)) {
        // The tree, made once, before anyone's undo starts.
        let mut first = Text::new("setup");
        let _ = first.set_tree(MapId::ROOT, "tree").unwrap();
        let mut file = Vec::new();
        first.save(&mut file);
        let mut rs: Vec<Replica> = Vec::new();
        for w in ["a", "b", "c"] {
            rs.push(Replica { t: Text::open(w, &file).unwrap(), copy: None });
        }
        let mut wire: Vec<(usize, usize, Vec<u8>)> = Vec::new();
        let mut made = 0;
        let send = |wire: &mut Vec<(usize, usize, Vec<u8>)>, w: usize, c: &Changes| {
            if let Some(m) = &c.send {
                for to in (0..3).filter(|&x| x != w) {
                    wire.push((to, w, m.clone()));
                }
            }
        };
        // The top, or one of the nodes.
        let parent_of = |t: &Text, k: usize| {
            let ns = nodes(t);
            match k % (ns.len() + 1) {
                0 => Parent::Root,
                i => Parent::Node(ns[i - 1]),
            }
        };
        for a in acts {
            match a {
                Act::Add(w, k, at) => {
                    let r = &mut rs[w];
                    let tree = tree_of(&r.t);
                    let p = parent_of(&r.t, k);
                    let len = r.t.children(tree, p).unwrap().len();
                    r.t.begin_group();
                    let (m, c1) = r.t.create_node(tree, p, at % (len + 1)).unwrap();
                    let c2 = r.t.set(m, "name", Value::Int(made)).unwrap();
                    let c3 = r.t.end_group();
                    made += 1;
                    for c in [&c1, &c2, &c3] {
                        r.take(c);
                        send(&mut wire, w, c);
                    }
                }
                Act::Move(w, x, k, at) => {
                    let r = &mut rs[w];
                    let ns = nodes(&r.t);
                    if ns.is_empty() { continue; }
                    let n = ns[x % ns.len()];
                    let p = parent_of(&r.t, k);
                    let len = r.t.children(tree_of(&r.t), p).unwrap().into_iter().filter(|&m| m != n).count();
                    match r.t.move_node(n, p, at % (len + 1)) {
                        Ok(c) => {
                            r.take(&c);
                            send(&mut wire, w, &c);
                        }
                        Err(TextError::UnderItself) => {}
                        Err(e) => panic!("{e}"),
                    }
                }
                Act::Delete(w, k) => {
                    let r = &mut rs[w];
                    let ns = nodes(&r.t);
                    if ns.is_empty() { continue; }
                    let c = r.t.delete_node(ns[k % ns.len()]).unwrap();
                    r.take(&c);
                    send(&mut wire, w, &c);
                }
                Act::Undo(w) | Act::Redo(w) => {
                    let r = &mut rs[w];
                    let c = if matches!(a, Act::Undo(_)) { r.t.undo() } else { r.t.redo() };
                    if let Some(c) = c {
                        r.take(&c);
                        send(&mut wire, w, &c);
                    }
                }
                Act::Deliver(i, twice) => {
                    if wire.is_empty() { continue; }
                    let i = i % wire.len();
                    let (to, from, m) = if twice { wire[i].clone() } else { wire.remove(i) };
                    let got = rs[to].t.receive(&m).unwrap();
                    rs[to].take(&got.changes);
                    wire.extend(got.reply.into_iter().map(|m| (from, to, m)));
                }
                Act::Drop(i) => {
                    if !wire.is_empty() {
                        let i = i % wire.len();
                        wire.remove(i);
                    }
                }
                Act::Hello(a, b) => {
                    if a != b {
                        wire.push((b, a, rs[a].t.hello()));
                    }
                }
            }
            for r in &rs {
                r.check()?;
            }
        }
        for (to, from, m) in std::mem::take(&mut wire) {
            let got = rs[to].t.receive(&m).unwrap();
            rs[to].take(&got.changes);
            wire.extend(got.reply.into_iter().map(|m| (from, to, m)));
        }
        for _ in 0..3 {
            for (a, r) in rs.iter().enumerate() {
                for b in (0..3).filter(|&b| b != a) {
                    wire.push((b, a, r.t.hello()));
                }
            }
            let mut n = 0;
            while !wire.is_empty() {
                let (to, from, m) = wire.remove(0);
                n += 1;
                prop_assert!(n < 10_000, "sync never settles");
                let got = rs[to].t.receive(&m).unwrap();
                rs[to].take(&got.changes);
                wire.extend(got.reply.into_iter().map(|m| (from, to, m)));
            }
        }
        for r in &rs {
            r.check()?;
        }
        prop_assert_eq!(shape(&rs[0].t), shape(&rs[1].t));
        prop_assert_eq!(shape(&rs[0].t), shape(&rs[2].t));
        let mut file = Vec::new();
        rs[0].t.save(&mut file);
        prop_assert_eq!(shape(&Text::open("d", &file).unwrap()), shape(&rs[0].t));
    }
}

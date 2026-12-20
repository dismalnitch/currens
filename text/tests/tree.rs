//! Trees (#71) on `Text`: nodes are maps made in lists, their children the
//! nodes in a list among their fields. Moves across parents, the latest
//! winning, and never a node under itself.

use mamre_text::{Changes, Held, ListId, MapId, Text, TextError, Value};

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

fn list_of(t: &Text, map: MapId, key: &str) -> ListId {
    match t.get(map, key) {
        Some(Held::List(l)) => l,
        other => panic!("{key} holds {other:?}"),
    }
}

/// A node's name.
fn name(t: &Text, node: MapId) -> String {
    match t.get(node, "name") {
        Some(Held::Value(Value::Str(s))) => s,
        other => panic!("{other:?}"),
    }
}

/// The tree under list `list`, as names: `a(b c) d`.
fn outline(t: &Text, list: ListId) -> String {
    let mut out = Vec::new();
    for (_, h) in t.list(list).unwrap() {
        let Held::Map(m) = h else { panic!("{h:?}") };
        let mut s = name(t, m);
        if let Some(Held::List(kids)) = t.get(m, "kids")
            && !t.list(kids).unwrap().is_empty()
        {
            s.push_str(&format!("({})", outline(t, kids)));
        }
        out.push(s);
    }
    out.join(" ")
}

/// A node named `n` at the end of `list`, with a list for its children.
fn node(t: &mut Text, list: ListId, n: &str) -> MapId {
    t.begin_group();
    let len = t.list(list).unwrap().len();
    let (m, _) = t.add_node(list, len).unwrap();
    let _ = t.set(m, "name", Value::Str(n.into())).unwrap();
    let _ = t.set_list(m, "kids").unwrap();
    let _ = t.end_group();
    m
}

fn kids(t: &Text, node: MapId) -> ListId {
    list_of(t, node, "kids")
}

/// A document with roots `a` and `b`, and `c` under `a`.
fn abc() -> (Text, ListId, [MapId; 3]) {
    let mut t = Text::new("w");
    let (roots, _) = t.set_list(MapId::ROOT, "roots").unwrap();
    let a = node(&mut t, roots, "a");
    let b = node(&mut t, roots, "b");
    let ka = kids(&t, a);
    let c = node(&mut t, ka, "c");
    (t, roots, [a, b, c])
}

#[test]
fn nodes_nest_and_say_where_they_are() {
    let (t, roots, [a, b, c]) = abc();
    assert_eq!(outline(&t, roots), "a(c) b");
    assert_eq!(t.node_place(a), Some((roots, 0)));
    assert_eq!(t.node_place(b), Some((roots, 1)));
    assert_eq!(t.node_place(c), Some((kids(&t, a), 0)));
    assert_eq!(t.list_parent(roots), None);
    assert_eq!(t.list_parent(kids(&t, a)), Some(a));
    // A node is the same item in every list it's in.
    let (item, held) = t.list(roots).unwrap()[0].clone();
    assert_eq!(held, Held::Map(a));
    assert_eq!(t.list(roots).unwrap()[0].0, item);
}

#[test]
fn a_move_to_another_parent_changes_both_lists_everywhere() {
    let (mut t, roots, [a, b, c]) = abc();
    let mut u = Text::new("u");
    talk(&mut t, &mut u);
    let made = t.move_node(c, kids(&t, b), 0).unwrap();
    let mut changed = made.lists.clone();
    changed.sort();
    let mut both = vec![kids(&t, a), kids(&t, b)];
    both.sort();
    assert_eq!(changed, both, "the list it left and the one it joined");
    assert_eq!(outline(&t, roots), "a b(c)");
    let got = send(&made, &mut u);
    assert_eq!(got.lists.len(), 2, "the other replica's two lists");
    assert_eq!(outline(&u, list_of(&u, MapId::ROOT, "roots")), "a b(c)");
    // And back, within a list, and across again.
    let _ = t.move_node(b, roots, 0).unwrap();
    assert_eq!(outline(&t, roots), "b(c) a");
    let _ = t.move_node(c, roots, 1).unwrap();
    assert_eq!(outline(&t, roots), "b c a");
    talk(&mut t, &mut u);
    assert_eq!(outline(&u, list_of(&u, MapId::ROOT, "roots")), "b c a");
}

#[test]
fn moves_refused() {
    let (mut t, roots, [a, _, c]) = abc();
    // Under itself, or under what's under it.
    assert_eq!(t.move_node(a, kids(&t, a), 0), Err(TextError::UnderItself));
    assert_eq!(t.move_node(a, kids(&t, c), 0), Err(TextError::UnderItself));
    // A map that isn't a node.
    let (m, _) = t.set_map(MapId::ROOT, "m").unwrap();
    assert_eq!(t.move_node(m, roots, 0), Err(TextError::NotANode(m)));
    assert_eq!(
        t.move_node(MapId::ROOT, roots, 0),
        Err(TextError::NotANode(MapId::ROOT))
    );
    // Past the end: within its own list, the list without it.
    assert_eq!(
        t.move_node(a, roots, 2),
        Err(TextError::IndexOutOfBounds { index: 2, len: 1 })
    );
    assert_eq!(
        t.move_node(c, roots, 3),
        Err(TextError::IndexOutOfBounds { index: 3, len: 2 })
    );
    assert_eq!(outline(&t, roots), "a(c) b");
}

#[test]
fn moves_under_each_other_at_once_skip_one_and_lose_nothing() {
    let (mut t, roots, [a, b, _]) = abc();
    let mut u = Text::new("u");
    talk(&mut t, &mut u);
    let ur = u.list(list_of(&u, MapId::ROOT, "roots")).unwrap();
    let (ua, ub) = (ur[0].1.clone().map(), ur[1].1.clone().map());
    // a under b here; b under a there.
    let _ = t.move_node(a, kids(&t, b), 0).unwrap();
    let _ = u.move_node(ub, kids(&u, ua), 0).unwrap();
    talk(&mut t, &mut u);
    let ours = outline(&t, roots);
    assert_eq!(ours, outline(&u, list_of(&u, MapId::ROOT, "roots")));
    // One move went through, the other was skipped: its node stayed where
    // it was, a root, with the other under it.
    assert!(ours == "a(b c)" || ours == "b(a(c))", "{ours}");
}

#[test]
fn moves_of_one_node_at_once_the_latest_wins() {
    let (mut t, roots, [a, b, c]) = abc();
    let mut u = Text::new("u");
    talk(&mut t, &mut u);
    let uroots = list_of(&u, MapId::ROOT, "roots");
    let ua = u.list(uroots).unwrap()[0].1.clone().map();
    let uc = u.list(kids(&u, ua)).unwrap()[0].1.clone().map();
    let _ = t.move_node(c, kids(&t, b), 0).unwrap();
    let _ = u.move_node(uc, uroots, 0).unwrap();
    talk(&mut t, &mut u);
    let ours = outline(&t, roots);
    assert_eq!(ours, outline(&u, uroots));
    assert!(ours == "a b(c)" || ours == "c a b", "{ours}");
    assert!(t.list(kids(&t, a)).unwrap().is_empty());
}

trait AsMap {
    fn map(self) -> MapId;
}

impl AsMap for Held {
    fn map(self) -> MapId {
        match self {
            Held::Map(m) => m,
            other => panic!("{other:?}"),
        }
    }
}

#[test]
fn undo_puts_a_moved_node_back_and_redo_moves_it_again() {
    let (mut t, roots, [_, b, c]) = abc();
    let _ = t.move_node(c, kids(&t, b), 0).unwrap();
    assert_eq!(outline(&t, roots), "a b(c)");
    let undone = t.undo().unwrap();
    assert_eq!(undone.lists.len(), 2, "both lists changed");
    assert_eq!(outline(&t, roots), "a(c) b");
    let _ = t.redo().unwrap();
    assert_eq!(outline(&t, roots), "a b(c)");
}

#[test]
fn undo_of_a_move_that_lost_puts_the_node_back() {
    let (mut t, roots, [_, b, c]) = abc();
    let mut u = Text::new("u");
    talk(&mut t, &mut u);
    let uroots = list_of(&u, MapId::ROOT, "roots");
    let ua = u.list(uroots).unwrap()[0].1.clone().map();
    let uc = u.list(kids(&u, ua)).unwrap()[0].1.clone().map();
    // At once: t moves c under b; u moves it to the roots, later.
    let _ = t.move_node(c, kids(&t, b), 0).unwrap();
    let _ = u.move_node(uc, uroots, 0).unwrap();
    let _ = u.move_node(uc, uroots, 2).unwrap();
    talk(&mut t, &mut u);
    assert_eq!(outline(&t, roots), "a b c");
    // t's undo puts c back under a, where it was before t's move.
    let _ = t.undo().unwrap();
    talk(&mut t, &mut u);
    assert_eq!(outline(&t, roots), "a(c) b");
    assert_eq!(outline(&u, uroots), "a(c) b");
}

#[test]
fn undo_of_a_remove_that_lost_puts_the_node_back() {
    let (mut t, roots, [a, _, _]) = abc();
    let mut u = Text::new("u");
    talk(&mut t, &mut u);
    let uroots = list_of(&u, MapId::ROOT, "roots");
    let _ = t.list_remove(kids(&t, a), 0).unwrap();
    let ub = u.list(uroots).unwrap()[1].1.clone().map();
    let ua = u.list(uroots).unwrap()[0].1.clone().map();
    let uc = u.list(kids(&u, ua)).unwrap()[0].1.clone().map();
    let _ = u.move_node(uc, kids(&u, ub), 0).unwrap();
    talk(&mut t, &mut u);
    assert_eq!(outline(&t, roots), "a b(c)", "the move won");
    let _ = t.undo().unwrap();
    talk(&mut t, &mut u);
    assert_eq!(outline(&t, roots), "a(c) b");
    assert_eq!(outline(&u, uroots), "a(c) b");
}

#[test]
fn a_removed_node_goes_with_what_is_under_it_and_undo_brings_it_back_where_it_was() {
    let (mut t, roots, [a, b, c]) = abc();
    let _ = t.move_node(c, kids(&t, b), 0).unwrap();
    let kc = kids(&t, c);
    let _ = node(&mut t, kc, "d");
    assert_eq!(outline(&t, roots), "a b(c(d))");
    let made = t.list_remove(kids(&t, b), 0).unwrap();
    assert!(made.lists.contains(&kids(&t, b)));
    assert_eq!(outline(&t, roots), "a b");
    assert_eq!(t.node_place(c), None);
    // It was in a's list before the move: it's out of there too.
    assert!(t.list(kids(&t, a)).unwrap().is_empty());
    let _ = t.undo().unwrap();
    assert_eq!(outline(&t, roots), "a b(c(d))");
}

#[test]
fn a_move_and_a_remove_at_once_the_move_wins() {
    let (mut t, roots, [_, b, c]) = abc();
    let mut u = Text::new("u");
    talk(&mut t, &mut u);
    let _ = t.move_node(c, kids(&t, b), 0).unwrap();
    let ua = u.list(list_of(&u, MapId::ROOT, "roots")).unwrap()[0]
        .1
        .clone()
        .map();
    let _ = u.list_remove(kids(&u, ua), 0).unwrap();
    talk(&mut t, &mut u);
    assert_eq!(outline(&t, roots), "a b(c)");
    assert_eq!(outline(&u, list_of(&u, MapId::ROOT, "roots")), "a b(c)");
}

#[test]
fn a_tree_survives_a_file() {
    let (mut t, roots, [_, b, c]) = abc();
    let _ = t.move_node(c, kids(&t, b), 0).unwrap();
    let mut file = Vec::new();
    t.save(&mut file);
    let mut u = Text::open("u", &file).unwrap();
    let uroots = list_of(&u, MapId::ROOT, "roots");
    assert_eq!(outline(&u, uroots), outline(&t, roots));
    // And edits on: a node made after opening.
    let ub = u.list(uroots).unwrap()[1].1.clone().map();
    let kb = kids(&u, ub);
    let _ = node(&mut u, kb, "e");
    talk(&mut t, &mut u);
    assert_eq!(outline(&t, roots), "a b(c e)");
}

// Three replicas growing, moving and removing one tree over a bad network
// (lost, late, repeated and reordered messages, hello now and then), with
// undo and redo. Always: every node shows once, where it says it is, never
// under itself, and each replica's copy of each list, kept only from what
// its calls return, is the list. Once they've all talked, they're the same
// tree, as is a file of it.

use std::collections::HashMap;

use mamre_text::ItemId;
use proptest::prelude::*;

#[derive(Clone, Debug)]
enum Act {
    Add(usize, usize, usize),
    Move(usize, usize, usize, usize),
    Remove(usize, usize, usize),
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
        1 => (w.clone(), n, n).prop_map(|(w, k, i)| Act::Remove(w, k, i)),
        1 => w.clone().prop_map(Act::Undo),
        1 => w.clone().prop_map(Act::Redo),
        6 => (n, any::<bool>()).prop_map(|(i, twice)| Act::Deliver(i, twice)),
        1 => n.prop_map(Act::Drop),
        1 => (w.clone(), w).prop_map(|(a, b)| Act::Hello(a, b)),
    ]
}

struct Replica {
    t: Text,
    lists: HashMap<ListId, Vec<(ItemId, Held)>>,
}

impl Replica {
    /// The roots' list and every node's, the roots' first.
    fn lists(&self) -> Vec<ListId> {
        let roots = list_of(&self.t, MapId::ROOT, "roots");
        let mut out = vec![roots];
        let mut i = 0;
        while i < out.len() {
            for (_, h) in self.t.list(out[i]).unwrap() {
                // A node whose list hasn't come yet has nothing under it.
                if let Held::Map(m) = h
                    && let Some(Held::List(l)) = self.t.get(m, "kids")
                {
                    out.push(l);
                }
            }
            i += 1;
        }
        out
    }

    fn take(&mut self, c: &Changes) {
        for &l in &c.lists {
            self.lists.insert(l, self.t.list(l).unwrap());
        }
    }

    fn check(&self) -> Result<(), TestCaseError> {
        let lists = self.lists();
        prop_assert!(lists.len() < 1000, "a node under itself");
        let mut seen: HashMap<MapId, (ListId, usize)> = HashMap::new();
        for &l in &lists {
            let items = self.t.list(l).unwrap();
            prop_assert_eq!(
                self.lists.get(&l).cloned().unwrap_or_default(),
                items.clone()
            );
            for (i, (_, h)) in items.into_iter().enumerate() {
                let Held::Map(m) = h else {
                    return Err(TestCaseError::fail(format!("{h:?} in a tree")));
                };
                prop_assert!(seen.insert(m, (l, i)).is_none(), "{:?} shows twice", m);
                prop_assert_eq!(self.t.node_place(m), Some((l, i)));
            }
        }
        Ok(())
    }
}

/// The tree, by the order its nodes were made in: the same on every
/// replica, whose ids differ.
fn shape(t: &Text) -> String {
    fn under(t: &Text, l: ListId) -> String {
        let mut out = String::from("[");
        for (_, h) in t.list(l).unwrap() {
            let Held::Map(m) = h else { panic!() };
            let below = match t.get(m, "kids") {
                Some(Held::List(l)) => under(t, l),
                _ => String::new(),
            };
            out.push_str(&format!("{:?}{below} ", t.get(m, "name")));
        }
        out.push(']');
        out
    }
    under(t, list_of(t, MapId::ROOT, "roots"))
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 200, ..ProptestConfig::default() })]

    #[test]
    fn trees_converge_over_a_bad_network(acts in prop::collection::vec(act(), 1..120)) {
        // The roots' list, made once, before anyone's undo starts.
        let mut first = Text::new("setup");
        let _ = first.set_list(MapId::ROOT, "roots").unwrap();
        let mut file = Vec::new();
        first.save(&mut file);
        let mut rs: Vec<Replica> = Vec::new();
        for w in ["a", "b", "c"] {
            rs.push(Replica { t: Text::open(w, &file).unwrap(), lists: HashMap::new() });
        }
        for r in &mut rs {
            let roots = list_of(&r.t, MapId::ROOT, "roots");
            r.lists.insert(roots, Vec::new());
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
        for a in acts {
            match a {
                Act::Add(w, k, at) => {
                    let r = &mut rs[w];
                    let lists = r.lists();
                    let l = lists[k % lists.len()];
                    let len = r.t.list(l).unwrap().len();
                    r.t.begin_group();
                    let (m, c1) = r.t.add_node(l, at % (len + 1)).unwrap();
                    let c2 = r.t.set(m, "name", Value::Int(made)).unwrap();
                    let (_, c3) = r.t.set_list(m, "kids").unwrap();
                    let c4 = r.t.end_group();
                    made += 1;
                    for c in [&c1, &c2, &c3, &c4] {
                        r.take(c);
                        send(&mut wire, w, c);
                    }
                }
                Act::Move(w, x, k, at) => {
                    let r = &mut rs[w];
                    let lists = r.lists();
                    let nodes: Vec<MapId> = lists
                        .iter()
                        .flat_map(|&l| r.t.list(l).unwrap())
                        .map(|(_, h)| match h { Held::Map(m) => m, _ => unreachable!() })
                        .collect();
                    if nodes.is_empty() { continue; }
                    let n = nodes[x % nodes.len()];
                    let l = lists[k % lists.len()];
                    let (from, _) = r.t.node_place(n).unwrap();
                    let len = r.t.list(l).unwrap().len() - usize::from(from == l);
                    match r.t.move_node(n, l, at % (len + 1)) {
                        Ok(c) => {
                            r.take(&c);
                            send(&mut wire, w, &c);
                        }
                        Err(TextError::UnderItself) => {}
                        Err(e) => panic!("{e}"),
                    }
                }
                Act::Remove(w, k, i) => {
                    let r = &mut rs[w];
                    let lists = r.lists();
                    let l = lists[k % lists.len()];
                    let len = r.t.list(l).unwrap().len();
                    if len == 0 { continue; }
                    let c = r.t.list_remove(l, i % len).unwrap();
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

/// `made_at` orders nodes by when they were made, the same on every
/// replica, and an undo and redo of a node's insert keep its stamp, so
/// it sorts where it did, whatever came after it in the list meanwhile.
#[test]
fn made_at_orders_nodes_as_made_through_undo_and_redo() {
    let mut a = Text::new("a");
    let (l, _) = a.set_list(MapId::ROOT, "nodes").unwrap();
    let mut b = Text::new("b");
    let (x, _) = a.add_node(l, 0).unwrap();
    let mut to_b = vec![a.hello()];
    let mut to_a = vec![b.hello()];
    let talk = |a: &mut Text, b: &mut Text, to_a: &mut Vec<Vec<u8>>, to_b: &mut Vec<Vec<u8>>| {
        while !to_a.is_empty() || !to_b.is_empty() {
            for m in std::mem::take(to_b) {
                to_a.extend(b.receive(&m).unwrap().reply);
            }
            for m in std::mem::take(to_a) {
                to_b.extend(a.receive(&m).unwrap().reply);
            }
        }
        to_b.push(a.hello());
        to_a.push(b.hello());
    };
    talk(&mut a, &mut b, &mut to_a, &mut to_b);
    let was = a.made_at(x).unwrap();
    assert_eq!(b.made_at(x), Some(was.clone()));
    assert!(a.undo().is_some());
    talk(&mut a, &mut b, &mut to_a, &mut to_b);
    let len = b.list(l).unwrap().len();
    let (y, _) = b.add_node(l, len).unwrap();
    talk(&mut a, &mut b, &mut to_a, &mut to_b);
    assert!(a.redo().is_some());
    talk(&mut a, &mut b, &mut to_a, &mut to_b);
    assert_eq!(a.made_at(x), Some(was.clone()));
    assert!(a.made_at(x) < a.made_at(y), "x was made first");
    assert_eq!(b.made_at(y), a.made_at(y));
    assert_eq!(a.made_at(MapId::ROOT), None);
}

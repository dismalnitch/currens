//! Containers' undos commute (#115, `container.rs`): a step's events in
//! lists, maps and a tree, in any mix and order, undone container by
//! container, make the same document whether the containers reverse
//! last-touched last or last-touched first, and whether they read their
//! kept state or only the history. Redo likewise.

use currens::{Accountant, AgentId, ContainerKind, Kept, ListState, Lv, MapState, OpLog, TreeParent, TreeState, Value};
use proptest::prelude::*;

#[derive(Clone, Copy, Debug, PartialEq)]
enum Mode {
    Kept,
    KeptBackwards,
    History,
}

#[derive(Clone, Debug)]
enum Op {
    Insert(usize, usize),
    Remove(usize, usize),
    Set(usize, usize, i64),
    Unset(usize, usize),
    Create(usize, usize),
    Move(usize, usize, usize),
    Delete(usize),
}

fn op() -> impl Strategy<Value = Op> {
    let n = any::<usize>();
    prop_oneof![
        3 => (n, n).prop_map(|(l, i)| Op::Insert(l, i)),
        2 => (n, n).prop_map(|(l, i)| Op::Remove(l, i)),
        3 => (n, n, 0..5i64).prop_map(|(m, k, v)| Op::Set(m, k, v)),
        1 => (n, n).prop_map(|(m, k)| Op::Unset(m, k)),
        3 => (n, n).prop_map(|(p, i)| Op::Create(p, i)),
        3 => (n, n, n).prop_map(|(x, p, i)| Op::Move(x, p, i)),
        1 => n.prop_map(Op::Delete),
    ]
}

#[derive(Clone, Debug)]
enum Act {
    /// One step: these ops, in this order.
    Step(Vec<Op>),
    Undo,
    Redo,
}

fn act() -> impl Strategy<Value = Act> {
    prop_oneof![
        4 => prop::collection::vec(op(), 1..6).prop_map(Act::Step),
        2 => Just(Act::Undo),
        1 => Just(Act::Redo),
    ]
}

struct Doc {
    log: OpLog<char>,
    me: AgentId,
    books: Accountant,
    lists: ListState,
    maps: MapState,
    trees: TreeState,
    list_ids: Vec<Lv>,
    map_ids: Vec<Option<Lv>>,
    tree: Lv,
    nodes: Vec<Lv>,
}

impl Doc {
    fn new() -> Self {
        let mut log = OpLog::new();
        let me = log.agent("a");
        let mut d = Doc {
            log,
            me,
            books: Accountant::new(),
            lists: ListState::new(),
            maps: MapState::new(),
            trees: TreeState::new(),
            list_ids: Vec::new(),
            map_ids: vec![None],
            tree: 0,
            nodes: Vec::new(),
        };
        // The containers, made before any step that's undone.
        for (key, kind) in [("l1", ContainerKind::List), ("l2", ContainerKind::List), ("m", ContainerKind::Map), ("t", ContainerKind::Tree)] {
            d.catch_up();
            let lv = d.maps.set(&mut d.log, None, me, key, Value::New(kind))[0];
            match kind {
                ContainerKind::List => d.list_ids.push(lv),
                ContainerKind::Map => d.map_ids.push(Some(lv)),
                _ => d.tree = lv,
            }
        }
        d.catch_up();
        d
    }

    fn catch_up(&mut self) {
        self.lists.catch_up(self.log.view());
        self.maps.catch_up(self.log.view());
        self.trees.catch_up(self.log.view());
        let v = self.log.version().to_vec();
        self.books.merge(self.log.view(), &v);
    }

    fn live_nodes(&self) -> Vec<Lv> {
        self.nodes.iter().copied().filter(|&n| self.trees.is_live(self.log.view(), n)).collect()
    }

    fn parent(&self, k: usize) -> TreeParent {
        let live = self.live_nodes();
        match k % (live.len() + 1) {
            0 => TreeParent::Root,
            i => TreeParent::Node(live[i - 1]),
        }
    }

    fn apply(&mut self, op: &Op) {
        self.catch_up();
        let (log, me) = (&mut self.log, self.me);
        match *op {
            Op::Insert(l, i) => {
                let list = self.list_ids[l % self.list_ids.len()];
                let len = self.lists.list(list).map_or(0, |v| v.len());
                self.lists.insert(log, list, me, i % (len + 1), vec![Value::Int(i as i64 % 100)]);
            }
            Op::Remove(l, i) => {
                let list = self.list_ids[l % self.list_ids.len()];
                let len = self.lists.list(list).map_or(0, |v| v.len());
                if len > 0 {
                    self.lists.remove(log, list, me, i % len);
                }
            }
            Op::Set(m, k, v) => {
                let map = self.map_ids[m % self.map_ids.len()];
                self.maps.set(log, map, me, &format!("k{}", k % 3), Value::Int(v));
            }
            Op::Unset(m, k) => {
                let map = self.map_ids[m % self.map_ids.len()];
                self.maps.remove(log, map, me, &format!("k{}", k % 3));
            }
            Op::Create(p, i) => {
                let parent = self.parent(p);
                let len = self.trees.children(self.tree, parent).len();
                let n = self.trees.create(&mut self.log, self.tree, me, parent, i % (len + 1))[0];
                self.nodes.push(n);
            }
            Op::Move(x, p, i) => {
                let live = self.live_nodes();
                if live.is_empty() {
                    return;
                }
                let node = live[x % live.len()];
                let parent = self.parent(p);
                if self.trees.would_cycle(self.log.view(), node, parent) {
                    return;
                }
                let len = self.trees.children(self.tree, parent).into_iter().filter(|&c| c != node).count();
                self.trees.move_node(&mut self.log, node, me, parent, i % (len + 1));
            }
            Op::Delete(x) => {
                let live = self.live_nodes();
                if !live.is_empty() {
                    self.trees.delete(&mut self.log, live[x % live.len()], me);
                }
            }
        }
    }

    fn undo_or_redo(&mut self, undo: bool, mode: Mode) {
        self.catch_up();
        self.books.reverse_units_backwards(mode == Mode::KeptBackwards);
        let kept = (mode != Mode::History).then_some(Kept { lists: &mut self.lists, maps: &mut self.maps, trees: &mut self.trees, texts: Default::default() });
        if undo {
            self.books.make_undo_kept(&mut self.log, self.me, None, kept);
        } else {
            self.books.make_redo_kept(&mut self.log, self.me, None, kept);
        }
        self.catch_up();
    }

    /// The document: its lists, maps and tree, by the ids every mode
    /// shares (the containers' and nodes', made before any undo).
    fn render(&self) -> String {
        fn tree(d: &Doc, p: TreeParent, out: &mut String) {
            out.push('[');
            for n in d.trees.children(d.tree, p) {
                out.push_str(&format!("{n}"));
                tree(d, TreeParent::Node(n), out);
                out.push(' ');
            }
            out.push(']');
        }
        let mut out = String::new();
        for &l in &self.list_ids {
            let values: Vec<Value> = self.lists.list(l).unwrap_or_default().into_iter().map(|(_, v)| v).collect();
            out.push_str(&format!("{values:?}\n"));
        }
        for &m in &self.map_ids {
            out.push_str(&format!("{:?}\n", self.log.view().map(m, self.log.version())));
        }
        tree(self, TreeParent::Root, &mut out);
        out
    }
}

fn run(acts: &[Act], mode: Mode) -> String {
    let mut d = Doc::new();
    for a in acts {
        match a {
            Act::Step(ops) => {
                d.catch_up();
                d.log.begin_group(d.me);
                for op in ops {
                    d.apply(op);
                }
                d.log.end_group(d.me);
                d.catch_up();
            }
            Act::Undo => d.undo_or_redo(true, mode),
            Act::Redo => d.undo_or_redo(false, mode),
        }
    }
    d.render()
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 200, ..ProptestConfig::default() })]

    #[test]
    fn undo_across_containers_is_the_same_in_any_order_and_from_the_history(acts in prop::collection::vec(act(), 1..14)) {
        let kept = run(&acts, Mode::Kept);
        prop_assert_eq!(&run(&acts, Mode::KeptBackwards), &kept, "reversed last-touched first");
        prop_assert_eq!(&run(&acts, Mode::History), &kept, "from the history alone");
    }
}

/// The harness's undo and redo do something: a step across a list, a map
/// and the tree, undone, is gone in every mode, and redone, back.
#[test]
fn a_step_across_containers_undoes_and_redoes() {
    let step = Act::Step(vec![Op::Insert(0, 0), Op::Set(1, 0, 4), Op::Create(0, 0), Op::Insert(1, 0), Op::Set(0, 1, 2)]);
    let empty = run(&[], Mode::Kept);
    let made = run(std::slice::from_ref(&step), Mode::Kept);
    assert_ne!(made, empty);
    for mode in [Mode::Kept, Mode::KeptBackwards, Mode::History] {
        assert_eq!(run(&[step.clone(), Act::Undo], mode), empty, "{mode:?}");
        assert_eq!(run(&[step.clone(), Act::Undo, Act::Redo], mode), made, "{mode:?}");
    }
}

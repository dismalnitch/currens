//! Marks: a number on an item. It goes where the item goes, it isn't shown
//! while the item is deleted, and it's back with it.

mod common;

use currens::reference;
use currens::{Accountant, Lv, Mark, Op, OpLog};
use proptest::prelude::*;

/// A replica: its log is shared, its books and document its own.
struct Replica {
    books: Accountant,
    doc: Vec<char>,
}

impl Replica {
    fn new() -> Self {
        Replica {
            books: Accountant::new(),
            doc: Vec::new(),
        }
    }

    fn merge(&mut self, log: &OpLog<char>, to: &[Lv]) {
        for c in self.books.merge(log.view(), to) {
            c.apply(&mut self.doc);
        }
    }

    /// Each mark shown: where, on which item, its level.
    fn marks(&self) -> Vec<(usize, Lv, u8)> {
        self.books.marks().iter().map(|&Mark { item, pos, level }| (pos, item, level)).collect()
    }
}

/// "Helloworld" marked 1 at 0 and 2 at 5.
fn two_marks() -> (OpLog<char>, Vec<Lv>, Replica) {
    let mut log = OpLog::new();
    let a = log.agent("a");
    let v = log.add_insert(None, a, &[], 0, "Helloworld".chars());
    let v = log.add_mark(None, a, &v, 0, 1);
    let v = log.add_mark(None, a, &v, 5, 2);
    let mut r = Replica::new();
    r.merge(&log, &v);
    assert_eq!(r.marks(), [(0, 0, 1), (5, 5, 2)]);
    (log, v, r)
}

#[test]
fn a_mark_follows_its_item() {
    let (mut log, v, mut r) = two_marks();
    let a = log.agent("a");
    let v = log.add_insert(None, a, &v, 0, "xy".chars());
    let v = log.add_delete(None, a, &v, 3..5);
    r.merge(&log, &v);
    assert_eq!(r.marks(), [(2, 0, 1), (5, 5, 2)]);
}

#[test]
fn a_deleted_items_mark_is_nowhere_until_an_undo() {
    let (mut log, v, mut r) = two_marks();
    let a = log.agent("a");
    let v = log.add_delete(None, a, &v, 5..6);
    r.merge(&log, &v);
    assert_eq!(r.marks(), [(0, 0, 1)]);
    // What's typed there isn't marked.
    let d = v[0];
    let v = log.add_insert(None, a, &v, 5, "W".chars());
    r.merge(&log, &v);
    assert_eq!(r.marks(), [(0, 0, 1)]);
    assert_eq!(r.books.level(5), 2, "it's still the item's");
    let v = log.add_undelete(a, &v, [d]);
    r.merge(&log, &v);
    let at = r.doc.iter().position(|&c| c == 'w').unwrap();
    assert_eq!(r.marks(), [(0, 0, 1), (at, 5, 2)]);
}

#[test]
fn an_unmark_made_while_its_item_was_deleted_elsewhere_holds() {
    let (mut log, base, mut r) = two_marks();
    let (a, b) = (log.agent("a"), log.agent("b"));
    let deleted = log.add_delete(None, a, &base, 5..6);
    let unmarked = log.add_mark(None, b, &base, 5, 0);
    r.merge(&log, &deleted);
    r.merge(&log, &unmarked);
    let both = log.union(&deleted, &unmarked);
    let v = log.add_undelete(a, &both, [deleted[0]]);
    r.merge(&log, &v);
    assert_eq!(r.doc.len(), 10);
    assert_eq!(r.marks(), [(0, 0, 1)]);
}

#[test]
fn marks_are_saved_with_the_books() {
    let (mut log, v, mut r) = two_marks();
    let a = log.agent("a");
    // One deleted mid-text, and one at the end.
    let v = log.add_mark(None, a, &v, 9, 3);
    let v = log.add_delete(None, a, &v, 9..10);
    let v = log.add_delete(None, a, &v, 5..6);
    r.merge(&log, &v);
    let stored = common::store(&log, &r.doc, &r.books);
    let back = currens::open::<char>(&stored).unwrap().books;
    assert_eq!(back.marks(), r.books.marks());
    assert_eq!((back.level(0), back.level(5), back.level(9)), (1, 2, 3));
}

// ---- Many writers ----

#[derive(Clone, Debug)]
enum Edit {
    Insert(prop::sample::Index, char),
    Delete(prop::sample::Index, usize),
    Move(
        prop::sample::Index,
        prop::sample::Index,
        prop::sample::Index,
    ),
    Undo(prop::sample::Index),
    Mark(prop::sample::Index, u8),
}

#[derive(Clone, Debug)]
enum Action {
    Edit(usize, Edit),
    Merge(usize, usize),
}

fn edit() -> impl Strategy<Value = Edit> {
    prop_oneof![
        4 => (any::<prop::sample::Index>(), prop::char::range('a', 'z')).prop_map(|(p, c)| Edit::Insert(p, c)),
        2 => (any::<prop::sample::Index>(), 1usize..4).prop_map(|(p, n)| Edit::Delete(p, n)),
        1 => (any::<prop::sample::Index>(), any::<prop::sample::Index>(), any::<prop::sample::Index>())
            .prop_map(|(a, b, t)| Edit::Move(a, b, t)),
        2 => any::<prop::sample::Index>().prop_map(Edit::Undo),
        3 => (any::<prop::sample::Index>(), 0u8..4).prop_map(|(p, l)| Edit::Mark(p, l)),
    ]
}

fn actions() -> impl Strategy<Value = Vec<Action>> {
    let action = prop_oneof![
        4 => (0..3usize, edit()).prop_map(|(w, e)| Action::Edit(w, e)),
        1 => (0..3usize, 0..3usize).prop_map(|(a, b)| Action::Merge(a, b)),
    ];
    prop::collection::vec(action, 1..50)
}

/// The history the actions make, and every version a writer reached.
fn history(actions: &[Action]) -> (OpLog<char>, Vec<Vec<Lv>>) {
    let mut log: OpLog<char> = OpLog::new();
    let agents: Vec<_> = ["a", "b", "c"].iter().map(|n| log.agent(n)).collect();
    let mut versions: Vec<Vec<Lv>> = vec![Vec::new(); 3];
    let mut seen = Vec::new();
    for action in actions.iter().cloned() {
        match action {
            Action::Merge(a, b) => versions[a] = log.union(&versions[a], &versions[b]),
            Action::Edit(w, edit) => {
                let v = versions[w].clone();
                let len = reference::checkout(log.view(), &v).len();
                let agent = agents[w];
                versions[w] = match edit {
                    Edit::Insert(p, c) => log.add_insert(None, agent, &v, p.index(len + 1), [c]),
                    Edit::Delete(p, n) if len > 0 => {
                        let pos = p.index(len);
                        log.add_delete(None, agent, &v, pos..(pos + n).min(len))
                    }
                    Edit::Move(a, b, t) if len > 0 => {
                        let (a, b) = (a.index(len), b.index(len));
                        let (a, b) = (a.min(b), a.max(b) + 1);
                        let to = t.index(len + 1);
                        if to > a && to < b {
                            continue;
                        }
                        let items = reference::identities(log.view(), &v)[a..b].to_vec();
                        let at = if to > a { to - (b - a) } else { to };
                        let v = log.add_delete(None, agent, &v, a..b);
                        log.add_paste(None, agent, &v, at, &items)
                    }
                    Edit::Undo(k) => {
                        let deletes: Vec<Lv> = (0..log.len())
                            .filter(|&lv| {
                                log.contains(&v, lv)
                                    && matches!(log.view().event(lv).op, Op::Delete { .. })
                            })
                            .collect();
                        if deletes.is_empty() {
                            continue;
                        }
                        log.add_undelete(agent, &v, [deletes[k.index(deletes.len())]])
                    }
                    Edit::Mark(p, level) if len > 0 => log.add_mark(None, agent, &v, p.index(len), level),
                    _ => continue,
                };
            }
        }
        seen.push(
            versions
                .iter()
                .fold(Vec::new(), |acc, v| log.union(&acc, v)),
        );
        seen.extend(versions.iter().cloned());
    }
    (log, seen)
}

fn describe(log: &OpLog<char>) -> String {
    (0..log.len())
        .map(|lv| {
            let e = log.view().event(lv);
            format!("{lv}: {:?} after {:?}\n", e.op, e.parents)
        })
        .collect()
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(512))]

    /// Replicas each merging the versions in an order of their own: at every
    /// one, the text and the marks are the model's.
    #[test]
    fn marks_are_the_models(
        actions in actions(),
        orders in prop::collection::vec(any::<prop::sample::Index>(), 3),
    ) {
        let (log, versions) = history(&actions);
        let all = versions.iter().fold(Vec::new(), |acc, v| log.union(&acc, v));
        for start in &orders {
            let mut r = Replica::new();
            // Its own order: the versions, rotated.
            let mut order = versions.clone();
            if !order.is_empty() {
                let at = start.index(order.len());
                order.rotate_left(at);
            }
            order.push(all.clone());
            for v in &order {
                r.merge(&log, v);
                let at = r.books.version().to_vec();
                prop_assert_eq!(&r.doc, &reference::checkout(log.view(), &at), "text at {:?}\n{}", at, describe(&log));
                let levels = reference::levels(log.view(), &at);
                for item in 0..log.len() {
                    prop_assert_eq!(r.books.level(item), levels.get(&item).copied().unwrap_or(0), "level of {} at {:?}\n{}", item, at, describe(&log));
                }
                let ids = reference::identities(log.view(), &at);
                let want: Vec<_> = ids.iter().enumerate().filter_map(|(pos, id)| Some((pos, *id, *levels.get(id)?))).collect();
                prop_assert_eq!(r.marks(), want, "marks at {:?}\n{}", at, describe(&log));
            }
        }
    }
}

//! Undo read from the history (#121): it carries on after a document is
//! closed and opened, and across one person's devices, the same on each.

// These read the document after each edit, not what the edit reports.
#![allow(unused_must_use)]

use currens::text::{Action, Doc, MapId, Value};
use proptest::prelude::*;

mod common;
use common::{all, edit, sync, text, texts};

#[test]
fn undo_carries_on_after_opening() {
    let mut d = Doc::new_for("ana@1", "ana");
    d.content_mut().insert(0, "one");
    d.content_mut().insert(3, " two");
    d.content_mut().insert(7, " three");
    d.undo().unwrap();
    let mut file = Vec::new();
    d.save(&mut file);
    // Another session: another writer, the same person.
    let mut d = Doc::open_for("ana@2", "ana", &file).unwrap();
    d.redo().unwrap();
    assert_eq!(text(&d), "one two three");
    d.undo().unwrap();
    d.undo().unwrap();
    assert_eq!(text(&d), "one");
    // Someone else's undo takes back nothing of hers.
    let mut file = Vec::new();
    d.save(&mut file);
    let mut b = Doc::open_for("bo@1", "bo", &file).unwrap();
    assert!(b.undo().is_none());
    assert!(b.redo().is_none());
    b.content_mut().insert(0, "> ");
    b.undo().unwrap();
    assert!(b.undo().is_none());
    assert_eq!(text(&b), "one");
}

#[test]
fn a_label_is_kept_in_the_file() {
    let mut d = Doc::new_for("ana@1", "ana");
    d.set_label(Some("p1"));
    d.set(MapId::ROOT, "x", Value::Int(1));
    d.set_label(Some("p2"));
    d.set(MapId::ROOT, "y", Value::Int(2));
    let mut file = Vec::new();
    d.save(&mut file);
    let mut d = Doc::open_for("ana@2", "ana", &file).unwrap();
    assert!(d.can_undo_in("p1") && d.can_undo_in("p2") && !d.can_undo_in("p3"));
    d.undo_in("p1").unwrap();
    assert!(d.get(MapId::ROOT, "x").is_none() && d.get(MapId::ROOT, "y").is_some());
    // An undo of everything passes over what p1's undo took back, and p1's
    // redo is still there.
    d.undo().unwrap();
    assert!(d.get(MapId::ROOT, "y").is_none());
    assert!(d.undo().is_none());
    assert!(d.can_redo_in("p1") && d.can_redo_in("p2"));
    d.redo_in("p1").unwrap();
    assert!(d.get(MapId::ROOT, "x").is_some() && d.get(MapId::ROOT, "y").is_none());
}

/// Both of one person's devices undo the same step while apart: together
/// again, one redo brings it back.
#[test]
fn a_step_undone_twice_apart_is_redone_once() {
    let mut a = Doc::new_for("ana@phone", "ana");
    a.content_mut().insert(0, "one");
    a.content_mut().insert(3, " two");
    a.set(MapId::ROOT, "k", Value::Int(1));
    let mut b = Doc::new_for("ana@laptop", "ana");
    sync(&mut a, &mut b);
    for d in [&mut a, &mut b] {
        d.undo().unwrap();
        d.undo().unwrap();
        assert_eq!(text(d), "one");
    }
    sync(&mut a, &mut b);
    assert_eq!(text(&a), "one");
    a.redo().unwrap();
    assert_eq!(text(&a), "one two");
    a.redo().unwrap();
    assert!(a.get(MapId::ROOT, "k").is_some());
    assert!(a.redo().is_none());
    sync(&mut a, &mut b);
    assert_eq!(all(&a), all(&b));
    b.undo().unwrap();
    b.undo().unwrap();
    assert_eq!(text(&b), "one");
    assert!(b.get(MapId::ROOT, "k").is_none());
}

/// One device undoes a step; the other, not knowing, undoes it and redoes
/// it. The redo reversed only the undo it knew of, so together the step is
/// still undone, and can still be redone.
#[test]
fn a_redo_reverses_only_the_undo_it_knew_of() {
    let mut a = Doc::new_for("ana@phone", "ana");
    a.content_mut().insert(0, "one");
    a.content_mut().insert(3, " two");
    let mut b = Doc::new_for("ana@laptop", "ana");
    sync(&mut a, &mut b);
    a.undo().unwrap();
    b.undo().unwrap();
    b.redo().unwrap();
    sync(&mut a, &mut b);
    assert_eq!((text(&a), text(&b)), ("one".into(), "one".into()));
    for d in [&mut a, &mut b] {
        d.redo().unwrap();
        assert_eq!(text(d), "one two");
        assert!(d.redo().is_none());
    }
    sync(&mut a, &mut b);
    assert_eq!((text(&a), text(&b)), ("one two".into(), "one two".into()));
}

/// An undo that finds nothing left to change is in the history, and the
/// next one goes on past it, here and after opening.
#[test]
fn an_undo_that_changes_nothing_is_still_one() {
    let mut a = Doc::new("a");
    let mut b = Doc::new("b");
    a.set(MapId::ROOT, "k", Value::Int(1));
    a.set(MapId::ROOT, "k", Value::Int(2));
    sync(&mut a, &mut b);
    b.set(MapId::ROOT, "k", Value::Int(3));
    sync(&mut a, &mut b);
    let before = all(&a);
    let made = a.undo().unwrap();
    assert!(made.send.is_some());
    assert_eq!(all(&a), before);
    assert!(!a.has_content());
    let mut file = Vec::new();
    a.save(&mut file);
    let mut again = Doc::open("a", &file).unwrap();
    assert!(!again.has_content());
    again.undo().unwrap();
    assert!(again.undo().is_none());
    again.redo().unwrap();
    again.redo().unwrap();
    assert!(again.redo().is_none());
    assert_eq!(all(&again), before);
}

// ---- Against a document that's never closed ----

#[derive(Clone, Debug)]
enum Act {
    /// Edits, made as one step, with a label or none.
    Step(usize, Option<u8>, Vec<(u8, usize, usize, i64)>),
    Undo(usize, Option<u8>),
    Redo(usize, Option<u8>),
    /// Closes the document and opens it again, as a new writer.
    Reopen(usize),
    Sync(usize, usize),
}

fn act() -> impl Strategy<Value = Act> {
    let one = (0u8..18, any::<usize>(), any::<usize>(), 0i64..5);
    let label = prop_oneof![3 => Just(None), 1 => (0u8..2).prop_map(Some)];
    let w = 0usize..3;
    prop_oneof![
        5 => (w.clone(), label.clone(), prop::collection::vec(one, 1..4)).prop_map(|(w, l, e)| Act::Step(w, l, e)),
        4 => (w.clone(), label.clone()).prop_map(|(w, l)| Act::Undo(w, l)),
        3 => (w.clone(), label).prop_map(|(w, l)| Act::Redo(w, l)),
        1 => w.clone().prop_map(Act::Reopen),
        2 => (w.clone(), w).prop_map(|(a, b)| Act::Sync(a, b)),
    ]
}

/// A document with a list, a tree and a text of its own, by nobody who
/// undoes.
fn start() -> Vec<u8> {
    let mut d = Doc::new("setup");
    d.content_mut().insert(0, "some words\nto start");
    d.set_list(MapId::ROOT, "list").unwrap();
    d.set_tree(MapId::ROOT, "tree").unwrap();
    d.set_text(MapId::ROOT, "side").unwrap();
    let mut file = Vec::new();
    d.save(&mut file);
    file
}

const LABELS: [&str; 2] = ["one", "two"];

fn step(d: &mut Doc, label: Option<u8>, name: &str, edits: &[(u8, usize, usize, i64)]) -> bool {
    d.set_label(label.map(|l| LABELS[l as usize]));
    let before = d.history().len();
    d.begin_group_named(Action::new(name));
    for &(what, x, y, z) in edits {
        edit(d, what, x, y, z);
    }
    d.end_group();
    d.history().len() > before
}

fn undo(d: &mut Doc, label: Option<u8>) -> bool {
    match label {
        Some(l) => d.undo_in(LABELS[l as usize]).is_some(),
        None => d.undo().is_some(),
    }
}

fn redo(d: &mut Doc, label: Option<u8>) -> bool {
    match label {
        Some(l) => d.redo_in(LABELS[l as usize]).is_some(),
        None => d.redo().is_some(),
    }
}

/// What undo and redo should hold for one person with one device, as two
/// plain stacks: each step's name and label. A redo's step takes the place
/// of the one it brought back.
#[derive(Default)]
struct Stacks {
    undo: Vec<(String, Option<u8>)>,
    redo: Vec<(String, Option<u8>)>,
}

impl Stacks {
    fn take(from: &mut Vec<(String, Option<u8>)>, label: Option<u8>) -> Option<(String, Option<u8>)> {
        let at = from.iter().rposition(|s| label.is_none() || s.1 == label)?;
        Some(from.remove(at))
    }
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 150, ..ProptestConfig::default() })]

    /// Three people. In one world nobody ever closes the document; in the
    /// other each opens it again and again, as a new writer each time.
    /// Every edit, undo and redo does the same in both, and what's undone
    /// is what two plain stacks say.
    #[test]
    fn a_document_opened_again_undoes_as_one_never_closed(acts in prop::collection::vec(act(), 1..50)) {
        let file = start();
        let people = ["ana", "bo", "cy"];
        let open = |p: usize, n: usize| Doc::open_for(&format!("{}@{n:03}", people[p]), people[p], &file).unwrap();
        let mut kept: Vec<Doc> = (0..3).map(|p| open(p, 0)).collect();
        let mut again: Vec<Doc> = (0..3).map(|p| open(p, 0)).collect();
        let mut stacks: Vec<Stacks> = (0..3).map(|_| Stacks::default()).collect();
        // Undo without a label crosses labels: the plain stacks can't say
        // what redo holds then, only that the two worlds agree.
        for (n, a) in acts.into_iter().enumerate() {
            match a {
                Act::Step(p, label, edits) => {
                    let name = format!("s{n}");
                    let made = step(&mut kept[p], label, &name, &edits);
                    prop_assert_eq!(step(&mut again[p], label, &name, &edits), made);
                    if made {
                        stacks[p].undo.push((name, label));
                        stacks[p].redo.clear();
                    }
                }
                Act::Undo(p, label) => {
                    let of = Stacks::take(&mut stacks[p].undo, label);
                    prop_assert_eq!(undo(&mut kept[p], label), of.is_some(), "undo {:?}", label);
                    prop_assert_eq!(undo(&mut again[p], label), of.is_some(), "undo {:?}, opened again", label);
                    stacks[p].redo.extend(of);
                }
                Act::Redo(p, label) => {
                    let did = redo(&mut kept[p], label);
                    prop_assert_eq!(redo(&mut again[p], label), did, "redo {:?}", label);
                    if did && let Some(of) = Stacks::take(&mut stacks[p].redo, label) {
                        stacks[p].undo.push(of);
                    } else if did {
                        // Redone under a label after a step under another.
                        stacks[p].undo.push((String::new(), label));
                    }
                }
                Act::Reopen(p) => {
                    let mut file = Vec::new();
                    again[p].save(&mut file);
                    again[p] = Doc::open_for(&format!("{}@{:03}", people[p], n + 1), people[p], &file).unwrap();
                }
                Act::Sync(a, b) if a != b => {
                    for world in [&mut kept, &mut again] {
                        let (one, two) = world.split_at_mut(a.max(b));
                        sync(&mut one[a.min(b)], &mut two[0]);
                    }
                }
                Act::Sync(..) => {}
            }
            for p in 0..3 {
                prop_assert_eq!(all(&kept[p]), all(&again[p]), "{} after act {}", people[p], n);
            }
        }
    }

    /// One person alone: everything undone is the start again, and
    /// everything redone is where they were, a file between each.
    #[test]
    fn undoing_and_redoing_everything_comes_back(acts in prop::collection::vec(act(), 1..30)) {
        let file = start();
        let mut d = Doc::open_for("ana@0", "ana", &file).unwrap();
        let begun = all(&d);
        for (n, a) in acts.into_iter().enumerate() {
            match a {
                Act::Step(_, label, edits) => drop(step(&mut d, label, &format!("s{n}"), &edits)),
                Act::Undo(..) => drop(undo(&mut d, None)),
                Act::Redo(..) => drop(redo(&mut d, None)),
                _ => {}
            }
        }
        let mut seen = vec![all(&d)];
        let again = |d: &mut Doc, n: usize| {
            let mut file = Vec::new();
            d.save(&mut file);
            *d = Doc::open_for(&format!("ana@{n}"), "ana", &file).unwrap();
        };
        while d.undo().is_some() {
            seen.push(all(&d));
            again(&mut d, seen.len());
        }
        prop_assert_eq!(&seen[seen.len() - 1], &begun);
        for n in (0..seen.len() - 1).rev() {
            prop_assert!(d.redo().is_some());
            prop_assert_eq!(&all(&d), &seen[n]);
            again(&mut d, 1000 + n);
        }
    }

    /// One person on two devices, and someone else. Together again, both
    /// devices undo and redo the same steps, to the same document, all the
    /// way back and forward again.
    #[test]
    fn one_persons_devices_undo_alike(acts in prop::collection::vec(act(), 1..40)) {
        let file = start();
        let who = [("ana@phone", "ana"), ("ana@tablet", "ana"), ("bo@laptop", "bo")];
        let mut ds: Vec<Doc> = who.iter().map(|(w, u)| Doc::open_for(w, u, &file).unwrap()).collect();
        for (n, a) in acts.into_iter().enumerate() {
            match a {
                Act::Step(p, label, edits) => drop(step(&mut ds[p], label, &format!("s{n}"), &edits)),
                Act::Undo(p, label) => drop(undo(&mut ds[p], label)),
                Act::Redo(p, label) => drop(redo(&mut ds[p], label)),
                Act::Reopen(p) => {
                    let mut file = Vec::new();
                    ds[p].save(&mut file);
                    ds[p] = Doc::open_for(&format!("{}.{n}", who[p].0), who[p].1, &file).unwrap();
                }
                Act::Sync(a, b) if a != b => {
                    let (one, two) = ds.split_at_mut(a.max(b));
                    sync(&mut one[a.min(b)], &mut two[0]);
                }
                Act::Sync(..) => {}
            }
        }
        for (a, b) in [(0, 1), (1, 2), (0, 1), (0, 2)] {
            let (one, two) = ds.split_at_mut(b);
            sync(&mut one[a], &mut two[0]);
        }
        let mut bo = ds.pop().unwrap();
        let (mut a, mut b) = (ds.remove(0), ds.remove(0));
        prop_assert_eq!(all(&a), all(&b));
        prop_assert_eq!(all(&a), all(&bo));
        // Each on its own first, not knowing of the other's.
        let mut file = Vec::new();
        a.save(&mut file);
        let mut c = Doc::open_for("ana@new", "ana", &file).unwrap();
        prop_assert_eq!(a.undo_action(), b.undo_action());
        prop_assert_eq!(a.redo_action(), b.redo_action());
        // Lists and trees can come back in another order, the same
        // everywhere, if both devices moved things at once.
        let start = texts(&a);
        let mut undone = 0;
        loop {
            prop_assert_eq!(a.undo_action(), c.undo_action());
            let did = a.undo().is_some();
            prop_assert_eq!(b.undo().is_some(), did);
            prop_assert_eq!(c.undo().is_some(), did);
            prop_assert_eq!(all(&a), all(&b));
            prop_assert_eq!(all(&a), all(&c));
            if !did {
                break;
            }
            undone += 1;
        }
        for _ in 0..undone {
            prop_assert!(a.redo().is_some() && b.redo().is_some());
        }
        prop_assert_eq!(all(&a), all(&b));
        prop_assert_eq!(texts(&a), start);
        // All three undid it all; b redid it too. Together, still one.
        sync(&mut a, &mut c);
        sync(&mut a, &mut b);
        sync(&mut a, &mut bo);
        sync(&mut a, &mut c);
        prop_assert_eq!(all(&a), all(&b));
        prop_assert_eq!(all(&a), all(&c));
        prop_assert_eq!(all(&a), all(&bo));
        prop_assert_eq!(a.undo_action(), b.undo_action());
        prop_assert_eq!(a.redo_action(), c.redo_action());
    }
}

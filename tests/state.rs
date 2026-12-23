//! A document as it stands (#121): opened from its state it's the document
//! its whole history makes, and read with no history it shows the same.

#![allow(unused_must_use)]

use currens::chunk::{self, Holds, Span, label, labels};
use currens::text::{Doc, Held, ListId, MapId, Parent, TreeId, Value};
use currens::{Name, OpenedDoc, Shown, Snapshot};
use proptest::prelude::*;

mod common;
use common::{all, edit, side, sync, text};

type Acts = Vec<(bool, u8, usize, usize, i64)>;

fn acts(most: usize) -> impl Strategy<Value = Acts> {
    prop::collection::vec((any::<bool>(), 0u8..21, any::<usize>(), any::<usize>(), 0i64..5), 0..most)
}

fn limit() -> impl Strategy<Value = usize> {
    prop_oneof![Just(chunk::LIMIT), 150usize..800]
}

/// Two people's document, with one of everything.
fn made(acts: &Acts) -> (Doc, Doc) {
    let mut setup = Doc::new("setup");
    setup.set_id(b"a book");
    setup.set_list(MapId::ROOT, "list").unwrap();
    setup.set_tree(MapId::ROOT, "tree").unwrap();
    setup.set_text(MapId::ROOT, "side").unwrap();
    let mut a = Doc::new_for("ana@phone", "ana");
    let mut b = Doc::new_for("bo@desk", "bo");
    sync(&mut setup, &mut a);
    sync(&mut setup, &mut b);
    more(&mut a, &mut b, acts);
    (a, b)
}

fn more(a: &mut Doc, b: &mut Doc, acts: &Acts) {
    for (n, &(who, what, x, y, z)) in acts.iter().enumerate() {
        one(if who { a } else { b }, what, x, y, z);
        if n % 7 == 6 {
            sync(a, b);
        }
    }
    sync(a, b);
}

fn one(d: &mut Doc, what: u8, x: usize, y: usize, z: i64) {
    match what {
        18 => drop(d.undo()),
        19 => drop(d.redo()),
        20 => {
            // A mark in the side text, or its character's deletion.
            let t = side(d).unwrap();
            let len = d.text(t).unwrap().len();
            let mut t = d.text_mut(t).unwrap();
            if len == 0 || y.is_multiple_of(3) {
                t.insert(x % (len + 1), "a\nb");
            } else if y.is_multiple_of(2) {
                t.mark(x % len, 1);
            } else {
                t.delete(x % len..(x % len + 3).min(len));
            }
        }
        _ => edit(d, what, x, y, z),
    }
}

/// Every mark of the content and the side text.
fn marks(d: &Doc) -> String {
    let of = |t: currens::text::TextRef<'_>| t.marks().iter().map(|m| (m.at, m.level)).collect::<Vec<_>>();
    format!("{:?} {:?}", d.content().map(of), side(d).and_then(|t| d.text(t)).map(of))
}

/// What a value is, but for whose it is.
fn held(d: &Doc, h: Held) -> String {
    match h {
        Held::Value(v) => format!("{v:?}"),
        Held::Text(t) => {
            let t = d.text(t).unwrap();
            let marks: Vec<_> = t.marks().iter().map(|m| (m.at, m.level)).collect();
            format!("text {:?} {marks:?}", t.to_string())
        }
        Held::Map(m) => map(d, m),
        Held::List(l) => list(d, l),
        Held::Tree(t) => format!("tree [{}]", under(d, t, Parent::Root)),
    }
}

fn map(d: &Doc, m: MapId) -> String {
    let keys: Vec<_> = d.entries(m).into_iter().map(|(k, h)| format!("{k}: {}", held(d, h))).collect();
    format!("map {keys:?}")
}

fn list(d: &Doc, l: ListId) -> String {
    format!("list {:?}", d.list(l).unwrap().into_iter().map(|(_, h)| held(d, h)).collect::<Vec<_>>())
}

fn under(d: &Doc, t: TreeId, parent: Parent) -> String {
    let kids = d.children(t, parent).unwrap();
    kids.into_iter().map(|n| format!("({} {})", map(d, n), under(d, t, Parent::Node(n)))).collect()
}

/// The same, of a snapshot.
fn shown(s: &Snapshot, v: &Shown) -> String {
    match v {
        Shown::Value(v) => format!("{v:?}"),
        Shown::Text(t) => {
            let t = s.text(t).unwrap();
            format!("text {:?} {:?}", t.text, t.marks)
        }
        Shown::Map(m) => shown_map(s, Some(m)),
        Shown::List(l) => format!("list {:?}", s.list(l).unwrap().iter().map(|(_, v)| shown(s, v)).collect::<Vec<_>>()),
        Shown::Tree(t) => format!("tree [{}]", shown_under(s, t, None)),
        Shown::Edit(n) => format!("{n:?}"),
    }
}

fn shown_map(s: &Snapshot, m: Option<&Name>) -> String {
    let keys: Vec<_> = s.map(m).map(|(k, v)| format!("{k}: {}", shown(s, v))).collect();
    format!("map {keys:?}")
}

fn shown_under(s: &Snapshot, t: &Name, parent: Option<&Name>) -> String {
    let kids = s.tree(t).unwrap().iter().filter(|(_, p)| p.as_ref() == parent);
    kids.map(|(n, _)| format!("({} {})", shown_map(s, Some(n)), shown_under(s, t, Some(n)))).collect()
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 200, ..ProptestConfig::default() })]

    /// Read with no history, everything in the document is there as the
    /// document has it.
    #[test]
    fn a_snapshot_shows_the_document(acts in acts(50), limit in limit()) {
        let (mut a, _) = made(&acts);
        a.set_chunk_limit(limit);
        let state = a.state();
        for c in &state {
            prop_assert!(limit < 400 || c.len() <= limit, "{} bytes, of {limit}", c.len());
            prop_assert_eq!(label(c).unwrap().0.holds, Holds::State);
        }
        let snap = Snapshot::read(&state.concat()).unwrap().expect("a whole state");
        prop_assert_eq!(&snap.document, b"a book");
        prop_assert_eq!(&snap.edits, &label(&a.hello()).unwrap().0.edits);
        prop_assert_eq!(shown_map(&snap, None), map(&a, MapId::ROOT));
        prop_assert_eq!(snap.content().is_some(), a.has_content());
        prop_assert_eq!(snap.content().map_or("", |t| &t.text), text(&a));
        prop_assert_eq!(Doc::saved_content(&state.concat()), Some(text(&a)));
        // In any order, it's the same.
        let back: Vec<u8> = state.iter().rev().flatten().copied().collect();
        prop_assert_eq!(Snapshot::read(&back).unwrap(), Some(snap));
    }

    /// Opened from its state and edits after it, a document is the one
    /// that was never closed, and goes on as it does.
    #[test]
    fn opened_from_a_state(before in acts(30), after in acts(15), then in acts(15), limit in limit()) {
        let (mut a, mut b) = made(&before);
        a.set_chunk_limit(limit);
        let mut file = Vec::new();
        a.save(&mut file);
        more(&mut a, &mut b, &after);
        file.extend(a.append(false));
        let OpenedDoc { doc: mut back, good, damaged, refused } = Doc::open_to_append("ana@phone", &file).unwrap();
        prop_assert_eq!((good, damaged, refused), (file.len(), false, 0));
        prop_assert_eq!(all(&back), all(&a));
        prop_assert!(back.needs().is_empty());
        // As from its history alone.
        let plain = Doc::open("x", &a.since(&[]).unwrap().concat()).unwrap();
        prop_assert_eq!(all(&plain), all(&a));
        for (_, what, x, y, z) in then {
            one(&mut a, what, x, y, z);
            one(&mut back, what, x, y, z);
            prop_assert_eq!(all(&back), all(&a), "after {}", what);
        }
    }

    /// The marks of deleted characters are in a state too: they're back when
    /// an undo brings the characters back.
    #[test]
    fn a_state_has_every_mark(acts in acts(50), limit in limit()) {
        let (mut a, _) = made(&acts);
        a.set_chunk_limit(limit);
        let mut file = Vec::new();
        a.save(&mut file);
        let back = Doc::open_to_append("ana@phone", &file).unwrap();
        prop_assert_eq!(back.refused, 0);
        let mut back = back.doc;
        prop_assert_eq!(marks(&back), marks(&a));
        for _ in 0..acts.len() {
            drop(a.undo());
            drop(back.undo());
            prop_assert_eq!(marks(&back), marks(&a));
        }
    }
}

/// A state with none of its edits is no document to edit yet: opened, it
/// needs them, and given them, it's the document.
#[test]
fn a_state_with_no_edits_asks_for_them() {
    let mut a = Doc::new("craig");
    a.content_mut().insert(0, "hello");
    let state = a.state().concat();
    assert_eq!(Doc::saved_content(&state).as_deref(), Some("hello"));
    let mut b = Doc::open("me", &state).unwrap();
    assert!(!b.has_content());
    assert_eq!(b.needs(), [Span::new("craig", 0..5)]);
    b.receive(&a.since(&[]).unwrap().concat()).unwrap();
    assert!(b.needs().is_empty());
    assert_eq!(text(&b), "hello");
    // Taken in by a document already open, it asks the same.
    let mut c = Doc::new("c");
    c.receive(&state).unwrap();
    assert_eq!(c.needs(), [Span::new("craig", 0..5)]);
}

/// A snapshot is only read if it's what opening would show.
#[test]
fn a_state_behind_the_edits_isnt_shown() {
    let mut a = Doc::new("a");
    a.content_mut().insert(0, "one");
    let mut file = Vec::new();
    a.save(&mut file);
    let first = file.len();
    a.content_mut().insert(3, "two");
    file.extend(a.append(false));
    assert_eq!(Doc::saved_content(&file), None);
    file.extend(a.append(true));
    assert_eq!(Doc::saved_content(&file).as_deref(), Some("onetwo"));
    // Two states: the later one is the one.
    assert_eq!(Doc::saved_content(&file[..first]).as_deref(), Some("one"));
    let last = file.len() - 1;
    assert_eq!(Doc::saved_content(&file[..last]), None);
    file[last] ^= 1;
    assert_eq!(Doc::saved_content(&file), None);
    assert_eq!(text(&Doc::open("b", &file).unwrap()), "onetwo");
    // Nor if what's damaged is an edit after it.
    let mut file = Vec::new();
    a.save(&mut file);
    a.content_mut().insert(0, "zero");
    file.extend(a.append(false));
    let last = file.len() - 1;
    file[last] ^= 1;
    assert_eq!(Doc::saved_content(&file), None);
    // A document that never had content has none to show, but is read.
    let mut m = Doc::new("m");
    m.set(MapId::ROOT, "k", Value::Int(1));
    let snap = Snapshot::read(&m.state().concat()).unwrap().unwrap();
    assert!(snap.content().is_none());
    assert_eq!(snap.get(None, "k"), Some(&Shown::Value(Value::Int(1))));
}

/// Edits held for what they follow are stored too, once, and still held
/// when the document's opened again.
#[test]
fn what_is_held_is_stored() {
    let mut a = Doc::new("craig");
    let first = a.content_mut().insert(0, "one ").unwrap().send.unwrap();
    let second = a.content_mut().insert(4, "two").unwrap().send.unwrap();
    let mut b = Doc::new("me");
    b.content_mut().insert(0, "mine ");
    b.receive(&second).unwrap();
    let mut file = b.append(false);
    assert_eq!(labels(&file).count(), 2);
    assert!(b.append(false).is_empty());
    let mut b = Doc::open("me@2", &file).unwrap();
    assert_eq!(b.unmerged(), [Span::new("craig", 4..7)]);
    assert_eq!(b.needs(), [Span::new("craig", 0..4)]);
    assert!(b.append(false).is_empty());
    b.receive(&first).unwrap();
    let whole = text(&b);
    file.extend(b.append(false));
    assert_eq!(text(&Doc::open("x", &file).unwrap()), whole);
    // Stored somewhere new, all of it goes.
    let mut c = Doc::new("c");
    c.receive(&second).unwrap();
    c.append(false);
    let mut anew = Vec::new();
    c.save(&mut anew);
    assert_eq!(Doc::open("x", &anew).unwrap().unmerged(), [Span::new("craig", 4..7)]);
}

/// A step stored half made, and ended after: the end is stored too.
#[test]
fn a_step_that_ends_after_a_save() {
    let mut a = Doc::new("a");
    a.begin_group();
    a.set(MapId::ROOT, "x", Value::Int(1));
    a.set(MapId::ROOT, "y", Value::Int(1));
    let mut file = a.append(true);
    a.end_group();
    let end = a.append(false);
    assert!(!end.is_empty());
    file.extend(end);
    let mut back = Doc::open("a", &file).unwrap();
    back.undo().unwrap();
    assert!(back.get(MapId::ROOT, "x").is_none() && back.get(MapId::ROOT, "y").is_none());
    assert!(back.undo().is_none());
}

/// So many writers that their names alone are more than a chunk.
#[test]
fn more_writers_than_a_chunk_can_name() {
    let mut a = Doc::new("a");
    for n in 0..300 {
        let mut w = Doc::new(&format!("a writer with a long name, number {n}"));
        w.receive(&a.since(&[]).unwrap().concat()).unwrap();
        let sent = w.set(MapId::ROOT, "k", Value::Int(n)).unwrap().send.unwrap();
        a.receive(&sent).unwrap();
    }
    a.set_chunk_limit(4000);
    let mut stored = a.since(&[]).unwrap();
    stored.extend(a.state());
    let hello = a.hello();
    assert!(labels(&hello).count() > 1);
    assert!(stored.iter().map(Vec::len).chain(labels(&hello).map(|l| l.1.len())).all(|n| n <= 4000));
    assert_eq!(Snapshot::read(&stored.concat()).unwrap().unwrap().get(None, "k"), Some(&Shown::Value(Value::Int(299))));
    let mut b = Doc::new("b");
    b.set(MapId::ROOT, "mine", Value::Int(0));
    // A part at a time, the whole hello is answered once.
    let parts: Vec<_> = labels(&hello).map(|l| l.1.to_vec()).collect();
    let replies: Vec<_> = parts.iter().map(|p| b.receive(p).unwrap().reply.len()).collect();
    assert!(replies[..parts.len() - 1].iter().all(|&n| n == 0) && replies[parts.len() - 1] > 0);
    sync(&mut a, &mut b);
    assert_eq!(all(&a), all(&b));
    assert!(a.since(&b.hello()).unwrap().is_empty());
    assert_eq!(Doc::open("x", &stored.concat()).unwrap().get(MapId::ROOT, "k"), a.get(MapId::ROOT, "k"));
}

/// A state in many stretches says a deleted character's mark once.
#[test]
fn a_long_text_keeps_its_hidden_marks() {
    let mut a = Doc::new("a");
    let long: String = (0..5000).map(|i| char::from(b'a' + (i * i % 23) as u8)).collect();
    a.content_mut().insert(0, &long);
    a.content_mut().mark(10, 1);
    a.content_mut().mark(4000, 2);
    a.content_mut().delete(10..11);
    a.set_chunk_limit(400);
    assert!(a.state().len() > 3);
    let mut file = Vec::new();
    a.save(&mut file);
    let OpenedDoc { doc: mut back, refused, .. } = Doc::open_to_append("a", &file).unwrap();
    assert_eq!(refused, 0);
    assert_eq!(marks(&back), "Some([(3999, 2)]) None");
    back.undo().unwrap();
    assert_eq!(marks(&back), "Some([(10, 1), (4000, 2)]) None");
}

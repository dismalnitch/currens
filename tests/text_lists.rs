//! Lists (#82) on `Text`: values in order, each item shown once however
//! it's moved, and reported in `Changes`.

use currens::text::{Changes, Held, ListId, MapId, Text, TextError, Value};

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

fn ints(t: &Text, l: ListId) -> Vec<i64> {
    t.list(l)
        .unwrap()
        .into_iter()
        .map(|(_, v)| match v {
            Held::Value(Value::Int(n)) => n,
            other => panic!("{other:?}"),
        })
        .collect()
}

fn list_of(t: &Text, key: &str) -> ListId {
    match t.get(MapId::ROOT, key) {
        Some(Held::List(l)) => l,
        other => panic!("{key} holds {other:?}"),
    }
}

fn vals(ns: &[i64]) -> Vec<Value> {
    ns.iter().map(|&n| Value::Int(n)).collect()
}

#[test]
fn a_list_edits_and_says_so() {
    let mut a = Text::new("a");
    let mut b = Text::new("b");
    let (l, made) = a.set_list(MapId::ROOT, "papers").unwrap();
    assert_eq!(made.maps, [(MapId::ROOT, vec!["papers".to_string()])]);
    assert!(
        made.lists.is_empty(),
        "a new list is empty: nothing in it changed"
    );
    let _ = send(&made, &mut b);
    let theirs = list_of(&b, "papers");

    let made = a.list_insert(l, 0, vals(&[1, 2, 3])).unwrap();
    assert_eq!(made.lists, [l]);
    let got = send(&made, &mut b);
    assert_eq!(got.lists, [theirs]);
    assert_eq!(ints(&b, theirs), [1, 2, 3]);

    let made = a.list_move(l, 0, 2).unwrap();
    assert_eq!(made.lists, [l]);
    let _ = send(&made, &mut b);
    assert_eq!(ints(&a, l), [2, 3, 1]);
    assert_eq!(ints(&b, theirs), [2, 3, 1]);

    let made = a.list_remove(l, 1).unwrap();
    let _ = send(&made, &mut b);
    assert_eq!(ints(&b, theirs), [2, 1]);
}

#[test]
fn an_item_keeps_its_id_through_moves() {
    let mut a = Text::new("a");
    let (l, _) = a.set_list(MapId::ROOT, "l").unwrap();
    let _ = a.list_insert(l, 0, vals(&[1, 2, 3])).unwrap();
    let first = a.list(l).unwrap()[0].0;
    let _ = a.list_move(l, 0, 2).unwrap();
    let _ = a.list_move(l, 2, 1).unwrap();
    assert_eq!(a.list(l).unwrap()[1].0, first);
}

#[test]
fn concurrent_moves_show_an_item_once_and_undo_wins() {
    let mut a = Text::new("a");
    let mut b = Text::new("b");
    let (l, _) = a.set_list(MapId::ROOT, "l").unwrap();
    let _ = a.list_insert(l, 0, vals(&[1, 2, 3])).unwrap();
    talk(&mut a, &mut b);
    let theirs = list_of(&b, "l");
    let _ = a.list_move(l, 0, 2).unwrap();
    let _ = b.list_move(theirs, 0, 1).unwrap();
    let _ = b.list_move(theirs, 1, 2).unwrap();
    talk(&mut a, &mut b);
    assert_eq!(ints(&a, l), ints(&b, theirs));
    assert_eq!(ints(&a, l).iter().filter(|&&n| n == 1).count(), 1);
    // An undo of the move that lost puts the item back where it was
    // before it, as any undo does (decided 2026-11-30), over b's moves.
    let _ = a.undo().unwrap();
    assert_eq!(ints(&a, l), [1, 2, 3]);
    talk(&mut a, &mut b);
    assert_eq!(ints(&a, l), [1, 2, 3]);
    assert_eq!(ints(&b, theirs), [1, 2, 3]);
}

/// Scenario 1 (2026-11-30): I cut and paste an item, and lose the paste
/// to someone moving it at once. Undo puts it back where I cut it from;
/// redo puts it where it showed before the undo.
#[test]
fn undo_of_a_paste_that_lost_puts_it_back() {
    let mut a = Text::new("a");
    let mut b = Text::new("b");
    let (l, _) = a.set_list(MapId::ROOT, "l").unwrap();
    let _ = a.list_insert(l, 0, vals(&[1, 2, 3, 4])).unwrap();
    talk(&mut a, &mut b);
    let theirs = list_of(&b, "l");
    // At once: a moves 2 to the end; b moves it to the front, later.
    let _ = a.list_move(l, 1, 3).unwrap();
    let _ = b.list_move(theirs, 1, 0).unwrap();
    let _ = b.list_move(theirs, 0, 0).unwrap();
    talk(&mut a, &mut b);
    let lost = ints(&a, l);
    assert_eq!(lost, ints(&b, theirs));
    let _ = a.undo().unwrap();
    talk(&mut a, &mut b);
    assert_eq!(ints(&a, l), [1, 2, 3, 4]);
    assert_eq!(ints(&b, theirs), [1, 2, 3, 4]);
    let _ = a.redo().unwrap();
    talk(&mut a, &mut b);
    assert_eq!(ints(&a, l), lost);
    assert_eq!(ints(&b, theirs), lost);
}

/// Scenario 2 (2026-11-30): I cut an item someone else moved at once, so
/// it stayed where they put it. Undo puts it back where it was before my
/// cut.
#[test]
fn undo_of_a_cut_that_lost_puts_it_back() {
    let mut a = Text::new("a");
    let mut b = Text::new("b");
    let (l, _) = a.set_list(MapId::ROOT, "l").unwrap();
    let _ = a.list_insert(l, 0, vals(&[1, 2, 3])).unwrap();
    talk(&mut a, &mut b);
    let theirs = list_of(&b, "l");
    let _ = a.list_remove(l, 0).unwrap();
    let _ = b.list_move(theirs, 0, 2).unwrap();
    talk(&mut a, &mut b);
    // The move won: 1 is where b put it.
    assert_eq!(ints(&a, l), [2, 3, 1]);
    let _ = a.undo().unwrap();
    talk(&mut a, &mut b);
    assert_eq!(ints(&a, l), [1, 2, 3]);
    assert_eq!(ints(&b, theirs), [1, 2, 3]);
}

#[test]
fn undo_of_a_move_wins_over_a_move_made_since() {
    let mut a = Text::new("a");
    let mut b = Text::new("b");
    let (l, _) = a.set_list(MapId::ROOT, "l").unwrap();
    let _ = a.list_insert(l, 0, vals(&[1, 2, 3])).unwrap();
    let _ = a.list_move(l, 0, 2).unwrap();
    talk(&mut a, &mut b);
    let theirs = list_of(&b, "l");
    let _ = b.list_move(theirs, 2, 0).unwrap();
    talk(&mut a, &mut b);
    let undone = a.undo().unwrap();
    assert_eq!(undone.lists, [l]);
    talk(&mut a, &mut b);
    assert_eq!(ints(&a, l), [1, 2, 3]);
    assert_eq!(ints(&b, theirs), [1, 2, 3]);
}

#[test]
fn ink_strokes_as_bytes_survive_a_file() {
    let mut a = Text::new("a");
    let (ink, _) = a.set_list(MapId::ROOT, "ink").unwrap();
    let strokes = vec![Value::Bytes(vec![1, 2, 3]), Value::Bytes(vec![4])];
    let _ = a.list_insert(ink, 0, strokes.clone()).unwrap();
    let mut file = Vec::new();
    a.save(&mut file);
    let b = Text::open("b", &file).unwrap();
    let back: Vec<Held> = b
        .list(list_of(&b, "ink"))
        .unwrap()
        .into_iter()
        .map(|(_, v)| v)
        .collect();
    let strokes: Vec<Held> = strokes.into_iter().map(Held::Value).collect();
    assert_eq!(back, strokes);
}

#[test]
fn list_refusals() {
    let mut a = Text::new("a");
    let mut b = Text::new("b");
    let (l, _) = a.set_list(MapId::ROOT, "l").unwrap();
    let _ = a.list_insert(l, 0, vals(&[1])).unwrap();
    assert_eq!(
        a.list_insert(l, 3, vals(&[2])),
        Err(TextError::IndexOutOfBounds { index: 3, len: 1 })
    );
    assert_eq!(
        a.list_remove(l, 1),
        Err(TextError::IndexOutOfBounds { index: 1, len: 1 })
    );
    assert_eq!(
        a.list_move(l, 0, 1),
        Err(TextError::IndexOutOfBounds { index: 1, len: 0 })
    );
    assert_eq!(
        a.list_insert(l, 0, vec![Value::Ref(0)]),
        Err(TextError::NotAPlainValue)
    );
    assert_eq!(
        b.list_insert(l, 0, vals(&[1])),
        Err(TextError::NoSuchList(l))
    );
    assert_eq!(b.list(l), None);
    assert_eq!(ints(&a, l), [1]);
}

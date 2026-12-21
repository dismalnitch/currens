//! Things pinned to the text (#6): a set of them in a list, each pinned to
//! a span, added, removed and restored as events in the one log, and undone
//! in the same history as typing.

use currens::text::{Action, Changes, Held, ListId, MapId, Doc, TextError, Value};
use proptest::prelude::*;

fn send(made: &Changes, to: &mut Doc) -> Changes {
    to.receive(made.send.as_ref().expect("something to send"))
        .unwrap()
        .changes
}

fn talk(a: &mut Doc, b: &mut Doc) {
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

fn ink(t: &Doc) -> ListId {
    match t.get(MapId::ROOT, "ink") {
        Some(Held::List(l)) => l,
        other => panic!("ink holds {other:?}"),
    }
}

/// A stroke's number, its own field.
fn n(t: &Doc, pin: MapId) -> i64 {
    match t.get(pin, "n") {
        Some(Held::Value(Value::Int(n))) => n,
        other => panic!("n holds {other:?}"),
    }
}

/// The strokes in the ink, in order: each one's number, and the text it's
/// pinned to (`None`: hidden).
fn strokes(t: &Doc) -> Vec<(i64, Option<String>)> {
    let s = t.content().unwrap().to_string();
    t.content().unwrap().pins(ink(t))
        .unwrap()
        .into_iter()
        .map(|p| (n(t, p.id), p.span.map(|r| s[r].to_string())))
        .collect()
}

fn shown(n: i64, s: &str) -> (i64, Option<String>) {
    (n, Some(s.to_string()))
}

fn stroke(t: &mut Doc, span: std::ops::Range<usize>, k: i64) -> (MapId, Changes) {
    let set = ink(t);
    t.content_mut().pin(
        set,
        span,
        vec![
            ("n", Value::Int(k)),
            ("points", Value::Bytes(vec![1, 2, 3])),
        ],
    )
    .unwrap()
}

/// A replica with "one two three\n" and an ink set, and another level
/// with it.
fn two() -> (Doc, Doc) {
    let mut a = Doc::new("a");
    let mut b = Doc::new("b");
    let _ = a.content_mut().insert(0, "one two three\n").unwrap();
    let _ = a.set_list(MapId::ROOT, "ink").unwrap();
    talk(&mut a, &mut b);
    (a, b)
}

#[test]
fn a_pin_follows_its_text_and_keeps_its_fields() {
    let (mut a, _) = two();
    let (pin, made) = stroke(&mut a, 4..7, 1);
    assert_eq!(made.lists, [ink(&a)]);
    assert_eq!(strokes(&a), [shown(1, "two")]);
    assert_eq!(a.content().unwrap().pin_span(pin), Some(4..7));
    assert_eq!(
        a.get(pin, "points"),
        Some(Held::Value(Value::Bytes(vec![1, 2, 3])))
    );
    let _ = a.content_mut().insert(0, "zero ").unwrap();
    let _ = a.content_mut().delete(5..9).unwrap();
    let _ = a.content_mut().insert(7, "!").unwrap();
    assert_eq!(a.content().unwrap().to_string(), "zero tw!o three\n");
    assert_eq!(strokes(&a), [shown(1, "tw!o")]);
}

#[test]
fn bad_pins_are_refused() {
    let (mut a, _) = two();
    let set = ink(&a);
    assert_eq!(a.content_mut().pin(set, 3..3, vec![]), Err(TextError::EmptySpan));
    assert!(matches!(
        a.content_mut().pin(set, 3..99, vec![]),
        Err(TextError::RangeOutOfBounds { .. })
    ));
    assert_eq!(
        a.content_mut().pin(set, 0..3, vec![("start", Value::Int(0))]),
        Err(TextError::ReservedKey("start".to_string()))
    );
    assert_eq!(
        a.content_mut().pin(set, 0..3, vec![("x", Value::Ref(0))]),
        Err(TextError::NotAPlainValue)
    );
    let (node, _) = a.add_map(set, 0).unwrap();
    assert_eq!(a.unpin(node), Err(TextError::NotAPin(node)));
    assert_eq!(a.unpin(MapId::ROOT), Err(TextError::NotAPin(MapId::ROOT)));
    assert!(
        a.content().unwrap().pins(set).unwrap().is_empty(),
        "a node with no ends isn't a pin"
    );
}

#[test]
fn a_pin_hides_with_its_text_and_comes_back_with_an_undo() {
    let (mut a, _) = two();
    let _ = stroke(&mut a, 4..7, 1);
    let _ = a.content_mut().delete(0..14).unwrap();
    assert_eq!(strokes(&a), [(1, None)]);
    let _ = a.undo().unwrap();
    assert_eq!(strokes(&a), [shown(1, "two")]);
}

#[test]
fn a_delete_elsewhere_hides_it_and_its_undo_brings_it_back() {
    let (mut a, mut b) = two();
    let made = stroke(&mut a, 4..13, 1).1;
    let _ = send(&made, &mut b);
    assert_eq!(strokes(&b), [shown(1, "two three")]);
    let made = b.content_mut().delete(0..14).unwrap();
    let _ = send(&made, &mut a);
    assert_eq!(strokes(&a), [(1, None)]);
    let made = b.undo().unwrap();
    let _ = send(&made, &mut a);
    assert_eq!(strokes(&a), [shown(1, "two three")]);
    assert_eq!(strokes(&b), [shown(1, "two three")]);
}

#[test]
fn a_part_deleted_span_hides_until_its_end_comes_back() {
    let (mut a, _) = two();
    let _ = stroke(&mut a, 4..13, 1);
    let _ = a.content_mut().delete(8..13).unwrap();
    assert_eq!(strokes(&a), [(1, None)], "its last character went");
    let _ = a.content_mut().delete(3..4).unwrap();
    let _ = a.undo().unwrap();
    let _ = a.undo().unwrap();
    assert_eq!(strokes(&a), [shown(1, "two three")]);
}

#[test]
fn add_remove_and_restore_across_two_replicas() {
    let (mut a, mut b) = two();
    let (mine, made) = stroke(&mut a, 0..3, 1);
    let _ = send(&made, &mut b);
    let theirs = b.content().unwrap().pins(ink(&b)).unwrap()[0].id;
    assert_eq!(n(&b, theirs), 1);

    let made = b.unpin(theirs).unwrap();
    assert_eq!(made.lists, [ink(&b)]);
    assert!(strokes(&b).is_empty());
    let got = send(&made, &mut a);
    assert_eq!(got.lists, [ink(&a)]);
    assert!(strokes(&a).is_empty());
    assert_eq!(a.content().unwrap().pin_span(mine), None);

    // b's undo restores it: the same stroke, as itself.
    let made = b.undo().unwrap();
    let _ = send(&made, &mut a);
    assert_eq!(a.content().unwrap().pins(ink(&a)).unwrap()[0].id, mine);
    assert_eq!(b.content().unwrap().pins(ink(&b)).unwrap()[0].id, theirs);
    assert_eq!(strokes(&a), [shown(1, "one")]);
    assert_eq!(strokes(&b), [shown(1, "one")]);

    // Its redo removes it again.
    let made = b.redo().unwrap();
    let _ = send(&made, &mut a);
    assert!(strokes(&a).is_empty());
}

/// Two writers remove a stroke at once, and one undoes theirs: it comes
/// back, as itself, as an undone list remove does (#95: an undo puts back
/// what its step took out, over a remove made at once). The other's undo
/// then changes nothing: it shows once.
#[test]
fn an_undone_remove_brings_a_pin_back_over_one_made_at_once() {
    let (mut a, mut b) = two();
    let made = stroke(&mut a, 0..3, 1).1;
    let _ = send(&made, &mut b);
    let pa = a.content().unwrap().pins(ink(&a)).unwrap()[0].id;
    let pb = b.content().unwrap().pins(ink(&b)).unwrap()[0].id;
    // Both remove it at once.
    let ra = a.unpin(pa).unwrap();
    let rb = b.unpin(pb).unwrap();
    let _ = send(&ra, &mut b);
    let _ = send(&rb, &mut a);
    assert!(strokes(&a).is_empty() && strokes(&b).is_empty());
    let made = a.undo().unwrap();
    let _ = send(&made, &mut b);
    assert_eq!(strokes(&a), [shown(1, "one")]);
    assert_eq!(strokes(&b), [shown(1, "one")]);
    assert_eq!(a.content().unwrap().pins(ink(&a)).unwrap()[0].id, pa, "as itself");
    assert_eq!(b.content().unwrap().pins(ink(&b)).unwrap()[0].id, pb);
    let made = b.undo().unwrap();
    let _ = send(&made, &mut a);
    assert_eq!(strokes(&a), [shown(1, "one")]);
    assert_eq!(strokes(&b), [shown(1, "one")]);
}

/// Calamus Ink 3 (dismalnitch/calamus#37): type, draw, type, then undo
/// three times removes them in reverse order, and redo brings them back,
/// the stroke as itself. Another replica sees the same.
#[test]
fn typing_and_strokes_undo_in_one_history() {
    let mut a = Doc::new("a");
    let mut b = Doc::new("b");
    // b made the document: a's history starts with typing.
    let _ = b.set_list(MapId::ROOT, "ink").unwrap();
    talk(&mut a, &mut b);
    let set = ink(&a);
    let mut sent = Vec::new();

    sent.push(a.content_mut().insert(0, "Hello").unwrap());
    // Pen down to pen up: one step, named.
    a.begin_group_named(Action::new("ink.stroke").text("Draw"));
    let (pin, made) = a.content_mut().pin(set, 0..5, vec![("n", Value::Int(1))]).unwrap();
    sent.push(made);
    sent.push(a.end_group());
    sent.push(a.content_mut().insert(5, " world").unwrap());
    for made in &sent {
        if made.send.is_some() {
            let _ = send(made, &mut b);
        }
    }
    let look = |a: &Doc, b: &Doc, text: &str, ink: &[(i64, Option<String>)]| {
        for t in [a, b] {
            assert_eq!(t.content().unwrap().to_string(), text);
            assert_eq!(strokes(t), ink);
        }
    };
    look(&a, &b, "Hello world", &[shown(1, "Hello")]);

    let made = a.undo().unwrap();
    let _ = send(&made, &mut b);
    look(&a, &b, "Hello", &[shown(1, "Hello")]);
    assert_eq!(
        a.undo_action(),
        Some(Action::new("ink.stroke").text("Draw"))
    );
    let made = a.undo().unwrap();
    assert_eq!(made.lists, [set]);
    let _ = send(&made, &mut b);
    look(&a, &b, "Hello", &[]);
    let made = a.undo().unwrap();
    let _ = send(&made, &mut b);
    look(&a, &b, "", &[]);
    assert!(a.undo().is_none());

    let made = a.redo().unwrap();
    let _ = send(&made, &mut b);
    look(&a, &b, "Hello", &[]);
    assert_eq!(
        a.redo_action(),
        Some(Action::new("ink.stroke").text("Draw"))
    );
    let made = a.redo().unwrap();
    let _ = send(&made, &mut b);
    look(&a, &b, "Hello", &[shown(1, "Hello")]);
    assert_eq!(a.content().unwrap().pins(set).unwrap()[0].id, pin, "back as itself");
    let made = a.redo().unwrap();
    let _ = send(&made, &mut b);
    look(&a, &b, "Hello world", &[shown(1, "Hello")]);
    assert!(a.redo().is_none());
}

#[test]
fn a_pin_goes_with_moved_text_and_stays_off_a_paste() {
    let (mut a, mut b) = two();
    let made = stroke(&mut a, 4..7, 1).1;
    let _ = send(&made, &mut b);
    // Moving "two " to the end takes the stroke with it.
    let made = a.content_mut().move_text(4..8, 13).unwrap();
    let _ = send(&made, &mut b);
    assert_eq!(a.content().unwrap().to_string(), "one threetwo \n");
    for t in [&a, &b] {
        assert_eq!(t.content().unwrap().pins(ink(t)).unwrap()[0].span, Some(9..12));
    }
    // A copy pasted elsewhere carries no stroke: it stays on the original.
    let _ = a.content_mut().insert(0, "two ").unwrap();
    assert_eq!(strokes(&a), [shown(1, "two")]);
    assert_eq!(a.content().unwrap().pins(ink(&a)).unwrap()[0].span, Some(13..16));
}

#[test]
fn a_pin_can_be_pinned_elsewhere_and_that_undone() {
    let (mut a, mut b) = two();
    let (pin, made) = stroke(&mut a, 4..7, 1);
    let _ = send(&made, &mut b);
    let made = a.content_mut().repin(pin, 8..13).unwrap();
    let _ = send(&made, &mut b);
    assert_eq!(strokes(&a), [shown(1, "three")]);
    assert_eq!(strokes(&b), [shown(1, "three")]);
    let made = a.undo().unwrap();
    let _ = send(&made, &mut b);
    assert_eq!(strokes(&b), [shown(1, "two")]);
    assert_eq!(
        a.content_mut().repin(MapId::ROOT, 0..1),
        Err(TextError::NotAPin(MapId::ROOT))
    );
}

#[test]
fn pins_come_back_from_a_file_and_follow_moves_there() {
    let (mut a, _) = two();
    let _ = stroke(&mut a, 4..7, 1);
    let _ = stroke(&mut a, 0..14, 2);
    let mut file = Vec::new();
    a.save(&mut file);
    let mut back = Doc::open("a@later", &file).unwrap();
    assert_eq!(
        strokes(&back),
        [shown(1, "two"), shown(2, "one two three\n")]
    );
    let _ = back.content_mut().move_text(4..8, 0).unwrap();
    assert_eq!(back.content().unwrap().to_string(), "two one three\n");
    assert_eq!(back.content().unwrap().pins(ink(&back)).unwrap()[0].span, Some(0..3));
    // And once more with edits saved after the first save.
    back.save(&mut file);
    let again = Doc::open("a@again", &file).unwrap();
    assert_eq!(strokes(&again)[0], shown(1, "two"));
}

// Replicas that pin, unpin, type, delete, undo and redo, talking now and
// then, end up with the same strokes on the same text.

#[derive(Clone, Debug)]
enum Act {
    Type(usize, usize, String),
    Delete(usize, usize, usize),
    Pin(usize, usize, usize),
    Unpin(usize, usize),
    Undo(usize),
    Redo(usize),
    Talk(usize, usize),
}

fn act() -> impl Strategy<Value = Act> {
    prop_oneof![
        (0..3usize, any::<usize>(), "[a-c\n]{1,4}").prop_map(|(r, at, s)| Act::Type(r, at, s)),
        (0..3usize, any::<usize>(), 1..4usize).prop_map(|(r, at, n)| Act::Delete(r, at, n)),
        (0..3usize, any::<usize>(), 1..5usize).prop_map(|(r, at, n)| Act::Pin(r, at, n)),
        (0..3usize, any::<usize>()).prop_map(|(r, k)| Act::Unpin(r, k)),
        (0..3usize).prop_map(Act::Undo),
        (0..3usize).prop_map(Act::Redo),
        (0..3usize, 0..3usize).prop_map(|(x, y)| Act::Talk(x, y)),
    ]
}

/// The char boundary at or before `at`.
fn boundary(s: &str, at: usize) -> usize {
    (0..=at.min(s.len()))
        .rev()
        .find(|&i| s.is_char_boundary(i))
        .unwrap()
}

fn run(acts: Vec<Act>) {
    // Made by a writer of its own, so no undo here takes the ink away.
    let mut setup = Doc::new("setup");
    let _ = setup.content_mut().insert(0, "abc\n").unwrap();
    let _ = setup.set_list(MapId::ROOT, "ink").unwrap();
    let mut rs: Vec<Doc> = ["x", "y", "z"].iter().map(|w| Doc::new(w)).collect();
    for r in &mut rs {
        talk(&mut setup, r);
    }
    let mut next = 0;
    for act in acts {
        match act {
            Act::Type(r, at, s) => {
                let t = &mut rs[r];
                let at = boundary(&t.content().unwrap().to_string(), at % (t.content().unwrap().len() + 1));
                let _ = t.content_mut().insert(at, &s).unwrap();
            }
            Act::Delete(r, at, n) => {
                let t = &mut rs[r];
                if t.content().unwrap().is_empty() {
                    continue;
                }
                let start = at % t.content().unwrap().len();
                let end = (start + n).min(t.content().unwrap().len());
                let _ = t.content_mut().delete(start..end).unwrap();
            }
            Act::Pin(r, at, n) => {
                let t = &mut rs[r];
                if t.content().unwrap().is_empty() {
                    continue;
                }
                let start = at % t.content().unwrap().len();
                let end = (start + n).min(t.content().unwrap().len());
                next += 1;
                let set = ink(t);
                let _ = t
                    .content_mut().pin(set, start..end, vec![("n", Value::Int(next))])
                    .unwrap();
            }
            Act::Unpin(r, k) => {
                let t = &mut rs[r];
                let pins = t.content().unwrap().pins(ink(t)).unwrap();
                if pins.is_empty() {
                    continue;
                }
                let _ = t.unpin(pins[k % pins.len()].id).unwrap();
            }
            Act::Undo(r) => {
                let _ = rs[r].undo();
            }
            Act::Redo(r) => {
                let _ = rs[r].redo();
            }
            Act::Talk(x, y) if x != y => {
                let (lo, hi) = (x.min(y), x.max(y));
                let (left, right) = rs.split_at_mut(hi);
                talk(&mut left[lo], &mut right[0]);
            }
            Act::Talk(..) => {}
        }
    }
    for _ in 0..2 {
        for (x, y) in [(0, 1), (1, 2), (0, 2)] {
            let (left, right) = rs.split_at_mut(y);
            talk(&mut left[x], &mut right[0]);
        }
    }
    let want = (rs[0].content().unwrap().to_string(), strokes(&rs[0]));
    for t in &rs[1..] {
        assert_eq!((t.content().unwrap().to_string(), strokes(t)), want);
    }
    // A reload sees the same.
    let mut file = Vec::new();
    rs[0].save(&mut file);
    let back = Doc::open("w", &file).unwrap();
    assert_eq!((back.content().unwrap().to_string(), strokes(&back)), want);
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 100, ..ProptestConfig::default() })]

    #[test]
    fn pins_converge(acts in prop::collection::vec(act(), 1..40)) {
        run(acts);
    }
}

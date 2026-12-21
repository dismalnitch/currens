//! Maps (#70) on `Text`: the latest write wins, the writes it beat are
//! reported, and undo puts back what a key held.

use currens::text::{Also, Changes, Held, MapId, Text, Value};
use proptest::prelude::*;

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

fn int(n: i64) -> Option<Held> {
    Some(Held::Value(Value::Int(n)))
}

#[test]
fn the_latest_write_wins_and_the_one_it_beat_is_reported() {
    let mut a = Text::new("ana");
    let mut b = Text::new("kat");
    let _ = a.set(MapId::ROOT, "goal", Value::Int(1)).unwrap();
    let _ = b.set(MapId::ROOT, "goal", Value::Int(2)).unwrap();
    talk(&mut a, &mut b);
    let (wa, wb) = (
        a.written(MapId::ROOT, "goal").unwrap(),
        b.written(MapId::ROOT, "goal").unwrap(),
    );
    assert_eq!(wa, wb, "the same on both");
    assert_eq!(wa.also.len(), 1);
    let (winner, loser) = if wa.writer == "ana" { (1, 2) } else { (2, 1) };
    assert_eq!(wa.value, int(winner));
    assert_eq!(wa.also[0].value, int(loser));
    assert_ne!(wa.also[0].writer, wa.writer);
}

#[test]
fn a_write_made_after_seeing_another_replaces_it() {
    let mut a = Text::new("ana");
    let mut b = Text::new("kat");
    let _ = a.set(MapId::ROOT, "goal", Value::Int(1)).unwrap();
    talk(&mut a, &mut b);
    let _ = b.set(MapId::ROOT, "goal", Value::Int(2)).unwrap();
    talk(&mut a, &mut b);
    let w = a.written(MapId::ROOT, "goal").unwrap();
    assert_eq!(
        (w.value, w.writer.as_str(), w.also),
        (int(2), "kat", vec![])
    );
    assert_eq!(a.written(MapId::ROOT, "never"), None);
}

#[test]
fn a_removal_and_a_text_can_lose_too() {
    let mut a = Text::new("ana");
    let mut b = Text::new("kat");
    let _ = a.set(MapId::ROOT, "k", Value::Int(1)).unwrap();
    talk(&mut a, &mut b);
    let _ = a.remove(MapId::ROOT, "k").unwrap();
    let (note, _) = b.set_text(MapId::ROOT, "k").unwrap();
    let _ = b.insert_into(note, 0, "kat's").unwrap();
    talk(&mut a, &mut b);
    let w = b.written(MapId::ROOT, "k").unwrap();
    assert_eq!(w.also.len(), 1);
    if w.writer == "kat" {
        assert_eq!(w.value, Some(Held::Text(note)));
        assert_eq!(
            w.also[0],
            Also {
                writer: "ana".into(),
                value: None
            }
        );
    } else {
        assert_eq!(w.value, None);
        // The text that lost keeps its text, under its id.
        assert_eq!(w.also[0].value, Some(Held::Text(note)));
        assert_eq!(b.text_of(note).unwrap().to_string(), "kat's");
    }
}

#[test]
fn undo_puts_back_what_a_key_held() {
    let mut a = Text::new("ana");
    let mut b = Text::new("kat");
    let (meta, _) = a.set_map(MapId::ROOT, "meta").unwrap();
    let _ = a.set(meta, "title", Value::Str("Draft".into())).unwrap();
    let _ = a.set(meta, "title", Value::Str("Final".into())).unwrap();
    talk(&mut a, &mut b);
    let _ = a.undo().unwrap();
    assert_eq!(
        a.get(meta, "title"),
        Some(Held::Value(Value::Str("Draft".into())))
    );
    let _ = a.undo().unwrap();
    assert_eq!(a.get(meta, "title"), None);
    let _ = a.redo().unwrap();
    talk(&mut a, &mut b);
    let Some(Held::Map(theirs)) = b.get(MapId::ROOT, "meta") else {
        panic!("a map")
    };
    assert_eq!(
        b.get(theirs, "title"),
        Some(Held::Value(Value::Str("Draft".into())))
    );
    // Someone else's write since stays: the undo's isn't the latest.
    let _ = a.set(meta, "title", Value::Str("Mine".into())).unwrap();
    talk(&mut a, &mut b);
    let _ = b.set(theirs, "title", Value::Str("Kat's".into())).unwrap();
    talk(&mut a, &mut b);
    let _ = a.undo().unwrap();
    assert_eq!(
        a.get(meta, "title"),
        Some(Held::Value(Value::Str("Kat's".into())))
    );
}

// Three writers on a few keys over a bad network, at volume (#70's done
// when): every replica ends with the same maps, the same winner of every
// key and the same writes it beat; and undo, made straight after a set,
// puts back what the key held.

#[derive(Clone, Debug)]
enum Act {
    Set(usize, usize, u8, u8),
    Remove(usize, usize, u8),
    SetThenUndo(usize, usize, u8, u8),
    Undo(usize),
    Redo(usize),
    Group(usize),
    Deliver(usize, bool),
    Drop(usize),
    Hello(usize, usize),
}

fn act() -> impl Strategy<Value = Act> {
    let w = 0..3usize;
    prop_oneof![
        8 => (w.clone(), any::<usize>(), 0..4u8, any::<u8>()).prop_map(|(w, m, k, v)| Act::Set(w, m, k, v)),
        2 => (w.clone(), any::<usize>(), 0..4u8).prop_map(|(w, m, k)| Act::Remove(w, m, k)),
        2 => (w.clone(), any::<usize>(), 0..4u8, any::<u8>()).prop_map(|(w, m, k, v)| Act::SetThenUndo(w, m, k, v)),
        1 => w.clone().prop_map(Act::Undo),
        1 => w.clone().prop_map(Act::Redo),
        1 => w.clone().prop_map(Act::Group),
        8 => (any::<usize>(), any::<bool>()).prop_map(|(i, twice)| Act::Deliver(i, twice)),
        1 => any::<usize>().prop_map(Act::Drop),
        1 => (w.clone(), w).prop_map(|(a, b)| Act::Hello(a, b)),
    ]
}

const KEYS: [&str; 4] = ["title", "kind", "goal", "body"];

/// The maps the document reaches, from the root map.
fn maps(t: &Text) -> Vec<MapId> {
    let mut out = vec![MapId::ROOT];
    let mut i = 0;
    while i < out.len() {
        for (_, h) in t.entries(out[i]) {
            if let Held::Map(m) = h
                && !out.contains(&m)
            {
                out.push(m);
            }
        }
        i += 1;
    }
    out
}

/// Every key's write, its writer and what it beat, by key paths: the same
/// on every replica that has seen the same, though ids differ.
fn render(t: &Text) -> String {
    fn held(t: &Text, h: &Option<Held>, depth: usize, out: &mut String) {
        match h {
            None => out.push_str("none"),
            Some(Held::Value(v)) => out.push_str(&format!("{v:?}")),
            Some(Held::Text(id)) => {
                out.push_str(&format!("{:?}", t.text_of(*id).unwrap().to_string()))
            }
            Some(Held::Map(m)) => map(t, *m, depth + 1, out),
            Some(Held::List(l)) => out.push_str(&format!("{:?}", t.list(*l).unwrap().len())),
            Some(Held::Tree(tr)) => out.push_str(&format!("tree {:?}", t.children(*tr, currens::text::Parent::Root).unwrap().len())),
        }
    }
    fn map(t: &Text, m: MapId, depth: usize, out: &mut String) {
        assert!(depth < 20, "a map inside itself");
        out.push('{');
        for k in KEYS {
            let Some(w) = t.written(m, k) else { continue };
            out.push_str(&format!("{k}:{}=", w.writer));
            held(t, &w.value, depth, out);
            for a in &w.also {
                out.push_str(&format!(" also {}=", a.writer));
                held(t, &a.value, depth, out);
            }
            out.push(',');
        }
        out.push('}');
    }
    let mut out = String::new();
    map(t, MapId::ROOT, 0, &mut out);
    out
}

fn wire_out(wire: &mut Vec<(usize, usize, Vec<u8>)>, w: usize, c: &Changes) {
    if let Some(m) = &c.send {
        for to in (0..3).filter(|&x| x != w) {
            wire.push((to, w, m.clone()));
        }
    }
}

fn set(t: &mut Text, map: MapId, key: &str, v: u8) -> Changes {
    match v % 8 {
        0 => t.set_text(map, key).unwrap().1,
        1 => t.set_map(map, key).unwrap().1,
        2 => t.set(map, key, Value::Null).unwrap(),
        n => t.set(map, key, Value::Int(n as i64)).unwrap(),
    }
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 200, ..ProptestConfig::default() })]

    #[test]
    fn maps_converge_over_a_bad_network(acts in prop::collection::vec(act(), 1..150)) {
        let mut ts: Vec<Text> = ["ana", "kat", "bo"].iter().map(|w| Text::new(w)).collect();
        let mut wire: Vec<(usize, usize, Vec<u8>)> = Vec::new();
        for a in acts {
            match a {
                Act::Set(w, m, k, v) => {
                    let ms = maps(&ts[w]);
                    let c = set(&mut ts[w], ms[m % ms.len()], KEYS[k as usize], v);
                    wire_out(&mut wire, w, &c);
                }
                Act::Remove(w, m, k) => {
                    let ms = maps(&ts[w]);
                    let c = ts[w].remove(ms[m % ms.len()], KEYS[k as usize]).unwrap();
                    wire_out(&mut wire, w, &c);
                }
                Act::SetThenUndo(w, m, k, v) => {
                    let t = &mut ts[w];
                    if t.in_group() { continue; }
                    let ms = maps(t);
                    let (map, key) = (ms[m % ms.len()], KEYS[k as usize]);
                    let before = t.get(map, key);
                    let c = set(t, map, key, v);
                    if c.is_empty() {
                        // The value it held already: no step to undo.
                        prop_assert_eq!(t.get(map, key), before);
                        continue;
                    }
                    wire_out(&mut wire, w, &c);
                    let c = t.undo().expect("the set to undo");
                    prop_assert_eq!(t.get(map, key), before);
                    wire_out(&mut wire, w, &c);
                }
                Act::Undo(w) | Act::Redo(w) => {
                    let t = &mut ts[w];
                    if t.in_group() { continue; }
                    let c = if matches!(a, Act::Undo(_)) { t.undo() } else { t.redo() };
                    if let Some(c) = c {
                        wire_out(&mut wire, w, &c);
                    }
                }
                Act::Group(w) => {
                    if ts[w].in_group() {
                        let c = ts[w].end_group();
                        wire_out(&mut wire, w, &c);
                    } else {
                        ts[w].begin_group();
                    }
                }
                Act::Deliver(i, twice) => {
                    if wire.is_empty() { continue; }
                    let i = i % wire.len();
                    let (to, from, m) = if twice { wire[i].clone() } else { wire.remove(i) };
                    let got = ts[to].receive(&m).unwrap();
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
                        wire.push((b, a, ts[a].hello()));
                    }
                }
            }
        }
        for (w, t) in ts.iter_mut().enumerate() {
            while t.in_group() {
                let c = t.end_group();
                wire_out(&mut wire, w, &c);
            }
        }
        for _ in 0..3 {
            for (a, t) in ts.iter().enumerate() {
                for b in (0..3).filter(|&b| b != a) {
                    wire.push((b, a, t.hello()));
                }
            }
            // In the order sent (see changes.rs).
            let mut n = 0;
            while !wire.is_empty() {
                n += 1;
                prop_assert!(n < 100_000, "sync never settles");
                let (to, from, m) = wire.remove(0);
                let got = ts[to].receive(&m).unwrap();
                wire.extend(got.reply.into_iter().map(|m| (from, to, m)));
            }
        }
        prop_assert_eq!(render(&ts[0]), render(&ts[1]));
        prop_assert_eq!(render(&ts[0]), render(&ts[2]));
    }
}

/// Setting the value a key already holds writes nothing: no change, no
/// step, so undo takes back the step before it (#103, ledger #5).
#[test]
fn setting_the_same_value_is_no_step() {
    let mut t = Text::new("a");
    assert!(!t.set(MapId::ROOT, "k", Value::Int(1)).unwrap().is_empty());
    assert!(!t.set(MapId::ROOT, "k", Value::Int(2)).unwrap().is_empty());
    assert!(t.set(MapId::ROOT, "k", Value::Int(2)).unwrap().is_empty());
    assert!(t.undo().is_some());
    assert_eq!(t.get(MapId::ROOT, "k"), Some(Held::Value(Value::Int(1))));
}

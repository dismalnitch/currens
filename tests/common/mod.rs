//! A document with one of everything, edited at random and compared.

#![allow(dead_code)]
// These read the document after each edit, not what the edit reports.
#![allow(unused_must_use)]

use currens::{Accountant, OpLog, Start, chunk};
use currens::text::{Direction, Doc, Held, Kind, ListId, MapId, Parent, TextId, TreeId, Value};

pub fn text(d: &Doc) -> String {
    d.content().map_or_else(String::new, |c| c.to_string())
}

pub fn list(d: &Doc) -> Option<ListId> {
    match d.get(MapId::ROOT, "list") {
        Some(Held::List(l)) => Some(l),
        _ => None,
    }
}

pub fn tree(d: &Doc) -> Option<TreeId> {
    match d.get(MapId::ROOT, "tree") {
        Some(Held::Tree(t)) => Some(t),
        _ => None,
    }
}

pub fn side(d: &Doc) -> Option<TextId> {
    match d.get(MapId::ROOT, "side") {
        Some(Held::Text(t)) => Some(t),
        _ => None,
    }
}

/// The nodes under `parent`, depth first, each with how deep it is.
pub fn nodes(d: &Doc, t: TreeId, parent: Parent, deep: usize, out: &mut Vec<(MapId, usize)>) {
    for n in d.children(t, parent).unwrap() {
        out.push((n, deep));
        nodes(d, t, Parent::Node(n), deep + 1, out);
    }
}

pub fn all_nodes(d: &Doc) -> Vec<(MapId, usize)> {
    let mut out = Vec::new();
    if let Some(t) = tree(d) {
        nodes(d, t, Parent::Root, 0, &mut out);
    }
    out
}

/// Everything in a document, but for the ids, which each replica numbers
/// for itself.
pub fn all(d: &Doc) -> String {
    let mut out = format!("{:?}\n", text(d));
    if let Some(c) = d.content() {
        // Only headings that show: where a deleted one was is each
        // replica's own (see `outline.rs`).
        let kinds: Vec<_> = c.sections().iter().filter(|s| s.start == Start::Heading).map(|s| (s.at, s.level)).collect();
        let isolates: Vec<_> = c.isolates().into_iter().map(|i| (i.range, i.direction)).collect();
        out += &format!("{kinds:?} {isolates:?}\n");
    }
    out += &format!("k {:?}\n", d.get(MapId::ROOT, "k"));
    if let Some(l) = list(d) {
        out += &format!("{:?}\n", d.list(l).unwrap().into_iter().map(|(_, v)| v).collect::<Vec<_>>());
    }
    let nodes: Vec<_> = all_nodes(d).into_iter().map(|(n, deep)| (deep, d.get(n, "n"))).collect();
    out += &format!("{nodes:?}\n");
    if let Some(t) = side(d) {
        out += &format!("{:?}\n", d.text(t).unwrap().to_string());
    }
    out
}

/// The texts and the map alone.
pub fn texts(d: &Doc) -> String {
    let all = all(d);
    let lines: Vec<&str> = all.lines().collect();
    [&lines[..3], &lines[5..]].concat().join("\n")
}

pub fn sync(a: &mut Doc, b: &mut Doc) {
    let (mut to_b, mut to_a) = (vec![a.hello()], vec![b.hello()]);
    while !to_a.is_empty() || !to_b.is_empty() {
        for m in std::mem::take(&mut to_b) {
            to_a.extend(b.receive(&m).unwrap().reply);
        }
        for m in std::mem::take(&mut to_a) {
            to_b.extend(a.receive(&m).unwrap().reply);
        }
    }
}

/// One edit, wherever `x`, `y` and `z` land it in the document as it is.
pub fn edit(d: &mut Doc, what: u8, x: usize, y: usize, z: i64) {
    let len = text(d).len();
    let a = x % (len + 1);
    let b = (a + 1 + y % 6).min(len);
    match what {
        0..=2 => drop(d.content_mut().insert(a, &"abc\n"[y % 4..=y % 4])),
        3 if a < b => drop(d.content_mut().delete(a..b)),
        4 if a < b => {
            let to = z as usize % (len + 1);
            if to <= a || to >= b {
                drop(d.content_mut().move_text(a..b, to));
            }
        }
        5 if len > 0 => drop(d.content_mut().set_kind(a.min(len - 1), Kind::of((y % 4) as u8))),
        6 if a < b => drop(d.content_mut().mark_isolate(a..b, Direction::RightToLeft)),
        7 | 8 => drop(d.set(MapId::ROOT, "k", Value::Int(z))),
        9 => drop(d.remove(MapId::ROOT, "k")),
        10..=12 => {
            let l = list(d).unwrap();
            let n = d.list(l).unwrap().len();
            match what {
                10 => drop(d.list_insert(l, x % (n + 1), vec![Value::Int(z), Value::Int(z + 1)])),
                11 if n > 0 => drop(d.list_remove(l, x % n)),
                12 if n > 0 => drop(d.list_move(l, x % n, y % n)),
                _ => {}
            }
        }
        13..=15 => {
            let t = tree(d).unwrap();
            let ns = all_nodes(d);
            let under = if ns.is_empty() || y.is_multiple_of(3) { Parent::Root } else { Parent::Node(ns[y % ns.len()].0) };
            match what {
                13 => {
                    if let Ok((n, _)) = d.create_node(t, under, 0) {
                        drop(d.set(n, "n", Value::Int(z)));
                    }
                }
                14 if !ns.is_empty() => drop(d.move_node(ns[x % ns.len()].0, under, 0)),
                15 if !ns.is_empty() => drop(d.delete_node(ns[x % ns.len()].0)),
                _ => {}
            }
        }
        16 => {
            let t = side(d).unwrap();
            let n = d.text(t).unwrap().len();
            drop(d.text_mut(t).unwrap().insert(x % (n + 1), "s"));
        }
        17 => {
            let t = side(d).unwrap();
            let n = d.text(t).unwrap().len();
            if n > 0 {
                drop(d.text_mut(t).unwrap().delete(x % n..x % n + 1));
            }
        }
        _ => {}
    }
}

/// A log and its main sequence as an app stores them: all its edits, then
/// the document as it stands.
pub fn store(log: &OpLog<char>, doc: &[char], books: &Accountant) -> Vec<u8> {
    let mut out = log.view().chunks_since(&[], None, chunk::LIMIT).concat();
    out.extend(log.view().state_chunks(&[], doc.iter().copied(), books, chunk::LIMIT).concat());
    out
}

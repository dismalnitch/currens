//! Objects set as blocks (#54): an `Embed` paragraph, what it is pinned to
//! its break, its text its caption. Nothing new in the log: a kind, a pin
//! and containers, so it moves, hides, comes back and merges as they do.

use currens::text::{Changes, Held, Kind, ListId, MapId, Doc, Value};

fn send(made: &Changes, to: &mut Doc) -> Changes {
    to.receive(made.send.as_ref().expect("something to send")).unwrap().changes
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

fn list(t: &Doc, map: MapId, key: &str) -> ListId {
    match t.get(map, key) {
        Some(Held::List(l)) => l,
        other => panic!("{key} holds {other:?}"),
    }
}

fn strs(t: &Doc, l: ListId) -> Vec<String> {
    t.list(l)
        .unwrap()
        .into_iter()
        .map(|(_, h)| match h {
            Held::Value(Value::Str(s)) => s,
            other => panic!("{other:?}"),
        })
        .collect()
}

/// "\nIntro\nFigure 1\nAfter": the "Figure 1" paragraph an embed, a table
/// with one row and one column pinned to its break.
fn doc() -> (Doc, MapId) {
    let mut t = Doc::new("a");
    let _ = t.content_mut().insert(0, "\nIntro\nFigure 1\nAfter").unwrap();
    let brk = "\nIntro".len();
    let _ = t.content_mut().set_kind(brk + 1, Kind::Embed).unwrap();
    let (set, _) = t.set_list(MapId::ROOT, "embeds").unwrap();
    let (table, _) = t.content_mut().pin(set, brk..brk + 1, vec![("kind", Value::Str("table".into()))]).unwrap();
    let (rows, _) = t.set_list(table, "rows").unwrap();
    let (cols, _) = t.set_list(table, "columns").unwrap();
    let _ = t.list_insert(rows, 0, vec![Value::Str("r1".into())]).unwrap();
    let _ = t.list_insert(cols, 0, vec![Value::Str("c1".into())]).unwrap();
    (t, table)
}

fn embeds(t: &Doc) -> Vec<(Option<String>, Kind)> {
    let s = t.content().unwrap().to_string();
    let set = list(t, MapId::ROOT, "embeds");
    t.content().unwrap().pins(set)
        .unwrap()
        .into_iter()
        .map(|p| {
            let caption = p.span.clone().map(|r| {
                let rest = &s[r.end..];
                rest[..rest.find('\n').unwrap_or(rest.len())].to_string()
            });
            let kind = p.span.map(|r| t.content().unwrap().kind_at(r.end)).unwrap_or(Kind::Text);
            (caption, kind)
        })
        .collect()
}

#[test]
fn an_embed_is_a_kind_that_reads_back_and_survives_a_file() {
    let (mut t, table) = doc();
    assert_eq!(Kind::of(Kind::Embed.level()), Kind::Embed);
    assert_eq!(embeds(&t), [(Some("Figure 1".into()), Kind::Embed)]);
    let mut file = Vec::new();
    t.save(&mut file);
    let back = Doc::open("b", &file).unwrap();
    assert_eq!(embeds(&back), [(Some("Figure 1".into()), Kind::Embed)]);
    assert_eq!(strs(&back, list(&back, table, "rows")), ["r1"]);
}

#[test]
fn an_embed_goes_with_its_paragraph_when_moved() {
    let (mut t, table) = doc();
    // Move "\nFigure 1" (its break and caption) to the end.
    let at = "\nIntro".len();
    let end = t.content().unwrap().len();
    let _ = t.content_mut().move_text(at..at + "\nFigure 1".len(), end).unwrap();
    assert_eq!(t.content().unwrap().to_string(), "\nIntro\nAfter\nFigure 1");
    assert_eq!(embeds(&t), [(Some("Figure 1".into()), Kind::Embed)]);
    assert_eq!(strs(&t, list(&t, table, "columns")), ["c1"]);
}

#[test]
fn deleting_an_embed_hides_it_and_undo_brings_it_back_with_its_inside() {
    let (mut t, table) = doc();
    let at = "\nIntro".len();
    let _ = t.content_mut().delete(at..at + "\nFigure 1".len()).unwrap();
    assert_eq!(embeds(&t), [(None, Kind::Text)], "hidden with its break");
    // Its inside is edited while hidden (someone else's edit, say).
    let rows = list(&t, table, "rows");
    let _ = t.list_insert(rows, 1, vec![Value::Str("r2".into())]).unwrap();
    // Undo the edit to the inside, then the delete: back as itself.
    let _ = t.undo().unwrap();
    let _ = t.undo().unwrap();
    assert_eq!(t.content().unwrap().to_string(), "\nIntro\nFigure 1\nAfter");
    assert_eq!(embeds(&t), [(Some("Figure 1".into()), Kind::Embed)]);
    assert_eq!(strs(&t, list(&t, table, "rows")), ["r1"]);
}

#[test]
fn a_row_and_a_column_added_at_once_merge_with_no_cell_missing() {
    let (mut a, table) = doc();
    let mut b = Doc::new("b");
    talk(&mut a, &mut b);
    // Ana adds a row while Bo adds a column.
    let made_a = a.list_insert(list(&a, table, "rows"), 1, vec![Value::Str("r2".into())]).unwrap();
    let made_b = b.list_insert(list(&b, table, "columns"), 1, vec![Value::Str("c2".into())]).unwrap();
    let _ = send(&made_a, &mut b);
    let _ = send(&made_b, &mut a);
    for t in [&a, &b] {
        assert_eq!(strs(t, list(t, table, "rows")), ["r1", "r2"]);
        assert_eq!(strs(t, list(t, table, "columns")), ["c1", "c2"]);
    }
    // Every (row, column) is a cell: one keyed by both ids, made when
    // first written, so none is missing however the lists grew.
    let (cells, _) = a.set_map(table, "cells").unwrap();
    let _ = a.set(cells, "r2/c2", Value::Str("cell-text-id".into())).unwrap();
    talk(&mut a, &mut b);
    let cells_b = match b.get(table, "cells") {
        Some(Held::Map(m)) => m,
        other => panic!("{other:?}"),
    };
    assert_eq!(b.get(cells_b, "r2/c2"), Some(Held::Value(Value::Str("cell-text-id".into()))));
}

#[test]
fn an_older_build_keeps_an_embed_it_doesnt_know() {
    // A kind past every known one reads as `Other` and keeps its level,
    // as an older build reads `Embed`.
    let later = Kind::Embed.level() + 1;
    assert_eq!(Kind::of(later), Kind::Other(later));
    assert_eq!(Kind::of(later).level(), later);
}

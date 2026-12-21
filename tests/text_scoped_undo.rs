//! Undo in scopes: one history for each of a writer's scopes (an app's
//! pages), each taking back only its own scope's steps, whatever the
//! writer did since in others.

// These read the document after each edit, not what the edit reports.
#![allow(unused_must_use)]

use currens::text::{Held, ListId, MapId, Text, Value};

fn int(t: &Text, key: &str) -> Option<i64> {
    match t.get(MapId::ROOT, key) {
        Some(Held::Value(Value::Int(n))) => Some(n),
        None => None,
        other => panic!("{key} holds {other:?}"),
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

#[test]
fn undo_in_a_scope_takes_back_only_its_own_steps() {
    let mut t = Text::new("maya");
    t.set_scope(Some("a"));
    t.set(MapId::ROOT, "x", Value::Int(1)).unwrap();
    t.set_scope(Some("b"));
    t.set(MapId::ROOT, "y", Value::Int(2)).unwrap();
    assert!(t.undo_in("a").is_some());
    assert_eq!((int(&t, "x"), int(&t, "y")), (None, Some(2)));
    assert!(!t.can_undo_in("a"));
    assert!(t.can_undo_in("b"));
    assert!(t.undo_in("b").is_some());
    assert_eq!(int(&t, "y"), None);
}

#[test]
fn steps_in_no_scope_are_never_undone_in_one() {
    let mut t = Text::new("maya");
    t.set(MapId::ROOT, "x", Value::Int(1)).unwrap();
    t.set_scope(Some("a"));
    assert!(!t.can_undo_in("a"));
    assert!(t.undo_in("a").is_none());
    assert_eq!(int(&t, "x"), Some(1));
}

#[test]
fn a_new_step_in_a_scope_clears_its_redo_and_only_its() {
    let mut t = Text::new("maya");
    t.set_scope(Some("a"));
    t.set(MapId::ROOT, "x", Value::Int(1)).unwrap();
    t.set_scope(Some("b"));
    t.set(MapId::ROOT, "y", Value::Int(2)).unwrap();
    t.undo_in("a").unwrap();
    t.undo_in("b").unwrap();
    // Editing b clears b's redo; a's stays.
    t.set(MapId::ROOT, "z", Value::Int(3)).unwrap();
    assert!(!t.can_redo_in("b"));
    assert!(t.can_redo_in("a"));
    t.redo_in("a").unwrap();
    assert_eq!((int(&t, "x"), int(&t, "y"), int(&t, "z")), (Some(1), None, Some(3)));
}

#[test]
fn an_undo_and_its_redo_stay_in_their_scope() {
    let mut t = Text::new("maya");
    t.set_scope(Some("a"));
    t.set(MapId::ROOT, "x", Value::Int(1)).unwrap();
    t.set_scope(Some("b"));
    t.undo_in("a").unwrap();
    // The undo is a's step, not b's: b has nothing to undo.
    assert!(!t.can_undo_in("b"));
    t.redo_in("a").unwrap();
    assert!(!t.can_undo_in("b"));
    assert!(t.can_undo_in("a"));
    t.undo_in("a").unwrap();
    assert_eq!(int(&t, "x"), None);
    // Back in b, new steps are b's.
    t.set(MapId::ROOT, "y", Value::Int(2)).unwrap();
    assert!(t.can_undo_in("b"));
}

#[test]
fn a_scope_started_late_holds_only_what_came_after() {
    let mut t = Text::new("maya");
    t.set_scope(Some("a"));
    t.set(MapId::ROOT, "x", Value::Int(1)).unwrap();
    t.start_undo_in("a");
    assert!(!t.can_undo_in("a"));
    t.set(MapId::ROOT, "x", Value::Int(2)).unwrap();
    t.undo_in("a").unwrap();
    assert_eq!(int(&t, "x"), Some(1));
    assert!(t.undo_in("a").is_none());
}

#[test]
fn undo_in_one_scope_keeps_list_items_another_added_since() {
    let mut t = Text::new("maya");
    let (l, _) = t.set_list(MapId::ROOT, "l").unwrap();
    t.set_scope(Some("a"));
    t.list_insert(l, 0, vec![Value::Int(1)]).unwrap();
    t.set_scope(Some("b"));
    t.list_insert(l, 0, vec![Value::Int(2)]).unwrap();
    t.list_insert(l, 2, vec![Value::Int(3)]).unwrap();
    t.undo_in("a").unwrap();
    assert_eq!(ints(&t, l), vec![2, 3]);
    t.redo_in("a").unwrap();
    assert_eq!(ints(&t, l), vec![2, 1, 3]);
}

#[test]
fn a_move_undone_in_its_scope_goes_back_over_another_scopes_move() {
    let mut t = Text::new("maya");
    let (l, _) = t.set_list(MapId::ROOT, "l").unwrap();
    t.list_insert(l, 0, vec![Value::Int(1), Value::Int(2), Value::Int(3)]).unwrap();
    t.set_scope(Some("a"));
    t.list_move(l, 0, 2).unwrap();
    assert_eq!(ints(&t, l), vec![2, 3, 1]);
    t.set_scope(Some("b"));
    t.list_remove(l, 0).unwrap();
    assert_eq!(ints(&t, l), vec![3, 1]);
    t.undo_in("a").unwrap();
    assert_eq!(ints(&t, l), vec![1, 3]);
}

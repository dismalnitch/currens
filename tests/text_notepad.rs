//! Milestone 1's acceptance test (mamre, now currens: "v1 for Postillae"): Postillae's
//! notepads (Ganderworks/postillae#64, `core/postillae-core/src/notepad.rs`),
//! built on currens instead of Loro.
//!
//! The shape: an ordered tree, `notepads`. Each root node is a notepad: its
//! fields (`kind`, `title`, `created_by`, `created_at`, `trashed`), and a
//! list of ink strokes, each bytes. The nodes under a notepad are its
//! columns, left to right, each with a text `body`. Notepads and columns
//! are trashed, never deleted.
//!
//! Here a node is a map made in a list (#71): a notepad's columns are the
//! nodes in its `columns` list. Two people adding columns and ink at once
//! both keep theirs, and their edits to one column's text merge.

use currens::text::{Action, Held, ListId, MapId, Doc, TextId, Value};

/// Postillae's `Workspace`, as far as notepads go, over a `Text`.
struct Workspace {
    t: Doc,
    me: String,
    clock: i64,
}

impl Workspace {
    /// A new workspace: its notepads' root list, made once, here. `me` is
    /// this device's writer, for user `user` (#84).
    fn create(me: &str, user: &str) -> Self {
        let mut t = Doc::new_for(me, user);
        let _ = t.set_list(MapId::ROOT, "notepads").unwrap();
        Workspace {
            t,
            me: me.into(),
            clock: 0,
        }
    }

    /// Another device's copy of a workspace, from its file.
    fn open(me: &str, user: &str, file: &[u8]) -> Self {
        Workspace {
            t: Doc::open_for(me, user, file).unwrap(),
            me: me.into(),
            clock: 0,
        }
    }

    fn now(&mut self) -> i64 {
        self.clock += 1;
        self.clock
    }

    fn list(&self, map: MapId, key: &str) -> ListId {
        match self.t.get(map, key) {
            Some(Held::List(l)) => l,
            other => panic!("{key} holds {other:?}"),
        }
    }

    fn str(&self, map: MapId, key: &str) -> String {
        match self.t.get(map, key) {
            Some(Held::Value(Value::Str(s))) => s,
            _ => String::new(),
        }
    }

    fn flag(&self, map: MapId, key: &str) -> bool {
        matches!(self.t.get(map, key), Some(Held::Value(Value::Bool(true))))
    }

    fn notepads_tree(&self) -> ListId {
        self.list(MapId::ROOT, "notepads")
    }

    /// The nodes in `list` of kind `kind`, not trashed, in order.
    fn nodes(&self, list: ListId, kind: &str) -> Vec<MapId> {
        self.t
            .list(list)
            .unwrap()
            .into_iter()
            .filter_map(|(_, h)| match h {
                Held::Map(m) if self.str(m, "kind") == kind && !self.flag(m, "trashed") => Some(m),
                _ => None,
            })
            .collect()
    }

    /// A new notepad with one empty column: one step.
    fn add_notepad(&mut self, title: &str) -> MapId {
        let tree = self.notepads_tree();
        let at = self.t.list(tree).unwrap().len();
        let now = self.now();
        self.t.begin_group_named(Action::new("notepad.add"));
        let (node, _) = self.t.add_map(tree, at).unwrap();
        let _ = self
            .t
            .set(node, "kind", Value::Str("notepad".into()))
            .unwrap();
        let _ = self.t.set(node, "title", Value::Str(title.into())).unwrap();
        let _ = self
            .t
            .set(node, "created_by", Value::Str(self.me.clone()))
            .unwrap();
        let _ = self.t.set(node, "created_at", Value::Int(now)).unwrap();
        let _ = self.t.set_list(node, "ink").unwrap();
        let _ = self.t.set_list(node, "columns").unwrap();
        self.new_column(node);
        let _ = self.t.end_group();
        node
    }

    fn rename_notepad(&mut self, id: MapId, title: &str) {
        let _ = self.t.set(id, "title", Value::Str(title.into())).unwrap();
    }

    fn trash_notepad(&mut self, id: MapId) {
        let _ = self.t.set(id, "trashed", Value::Bool(true)).unwrap();
    }

    /// The notepads, in the order made, by title.
    fn notepads(&self) -> Vec<(MapId, String)> {
        self.nodes(self.notepads_tree(), "notepad")
            .into_iter()
            .map(|m| (m, self.str(m, "title")))
            .collect()
    }

    /// A notepad's columns, left to right.
    fn notepad_columns(&self, id: MapId) -> Vec<MapId> {
        self.nodes(self.list(id, "columns"), "column")
    }

    /// Another column, after the last: one step.
    fn add_column(&mut self, notepad: MapId) -> MapId {
        self.t.begin_group_named(Action::new("column.add"));
        let c = self.new_column(notepad);
        let _ = self.t.end_group();
        c
    }

    fn new_column(&mut self, notepad: MapId) -> MapId {
        let columns = self.list(notepad, "columns");
        let at = self.t.list(columns).unwrap().len();
        let now = self.now();
        let (node, _) = self.t.add_map(columns, at).unwrap();
        let _ = self
            .t
            .set(node, "kind", Value::Str("column".into()))
            .unwrap();
        let _ = self
            .t
            .set(node, "created_by", Value::Str(self.me.clone()))
            .unwrap();
        let _ = self.t.set(node, "created_at", Value::Int(now)).unwrap();
        let (body, _) = self.t.set_text(node, "body").unwrap();
        let _ = self.t.text_mut(body).unwrap().insert(0, "\n").unwrap();
        node
    }

    fn trash_column(&mut self, id: MapId) {
        let _ = self.t.set(id, "trashed", Value::Bool(true)).unwrap();
    }

    fn body(&self, id: MapId) -> TextId {
        match self.t.get(id, "body") {
            Some(Held::Text(b)) => b,
            other => panic!("a column's body: {other:?}"),
        }
    }

    fn column_body(&self, id: MapId) -> String {
        self.t.text(self.body(id)).unwrap().to_string()
    }

    /// Replaces a column's text by the change between, so edits made at
    /// once merge: one step.
    fn set_column_body(&mut self, id: MapId, text: &str) {
        let body = self.body(id);
        let old = self.column_body(id);
        let head = old
            .bytes()
            .zip(text.bytes())
            .take_while(|(a, b)| a == b)
            .count();
        let tail = old[head..]
            .bytes()
            .rev()
            .zip(text[head..].bytes().rev())
            .take_while(|(a, b)| a == b)
            .count();
        self.t.begin_group_named(Action::new("column.edit"));
        let _ = self.t.text_mut(body).unwrap().delete(head..old.len() - tail).unwrap();
        let _ = self
            .t
            .text_mut(body).unwrap().insert(head, &text[head..text.len() - tail])
            .unwrap();
        let _ = self.t.end_group();
    }

    /// The ink on the page itself, in the order drawn.
    fn notepad_ink(&self, id: MapId) -> Vec<Vec<u8>> {
        self.t
            .list(self.list(id, "ink"))
            .unwrap()
            .into_iter()
            .filter_map(|(_, h)| match h {
                Held::Value(Value::Bytes(b)) => Some(b),
                _ => None,
            })
            .collect()
    }

    fn add_notepad_ink(&mut self, id: MapId, strokes: &[&[u8]]) {
        let ink = self.list(id, "ink");
        let at = self.t.list(ink).unwrap().len();
        let values = strokes.iter().map(|s| Value::Bytes(s.to_vec())).collect();
        let _ = self.t.list_insert(ink, at, values).unwrap();
    }

    fn remove_notepad_stroke(&mut self, id: MapId, index: usize) {
        let ink = self.list(id, "ink");
        let _ = self.t.list_remove(ink, index).unwrap();
    }

    fn save(&mut self) -> Vec<u8> {
        let mut file = Vec::new();
        self.t.save(&mut file);
        file
    }

    /// Everything a notepad view shows, comparable across devices.
    fn view(&self) -> Vec<(String, Vec<String>, Vec<Vec<u8>>)> {
        self.notepads()
            .into_iter()
            .map(|(id, title)| {
                let columns = self
                    .notepad_columns(id)
                    .into_iter()
                    .map(|c| self.column_body(c))
                    .collect();
                (title, columns, self.notepad_ink(id))
            })
            .collect()
    }
}

/// Hellos back and forth until neither has more to say.
fn sync(a: &mut Workspace, b: &mut Workspace) {
    let mut to_b = vec![a.t.hello()];
    let mut to_a = vec![b.t.hello()];
    while !to_a.is_empty() || !to_b.is_empty() {
        for m in std::mem::take(&mut to_b) {
            to_a.extend(b.t.receive(&m).unwrap().reply);
        }
        for m in std::mem::take(&mut to_a) {
            to_b.extend(a.t.receive(&m).unwrap().reply);
        }
    }
}

#[test]
fn two_people_on_one_notepad_keep_everything() {
    // Zach makes a workspace with a notepad; Kat's device opens a copy.
    let mut zach = Workspace::create("zach@laptop", "zach");
    let plans = zach.add_notepad("Plans");
    let mut kat = Workspace::open("kat@ipad", "kat", &zach.save());
    let (kplans, title) = kat.notepads()[0].clone();
    assert_eq!(title, "Plans");
    assert_eq!(kat.view(), zach.view());
    let first = zach.notepad_columns(plans)[0];
    let kfirst = kat.notepad_columns(kplans)[0];

    // Apart, at once: each adds a column and ink, and writes in the first
    // column; Kat starts a notepad of her own and renames Zach's.
    let zcol = zach.add_column(plans);
    zach.set_column_body(zcol, "\nzach's column");
    zach.add_notepad_ink(plans, &[&[1, 1], &[2, 2]]);
    zach.set_column_body(first, "\nmeet at noon");

    let kcol = kat.add_column(kplans);
    kat.set_column_body(kcol, "\nkat's column");
    kat.add_notepad_ink(kplans, &[&[3, 3, 3]]);
    kat.set_column_body(kfirst, "\nbring cake");
    let ideas = kat.add_notepad("Ideas");
    kat.rename_notepad(kplans, "Plans for Friday");

    sync(&mut zach, &mut kat);

    // Both see the same, and nothing was lost.
    assert_eq!(zach.view(), kat.view());
    let view = zach.view();
    assert_eq!(view.len(), 2, "both notepads: {view:?}");
    let (title, columns, ink) = &view[0];
    assert_eq!(title, "Plans for Friday");
    assert_eq!(view[1].0, "Ideas");
    // Three columns: the first, then Zach's and Kat's, in one order
    // everywhere.
    assert_eq!(columns.len(), 3, "{columns:?}");
    let mut added = columns[1..].to_vec();
    added.sort();
    assert_eq!(added, ["\nkat's column", "\nzach's column"]);
    // Both edits of the first column merged, each whole.
    let merged = &columns[0];
    assert!(merged.starts_with('\n'), "{merged:?}");
    assert!(
        merged.contains("meet at noon") && merged.contains("bring cake"),
        "{merged:?}"
    );
    assert_eq!(merged.len(), "\nmeet at noonbring cake".len());
    // All three strokes, each whole.
    let mut strokes = ink.clone();
    strokes.sort();
    assert_eq!(strokes, [vec![1, 1], vec![2, 2], vec![3, 3, 3]]);

    // Kat trashes Zach's column while Zach is still writing in it; Zach
    // erases a stroke while Kat draws another.
    let kzcol = kat
        .notepad_columns(kplans)
        .into_iter()
        .find(|&c| kat.column_body(c) == "\nzach's column")
        .unwrap();
    kat.trash_column(kzcol);
    kat.add_notepad_ink(kplans, &[&[4]]);
    zach.set_column_body(zcol, "\nzach's column, more");
    let gone = zach
        .notepad_ink(plans)
        .iter()
        .position(|s| s == &[2, 2])
        .unwrap();
    zach.remove_notepad_stroke(plans, gone);
    sync(&mut zach, &mut kat);
    assert_eq!(zach.view(), kat.view());
    let (_, columns, ink) = &zach.view()[0];
    assert_eq!(
        columns.len(),
        2,
        "the trashed column is hidden: {columns:?}"
    );
    let mut strokes = ink.clone();
    strokes.sort();
    assert_eq!(strokes, [vec![1, 1], vec![3, 3, 3], vec![4]]);
    // Trashed, not deleted: its text is all there.
    assert_eq!(zach.column_body(zcol), "\nzach's column, more");
    assert_eq!(kat.column_body(kzcol), "\nzach's column, more");

    // Zach trashes Kat's notepad; it's hidden everywhere.
    let zideas = zach.notepads()[1].0;
    zach.trash_notepad(zideas);
    sync(&mut zach, &mut kat);
    assert_eq!(kat.notepads().len(), 1);
    assert!(kat.flag(ideas, "trashed"));

    // Each device's history says who did what, by code (#84).
    let made: Vec<(Option<String>, String)> = kat
        .t
        .history()
        .into_iter()
        .filter_map(|s| Some((s.user, s.action?.code)))
        .collect();
    for want in [
        ("zach", "notepad.add"),
        ("kat", "notepad.add"),
        ("kat", "column.add"),
        ("zach", "column.edit"),
    ] {
        assert!(
            made.contains(&(Some(want.0.into()), want.1.into())),
            "{want:?} in {made:?}"
        );
    }

    // And a file of it reads back the same, on either device.
    let mut again = Workspace::open("zach@phone", "zach", &kat.save());
    assert_eq!(again.view(), zach.view());
    // Edits go on after opening, and reach the others.
    let col = again.add_column(plans_in(&again));
    again.set_column_body(col, "\nlater");
    sync(&mut again, &mut zach);
    sync(&mut zach, &mut kat);
    assert_eq!(kat.view(), again.view());
    assert_eq!(kat.view()[0].1.last().unwrap(), "\nlater");
}

/// The first notepad's id, on this device.
fn plans_in(w: &Workspace) -> MapId {
    w.notepads()[0].0
}

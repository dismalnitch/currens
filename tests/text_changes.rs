//! What every edit, merge and undo returns (#83): what changed (the
//! text's edits, each other text's, the maps' keys) and, for an edit made
//! here, the message that brings other replicas level.

use std::collections::{BTreeMap, HashMap};

use currens::text::{
    Changes, ContainerKind, Edit, Held, ItemId, ListId, MapId, Parent, Doc, TextError, TextId, TreeId, Value,
};
use proptest::prelude::*;

/// Hands `made`'s message to `to`: what changed there.
fn send(made: &Changes, to: &mut Doc) -> Changes {
    let got = to
        .receive(made.send.as_ref().expect("something to send"))
        .unwrap();
    assert!(
        got.reply.is_empty(),
        "a replica that had the rest needs nothing more"
    );
    assert_eq!(got.changes.send, None);
    got.changes
}

/// Says hello back and forth until neither has more to say.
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

fn str(s: &str) -> Value {
    Value::Str(s.into())
}

fn text_id(t: &Doc, map: MapId, key: &str) -> TextId {
    match t.get(map, key) {
        Some(Held::Text(id)) => id,
        other => panic!("{key} holds {other:?}"),
    }
}

/// The whole document, by key paths: comparable across replicas, whose
/// ids differ.
fn render(t: &Doc) -> String {
    // A tree's nodes, each with its fields, in order.
    fn tree(t: &Doc, tr: TreeId, p: Parent, out: &mut String) {
        out.push('<');
        for n in t.children(tr, p).unwrap() {
            map(t, n, out);
            tree(t, tr, Parent::Node(n), out);
            out.push(',');
        }
        out.push('>');
    }
    fn map(t: &Doc, m: MapId, out: &mut String) {
        out.push('{');
        for (k, h) in t.entries(m) {
            out.push_str(&format!("{k:?}:"));
            match h {
                Held::Value(v) => out.push_str(&format!("{v:?}")),
                Held::Text(id) => {
                    out.push_str(&format!("{:?}", t.text(id).unwrap().to_string()))
                }
                Held::Map(m) => map(t, m, out),
                Held::List(l) => {
                    out.push('[');
                    for (_, v) in t.list(l).unwrap() {
                        match v {
                            // A map made in it.
                            Held::Map(m) => map(t, m, out),
                            v => out.push_str(&format!("{v:?}")),
                        }
                        out.push(',');
                    }
                    out.push(']');
                }
                Held::Tree(tr) => tree(t, tr, Parent::Root, out),
            }
            out.push(',');
        }
        out.push('}');
    }
    let mut out = format!("{:?} ", t.content().map_or(String::new(), |c| c.to_string()));
    map(t, MapId::ROOT, &mut out);
    out
}

#[test]
fn a_local_edit_says_what_it_did_and_what_to_send() {
    let mut a = Doc::new("a");
    let mut b = Doc::new("b");
    let made = a.content_mut().insert(0, "hello").unwrap();
    assert_eq!(
        made.content,
        [Edit::Insert {
            at: 0,
            text: "hello".into()
        }]
    );
    assert!(made.texts.is_empty() && made.maps.is_empty());
    // The other replica is told the same.
    let got = send(&made, &mut b);
    assert_eq!(got.content, made.content);
    assert_eq!(b.content().unwrap().to_string(), "hello");
    // And again, after it: each edit's message is just its own.
    let made = a.content_mut().delete(0..1).unwrap();
    assert_eq!(send(&made, &mut b).content, [Edit::Delete { range: 0..1 }]);
    assert_eq!(b.content().unwrap().to_string(), "ello");
}

#[test]
fn an_edit_that_makes_nothing_has_nothing_to_send() {
    let mut a = Doc::new("a");
    let _ = a.content_mut().insert(0, "x").unwrap();
    assert!(a.content_mut().insert(1, "").unwrap().is_empty());
    assert!(a.remove(MapId::ROOT, "absent").unwrap().is_empty());
    assert!(a.content_mut().reconcile("x").is_empty());
}

#[test]
fn a_merge_sends_nothing() {
    let mut a = Doc::new("a");
    let mut b = Doc::new("b");
    let made = a.content_mut().insert(0, "x").unwrap();
    let got = b.receive(made.send.as_ref().unwrap()).unwrap();
    assert_eq!(got.changes.send, None);
    // What came too early changes nothing, and asks for the rest.
    let mut c = Doc::new("c");
    let later = a.content_mut().insert(1, "y").unwrap();
    let got = c.receive(later.send.as_ref().unwrap()).unwrap();
    assert!(got.changes.is_empty());
    assert_eq!(got.reply.len(), 1);
}

#[test]
fn a_map_write_says_which_keys() {
    let mut a = Doc::new("a");
    let mut b = Doc::new("b");
    let made = a.set(MapId::ROOT, "title", str("Night")).unwrap();
    assert_eq!(made.maps, [(MapId::ROOT, vec!["title".to_string()])]);
    assert!(made.content.is_empty());
    let got = send(&made, &mut b);
    assert_eq!(got.maps, [(MapId::ROOT, vec!["title".to_string()])]);
    assert_eq!(b.get(MapId::ROOT, "title"), Some(Held::Value(str("Night"))));

    let made = a.remove(MapId::ROOT, "title").unwrap();
    assert_eq!(made.maps, [(MapId::ROOT, vec!["title".to_string()])]);
    let _ = send(&made, &mut b);
    assert_eq!(b.get(MapId::ROOT, "title"), None);
    assert_eq!(b.entries(MapId::ROOT), []);
}

#[test]
fn a_text_of_its_own_says_what_changed_in_it() {
    let mut a = Doc::new("a");
    let mut b = Doc::new("b");
    let (note, made) = a.set_text(MapId::ROOT, "note").unwrap();
    assert_eq!(made.maps, [(MapId::ROOT, vec!["note".to_string()])]);
    assert!(
        made.texts.is_empty(),
        "a new text is empty: nothing in it changed"
    );
    let _ = send(&made, &mut b);
    let theirs = text_id(&b, MapId::ROOT, "note");

    let made = a.text_mut(note).unwrap().insert(0, "héllo").unwrap();
    assert!(made.content.is_empty(), "the text itself didn't change");
    assert_eq!(
        made.texts,
        [(
            note,
            vec![Edit::Insert {
                at: 0,
                text: "héllo".into()
            }]
        )]
    );
    assert_eq!(a.text(note).unwrap().to_string(), "héllo");
    // On the other replica, by its own id.
    let got = send(&made, &mut b);
    assert_eq!(
        got.texts,
        [(
            theirs,
            vec![Edit::Insert {
                at: 0,
                text: "héllo".into()
            }]
        )]
    );

    let made = a.text_mut(note).unwrap().delete(1..3).unwrap();
    assert_eq!(made.texts, [(note, vec![Edit::Delete { range: 1..3 }])]);
    let got = send(&made, &mut b);
    assert_eq!(got.texts, [(theirs, vec![Edit::Delete { range: 1..3 }])]);
    assert_eq!(b.text(theirs).unwrap().to_string(), "hllo");
}

#[test]
fn nested_maps() {
    let mut a = Doc::new("a");
    let mut b = Doc::new("b");
    let (meta, made) = a.set_map(MapId::ROOT, "meta").unwrap();
    let _ = send(&made, &mut b);
    let made = a.set(meta, "goal", Value::Int(80_000)).unwrap();
    assert_eq!(made.maps, [(meta, vec!["goal".to_string()])]);
    let got = send(&made, &mut b);
    let Some(Held::Map(theirs)) = b.get(MapId::ROOT, "meta") else {
        panic!("a map")
    };
    assert_eq!(got.maps, [(theirs, vec!["goal".to_string()])]);
    assert_eq!(b.get(theirs, "goal"), Some(Held::Value(Value::Int(80_000))));
}

#[test]
fn a_group_sends_each_edit_and_then_its_end() {
    let mut a = Doc::new("a");
    let mut b = Doc::new("b");
    a.begin_group();
    let one = a.content_mut().insert(0, "ab").unwrap();
    let (note, two) = a.set_text(MapId::ROOT, "note").unwrap();
    let three = a.text_mut(note).unwrap().insert(0, "n").unwrap();
    // Each goes as it's made, so the other replica sees typing as it
    // happens.
    for made in [&one, &two, &three] {
        let _ = send(made, &mut b);
    }
    assert_eq!(render(&b), render(&a));
    let end = a.end_group();
    assert!(end.content.is_empty() && end.texts.is_empty() && end.maps.is_empty());
    // Ending it says the step is whole, and nothing changes.
    let got = send(&end, &mut b);
    assert!(got.is_empty(), "{got:?}");
    // An inner group's end says nothing.
    a.begin_group();
    a.begin_group();
    let _ = a.content_mut().insert(0, "x").unwrap();
    assert!(a.end_group().is_empty());
    assert!(a.end_group().send.is_some());
    // A group with nothing in it, nothing.
    a.begin_group();
    assert!(a.end_group().is_empty());
}

#[test]
fn undo_says_what_it_changed_everywhere_in_the_document() {
    let mut a = Doc::new("a");
    let mut b = Doc::new("b");
    let _ = a.content_mut().insert(0, "text").unwrap();
    let (note, made) = a.set_text(MapId::ROOT, "note").unwrap();
    let _ = a.text_mut(note).unwrap().insert(0, "old").unwrap();
    let _ = a.set(MapId::ROOT, "n", Value::Int(1)).unwrap();
    talk(&mut a, &mut b);
    drop(made);

    // One step over all three.
    a.begin_group();
    let _ = a.content_mut().insert(4, "!").unwrap();
    let _ = a.text_mut(note).unwrap().insert(3, "er").unwrap();
    let _ = a.set(MapId::ROOT, "n", Value::Int(2)).unwrap();
    let _ = a.end_group();
    talk(&mut a, &mut b);

    let undone = a.undo().unwrap();
    assert_eq!(undone.content, [Edit::Delete { range: 4..5 }]);
    assert_eq!(undone.texts, [(note, vec![Edit::Delete { range: 3..5 }])]);
    assert_eq!(undone.maps, [(MapId::ROOT, vec!["n".to_string()])]);
    assert_eq!(a.get(MapId::ROOT, "n"), Some(Held::Value(Value::Int(1))));
    // Sent like any edit, and the other replica is told the same.
    let theirs = text_id(&b, MapId::ROOT, "note");
    let got = send(&undone, &mut b);
    assert_eq!(got.content, undone.content);
    assert_eq!(got.texts, [(theirs, vec![Edit::Delete { range: 3..5 }])]);
    assert_eq!(got.maps, undone.maps);
    assert_eq!(render(&b), render(&a));

    let redone = a.redo().unwrap();
    assert_eq!(redone.texts.len(), 1);
    assert_eq!(redone.maps, [(MapId::ROOT, vec!["n".to_string()])]);
    let _ = send(&redone, &mut b);
    assert_eq!(render(&b), render(&a));
    assert_eq!(b.text(theirs).unwrap().to_string(), "older");
}

#[test]
fn undo_of_a_new_text_brings_the_same_one_back() {
    let mut a = Doc::new("a");
    let mut b = Doc::new("b");
    let (note, _) = a.set_text(MapId::ROOT, "note").unwrap();
    let _ = a.text_mut(note).unwrap().insert(0, "kept").unwrap();
    let _ = a.set(MapId::ROOT, "note", str("plain")).unwrap();
    talk(&mut a, &mut b);
    let undone = a.undo().unwrap();
    assert_eq!(undone.maps, [(MapId::ROOT, vec!["note".to_string()])]);
    assert_eq!(a.get(MapId::ROOT, "note"), Some(Held::Text(note)));
    let _ = send(&undone, &mut b);
    let theirs = text_id(&b, MapId::ROOT, "note");
    assert_eq!(b.text(theirs).unwrap().to_string(), "kept");
}

#[test]
fn two_writers_making_one_key_make_two_texts() {
    let mut a = Doc::new("a");
    let mut b = Doc::new("b");
    let (mine, _) = a.set_text(MapId::ROOT, "note").unwrap();
    let _ = a.text_mut(mine).unwrap().insert(0, "a's").unwrap();
    let (theirs, _) = b.set_text(MapId::ROOT, "note").unwrap();
    let _ = b.text_mut(theirs).unwrap().insert(0, "b's").unwrap();
    talk(&mut a, &mut b);
    assert_eq!(render(&a), render(&b));
    // One shows, the same on both; the other keeps its text, under its
    // id.
    assert_eq!(a.text(mine).unwrap().to_string(), "a's");
    assert_eq!(b.text(theirs).unwrap().to_string(), "b's");
    let shown = text_id(&a, MapId::ROOT, "note");
    assert!(shown == mine || a.text(shown).unwrap().to_string() == "b's");
}

#[test]
fn a_file_keeps_the_rest_of_the_document() {
    let mut a = Doc::new("a");
    let _ = a.content_mut().insert(0, "text").unwrap();
    let (note, _) = a.set_text(MapId::ROOT, "note").unwrap();
    let _ = a.text_mut(note).unwrap().insert(0, "inside").unwrap();
    let (meta, _) = a.set_map(MapId::ROOT, "meta").unwrap();
    let _ = a.set(meta, "draft", Value::Bool(true)).unwrap();
    let mut file = Vec::new();
    a.save(&mut file);
    let mut b = Doc::open("a", &file).unwrap();
    assert_eq!(render(&b), render(&a));
    // And it goes on: an edit after opening is sent as any other.
    let mut c = Doc::open("c", &file).unwrap();
    let note = text_id(&b, MapId::ROOT, "note");
    let made = b.text_mut(note).unwrap().insert(6, "!").unwrap();
    let _ = send(&made, &mut c);
    assert_eq!(render(&c), render(&b));
}

#[test]
fn refusals() {
    let mut a = Doc::new("a");
    let mut b = Doc::new("b");
    let (note, _) = a.set_text(MapId::ROOT, "note").unwrap();
    let (meta, _) = a.set_map(MapId::ROOT, "meta").unwrap();
    let _ = a.text_mut(note).unwrap().insert(0, "é").unwrap();
    assert_eq!(
        a.set(MapId::ROOT, "k", Value::Ref(0)),
        Err(TextError::NotAPlainValue)
    );
    assert_eq!(
        a.set(MapId::ROOT, "k", Value::New(ContainerKind::Map)),
        Err(TextError::NotAPlainValue)
    );
    assert_eq!(
        a.text_mut(note).unwrap().insert(1, "x"),
        Err(TextError::NotCharBoundary { at: 1 })
    );
    assert_eq!(
        a.text_mut(note).unwrap().insert(9, "x"),
        Err(TextError::OutOfBounds { at: 9, len: 2 })
    );
    assert_eq!(
        a.text_mut(note).unwrap().delete(0..9),
        Err(TextError::RangeOutOfBounds {
            start: 0,
            end: 9,
            len: 2
        })
    );
    // Ids are the document's own: another's mean nothing here.
    assert!(b.text_mut(note).is_none());
    assert_eq!(
        b.set(meta, "k", Value::Null),
        Err(TextError::NoSuchMap(meta))
    );
    assert!(b.text(note).is_none());
    // Nothing was made by any of them.
    assert_eq!(a.text(note).unwrap().to_string(), "é");
    assert_eq!(b.hello(), Doc::new("b").hello());
}

// Three replicas over a bad network: messages lost, late, twice and out
// of order, with hello now and then. Each replica keeps its own copy of
// the document from nothing but what its calls return, and that copy is
// always the document. Once they've all talked, they're the same.

#[derive(Clone, Debug)]
enum Act {
    Type(usize, usize, String),
    Delete(usize, usize, usize),
    TypeIn(usize, usize, usize, String),
    DeleteIn(usize, usize, usize, usize),
    Set(usize, usize, u8, u8),
    Remove(usize, usize, u8),
    List(usize, usize, u8, usize, usize),
    Tree(usize, usize, u8, usize, usize),
    Group(usize),
    Undo(usize),
    Redo(usize),
    Deliver(usize, bool),
    Drop(usize),
    Hello(usize, usize),
}

fn act() -> impl Strategy<Value = Act> {
    let w = 0..3usize;
    let s = "[a-zé]{1,4}";
    prop_oneof![
        3 => (w.clone(), any::<usize>(), s).prop_map(|(w, at, s)| Act::Type(w, at, s)),
        1 => (w.clone(), any::<usize>(), any::<usize>()).prop_map(|(w, x, y)| Act::Delete(w, x, y)),
        3 => (w.clone(), any::<usize>(), any::<usize>(), s).prop_map(|(w, k, at, s)| Act::TypeIn(w, k, at, s)),
        1 => (w.clone(), any::<usize>(), any::<usize>(), any::<usize>())
            .prop_map(|(w, k, x, y)| Act::DeleteIn(w, k, x, y)),
        3 => (w.clone(), any::<usize>(), 0..3u8, any::<u8>()).prop_map(|(w, m, k, v)| Act::Set(w, m, k, v)),
        1 => (w.clone(), any::<usize>(), 0..3u8).prop_map(|(w, m, k)| Act::Remove(w, m, k)),
        3 => (w.clone(), any::<usize>(), 0..3u8, any::<usize>(), any::<usize>())
            .prop_map(|(w, k, op, a, b)| Act::List(w, k, op, a, b)),
        3 => (w.clone(), any::<usize>(), 0..3u8, any::<usize>(), any::<usize>())
            .prop_map(|(w, k, op, a, b)| Act::Tree(w, k, op, a, b)),
        1 => w.clone().prop_map(Act::Group),
        1 => w.clone().prop_map(Act::Undo),
        1 => w.clone().prop_map(Act::Redo),
        5 => (any::<usize>(), any::<bool>()).prop_map(|(i, twice)| Act::Deliver(i, twice)),
        1 => any::<usize>().prop_map(Act::Drop),
        1 => (w.clone(), w).prop_map(|(a, b)| Act::Hello(a, b)),
    ]
}

/// A replica, and its copy of the document made only from what it was
/// told.
struct Replica {
    t: Doc,
    text: String,
    texts: HashMap<TextId, String>,
    maps: HashMap<MapId, BTreeMap<String, Held>>,
    lists: HashMap<ListId, Vec<(ItemId, Held)>>,
    trees: HashMap<TreeId, String>,
}

/// Tree `tree`'s shape: each node and what's under it, in order.
fn shape(t: &Doc, tree: TreeId) -> String {
    fn under(t: &Doc, tree: TreeId, p: Parent, out: &mut String) {
        for n in t.children(tree, p).unwrap() {
            out.push_str(&format!("{n:?}("));
            under(t, tree, Parent::Node(n), out);
            out.push(')');
        }
    }
    let mut out = String::new();
    under(t, tree, Parent::Root, &mut out);
    out
}

/// Every node in tree `tree` now.
fn nodes(t: &Doc, tree: TreeId) -> Vec<MapId> {
    let mut out = Vec::new();
    let mut todo = vec![Parent::Root];
    while let Some(p) = todo.pop() {
        for n in t.children(tree, p).unwrap() {
            out.push(n);
            todo.push(Parent::Node(n));
        }
    }
    out
}

impl Replica {
    fn take(&mut self, c: &Changes) {
        fn edit(s: &mut String, edits: &[Edit]) {
            for e in edits {
                match e {
                    Edit::Insert { at, text } => s.insert_str(*at, text),
                    Edit::Delete { range } => s.replace_range(range.clone(), ""),
                    _ => {}
                }
            }
        }
        edit(&mut self.text, &c.content);
        for (id, edits) in &c.texts {
            edit(self.texts.entry(*id).or_default(), edits);
        }
        for l in &c.lists {
            self.lists.insert(*l, self.t.list(*l).unwrap());
        }
        for tr in &c.trees {
            self.trees.insert(*tr, shape(&self.t, *tr));
        }
        for (m, keys) in &c.maps {
            let copy = self.maps.entry(*m).or_default();
            for k in keys {
                match self.t.get(*m, k) {
                    Some(h) => copy.insert(k.clone(), h),
                    None => copy.remove(k),
                };
            }
        }
    }

    /// Every text, map and list the document reaches, from the root map.
    fn reached(&self) -> (Vec<TextId>, Vec<MapId>, Vec<ListId>) {
        let (texts, maps, lists, _) = self.reached_all();
        (texts, maps, lists)
    }

    /// [`reached`](Self::reached), and the trees, whose nodes' maps are
    /// among the maps.
    fn reached_all(&self) -> (Vec<TextId>, Vec<MapId>, Vec<ListId>, Vec<TreeId>) {
        let (mut texts, mut maps, mut lists, mut trees) = (Vec::new(), vec![MapId::ROOT], Vec::new(), Vec::new());
        let mut i = 0;
        while i < maps.len() {
            for (_, h) in self.t.entries(maps[i]) {
                match h {
                    Held::Text(id) => texts.push(id),
                    Held::Map(m) if !maps.contains(&m) => maps.push(m),
                    Held::Tree(tr) if !trees.contains(&tr) => {
                        trees.push(tr);
                        for n in nodes(&self.t, tr) {
                            if !maps.contains(&n) {
                                maps.push(n);
                            }
                        }
                    }
                    Held::List(l) => {
                        lists.push(l);
                        // Maps made in it.
                        for (_, h) in self.t.list(l).unwrap() {
                            if let Held::Map(m) = h
                                && !maps.contains(&m)
                            {
                                maps.push(m);
                            }
                        }
                    }
                    _ => {}
                }
            }
            i += 1;
        }
        (texts, maps, lists, trees)
    }

    /// Each tree the document reaches (#71): each node in one place,
    /// never under itself, and where it says it is.
    fn check_tree(&self) -> Result<(), TestCaseError> {
        let (_, _, _, trees) = self.reached_all();
        for &tr in trees.iter().chain(self.trees.keys()) {
            let copy = self.trees.get(&tr).cloned().unwrap_or_default();
            prop_assert_eq!(copy, shape(&self.t, tr));
            let mut seen = std::collections::HashSet::new();
            let mut todo = vec![Parent::Root];
            while let Some(p) = todo.pop() {
                for (i, n) in self.t.children(tr, p).unwrap().into_iter().enumerate() {
                    prop_assert!(seen.insert(n), "{n:?} shows twice");
                    prop_assert_eq!(self.t.node_parent(n), Some((p, i)));
                    prop_assert_eq!(self.t.node_tree(n), Some(tr));
                    todo.push(Parent::Node(n));
                }
            }
        }
        Ok(())
    }

    fn check(&self) -> Result<(), TestCaseError> {
        prop_assert_eq!(&self.text, &self.t.content().map_or(String::new(), |c| c.to_string()));
        let (texts, maps, lists) = self.reached();
        for l in lists.iter().chain(self.lists.keys()) {
            let copy = self.lists.get(l).cloned().unwrap_or_default();
            prop_assert_eq!(copy, self.t.list(*l).unwrap());
        }
        for id in texts.iter().chain(self.texts.keys()) {
            let copy = self.texts.get(id).map_or("", String::as_str);
            prop_assert_eq!(copy, self.t.text(*id).unwrap().to_string());
        }
        for m in maps.iter().chain(self.maps.keys()) {
            let copy = self.maps.get(m).cloned().unwrap_or_default();
            let real: BTreeMap<String, Held> = self.t.entries(*m).into_iter().collect();
            prop_assert_eq!(copy, real);
        }
        self.check_tree()
    }
}

fn boundary(s: &str, at: usize) -> usize {
    let mut at = at % (s.len() + 1);
    while !s.is_char_boundary(at) {
        at -= 1;
    }
    at
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 200, ..ProptestConfig::default() })]

    #[test]
    fn what_each_call_returns_is_the_document(acts in prop::collection::vec(act(), 1..80)) {
        let mut rs: Vec<Replica> = ["a", "b", "c"]
            .iter()
            .map(|w| Replica { t: Doc::new_for(w, &format!("user {w}")), text: String::new(), texts: HashMap::new(), maps: HashMap::new(), lists: HashMap::new(), trees: HashMap::new() })
            .collect();
        // Messages in flight: to whom, from whom, what.
        let mut wire: Vec<(usize, usize, Vec<u8>)> = Vec::new();
        let keys = ["a", "b", "c"];
        let made = |wire: &mut Vec<(usize, usize, Vec<u8>)>, w: usize, c: &Changes| {
            if let Some(m) = &c.send {
                for to in (0..3).filter(|&x| x != w) {
                    wire.push((to, w, m.clone()));
                }
            }
        };
        for a in acts {
            match a {
                Act::Type(w, at, s) => {
                    let r = &mut rs[w];
                    let at = boundary(&r.t.content().map_or(String::new(), |c| c.to_string()), at);
                    let c = r.t.content_mut().insert(at, &s).unwrap();
                    r.take(&c);
                    made(&mut wire, w, &c);
                }
                Act::Delete(w, x, y) => {
                    let r = &mut rs[w];
                    let s = r.t.content().map_or(String::new(), |c| c.to_string());
                    let (x, y) = (boundary(&s, x), boundary(&s, y));
                    let c = r.t.content_mut().delete(x.min(y)..x.max(y)).unwrap();
                    r.take(&c);
                    made(&mut wire, w, &c);
                }
                Act::TypeIn(w, k, at, s) => {
                    let r = &mut rs[w];
                    let (texts, _, _) = r.reached();
                    if texts.is_empty() { continue; }
                    let id = texts[k % texts.len()];
                    let at = boundary(&r.t.text(id).unwrap().to_string(), at);
                    let c = r.t.text_mut(id).unwrap().insert(at, &s).unwrap();
                    r.take(&c);
                    made(&mut wire, w, &c);
                }
                Act::DeleteIn(w, k, x, y) => {
                    let r = &mut rs[w];
                    let (texts, _, _) = r.reached();
                    if texts.is_empty() { continue; }
                    let id = texts[k % texts.len()];
                    let s = r.t.text(id).unwrap().to_string();
                    let (x, y) = (boundary(&s, x), boundary(&s, y));
                    let c = r.t.text_mut(id).unwrap().delete(x.min(y)..x.max(y)).unwrap();
                    r.take(&c);
                    made(&mut wire, w, &c);
                }
                Act::Set(w, m, k, v) => {
                    let r = &mut rs[w];
                    let (_, maps, _) = r.reached();
                    let map = maps[m % maps.len()];
                    let key = keys[k as usize];
                    let c = match v % 7 {
                        0 => r.t.set_text(map, key).unwrap().1,
                        1 => r.t.set_list(map, key).unwrap().1,
                        2 => r.t.set_map(map, key).unwrap().1,
                        3 => r.t.set_tree(map, key).unwrap().1,
                        n => r.t.set(map, key, Value::Int(n as i64)).unwrap(),
                    };
                    r.take(&c);
                    made(&mut wire, w, &c);
                }
                Act::List(w, k, op, a, b) => {
                    let r = &mut rs[w];
                    let (_, _, lists) = r.reached();
                    if lists.is_empty() { continue; }
                    let l = lists[k % lists.len()];
                    let len = r.t.list(l).unwrap().len();
                    let c = match op {
                        0 => r.t.list_insert(l, a % (len + 1), vec![Value::Int(b as i64 % 100)]).unwrap(),
                        _ if len == 0 => continue,
                        1 => r.t.list_remove(l, a % len).unwrap(),
                        _ => r.t.list_move(l, a % len, b % len).unwrap(),
                    };
                    r.take(&c);
                    made(&mut wire, w, &c);
                }
                Act::Tree(w, k, op, a, b) => {
                    let r = &mut rs[w];
                    let (_, _, _, trees) = r.reached_all();
                    if trees.is_empty() { continue; }
                    let tr = trees[k % trees.len()];
                    let ns = nodes(&r.t, tr);
                    let parents: Vec<Parent> = std::iter::once(Parent::Root).chain(ns.iter().map(|&n| Parent::Node(n))).collect();
                    let p = parents[b % parents.len()];
                    let room = |r: &Replica, without: Option<MapId>| {
                        r.t.children(tr, p).unwrap().into_iter().filter(|&c| Some(c) != without).count()
                    };
                    let c = match op {
                        0 => r.t.create_node(tr, p, a % (room(r, None) + 1)).unwrap().1,
                        _ if ns.is_empty() => continue,
                        1 => {
                            // A node to anywhere: refused under itself.
                            let n = ns[a % ns.len()];
                            match r.t.move_node(n, p, b % (room(r, Some(n)) + 1)) {
                                Ok(c) => c,
                                Err(TextError::UnderItself) => continue,
                                Err(e) => panic!("{e}"),
                            }
                        }
                        _ => r.t.delete_node(ns[a % ns.len()]).unwrap(),
                    };
                    r.take(&c);
                    made(&mut wire, w, &c);
                }
                Act::Remove(w, m, k) => {
                    let r = &mut rs[w];
                    let (_, maps, _) = r.reached();
                    let c = r.t.remove(maps[m % maps.len()], keys[k as usize]).unwrap();
                    r.take(&c);
                    made(&mut wire, w, &c);
                }
                Act::Group(w) => {
                    let r = &mut rs[w];
                    if r.t.in_group() {
                        let c = r.t.end_group();
                        r.take(&c);
                        made(&mut wire, w, &c);
                    } else {
                        // Named (#84): every replica ends with the same
                        // actions.
                        let n = r.t.history().len();
                        r.t.begin_group_named(currens::text::Action::new(&format!("step {n}")));
                    }
                }
                Act::Undo(w) | Act::Redo(w) => {
                    let r = &mut rs[w];
                    if r.t.in_group() { continue; }
                    let c = if matches!(a, Act::Undo(_)) { r.t.undo() } else { r.t.redo() };
                    if let Some(c) = c {
                        r.take(&c);
                        made(&mut wire, w, &c);
                    }
                }
                Act::Deliver(i, twice) => {
                    if wire.is_empty() { continue; }
                    let i = i % wire.len();
                    let (to, from, m) = if twice { wire[i].clone() } else { wire.remove(i) };
                    let got = rs[to].t.receive(&m).unwrap();
                    prop_assert_eq!(&got.changes.send, &None);
                    rs[to].take(&got.changes);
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
                        wire.push((b, a, rs[a].t.hello()));
                    }
                }
            }
            for r in &rs {
                r.check()?;
            }
        }
        for (w, r) in rs.iter_mut().enumerate() {
            while r.t.in_group() {
                let c = r.t.end_group();
                r.take(&c);
                made(&mut wire, w, &c);
            }
        }
        // Everything still in flight, then hellos all round until quiet.
        for (to, from, m) in std::mem::take(&mut wire) {
            let got = rs[to].t.receive(&m).unwrap();
            rs[to].take(&got.changes);
            wire.extend(got.reply.into_iter().map(|m| (from, to, m)));
        }
        for _ in 0..3 {
            for (a, r) in rs.iter().enumerate() {
                for b in (0..3).filter(|&b| b != a) {
                    wire.push((b, a, r.t.hello()));
                }
            }
            // In the order sent: a hello's answer is the events and
            // another hello, and taking the hello first forever would
            // never read the events.
            let mut n = 0;
            while !wire.is_empty() {
                let (to, from, m) = wire.remove(0);
                n += 1;
                prop_assert!(n < 10_000, "sync never settles: {} in flight", wire.len());
                let got = rs[to].t.receive(&m).unwrap();
                rs[to].take(&got.changes);
                wire.extend(got.reply.into_iter().map(|m| (from, to, m)));
            }
        }
        for r in &rs {
            r.check()?;
        }
        prop_assert_eq!(render(&rs[0].t), render(&rs[1].t));
        prop_assert_eq!(render(&rs[0].t), render(&rs[2].t));
        let steps = |t: &Doc| {
            let mut s: Vec<_> = t.history().into_iter().map(|s| (s.writer, s.user, s.action.map(|a| a.code))).collect();
            s.sort();
            s
        };
        prop_assert_eq!(steps(&rs[0].t), steps(&rs[1].t));
        prop_assert_eq!(steps(&rs[0].t), steps(&rs[2].t));
    }
}

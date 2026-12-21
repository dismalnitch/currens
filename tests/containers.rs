//! Containers (#69): many structures in one document's log. A document
//! has a root text and a root map; a write of a new container to a map
//! makes a text or a map of its own, named by that write. Every event
//! shares the one log: one order, one sync, one file, one undo history,
//! with steps that span containers. Maps are #70's: the latest write to a
//! key wins, and the writes it beat are reported.

use std::collections::BTreeMap;

use currens::{Accountant, AgentId, ContainerKind, Lv, OpLog, Value};

/// A replica: its own log (numbered its own way), its books of the root
/// text, and the root text as its changes leave it.
struct Replica {
    log: OpLog<char>,
    me: AgentId,
    books: Accountant,
    doc: Vec<char>,
}

impl Replica {
    fn new(name: &str) -> Self {
        let mut log = OpLog::new();
        let me = log.agent(name);
        Replica {
            log,
            me,
            books: Accountant::new(),
            doc: Vec::new(),
        }
    }

    fn catch_up(&mut self) {
        let to = self.log.version().to_vec();
        for c in self.books.merge(self.log.view(), &to) {
            c.apply(&mut self.doc);
        }
    }

    fn v(&self) -> Vec<Lv> {
        self.log.version().to_vec()
    }

    fn type_root(&mut self, pos: usize, s: &str) {
        let v = self.v();
        self.log.add_insert(None, self.me, &v, pos, s.chars());
        self.catch_up();
    }

    fn type_in(&mut self, text: Lv, pos: usize, s: &str) {
        let v = self.v();
        self.log.add_insert(Some(text), self.me, &v, pos, s.chars());
        self.catch_up();
    }

    fn delete_in(&mut self, text: Lv, range: std::ops::Range<usize>) {
        let v = self.v();
        self.log.add_delete(Some(text), self.me, &v, range);
        self.catch_up();
    }

    fn set(&mut self, map: Option<Lv>, key: &str, value: Value) -> Lv {
        let v = self.v();
        let lv = self.log.add_set(map, self.me, &v, key, value)[0];
        self.catch_up();
        lv
    }

    fn remove(&mut self, map: Option<Lv>, key: &str) {
        let v = self.v();
        self.log.add_remove(map, self.me, &v, key);
        self.catch_up();
    }

    fn undo(&mut self) -> bool {
        let Some(changes) = self.books.undo_group(&mut self.log, self.me) else {
            return false;
        };
        for c in changes {
            c.apply(&mut self.doc);
        }
        true
    }

    fn redo(&mut self) -> bool {
        let Some(changes) = self.books.redo_group(&mut self.log, self.me) else {
            return false;
        };
        for c in changes {
            c.apply(&mut self.doc);
        }
        true
    }

    /// Everything `other` has that this one doesn't, by a chunk.
    fn pull_from(&mut self, other: &Replica) {
        let mut bytes = Vec::new();
        other.log.view().encode_chunk(0..other.log.len(), &mut bytes);
        self.log.decode_chunk(&bytes).expect("a chunk decodes");
        self.catch_up();
    }

    fn root(&self) -> String {
        self.doc.iter().collect()
    }

    fn text(&self, text: Lv) -> String {
        self.log.view().text_in(text, &self.v()).into_iter().collect()
    }

    fn map(&self, map: Option<Lv>) -> BTreeMap<String, Value> {
        self.log.view().map(map, &self.v())
    }

    /// The container the key holds in `map`, if any.
    fn held(&self, map: Option<Lv>, key: &str) -> Option<(Lv, ContainerKind)> {
        self.log.view().map_writes(map, &self.v()).get(key)?.container(self.log.view())
    }

    /// An event as other replicas know it: its agent's name and seq.
    fn stable(&self, lv: Lv) -> (String, u64) {
        let e = self.log.view().event(lv);
        (self.log.agent_name(e.agent).to_string(), e.seq)
    }

    /// This replica's number for an event another names stably.
    fn local(&self, (agent, seq): &(String, u64)) -> Lv {
        (0..self.log.len())
            .find(|&lv| self.stable(lv) == (agent.clone(), *seq))
            .expect("an event this replica has")
    }
}

#[test]
fn a_document_has_a_root_map_beside_its_text() {
    let mut a = Replica::new("a");
    a.type_root(0, "chapter one");
    a.set(None, "title", Value::Str("The Start".into()));
    a.set(None, "words", Value::Int(2));
    assert_eq!(a.root(), "chapter one");
    assert_eq!(a.log.view().checkout(&a.v()), "chapter one".chars().collect::<Vec<_>>());
    assert_eq!(
        a.map(None),
        BTreeMap::from([
            ("title".to_string(), Value::Str("The Start".into())),
            ("words".to_string(), Value::Int(2)),
        ])
    );
    a.remove(None, "words");
    assert_eq!(a.map(None).len(), 1);
    // A removed key is still reported, holding nothing.
    assert_eq!(a.log.view().map_writes(None, &a.v())["words"].value, None);
}

#[test]
fn a_text_only_document_is_written_as_before() {
    // No targets, no table: the same bytes a log without containers wrote
    // (the golden test pins them too).
    let mut a = Replica::new("a");
    a.type_root(0, "x");
    let mut bytes = Vec::new();
    a.log.view().encode_chunk(0..1, &mut bytes);
    assert_eq!(bytes, [0, 1, 1, b'a', 1, 0, 0, 0, 0, 0, 1, 1, b'x']);
}

#[test]
fn a_new_text_in_a_map_is_a_text_of_its_own() {
    let mut a = Replica::new("a");
    a.type_root(0, "body");
    let note = a.set(None, "note", Value::New(ContainerKind::Text));
    a.type_in(note, 0, "a side note");
    a.delete_in(note, 0..2);
    assert_eq!(a.text(note), "side note");
    // The root text never sees the note's events.
    assert_eq!(a.root(), "body");
    assert_eq!(a.held(None, "note"), Some((note, ContainerKind::Text)));
}

#[test]
fn maps_nest_by_id() {
    let mut a = Replica::new("a");
    let settings = a.set(None, "settings", Value::New(ContainerKind::Map));
    a.set(Some(settings), "font", Value::Str("serif".into()));
    let inner = a.set(Some(settings), "margins", Value::New(ContainerKind::Map));
    a.set(Some(inner), "left", Value::Float(1.5));
    assert_eq!(a.map(Some(settings))["font"], Value::Str("serif".into()));
    assert_eq!(a.map(Some(inner))["left"], Value::Float(1.5));
    assert_eq!(a.map(None).len(), 1, "the root map holds only the settings");
}

#[test]
fn every_kind_of_value_round_trips() {
    let mut a = Replica::new("a");
    let values = [
        Value::Null,
        Value::Bool(false),
        Value::Bool(true),
        Value::Int(-7),
        Value::Int(i64::MAX),
        Value::Float(-0.25),
        Value::Str("héllo".into()),
        Value::Bytes(vec![0, 255, 3]),
        Value::Blob([9; 32]),
        Value::New(ContainerKind::Map),
    ];
    for (k, value) in values.iter().enumerate() {
        a.set(None, &format!("k{k}"), value.clone());
    }
    let first = a.set(None, "ref", Value::Ref(0));
    let mut b = Replica::new("b");
    b.pull_from(&a);
    for (k, value) in values.iter().enumerate() {
        assert_eq!(&b.map(None)[&format!("k{k}")], value);
    }
    assert_eq!(b.map(None)["ref"], Value::Ref(0));
    assert_eq!(b.stable(first), a.stable(first));
}

#[test]
fn the_latest_write_wins_and_the_ones_it_beat_are_reported() {
    let mut a = Replica::new("a");
    let mut b = Replica::new("b");
    a.set(None, "title", Value::Str("one".into()));
    b.pull_from(&a);
    // Both retitle at once.
    a.set(None, "title", Value::Str("from a".into()));
    b.set(None, "title", Value::Str("from b".into()));
    a.pull_from(&b);
    b.pull_from(&a);
    assert_eq!(a.map(None), b.map(None), "the same winner everywhere");
    let wa = &a.log.view().map_writes(None, &a.v())["title"];
    assert_eq!(wa.also.len(), 1, "the losing write is reported, the one both saw isn't");
    let loser = a.stable(wa.also[0]);
    let winner = a.stable(wa.by);
    assert_ne!(loser, winner);
    let wb = &b.log.view().map_writes(None, &b.v())["title"];
    assert_eq!(b.stable(wb.by), winner);
    assert_eq!(b.stable(wb.also[0]), loser);
    // A later write that saw both reports nothing.
    a.set(None, "title", Value::Str("settled".into()));
    assert!(a.log.view().map_writes(None, &a.v())["title"].also.is_empty());
}

#[test]
fn two_writers_making_the_same_slot_make_two_containers() {
    let mut a = Replica::new("a");
    let mut b = Replica::new("b");
    let na = a.set(None, "notes", Value::New(ContainerKind::Text));
    a.type_in(na, 0, "from a");
    let nb = b.set(None, "notes", Value::New(ContainerKind::Text));
    b.type_in(nb, 0, "from b");
    a.pull_from(&b);
    b.pull_from(&a);
    let (shown_a, _) = a.held(None, "notes").unwrap();
    let (shown_b, _) = b.held(None, "notes").unwrap();
    assert_eq!(a.stable(shown_a), b.stable(shown_b), "one shows, the same everywhere");
    // The other is still there, with its text, for undo or for the editor.
    let other = if a.stable(shown_a) == a.stable(na) { a.local(&b.stable(nb)) } else { na };
    assert!(!a.text(other).is_empty());
    assert_eq!(a.text(shown_a), b.text(shown_b));
}

#[test]
fn containers_sync_save_and_load() {
    let mut a = Replica::new("a");
    a.type_root(0, "root");
    let note = a.set(None, "note", Value::New(ContainerKind::Text));
    a.type_in(note, 0, "first");
    // b gets the first half, then the rest: the second chunk's container
    // is from before it, so the table names it by agent and seq.
    let mut b = Replica::new("b");
    b.pull_from(&a);
    let half = a.log.len();
    a.type_in(note, 5, " second");
    let mut bytes = Vec::new();
    a.log.view().encode_chunk(half..a.log.len(), &mut bytes);
    b.log.decode_chunk(&bytes).unwrap();
    b.catch_up();
    let bn = b.local(&a.stable(note));
    assert_eq!(b.text(bn), "first second");
    assert_eq!(b.root(), "root");
    // A file holds it all.
    let mut file = currens::file::create();
    currens::file::save(&mut file, a.log.view(), 0, a.doc.iter().copied(), &a.books);
    let Ok(loaded) = currens::file::load::<char>(&file) else {
        panic!("it loads")
    };
    assert_eq!(loaded.snapshot.expect("a snapshot").doc, a.doc);
    assert_eq!(loaded.log.view().text_in(note, loaded.log.version()), "first second".chars().collect::<Vec<_>>());
    assert_eq!(loaded.log.view().map(None, loaded.log.version()), a.map(None));
}

#[test]
fn a_step_spans_containers_and_undoes_as_one() {
    let mut a = Replica::new("a");
    a.type_root(0, "story");
    let note = a.set(None, "note", Value::New(ContainerKind::Text));
    a.type_in(note, 0, "old note");
    a.set(None, "title", Value::Str("Draft".into()));
    // One step: the text, the note and the title together.
    a.log.begin_group(a.me);
    a.type_root(5, " ends");
    a.delete_in(note, 0..4);
    a.type_in(note, 4, " kept");
    a.set(None, "title", Value::Str("Final".into()));
    a.log.end_group(a.me);
    assert_eq!((a.root(), a.text(note)), ("story ends".into(), "note kept".into()));
    assert_eq!(a.map(None)["title"], Value::Str("Final".into()));

    assert!(a.undo());
    assert_eq!((a.root(), a.text(note)), ("story".into(), "old note".into()));
    assert_eq!(a.map(None)["title"], Value::Str("Draft".into()));
    assert!(a.redo());
    assert_eq!((a.root(), a.text(note)), ("story ends".into(), "note kept".into()));
    assert_eq!(a.map(None)["title"], Value::Str("Final".into()));

    // And on another replica, the same.
    let mut b = Replica::new("b");
    b.pull_from(&a);
    assert_eq!(b.root(), "story ends");
    assert_eq!(b.text(b.local(&a.stable(note))), "note kept");
}

#[test]
fn undoing_a_new_container_and_redoing_brings_back_the_same_one() {
    let mut a = Replica::new("a");
    a.log.begin_group(a.me);
    let note = a.set(None, "note", Value::New(ContainerKind::Text));
    a.type_in(note, 0, "hello");
    a.log.end_group(a.me);
    assert!(a.undo());
    assert_eq!(a.held(None, "note"), None);
    assert!(a.redo());
    // The same container, named now by a reference to the write that made
    // it, with the same characters back.
    assert_eq!(a.held(None, "note"), Some((note, ContainerKind::Text)));
    assert_eq!(a.map(None)["note"], Value::Ref(note));
    assert_eq!(a.text(note), "hello");
}

#[test]
fn undo_leaves_a_key_someone_else_wrote_since() {
    let mut a = Replica::new("a");
    let mut b = Replica::new("b");
    a.log.begin_group(a.me);
    a.set(None, "title", Value::Str("a's".into()));
    a.log.end_group(a.me);
    b.pull_from(&a);
    b.set(None, "title", Value::Str("b's".into()));
    a.pull_from(&b);
    assert!(a.undo());
    assert_eq!(a.map(None)["title"], Value::Str("b's".into()));
}

// ---- What decoding refuses ----

/// The chunk of `log`'s events from `from` on.
fn chunk(log: &OpLog<char>, from: Lv) -> Vec<u8> {
    let mut out = Vec::new();
    log.view().encode_chunk(from..log.len(), &mut out);
    out
}

/// A log with a text container (event 0) and an insert into it (1).
fn noted() -> (OpLog<char>, Vec<u8>) {
    let mut log = OpLog::new();
    let a = log.agent("a");
    let v = log.add_set(None, a, &[], "n", Value::New(ContainerKind::Text));
    log.add_insert(Some(v[0]), a, &v, 0, "x".chars());
    let bytes = chunk(&log, 0);
    (log, bytes)
}

#[test]
fn a_chunk_with_a_container_reads_back_byte_for_byte() {
    let (log, bytes) = noted();
    // compression, agents, "a", 2 runs:
    //   agent 0, seq 0, no parents, set (7 << 1), "n", new (9) text (0)
    //   agent 0, seq 1, 1 parent (back 1), insert with a target (0 << 1 | 1),
    //   target 1, pos 0, count 1, "x"
    // then the table: 1 container, the chunk's event 0.
    assert_eq!(
        bytes,
        [0, 1, 1, b'a', 2, 0, 0, 0, 14, 1, b'n', 9, 0, 0, 0, 1, 2, 1, 1, 0, 1, 1, b'x', 1, 0]
    );
    let mut back = OpLog::<char>::new();
    assert_eq!(back.decode_chunk(&bytes), Ok(2));
    assert_eq!(chunk(&back, 0), bytes);
    assert_eq!(back.view().text_in(0, back.version()), log.view().text_in(0, log.version()));
}

fn refused(bytes: &[u8]) -> String {
    match OpLog::<char>::new().decode_chunk(bytes) {
        Err(currens::codec::DecodeError::Invalid(why)) => why.to_string(),
        other => panic!("not refused: {:?}", other.map(|_| ())),
    }
}

#[test]
fn decoding_refuses_a_target_that_isnt_a_container() {
    let (_, mut bytes) = noted();
    // The set's value: a string instead of a new container.
    bytes[11] = 0; // null
    bytes.remove(12);
    assert_eq!(refused(&bytes), "a target that isn't an earlier container its run saw");
}

#[test]
fn decoding_refuses_an_op_that_doesnt_suit_its_container() {
    let (_, mut bytes) = noted();
    bytes[12] = 1; // a new map, which an insert doesn't suit
    assert_eq!(refused(&bytes), "an op that doesn't suit its container");
}

#[test]
fn decoding_refuses_a_container_kind_it_doesnt_know() {
    let (_, mut bytes) = noted();
    bytes[12] = 4; // the first kind reserved for forms to come (#115)
    assert_eq!(refused(&bytes), "a container kind this version doesn't know");
}

#[test]
fn decoding_refuses_a_value_kind_it_doesnt_know() {
    let (_, mut bytes) = noted();
    bytes[11] = 10;
    assert_eq!(refused(&bytes), "a value kind this version doesn't know");
}

#[test]
fn decoding_refuses_a_container_its_run_didnt_see() {
    let (_, mut bytes) = noted();
    bytes[15] = 0; // the insert has no parents now
    bytes.remove(16);
    assert_eq!(refused(&bytes), "a target that isn't an earlier container its run saw");
}

/// A long run of writes into one container decodes, each checked against
/// the write before it rather than walked back to the container's making
/// (which made opening a file cost the square of its history); and a
/// branch that never saw the container is still refused, however much the
/// other branch wrote into it.
#[test]
fn many_writes_into_a_container_decode_and_a_branch_that_never_saw_it_doesnt() {
    let mut log = OpLog::<char>::new();
    let a = log.agent("a");
    let b = log.agent("b");
    let before = log.add_set(None, a, &[], "x", Value::Int(0));
    let made = log.add_set(None, a, &before, "m", Value::New(ContainerKind::Map));
    let mut v = made.clone();
    for k in 0..20_000 {
        v = log.add_set(Some(made[0]), a, &v, "k", Value::Int(k));
    }
    let started = std::time::Instant::now();
    let mut back = OpLog::<char>::new();
    assert_eq!(back.decode_chunk(&chunk(&log, 0)), Ok(log.len()));
    // Walking back each time took seconds here, even optimized.
    assert!(started.elapsed() < std::time::Duration::from_secs(2), "{:?}", started.elapsed());

    // b saw only the write before the container, then writes into it.
    let mut wrong = log.clone();
    wrong.add_set(Some(made[0]), b, &before, "k", Value::Int(-1));
    assert_eq!(
        match OpLog::<char>::new().decode_chunk(&chunk(&wrong, 0)) {
            Err(currens::codec::DecodeError::Invalid(why)) => why,
            other => panic!("not refused: {:?}", other.map(|_| ())),
        },
        "a target that isn't an earlier container its run saw"
    );
}

#[test]
fn decoding_refuses_a_target_past_the_table() {
    let (_, mut bytes) = noted();
    bytes[18] = 2; // target 2: there's one container
    assert_eq!(refused(&bytes), "a target past the container table");
}

// ---- Many writers ----

use proptest::prelude::*;

#[derive(Clone, Debug)]
enum Act {
    /// Types into the root text.
    Type(usize, prop::sample::Index, char),
    /// Types into one of the text containers the root map shows.
    TypeIn(usize, prop::sample::Index, prop::sample::Index, char),
    DeleteIn(usize, prop::sample::Index, prop::sample::Index),
    /// Sets a key of the root map, or of a nested map it shows: to a
    /// number, a new text or a new map.
    Set(usize, prop::sample::Index, u8, u8),
    Remove(usize, prop::sample::Index, u8),
    /// One step: the root text, a text container and the root map.
    Step(usize, prop::sample::Index, prop::sample::Index, char, u8),
    Undo(usize),
    Redo(usize),
    Sync(usize, usize),
}

fn acts() -> impl Strategy<Value = Vec<Act>> {
    let i = || any::<prop::sample::Index>();
    let c = || prop::char::range('a', 'e');
    let act = prop_oneof![
        3 => (0..3usize, i(), c()).prop_map(|(w, p, c)| Act::Type(w, p, c)),
        5 => (0..3usize, i(), i(), c()).prop_map(|(w, t, p, c)| Act::TypeIn(w, t, p, c)),
        2 => (0..3usize, i(), i()).prop_map(|(w, t, p)| Act::DeleteIn(w, t, p)),
        3 => (0..3usize, i(), 0..4u8, 0..6u8).prop_map(|(w, m, k, v)| Act::Set(w, m, k, v)),
        1 => (0..3usize, i(), 0..4u8).prop_map(|(w, m, k)| Act::Remove(w, m, k)),
        2 => (0..3usize, i(), i(), c(), 0..4u8).prop_map(|(w, t, p, c, k)| Act::Step(w, t, p, c, k)),
        2 => (0..3usize).prop_map(Act::Undo),
        1 => (0..3usize).prop_map(Act::Redo),
        3 => (0..3usize, 0..3usize).prop_map(|(a, b)| Act::Sync(a, b)),
    ];
    prop::collection::vec(act, 1..60)
}

impl Replica {
    /// The containers of `kind` the maps show, from the root down.
    fn shown(&self, kind: ContainerKind) -> Vec<Lv> {
        let mut out = Vec::new();
        let mut maps = vec![None];
        while let Some(m) = maps.pop() {
            for w in self.log.view().map_writes(m, &self.v()).values() {
                match w.container(self.log.view()) {
                    Some((c, ContainerKind::Map)) => {
                        maps.push(Some(c));
                        if kind == ContainerKind::Map {
                            out.push(c);
                        }
                    }
                    Some((c, k)) if k == kind => out.push(c),
                    _ => {}
                }
            }
        }
        out.sort_unstable();
        out.dedup();
        out
    }

    /// Everything the document holds, named as every replica names it: the
    /// root text, then each map and text reachable from the root map.
    fn everything(&self) -> Vec<String> {
        let mut out = vec![format!("root {:?}", self.root())];
        let stable_value = |v: &Value| match v {
            Value::Ref(r) => format!("ref {:?}", self.stable(*r)),
            Value::New(k) => format!("new {k:?}"),
            v => format!("{v:?}"),
        };
        let mut maps = vec![(None, "root map".to_string())];
        while let Some((m, name)) = maps.pop() {
            for (key, w) in self.log.view().map_writes(m, &self.v()) {
                let by = self.stable(w.by);
                let also: Vec<_> = w.also.iter().map(|&l| self.stable(l)).collect();
                let value = w.value.as_ref().map(stable_value);
                out.push(format!("{name} {key} = {value:?} by {by:?}, also {also:?}"));
                match w.container(self.log.view()) {
                    Some((c, ContainerKind::Map)) => maps.push((Some(c), format!("map {:?}", self.stable(c)))),
                    Some((c, ContainerKind::Text)) => {
                        out.push(format!("text {:?} = {:?}", self.stable(c), self.text(c)))
                    }
                    // This test makes no lists (see lists.rs) or trees.
                    _ => {}
                }
            }
        }
        out.sort();
        out
    }
}

proptest! {
    // The default config (256 cases) so `PROPTEST_CASES` can raise it.
    #![proptest_config(ProptestConfig::default())]

    /// Three replicas, each with its own log, editing the root text, texts
    /// in the map and the maps themselves, in steps that span them, undoing
    /// and redoing, and syncing by chunks: once each has everything, they
    /// hold the same document. Each replica's root text, as its changes
    /// leave it, is the log's.
    #[test]
    fn containers_converge(acts in acts()) {
        let mut rs: Vec<Replica> = ["a", "b", "c"].iter().map(|n| Replica::new(n)).collect();
        let keys = ["title", "note", "meta", "tags"];
        for act in acts {
            match act {
                Act::Type(w, p, c) => {
                    let r = &mut rs[w];
                    r.log.begin_group(r.me);
                    r.type_root(p.index(r.doc.len() + 1), &c.to_string());
                    r.log.end_group(r.me);
                }
                Act::TypeIn(w, t, p, c) => {
                    let r = &mut rs[w];
                    let texts = r.shown(ContainerKind::Text);
                    if !texts.is_empty() {
                        let text = texts[t.index(texts.len())];
                        let len = r.log.view().text_in(text, &r.v()).len();
                        r.log.begin_group(r.me);
                        r.type_in(text, p.index(len + 1), &c.to_string());
                        r.log.end_group(r.me);
                    }
                }
                Act::DeleteIn(w, t, p) => {
                    let r = &mut rs[w];
                    let texts = r.shown(ContainerKind::Text);
                    if !texts.is_empty() {
                        let text = texts[t.index(texts.len())];
                        let len = r.log.view().text_in(text, &r.v()).len();
                        if len > 0 {
                            let at = p.index(len);
                            r.log.begin_group(r.me);
                            r.delete_in(text, at..at + 1);
                            r.log.end_group(r.me);
                        }
                    }
                }
                Act::Set(w, m, k, v) => {
                    let r = &mut rs[w];
                    let mut maps = vec![None];
                    maps.extend(r.shown(ContainerKind::Map).into_iter().map(Some));
                    let map = maps[m.index(maps.len())];
                    let value = match v {
                        0..=2 => Value::New(ContainerKind::Text),
                        3 => Value::New(ContainerKind::Map),
                        n => Value::Int(n as i64),
                    };
                    r.log.begin_group(r.me);
                    r.set(map, keys[k as usize], value);
                    r.log.end_group(r.me);
                }
                Act::Remove(w, m, k) => {
                    let r = &mut rs[w];
                    let mut maps = vec![None];
                    maps.extend(r.shown(ContainerKind::Map).into_iter().map(Some));
                    let map = maps[m.index(maps.len())];
                    r.log.begin_group(r.me);
                    r.remove(map, keys[k as usize]);
                    r.log.end_group(r.me);
                }
                Act::Step(w, t, p, c, k) => {
                    let r = &mut rs[w];
                    let texts = r.shown(ContainerKind::Text);
                    r.log.begin_group(r.me);
                    r.type_root(p.index(r.doc.len() + 1), &c.to_string());
                    if !texts.is_empty() {
                        let text = texts[t.index(texts.len())];
                        let len = r.log.view().text_in(text, &r.v()).len();
                        r.type_in(text, p.index(len + 1), &c.to_string());
                    }
                    r.set(None, keys[k as usize], Value::Str(c.to_string()));
                    r.log.end_group(r.me);
                }
                Act::Undo(w) => {
                    rs[w].undo();
                }
                Act::Redo(w) => {
                    rs[w].redo();
                }
                Act::Sync(a, b) if a != b => {
                    let (from, to) = if a < b {
                        let (l, r) = rs.split_at_mut(b);
                        (&l[a], &mut r[0])
                    } else {
                        let (l, r) = rs.split_at_mut(a);
                        (&r[0], &mut l[b])
                    };
                    to.pull_from(from);
                }
                Act::Sync(..) => {}
            }
            for r in &rs {
                prop_assert_eq!(&r.doc, &r.log.view().checkout(&r.v()), "the changes make the log's root text");
            }
        }
        // Everyone gets everything.
        for _ in 0..2 {
            for a in 0..3 {
                for b in 0..3 {
                    if a != b {
                        let (from, to) = if a < b {
                            let (l, r) = rs.split_at_mut(b);
                            (&l[a], &mut r[0])
                        } else {
                            let (l, r) = rs.split_at_mut(a);
                            (&r[0], &mut l[b])
                        };
                        to.pull_from(from);
                    }
                }
            }
        }
        let want = rs[0].everything();
        for r in &rs[1..] {
            prop_assert_eq!(&r.everything(), &want);
        }
        // And a log that's only read it back from a chunk holds the same.
        let mut fresh = Replica::new("reader");
        fresh.pull_from(&rs[0]);
        prop_assert_eq!(fresh.everything(), want);
    }
}

// ---- Every text is equal (currens#115) ----

/// The same edits made to the content (`None`) and to a text container:
/// inserts, a paste, a mark, a range and a comment, then a concurrent edit.
fn every_op(log: &mut OpLog<char>, text: Option<Lv>, v: Vec<Lv>) -> Vec<Lv> {
    let a = log.agent("a");
    let b = log.agent("b");
    let first = log.len();
    let v = log.add_insert(text, a, &v, 0, "# One\nabc\n".chars());
    let v = log.add_paste(text, a, &v, 10, &[first + 6, first + 7]);
    let v = log.add_mark(text, a, &v, 0, 1);
    let v = log.add_range(text, a, &v, first + 6, first + 8, "tag");
    let v = log.add_comment(text, a, &v, first + 7, first + 8);
    let theirs = log.add_insert(text, b, &v, 0, "x".chars());
    let mine = log.add_delete(text, a, &v, 7..8);
    let both: Vec<Lv> = theirs.into_iter().chain(mine).collect();
    log.add_mark(text, b, &both, 1, 2)
}

#[test]
fn a_text_container_takes_every_text_op_as_the_content_does() {
    // The content's version.
    let mut plain = OpLog::<char>::new();
    let v = every_op(&mut plain, None, Vec::new());
    let mut content = Accountant::new();
    content.merge(plain.view(), &v);

    // A text container's, made first, so its events are one later.
    let mut log = OpLog::<char>::new();
    let a = log.agent("a");
    let made = log.add_set(None, a, &[], "t", Value::New(ContainerKind::Text));
    let v = every_op(&mut log, Some(made[0]), made.clone());
    let mut books = Accountant::new();
    books.merge(log.view().view_of(made[0]), &v);

    assert_eq!(log.view().text_in(made[0], &v), plain.view().checkout(plain.version()));
    let levels = |b: &Accountant| (0..b.len()).map(|p| b.level(b.identities().item(p))).collect::<Vec<_>>();
    assert_eq!(levels(&books), levels(&content));
    assert_eq!(books.ranges().len(), content.ranges().len());
    assert_eq!(books.comments().len(), content.comments().len());

    // And it reads back from a chunk the same.
    let bytes = chunk(&log, 0);
    let mut back = OpLog::<char>::new();
    assert_eq!(back.decode_chunk(&bytes), Ok(log.len()));
    assert_eq!(chunk(&back, 0), bytes);
    assert_eq!(back.view().text_in(made[0], back.version()), log.view().text_in(made[0], &v));
}

#[test]
fn an_aside_is_on_its_own_texts_items() {
    let mut log = OpLog::<char>::new();
    let a = log.agent("a");
    let made = log.add_set(None, a, &[], "t", Value::New(ContainerKind::Text));
    let v = log.add_insert(None, a, &made, 0, "ab".chars());
    // A comment in the container on the content's items.
    assert!(std::panic::catch_unwind(move || log.add_comment(Some(made[0]), a, &v, 1, 2)).is_err());
}

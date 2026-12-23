//! Lists (#82): values in order, in the one log. A move is a delete and a
//! copy, and a moved item shows once: at its live place that came alive
//! latest, so the later of two moves at once wins, and an undo of a move
//! wins over a move made since.

use currens::chunk::{self, Inbox};
use currens::{Accountant, AgentId, ContainerKind, Lv, OpLog, Value};
use proptest::prelude::*;

struct Replica {
    log: OpLog<char>,
    me: AgentId,
    books: Accountant,
}

impl Replica {
    fn new(name: &str) -> Self {
        let mut log = OpLog::new();
        let me = log.agent(name);
        Replica {
            log,
            me,
            books: Accountant::new(),
        }
    }

    fn v(&self) -> Vec<Lv> {
        self.log.version().to_vec()
    }

    fn caught_up(&mut self) {
        let v = self.v();
        self.books.merge(self.log.view(), &v);
    }

    /// Runs `f` as a step of its own.
    fn step(&mut self, f: impl FnOnce(&mut OpLog<char>, AgentId, Vec<Lv>)) {
        let v = self.v();
        self.log.begin_group(self.me);
        f(&mut self.log, self.me, v);
        self.log.end_group(self.me);
        self.caught_up();
    }

    fn new_list(&mut self) -> Lv {
        let mut list = 0;
        self.step(|log, me, v| {
            list = log.add_set(None, me, &v, "l", Value::New(ContainerKind::List))[0]
        });
        list
    }

    /// The list the root map's key "l" holds.
    fn list(&self) -> Lv {
        self.log.view().map_writes(None, &self.v())["l"]
            .container(self.log.view())
            .expect("a list")
            .0
    }

    fn insert(&mut self, index: usize, values: &[i64]) {
        let list = self.list();
        let values = values.iter().map(|&n| Value::Int(n)).collect();
        self.step(|log, me, v| {
            log.list_insert(list, me, &v, index, values);
        });
    }

    fn remove(&mut self, index: usize) {
        let list = self.list();
        self.step(|log, me, v| {
            log.list_remove(list, me, &v, index);
        });
    }

    fn mv(&mut self, from: usize, to: usize) {
        let list = self.list();
        self.step(|log, me, v| {
            log.list_move(list, me, &v, from, to);
        });
    }

    fn undo(&mut self) -> bool {
        let r = self.books.undo_group(&mut self.log, self.me).is_some();
        self.caught_up();
        r
    }

    fn redo(&mut self) -> bool {
        let r = self.books.redo_group(&mut self.log, self.me).is_some();
        self.caught_up();
        r
    }

    /// The values the list shows.
    fn values(&self) -> Vec<i64> {
        self.log
            .view().list(self.list(), &self.v())
            .into_iter()
            .map(|(_, v)| match v {
                Value::Int(n) => n,
                other => panic!("{other:?}"),
            })
            .collect()
    }

    /// The items the list shows, named as every replica names them.
    fn items(&self) -> Vec<(String, u64, Value)> {
        self.log
            .view().list(self.list(), &self.v())
            .into_iter()
            .map(|(item, v)| {
                let e = self.log.view().event(item);
                (self.log.agent_name(e.agent).to_string(), e.seq, v)
            })
            .collect()
    }

    /// What `other` has that this one doesn't, as a chunk of just that.
    fn pull_from(&mut self, other: &Replica) {
        let (mine, _) = chunk::label(&self.log.view().known_chunk(&[], chunk::LIMIT)).unwrap();
        let new = other.log.view().chunks_since(&[], Some(&mine), chunk::LIMIT);
        if new.is_empty() {
            return;
        }
        let got = Inbox::default().receive(&mut self.log, &new.concat()).expect("good chunks");
        assert_eq!((got.held, got.refused), (0, 0));
        self.caught_up();
    }
}

#[test]
fn a_list_takes_inserts_and_removes() {
    let mut a = Replica::new("a");
    a.new_list();
    a.insert(0, &[1, 2, 3]);
    a.insert(1, &[9]);
    assert_eq!(a.values(), [1, 9, 2, 3]);
    a.remove(0);
    a.insert(3, &[4]);
    assert_eq!(a.values(), [9, 2, 3, 4]);
    let mut b = Replica::new("b");
    b.pull_from(&a);
    assert_eq!(b.values(), a.values());
}

#[test]
fn a_chunk_with_a_list_reads_back_byte_for_byte() {
    let mut log = OpLog::<char>::new();
    let a = log.agent("a");
    let v = log.add_set(None, a, &[], "l", Value::New(ContainerKind::List));
    log.add_list_insert(v[0], a, &v, 0, vec![Value::Int(5), Value::Str("x".into())]);
    let mut bytes = Vec::new();
    log.view().encode_chunk(0..log.len(), &mut bytes);
    // users, agents, "a", its user (none), 2 runs:
    //   agent 0, seq 0, no parents, set (7 << 1), "l", new (9) list (2)
    //   agent 0, seq 1, 1 parent (back 1), values with a target
    //   (9 << 1 | 1), target 1, pos 0, count 2, int (3) 5 zigzagged (10),
    //   string (5) "x"
    // then the table: 1 container, the chunk's event 0.
    assert_eq!(
        bytes,
        [
            0, 1, 1, b'a', 0, 2, 0, 0, 0, 14, 1, b'l', 9, 2, 0, 0, 1, 2, 19, 1, 0, 2, 3, 10, 5,
            1, b'x', 1, 0
        ]
    );
    let mut back = OpLog::<char>::new();
    assert_eq!(back.decode_chunk(&bytes), Ok(3));
    let mut again = Vec::new();
    back.view().encode_chunk(0..back.len(), &mut again);
    assert_eq!(again, bytes);
    assert_eq!(back.view().list(0, back.version()), log.view().list(0, log.version()));
}

#[test]
fn a_moved_item_shows_once_and_is_the_same_item() {
    let mut a = Replica::new("a");
    a.new_list();
    a.insert(0, &[1, 2, 3, 4]);
    let before = a.items();
    a.mv(0, 3);
    assert_eq!(a.values(), [2, 3, 4, 1]);
    a.mv(3, 1);
    assert_eq!(a.values(), [2, 1, 3, 4]);
    // The item is the one it was: its id is its first insert's.
    assert_eq!(a.items()[1], before[0]);
    // A move is a delete and a copy: the copy stores no value of its own
    // in the chunk, only where it came from.
    let mut b = Replica::new("b");
    b.pull_from(&a);
    assert_eq!(b.items(), a.items());
}

#[test]
fn two_moves_of_one_item_at_once_show_it_once_at_the_later() {
    let mut a = Replica::new("a");
    let mut b = Replica::new("b");
    a.new_list();
    a.insert(0, &[1, 2, 3, 4]);
    b.pull_from(&a);
    a.mv(0, 3); // a: 2 3 4 1
    b.mv(0, 1); // b: 2 1 3 4
    b.mv(1, 2); // b again, later: 2 3 1 4
    a.pull_from(&b);
    b.pull_from(&a);
    assert_eq!(a.items(), b.items());
    let shown = a.values();
    assert_eq!(shown.iter().filter(|&&n| n == 1).count(), 1, "{shown:?}");
    // b's second move is the latest in Lamport time: it wins.
    assert_eq!(shown, [2, 3, 1, 4]);
}

#[test]
fn undo_of_a_move_wins_over_a_move_made_since() {
    let mut a = Replica::new("a");
    let mut b = Replica::new("b");
    a.new_list();
    a.insert(0, &[1, 2, 3]);
    b.pull_from(&a);
    a.mv(0, 2); // 2 3 1
    b.pull_from(&a);
    b.mv(2, 0); // b moves it on: 1 2 3
    a.pull_from(&b);
    assert_eq!(a.values(), [1, 2, 3]);
    // a undoes its move: the item goes back where a's move took it from,
    // over b's later move.
    assert!(a.undo());
    b.pull_from(&a);
    assert_eq!(a.values(), [1, 2, 3]);
    assert_eq!(a.items(), b.items());
    let original = a.items()[0].clone();
    assert_eq!(
        (original.0.as_str(), original.1),
        ("a", 1),
        "the original insert, as itself"
    );
    // Redo takes the original away again. a's copy is gone (b's move
    // deleted it), so b's move stands.
    assert!(a.redo());
    b.pull_from(&a);
    assert_eq!(a.values(), [1, 2, 3]);
    assert_eq!(a.items(), b.items());
}

#[test]
fn redo_of_a_move_brings_its_copy_back() {
    let mut a = Replica::new("a");
    let mut b = Replica::new("b");
    a.new_list();
    a.insert(0, &[1, 2, 3]);
    a.mv(0, 2);
    assert!(a.undo());
    assert_eq!(a.values(), [1, 2, 3]);
    assert!(a.redo());
    assert_eq!(a.values(), [2, 3, 1]);
    b.pull_from(&a);
    assert_eq!(b.items(), a.items());
}

#[test]
fn undo_and_redo_of_inserts_and_removes() {
    let mut a = Replica::new("a");
    a.new_list();
    a.insert(0, &[1, 2]);
    a.remove(0);
    assert_eq!(a.values(), [2]);
    assert!(a.undo());
    assert_eq!(a.values(), [1, 2]);
    assert!(a.undo());
    assert_eq!(a.values(), Vec::<i64>::new());
    assert!(a.redo());
    assert_eq!(a.values(), [1, 2]);
}

/// A chunk: a list (event 0), then values in it (event 1).
fn listed() -> Vec<u8> {
    let mut log = OpLog::<char>::new();
    let a = log.agent("a");
    let v = log.add_set(None, a, &[], "l", Value::New(ContainerKind::List));
    log.add_list_insert(v[0], a, &v, 0, vec![Value::Int(5)]);
    let mut bytes = Vec::new();
    log.view().encode_chunk(0..log.len(), &mut bytes);
    bytes
}

fn refused(bytes: &[u8]) -> String {
    match OpLog::<char>::new().decode_chunk(bytes) {
        Err(currens::codec::DecodeError::Invalid(why)) => why.to_string(),
        other => panic!("not refused: {:?}", other.map(|_| ())),
    }
}

#[test]
fn decoding_refuses_what_a_list_isnt() {
    let bytes = listed();
    // [0, 1, 1, a, 0, 2, | 0, 0, 0, 14, 1, l, 9, 2, | 0, 0, 1, 2, 19, 1, 0, 1, 3, 10, | 1, 0]
    assert_eq!(bytes[18], 19);
    // Values with no list (and so no table).
    let mut b = bytes.clone();
    b[18] = 18;
    b.remove(19);
    b.truncate(b.len() - 2);
    assert_eq!(refused(&b), "a list's insert with no list");
    // Values in a text.
    let mut b = bytes.clone();
    b[13] = 0;
    assert_eq!(refused(&b), "an op that doesn't suit its container");
    // A new text, list or tree among a list's values: only a map is made
    // in a list.
    let mut b = bytes.clone();
    b[22] = 9;
    for kind in [0, 2, 3] {
        b[23] = kind;
        assert_eq!(refused(&b), "a new container other than a map in a list");
    }
    b[23] = 1;
    let mut log = OpLog::<char>::new();
    log.decode_chunk(&b).expect("a new map in a list");
    assert_eq!(log.view().container_kind(1), Some(ContainerKind::Map));
}

#[test]
fn decoding_refuses_a_map_write_to_a_list_and_a_copy_from_elsewhere() {
    // A set into a list.
    let mut log = OpLog::<char>::new();
    let a = log.agent("a");
    let v = log.add_set(None, a, &[], "l", Value::New(ContainerKind::List));
    let m = log.add_set(None, a, &v, "m", Value::New(ContainerKind::Map));
    log.add_set(Some(m[0]), a, &m, "k", Value::Null);
    let mut bytes = Vec::new();
    log.view().encode_chunk(0..log.len(), &mut bytes);
    // The table names the map, the chunk's event 1; name the list, its
    // event 0, instead.
    assert_eq!(&bytes[bytes.len() - 2..], [1, 2], "the table: the map");
    let mut b = bytes.clone();
    *b.last_mut().unwrap() = 0;
    assert_eq!(refused(&b), "an op that doesn't suit its container");

    // A list copying the root text's insert.
    let mut log = OpLog::<char>::new();
    let a = log.agent("a");
    let t = log.add_insert(None, a, &[], 0, "x".chars());
    let v = log.add_set(None, a, &t, "l", Value::New(ContainerKind::List));
    let w = log.add_list_insert(v[0], a, &v, 0, vec![Value::Int(1)]);
    log.add_list_paste(v[0], a, &w, 1, &[w[0]]);
    let mut bytes = Vec::new();
    log.view().encode_chunk(0..log.len(), &mut bytes);
    let mut back = OpLog::<char>::new();
    assert!(
        back.decode_chunk(&bytes).is_ok(),
        "a list copying its own item is fine"
    );
    // Point the copy's source at the root text's insert, 3 events back
    // from the copy: the source ref is the second-last byte before the
    // table (count 1 follows it).
    let table = bytes.len() - 2;
    let source = table - 2;
    let mut b = bytes.clone();
    b[source] = 6; // back 3
    assert_eq!(refused(&b), "a copy of something not an earlier insert");
}

// ---- Convergence ----

#[derive(Clone, Debug)]
enum Act {
    Insert(usize, usize, i64),
    Remove(usize, usize),
    Move(usize, usize, usize),
    Undo(usize),
    Redo(usize),
    Sync(usize, usize),
}

fn act() -> impl Strategy<Value = Act> {
    let w = 0..3usize;
    prop_oneof![
        4 => (w.clone(), any::<usize>(), 0..100i64).prop_map(|(w, i, n)| Act::Insert(w, i, n)),
        1 => (w.clone(), any::<usize>()).prop_map(|(w, i)| Act::Remove(w, i)),
        4 => (w.clone(), any::<usize>(), any::<usize>()).prop_map(|(w, a, b)| Act::Move(w, a, b)),
        1 => w.clone().prop_map(Act::Undo),
        1 => w.clone().prop_map(Act::Redo),
        3 => (w.clone(), w).prop_map(|(a, b)| Act::Sync(a, b)),
    ]
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 200, ..ProptestConfig::default() })]

    #[test]
    fn lists_converge_with_moves_and_undo(acts in prop::collection::vec(act(), 1..80)) {
        let mut rs: Vec<Replica> = ["a", "b", "c"].iter().map(|n| Replica::new(n)).collect();
        rs[0].new_list();
        rs[0].insert(0, &[0, 1, 2]);
        // Undo starts after the setup: the list is always there.
        let r = &mut rs[0];
        r.books.start_undo(r.log.view(), r.me);
        let first = std::mem::replace(&mut rs[0], Replica::new("x"));
        for r in rs.iter_mut().skip(1) {
            r.pull_from(&first);
        }
        rs[0] = first;
        for a in acts {
            match a {
                Act::Insert(w, i, n) => {
                    let len = rs[w].values().len();
                    rs[w].insert(i % (len + 1), &[n]);
                }
                Act::Remove(w, i) => {
                    let len = rs[w].values().len();
                    if len > 0 { rs[w].remove(i % len); }
                }
                Act::Move(w, x, y) => {
                    let len = rs[w].values().len();
                    if len > 0 { rs[w].mv(x % len, y % len); }
                }
                Act::Undo(w) => { rs[w].undo(); }
                Act::Redo(w) => { rs[w].redo(); }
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
                // Every item shows once.
                let items = r.items();
                let mut ids: Vec<_> = items.iter().map(|(a, s, _)| (a.clone(), *s)).collect();
                ids.sort();
                ids.dedup();
                prop_assert_eq!(ids.len(), items.len());
            }
        }
        for _ in 0..2 {
            for a in 0..3 {
                for b in 0..3 {
                    if a == b { continue; }
                    let from = std::mem::replace(&mut rs[a], Replica::new("x"));
                    rs[b].pull_from(&from);
                    rs[a] = from;
                }
            }
        }
        prop_assert_eq!(rs[0].items(), rs[1].items());
        prop_assert_eq!(rs[0].items(), rs[2].items());
        // And a log that reads it all from one chunk.
        let mut fresh = Replica::new("f");
        fresh.pull_from(&rs[0]);
        prop_assert_eq!(fresh.items(), rs[0].items());
    }
}

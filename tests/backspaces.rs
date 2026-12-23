//! Backspaces run together (#121): one run in the log and in chunks, each
//! deleting the item before the last one's.

use currens::text::{Doc, MapId, Value};
use currens::{Accountant, AgentId, Lv, OpLog, reference};
use proptest::prelude::*;

fn chunk(log: &OpLog<char>, range: std::ops::Range<Lv>) -> Vec<u8> {
    let mut out = Vec::new();
    log.view().encode_chunk(range, &mut out);
    out
}

/// "word" typed, and `n` letters of it backspaced, one at a time.
fn backspaced(n: usize) -> OpLog<char> {
    let mut log = OpLog::new();
    let a = log.agent("a");
    let mut v = log.add_insert(None, a, &[], 0, "word".chars());
    for k in 0..n {
        v = log.add_delete(None, a, &v, 3 - k..4 - k);
    }
    log
}

#[test]
fn backspaces_are_one_run() {
    // Agent 0, seq (as follows), 1 parent (back 1), backspace (12 << 1) at
    // 3, 3 of them.
    let log = backspaced(3);
    assert!(chunk(&log, 0..7).ends_with(&[0, 0, 1, 2, 24, 3, 3]));
    // The last two alone: the first of them at 2.
    assert!(chunk(&log, 5..7).ends_with(&[24, 2, 2]));
    // One alone is a delete.
    assert!(chunk(&backspaced(1), 0..5).ends_with(&[2, 3, 1]));
}

#[test]
fn backspaces_past_the_start_are_refused() {
    let log = backspaced(3);
    let mut bytes = chunk(&log, 0..7);
    let at = bytes.len() - 1;
    bytes[at] = 4; // from 3 to 0
    assert_eq!(OpLog::<char>::new().decode_chunk(&bytes), Ok(8));
    bytes[at] = 5;
    assert!(OpLog::<char>::new().decode_chunk(&bytes).is_err());
}

#[test]
fn a_list_backspaced_reads_back() {
    let mut d = Doc::new("a");
    let l = d.set_list(MapId::ROOT, "l").unwrap().0;
    let _ = d.list_insert(l, 0, (0..5).map(Value::Int).collect()).unwrap();
    for at in [4, 3, 2] {
        let _ = d.list_remove(l, at).unwrap();
    }
    let mut file = Vec::new();
    d.save(&mut file);
    let mut back = Doc::open("a", &file).unwrap();
    assert_eq!(back.list(l), d.list(l));
    assert_eq!(d.list(l).unwrap().len(), 2);
    for n in 3..=5 {
        let _ = back.undo().unwrap();
        let _ = d.undo().unwrap();
        assert_eq!(back.list(l).unwrap().len(), n);
        assert_eq!(back.list(l), d.list(l));
    }
}

struct Writer {
    me: AgentId,
    books: Accountant,
    doc: Vec<char>,
    at: usize,
}

impl Writer {
    fn merge(&mut self, log: &OpLog<char>, v: &[Lv]) {
        for c in self.books.merge(log.view(), v) {
            c.apply(&mut self.doc);
        }
        self.at = self.at.min(self.doc.len());
    }
}

#[derive(Clone, Debug)]
enum Act {
    /// Puts the cursor somewhere.
    Go(usize, prop::sample::Index),
    Type(usize, usize),
    Backspace(usize, usize),
    /// Deletes forward.
    Delete(usize, usize),
    Undo(usize),
    Redo(usize),
    Sync(usize, usize),
    /// Everything so far as a file, in chunks cut here.
    Reread(Vec<prop::sample::Index>),
}

fn act() -> impl Strategy<Value = Act> {
    let w = 0usize..3;
    let i = any::<prop::sample::Index>;
    prop_oneof![
        2 => (w.clone(), i()).prop_map(|(w, p)| Act::Go(w, p)),
        4 => (w.clone(), 1usize..6).prop_map(|(w, n)| Act::Type(w, n)),
        5 => (w.clone(), 1usize..6).prop_map(|(w, n)| Act::Backspace(w, n)),
        1 => (w.clone(), 1usize..4).prop_map(|(w, n)| Act::Delete(w, n)),
        2 => w.clone().prop_map(Act::Undo),
        1 => w.clone().prop_map(Act::Redo),
        3 => (w.clone(), w).prop_map(|(a, b)| Act::Sync(a, b)),
        1 => prop::collection::vec(i(), 0..4).prop_map(Act::Reread),
    ]
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 200, ..ProptestConfig::default() })]

    /// Three people typing, backspacing, undoing and merging have what the
    /// slow reference says, and so does a log read back from chunks cut
    /// anywhere.
    #[test]
    fn typing_and_backspacing_converge(acts in prop::collection::vec(act(), 1..50)) {
        let mut log = OpLog::new();
        let mut ws: Vec<Writer> = ["a", "b", "c"]
            .iter()
            .map(|n| Writer { me: log.agent(n), books: Accountant::new(), doc: Vec::new(), at: 0 })
            .collect();
        for a in acts {
            match a {
                Act::Go(w, p) => ws[w].at = p.index(ws[w].doc.len() + 1),
                Act::Type(w, n) | Act::Backspace(w, n) | Act::Delete(w, n) => {
                    let w = &mut ws[w];
                    log.begin_group(w.me);
                    for k in 0..n {
                        let from = w.books.version().to_vec();
                        let v = match a {
                            Act::Type(..) => {
                                let v = log.add_insert(None, w.me, &from, w.at, [(b'a' + k as u8) as char]);
                                w.at += 1;
                                v
                            }
                            Act::Backspace(..) if w.at > 0 => {
                                w.at -= 1;
                                log.add_delete(None, w.me, &from, w.at..w.at + 1)
                            }
                            Act::Delete(..) if w.at < w.doc.len() => {
                                log.add_delete(None, w.me, &from, w.at..w.at + 1)
                            }
                            _ => break,
                        };
                        // Merged a letter at a time by some, a word at a
                        // time by others below.
                        let at = w.at;
                        w.merge(&log, &v);
                        w.at = at;
                    }
                    log.end_group(w.me);
                }
                Act::Undo(w) => {
                    let w = &mut ws[w];
                    if let Some(v) = w.books.make_undo(&mut log, w.me) {
                        w.merge(&log, &v);
                    }
                }
                Act::Redo(w) => {
                    let w = &mut ws[w];
                    if let Some(v) = w.books.make_redo(&mut log, w.me) {
                        w.merge(&log, &v);
                    }
                }
                Act::Sync(a, b) => {
                    let mut to = ws[b].books.version().to_vec();
                    to.extend(ws[a].books.version());
                    ws[a].merge(&log, &to);
                }
                Act::Reread(cuts) => {
                    let mut cuts: Vec<Lv> = cuts.iter().map(|c| c.index(log.len() + 1)).collect();
                    cuts.extend([0, log.len()]);
                    cuts.sort_unstable();
                    let mut back = OpLog::new();
                    for c in cuts.windows(2).filter(|c| c[0] < c[1]) {
                        prop_assert_eq!(back.decode_chunk(&chunk(&log, c[0]..c[1])), Ok(c[1] - c[0]));
                    }
                    // The same runs, cut or not.
                    if !log.is_empty() {
                        prop_assert_eq!(chunk(&back, 0..back.len()), chunk(&log, 0..log.len()));
                    }
                }
            }
            for w in &ws {
                prop_assert_eq!(&w.doc, &reference::checkout(log.view(), w.books.version()));
            }
        }
        let all = log.version().to_vec();
        let mut fresh = Writer { me: ws[0].me, books: Accountant::new(), doc: Vec::new(), at: 0 };
        fresh.merge(&log, &all);
        for w in &mut ws {
            w.merge(&log, &all);
            prop_assert_eq!(&w.doc, &fresh.doc);
        }
    }
}

//! Storing and opening: chunks must give back exactly what was stored, a
//! crash at any byte must lose only what it cut off, a damaged byte must be
//! caught and cost only its own chunk, and a chunk must sync a log as
//! `pull` does.

use currens::chunk::{self, label};
use currens::{Accountant, Lv, Op, OpLog, Opened, open};
use proptest::prelude::*;

#[derive(Clone, Debug)]
enum Act {
    Insert {
        r: usize,
        at: u16,
        n: usize,
    },
    Delete {
        r: usize,
        a: u16,
        b: u16,
    },
    Undo {
        r: usize,
        pick: u16,
    },
    Sync {
        r: usize,
        from: usize,
    },
    /// Watches an item: the replica's own business, and not stored.
    Watch {
        r: usize,
        at: u16,
    },
    /// Replica 0 stores what's new, and its state.
    Save,
}

#[derive(Clone)]
struct Replica {
    name: String,
    log: OpLog<char>,
    doc: Vec<char>,
    books: Accountant,
}

fn frac(len: usize, f: u16) -> usize {
    len * f as usize / u16::MAX as usize
}

/// Merges `to` in: a local edit, or what came from elsewhere.
fn advance(rep: &mut Replica, to: &[Lv]) {
    for change in rep.books.merge(rep.log.view(), to) {
        change.apply(&mut rep.doc);
    }
}

fn act(reps: &mut [Replica], act: &Act, next: &mut u32) {
    match *act {
        Act::Insert { r, at, n } => {
            let rep = &mut reps[r];
            let agent = rep.log.agent(&rep.name.clone());
            let pos = frac(rep.doc.len(), at);
            let items: Vec<char> = (0..n as u32)
                .map(|k| {
                    char::from_u32(
                        0x61 + (*next + k) % 26
                            + if (*next + k).is_multiple_of(7) {
                                0x3b1 - 0x61
                            } else {
                                0
                            },
                    )
                    .unwrap()
                })
                .collect();
            *next += n as u32;
            // A local edit: made on the document, then recorded.
            let v = rep
                .log
                .add_insert(None, agent, rep.books.version(), pos, items.clone());
            rep.doc.splice(pos..pos, items);
            rep.books.record(rep.log.view(), &v);
            assert_eq!(rep.books.len(), rep.doc.len());
        }
        Act::Delete { r, a, b } => {
            let rep = &mut reps[r];
            let (a, b) = (frac(rep.doc.len(), a), frac(rep.doc.len(), b));
            let range = a.min(b)..a.max(b);
            if !range.is_empty() {
                let agent = rep.log.agent(&rep.name.clone());
                let v = rep
                    .log
                    .add_delete(None, agent, rep.books.version(), range.clone());
                rep.doc.drain(range);
                rep.books.record(rep.log.view(), &v);
            }
        }
        Act::Undo { r, pick } => {
            let rep = &mut reps[r];
            let deletes: Vec<Lv> = (0..rep.log.len())
                .filter(|&lv| {
                    matches!(rep.log.view().event(lv).op, Op::Delete { .. })
                        && rep.log.contains(rep.books.version(), lv)
                })
                .collect();
            if !deletes.is_empty() {
                let d = deletes[frac(deletes.len() - 1, pick)];
                let agent = rep.log.agent(&rep.name.clone());
                let after = rep.log.add_undelete(agent, rep.books.version(), [d]);
                advance(rep, &after);
            }
        }
        Act::Sync { r, from } => {
            if r != from {
                let theirs = reps[from].clone();
                let rep = &mut reps[r];
                rep.log.pull(theirs.log.view());
                let v = rep
                    .log
                    .view().translate(theirs.log.view(), theirs.books.version())
                    .unwrap();
                advance(rep, &v);
            }
        }
        Act::Watch { r, at } => {
            let rep = &mut reps[r];
            if !rep.doc.is_empty() {
                let pos = frac(rep.doc.len() - 1, at);
                rep.books.watch(pos);
            }
        }
        Act::Save => {}
    }
}

fn acts() -> impl Strategy<Value = Vec<Act>> {
    let r = 0..3usize;
    prop::collection::vec(
        prop_oneof![
            4 => (r.clone(), any::<u16>(), 1usize..5).prop_map(|(r, at, n)| Act::Insert { r, at, n }),
            2 => (r.clone(), any::<u16>(), any::<u16>()).prop_map(|(r, a, b)| Act::Delete { r, a, b }),
            1 => (r.clone(), any::<u16>()).prop_map(|(r, pick)| Act::Undo { r, pick }),
            2 => (r.clone(), r.clone()).prop_map(|(r, from)| Act::Sync { r, from }),
            1 => (r, any::<u16>()).prop_map(|(r, at)| Act::Watch { r, at }),
            2 => Just(Act::Save),
        ],
        1..40,
    )
}

/// Every event of a log in its order, by agent name and seq, parents
/// sorted: what it means, whatever order a log keeps parents in.
type Events = Vec<((String, u64), Vec<(String, u64)>, String)>;

fn events(log: &OpLog<char>) -> Events {
    let stable = |lv: Lv| {
        let e = log.view().event(lv);
        (log.agent_name(e.agent).to_string(), e.seq)
    };
    (0..log.len())
        .map(|lv| {
            let e = log.view().event(lv);
            let mut parents: Vec<_> = e.parents.iter().map(|&p| stable(p)).collect();
            parents.sort();
            let op = match e.op {
                Op::Insert { pos, item } => format!("ins {pos} {item}"),
                Op::Delete { pos } => format!("del {pos}"),
                Op::Undelete { target } => format!("undel {:?}", stable(target)),
                Op::Mark { pos, level } => format!("mark {pos} {level}"),
                Op::Elsewhere => "elsewhere".to_string(),
            };
            (stable(lv), parents, op)
        })
        .collect()
}

/// What a replica stores, to compare with what opens.
#[derive(Debug, PartialEq)]
struct State {
    version: Vec<Lv>,
    doc: Vec<char>,
    ids: Vec<Lv>,
    removed: Vec<(Lv, Lv)>,
    marks: String,
}

fn state(log: &OpLog<char>, doc: &[char], books: &Accountant) -> State {
    let ids = books.identities();
    State {
        version: books.version().to_vec(),
        doc: doc.to_vec(),
        ids: (0..ids.len()).map(|k| ids.item(k)).collect(),
        removed: (0..log.len())
            .filter_map(|lv| ids.removed(lv).map(|item| (lv, item)))
            .collect(),
        marks: format!("{:?} {:?}", books.marks(), (0..log.len()).map(|i| (i, books.level(i))).filter(|m| m.1 > 0).collect::<Vec<_>>()),
    }
}

/// Runs the acts; returns what replica 0 stored, in chunks of at most
/// `limit` bytes, and the state and event count at each save, in order.
#[allow(clippy::type_complexity)]
fn run(acts: &[Act], limit: usize) -> (Vec<u8>, Vec<(usize, usize, State, Events)>) {
    let mut reps: Vec<Replica> = (0..3)
        .map(|i| Replica {
            name: format!("r{i}"),
            log: OpLog::new(),
            doc: Vec::new(),
            books: Accountant::new(),
        })
        .collect();
    let mut next = 0;
    let mut bytes = Vec::new();
    let mut point = None;
    let mut saves = Vec::new();
    for a in acts.iter().chain([&Act::Save]) {
        act(&mut reps, a, &mut next);
        if let Act::Save = a {
            let r = &reps[0];
            let log = r.log.view();
            bytes.extend(log.chunks_since(&[], point.as_ref(), limit).concat());
            bytes.extend(log.state_chunks(&[], r.doc.iter().copied(), &r.books, limit).concat());
            point = Some(label(&log.known_chunk(&[], chunk::LIMIT)).unwrap().0);
            saves.push((bytes.len(), r.log.len(), state(&r.log, &r.doc, &r.books), events(&r.log)));
        }
    }
    (bytes, saves)
}

fn opened_state(l: &Opened<char>) -> State {
    state(&l.log, &l.items, &l.books)
}

fn limit() -> impl Strategy<Value = usize> {
    prop_oneof![Just(chunk::LIMIT), 150usize..600]
}

proptest! {
    /// Opening gives back the log and the last state exactly, and the
    /// state's document is what the log checks out to.
    #[test]
    fn round_trip(acts in acts(), limit in limit()) {
        let (bytes, saves) = run(&acts, limit);
        let loaded = open::<char>(&bytes).unwrap();
        prop_assert!(!loaded.damaged);
        prop_assert_eq!((loaded.good, loaded.refused), (bytes.len(), 0));
        let (_, saved, want, log_events) = saves.last().unwrap();
        prop_assert_eq!(loaded.log.len(), *saved);
        prop_assert_eq!(&events(&loaded.log), log_events, "the same events, numbered the same");
        let got = opened_state(&loaded);
        prop_assert_eq!(&got, want);
        prop_assert_eq!(loaded.log.view().checkout(&got.version), got.doc);
    }

    /// With its chunks in another order, and so its events numbered
    /// another way, the state is the same one by name.
    #[test]
    fn opened_in_any_order(acts in acts(), limit in limit(), order in prop::collection::vec(any::<prop::sample::Index>(), 0..30)) {
        let (bytes, _) = run(&acts, limit);
        let one = open::<char>(&bytes).unwrap();
        let mut chunks: Vec<&[u8]> = chunk::labels(&bytes).map(|(_, c)| c).collect();
        for i in order {
            let c = chunks.remove(i.index(chunks.len()));
            chunks.push(c);
        }
        let mut other = open::<char>(&chunks.concat()).unwrap();
        prop_assert_eq!(other.refused, 0);
        // Whichever state came last was used: both up to date, they match.
        let v = other.log.version().to_vec();
        for change in other.books.merge(other.log.view(), &v) {
            change.apply(&mut other.items);
        }
        prop_assert_eq!(&other.items, &one.items);
        let named = |l: &Opened<char>| {
            let name = |lv: Lv| {
                let e = l.log.view().event(lv);
                (l.log.agent_name(e.agent).to_string(), e.seq)
            };
            let ids = l.books.identities();
            let mut removed: Vec<_> = (0..l.log.len()).filter_map(|lv| Some((name(lv), name(ids.removed(lv)?)))).collect();
            removed.sort();
            ((0..ids.len()).map(|k| name(ids.item(k))).collect::<Vec<_>>(), removed)
        };
        prop_assert_eq!(named(&other), named(&one));
    }

    /// Cut off at any byte, what's stored opens as far as it's whole: every
    /// save that finished, the state of the last, and never a panic.
    #[test]
    fn a_crash_at_any_byte(acts in acts(), limit in limit()) {
        let (bytes, saves) = run(&acts, limit);
        let (_, first) = label(&bytes).unwrap();
        for cut in 0..=bytes.len() {
            let Ok(loaded) = open::<char>(&bytes[..cut]) else {
                prop_assert!(cut < first);
                continue;
            };
            prop_assert!(loaded.good <= cut);
            prop_assert_eq!(loaded.damaged, loaded.good != cut);
            let got = opened_state(&loaded);
            match saves.iter().rev().find(|(end, ..)| *end <= cut) {
                Some((_, saved, want, _)) => {
                    prop_assert!(loaded.log.len() >= *saved);
                    prop_assert_eq!(&got, want);
                }
                None => prop_assert!(got.version.is_empty() && got.doc.is_empty()),
            }
        }
    }

    /// A damaged byte anywhere is caught. What it doesn't touch is read,
    /// what's held up by it is held, and with the damaged chunk had from
    /// elsewhere, nothing is missing.
    #[test]
    fn a_damaged_byte(acts in acts(), limit in limit(), at in any::<prop::sample::Index>(), flip in 1u8..=255) {
        let (good, saves) = run(&acts, limit);
        let mut bytes = good.clone();
        let i = at.index(bytes.len());
        bytes[i] ^= flip;
        let Ok(mut loaded) = open::<char>(&bytes) else {
            prop_assert_eq!(chunk::labels(&bytes).count(), 0);
            return Ok(());
        };
        prop_assert!(loaded.damaged);
        prop_assert_eq!(loaded.refused, 0);
        let got = opened_state(&loaded);
        prop_assert_eq!(loaded.log.view().checkout(&got.version), got.doc);
        loaded.inbox.receive(&mut loaded.log, &good).unwrap();
        prop_assert!(!loaded.inbox.is_waiting() && loaded.inbox.needs(loaded.log.view()).is_empty());
        let mut all = events(&loaded.log);
        let mut want = saves.last().unwrap().3.clone();
        all.sort();
        want.sort();
        prop_assert_eq!(all, want);
    }

    /// A chunk syncs a log behind as `pull` does, and applying it again
    /// adds nothing.
    #[test]
    fn a_chunk_syncs_like_pull(acts in acts(), split in any::<prop::sample::Index>()) {
        let (bytes, _) = run(&acts, chunk::LIMIT);
        let full = open::<char>(&bytes).unwrap().log;
        if full.is_empty() {
            return Ok(());
        }
        // A replica that has a prefix of the events, numbered its own way:
        // pulled from a log holding just that prefix.
        let k = split.index(full.len() + 1);
        let mut prefix_bytes = Vec::new();
        full.view().encode_chunk(0..k, &mut prefix_bytes);
        let mut behind: OpLog<char> = OpLog::new();
        behind.agent("someone else");
        behind.decode_chunk(&prefix_bytes).unwrap();
        let mut pulled = behind.clone();
        pulled.pull(full.view());

        let mut chunk = Vec::new();
        full.view().encode_chunk(k..full.len(), &mut chunk);
        prop_assert_eq!(behind.decode_chunk(&chunk).unwrap(), full.len() - k);
        prop_assert_eq!(events(&behind), events(&pulled));
        prop_assert_eq!(behind.decode_chunk(&chunk).unwrap(), 0, "again: nothing new");
    }

    /// Any bytes at all, alone or after what's good: an error or a result,
    /// never a panic.
    #[test]
    fn garbage_never_panics(bytes in prop::collection::vec(any::<u8>(), 0..200)) {
        let _ = open::<char>(&bytes);
        let mut some = run(&[], chunk::LIMIT).0;
        some.extend(&bytes);
        let _ = open::<char>(&some);
        let mut log: OpLog<char> = OpLog::new();
        let _ = log.decode_chunk(&bytes);
    }
}

/// A chunk that refers to events the log doesn't have adds nothing.
#[test]
fn a_chunk_needs_what_came_before() {
    let mut a: OpLog<char> = OpLog::new();
    let alice = a.agent("alice");
    let v = a.add_insert(None, alice, &[], 0, "hello".chars());
    a.add_insert(None, alice, &v, 5, " world".chars());
    let mut chunk = Vec::new();
    a.view().encode_chunk(5..a.len(), &mut chunk);
    let mut empty: OpLog<char> = OpLog::new();
    assert!(empty.decode_chunk(&chunk).is_err());
    assert!(empty.is_empty(), "nothing added");
}

/// One writer's typing, in several chunks, opened with another's between
/// them: its letters are no longer numbered one after another, and what a
/// delete across them removed is still right.
#[test]
fn a_run_split_by_another_writer() {
    let mut log: OpLog<char> = OpLog::new();
    let (a, b) = (log.agent("a"), log.agent("b"));
    let letters: String = (0..600).map(|k| char::from(b'a' + (k * k % 26) as u8)).collect();
    let v = log.add_insert(None, a, &[], 0, letters.chars());
    let w = log.add_insert(None, b, &[], 0, "someone else".chars());
    let v = log.union(&v, &w);
    let mut books = Accountant::new();
    let mut doc = Vec::new();
    for change in books.merge(log.view(), &v) {
        change.apply(&mut doc);
    }
    // Forward from one place, and backspacing from another.
    let mut v = log.add_delete(None, a, &v, 100..250);
    for at in (300..420).rev() {
        v = log.add_delete(None, a, &v, at..at + 1);
    }
    for change in books.merge(log.view(), &v) {
        change.apply(&mut doc);
    }
    let mut chunks = log.view().chunks(&[], &[0..600], 200);
    assert!(chunks.len() > 2, "a's come in several");
    chunks.splice(1..1, log.view().chunks(&[], &[600..612], 200));
    chunks.extend(log.view().chunks(&[], &[612..log.len()], 200));
    chunks.extend(log.view().state_chunks(&[], doc.iter().copied(), &books, 200));
    let back = open::<char>(&chunks.concat()).unwrap();
    assert_eq!((back.refused, &back.items), (0, &doc));
    let name = |log: &OpLog<char>, lv: Lv| {
        let e = log.view().event(lv);
        (log.agent_name(e.agent).to_string(), e.seq)
    };
    let removed = |log: &OpLog<char>, books: &Accountant| {
        let of = |lv| Some((name(log, lv), name(log, books.identities().removed(lv)?)));
        (0..log.len()).filter_map(of).collect::<std::collections::BTreeMap<_, _>>()
    };
    assert_eq!(removed(&log, &books).len(), 270);
    assert_eq!(removed(&back.log, &back.books), removed(&log, &books));
}

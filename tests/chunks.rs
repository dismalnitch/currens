//! What a document gives out and takes in (#121): chunks, in any order, any
//! number of times, of any size, and what's asked for when some are missing.

#![allow(unused_must_use)]

use currens::OpLog;
use currens::chunk::{self, ChunkError, Holds, Inbox, Span, answering, label, labels};
use currens::codec::crc32c;
use currens::text::{Doc, MapId, Value};
use proptest::prelude::*;

mod common;
use common::{all, edit, sync, text};

/// Two people's document, with one of everything, each writing while the
/// other isn't looking.
fn made(acts: &[(bool, u8, usize, usize, i64)], limit: usize) -> Doc {
    // Set up by someone else, so nobody's undo takes it away.
    let mut setup = Doc::new("setup");
    setup.set_id(b"a book");
    setup.set_list(MapId::ROOT, "list").unwrap();
    setup.set_tree(MapId::ROOT, "tree").unwrap();
    setup.set_text(MapId::ROOT, "side").unwrap();
    let mut a = Doc::new_for("ana@phone", "ana");
    let mut b = Doc::new_for("bo@desk", "bo");
    sync(&mut setup, &mut a);
    sync(&mut setup, &mut b);
    for (n, &(who, what, x, y, z)) in acts.iter().enumerate() {
        let d = if who { &mut a } else { &mut b };
        d.set_label((n % 5 == 0).then_some("page"));
        match what {
            18 => drop(d.undo()),
            19 => drop(d.redo()),
            _ => edit(d, what, x, y, z),
        }
        if n % 7 == 6 {
            sync(&mut a, &mut b);
        }
    }
    sync(&mut a, &mut b);
    a.set_chunk_limit(limit);
    a
}

fn acts(most: usize) -> impl Strategy<Value = Vec<(bool, u8, usize, usize, i64)>> {
    prop::collection::vec((any::<bool>(), 0u8..20, any::<usize>(), any::<usize>(), 0i64..5), 0..most)
}

/// The same document, history and all.
fn assert_same(a: &Doc, b: &Doc) {
    assert_eq!(all(a), all(b));
    assert_eq!(a.history().len(), b.history().len());
    assert!(b.needs().is_empty() && b.unmerged().is_empty());
    let (mine, theirs) = (label(&a.hello()).unwrap().0, label(&b.hello()).unwrap().0);
    let sorted = |mut e: Vec<Span>| {
        e.sort();
        e
    };
    assert_eq!(sorted(mine.edits), sorted(theirs.edits));
    assert!(a.since(&b.hello()).unwrap().is_empty(), "nothing it lacks, no step's end either");
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 200, ..ProptestConfig::default() })]

    /// A document's chunks in any order, some of them twice, one at a time
    /// or many end to end, make the same document.
    #[test]
    fn any_order_and_repeats(
        acts in acts(40),
        limit in prop_oneof![100usize..400, 400usize..3000, Just(chunk::LIMIT)],
        order in prop::collection::vec(any::<prop::sample::Index>(), 0..40),
        again in prop::collection::vec(any::<prop::sample::Index>(), 0..4),
        together in 1usize..4,
    ) {
        let a = made(&acts, limit);
        let mut chunks = a.since(&[]).unwrap();
        for c in &chunks {
            prop_assert_eq!(label(c).unwrap().1, c.len());
            if limit >= 400 {
                prop_assert!(c.len() <= limit, "{} bytes, of {limit}", c.len());
            }
        }
        for i in again {
            chunks.push(chunks[i.index(chunks.len())].clone());
        }
        for i in order {
            let c = chunks.remove(i.index(chunks.len()));
            chunks.push(c);
        }
        let mut b = Doc::new("reader");
        for some in chunks.chunks(together) {
            let got = b.receive(&some.concat()).unwrap();
            prop_assert_eq!(got.refused, 0);
        }
        prop_assert_eq!(b.id(), b"a book");
        assert_same(&a, &b);
    }

    /// What's new since any point is all another replica at that point
    /// needs; and the edits its chunks' labels say are the ones they hold.
    #[test]
    fn since_a_point(before in acts(20), after in acts(20), limit in 200usize..3000) {
        let mut a = made(&before, limit);
        let point = a.hello();
        let mut b = Doc::new("reader");
        b.receive(&a.since(&[]).unwrap().concat()).unwrap();
        for (_, what, x, y, z) in after {
            match what {
                18 => drop(a.undo()),
                19 => drop(a.redo()),
                _ => edit(&mut a, what, x, y, z),
            }
        }
        let new = a.since(&point).unwrap();
        b.receive(&new.concat()).unwrap();
        assert_same(&a, &b);
    }

    /// With some of a document's chunks missing, it asks for edits, and
    /// the chunks whose labels answer that are enough, however long it
    /// takes.
    #[test]
    fn what_it_needs_is_enough(
        acts in acts(40),
        limit in 200usize..1500,
        given in prop::collection::vec(any::<bool>(), 60),
    ) {
        let a = made(&acts, limit);
        let store = a.since(&[]).unwrap();
        let labels: Vec<_> = store.iter().map(|c| label(c).unwrap().0).collect();
        let mut b = Doc::new("reader");
        for (c, _) in store.iter().zip(&given).filter(|(_, g)| **g) {
            b.receive(c).unwrap();
        }
        let mut rounds = 0;
        while !b.needs().is_empty() {
            let some = answering(&labels, &b.needs());
            prop_assert!(!some.is_empty());
            for i in some {
                b.receive(&store[i]).unwrap();
            }
            rounds += 1;
            prop_assert!(rounds < 100);
        }
        prop_assert!(b.unmerged().is_empty());
        // The rest it couldn't know of.
        b.receive(&store.concat()).unwrap();
        assert_same(&a, &b);
    }

    /// Whatever a chunk's body says, with a good checksum on it: an error
    /// or a result, never a panic, and an error changes nothing. In the
    /// history alone: what an edit says it does is only checked by merging.
    #[test]
    fn nonsense_with_a_good_checksum(
        acts in acts(12),
        limit in 100usize..2000,
        at in any::<prop::sample::Index>(),
        which in any::<prop::sample::Index>(),
        to in any::<u8>(),
    ) {
        let a = made(&acts, limit);
        let mut chunks = a.since(&[]).unwrap();
        chunks.push(a.hello());
        let c = which.get(&chunks);
        let mut c = c[..c.len() - 4].to_vec();
        let i = 8 + at.index(c.len() - 8);
        c[i] = to;
        let crc = crc32c(&c);
        c.extend(crc.to_le_bytes());
        let mut empty: OpLog<char> = OpLog::new();
        let mut full: OpLog<char> = OpLog::new();
        Inbox::default().receive(&mut full, &a.since(&[]).unwrap().concat()).unwrap();
        for log in [&mut empty, &mut full] {
            let mut inbox = Inbox::default();
            let was = log.len();
            if inbox.receive(log, &c).is_err() {
                prop_assert_eq!(log.len(), was);
            }
            let _ = inbox.needs(log.view());
            if let Ok((l, _)) = label(&c) {
                log.view().chunks_since(&[], Some(&l), 500);
            }
        }
    }
}

/// One edit too big for a chunk comes in parts, each saying which edit it's
/// a part of.
#[test]
fn an_edit_bigger_than_a_chunk() {
    let mut a = Doc::new("a");
    a.set(MapId::ROOT, "small", Value::Int(1));
    let big = "né ".repeat(60_000);
    let sent = a.set(MapId::ROOT, "big", Value::Str(big.clone())).unwrap().send.unwrap();
    a.set(MapId::ROOT, "after", Value::Int(2));
    for limit in [chunk::LIMIT, 5000] {
        a.set_chunk_limit(limit);
        let mut chunks = a.since(&[]).unwrap();
        assert!(chunks.iter().all(|c| c.len() <= limit));
        let parts = chunks.iter().filter(|c| label(c).unwrap().0.part.is_some()).count();
        assert!(parts > 240_000 / limit);
        chunks.reverse();
        let last = chunks.pop().unwrap();
        let mut b = Doc::new("b");
        for c in &chunks {
            b.receive(c).unwrap();
        }
        assert_eq!(b.needs(), [Span::new("a", 0..1)]);
        b.receive(&last).unwrap();
        assert_same(&a, &b);
        // One part missing: the edit is asked for, by its number.
        let mut b = Doc::new("b");
        for (i, c) in a.since(&[]).unwrap().iter().enumerate() {
            if i != 2 {
                b.receive(c).unwrap();
            }
        }
        assert_eq!(b.needs(), [Span::new("a", 1..2)]);
        assert_eq!(b.unmerged(), [Span::new("a", 2..3)]);
        // Cut to another size, it's still the same edit.
        a.set_chunk_limit(3000);
        b.receive(&a.since(&[]).unwrap().concat()).unwrap();
        assert_same(&a, &b);
    }
    // A part that comes again while the edit's held is nothing new.
    let mut b = Doc::new("b");
    a.set_chunk_limit(5000);
    let chunks = a.since(&[]).unwrap();
    for c in chunks[1..].iter().chain(&chunks[1..3]) {
        b.receive(c).unwrap();
    }
    assert_eq!(b.needs(), [Span::new("a", 0..1)]);
    b.receive(&chunks[0]).unwrap();
    assert!(b.append(false).len() < 300_000, "what's held no longer isn't stored again");
    assert_same(&a, &b);
    // Sent again to say it ended a step, it's taken in for that.
    let mut c = Doc::new("c");
    let mut b = Doc::new("b");
    c.begin_group();
    b.receive(&c.set(MapId::ROOT, "big", Value::Str(big)).unwrap().send.unwrap());
    let end = c.end_group().send.unwrap();
    assert!(labels(&end).count() > 1);
    assert_eq!(b.history().len(), 0);
    b.receive(&end).unwrap();
    assert_same(&c, &b);
    // As it was sent when it was made.
    let mut b = Doc::new("b");
    b.receive(&sent).unwrap();
    assert!(labels(&sent).count() > 1);
    assert_eq!(b.needs(), [Span::new("a", 0..1)]);
}

/// Edits that follow what can't be had are held, not merged and not
/// dropped; if it comes after all, they're merged.
#[test]
fn what_cant_be_had() {
    let mut a = Doc::new("craig");
    let first = a.content_mut().insert(0, "one ").unwrap().send.unwrap();
    let second = a.content_mut().insert(4, "two ").unwrap().send.unwrap();
    let third = a.content_mut().insert(8, "three").unwrap().send.unwrap();
    let mut b = Doc::new("me");
    b.content_mut().insert(0, "mine");
    let got = b.receive(&third).unwrap();
    assert!(got.changes.is_empty());
    assert_eq!(got.reply.len(), 1, "it says what it has");
    assert_eq!(b.needs(), [Span::new("craig", 0..8)]);
    assert_eq!(b.unmerged(), [Span::new("craig", 8..13)]);
    b.receive(&second).unwrap();
    assert_eq!(b.needs(), [Span::new("craig", 0..4)]);
    b.cant_get(&b.needs());
    assert!(b.needs().is_empty());
    assert_eq!(b.unmerged(), [Span::new("craig", 4..13)]);
    // It's a document like any other all the while.
    b.content_mut().insert(4, "!");
    assert_eq!(text(&b), "mine!");
    b.receive(&first).unwrap();
    assert!(b.unmerged().is_empty());
    assert!(text(&b).contains("one two three") && text(&b).contains("mine!"));
}

/// Undo that comes to a step whose end isn't here does nothing but ask for
/// it; pressed again once it's here, it goes on.
#[test]
fn undo_waits_for_a_step_it_hasnt_got() {
    let one = || {
        let [mut phone, mut pad, mut desk] = ["phone", "pad", "desk"].map(|d| Doc::new_for(&format!("ana@{d}"), "ana"));
        // One step on the phone: its edits come to the desk, its end is
        // lost on the way. The pad has it all, and makes another.
        phone.begin_group();
        for key in ["k", "j"] {
            let sent = phone.set(MapId::ROOT, key, Value::Int(1)).unwrap().send.unwrap();
            desk.receive(&sent).unwrap();
        }
        let end = phone.end_group().send.unwrap();
        sync(&mut phone, &mut pad);
        let sent = pad.set(MapId::ROOT, "k", Value::Int(2)).unwrap().send.unwrap();
        desk.receive(&sent).unwrap();
        assert_eq!(desk.needs(), [Span::new("ana@phone", 1..2)]);
        desk.undo().expect("the pad's step is all here");
        assert!(desk.undo().is_none(), "the phone's isn't");
        assert_eq!(desk.needs(), [Span::new("ana@phone", 1..2)]);
        (pad, desk, end)
    };
    let (_, mut desk, end) = one();
    desk.receive(&end).unwrap();
    assert!(desk.needs().is_empty());
    desk.undo().expect("now it is");
    assert!(desk.get(MapId::ROOT, "k").is_none() && desk.get(MapId::ROOT, "j").is_none());
    // Syncing brings it without being asked.
    let (mut pad, mut desk, _) = one();
    sync(&mut pad, &mut desk);
    assert!(desk.needs().is_empty());
    desk.undo().expect("now it is");
    // If it can't be had, undo stops there, and new steps are undone.
    let (_, mut desk, _) = one();
    desk.cant_get(&desk.needs());
    assert!(desk.needs().is_empty());
    assert!(desk.undo().is_none());
    desk.set(MapId::ROOT, "new", Value::Int(1));
    desk.undo().unwrap();
    assert!(desk.get(MapId::ROOT, "new").is_none());
}

/// A step not here might be the one to undo or redo next, so neither goes
/// round it to another.
#[test]
fn undo_doesnt_go_round_a_step_it_hasnt_got() {
    let [mut phone, mut pad, mut desk] = ["phone", "pad", "desk"].map(|d| Doc::new_for(&format!("ana@{d}"), "ana"));
    desk.set(MapId::ROOT, "d", Value::Int(1));
    desk.set(MapId::ROOT, "e", Value::Int(1));
    sync(&mut desk, &mut pad);
    phone.begin_group();
    desk.receive(&phone.set(MapId::ROOT, "p", Value::Int(1)).unwrap().send.unwrap()).unwrap();
    let end = phone.end_group().send.unwrap();
    sync(&mut phone, &mut pad);
    // The pad undoes the desk's latest.
    desk.receive(&pad.undo().unwrap().send.unwrap()).unwrap();
    assert!(desk.get(MapId::ROOT, "e").is_none());
    assert_eq!(desk.needs(), [Span::new("ana@phone", 0..1)]);
    assert!(desk.undo().is_none() && desk.redo().is_none());
    desk.receive(&end).unwrap();
    desk.redo().unwrap();
    assert!(desk.get(MapId::ROOT, "e").is_some());
    for key in ["e", "p", "d"] {
        desk.undo().unwrap();
        assert!(desk.get(MapId::ROOT, key).is_none(), "{key}");
    }
}

#[test]
fn a_chunk_of_another_document_is_refused() {
    let mut a = Doc::new("a");
    assert!(a.set_id(b"one") && a.set_id(b"one") && !a.set_id(b"two"));
    a.content_mut().insert(0, "hi");
    let mut b = Doc::new("b");
    b.set_id(b"two");
    let all = a.since(&[]).unwrap().concat();
    assert_eq!(b.receive(&all), Err(ChunkError::WrongDocument));
    assert_eq!(b.receive(&a.hello()), Err(ChunkError::WrongDocument));
    assert_eq!(b.since(&a.hello()), Err(ChunkError::WrongDocument));
    // One with no id takes the first it sees, and not another after.
    let mut c = Doc::new("c");
    let mixed = [all.clone(), b.hello()].concat();
    assert_eq!(c.receive(&mixed), Err(ChunkError::WrongDocument));
    assert!(c.id().is_empty() && !c.has_content());
    c.receive(&all).unwrap();
    assert_eq!(c.id(), b"one");
}

/// Whole chunks around damage, kinds and versions not known here: labels
/// step over all of them; a replica takes in kinds it doesn't know as
/// nothing, and refuses the rest.
#[test]
fn what_it_cant_read() {
    let mut a = Doc::new("a");
    let one = a.content_mut().insert(0, "one").unwrap().send.unwrap();
    let two = a.content_mut().insert(3, "two").unwrap().send.unwrap();
    let fixed = |at: usize, to: u8| {
        let mut c = one[..one.len() - 4].to_vec();
        c[at] = to;
        let crc = crc32c(&c);
        c.extend(crc.to_le_bytes());
        c
    };
    let (version, kind) = (fixed(7, 2), fixed(8, 200));
    assert_eq!(label(&version), Err(ChunkError::Version(2)));
    assert_eq!(label(&kind).unwrap().0.holds, Holds::Unknown);
    let mut damaged = one.clone();
    damaged[20] ^= 1;
    assert_eq!(label(&damaged), Err(ChunkError::Damaged));
    assert_eq!(label(&one[..one.len() - 1]), Err(ChunkError::Damaged));
    assert_eq!(label(b"nope"), Err(ChunkError::NotAChunk));
    let lot = [&b"junk"[..], &one, &damaged, &version, &kind, b"CURRENS", &two].concat();
    let found: Vec<(Vec<Span>, Holds)> = labels(&lot).map(|(l, _)| (l.edits, l.holds)).collect();
    let want = [
        (vec![Span::new("a", 0..3)], Holds::Edits),
        (vec![], Holds::Unknown),
        (vec![Span::new("a", 3..6)], Holds::Edits),
    ];
    assert_eq!(found, want);
    let mut b = Doc::new("b");
    for bad in [&lot, &damaged, &version, &[one.clone(), version.clone()].concat()] {
        assert!(b.receive(bad).is_err());
        assert!(!b.has_content());
    }
    b.receive(&[one, kind, two].concat()).unwrap();
    assert_eq!(text(&b), "onetwo");
}

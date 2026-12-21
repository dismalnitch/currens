//! currens::text, as an editor uses it: local edits in bytes, replicas
//! talking in messages, anchors, sections, files.
//!
//! Each replica here has an "editor": a plain `String` kept up to date
//! only from the edits the replica hands back, as an editor's layout
//! would be. It must always read as the text does.

use currens::text::{Anchor, BadMessage, Edit, Doc, TextError};
use proptest::prelude::*;

/// A replica and its editor's copy of the text.
struct Replica {
    text: Doc,
    editor: String,
}

impl Replica {
    fn new(name: &str) -> Self {
        Replica {
            text: Doc::new(name),
            editor: String::new(),
        }
    }

    fn apply(&mut self, edits: Vec<Edit>) {
        for edit in edits {
            apply(&mut self.editor, &edit);
        }
        assert_eq!(
            self.editor,
            self.text.content().map_or(String::new(), |t| t.to_string()),
            "the edits are the text's"
        );
    }
}

fn apply(s: &mut String, edit: &Edit) {
    match edit {
        Edit::Insert { at, text } => s.insert_str(*at, text),
        Edit::Delete { range } => {
            s.replace_range(range.clone(), "");
        }
        Edit::Moved { from, to } => hint_fits(s, *from, to),
        Edit::Section { .. } | Edit::Isolates | Edit::Lost { .. } => {}
    }
}

/// A move's hint names places in the text as it is where the hint comes.
fn hint_fits(s: &str, from: usize, to: &std::ops::Range<usize>) {
    assert!(
        !to.is_empty() && to.end <= s.len(),
        "{to:?} in {} bytes",
        s.len()
    );
    assert!(from <= s.len(), "from {from} in {} bytes", s.len());
    for b in [from, to.start, to.end] {
        assert!(s.is_char_boundary(b), "{b} in {s:?}");
    }
}

/// Sends everything each has to the other until neither has more to say.
fn sync(a: &mut Replica, b: &mut Replica) {
    let mut to_b = vec![a.text.hello()];
    let mut to_a = vec![b.text.hello()];
    for _ in 0..20 {
        if to_a.is_empty() && to_b.is_empty() {
            return;
        }
        for m in std::mem::take(&mut to_b) {
            let got = b.text.receive(&m).unwrap();
            to_a.extend(got.reply);
            b.apply(got.changes.content);
        }
        for m in std::mem::take(&mut to_a) {
            let got = a.text.receive(&m).unwrap();
            to_b.extend(got.reply);
            a.apply(got.changes.content);
        }
    }
    panic!("they kept talking");
}

/// Applies `edits` to `r`'s editor, one by one: the text of each
/// [`Edit::Lost`]'s ranges, read as the editor stood when it came.
fn hearing_losses(r: &mut Replica, edits: Vec<Edit>) -> Vec<Vec<String>> {
    let mut heard = Vec::new();
    for edit in edits {
        if let Edit::Lost { ranges } = &edit {
            heard.push(ranges.iter().map(|g| r.editor[g.clone()].to_string()).collect());
        }
        apply(&mut r.editor, &edit);
    }
    assert_eq!(r.editor, r.text.content().unwrap().to_string(), "the edits are the text's");
    heard
}

/// [`sync`], hearing what each side lost.
fn sync_hearing(a: &mut Replica, b: &mut Replica) -> (Vec<Vec<String>>, Vec<Vec<String>>) {
    let (mut heard_a, mut heard_b) = (Vec::new(), Vec::new());
    let mut to_b = vec![a.text.hello()];
    let mut to_a = vec![b.text.hello()];
    while !to_a.is_empty() || !to_b.is_empty() {
        for m in std::mem::take(&mut to_b) {
            let got = b.text.receive(&m).unwrap();
            to_a.extend(got.reply);
            heard_b.extend(hearing_losses(b, got.changes.content));
        }
        for m in std::mem::take(&mut to_a) {
            let got = a.text.receive(&m).unwrap();
            to_b.extend(got.reply);
            heard_a.extend(hearing_losses(a, got.changes.content));
        }
    }
    (heard_a, heard_b)
}

/// Two moves that cross, made at the same time. A move is a delete and an
/// insert (#68), so nothing is dropped: what both moved ("CCC.") shows
/// twice, the same everywhere, and no move is lost.
#[test]
fn crossing_moves_keep_both() {
    let (mut a, mut b) = (Replica::new("a"), Replica::new("b"));
    let e = a.text.content_mut().insert(0, "AAA.BBB.CCC.DDD.").unwrap();
    a.apply(e.content);
    sync(&mut a, &mut b);
    let e = a.text.content_mut().move_text(0..12, 16).unwrap();
    a.apply(e.content);
    let e = b.text.content_mut().move_text(8..16, 0).unwrap();
    b.apply(e.content);
    let (heard_a, heard_b) = sync_hearing(&mut a, &mut b);
    assert_eq!(a.text.content().unwrap().to_string(), "CCC.DDD.AAA.BBB.CCC.");
    assert_eq!(b.text.content().unwrap().to_string(), a.text.content().unwrap().to_string());
    assert!(heard_a.is_empty() && heard_b.is_empty(), "nothing lost");
}

/// A section mark that loses to a later one made at the same time is
/// heard as lost too, at its character.
#[test]
fn a_dropped_section_mark_says_where_it_is() {
    let (mut a, mut b) = (Replica::new("a"), Replica::new("b"));
    let e = a.text.content_mut().insert(0, "Title\nText").unwrap();
    a.apply(e.content);
    sync(&mut a, &mut b);
    let (_, e) = a.text.content_mut().mark_section(0, 1).unwrap();
    a.apply(e.content);
    let (_, e) = b.text.content_mut().mark_section(0, 2).unwrap();
    b.apply(e.content);
    let (heard_a, heard_b) = sync_hearing(&mut a, &mut b);
    assert_eq!(a.text.content().unwrap().sections(), b.text.content().unwrap().sections());
    let all: Vec<_> = heard_a.iter().chain(&heard_b).collect();
    assert!(!all.is_empty(), "someone hears the loss");
    for heard in all {
        assert_eq!(heard, &["T"]);
    }
}

#[test]
fn edits_are_in_bytes() {
    let mut r = Replica::new("me");
    let e = r.text.content_mut().insert(0, "héllo").unwrap();
    r.apply(e.content);
    let e = r.text.content_mut().insert(6, " wörld 🦀").unwrap();
    r.apply(e.content);
    assert_eq!(r.text.content().unwrap().to_string(), "héllo wörld 🦀");
    let e = r.text.content_mut().replace(1..3, "e").unwrap();
    r.apply(e.content);
    assert_eq!(r.text.content().unwrap().to_string(), "hello wörld 🦀");
    assert_eq!(
        r.text.content_mut().insert(8, "x"),
        Err(TextError::NotCharBoundary { at: 8 }),
        "inside ö"
    );
    assert_eq!(
        r.text.content_mut().delete(13..15),
        Err(TextError::NotCharBoundary { at: 15 })
    );
    let len = r.text.content().unwrap().len();
    assert_eq!(
        r.text.content_mut().insert(len + 1, "x"),
        Err(TextError::OutOfBounds { at: len + 1, len })
    );
    assert_eq!(
        r.text.content().unwrap().to_string(),
        "hello wörld 🦀",
        "a refused edit changes nothing"
    );
    let e = r.text.content_mut().move_text(0..6, len).unwrap();
    r.apply(e.content);
    assert_eq!(r.text.content().unwrap().to_string(), "wörld 🦀hello ");
}

#[test]
fn two_writers_meet() {
    let (mut a, mut b) = (Replica::new("a"), Replica::new("b"));
    let e = a.text.content_mut().insert(0, "the cat sat").unwrap();
    a.apply(e.content);
    sync(&mut a, &mut b);
    assert_eq!(b.text.content().unwrap().to_string(), "the cat sat");
    // At once: a renames the cat, b adds where it sat.
    let e = a.text.content_mut().replace(4..7, "dog").unwrap();
    a.apply(e.content);
    let e = b.text.content_mut().insert(11, " on the mat").unwrap();
    b.apply(e.content);
    sync(&mut a, &mut b);
    assert_eq!(a.text.content().unwrap().to_string(), "the dog sat on the mat");
    assert_eq!(b.text.content().unwrap().to_string(), a.text.content().unwrap().to_string());
}

/// Two blocks moved into each other while a third writer moves something
/// else (currens#40, when moves were range moves: it overflowed the stack).
/// A move is a delete and an insert now (#68), so each writer's copy is
/// made: everyone reads the same, and nothing is lost.
#[test]
fn moves_into_each_other_beside_a_third() {
    let mut rs = [Replica::new("a"), Replica::new("b"), Replica::new("c")];
    let e = rs[0].text.content_mut().insert(0, "AAAA.BBBB.CC.").unwrap();
    rs[0].apply(e.content);
    let [a, b, c] = &mut rs;
    sync(a, b);
    sync(a, c);
    let e = a.text.content_mut().move_text(0..5, 7).unwrap();
    a.apply(e.content);
    let e = b.text.content_mut().move_text(5..10, 2).unwrap();
    b.apply(e.content);
    let e = c.text.content_mut().move_text(10..13, 0).unwrap();
    c.apply(e.content);
    sync(a, b);
    sync(b, c);
    sync(a, c);
    for r in [&a, &b, &c] {
        assert_eq!(r.text.content().unwrap().to_string(), "CC.BBBB.AAAA.");
    }
}

/// Typing in a paragraph while someone else moves it: a move is a delete
/// and an insert (#68), so the typing isn't lost, and stays where the
/// paragraph was, for the editor to point out.
#[test]
fn typing_in_a_moved_paragraph_stays_where_it_was() {
    let (mut a, mut b) = (Replica::new("a"), Replica::new("b"));
    let e = a.text.content_mut().insert(0, "One.\nTwo.\n").unwrap();
    a.apply(e.content);
    sync(&mut a, &mut b);
    let e = a.text.content_mut().move_text(5..10, 0).unwrap();
    a.apply(e.content);
    assert_eq!(a.text.content().unwrap().to_string(), "Two.\nOne.\n");
    let e = b.text.content_mut().insert(8, "!!").unwrap();
    b.apply(e.content);
    assert_eq!(b.text.content().unwrap().to_string(), "One.\nTwo!!.\n");
    sync(&mut a, &mut b);
    assert_eq!(a.text.content().unwrap().to_string(), "Two.\nOne.\n!!");
    assert_eq!(b.text.content().unwrap().to_string(), a.text.content().unwrap().to_string());
}

#[test]
fn anchors_stay_put() {
    let (mut a, mut b) = (Replica::new("a"), Replica::new("b"));
    let e = a.text.content_mut().insert(0, "abcdef").unwrap();
    a.apply(e.content);
    sync(&mut a, &mut b);
    // a's caret between "c" and "d"; a selection end at the end.
    let caret: Anchor = a.text.content_mut().anchor(3).unwrap();
    let end = a.text.content_mut().anchor(6).unwrap();
    let start = a.text.content_mut().anchor(0).unwrap();
    let e = b.text.content_mut().insert(0, "XYZ").unwrap();
    b.apply(e.content);
    let e = b.text.content_mut().move_text(3..6, 9).unwrap();
    b.apply(e.content);
    sync(&mut a, &mut b);
    assert_eq!(a.text.content().unwrap().to_string(), "XYZdefabc");
    assert_eq!(
        a.text.content().unwrap().position(&caret),
        Some(3),
        "before d, wherever it went"
    );
    assert_eq!(a.text.content().unwrap().position(&end), Some(6), "after f");
    // b deletes "d": the caret goes to just after "c".
    let e = b.text.content_mut().delete(3..4).unwrap();
    b.apply(e.content);
    sync(&mut a, &mut b);
    assert_eq!(a.text.content().unwrap().to_string(), "XYZefabc");
    assert_eq!(a.text.content().unwrap().position(&caret), Some(8), "after c, at the end");
    assert_eq!(a.text.content().unwrap().position(&start), Some(5), "before a");
    a.text.content_mut().release(caret);
    a.text.content_mut().release(end);
    a.text.content_mut().release(start);
}

#[test]
fn sections_are_marks() {
    let (mut a, mut b) = (Replica::new("a"), Replica::new("b"));
    let e = a.text.content_mut().insert(0, "Intro\nbody\nMore\nend\n").unwrap();
    a.apply(e.content);
    let (intro, e) = a.text.content_mut().mark_section(0, 1).unwrap();
    a.apply(e.content);
    let (more, e) = a.text.content_mut().mark_section(11, 1).unwrap();
    a.apply(e.content);
    assert_eq!(a.text.content().unwrap().section_range(intro), Some(0..11));
    assert_eq!(a.text.content().unwrap().section_range(more), Some(11..20));
    sync(&mut a, &mut b);
    let levels: Vec<(usize, u8)> = b.text.content().unwrap().sections().iter().map(|s| (s.at, s.level)).collect();
    assert_eq!(levels, vec![(0, 1), (11, 1)]);
    // b moves "More" to the top; a's ids still name the same sections.
    let more_there = b.text.content().unwrap().sections()[1].id;
    let e = b.text.content_mut().move_section(more_there, 0).unwrap();
    b.apply(e.content);
    sync(&mut a, &mut b);
    assert_eq!(a.text.content().unwrap().to_string(), "More\nend\nIntro\nbody\n");
    assert_eq!(a.text.content().unwrap().section_range(more), Some(0..9));
    assert_eq!(a.text.content().unwrap().section_range(intro), Some(9..20));
}

/// A section marked elsewhere arrives as an edit.
#[test]
fn a_remote_section_arrives_as_an_edit() {
    let (mut a, mut b) = (Replica::new("a"), Replica::new("b"));
    let e = a.text.content_mut().insert(0, "Title\ntext").unwrap();
    a.apply(e.content);
    sync(&mut a, &mut b);
    let _ = a.text.content_mut().mark_section(0, 2).unwrap();
    let got = b
        .text
        .receive(&a.text.receive(&b.text.hello()).unwrap().reply[0])
        .unwrap();
    assert!(
        got.changes.content.iter().any(|e| matches!(
            e,
            Edit::Section {
                at: Some(0),
                level: 2,
                ..
            }
        )),
        "{:?}",
        got.changes.content
    );
}

#[test]
fn a_bad_message_changes_nothing() {
    let mut a = Replica::new("a");
    let e = a.text.content_mut().insert(0, "hi").unwrap();
    a.apply(e.content);
    let mut m = a.text.hello();
    m[2] ^= 0xff;
    assert_eq!(a.text.receive(&m), Err(BadMessage));
    assert_eq!(a.text.receive(b"nonsense"), Err(BadMessage));
    assert_eq!(a.text.content().unwrap().to_string(), "hi");
}

#[test]
fn files_keep_everything() {
    let (mut a, mut b) = (Replica::new("a"), Replica::new("b"));
    let e = a.text.content_mut().insert(0, "first draft").unwrap();
    a.apply(e.content);
    let mut file = Vec::new();
    a.text.save(&mut file);
    let e = a.text.content_mut().replace(0..5, "second").unwrap();
    a.apply(e.content);
    let (title, _) = a.text.content_mut().mark_section(0, 1).unwrap();
    a.text.save(&mut file);
    // Opened again, on another day: the text, its sections, its history.
    let mut again = Replica::new("a");
    again.text = Doc::open("a", &file).unwrap();
    again.editor = again.text.content().unwrap().to_string();
    assert_eq!(again.text.content().unwrap().to_string(), "second draft");
    assert_eq!(again.text.content().unwrap().sections().len(), 1);
    assert_eq!(again.text.content().unwrap().section_range(title), Some(0..12));
    // And it syncs, with all of it.
    sync(&mut again, &mut b);
    assert_eq!(b.text.content().unwrap().to_string(), "second draft");
    let e = again.text.content_mut().insert(12, "!").unwrap();
    again.apply(e.content);
    again.text.save(&mut file);
    assert_eq!(Doc::open("a", &file).unwrap().content().unwrap().to_string(), "second draft!");
    assert!(Doc::open("a", b"not a file").is_err());
    // The text alone reads from the last save, without the history; a
    // replica that merged the other's edits writes one that reads too.
    assert_eq!(Doc::saved_content(&file).as_deref(), Some("second draft!"));
    sync(&mut again, &mut b);
    let mut theirs = Vec::new();
    b.text.save(&mut theirs);
    assert_eq!(Doc::saved_content(&theirs), Some(b.text.content().unwrap().to_string()));
    assert_eq!(Doc::saved_content(b"not a file"), None);
}

// ---- Many writers, a bad network ----

#[derive(Clone, Debug)]
enum Act<I = prop::sample::Index> {
    Insert(usize, I, String),
    Delete(usize, I, I),
    Move(
        usize,
        I,
        I,
        I,
    ),
    Mark(usize, I, u8),
    /// A replica says hello to another.
    Hello(usize, usize),
    /// A message in flight arrives (or arrives again, if `keep`).
    Deliver(I, bool),
    /// A message in flight is lost.
    Drop(I),
}

/// Picks one of `len` things: at random in a run, or as written in a
/// pinned case.
trait Pick {
    fn pick(&self, len: usize) -> usize;
}

impl Pick for prop::sample::Index {
    fn pick(&self, len: usize) -> usize {
        self.index(len)
    }
}

impl Pick for usize {
    fn pick(&self, len: usize) -> usize {
        assert!(*self < len, "a pinned case picks one of the {len}");
        *self
    }
}

fn acts() -> impl Strategy<Value = Vec<Act>> {
    let text = prop::collection::vec(
        prop::sample::select(vec!["a", "b", "é", "🦀", "\n", " "]),
        1..4,
    )
    .prop_map(|v| v.concat());
    let act = prop_oneof![
        4 => (0..3usize, any::<prop::sample::Index>(), text).prop_map(|(r, p, t)| Act::Insert(r, p, t)),
        2 => (0..3usize, any::<prop::sample::Index>(), any::<prop::sample::Index>()).prop_map(|(r, a, b)| Act::Delete(r, a, b)),
        2 => (0..3usize, any::<prop::sample::Index>(), any::<prop::sample::Index>(), any::<prop::sample::Index>())
            .prop_map(|(r, a, b, t)| Act::Move(r, a, b, t)),
        1 => (0..3usize, any::<prop::sample::Index>(), 0u8..3).prop_map(|(r, p, l)| Act::Mark(r, p, l)),
        3 => (0..3usize, 0..3usize).prop_map(|(a, b)| Act::Hello(a, b)),
        6 => (any::<prop::sample::Index>(), any::<bool>()).prop_map(|(i, k)| Act::Deliver(i, k)),
        1 => any::<prop::sample::Index>().prop_map(Act::Drop),
    ];
    prop::collection::vec(act, 1..80)
}

/// `PROPTEST_CASES`, if it's set, or `default`.
fn cases(default: u32) -> u32 {
    std::env::var("PROPTEST_CASES")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(default)
}

/// [`acts`] with the moves taken out: plain text, section marks and the
/// bad network, so a failure here can't be the moves' (#61).
fn acts_without_moves() -> impl Strategy<Value = Vec<Act>> {
    acts().prop_map(|acts| {
        acts.into_iter()
            .filter(|a| !matches!(a, Act::Move(..)))
            .collect()
    })
}

/// The char boundaries of `s`: every byte offset an edit can name.
fn boundaries(s: &str) -> Vec<usize> {
    s.char_indices().map(|(i, _)| i).chain([s.len()]).collect()
}

/// Three replicas editing at once over a network that drops, duplicates
/// and reorders: each editor's copy, kept only from the edits handed back,
/// always reads as its text; and once everything's delivered, all three
/// read the same.
fn converge<I: Pick>(acts: Vec<Act<I>>) -> Result<(), TestCaseError> {
    let mut rs: Vec<Replica> = ["a", "b", "c"].iter().map(|n| Replica::new(n)).collect();
    // In flight: (to, message).
    let mut wire: Vec<(usize, Vec<u8>)> = Vec::new();
    for act in acts {
        match act {
            Act::Insert(r, p, t) => {
                let at = {
                    let bs = boundaries(&rs[r].editor);
                    bs[p.pick(bs.len())]
                };
                let e = rs[r].text.content_mut().insert(at, &t).unwrap();
                rs[r].apply(e.content);
            }
            Act::Delete(r, a, b) => {
                let bs = boundaries(&rs[r].editor);
                let (a, b) = (bs[a.pick(bs.len())], bs[b.pick(bs.len())]);
                let e = rs[r].text.content_mut().delete(a.min(b)..a.max(b)).unwrap();
                rs[r].apply(e.content);
            }
            Act::Move(r, a, b, t) => {
                let bs = boundaries(&rs[r].editor);
                let (a, b, t) = (bs[a.pick(bs.len())], bs[b.pick(bs.len())], bs[t.pick(bs.len())]);
                let e = rs[r].text.content_mut().move_text(a.min(b)..a.max(b), t).unwrap();
                rs[r].apply(e.content);
            }
            Act::Mark(r, p, level) => {
                let bs = boundaries(&rs[r].editor);
                if bs.len() > 1 {
                    let at = bs[p.pick(bs.len() - 1)];
                    let (_, e) = rs[r].text.content_mut().mark_section(at, level).unwrap();
                    rs[r].apply(e.content);
                }
            }
            Act::Hello(a, b) if a != b => wire.push((b, rs[a].text.hello())),
            Act::Hello(..) => {}
            Act::Deliver(i, keep) if !wire.is_empty() => {
                let k = i.pick(wire.len());
                let (to, m) = if keep { wire[k].clone() } else { wire.remove(k) };
                // Who it's from isn't on the wire: answers go to everyone.
                let got = rs[to].text.receive(&m).unwrap();
                rs[to].apply(got.changes.content);
                for reply in got.reply {
                    for other in (0..3).filter(|&o| o != to) {
                        wire.push((other, reply.clone()));
                    }
                }
            }
            Act::Drop(i) if !wire.is_empty() => {
                let k = i.pick(wire.len());
                wire.remove(k);
            }
            _ => {}
        }
    }
    // The network heals.
    for a in 0..3 {
        for b in 0..3 {
            if a != b {
                let (x, y) = if a < b {
                    let (l, r) = rs.split_at_mut(b);
                    (&mut l[a], &mut r[0])
                } else {
                    let (l, r) = rs.split_at_mut(a);
                    (&mut r[0], &mut l[b])
                };
                sync(x, y);
            }
        }
    }
    let texts: Vec<String> = rs.iter().map(|r| r.text.content().map_or(String::new(), |c| c.to_string())).collect();
    prop_assert_eq!(&texts[0], &texts[1]);
    prop_assert_eq!(&texts[1], &texts[2]);
    let sections: Vec<Vec<(usize, u8)>> = rs
        .iter()
        // Headless sections (#19) are each replica's own: one that never
        // showed a heading before it went keeps no place for it.
        .map(|r| {
            r.text
                .content()
                .map_or(Vec::new(), |c| c.sections())
                .iter()
                .filter(|s| s.start == currens::Start::Heading)
                .map(|s| (s.at, s.level))
                .collect()
        })
        .collect();
    prop_assert_eq!(&sections[0], &sections[1]);
    prop_assert_eq!(&sections[1], &sections[2]);
    Ok(())
}

/// Replicas that had seen the same edits read them differently (currens#59):
/// each merge laid records out in the order its window replayed events in,
/// which isn't the same from one replica, or one merge, to the next. A
/// network run, step by step as it went.
#[test]
fn replicas_read_the_same_whatever_order_they_merge_in() {
    use Act::*;
    let steps: Vec<Act<usize>> = vec![
        Hello(0, 1),
        Insert(1, 0, "a".into()),
        Hello(2, 1),
        Deliver(0, false),
        Hello(0, 1),
        Deliver(1, false),
        Hello(0, 1),
        Deliver(1, false),
        Insert(1, 1, "aaa".into()),
        Insert(0, 0, "a".into()),
        Insert(1, 0, "a".into()),
        Insert(0, 0, "aaa".into()),
        Hello(2, 1),
        Drop(0),
        Insert(0, 5, "aaa".into()),
        Move(0, 0, 0, 1),
        Drop(0),
        Insert(2, 0, "a\n".into()),
        Deliver(1, false),
        Insert(1, 3, "\n\nb".into()),
        Deliver(0, false),
        Deliver(2, true),
        Insert(0, 4, "aa".into()),
        Move(0, 4, 1, 7),
        Deliver(1, false),
        Hello(1, 2),
        Deliver(3, true),
        Deliver(4, true),
        Insert(2, 1, "é\n".into()),
        Drop(7),
        Move(0, 1, 15, 18),
        Insert(1, 1, "é\n".into()),
    ];
    converge(steps).unwrap();
}

proptest! {
    // 256 cases, or PROPTEST_CASES for a run at volume (#68).
    #![proptest_config(ProptestConfig::with_cases(cases(256)))]

    /// Three replicas editing at once over a network that drops,
    /// duplicates and reorders: each editor's copy, kept only from the
    /// edits handed back, always reads as its text; and once everything's
    /// delivered, all three read the same.
    #[test]
    fn replicas_converge(acts in acts()) {
        converge(acts)?;
    }
}

proptest! {
    // The default config (256 cases) so `PROPTEST_CASES` can raise it.
    #![proptest_config(ProptestConfig::default())]

    /// The same, with no moves. Every case kept failing on
    /// `queue/divergence` has moves in it; this holds the rest to always
    /// converging, so a failure here is news, not #61. Run it hard with
    /// `PROPTEST_CASES`: on 27 November, 400,000 cases converged.
    #[test]
    fn replicas_converge_without_moves(acts in acts_without_moves()) {
        converge(acts)?;
    }
}

/// One hello is enough: the side that's behind asks for the rest itself.
#[test]
fn one_hello_is_enough() {
    let (mut a, mut b) = (Replica::new("a"), Replica::new("b"));
    let e = a.text.content_mut().insert(0, "from a").unwrap();
    a.apply(e.content);
    let e = b.text.content_mut().insert(0, "from b ").unwrap();
    b.apply(e.content);
    // Only a speaks first; everything after is answers.
    let mut to_b = vec![a.text.hello()];
    let mut to_a: Vec<Vec<u8>> = Vec::new();
    for _ in 0..10 {
        for m in std::mem::take(&mut to_b) {
            let got = b.text.receive(&m).unwrap();
            to_a.extend(got.reply);
            b.apply(got.changes.content);
        }
        for m in std::mem::take(&mut to_a) {
            let got = a.text.receive(&m).unwrap();
            to_b.extend(got.reply);
            a.apply(got.changes.content);
        }
    }
    assert_eq!(a.text.content().unwrap().to_string(), b.text.content().unwrap().to_string());
    assert!(a.text.content().unwrap().to_string().contains("from a") && a.text.content().unwrap().to_string().contains("from b"));
}

/// A message that arrives before what it builds on changes nothing, and
/// asks again; the answer brings everything.
#[test]
fn an_early_message_asks_again() {
    let (mut a, mut b) = (Replica::new("a"), Replica::new("b"));
    let e = a.text.content_mut().insert(0, "one").unwrap();
    a.apply(e.content);
    let first = a.text.receive(&b.text.hello()).unwrap().reply;
    let e = a.text.content_mut().insert(3, " two").unwrap();
    a.apply(e.content);
    // What b would have been missing had it got the first: just " two".
    let mut c = Replica::new("c");
    let got = c.text.receive(&first[0]).unwrap();
    c.apply(got.changes.content);
    let second = a.text.receive(&c.text.hello()).unwrap().reply;
    // b gets the second before the first.
    let got = b.text.receive(&second[0]).unwrap();
    assert!(got.changes.content.is_empty());
    assert_eq!(got.reply.len(), 1, "it asks again");
    let answer = a.text.receive(&got.reply[0]).unwrap();
    let got = b.text.receive(&answer.reply[0]).unwrap();
    b.apply(got.changes.content);
    assert_eq!(b.text.content().unwrap().to_string(), "one two");
}

/// The editor's outline, kept only from the edits, agrees with the text's.
#[test]
fn section_edits_keep_an_outline() {
    use std::collections::BTreeMap;
    let (mut a, mut b) = (Replica::new("a"), Replica::new("b"));
    let e = a.text.content_mut().insert(0, "A\nB\nC\n").unwrap();
    a.apply(e.content);
    sync(&mut a, &mut b);
    let mut outline: BTreeMap<currens::text::SectionId, u8> = BTreeMap::new();
    for (at, level) in [(0, 1), (2, 2), (4, 1), (2, 0)] {
        let (_, edits) = a.text.content_mut().mark_section(at, level).unwrap();
        a.apply(edits.content);
    }
    let got = b
        .text
        .receive(&a.text.receive(&b.text.hello()).unwrap().reply[0])
        .unwrap();
    for e in &got.changes.content {
        if let Edit::Section { section, level, .. } = e {
            if *level == 0 {
                outline.remove(section);
            } else {
                outline.insert(*section, *level);
            }
        }
    }
    b.apply(got.changes.content);
    let want: BTreeMap<_, _> = b.text.content().unwrap().sections().iter().map(|s| (s.id, s.level)).collect();
    assert_eq!(outline, want);
    assert_eq!(want.len(), 2);
}

/// A move, and an insert made inside what it moves at the same time, used
/// to panic the merge: "origins in a loop", in currens's `copies.rs`,
/// with no loop there (currens#59: the check was a limit on the stack, not a
/// loop found). Found by the isolates' two-writer test; nothing here is an
/// isolate.
#[test]
fn a_move_and_an_insert_at_once() {
    fn talk(a: &mut Doc, b: &mut Doc) {
        let mut to_b = vec![a.hello()];
        let mut to_a = vec![b.hello()];
        while !to_a.is_empty() || !to_b.is_empty() {
            let mut next_a = Vec::new();
            for m in to_b.drain(..) {
                next_a.extend(b.receive(&m).unwrap().reply);
            }
            for m in to_a.drain(..) {
                to_b.extend(a.receive(&m).unwrap().reply);
            }
            to_a = next_a;
        }
    }
    let mut a = Doc::new("me");
    let _ = a.content_mut().insert(0, ", בגaaaaaaבגaaaa23aa, bca, aaaבג, aaa")
        .unwrap();
    let mut b = Doc::new("you");
    talk(&mut a, &mut b);
    let _ = b.content_mut().delete(20..28).unwrap();
    let _ = b.content_mut().insert(0, " ").unwrap();
    let _ = b.content_mut().insert(15, "]").unwrap();
    let _ = b.content_mut().insert(0, "[").unwrap();
    let _ = b.content_mut().insert(0, "12").unwrap();
    talk(&mut a, &mut b);
    assert_eq!(a.content().unwrap().to_string(), "12[ , בגaaaaaaב]גaaaaa, aaaבג, aaa");
    let _ = a.content_mut().move_text(0..19, 21).unwrap();
    let _ = b.content_mut().insert(18, " ").unwrap();
    talk(&mut a, &mut b);
    assert_eq!(a.content().unwrap().to_string(), b.content().unwrap().to_string());
}

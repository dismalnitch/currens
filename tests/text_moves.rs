//! Moves as a delete and a paste (#68): the moved text is new
//! characters, and what's on the old ones (carets, marks,
//! kinds) follows them by the paste's lineage, here and on every other
//! replica. Undo brings back the originals, and with them where everything
//! was.

use currens::text::{Edit, Doc};

struct Replica {
    text: Doc,
    editor: String,
    /// The moves hinted: where from, and the text that arrived.
    moved: Vec<(usize, String)>,
}

impl Replica {
    fn new(name: &str) -> Self {
        Replica {
            text: Doc::new(name),
            editor: String::new(),
            moved: Vec::new(),
        }
    }

    fn apply(&mut self, edits: Vec<Edit>) {
        for edit in edits {
            match edit {
                Edit::Insert { at, text } => self.editor.insert_str(at, &text),
                Edit::Delete { range } => self.editor.replace_range(range, ""),
                Edit::Moved { from, to } => {
                    assert!(from <= self.editor.len(), "from {from}");
                    self.moved.push((from, self.editor[to].to_string()));
                }
                Edit::Mark { .. } | Edit::Isolates | Edit::Lost { .. } => {}
            }
        }
        assert_eq!(self.editor, self.text.content().map_or(String::new(), |c| c.to_string()), "the edits are the text's");
    }

    fn type_(&mut self, at: usize, text: &str) {
        let e = self.text.content_mut().insert(at, text).unwrap();
        self.apply(e.content);
    }

    fn move_text(&mut self, range: std::ops::Range<usize>, to: usize) -> Vec<Edit> {
        let e = self.text.content_mut().move_text(range, to).unwrap();
        self.apply(e.clone().content);
        e.content
    }

    fn undo(&mut self) {
        let e = self.text.undo().expect("something to undo");
        self.apply(e.content);
    }

    fn redo(&mut self) {
        let e = self.text.redo().expect("something to redo");
        self.apply(e.content);
    }
}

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

#[test]
fn a_move_is_a_delete_and_an_insert() {
    let mut a = Replica::new("a");
    a.type_(0, "one two three");
    let e = a.move_text(4..8, 13);
    assert_eq!(
        e,
        [
            Edit::Delete { range: 4..8 },
            Edit::Insert {
                at: 9,
                text: "two ".into()
            },
            // And a hint that it was a move: from where the delete left a
            // gap, to the insert.
            Edit::Moved { from: 4, to: 9..13 }
        ]
    );
    assert_eq!(a.editor, "one threetwo ");
}

#[test]
fn a_move_is_hinted_on_the_other_replica_too() {
    let (mut a, mut b) = (Replica::new("a"), Replica::new("b"));
    a.type_(0, "one two three");
    sync(&mut a, &mut b);
    a.move_text(4..8, 0);
    sync(&mut a, &mut b);
    assert_eq!(b.editor, "two one three");
    // The gap "two " left is after "one ", which now comes after it.
    assert_eq!(b.moved, [(8, "two ".to_string())]);
    assert_eq!(a.moved, b.moved);
}

#[test]
fn undo_and_redo_are_hinted_as_moves_back_and_forth() {
    let (mut a, mut b) = (Replica::new("a"), Replica::new("b"));
    a.type_(0, "one two three");
    sync(&mut a, &mut b);
    a.move_text(4..8, 13);
    sync(&mut a, &mut b);
    a.moved.clear();
    b.moved.clear();
    a.undo();
    assert_eq!(a.editor, "one two three");
    // Back from the end, where the copy was.
    assert_eq!(a.moved, [(13, "two ".to_string())]);
    sync(&mut a, &mut b);
    assert_eq!(b.moved, a.moved, "an undo from elsewhere too");
    a.moved.clear();
    b.moved.clear();
    a.redo();
    assert_eq!(a.moved, [(4, "two ".to_string())]);
    sync(&mut a, &mut b);
    assert_eq!(b.moved, a.moved, "and a redo");
}

#[test]
fn typing_and_deleting_are_no_moves() {
    let (mut a, mut b) = (Replica::new("a"), Replica::new("b"));
    a.type_(0, "one two three");
    let e = a.text.content_mut().delete(4..8).unwrap();
    a.apply(e.content);
    a.type_(0, "two ");
    sync(&mut a, &mut b);
    a.undo();
    sync(&mut a, &mut b);
    assert!(a.moved.is_empty() && b.moved.is_empty());
}

/// Text two writers move at once shows twice: each replica hints the move
/// it made, and the other's copy is only an insert there (its originals
/// were gone already).
#[test]
fn text_both_moved_is_hinted_once_on_each() {
    let (mut a, mut b) = (Replica::new("a"), Replica::new("b"));
    a.type_(0, "xx yy zz");
    sync(&mut a, &mut b);
    a.move_text(3..6, 0);
    b.move_text(3..6, 8);
    sync(&mut a, &mut b);
    assert_eq!(a.editor, "yy xx zzyy ");
    assert_eq!(a.moved, [(6, "yy ".to_string())]);
    assert_eq!(b.moved, [(3, "yy ".to_string())]);
}

#[test]
fn a_caret_in_moved_text_goes_with_it() {
    let (mut a, mut b) = (Replica::new("a"), Replica::new("b"));
    a.type_(0, "one two three");
    sync(&mut a, &mut b);
    // Carets between "t" and "wo", on both replicas.
    let mine = a.text.content_mut().anchor(5).unwrap();
    let theirs = b.text.content_mut().anchor(5).unwrap();
    a.move_text(4..8, 13);
    assert_eq!(a.editor, "one threetwo ");
    assert_eq!(a.text.content().unwrap().position(&mine), Some(10));
    sync(&mut a, &mut b);
    assert_eq!(b.text.content().unwrap().position(&theirs), Some(10), "on the other replica too");
}

#[test]
fn a_caret_outside_stays() {
    let mut a = Replica::new("a");
    a.type_(0, "one two three");
    let before = a.text.content_mut().anchor(2).unwrap();
    let after = a.text.content_mut().anchor(11).unwrap();
    a.move_text(4..8, 0);
    assert_eq!(a.editor, "two one three");
    assert_eq!(a.text.content().unwrap().position(&before), Some(6));
    assert_eq!(a.text.content().unwrap().position(&after), Some(11));
}

#[test]
fn undo_puts_carets_back_and_redo_takes_them_again() {
    let mut a = Replica::new("a");
    a.type_(0, "one two three");
    let caret = a.text.content_mut().anchor(5).unwrap();
    a.move_text(4..8, 13);
    assert_eq!(a.text.content().unwrap().position(&caret), Some(10));
    a.undo();
    assert_eq!(a.editor, "one two three");
    assert_eq!(a.text.content().unwrap().position(&caret), Some(5), "back on the originals");
    a.redo();
    assert_eq!(a.editor, "one threetwo ");
    assert_eq!(a.text.content().unwrap().position(&caret), Some(10));
}

#[test]
fn text_moved_twice_is_followed_twice() {
    let mut a = Replica::new("a");
    a.type_(0, "aa bb cc ");
    let caret = a.text.content_mut().anchor(4).unwrap();
    a.move_text(3..6, 9);
    assert_eq!(a.editor, "aa cc bb ");
    assert_eq!(a.text.content().unwrap().position(&caret), Some(7));
    a.move_text(6..9, 0);
    assert_eq!(a.editor, "bb aa cc ");
    assert_eq!(a.text.content().unwrap().position(&caret), Some(1));
}

/// A caret made in the range at the same moment as the move: the move's
/// lineage names characters, not carets, so it follows too.
#[test]
fn a_caret_made_while_it_moved_follows() {
    let (mut a, mut b) = (Replica::new("a"), Replica::new("b"));
    a.type_(0, "one two three");
    sync(&mut a, &mut b);
    a.move_text(4..8, 0);
    let theirs = b.text.content_mut().anchor(6).unwrap();
    sync(&mut a, &mut b);
    assert_eq!(b.editor, "two one three");
    assert_eq!(b.text.content().unwrap().position(&theirs), Some(2));
}

/// Two writers move the same text at once: each makes a copy, so it shows
/// twice. A caret on it can't tell which to follow, so it doesn't, and
/// falls to the side that still shows.
#[test]
fn text_both_moved_shows_twice_and_a_caret_on_it_stays_out() {
    let (mut a, mut b) = (Replica::new("a"), Replica::new("b"));
    a.type_(0, "xx yy zz");
    sync(&mut a, &mut b);
    // A caret after "xx " and before "yy".
    let caret = a.text.content_mut().anchor(3).unwrap();
    a.move_text(3..6, 0);
    b.move_text(3..6, 8);
    sync(&mut a, &mut b);
    assert_eq!(a.editor, "yy xx zzyy ");
    assert_eq!(b.editor, a.editor);
    // "yy" shows twice; the caret keeps to "xx ", which is where it was.
    assert_eq!(a.text.content().unwrap().position(&caret), Some(6));
}

/// The text's marks, each with the line its character starts.
fn marks(t: &Doc) -> Vec<(currens::text::MarkId, u8, String)> {
    let text = t.content().unwrap().to_string();
    let line = |at: usize| text[at..].trim_start().lines().next().unwrap_or("").to_string();
    t.content().unwrap().marks().iter().map(|m| (m.id, m.level, line(m.at))).collect()
}

#[test]
fn moved_marks_keep_their_ids_and_levels() {
    let (mut a, mut b) = (Replica::new("a"), Replica::new("b"));
    a.type_(0, "\nIntro\nbody\nLater\nmore\n");
    let mut ids = Vec::new();
    for (at, level) in [(0, 1), (11, 2), (17, 16)] {
        let (id, e) = a.text.content_mut().mark(at, level).unwrap();
        a.apply(e.content);
        ids.push(id);
    }
    let (intro, later, more) = ((ids[0], 1, "Intro".to_string()), (ids[1], 2, "Later".to_string()), (ids[2], 16, "more".to_string()));
    sync(&mut a, &mut b);
    a.move_text(11..23, 0);
    sync(&mut a, &mut b);
    assert_eq!(a.editor, "\nLater\nmore\n\nIntro\nbody");
    assert_eq!(b.editor, a.editor);
    assert_eq!(marks(&a.text), [later.clone(), more.clone(), intro.clone()]);
    // And back.
    a.undo();
    assert_eq!(a.editor, "\nIntro\nbody\nLater\nmore\n");
    assert_eq!(marks(&a.text), [intro, later, more]);
}

/// Marked text two writers move at once shows twice, and so does its mark:
/// each with an id of its own, one of them the first one's.
#[test]
fn a_mark_moved_by_two_at_once_is_two_marks() {
    let (mut a, mut b) = (Replica::new("a"), Replica::new("b"));
    a.type_(0, "one two three");
    let (id, e) = a.text.content_mut().mark(4, 1).unwrap();
    a.apply(e.content);
    sync(&mut a, &mut b);
    a.move_text(4..8, 0);
    b.move_text(4..8, 13);
    sync(&mut a, &mut b);
    assert_eq!(a.editor, "two one threetwo ");
    for r in [&a, &b] {
        let marks = r.text.content().unwrap().marks();
        assert_eq!(marks.iter().map(|m| (m.at, m.level)).collect::<Vec<_>>(), [(0, 1), (13, 1)]);
        assert_ne!(marks[0].id, marks[1].id);
    }
    assert_eq!(a.text.content().unwrap().marks()[0].id, id);
}

#[test]
fn a_move_survives_a_save() {
    let mut a = Replica::new("a");
    a.type_(0, "Title\nbody\nEnd\n");
    let (_, e) = a.text.content_mut().mark(11, 1).unwrap();
    a.apply(e.content);
    a.move_text(11..15, 0);
    let mut file = Vec::new();
    a.text.save(&mut file);
    let again = Doc::open("a", &file).unwrap();
    assert_eq!(again.content().unwrap().to_string(), a.text.content().unwrap().to_string());
    assert_eq!(marks(&again), marks(&a.text));
    assert_eq!(marks(&again).len(), 1);
}

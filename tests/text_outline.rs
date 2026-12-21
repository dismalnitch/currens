//! The outline at work (#7): sections nest by level, a moved section
//! keeps its id and takes its subsections, the outline on every replica
//! follows, and the editor is told what moved.

use currens::text::{Edit, Kind, SectionId, Doc};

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
                    self.moved.push((from, self.editor[to].to_string()));
                }
                Edit::Section { .. } | Edit::Isolates | Edit::Lost { .. } => {}
            }
        }
        assert_eq!(
            self.editor,
            self.text.content().map_or(String::new(), |c| c.to_string()),
            "the edits are the text's"
        );
    }

    fn type_(&mut self, at: usize, text: &str) {
        let e = self.text.content_mut().insert(at, text).unwrap();
        self.apply(e.content);
    }

    /// Makes the paragraph `title` heads a heading at `level`.
    fn heading(&mut self, title: &str, level: u8) -> SectionId {
        let at = self.editor.find(title).expect("a title in the text");
        let (id, e) = self.text.content_mut().set_kind(at, Kind::Heading(level)).unwrap();
        self.apply(e.content);
        id
    }

    /// The outline as an editor shows it: each heading's id, depth under
    /// the headings above it, and title.
    fn outline(&self) -> Vec<(SectionId, usize, String)> {
        let mut open: Vec<u8> = Vec::new();
        let mut out = Vec::new();
        for s in self.text.content().unwrap().sections() {
            if !Kind::of(s.level).is_heading() {
                continue;
            }
            while open.last().is_some_and(|&l| l >= s.level) {
                open.pop();
            }
            let title = self.editor[s.at..].trim_start_matches('\n');
            let title = title.split('\n').next().unwrap_or("").to_string();
            out.push((s.id, open.len(), title));
            open.push(s.level);
        }
        out
    }

    fn titles(&self) -> Vec<(usize, String)> {
        self.outline().into_iter().map(|(_, d, t)| (d, t)).collect()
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

fn t(pairs: &[(usize, &str)]) -> Vec<(usize, String)> {
    pairs.iter().map(|&(d, s)| (d, s.to_string())).collect()
}

/// A book of three chapters, the second with two sections, the first of
/// those with one of its own.
fn book() -> (Replica, Replica, [SectionId; 6]) {
    let (mut a, mut b) = (Replica::new("a"), Replica::new("b"));
    a.type_(
        0,
        "\nOne\none's words\n\nTwo\ntwo's words\n\nTwo.1\nmore\n\nTwo.1.a\neven more\n\nTwo.2\nlast of two\n\nThree\nthe end\n",
    );
    let ids = [
        a.heading("One", 1),
        a.heading("Two\n", 1),
        a.heading("Two.1\n", 2),
        a.heading("Two.1.a", 3),
        a.heading("Two.2", 2),
        a.heading("Three", 1),
    ];
    sync(&mut a, &mut b);
    (a, b, ids)
}

#[test]
fn the_outline_nests_by_level() {
    let (a, b, _) = book();
    let want = t(&[
        (0, "One"),
        (0, "Two"),
        (1, "Two.1"),
        (2, "Two.1.a"),
        (1, "Two.2"),
        (0, "Three"),
    ]);
    assert_eq!(a.titles(), want);
    assert_eq!(b.outline(), a.outline());
}

#[test]
fn a_moved_chapter_takes_its_sections_and_keeps_its_ids() {
    let (mut a, mut b, ids) = book();
    let before = a.outline();
    let end = a.text.content().unwrap().len();
    let e = a.text.content_mut().move_section(ids[1], end).unwrap();
    a.apply(e.content);
    sync(&mut a, &mut b);
    let want = t(&[
        (0, "One"),
        (0, "Three"),
        (0, "Two"),
        (1, "Two.1"),
        (2, "Two.1.a"),
        (1, "Two.2"),
    ]);
    for r in [&a, &b] {
        assert_eq!(r.titles(), want);
        // The same sections, by id, at their new places.
        let mut now = r.outline();
        now.sort();
        let mut was = before.clone();
        was.sort();
        assert_eq!(now, was);
        // Told as a move, here and there.
        assert_eq!(r.moved.len(), 1, "one hint");
        assert!(r.moved[0].1.starts_with("\nTwo\n"));
    }
    assert_eq!(
        a.text.content().unwrap().section_range(ids[1]).map(|r| r.end),
        Some(a.text.content().unwrap().len())
    );
}

#[test]
fn undo_and_redo_move_it_back_and_forth_everywhere() {
    let (mut a, mut b, ids) = book();
    let before = a.outline();
    let e = a.text.content_mut().move_section(ids[2], 0).unwrap();
    a.apply(e.content);
    let moved = a.outline();
    assert_eq!(
        a.titles(),
        t(&[
            (0, "Two.1"),
            (1, "Two.1.a"),
            (0, "One"),
            (0, "Two"),
            (1, "Two.2"),
            (0, "Three"),
        ])
    );
    sync(&mut a, &mut b);
    assert_eq!(b.outline(), moved);
    let e = a.text.undo().unwrap();
    a.apply(e.content);
    sync(&mut a, &mut b);
    assert_eq!(a.outline(), before);
    assert_eq!(b.outline(), before);
    let e = a.text.redo().unwrap();
    a.apply(e.content);
    sync(&mut a, &mut b);
    assert_eq!(a.outline(), moved);
    assert_eq!(b.outline(), moved);
}

#[test]
fn typing_in_a_moved_section_after_the_move_stays_in_it() {
    let (mut a, mut b, ids) = book();
    let e = a.text.content_mut().move_section(ids[4], 0).unwrap();
    a.apply(e.content);
    sync(&mut a, &mut b);
    let at = b.editor.find("last of two").unwrap();
    b.type_(at, "still ");
    sync(&mut a, &mut b);
    let range = a.text.content().unwrap().section_range(ids[4]).unwrap();
    assert!(a.editor[range].contains("still last of two"));
    assert_eq!(a.editor, b.editor);
}

#[test]
fn a_section_moved_up_a_level_takes_its_own_along() {
    let (mut a, mut b, ids) = book();
    // Two.1 becomes a chapter of its own, after Three; Two.1.a goes with
    // it, one level up too.
    let end = a.text.content().unwrap().len();
    let e = a
        .text
        .content_mut().move_section_at_level(ids[2], end, 1)
        .unwrap();
    a.apply(e.content);
    sync(&mut a, &mut b);
    let want = t(&[
        (0, "One"),
        (0, "Two"),
        (1, "Two.2"),
        (0, "Three"),
        (0, "Two.1"),
        (1, "Two.1.a"),
    ]);
    for r in [&a, &b] {
        assert_eq!(r.titles(), want);
        let at = r.editor.find("Two.1.a").unwrap();
        assert_eq!(r.text.content().unwrap().kind_at(at), Kind::Heading(2));
        let at = r.editor.find("Two.1\n").unwrap();
        assert_eq!(r.text.content().unwrap().kind_at(at), Kind::Heading(1));
    }
    // One step: one undo puts back both where it was and its levels.
    let before = book().0.titles();
    let e = a.text.undo().unwrap();
    a.apply(e.content);
    assert_eq!(a.titles(), before);
    let at = a.editor.find("Two.1.a").unwrap();
    assert_eq!(a.text.content().unwrap().kind_at(at), Kind::Heading(3));
}

#[test]
fn a_section_moved_down_a_level_keeps_its_depth_below() {
    let (mut a, _, ids) = book();
    // Chapter Two goes under One, its sections a level down with it.
    let to = a.text.content().unwrap().section_range(ids[0]).unwrap().end;
    assert_eq!(
        to,
        a.text.content().unwrap().section_range(ids[1]).unwrap().start,
        "where it is"
    );
    let e = a.text.content_mut().move_section_at_level(ids[1], to, 2).unwrap();
    a.apply(e.content);
    assert_eq!(
        a.titles(),
        t(&[
            (0, "One"),
            (1, "Two"),
            (2, "Two.1"),
            (3, "Two.1.a"),
            (2, "Two.2"),
            (0, "Three"),
        ])
    );
    // The same chapter, the same ids.
    assert_eq!(a.outline()[1].0, ids[1]);
    assert_eq!(a.outline()[3].0, ids[3]);
}

#[test]
fn levels_stop_at_the_deepest_heading() {
    let (mut a, _, ids) = book();
    let e = a.text.content_mut().move_section_at_level(ids[1], 0, 14).unwrap();
    a.apply(e.content);
    let kinds: Vec<Kind> = ["Two\n", "Two.1\n", "Two.1.a", "Two.2"]
        .iter()
        .map(|s| a.text.content().unwrap().kind_at(a.editor.find(s).unwrap()))
        .collect();
    assert_eq!(
        kinds,
        [
            Kind::Heading(14),
            Kind::Heading(15),
            Kind::Heading(15),
            Kind::Heading(15)
        ]
    );
}

#[test]
fn a_level_of_zero_or_past_headings_is_refused() {
    let (mut a, _, ids) = book();
    for level in [0, 16] {
        assert!(a.text.content_mut().move_section_at_level(ids[1], 0, level).is_err());
    }
    assert_eq!(a.text.content().unwrap().to_string(), book().0.text.content().unwrap().to_string());
}

/// Marks on a line's first letter, as Markdown's `#` lines read: the
/// final newline is implied (#7, question 3), so moving the last section
/// of a text that doesn't end with one never runs two lines together.
#[test]
fn a_last_line_without_a_newline_moves_whole() {
    let mut a = Replica::new("a");
    a.type_(0, "Title\nbody\nEnd");
    let (end, e) = a.text.content_mut().mark_section(11, 1).unwrap();
    a.apply(e.content);
    let (title, e) = a.text.content_mut().mark_section(0, 1).unwrap();
    a.apply(e.content);
    let e = a.text.content_mut().move_section(end, 0).unwrap();
    a.apply(e.content);
    assert_eq!(a.editor, "End\nTitle\nbody");
    let e = a.text.undo().unwrap();
    a.apply(e.content);
    assert_eq!(a.editor, "Title\nbody\nEnd");
    // And the first section to the end.
    let end = a.text.content().unwrap().len();
    let e = a.text.content_mut().move_section(title, end).unwrap();
    a.apply(e.content);
    assert_eq!(a.editor, "End\nTitle\nbody");
}

/// Sections by paragraph kind start with their break: moved before a
/// first paragraph that has none, a section doesn't run into it.
#[test]
fn a_section_moved_to_the_start_stays_a_paragraph_of_its_own() {
    let mut a = Replica::new("a");
    a.type_(0, "Intro\nbody\nLater\nmore");
    let later = a.heading("Later", 1);
    let e = a.text.content_mut().move_section(later, 0).unwrap();
    a.apply(e.content);
    let lines: Vec<&str> = a.editor.split('\n').filter(|l| !l.is_empty()).collect();
    assert_eq!(lines, ["Later", "more", "Intro", "body"]);
    assert_eq!(a.titles(), t(&[(0, "Later")]));
    // The break it gave goes with one undo, with the move.
    let e = a.text.undo().unwrap();
    a.apply(e.content);
    assert_eq!(a.editor, "Intro\nbody\nLater\nmore");
    assert_eq!(a.titles(), t(&[(0, "Later")]));
}

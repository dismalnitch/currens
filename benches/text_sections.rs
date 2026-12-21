//! Moving sections of the 4 MB book (the rope's section bench's: 40
//! chapters of 25 sections), every heading marked (#7): a chapter moved,
//! undone and redone, the move read by another replica, and the outline
//! read after.
//!
//! `cargo bench --bench text_sections`

use std::hint::black_box;
use std::time::{Duration, Instant};

use currens::text::{SectionId, Doc};

fn book() -> String {
    let mut out = String::new();
    let para = "Lorem ipsum dolor sit amet, consectetur adipiscing elit, sed do eiusmod tempor incididunt ut labore et dolore magna aliqua. ";
    for c in 1..=40 {
        out.push_str(&format!("# Chapter {c}\n\n"));
        for s in 1..=25 {
            out.push_str(&format!("## Section {c}.{s}\n\n"));
            for _ in 0..4 {
                out.push_str(&para.repeat(8));
                out.push_str("\n\n");
            }
        }
    }
    out
}

fn timed<R>(f: impl FnOnce() -> R) -> (R, Duration) {
    let start = Instant::now();
    let r = f();
    (r, start.elapsed())
}

fn main() {
    let text = book();
    let mut a = Doc::new("a");
    let _ = a.content_mut().insert(0, &text).unwrap();
    let mut chapters: Vec<SectionId> = Vec::new();
    let mut at = 0;
    for line in text.split_inclusive('\n') {
        let level = line.bytes().take_while(|&b| b == b'#').count();
        if level > 0 {
            let (id, _) = a.content_mut().mark_section(at, level as u8).unwrap();
            if level == 1 {
                chapters.push(id);
            }
        }
        at += line.len();
    }
    let mut b = Doc::new("b");
    // Hello and answers back and forth, first in first out.
    let mut queue = std::collections::VecDeque::from([(true, a.hello())]);
    while let Some((to_b, m)) = queue.pop_front() {
        let to = if to_b { &mut b } else { &mut a };
        let r = to.receive(&m).unwrap();
        queue.extend(r.reply.into_iter().map(|m| (!to_b, m)));
    }
    assert_eq!(b.content().unwrap().to_string(), a.content().unwrap().to_string());
    println!(
        "book: {:.1} MB, {} sections",
        text.len() as f64 / 1e6,
        a.content().unwrap().sections().len()
    );

    // Chapter 10 (about 100 kB) to the end, then chapter 30 to the start.
    for (n, to_end) in [(9, true), (29, false)] {
        let id = chapters[n];
        let range = a.content().unwrap().section_range(id).unwrap();
        let to = if to_end { a.content().unwrap().len() } else { 0 };
        let (c, took) = timed(|| a.content_mut().move_section(id, to).unwrap());
        println!(
            "move chapter {} ({} kB): {took:.2?}, {} edits",
            n + 1,
            range.len() / 1000,
            c.content.len()
        );
        let (r, took) = timed(|| b.receive(&c.send.unwrap()).unwrap());
        println!(
            "  read by the other replica: {took:.2?}, {} edits",
            r.changes.content.len()
        );
    }
    assert_eq!(b.content().unwrap().to_string(), a.content().unwrap().to_string());
    let (_, took) = timed(|| a.undo().unwrap());
    println!("undo the last move: {took:.2?}");
    let (_, took) = timed(|| a.redo().unwrap());
    println!("redo it: {took:.2?}");

    // A section (about 4 kB) moved into another chapter, 100 times.
    let sections: Vec<_> = a
        .content().unwrap().sections()
        .iter()
        .filter(|s| s.level == 2)
        .map(|s| s.id)
        .collect();
    let start = Instant::now();
    for i in 0..100 {
        let id = sections[(i * 7919) % sections.len()];
        let into = chapters[(i * 31) % chapters.len()];
        let to = a.content().unwrap().section_range(into).unwrap().end;
        let _ = black_box(a.content_mut().move_section(id, to).unwrap());
    }
    println!(
        "move a section: {:.2?} each, over 100",
        start.elapsed() / 100
    );

    let (s, took) = timed(|| a.content().unwrap().sections());
    println!("the outline ({} sections): {took:.2?}", s.len());
    let (_, took) = timed(|| black_box(a.content().unwrap().section_range(chapters[20])));
    println!("one chapter's range: {took:.2?}");
    let mut file = Vec::new();
    let (_, took) = timed(|| a.save(&mut file));
    println!("save: {took:.2?}, {:.1} MB", file.len() as f64 / 1e6);
    let (t, took) = timed(|| Doc::open("a", &file).unwrap());
    println!("open: {took:.2?}");
    assert_eq!(t.content().unwrap().to_string(), a.content().unwrap().to_string());
}

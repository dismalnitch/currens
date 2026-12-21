//! The monkey: a long, seeded run of random edits on big ropes, every
//! measure, against a `String` doing the same job. Where `model.rs` checks
//! everything after each of a few dozen edits on a few thousand bytes, this
//! runs thousands of edits on texts that grow to about a megabyte, with
//! tiny chunks (deep trees) and default ones, and checks in rounds:
//!
//! - the text, the tree's own invariants, and the summary against one
//!   counted straight off the string (incremental against from scratch);
//! - offsets, chars and points both ways, and the summary before an
//!   offset, at sampled offsets;
//! - every unit the measure counts: its count, and sampled units' ranges
//!   and positions, against the units read off the whole string;
//! - grapheme boundaries at sampled offsets, against unicode-segmentation;
//! - the hash, and sampled ranges' hashes, where the measure keeps one;
//! - old clones, kept along the way: still their text, untouched by every
//!   edit since (the tree is persistent).
//!
//! Ignored by default (it runs for a while):
//!
//!   cargo test --release -p mamre-rope --test monkey -- --ignored --nocapture
//!
//! `MONKEY_SECS` is each measure's time (default 5), `MONKEY_SEED` the
//! seed (default: the clock, printed). A failure prints the seed and the
//! edit it failed after; the same seed replays it.

use std::time::{Duration, Instant};

use mamre_rope::{Angela, Markdown, Measure, Motions, Plain, Prose, Rope, TextSummary, Unit};
use unicode_segmentation::UnicodeSegmentation;

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn below(&mut self, n: usize) -> usize {
        if n == 0 { 0 } else { (self.next() % n as u64) as usize }
    }
    fn chance(&mut self, one_in: usize) -> bool {
        self.below(one_in) == 0
    }
}

/// What texts are made of: prose and code, Markdown headings, blank and
/// whitespace-only lines, CRLF, and the Unicode that breaks naive code:
/// combining marks, pointed Hebrew, emoji sequences and flags, CJK, Thai,
/// Devanagari, a lone zero-width joiner, a no-break space.
const PIECES: &[&str] = &[
    "the", "quick", "fox", "don't", "e.g.", "3.14", "1,000", "baz_2", "a-b", "x", " ", " ", " ", "  ", "\t", ", ", ". ",
    "! ", "? ", ".) ", "\"", "'", "(", ")", "...", "\n", "\n", "\n\n", "\n \n", "\r\n", "# ", "## ", "### Heading\n",
    "\n# Chapter\n", "e\u{301}", "cafe\u{301}", "שָׁלוֹם", "בְּרֵאשִׁית", "👩\u{200D}👩\u{200D}👧", "🇮🇱", "👍🏽", "日本語", "ภาษาไทย",
    "हिन्दी", "\u{200D}", "\u{A0}", "ʾalif", "צה\"ל",
];

fn piece_text(rng: &mut Rng, pieces: usize) -> String {
    let mut s = String::new();
    for _ in 0..pieces {
        s.push_str(PIECES[rng.below(PIECES.len())]);
    }
    s
}

/// A `char` boundary in `text`, anywhere.
fn boundary(rng: &mut Rng, text: &str) -> usize {
    let mut at = rng.below(text.len() + 1);
    while !text.is_char_boundary(at) {
        at -= 1;
    }
    at
}

const UNITS: [Unit; 7] =
    [Unit::Word, Unit::VimWord, Unit::MamreWord, Unit::Sentence, Unit::Paragraph, Unit::VimParagraph, Unit::Section];

fn point_of(text: &str, at: usize) -> (usize, usize) {
    let before = &text[..at];
    let row = before.matches('\n').count();
    (row, at - before.rfind('\n').map_or(0, |i| i + 1))
}

/// Everything about `rope` against `text`, at sampled places.
fn verify<M: Measure, const N: usize>(rope: &Rope<M, N>, text: &str, rng: &mut Rng, hashed: bool) -> Result<(), String> {
    rope.check()?;
    if rope.len() != text.len() || !rope.chunks().eq_by_str(text) {
        return Err("the text differs".into());
    }
    if *rope.summary() != TextSummary::<M>::of(text) {
        return Err("the summary differs from one counted off the string".into());
    }
    let samples: Vec<usize> = (0..16).map(|_| boundary(rng, text)).chain([0, text.len()]).collect();
    for &at in &samples {
        let chars = text[..at].chars().count();
        if rope.offset_to_char(at) != chars || rope.char_to_offset(chars) != at {
            return Err(format!("offset {at} and char {chars} don't map both ways"));
        }
        let (row, col) = point_of(text, at);
        let p = rope.offset_to_point(at);
        if (p.row, p.column) != (row, col) || rope.point_to_offset(p) != at {
            return Err(format!("offset {at} and point ({row}, {col}) don't map both ways: {p:?}"));
        }
        if rope.is_grapheme_boundary(at) != text.grapheme_indices(true).any(|(i, _)| i == at) && at != text.len() {
            return Err(format!("grapheme boundary at {at} differs"));
        }
    }
    // The summary before an offset: fewer, as each counts a prefix afresh.
    for &at in samples.iter().take(3) {
        if rope.summary_before(at) != TextSummary::<M>::of(&text[..at]) {
            return Err(format!("summary_before({at}) differs"));
        }
    }
    for unit in UNITS {
        if rope.summary().units.unit(unit).is_none() {
            continue;
        }
        let ranges = unit.ranges(text);
        if rope.count(unit) != ranges.len() {
            return Err(format!("{unit:?}: count {} but the string has {}", rope.count(unit), ranges.len()));
        }
        for _ in 0..4 {
            if ranges.is_empty() {
                break;
            }
            let n = rng.below(ranges.len());
            if rope.unit_range(n, unit) != Some(ranges[n].clone()) {
                return Err(format!("{unit:?} {n}: {:?} but the string's is {:?}", rope.unit_range(n, unit), ranges[n]));
            }
        }
        for &at in samples.iter().take(4) {
            let before = ranges.iter().filter(|r| r.start < at).count();
            if rope.units_before(at, unit) != before {
                return Err(format!("{unit:?}: {} before {at}, but the string has {before}", rope.units_before(at, unit)));
            }
        }
    }
    if hashed {
        if rope.hash() != Angela::of(text) {
            return Err("the hash differs".into());
        }
        for _ in 0..4 {
            let (a, b) = (boundary(rng, text), boundary(rng, text));
            let r = a.min(b)..a.max(b);
            if rope.hash_range(r.clone()) != Angela::of(&text[r.clone()]) {
                return Err(format!("hash_range({r:?}) differs"));
            }
        }
    }
    Ok(())
}

trait ChunksEq {
    fn eq_by_str(self, text: &str) -> bool;
}

impl<'a, I: Iterator<Item = &'a str>> ChunksEq for I {
    fn eq_by_str(self, text: &str) -> bool {
        let mut at = 0;
        for c in self {
            if !text[at..].starts_with(c) {
                return false;
            }
            at += c.len();
        }
        at == text.len()
    }
}

/// Runs the monkey on one kind of rope for `secs`, from `seed`.
fn monkey<M: Measure, const N: usize>(name: &str, seed: u64, secs: u64, hashed: bool) {
    let mut rng = Rng(seed | 1);
    let mut rope: Rope<M, N> = Rope::new();
    let mut text = String::new();
    // Clones kept along the way, with their text then.
    let mut kept: Vec<(Rope<M, N>, String)> = Vec::new();
    // Grow toward a megabyte, shrink, grow again: a target that wanders.
    let mut target = 1 << 16;
    let deadline = Instant::now() + Duration::from_secs(secs);
    let mut edits = 0u64;
    let mut biggest = 0;
    while Instant::now() < deadline {
        edits += 1;
        if rng.chance(500) {
            target = [1 << 12, 1 << 16, 1 << 18, 1 << 20][rng.below(4)];
        }
        let growing = text.len() < target;
        let what = rng.below(100);
        match what {
            // Typing: a few pieces in.
            0..=34 => {
                let at = boundary(&mut rng, &text);
                let s = { let n = 1 + rng.below(4); piece_text(&mut rng, n) };
                rope.insert(at, &s);
                text.insert_str(at, &s);
            }
            // A paste: a big piece in, mostly when growing.
            35..=44 => {
                let n = if growing { 50 + rng.below(4000) } else { 1 + rng.below(20) };
                let at = boundary(&mut rng, &text);
                let s = piece_text(&mut rng, n);
                rope.insert(at, &s);
                text.insert_str(at, &s);
            }
            // Deleting: a little, or a lot when shrinking.
            45..=64 => {
                let a = boundary(&mut rng, &text);
                let span = if growing { 1 + rng.below(40) } else { 1 + rng.below(text.len() / 4 + 1) };
                let mut b = (a + span).min(text.len());
                while !text.is_char_boundary(b) {
                    b += 1;
                }
                rope.remove(a..b);
                text.replace_range(a..b, "");
            }
            65..=74 => {
                let (a, b) = (boundary(&mut rng, &text), boundary(&mut rng, &text));
                let r = a.min(b)..a.max(b);
                let r = r.start..(r.start + (r.len() % 2000)).min(r.end);
                let mut r = r;
                while !text.is_char_boundary(r.end) {
                    r.end += 1;
                }
                let s = { let n = rng.below(6); piece_text(&mut rng, n) };
                rope.replace(r.clone(), &s);
                text.replace_range(r, &s);
            }
            75..=79 => {
                let s = { let n = 1 + rng.below(30); piece_text(&mut rng, n) };
                rope.push_str(&s);
                text.push_str(&s);
            }
            // Append a rope, sometimes a slice of this one.
            80..=84 => {
                let (other, s): (Rope<M, N>, String) = if rng.chance(2) && !text.is_empty() {
                    let (a, b) = (boundary(&mut rng, &text), boundary(&mut rng, &text));
                    let r = a.min(b)..a.max(b);
                    (rope.slice(r.clone()), text[r].to_string())
                } else {
                    let s = { let n = 1 + rng.below(200); piece_text(&mut rng, n) };
                    (Rope::from(s.as_str()), s)
                };
                if growing || rng.chance(4) {
                    rope.append(other);
                    text.push_str(&s);
                }
            }
            // Cut and paste elsewhere.
            85..=94 => {
                let (a, b) = (boundary(&mut rng, &text), boundary(&mut rng, &text));
                let (a, b) = (a.min(b), a.max(b));
                let to = boundary(&mut rng, &text);
                if to > a && to < b {
                    continue;
                }
                rope.move_range(a..b, to);
                let moved = text[a..b].to_string();
                if to <= a {
                    text.replace_range(a..b, "");
                    text.insert_str(to, &moved);
                } else {
                    text.insert_str(to, &moved);
                    text.replace_range(a..b, "");
                }
            }
            // Keep a clone, or let one go.
            _ => {
                if kept.len() < 8 {
                    kept.push((rope.clone(), text.clone()));
                } else {
                    let i = rng.below(kept.len());
                    kept.swap_remove(i);
                }
            }
        }
        biggest = biggest.max(text.len());
        // Check in rounds: each check is O(n), so fewer as texts grow.
        let every = 1 + (text.len() >> 12) as u64;
        if edits % every.min(200) == 0 {
            if let Err(e) = verify(&rope, &text, &mut rng, hashed) {
                panic!("{name}: seed {seed}, after edit {edits} ({} bytes): {e}", text.len());
            }
            if rng.chance(8) {
                for (k, (old, was)) in kept.iter().enumerate() {
                    if let Err(e) = verify(old, was, &mut rng, hashed) {
                        panic!("{name}: seed {seed}, after edit {edits}: kept clone {k} changed: {e}");
                    }
                }
            }
        }
    }
    verify(&rope, &text, &mut rng, hashed).unwrap_or_else(|e| panic!("{name}: seed {seed}, at the end: {e}"));
    println!("{name}: {edits} edits, up to {biggest} bytes, ok");
}

#[test]
#[ignore = "a long run"]
fn monkey_every_measure() {
    let secs: u64 = std::env::var("MONKEY_SECS").ok().and_then(|v| v.parse().ok()).unwrap_or(5);
    let seed: u64 = std::env::var("MONKEY_SEED").ok().and_then(|v| v.parse().ok()).unwrap_or_else(|| {
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos() as u64
    });
    println!("seed {seed}");
    monkey::<Plain, 16>("plain, tiny chunks", seed, secs, false);
    monkey::<Prose, 64>("prose, small chunks", seed, secs, false);
    monkey::<Markdown, 16>("markdown, tiny chunks", seed, secs, false);
    monkey::<(Markdown, Angela), 512>("markdown + hash, default-ish chunks", seed, secs, true);
    monkey::<Motions, 128>("motions", seed, secs, false);
    monkey::<(Prose, Angela), 16>("prose + hash, tiny chunks", seed, secs, true);
}

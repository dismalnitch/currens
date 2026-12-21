//! Neovim as the oracle for the rope's vim motions: random texts, loaded in
//! a headless Neovim with no config, and from many cursor positions in
//! each, where `w W b B e E ( ) { }` land, against where the rope's
//! `next_boundary` and `prev_boundary` say they do, through a motion
//! layer written from vim's `:help` (see `vim_lands`).
//!
//! Needs `nvim` on the PATH, so it's ignored by default:
//!
//!   cargo test -p mamre-rope --test nvim -- --ignored --nocapture
//!
//! `NVIM_TEXTS` sets how many texts (default 40), `NVIM_SEED` the first
//! seed. Every disagreement is printed with its text, cursor and both
//! answers. The test fails on any word or paragraph disagreement.
//! Sentences are ours, not vim's (see `Unit::Sentence`), so their
//! differences are printed, not failed on.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::process::Command;

use mamre_rope::{Edge, Plain, Rope, Unit};

/// A tiny seeded generator: the same seed makes the same texts.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }
}

/// Pieces texts are made of: words, punctuation, sentence ends, spaces,
/// blank and whitespace-only lines, and letters beyond ASCII.
const PIECES: &[&str] = &[
    "foo", "bar", "baz_2", "x", "42", "don't", "e.g.", "a-b", "(", ")", "\"", "'", ",", ";", "...", ".", "!", "?", ". ",
    "! ", "? ", ".) ", " ", " ", " ", "  ", "\t", "\n", "\n", "\n\n", "\n \n", "\n\t\n", "café", "über", "naïve", "שלום",
];

fn text(rng: &mut Rng) -> String {
    let n = 5 + rng.below(60);
    let mut s = String::new();
    for _ in 0..n {
        s.push_str(PIECES[rng.below(PIECES.len())]);
    }
    s
}

const MOTIONS: [&str; 10] = ["w", "W", "b", "B", "e", "E", ")", "(", "}", "{"];

/// Whether byte `i` is an empty line's own position: a line start that's a
/// newline.
fn empty_line_at(text: &str, i: usize) -> bool {
    (i == 0 || text.as_bytes()[i - 1] == b'\n') && text[i..].starts_with('\n')
}

/// The next empty line after `at`, or the last before it.
fn next_empty(text: &str, at: usize) -> Option<usize> {
    (at + 1..text.len()).find(|&i| text.is_char_boundary(i) && empty_line_at(text, i))
}
fn prev_empty(text: &str, at: usize) -> Option<usize> {
    (0..at).rev().find(|&i| text.is_char_boundary(i) && empty_line_at(text, i))
}

/// Vim's last cursor spot: its last line's last character, or the line's
/// own position if it's empty. A final newline ends the last line; it
/// doesn't start another.
fn last_cell(text: &str) -> usize {
    let body = text.strip_suffix('\n').unwrap_or(text);
    let line = body.rfind('\n').map_or(0, |i| i + 1);
    body[line..].char_indices().next_back().map_or(line, |(i, _)| line + i)
}

fn earliest(a: Option<usize>, b: Option<usize>) -> Option<usize> {
    a.into_iter().chain(b).min()
}
fn latest(a: Option<usize>, b: Option<usize>) -> Option<usize> {
    a.into_iter().chain(b).max()
}

/// The motion layer: vim's motions from the rope's unit boundaries plus
/// vim's own rules, each as `:help` states it. The rope answers in gaps
/// between characters; vim's cursor sits on a character, never on a line's
/// newline (but an empty line's) and never past the last character.
///
/// - `w b W B` (`:help word`): "An empty line is also considered to be a
///   word." `e E` move to the end of a word and don't stop at empty lines.
/// - `( )` (`:help sentence`): "A paragraph and section boundary is also a
///   sentence boundary": an empty line is a stop.
/// - `{ }` (`:help paragraph`): to the empty line just before or after a
///   paragraph; "a blank line (only containing white space) is NOT a
///   paragraph boundary". `{` lands on the empty line just above the
///   paragraph's first line, `}` on the first one after its last.
/// - With nowhere further to go, forward motions stop on the last spot and
///   backward ones on the first.
fn vim_lands(rope: &Rope<Plain, 8>, text: &str, at: usize, motion: &str) -> usize {
    let char_len = |i: usize| text[i..].chars().next().map_or(0, |c| c.len_utf8());
    let last_char_before = |end: usize| text[..end].char_indices().next_back().map(|(i, _)| i);
    let last = last_cell(text);
    // A gap past the last spot is the last spot.
    let cell = |gap: Option<usize>| gap.map_or(last, |g| g.min(last));
    let first = |gap: Option<usize>| gap.unwrap_or(0);
    let next = |unit, edge| rope.next_boundary(at, unit, edge);
    let prev = |unit, edge| rope.prev_boundary(at, unit, edge);
    match motion {
        "w" => cell(earliest(next(Unit::VimWord, Edge::Start), next_empty(text, at))),
        "W" => cell(earliest(next(Unit::Word, Edge::Start), next_empty(text, at))),
        "b" => first(latest(prev(Unit::VimWord, Edge::Start), prev_empty(text, at))),
        "B" => first(latest(prev(Unit::Word, Edge::Start), prev_empty(text, at))),
        "e" => cell(rope.next_boundary(at + char_len(at), Unit::VimWord, Edge::End).and_then(last_char_before)),
        "E" => cell(rope.next_boundary(at + char_len(at), Unit::Word, Edge::End).and_then(last_char_before)),
        ")" => cell(earliest(next(Unit::Sentence, Edge::Start), next_empty(text, at))),
        "(" => first(latest(prev(Unit::Sentence, Edge::Start), prev_empty(text, at))),
        "}" => cell(next(Unit::VimParagraph, Edge::End)),
        "{" => {
            // The paragraph this line is in, or on an empty line, the one
            // before; then the empty line above its first line.
            let from = if empty_line_at(text, at) { at } else { at + char_len(at) };
            match rope.prev_boundary(from, Unit::VimParagraph, Edge::Start) {
                Some(start) if start > 0 => start - 1,
                _ => 0,
            }
        }
        _ => unreachable!(),
    }
}

/// Every place vim's normal-mode cursor can be: each character's start but
/// a newline's, and an empty line's own position.
fn cursor_spots(text: &str) -> Vec<usize> {
    let mut out = Vec::new();
    for (i, c) in text.char_indices() {
        let line_start = i == 0 || text.as_bytes()[i - 1] == b'\n';
        if c != '\n' || line_start {
            out.push(i);
        }
    }
    out
}

/// Byte offset to vim's (1-based row, byte column), and back.
fn to_row_col(text: &str, at: usize) -> (usize, usize) {
    let row = text[..at].matches('\n').count();
    let line_start = text[..at].rfind('\n').map_or(0, |i| i + 1);
    (row + 1, at - line_start)
}

fn to_offset(text: &str, row: usize, col: usize) -> usize {
    let mut start = 0;
    for _ in 1..row {
        start += text[start..].find('\n').expect("a row in the text") + 1;
    }
    start + col
}

const LUA: &str = r#"
local out = {}
for line in io.lines(vim.env.MONKEY_QUERIES) do
  local row, col, motion = line:match("^(%d+) (%d+) (.+)$")
  vim.api.nvim_win_set_cursor(0, { tonumber(row), tonumber(col) })
  vim.cmd("normal! " .. motion)
  local pos = vim.api.nvim_win_get_cursor(0)
  table.insert(out, pos[1] .. " " .. pos[2])
end
local f = io.open(vim.env.MONKEY_ANSWERS, "w")
f:write(table.concat(out, "\n"))
f:close()
"#;

/// Where Neovim lands for each `(cursor, motion)`.
fn nvim_says(dir: &std::path::Path, text: &str, queries: &[(usize, &str)]) -> Vec<usize> {
    let file = dir.join("text.txt");
    std::fs::write(&file, text).unwrap();
    let mut q = String::new();
    for &(at, m) in queries {
        let (row, col) = to_row_col(text, at);
        writeln!(q, "{row} {col} {m}").unwrap();
    }
    let (qs, ans, lua) = (dir.join("queries"), dir.join("answers"), dir.join("motions.lua"));
    std::fs::write(&qs, q).unwrap();
    std::fs::write(&lua, LUA).unwrap();
    let status = Command::new("nvim")
        .args(["--headless", "--clean", "-n", "-i", "NONE"])
        .arg(&file)
        .arg("-c")
        .arg(format!("luafile {}", lua.display()))
        .arg("-c")
        .arg("qa!")
        .env("MONKEY_QUERIES", &qs)
        .env("MONKEY_ANSWERS", &ans)
        .status()
        .expect("nvim runs");
    assert!(status.success(), "nvim failed");
    std::fs::read_to_string(&ans)
        .unwrap()
        .lines()
        .map(|l| {
            let (r, c) = l.split_once(' ').unwrap();
            to_offset(text, r.parse().unwrap(), c.parse().unwrap())
        })
        .collect()
}

#[test]
#[ignore = "needs nvim"]
fn vim_motions_agree_with_neovim() {
    let texts: usize = std::env::var("NVIM_TEXTS").ok().and_then(|v| v.parse().ok()).unwrap_or(40);
    let seed: u64 = std::env::var("NVIM_SEED").ok().and_then(|v| v.parse().ok()).unwrap_or(1);
    let dir = std::env::temp_dir().join(format!("rope-nvim-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let mut unexplained: BTreeMap<&str, Vec<String>> = BTreeMap::new();
    let mut checked = 0;
    for t in 0..texts as u64 {
        let mut rng = Rng(seed.wrapping_add(t).wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
        let text = text(&mut rng);
        let rope: Rope<Plain, 8> = Rope::from(text.as_str());
        let spots = cursor_spots(&text);
        let queries: Vec<(usize, &str)> = spots.iter().flat_map(|&at| MOTIONS.iter().map(move |&m| (at, m))).collect();
        let vim = nvim_says(&dir, &text, &queries);
        for (&(at, m), &v) in queries.iter().zip(&vim) {
            checked += 1;
            let ours = vim_lands(&rope, &text, at, m);
            if ours != v {
                unexplained
                    .entry(m)
                    .or_default()
                    .push(format!("seed {} text {:?} from {at}: rope {ours}, vim {v}", seed + t, text));
            }
        }
    }
    std::fs::remove_dir_all(&dir).ok();
    println!("{checked} motions checked over {texts} texts");
    for (m, cases) in &unexplained {
        println!("`{m}`: {} disagreements", cases.len());
        let mut shortest = cases.clone();
        shortest.sort_by_key(|c| c.len());
        for c in shortest.iter().take(3) {
            println!("    {c}");
        }
    }
    // Sentences are ours, not vim's (see `Unit::Sentence`): their
    // differences are shown above, not failed on.
    let failing: Vec<_> = unexplained.keys().filter(|m| !matches!(**m, "(" | ")")).collect();
    assert!(failing.is_empty(), "the rope's motions disagree with Neovim's: {failing:?}");
}

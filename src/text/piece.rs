//! What the history's sequence is made of: the text's characters, and the
//! markers that open and close its isolates.
//!
//! A marker is an item like a character: it's put in, taken out, moved
//! and merged by the same rules. It just isn't text. The rope never holds
//! one, so nothing that reads, counts or searches the text sees it.
//!
//! On disk and on the wire a run of pieces is one UTF-8 string, as a run
//! of characters is, and with no markers in it, the very same bytes: a
//! text with no isolates costs nothing for being able to have them, and
//! files written before there were any read as they did. A marker is
//! written in the string after [`ESCAPE`], a code point Unicode sets
//! aside as never a character; a text that holds that code point itself
//! has it written twice.

use crate::codec::{Codec, DecodeError, get_str, get_varint, put_str, put_usize, put_varint};

use std::ops::Range;

use crate::items::{Element, Held, push};
use crate::text::Direction;

/// One item of the sequence.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Piece {
    Char(char),
    /// Where isolate `id` starts, and the direction it's set in.
    Open(Direction, u64),
    /// Where isolate `id` ends.
    Close(u64),
}

impl Element for Piece {
    type Held = Letters;
}

/// Many pieces: the characters as text, and the markers, which are few,
/// beside it.
#[derive(Clone, Debug, Default)]
pub(crate) struct Letters {
    /// A character for every item: a marker's is a NUL.
    text: String,
    /// The markers, by item, in order.
    markers: Vec<(usize, Piece)>,
    /// Where in `text` every [`EVERY`]th item starts.
    starts: Vec<usize>,
    len: usize,
}

/// So many items are read past, at most, to find one.
const EVERY: usize = 64;

impl Letters {
    /// Where item `k` starts in the text.
    fn byte(&self, k: usize) -> usize {
        // All of it ASCII: a byte each.
        if self.text.len() == self.len {
            return k;
        }
        let Some(&start) = self.starts.get(k / EVERY) else { return self.text.len() };
        let mut rest = self.text[start..].char_indices();
        rest.nth(k % EVERY).map_or(self.text.len(), |(i, _)| start + i)
    }
}

impl Held<Piece> for Letters {
    fn count(&self) -> usize {
        self.len
    }

    fn put(&mut self, item: Piece) {
        if self.len.is_multiple_of(EVERY) {
            push(&mut self.starts, self.text.len());
        }
        let c = match item {
            Piece::Char(c) => c,
            marker => {
                push(&mut self.markers, (self.len, marker));
                '\0'
            }
        };
        // As `push` does.
        if self.text.capacity() - self.text.len() < c.len_utf8() {
            self.text.reserve_exact((self.text.len() / 8).max(16));
        }
        self.text.push(c);
        self.len += 1;
    }

    fn item(&self, k: usize) -> Piece {
        self.items(k..k + 1).next().expect("an item that's held")
    }

    fn items(&self, range: Range<usize>) -> impl Iterator<Item = Piece> + '_ {
        let from = self.markers.partition_point(|&(k, _)| k < range.start);
        let mut markers = self.markers[from..].iter().peekable();
        range.clone().zip(self.text[self.byte(range.start)..].chars()).map(move |(k, c)| match markers.next_if(|m| m.0 == k) {
            Some(&(_, marker)) => marker,
            None => Piece::Char(c),
        })
    }
}

/// Comes before a marker in a run's string. U+FDD0: a noncharacter.
const ESCAPE: char = '\u{fdd0}';

/// Alone, a marker is a number past the last code point, then its id.
const OPEN_LTR: u64 = 0x11_0000;
const OPEN_RTL: u64 = 0x11_0001;
const CLOSE: u64 = 0x11_0002;

impl Piece {
    fn write(self, out: &mut String) {
        use std::fmt::Write;
        let _ = match self {
            Piece::Char(ESCAPE) => write!(out, "{ESCAPE}{ESCAPE}"),
            Piece::Char(c) => write!(out, "{c}"),
            Piece::Open(Direction::LeftToRight, id) => write!(out, "{ESCAPE}L{id:x};"),
            Piece::Open(Direction::RightToLeft, id) => write!(out, "{ESCAPE}R{id:x};"),
            Piece::Close(id) => write!(out, "{ESCAPE}C{id:x};"),
        };
    }

    /// The pieces `text` was written from.
    fn read(text: &str) -> Result<Vec<Piece>, DecodeError> {
        let bad = DecodeError::Invalid("a marker that isn't one");
        let mut out = Vec::with_capacity(text.len());
        let mut chars = text.chars();
        while let Some(c) = chars.next() {
            if c != ESCAPE {
                out.push(Piece::Char(c));
                continue;
            }
            let kind = chars.next().ok_or(bad.clone())?;
            if kind == ESCAPE {
                out.push(Piece::Char(ESCAPE));
                continue;
            }
            let rest = chars.as_str();
            let end = rest.find(';').ok_or(bad.clone())?;
            let id = u64::from_str_radix(&rest[..end], 16).map_err(|_| bad.clone())?;
            chars = rest[end + 1..].chars();
            out.push(match kind {
                'L' => Piece::Open(Direction::LeftToRight, id),
                'R' => Piece::Open(Direction::RightToLeft, id),
                'C' => Piece::Close(id),
                _ => return Err(bad),
            });
        }
        Ok(out)
    }
}

impl Codec for Piece {
    fn encode(&self, out: &mut Vec<u8>) {
        match *self {
            Piece::Char(c) => put_varint(out, u64::from(c as u32)),
            Piece::Open(Direction::LeftToRight, id) => {
                put_varint(out, OPEN_LTR);
                put_varint(out, id);
            }
            Piece::Open(Direction::RightToLeft, id) => {
                put_varint(out, OPEN_RTL);
                put_varint(out, id);
            }
            Piece::Close(id) => {
                put_varint(out, CLOSE);
                put_varint(out, id);
            }
        }
    }

    fn decode(input: &mut &[u8]) -> Result<Self, DecodeError> {
        match get_varint(input)? {
            OPEN_LTR => Ok(Piece::Open(Direction::LeftToRight, get_varint(input)?)),
            OPEN_RTL => Ok(Piece::Open(Direction::RightToLeft, get_varint(input)?)),
            CLOSE => Ok(Piece::Close(get_varint(input)?)),
            n => u32::try_from(n)
                .ok()
                .and_then(char::from_u32)
                .map(Piece::Char)
                .ok_or(DecodeError::Invalid("not a char or a marker")),
        }
    }

    fn encode_run(items: &[Self], out: &mut Vec<u8>) {
        let mut text = String::with_capacity(items.len());
        for item in items {
            item.write(&mut text);
        }
        put_str(out, &text);
    }

    /// As a run of characters does it: the string goes in first, and its
    /// length is put in front after, so a whole document is never copied
    /// anywhere but into `out`.
    fn encode_iter(items: impl IntoIterator<Item = Self>, out: &mut Vec<u8>) -> usize {
        let start = out.len();
        let mut n = 0;
        let mut one = String::new();
        for item in items {
            one.clear();
            item.write(&mut one);
            out.extend_from_slice(one.as_bytes());
            n += 1;
        }
        let mut len = Vec::new();
        put_usize(&mut len, out.len() - start);
        out.splice(start..start, len);
        n
    }

    fn decode_run(n: usize, input: &mut &[u8]) -> Result<Vec<Self>, DecodeError> {
        let pieces = Piece::read(get_str(input)?)?;
        if pieces.len() != n {
            return Err(DecodeError::Invalid("a run of pieces is the wrong length"));
        }
        Ok(pieces)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(pieces: &[Piece]) -> Vec<u8> {
        let mut out = Vec::new();
        Piece::encode_run(pieces, &mut out);
        out
    }

    /// Held as text, any stretch of any pieces is what a `Vec` of them
    /// has: NULs and the escape itself, letters of every width, markers.
    #[test]
    fn letters_hold_what_a_vec_does() {
        let of = |n: usize| match n * n % 23 {
            0 => Piece::Open(Direction::RightToLeft, n as u64),
            1 | 2 => Piece::Close(n as u64),
            3 => Piece::Char('\0'),
            4 => Piece::Char(ESCAPE),
            6 => Piece::Char('é'),
            8 => Piece::Char('—'),
            9 => Piece::Char('😀'),
            _ => Piece::Char('a'),
        };
        for plain in [0, 200] {
            // All one byte wide to start with, or not.
            let vec: Vec<Piece> = (0..300).map(|n| if n < plain { Piece::Char('x') } else { of(n) }).collect();
            let mut held = Letters::default();
            for (n, &p) in vec.iter().enumerate() {
                assert_eq!(held.count(), n);
                held.put(p);
                assert_eq!(held.item(n), p);
            }
            for a in 0..=vec.len() {
                for b in [a, a + 1, a + 63, a + 64, a + 65, vec.len()] {
                    if a <= b && b <= vec.len() {
                        assert!(held.items(a..b).eq(vec[a..b].iter().copied()), "{a}..{b}");
                    }
                }
            }
        }
    }

    #[test]
    fn text_alone_is_written_as_text_is() {
        let text = "abc אבג 😀\n";
        let chars: Vec<char> = text.chars().collect();
        let pieces: Vec<Piece> = chars.iter().copied().map(Piece::Char).collect();
        let mut as_chars = Vec::new();
        char::encode_run(&chars, &mut as_chars);
        assert_eq!(run(&pieces), as_chars);
        let mut streamed = Vec::new();
        assert_eq!(
            Piece::encode_iter(pieces.iter().copied(), &mut streamed),
            pieces.len()
        );
        assert_eq!(streamed, as_chars);
        assert_eq!(
            Piece::decode_run(pieces.len(), &mut &as_chars[..]),
            Ok(pieces)
        );
    }

    #[test]
    fn markers_and_the_escape_come_back() {
        let pieces = [
            Piece::Char('a'),
            Piece::Open(Direction::RightToLeft, u64::MAX),
            Piece::Char(ESCAPE),
            Piece::Char('א'),
            Piece::Open(Direction::LeftToRight, 0),
            Piece::Char(';'),
            Piece::Close(0),
            Piece::Close(u64::MAX),
            Piece::Char('L'),
        ];
        let bytes = run(&pieces);
        assert_eq!(
            Piece::decode_run(pieces.len(), &mut &bytes[..]),
            Ok(pieces.to_vec())
        );
        assert!(Piece::decode_run(pieces.len() + 1, &mut &bytes[..]).is_err());
        for p in pieces {
            let mut one = Vec::new();
            p.encode(&mut one);
            assert_eq!(Piece::decode(&mut &one[..]), Ok(p));
        }
        // A marker cut short is an error, not text.
        let mut cut = Vec::new();
        put_str(&mut cut, &format!("a{ESCAPE}R12"));
        assert!(Piece::decode_run(2, &mut &cut[..]).is_err());
    }
}

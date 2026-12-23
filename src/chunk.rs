//! Chunks (#121): everything a document gives out and takes in.
//!
//! A chunk is bytes that stand alone: it says which document it's of, what
//! it holds, and what it follows. An app never looks inside: it stores
//! them and sends them, however it likes, and hands them back in any order,
//! any number of times. Chunks placed end to end are still chunks, so a
//! file, a row in a database and a socket all hold them as they are.
//!
//! ```text
//! chunk    = "CURRENS", format version (byte, 1), kind (byte), body length,
//!            body, CRC-32C of all before it (4 bytes, LE)
//! kind     = 1 edits:  a stretch of the history
//!            2 state:  the document as it stands (see `state.rs`)
//!            3 known:  which edits a replica has, and nothing else
//!            4 part:   a piece of a chunk too big to give out whole
//!            (any other is skipped by its length, so they can be added)
//! body     = label, contents
//! label    = document (length, the app's own bytes: none if it gave no
//!            id), users and agents (see `encode.rs`), edits, follows
//! edits    = count, then each: agent, first seq, then how many times 2,
//!            plus 1 if the last is known to end a step: what the chunk
//!            holds, or, of a state, the edits it's of
//! follows  = count, then each: agent, how many of its edits: what must be
//!            there first, beside each agent's own edits before these
//! contents = of edits: runs, [containers], [steps] (see `encode.rs`)
//!            of known: nothing
//!            of a part: the whole chunk's kind (byte), length and CRC-32C
//!            (4 bytes, LE), where in it this goes, then the bytes. Of
//!            edits, its label is the whole's; of the others, whose labels
//!            can be too big themselves, it says only the document
//! ```
//!
//! Whatever the version, a chunk's outside is the same: a reader can step
//! over one of a version it doesn't know.
//!
//! **History the app supplies.** A chunk that comes before what it follows
//! is held, and taken in once that arrives. What's missing is plain data
//! ([`Doc::needs`](crate::Doc::needs)): the app gets it however it can, and
//! [`answering`] picks which stored chunks have it, from their labels.
//! Handing over too much is always right.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fmt;
use std::ops::Range;

use crate::items::Element;
use crate::codec::{Codec, DecodeError, crc32c, get_bytes, get_usize, get_varint, put_usize, put_varint};
use crate::encode::{Names, get_names};
use crate::oplog::{Log, Lv, OpLog};
use crate::state::StateWriter;
use crate::steps::StepId;
use crate::sync::Summary;

const MAGIC: &[u8; 7] = b"CURRENS";
const VERSION: u8 = 1;
const EDITS: u8 = 1;
const STATE: u8 = 2;
const KNOWN: u8 = 3;
const PART: u8 = 4;

/// How big a chunk gets unless the app asks for smaller.
pub const LIMIT: usize = 64 * 1024;

/// A stretch of one writer's edits, by their numbers: each writer's count
/// from 0.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Span {
    pub writer: String,
    pub from: u64,
    /// One past the last.
    pub to: u64,
}

impl Span {
    pub fn new(writer: &str, edits: Range<u64>) -> Self {
        Span { writer: writer.to_string(), from: edits.start, to: edits.end }
    }

    fn overlaps(&self, other: &Span) -> bool {
        self.writer == other.writer && self.from < other.to && other.from < self.to
    }
}

/// What a chunk holds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Holds {
    /// A stretch of the history.
    Edits,
    /// The document as it stands, or part of it: `edits` are those it's of.
    State,
    /// Which edits a replica has: [`Doc::hello`](crate::Doc::hello).
    Known,
    /// Something a later version writes: this one steps over it.
    Unknown,
}

/// Which piece of a bigger chunk one is.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Part {
    pub from: usize,
    pub to: usize,
    /// How long the whole is.
    pub of: usize,
}

/// What a chunk says of itself, read without reading what it holds.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Label {
    /// The document's id, as the app gave it: empty if it gave none.
    pub document: Vec<u8>,
    pub holds: Holds,
    /// The edits it holds, or, of a [`Known`](Holds::Known), has.
    pub edits: Vec<Span>,
    /// What must be there before it: each writer's edits from their first.
    pub follows: Vec<Span>,
    /// Set if it's a piece of a chunk too big to give out whole.
    pub part: Option<Part>,
    /// Whether the last edit of each of `edits` is known to end a step.
    ended: Vec<bool>,
}

/// Why bytes can't be taken in as chunks. Nothing has changed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum ChunkError {
    /// They don't start like one.
    NotAChunk,
    /// Cut off, or changed since they were made.
    Damaged,
    /// Whole, but not what a chunk says.
    Malformed,
    /// Of a format version this one can't read.
    Version(u8),
    /// Of another document.
    WrongDocument,
}

impl fmt::Display for ChunkError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ChunkError::NotAChunk => write!(f, "not a currens chunk"),
            ChunkError::Damaged => write!(f, "a chunk that's cut off or damaged"),
            ChunkError::Malformed => write!(f, "a chunk that doesn't say what it holds"),
            ChunkError::Version(v) => write!(f, "a chunk of format version {v}, which this can't read"),
            ChunkError::WrongDocument => write!(f, "a chunk of another document"),
        }
    }
}

impl std::error::Error for ChunkError {}

impl From<DecodeError> for ChunkError {
    fn from(_: DecodeError) -> Self {
        ChunkError::Malformed
    }
}

/// A chunk as it lies in some bytes.
#[derive(Clone)]
pub(crate) struct Raw<'a> {
    pub(crate) label: Label,
    pub(crate) names: Names,
    pub(crate) contents: &'a [u8],
    /// All of it.
    pub(crate) bytes: &'a [u8],
}

/// The label of the chunk `bytes` starts with, and how long that chunk is.
pub fn label(bytes: &[u8]) -> Result<(Label, usize), ChunkError> {
    read(bytes).map(|raw| (raw.label, raw.bytes.len()))
}

/// The labels of chunks placed end to end, each with its bytes. Damage is
/// stepped over: whatever's whole after it is still given.
pub fn labels(bytes: &[u8]) -> impl Iterator<Item = (Label, &[u8])> {
    Whole { rest: bytes }.map(|raw| (raw.label, raw.bytes))
}

/// Which of some chunks, by their labels, have any of the edits `needs`
/// names: hand those over.
pub fn answering<'a>(labels: impl IntoIterator<Item = &'a Label>, needs: &[Span]) -> Vec<usize> {
    labels
        .into_iter()
        .enumerate()
        .filter(|(_, l)| l.holds == Holds::Edits && l.edits.iter().any(|e| needs.iter().any(|n| n.overlaps(e))))
        .map(|(i, _)| i)
        .collect()
}

/// A chunk's outside, checked: its version, kind, body and all its bytes.
fn frame(bytes: &[u8]) -> Result<(u8, u8, &[u8], &[u8]), ChunkError> {
    if !bytes.starts_with(MAGIC) {
        return Err(if MAGIC.starts_with(bytes) { ChunkError::Damaged } else { ChunkError::NotAChunk });
    }
    let mut rest = &bytes[MAGIC.len()..];
    let whole = |rest: &mut &[u8]| -> Result<(u8, u8, Range<usize>, u32), DecodeError> {
        let version = u8::decode(rest)?;
        let kind = u8::decode(rest)?;
        let len = get_usize(rest)?;
        let start = bytes.len() - rest.len();
        get_bytes(rest, len)?;
        let crc = u32::from_le_bytes(get_bytes(rest, 4)?.try_into().expect("four bytes"));
        Ok((version, kind, start..start + len, crc))
    };
    let (version, kind, body, crc) = whole(&mut rest).map_err(|_| ChunkError::Damaged)?;
    if crc32c(&bytes[..body.end]) != crc {
        return Err(ChunkError::Damaged);
    }
    Ok((version, kind, &bytes[body.clone()], &bytes[..body.end + 4]))
}

/// How long the chunk `bytes` starts with is.
pub(crate) fn len(bytes: &[u8]) -> Result<usize, ChunkError> {
    frame(bytes).map(|f| f.3.len())
}

/// Where in `bytes`, past its start, a chunk might start next: its end if
/// none does. A checksum says whether one does, so what looks like one
/// inside another's damaged bytes is no trouble.
pub(crate) fn next_start(bytes: &[u8]) -> usize {
    bytes[1..].windows(MAGIC.len()).position(|w| w == MAGIC).map_or(bytes.len(), |at| at + 1)
}

/// Reads the chunk `bytes` starts with, all but what it holds.
pub(crate) fn read(bytes: &[u8]) -> Result<Raw<'_>, ChunkError> {
    let (version, kind, mut body, bytes) = frame(bytes)?;
    if version != VERSION {
        return Err(ChunkError::Version(version));
    }
    if !matches!(kind, EDITS | STATE | KNOWN | PART) {
        let label = Label {
            document: Vec::new(),
            holds: Holds::Unknown,
            edits: Vec::new(),
            follows: Vec::new(),
            part: None,
            ended: Vec::new(),
        };
        return Ok(Raw { label, names: Names::default(), contents: &[], bytes });
    }
    let input = &mut body;
    let n = get_usize(input)?;
    let document = get_bytes(input, n)?.to_vec();
    let names = get_names(input)?;
    let writer = |input: &mut &[u8]| {
        let a = get_usize(input)?;
        names.names.get(a).cloned().ok_or(ChunkError::Malformed)
    };
    let (mut edits, mut ended, mut follows) = (Vec::new(), Vec::new(), Vec::new());
    for _ in 0..get_usize(input)? {
        let writer = writer(input)?;
        let from = get_varint(input)?;
        let n = get_varint(input)?;
        let to = from.checked_add(n >> 1).filter(|&to| to > from).ok_or(ChunkError::Malformed)?;
        edits.push(Span { writer, from, to });
        ended.push(n & 1 == 1);
    }
    for _ in 0..get_usize(input)? {
        follows.push(Span { writer: writer(input)?, from: 0, to: get_varint(input)? });
    }
    let mut holds = kind;
    let mut part = None;
    if kind == PART {
        // What the whole is, then this piece of it.
        let mut input = *input;
        holds = u8::decode(&mut input)?;
        let of = get_usize(&mut input)?;
        get_bytes(&mut input, 4)?;
        let from = get_usize(&mut input)?;
        let to = from.checked_add(input.len()).filter(|&to| to <= of && to > from).ok_or(ChunkError::Malformed)?;
        part = Some(Part { from, to, of });
    }
    let holds = match holds {
        EDITS => Holds::Edits,
        STATE => Holds::State,
        KNOWN if kind == PART || body.is_empty() => Holds::Known,
        _ => return Err(ChunkError::Malformed),
    };
    Ok(Raw { label: Label { document, holds, edits, follows, part, ended }, names, contents: body, bytes })
}

/// The whole chunks in some bytes, one after another: damage between them,
/// and chunks of other versions, are stepped over.
pub(crate) struct Whole<'a> {
    pub(crate) rest: &'a [u8],
}

impl<'a> Iterator for Whole<'a> {
    type Item = Raw<'a>;

    fn next(&mut self) -> Option<Raw<'a>> {
        while !self.rest.is_empty() {
            if let Ok(raw) = read(self.rest) {
                self.rest = &self.rest[raw.bytes.len()..];
                return Some(raw);
            }
            self.rest = &self.rest[next_start(self.rest)..];
        }
        None
    }
}

fn put_chunk(kind: u8, body: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(body.len() + 20);
    out.extend_from_slice(MAGIC);
    out.push(VERSION);
    out.push(kind);
    put_usize(&mut out, body.len());
    out.extend_from_slice(body);
    let crc = crc32c(&out);
    out.extend_from_slice(&crc.to_le_bytes());
    out
}

/// What a chunk of edits or a replica's knowledge says it has: by agent (an
/// index into its names), from which seq, how many, and whether the last
/// ends a step.
pub(crate) type Had = (usize, u64, u64, bool);

/// Writes a label. `names` are the users and agents, written already.
pub(crate) fn put_label(out: &mut Vec<u8>, document: &[u8], names: &[u8], edits: &[Had], follows: &[(usize, u64)]) {
    put_usize(out, document.len());
    out.extend_from_slice(document);
    out.extend_from_slice(names);
    put_usize(out, edits.len());
    for &(agent, from, n, ended) in edits {
        put_usize(out, agent);
        put_varint(out, from);
        put_varint(out, n << 1 | u64::from(ended));
    }
    put_usize(out, follows.len());
    for &(agent, n) in follows {
        put_usize(out, agent);
        put_varint(out, n);
    }
}

/// `whole`, a chunk with label `label` (as bytes), in pieces of at most
/// `limit` bytes, if its label leaves room for any.
fn in_parts(whole: &[u8], kind: u8, label: &[u8], limit: usize) -> Vec<Vec<u8>> {
    let piece = |from: usize, to: usize| {
        let mut body = label.to_vec();
        body.push(kind);
        put_usize(&mut body, whole.len());
        body.extend_from_slice(&crc32c(whole).to_le_bytes());
        put_usize(&mut body, from);
        body.extend_from_slice(&whole[from..to]);
        put_chunk(PART, &body)
    };
    // What a piece takes beside its bytes: at the end of the whole, where
    // its place takes most; and its own length may take two bytes more.
    let around = piece(whole.len() - 1, whole.len()).len() - 1 + 2;
    let room = limit.saturating_sub(around).max(64);
    (0..whole.len()).step_by(room).map(|from| piece(from, (from + room).min(whole.len()))).collect()
}

impl<T: Element + Codec> Log<'_, T> {
    /// Which edits this log has, as a chunk: a replica that takes it in
    /// answers with what this one is missing. Bigger than `limit`, it comes
    /// in parts, end to end.
    pub fn known_chunk(&self, document: &[u8], limit: usize) -> Vec<u8> {
        let mut body = Vec::new();
        self.put_known(&mut body, document);
        let whole = put_chunk(KNOWN, &body);
        self.whole_or_parts(whole, KNOWN, document, limit).concat()
    }

    /// The label of all this log has.
    fn put_known(&self, body: &mut Vec<u8>, document: &[u8]) {
        let agents: Vec<_> = self.agents_with_events().collect();
        let mut names = Vec::new();
        self.put_agents(&mut names, &agents);
        let had: Vec<Had> = agents
            .iter()
            .enumerate()
            .map(|(i, a)| {
                let n = self.next_seq[a.index()];
                (i, 0, n, self.step_ends[a.index()].contains(&(n - 1)))
            })
            .collect();
        put_label(body, document, &names, &had, &[]);
    }

    /// `whole`, a chunk of `kind`, or its parts if it's bigger than `limit`.
    fn whole_or_parts(&self, whole: Vec<u8>, kind: u8, document: &[u8], limit: usize) -> Vec<Vec<u8>> {
        if whole.len() <= limit {
            return vec![whole];
        }
        let (mut names, mut label) = (Vec::new(), Vec::new());
        self.put_agents(&mut names, &[]);
        put_label(&mut label, document, &names, &[], &[]);
        in_parts(&whole, kind, &label, limit)
    }

    /// The document at this log's version, as chunks of at most `limit`
    /// bytes: its main sequence, `items`, with its books.
    pub fn state_chunks(
        &self,
        document: &[u8],
        items: impl IntoIterator<Item = T>,
        books: &crate::Accountant,
        limit: usize,
    ) -> Vec<Vec<u8>> {
        debug_assert_eq!(self.union(books.version(), &[]), self.union(self.version(), &[]), "books behind the log");
        self.state_with(document, limit, |w| w.text(None, items, books))
    }

    /// The document at this log's version, as `write` writes it.
    pub(crate) fn state_with(
        &self,
        document: &[u8],
        limit: usize,
        write: impl FnOnce(&mut StateWriter<'_, T>),
    ) -> Vec<Vec<u8>> {
        let limit = limit.min(LIMIT);
        let mut label = Vec::new();
        self.put_known(&mut label, document);
        // What's in a chunk beside its sections; if that's most of it, the
        // chunks are bigger, and come in parts.
        let around = label.len() + 40;
        let room = limit.saturating_sub(around).max(limit / 2).max(64);
        let mut writer = StateWriter::new(*self, room);
        write(&mut writer);
        let mut chunks: Vec<Vec<u8>> = Vec::new();
        for s in &writer.sections {
            match chunks.last_mut() {
                Some(last) if last.len() + s.len() <= room => last.extend_from_slice(s),
                _ => chunks.push(s.clone()),
            }
        }
        let id = crc32c(&writer.sections.concat());
        let n = chunks.len();
        let chunk = |(i, sections): (usize, &Vec<u8>)| {
            let mut body = label.clone();
            body.extend_from_slice(&id.to_le_bytes());
            put_usize(&mut body, i);
            put_usize(&mut body, n);
            body.extend_from_slice(sections);
            self.whole_or_parts(put_chunk(STATE, &body), STATE, document, limit)
        };
        chunks.iter().enumerate().flat_map(chunk).collect()
    }

    /// Events `spans` (sorted, apart) as one chunk, and its label's bytes.
    fn chunk(&self, document: &[u8], spans: &[Range<Lv>]) -> (Vec<u8>, Vec<u8>) {
        let parts = self.encode_parts(spans);
        let mut label = Vec::new();
        put_label(&mut label, document, &parts.names, &parts.edits, &parts.follows);
        let mut body = label.clone();
        body.extend_from_slice(&parts.contents);
        (put_chunk(EDITS, &body), label)
    }

    /// The edits here that a replica at `point` (the label of its
    /// [`known_chunk`](Self::known_chunk), or `None` for one with nothing)
    /// doesn't have, as chunks of at most `limit` bytes: [`LIMIT`] at most.
    /// A limit too small for a chunk's label and 64 bytes more is passed
    /// by as little as that takes.
    pub fn chunks_since(&self, document: &[u8], point: Option<&Label>, limit: usize) -> Vec<Vec<u8>> {
        let theirs = point.map(Label::summary).unwrap_or_default();
        self.chunks(document, &self.missing(&theirs), limit)
    }

    /// Events `spans` (sorted, apart) as chunks of at most `limit` bytes,
    /// each as full as it goes: what to send of edits just made, say.
    pub fn chunks(&self, document: &[u8], spans: &[Range<Lv>], limit: usize) -> Vec<Vec<u8>> {
        let limit = limit.min(LIMIT);
        let mut out = Vec::new();
        let mut left: usize = spans.iter().map(|s| s.len()).sum();
        let mut rest = spans.to_vec();
        rest.reverse();
        let mut guess = limit;
        while left > 0 {
            // As many events as fit: a guess from the last chunk's, then
            // what the size of that says, until it fits and is nearly full.
            let mut n = guess.clamp(1, left);
            let mut best: Option<(usize, Vec<u8>)> = None;
            // How few are known not to fit.
            let mut over = left + 1;
            for _ in 0..8 {
                let (chunk, label) = self.chunk(document, &first(&rest, n));
                if chunk.len() <= limit {
                    let full = n + 1 >= over || chunk.len() * 10 >= limit * 9;
                    let grown = (n * limit * 19 / (chunk.len() * 20)).clamp(n + 1, (over - 1).max(n + 1));
                    if best.as_ref().is_none_or(|(m, _)| n > *m) {
                        best = Some((n, chunk));
                    }
                    if full {
                        break;
                    }
                    n = grown;
                } else if n == 1 {
                    // One edit, too big by itself.
                    best = None;
                    out.extend(in_parts(&chunk, EDITS, &label, limit));
                    skip(&mut rest, 1);
                    left -= 1;
                    break;
                } else {
                    over = over.min(n);
                    let low = best.as_ref().map_or(0, |(m, _)| *m);
                    if low + 1 >= over {
                        break;
                    }
                    n = (n * limit * 9 / (chunk.len() * 10)).clamp(low + 1, over - 1);
                }
            }
            match best {
                Some((n, chunk)) => {
                    out.push(chunk);
                    skip(&mut rest, n);
                    left -= n;
                    guess = n;
                }
                // Halve it until something does.
                None => guess = (n / 2).max(1),
            }
        }
        out
    }
}

/// The first `n` events of `rest`, spans in reverse order.
fn first(rest: &[Range<Lv>], mut n: usize) -> Vec<Range<Lv>> {
    let mut out = Vec::new();
    for s in rest.iter().rev() {
        let m = n.min(s.len());
        if m == 0 {
            break;
        }
        out.push(s.start..s.start + m);
        n -= m;
    }
    out
}

/// Takes the first `n` events off `rest`, spans in reverse order.
fn skip(rest: &mut Vec<Range<Lv>>, mut n: usize) {
    while n > 0 {
        let s = rest.last_mut().expect("as many as are left");
        let m = n.min(s.len());
        s.start += m;
        n -= m;
        if s.start == s.end {
            rest.pop();
        }
    }
}

/// A chunk held until what it follows is here.
struct Early {
    label: Label,
    bytes: Vec<u8>,
    /// Whether it's in the app's storage: given out with a save.
    saved: bool,
}

/// The pieces of a chunk that have come so far.
struct Pieces {
    label: Label,
    /// Each piece's bytes, and the chunk it came in, by where it goes.
    got: BTreeMap<usize, (Vec<u8>, Vec<u8>)>,
    saved: BTreeSet<usize>,
    /// Which came first.
    since: u64,
}

/// What taking in some chunks did.
#[derive(Debug, Default)]
pub struct Arrived {
    /// The labels of those that said what a replica has: answer each with
    /// [`Log::chunks_since`].
    pub known: Vec<Label>,
    /// How many came before what they follow, and are held: ask for that
    /// ([`Inbox::needs`]).
    pub held: usize,
    /// How many were whole but don't hold what they say, and were dropped.
    pub refused: usize,
}

/// Takes in chunks for a log, in any order: those that come before what
/// they follow are held here until it comes. Each document has one.
#[derive(Default)]
pub struct Inbox {
    document: Vec<u8>,
    early: BTreeMap<u64, Early>,
    next: u64,
    /// Which wait for a writer's first so many edits: the first they lack.
    on: BTreeMap<(String, u64), Vec<u64>>,
    pieces: HashMap<(u32, usize), Pieces>,
    /// How many of each writer's edits a state that came is of.
    stood: BTreeMap<String, u64>,
    /// What the app said it can't get.
    unavailable: Vec<Span>,
}

/// How many chunks saying what a replica has can be here in part: a hello
/// whose other parts are lost is never finished, only sent anew.
const HALF_KNOWN: usize = 8;

/// The first thing chunk `label` follows that `log` doesn't have.
fn lacks<T: Element>(log: Log<'_, T>, label: &Label) -> Option<(String, u64)> {
    let before = label.edits.iter().map(|e| (&e.writer, e.from));
    let follows = label.follows.iter().map(|f| (&f.writer, f.to));
    before.chain(follows).find(|&(w, n)| log.known(w) < n).map(|(w, n)| (w.clone(), n))
}

/// Whether a chunk with `label` has an edit `log` doesn't, or the end of a
/// step it doesn't know.
fn has_new<T: Element>(log: Log<'_, T>, label: &Label) -> bool {
    label.edits.iter().zip(&label.ended).any(|(e, &ended)| {
        let end = |agent| StepId { agent, end: e.to - 1 };
        log.known(&e.writer) < e.to || ended && !log.agent_by_name(&e.writer).is_some_and(|a| log.has_step(end(a)))
    })
}

impl Inbox {
    /// One for a document with the app's id `document`: any bytes. With
    /// none, it takes the id of the first chunk that has one.
    pub fn new(document: &[u8]) -> Self {
        Inbox { document: document.to_vec(), ..Inbox::default() }
    }

    /// The document's id: empty if it has none.
    pub fn document(&self) -> &[u8] {
        &self.document
    }

    /// Takes in `bytes`, any number of chunks placed end to end. If any is
    /// damaged, of another document, or of a version this can't read, none
    /// is taken in.
    pub fn receive<T: Element + Codec>(&mut self, log: &mut OpLog<T>, bytes: &[u8]) -> Result<Arrived, ChunkError> {
        let mut raws = Vec::new();
        let mut rest = bytes;
        while !rest.is_empty() {
            let raw = read(rest)?;
            rest = &rest[raw.bytes.len()..];
            raws.push(raw);
        }
        self.check(&raws)?;
        let mut arrived = Arrived::default();
        for raw in raws {
            self.take(log, raw, false, &mut arrived);
        }
        self.drop_old_pieces(log.view());
        Ok(arrived)
    }

    /// Whether `raws` are all of this document, which takes their id if it
    /// had none.
    pub(crate) fn check(&mut self, raws: &[Raw<'_>]) -> Result<(), ChunkError> {
        let mut document = self.document.clone();
        if !raws.iter().all(|raw| is_of(&mut document, &raw.label)) {
            return Err(ChunkError::WrongDocument);
        }
        self.document = document;
        Ok(())
    }

    /// Takes in one chunk of this document, `saved` if it's from the app's
    /// storage.
    pub(crate) fn take<T: Element + Codec>(&mut self, log: &mut OpLog<T>, raw: Raw<'_>, saved: bool, arrived: &mut Arrived) {
        if raw.label.part.is_none() {
            return self.take_whole(log, &raw, saved, arrived);
        }
        // Of edits that are here already, nothing's wanted.
        if raw.label.holds == Holds::Edits && !has_new(log.view(), &raw.label) {
            return;
        }
        if let Some(whole) = self.join(&raw, saved) {
            match read(&whole) {
                Ok(whole) if whole.label.part.is_none() => self.take_whole(log, &whole, saved, arrived),
                _ => arrived.refused += 1,
            }
        }
    }

    /// Adds `raw`, part of a chunk, to the others here: all of that chunk,
    /// if this was the last.
    pub(crate) fn join(&mut self, raw: &Raw<'_>, saved: bool) -> Option<Vec<u8>> {
        let part = raw.label.part.as_ref()?;
        let mut input = raw.contents;
        let head = (|| {
            get_bytes(&mut input, 1)?;
            let of = get_usize(&mut input)?;
            let crc = u32::from_le_bytes(get_bytes(&mut input, 4)?.try_into().expect("four bytes"));
            get_usize(&mut input)?;
            Ok::<_, DecodeError>((crc, of))
        })();
        let key = head.expect("read with the label");
        self.next += 1;
        let pieces = self.pieces.entry(key).or_insert_with(|| Pieces {
            label: raw.label.clone(),
            got: BTreeMap::new(),
            saved: BTreeSet::new(),
            since: self.next,
        });
        // Of two at one place, the longer: they may be cut to other sizes.
        if pieces.got.get(&part.from).is_none_or(|(got, _)| got.len() < input.len()) {
            pieces.got.insert(part.from, (input.to_vec(), raw.bytes.to_vec()));
            pieces.saved.remove(&part.from);
        }
        if saved {
            pieces.saved.insert(part.from);
        }
        let mut whole: Vec<u8> = Vec::new();
        for (&from, (piece, _)) in &pieces.got {
            if from > whole.len() {
                return None;
            }
            let new = whole.len() - from;
            whole.extend_from_slice(piece.get(new..).unwrap_or(&[]));
        }
        if whole.len() < key.1 {
            return None;
        }
        self.pieces.remove(&key);
        Some(whole)
    }

    /// Forgets the pieces of chunks that have since come another way.
    pub(crate) fn drop_old_pieces<T: Element>(&mut self, log: Log<'_, T>) {
        self.pieces.retain(|_, p| p.label.holds != Holds::Edits || has_new(log, &p.label));
        let mut known: Vec<u64> =
            self.pieces.values().filter(|p| p.label.holds == Holds::Known).map(|p| p.since).collect();
        if known.len() > HALF_KNOWN {
            known.sort_unstable();
            let from = known[known.len() - HALF_KNOWN];
            self.pieces.retain(|_, p| p.label.holds != Holds::Known || p.since >= from);
        }
    }

    fn take_whole<T: Element + Codec>(&mut self, log: &mut OpLog<T>, raw: &Raw<'_>, saved: bool, arrived: &mut Arrived) {
        match raw.label.holds {
            Holds::Edits => {}
            Holds::Known => return arrived.known.push(raw.label.clone()),
            // It's for opening with: here it only says what there is.
            Holds::State => {
                for e in &raw.label.edits {
                    let n = self.stood.entry(e.writer.clone()).or_default();
                    *n = e.to.max(*n);
                }
                return;
            }
            Holds::Unknown => return,
        }
        if let Some(lack) = lacks(log.view(), &raw.label) {
            arrived.held += 1;
            let same = self.on.entry(lack).or_default();
            if let Some(id) = same.iter().find(|id| self.early[id].bytes == raw.bytes) {
                self.early.get_mut(id).expect("held").saved |= saved;
            } else {
                same.push(self.next);
                self.early.insert(self.next, Early { label: raw.label.clone(), bytes: raw.bytes.to_vec(), saved });
                self.next += 1;
            }
            return;
        }
        if log.decode_contents(&raw.names, raw.contents).is_err() {
            arrived.refused += 1;
            return;
        }
        // Now what was waiting for these, and for those in turn.
        let mut writers = raw.names.names.clone();
        while let Some(writer) = writers.pop() {
            let have = log.known(&writer);
            let ready: Vec<(String, u64)> =
                self.on.range((writer.clone(), 0)..=(writer, have)).map(|(k, _)| k.clone()).collect();
            for key in ready {
                for id in self.on.remove(&key).expect("listed") {
                    if let Some(lack) = lacks(log.view(), &self.early[&id].label) {
                        self.on.entry(lack).or_default().push(id);
                        continue;
                    }
                    let early = self.early.remove(&id).expect("held");
                    let raw = read(&early.bytes).expect("read when it came");
                    if log.decode_contents(&raw.names, raw.contents).is_ok() {
                        writers.extend(raw.names.names);
                    } else {
                        arrived.refused += 1;
                    }
                }
            }
        }
    }

    /// Whether anything is held that waits for other edits.
    pub fn is_waiting(&self) -> bool {
        !self.early.is_empty()
    }

    /// The edits to ask for: what those held follow, those a state that
    /// came is of, the rest of a chunk
    /// that's come in part, and the ends of steps that undo would come to,
    /// but for what the app [can't get](Self::cant_get).
    pub fn needs<T: Element>(&self, log: Log<'_, T>) -> Vec<Span> {
        // Of each writer, the most any follows; of a chunk in pieces, all.
        let mut most: BTreeMap<&str, u64> = self.stood.iter().map(|(w, &n)| (w.as_str(), n)).collect();
        let mut out: Vec<Span> = Vec::new();
        for l in self.early.values().map(|e| &e.label).chain(self.pieces.values().map(|p| &p.label)) {
            let before = l.edits.iter().map(|e| (&e.writer, e.from));
            for (w, n) in before.chain(l.follows.iter().map(|f| (&f.writer, f.to))) {
                let m = most.entry(w).or_default();
                *m = n.max(*m);
            }
        }
        for (w, n) in most {
            let have = log.known(w);
            if have < n {
                out.push(Span::new(w, have..n));
            }
        }
        for e in self.early.values().flat_map(|e| &e.label.edits) {
            out = without(out, e);
        }
        for e in self.pieces.values().flat_map(|p| &p.label.edits) {
            if !self.early.values().any(|h| h.label.edits.contains(e)) {
                out.push(e.clone());
            }
        }
        // And the ends of steps others name as before them.
        out.extend(log.steps_awaited());
        for u in &self.unavailable {
            out = without(out, u);
        }
        joined(out)
    }

    /// Notes that the app can't get `spans`: they're not asked for again.
    /// What waits for them stays held, and is still taken in if they come.
    /// Undo no longer waits for the steps they end: it stops there.
    pub fn cant_get<T: Element>(&mut self, log: &mut OpLog<T>, spans: &[Span]) {
        for s in spans {
            log.without_steps(s);
            self.unavailable.push(s.clone());
        }
    }

    /// The edits held: here, but in no document until what they follow
    /// comes.
    pub fn held(&self) -> Vec<Span> {
        joined(self.early.values().flat_map(|e| e.label.edits.clone()).collect())
    }

    /// What's held and not yet saved: it's saved now.
    pub(crate) fn unsaved(&mut self) -> Vec<Vec<u8>> {
        let mut out = Vec::new();
        for e in self.early.values_mut().filter(|e| !e.saved) {
            e.saved = true;
            out.push(e.bytes.clone());
        }
        for p in self.pieces.values_mut().filter(|p| p.label.holds == Holds::Edits) {
            for (&at, (_, chunk)) in &p.got {
                if p.saved.insert(at) {
                    out.push(chunk.clone());
                }
            }
        }
        out
    }

    /// Everything held, as chunks: for a whole new save.
    pub(crate) fn forget_saved(&mut self) {
        self.early.values_mut().for_each(|e| e.saved = false);
        self.pieces.values_mut().for_each(|p| p.saved.clear());
    }
}

/// Whether a chunk with `label` can be of `document`, which takes its id if
/// it had none. A chunk that names no document is of any.
pub(crate) fn is_of(document: &mut Vec<u8>, label: &Label) -> bool {
    if document.is_empty() {
        document.clone_from(&label.document);
    }
    label.document.is_empty() || *document == label.document
}

/// `spans` in order, each edit once.
fn joined(mut spans: Vec<Span>) -> Vec<Span> {
    spans.sort();
    let mut out: Vec<Span> = Vec::new();
    for s in spans {
        match out.last_mut() {
            Some(last) if last.writer == s.writer && s.from <= last.to => last.to = last.to.max(s.to),
            _ => out.push(s),
        }
    }
    out
}

/// `spans` without what's in `gone`.
fn without(spans: Vec<Span>, gone: &Span) -> Vec<Span> {
    let mut out = Vec::new();
    for s in spans {
        if !s.overlaps(gone) {
            out.push(s);
            continue;
        }
        for r in [s.from..gone.from, gone.to..s.to] {
            if r.start < r.end {
                out.push(Span::new(&s.writer, r));
            }
        }
    }
    out
}

impl Label {
    /// What a replica that said [`Known`](Holds::Known) has.
    pub(crate) fn summary(&self) -> Summary {
        let had = self.edits.iter().zip(&self.ended).filter(|(e, _)| e.from == 0);
        Summary::of(had.map(|(e, &ended)| (e.writer.clone(), e.to, ended)))
    }
}

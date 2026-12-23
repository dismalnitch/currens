//! A document as it stands (#121): its current state as chunks, to open it
//! without replaying its history, or to read it with no history at all.
//!
//! A state names the exact edits it's of (its label's `edits`), and is good
//! wherever those are: nothing in it is numbered as this replica numbers
//! it. It's made of sections, each a stretch of one container that says
//! where in it it belongs; a state too big for one chunk has its sections
//! spread over several, and is read once all of them are there.
//!
//! ```text
//! contents  = the state's id (4 bytes: a CRC-32C of all its sections),
//!             which of its chunks this is, of how many, then sections
//! section   = kind (byte), length, body. A kind not known is skipped
//! container = 0: the content, or the root map; or an event, plus 1
//! event     = agent (an index into the label's), seq
//! body of
//!   1 text    = container, at, of how many items, count, items as a run,
//!               who they are, headings, headings that don't show
//!     who     = count, then each run: agent, seq (less where that agent's
//!               run before ended), length
//!     headings = count, then each: how far past the one before, level
//!     ...that don't show = count, then each: event, level, where it was
//!               (0: not known; or the place, plus 1)
//!   2 removed = container, count, then each run of deletes and the items
//!               they removed: event, how many times 2 (plus 1 if the items
//!               run backwards), event. Only the latest: for undo
//!   3 map     = container, count, then each: key, the event that wrote it,
//!               0 (it's removed) or 1 and the value
//!   4 list    = container, at, of how many, count, then each: event, value
//!   5 tree    = container, at, of how many, count, then each node, parents
//!               first and siblings in order: event, container (its parent)
//! ```
//!
//! A state can always be made again from the history, so how it's written
//! can grow: a section kind added later is one an older version skips.

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::ops::Range;

use crate::items::{Element, Held};
use crate::accountant::Accountant;
use crate::chunk::{ChunkError, Holds, Inbox, Label, Span};
use crate::codec::{Codec, DecodeError, get_bytes, get_str, get_usize, get_varint, put_str, put_usize, put_varint};
use crate::encode::{RawValue, get_value, put_value};
use crate::oplog::{Log, Lv, OpLog};
use crate::value::{ContainerKind, Value};

const TEXT: u8 = 1;
const REMOVED: u8 = 2;
const MAP: u8 = 3;
const LIST: u8 = 4;
const TREE: u8 = 5;

/// Writes a state's sections, each at most `room` bytes unless one thing in
/// it is more by itself.
pub(crate) struct StateWriter<'a, T: Element> {
    log: Log<'a, T>,
    /// Where each agent is in the label's.
    index: Vec<usize>,
    room: usize,
    pub(crate) sections: Vec<Vec<u8>>,
}

impl<'a, T: Element> StateWriter<'a, T> {
    pub(crate) fn new(log: Log<'a, T>, room: usize) -> Self {
        let mut index = vec![usize::MAX; log.agents.len()];
        for (i, a) in log.agents_with_events().enumerate() {
            index[a.index()] = i;
        }
        StateWriter { log, index, room, sections: Vec::new() }
    }

    fn put_event(&self, out: &mut Vec<u8>, lv: Lv) {
        let run = self.log.entry_of(lv);
        put_usize(out, self.index[run.agent.index()]);
        put_varint(out, run.seq + (lv - run.start) as u64);
    }

    fn put_container(&self, out: &mut Vec<u8>, c: Option<Lv>) {
        match c {
            None => put_usize(out, 0),
            Some(lv) => {
                let run = self.log.entry_of(lv);
                put_usize(out, self.index[run.agent.index()] + 1);
                put_varint(out, run.seq + (lv - run.start) as u64);
            }
        }
    }

    /// Writes `len` things as sections of `kind`, as many in each as fit:
    /// `write` writes those in a range. Ranges come in order, but one that
    /// was too big comes again, shorter. Nothing at all is one section too.
    fn fit(&mut self, kind: u8, len: usize, mut write: impl FnMut(&Self, Range<usize>, &mut Vec<u8>)) {
        let room = self.room.saturating_sub(8).max(1);
        let (mut at, mut n) = (0, len.min(room));
        loop {
            let mut body = Vec::new();
            write(self, at..at + n, &mut body);
            if body.len() > room && n > 1 {
                n = (n * room / body.len() * 9 / 10).clamp(1, n - 1);
                continue;
            }
            let mut section = vec![kind];
            put_usize(&mut section, body.len());
            section.extend_from_slice(&body);
            self.sections.push(section);
            at += n;
            if at == len {
                return;
            }
            n = (n.max(1) * room / body.len() * 19 / 20).clamp(1, len - at);
        }
    }

    /// The content (`c` is `None`) or a text: its items, and its books.
    pub(crate) fn text<I: Clone + Codec>(&mut self, c: Option<Lv>, items: impl IntoIterator<Item = I>, books: &Accountant) {
        let len = books.len();
        let (levels, hidden) = books.marks();
        let mut items = items.into_iter();
        // Those not written yet, from `from` on.
        let (mut held, mut from): (Vec<I>, usize) = (Vec::new(), 0);
        self.fit(TEXT, len, |w, range, out| {
            held.drain(..range.start - from);
            from = range.start;
            held.extend(items.by_ref().take(range.len().saturating_sub(held.len())));
            debug_assert!(held.len() >= range.len(), "the books are the document's");
            w.put_container(out, c);
            put_usize(out, range.start);
            put_usize(out, len);
            put_usize(out, range.len());
            I::encode_run(&held[..range.len()], out);
            w.put_who(out, books.identities().runs_in(range.clone()));
            let (a, b) = (levels.partition_point(|l| l.0 < range.start), levels.partition_point(|l| l.0 < range.end));
            put_usize(out, b - a);
            let mut last = range.start;
            for &(pos, level) in &levels[a..b] {
                put_usize(out, pos - last);
                out.push(level);
                last = pos;
            }
            // Each hidden one with the stretch its place is in; those at the
            // end, or with no place known, with the last.
            let here = |at: Option<usize>| match at {
                Some(at) if at < len => range.contains(&at),
                _ => range.end == len,
            };
            put_usize(out, hidden.iter().filter(|h| here(h.2)).count());
            for &(item, level, at) in hidden.iter().filter(|h| here(h.2)) {
                w.put_event(out, item);
                out.push(level);
                put_usize(out, at.map_or(0, |at| at + 1));
            }
        });
        let removed = self.removed_runs(books);
        if !removed.is_empty() {
            self.fit(REMOVED, removed.len(), |w, range, out| {
                w.put_container(out, c);
                put_usize(out, range.len());
                for &(delete, n, item, down) in &removed[range] {
                    w.put_event(out, delete);
                    put_usize(out, n << 1 | usize::from(down));
                    w.put_event(out, item);
                }
            });
        }
    }

    /// Runs of events, by agent and seq.
    fn put_who(&self, out: &mut Vec<u8>, runs: impl Iterator<Item = Range<Lv>>) {
        let mut spans: Vec<(usize, u64, u64)> = Vec::new();
        for mut r in runs {
            while !r.is_empty() {
                let run = self.log.entry_of(r.start);
                let end = run.end().min(r.end);
                let agent = self.index[run.agent.index()];
                let (seq, n) = (run.seq + (r.start - run.start) as u64, (end - r.start) as u64);
                match spans.last_mut() {
                    Some(last) if last.0 == agent && last.1 + last.2 == seq => last.2 += n,
                    _ => spans.push((agent, seq, n)),
                }
                r.start = end;
            }
        }
        put_usize(out, spans.len());
        let mut ends = vec![0u64; self.index.len()];
        for (agent, seq, n) in spans {
            put_usize(out, agent);
            (seq as i64 - ends[agent] as i64).encode(out);
            put_varint(out, n);
            ends[agent] = seq + n;
        }
    }

    /// What the latest deletes removed, in runs: the first delete, how
    /// many, the first item, and whether the items run backwards.
    fn removed_runs(&self, books: &Accountant) -> Vec<(Lv, usize, Lv, bool)> {
        let mut out: Vec<(Lv, usize, Lv, bool)> = Vec::new();
        // The runs this delete and the item just before are in: a run of
        // these stays in one of each, so each has one name to go by.
        let (mut dels, mut items) = (0..0, 0..0);
        for (delete, item) in books.identities().latest_removed() {
            let same = dels.contains(&delete) && items.contains(&item);
            if let Some((d, n, i, down)) = out.last_mut()
                && same
                && *d + *n == delete
            {
                let up_to = *i + *n == item && (*n == 1 || !*down);
                let down_to = i.checked_sub(*n) == Some(item) && (*n == 1 || *down);
                if up_to || down_to {
                    *down = down_to;
                    *n += 1;
                    continue;
                }
            }
            let run = |lv: Lv| {
                let r = self.log.entry_of(lv);
                r.start..r.end()
            };
            (dels, items) = (run(delete), run(item));
            out.push((delete, 1, item, false));
        }
        out
    }

    fn put_value(&self, out: &mut Vec<u8>, value: &Value) {
        put_value(out, value, |out, lv| self.put_event(out, lv));
    }

    /// A map (`None`: the root's): each key ever written, the write that
    /// won, and its value, or `None` if it removed the key.
    pub(crate) fn map(&mut self, c: Option<Lv>, keys: &[(&str, Lv, Option<&Value>)]) {
        self.fit(MAP, keys.len(), |w, range, out| {
            w.put_container(out, c);
            put_usize(out, range.len());
            for &(key, by, value) in &keys[range] {
                put_str(out, key);
                w.put_event(out, by);
                match value {
                    None => out.push(0),
                    Some(v) => {
                        out.push(1);
                        w.put_value(out, v);
                    }
                }
            }
        });
    }

    pub(crate) fn list(&mut self, c: Lv, items: &[(Lv, Value)]) {
        self.fit(LIST, items.len(), |w, range, out| {
            w.put_container(out, Some(c));
            put_usize(out, range.start);
            put_usize(out, items.len());
            put_usize(out, range.len());
            for (item, value) in &items[range] {
                w.put_event(out, *item);
                w.put_value(out, value);
            }
        });
    }

    /// A tree's nodes, parents first, each with its parent.
    pub(crate) fn tree(&mut self, c: Lv, nodes: &[(Lv, Option<Lv>)]) {
        self.fit(TREE, nodes.len(), |w, range, out| {
            w.put_container(out, Some(c));
            put_usize(out, range.start);
            put_usize(out, nodes.len());
            put_usize(out, range.len());
            for &(node, parent) in &nodes[range] {
                w.put_event(out, node);
                w.put_container(out, parent);
            }
        });
    }
}

// ---- Reading ----

/// The whole chunks in an app's storage, in the order they lie.
pub(crate) struct Stored<'a> {
    pub(crate) chunks: Vec<crate::chunk::Raw<'a>>,
    /// Where the last whole one ends.
    pub(crate) good: usize,
    /// Whether anything among or after them was cut off or damaged.
    pub(crate) damaged: bool,
    /// How many were whole, but don't say what a chunk does.
    pub(crate) malformed: usize,
}

/// Finds the whole chunks in `bytes`, whatever's between them. An error if
/// there are bytes but no chunk, or a chunk of a version this can't read:
/// what it holds would be left out unsaid.
pub(crate) fn stored(bytes: &[u8]) -> Result<Stored<'_>, ChunkError> {
    let mut out = Stored { chunks: Vec::new(), good: 0, damaged: false, malformed: 0 };
    let mut at = 0;
    while at < bytes.len() {
        let rest = &bytes[at..];
        match crate::chunk::read(rest) {
            Ok(raw) => {
                at += raw.bytes.len();
                out.good = at;
                out.chunks.push(raw);
            }
            Err(ChunkError::Version(v)) => return Err(ChunkError::Version(v)),
            Err(ChunkError::Malformed) => {
                at += crate::chunk::len(rest)?;
                out.good = at;
                out.malformed += 1;
            }
            Err(_) => {
                out.damaged = true;
                at += crate::chunk::next_start(rest);
            }
        }
    }
    if out.good == 0 && !bytes.is_empty() {
        crate::chunk::read(bytes)?;
    }
    Ok(out)
}

/// One of a state's chunks: its label, and its sections.
struct Piece<'a> {
    label: Label,
    agents: Vec<String>,
    sections: Cow<'a, [u8]>,
}

/// A whole state: all its chunks, in order.
pub(crate) struct Stands<'a> {
    pieces: Vec<Piece<'a>>,
}

/// The whole states among some chunks, the last to be finished last.
pub(crate) fn states<'a>(chunks: &[crate::chunk::Raw<'a>]) -> Vec<Stands<'a>> {
    let mut joined: Inbox = Inbox::default();
    let mut some: BTreeMap<(u32, usize), BTreeMap<usize, Piece<'a>>> = BTreeMap::new();
    let mut out = Vec::new();
    for raw in chunks.iter().filter(|r| r.label.holds == Holds::State) {
        let whole;
        let (label, agents, contents) = if raw.label.part.is_none() {
            (raw.label.clone(), raw.names.names.clone(), Cow::Borrowed(raw.contents))
        } else if let Some(bytes) = joined.join(raw, true) {
            whole = bytes;
            match crate::chunk::read(&whole) {
                Ok(r) if r.label.part.is_none() => (r.label.clone(), r.names.names.clone(), Cow::Owned(r.contents.to_vec())),
                _ => continue,
            }
        } else {
            continue;
        };
        let mut input = &contents[..];
        let head = (|| {
            let id = u32::from_le_bytes(get_bytes(&mut input, 4)?.try_into().expect("four bytes"));
            Ok::<_, DecodeError>((id, get_usize(&mut input)?, get_usize(&mut input)?))
        })();
        let Ok((id, i, n)) = head else { continue };
        if i >= n {
            continue;
        }
        let skip = contents.len() - input.len();
        let sections = match contents {
            Cow::Borrowed(b) => Cow::Borrowed(&b[skip..]),
            Cow::Owned(b) => Cow::Owned(b[skip..].to_vec()),
        };
        let got = some.entry((id, n)).or_default();
        got.insert(i, Piece { label, agents, sections });
        if got.len() == n {
            let pieces = some.remove(&(id, n)).expect("just added to").into_values().collect();
            out.push(Stands { pieces });
        }
    }
    out
}

/// A text as a state has it, its items and marks by this log's numbers.
struct Read<T: Element> {
    items: T::Held,
    of: usize,
    runs: Vec<Range<Lv>>,
    levels: Vec<(usize, u8)>,
    hidden: Vec<(Lv, u8, Option<usize>)>,
    removed: Vec<(Lv, Lv)>,
}

type Section<'a> = (u8, &'a [u8]);

impl Stands<'_> {
    /// The edits it's of.
    pub(crate) fn edits(&self) -> &[Span] {
        &self.pieces[0].label.edits
    }

    /// Its sections, each with the agents its events are named by.
    fn sections(&self) -> Result<Vec<(&[String], Section<'_>)>, DecodeError> {
        let mut out = Vec::new();
        for p in &self.pieces {
            let mut input = &p.sections[..];
            while !input.is_empty() {
                let kind = u8::decode(&mut input)?;
                let n = get_usize(&mut input)?;
                out.push((&p.agents[..], (kind, get_bytes(&mut input, n)?)));
            }
        }
        Ok(out)
    }

    /// Its texts, each with its books at `version`, the latest of its edits
    /// in `log`, which has all of them.
    #[allow(clippy::type_complexity)]
    pub(crate) fn texts<T: Element + Codec>(&self, log: &OpLog<T>) -> Result<Vec<(Option<Lv>, T::Held, Accountant)>, DecodeError> {
        let gone = || DecodeError::Invalid("an event this log doesn't have");
        let lasts = self
            .edits()
            .iter()
            .map(|e| log.agent_by_name(&e.writer).and_then(|a| log.find(a, e.to - 1)).ok_or_else(gone))
            .collect::<Result<Vec<Lv>, _>>()?;
        let version = log.union(&lasts, &[]);
        let mut texts: BTreeMap<Option<Lv>, Read<T>> = BTreeMap::new();
        for (agents, (kind, body)) in self.sections()? {
            if kind != TEXT && kind != REMOVED {
                continue;
            }
            let input = &mut &body[..];
            let ids = agents.iter().map(|a| log.agent_by_name(a)).collect::<Vec<_>>();
            let find = |agent: usize, seq: u64| ids.get(agent).copied().flatten().and_then(|a| log.find(a, seq)).ok_or_else(gone);
            let event = |input: &mut &[u8]| find(get_usize(input)?, get_varint(input)?);
            let c = match get_usize(input)? {
                0 => None,
                a => Some(find(a - 1, get_varint(input)?)?),
            };
            if kind == REMOVED {
                let text = texts.get_mut(&c).ok_or(DecodeError::Invalid("deletes of no text"))?;
                // Consecutive edits of one writer needn't be numbered one
                // after another here.
                let all = |agent: usize, seqs: Option<Range<u64>>| {
                    let spans = ids.get(agent).copied().flatten().zip(seqs).and_then(|(a, seqs)| log.spans_of_seqs(a, seqs));
                    Ok::<_, DecodeError>(spans.ok_or_else(gone)?.into_iter().flatten().collect::<Vec<Lv>>())
                };
                for _ in 0..get_usize(input)? {
                    let (agent, seq, n) = (get_usize(input)?, get_varint(input)?, get_varint(input)?);
                    let (n, down) = (n >> 1, n & 1 == 1);
                    let deletes = all(agent, seq.checked_add(n).map(|end| seq..end))?;
                    let (agent, seq) = (get_usize(input)?, get_varint(input)?);
                    let items = if down {
                        let mut items = all(agent, seq.checked_add(1).and_then(|end| Some(end.checked_sub(n)?..end)))?;
                        items.reverse();
                        items
                    } else {
                        all(agent, seq.checked_add(n).map(|end| seq..end))?
                    };
                    text.removed.extend(deletes.into_iter().zip(items));
                }
                continue;
            }
            let (at, of, n) = (get_usize(input)?, get_usize(input)?, get_usize(input)?);
            let text = texts.entry(c).or_insert_with(|| Read {
                items: T::Held::default(),
                of,
                runs: Vec::new(),
                levels: Vec::new(),
                hidden: Vec::new(),
                removed: Vec::new(),
            });
            if at != text.items.count() || of != text.of {
                return Err(DecodeError::Invalid("a stretch out of its place"));
            }
            T::decode_run(n, input)?.into_iter().for_each(|i| text.items.put(i));
            let mut ends = vec![0u64; agents.len()];
            let mut named = 0;
            for _ in 0..get_usize(input)? {
                let agent = get_usize(input)?;
                let end = ends.get_mut(agent).ok_or_else(gone)?;
                let seq = i64::decode(input)?.checked_add_unsigned(*end).and_then(|s| u64::try_from(s).ok());
                let seq = seq.ok_or(DecodeError::Overflow)?;
                let len = get_varint(input)?;
                *end = seq.checked_add(len).ok_or(DecodeError::Overflow)?;
                named += len as usize;
                let id = ids[agent].ok_or_else(gone)?;
                for r in log.spans_of_seqs(id, seq..*end).ok_or_else(gone)? {
                    match text.runs.last_mut() {
                        Some(last) if last.end == r.start => last.end = r.end,
                        _ => text.runs.push(r),
                    }
                }
            }
            if named != n {
                return Err(DecodeError::Invalid("names for another stretch"));
            }
            let mut pos = at;
            for _ in 0..get_usize(input)? {
                pos = pos.checked_add(get_usize(input)?).filter(|&p| p < at + n).ok_or(DecodeError::Overflow)?;
                text.levels.push((pos, u8::decode(input)?));
            }
            for _ in 0..get_usize(input)? {
                let (item, level, place) = (event(input)?, u8::decode(input)?, get_usize(input)?);
                text.hidden.push((item, level, place.checked_sub(1)));
            }
            if !input.is_empty() {
                return Err(DecodeError::Invalid("bytes after a stretch"));
            }
        }
        texts
            .into_iter()
            .map(|(c, t)| {
                if t.items.count() != t.of {
                    return Err(DecodeError::Invalid("a text with a stretch missing"));
                }
                Ok((c, t.items, Accountant::standing(&version, &t.runs, &t.levels, &t.hidden, t.removed)?))
            })
            .collect()
    }
}

// ---- With no history ----

/// An edit by its name, the same on every replica: a container's, for the
/// edit that made it, a list item's, or a tree node's.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Name {
    pub writer: String,
    pub edit: u64,
}

/// What a map's key or a list's item holds.
#[derive(Clone, Debug, PartialEq)]
pub enum Shown {
    /// A plain value.
    Value(Value),
    Text(Name),
    Map(Name),
    List(Name),
    Tree(Name),
    /// An edit it refers to: a character, say, or a node.
    Edit(Name),
}

/// A text, as it stood.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ShownText {
    pub text: String,
    /// Where each heading's paragraph starts, in bytes, and its level.
    pub headings: Vec<(usize, u8)>,
}

/// A document as it stood when its app stored it, read with none of its
/// history: to show it straight away, or somewhere that only shows it. To
/// edit it, [open](crate::Doc::open) it.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Snapshot {
    /// The document's id, as the app gave it.
    pub document: Vec<u8>,
    /// The edits it's of.
    pub edits: Vec<Span>,
    texts: BTreeMap<Option<Name>, ShownText>,
    maps: BTreeMap<Option<Name>, BTreeMap<String, Shown>>,
    lists: BTreeMap<Name, Vec<(Name, Shown)>>,
    trees: BTreeMap<Name, Vec<(Name, Option<Name>)>>,
    /// The kinds of containers there are, as what refers to one only says
    /// which.
    kinds: BTreeMap<Name, ContainerKind>,
}

impl Snapshot {
    /// The latest state among stored chunks: `None` if they have no whole
    /// one, or have edits it isn't of, or any of them is damaged, so
    /// opening the document could show something else.
    pub fn read(chunks: &[u8]) -> Result<Option<Snapshot>, ChunkError> {
        let Some((document, state)) = latest(chunks)? else {
            return Ok(None);
        };
        Ok(Some(Snapshot { document, edits: state.edits().to_vec(), ..Self::of(&state, false)? }))
    }

    /// The document's main text, if it has one.
    pub fn content(&self) -> Option<&ShownText> {
        self.texts.get(&None)
    }

    pub fn text(&self, id: &Name) -> Option<&ShownText> {
        self.texts.get(&Some(id.clone()))
    }

    /// The keys of `map` (`None`: the root map) and what they hold.
    pub fn map(&self, map: Option<&Name>) -> impl Iterator<Item = (&str, &Shown)> {
        self.maps.get(&map.cloned()).into_iter().flatten().map(|(k, v)| (k.as_str(), v))
    }

    /// What `key` of `map` (`None`: the root map) holds.
    pub fn get(&self, map: Option<&Name>, key: &str) -> Option<&Shown> {
        self.maps.get(&map.cloned())?.get(key)
    }

    /// A list's items, in order.
    pub fn list(&self, id: &Name) -> Option<&[(Name, Shown)]> {
        self.lists.get(id).map(Vec::as_slice)
    }

    /// A tree's nodes, each with its parent (`None`: it's at the top):
    /// parents before their children, and siblings in order. A node is a
    /// [`map`](Self::map) too.
    pub fn tree(&self, id: &Name) -> Option<&[(Name, Option<Name>)]> {
        self.trees.get(id).map(Vec::as_slice)
    }

    /// Reads a state: all of it, or its content alone.
    fn of(state: &Stands<'_>, content: bool) -> Result<Snapshot, DecodeError> {
        let mut out = Snapshot::default();
        // What refers to a container, until all of them are known.
        for (agents, (kind, body)) in state.sections()? {
            let input = &mut &body[..];
            let name = |agent: usize, edit: u64| {
                let writer = agents.get(agent).ok_or(DecodeError::Invalid("an agent the chunk doesn't name"))?;
                Ok::<_, DecodeError>(Name { writer: writer.clone(), edit })
            };
            let event = |input: &mut &[u8]| name(get_usize(input)?, get_varint(input)?);
            let container = |input: &mut &[u8]| {
                Ok::<_, DecodeError>(match get_usize(input)? {
                    0 => None,
                    a => Some(name(a - 1, get_varint(input)?)?),
                })
            };
            let shown = |input: &mut &[u8], by: &Name| {
                Ok::<_, DecodeError>(match get_value(input, event)? {
                    RawValue::Ref(n) => Shown::Edit(n),
                    RawValue::Value(Value::New(k)) => Shown::of(k, by.clone()),
                    RawValue::Value(v) => Shown::Value(v),
                })
            };
            if !matches!(kind, TEXT | MAP | LIST | TREE) || content && kind != TEXT {
                continue;
            }
            let c = container(input)?;
            if content && c.is_some() {
                continue;
            }
            let named = || c.clone().ok_or(DecodeError::Invalid("a container with no name"));
            let mut is = |kind| out.kinds.extend(c.clone().map(|c| (c, kind)));
            let place = |input: &mut &[u8]| Ok::<_, DecodeError>((get_usize(input)?, get_usize(input)?));
            match kind {
                TEXT => {
                    is(ContainerKind::Text);
                    place(input)?;
                    let n = get_usize(input)?;
                    let items = crate::text::Piece::decode_run(n, input)?;
                    for _ in 0..get_usize(input)? {
                        (get_usize(input)?, i64::decode(input)?, get_varint(input)?);
                    }
                    let mut heads = Vec::new();
                    let mut at: usize = 0;
                    for _ in 0..get_usize(input)? {
                        at = at.checked_add(get_usize(input)?).ok_or(DecodeError::Overflow)?;
                        heads.push((at, u8::decode(input)?));
                    }
                    let text = out.texts.entry(c.clone()).or_default();
                    let mut heads = heads.into_iter().peekable();
                    for (i, piece) in items.into_iter().enumerate() {
                        if let Some((_, level)) = heads.next_if(|h| h.0 == i) {
                            text.headings.push((text.text.len(), level));
                        }
                        if let crate::text::Piece::Char(ch) = piece {
                            text.text.push(ch);
                        }
                    }
                }
                MAP => {
                    is(ContainerKind::Map);
                    let map = out.maps.entry(c.clone()).or_default();
                    for _ in 0..get_usize(input)? {
                        let key = get_str(input)?.to_string();
                        let by = event(input)?;
                        if u8::decode(input)? != 0 {
                            map.insert(key, shown(input, &by)?);
                        }
                    }
                }
                LIST => {
                    is(ContainerKind::List);
                    place(input)?;
                    let list = out.lists.entry(named()?).or_default();
                    for _ in 0..get_usize(input)? {
                        let item = event(input)?;
                        let value = shown(input, &item)?;
                        list.push((item, value));
                    }
                }
                _ => {
                    is(ContainerKind::Tree);
                    place(input)?;
                    let tree = out.trees.entry(named()?).or_default();
                    for _ in 0..get_usize(input)? {
                        tree.push((event(input)?, container(input)?));
                    }
                }
            }
        }
        // An undo puts a container back by its name alone.
        let kinds = std::mem::take(&mut out.kinds);
        let values = out.maps.values_mut().flat_map(|m| m.values_mut());
        for v in values.chain(out.lists.values_mut().flatten().map(|(_, v)| v)) {
            if let Shown::Edit(n) = v
                && let Some(&kind) = kinds.get(n)
            {
                *v = Shown::of(kind, n.clone());
            }
        }
        out.kinds = kinds;
        Ok(out)
    }
}

impl Shown {
    fn of(kind: ContainerKind, id: Name) -> Shown {
        match kind {
            ContainerKind::Text => Shown::Text(id),
            ContainerKind::Map => Shown::Map(id),
            ContainerKind::List => Shown::List(id),
            ContainerKind::Tree => Shown::Tree(id),
        }
    }
}

/// The latest whole state in `chunks`, if it's of every edit they have.
fn latest(chunks: &[u8]) -> Result<Option<(Vec<u8>, Stands<'_>)>, ChunkError> {
    let stored = stored(chunks)?;
    if stored.damaged || stored.malformed > 0 {
        return Ok(None);
    }
    let mut most: BTreeMap<&str, u64> = BTreeMap::new();
    for e in stored.chunks.iter().filter(|c| c.label.holds == Holds::Edits).flat_map(|c| &c.label.edits) {
        let n = most.entry(&e.writer).or_default();
        *n = e.to.max(*n);
    }
    let has = |s: &Stands<'_>, w: &str| s.edits().iter().find(|e| e.writer == w).map_or(0, |e| e.to);
    let all = |s: &Stands<'_>| most.iter().all(|(w, &n)| has(s, w) >= n);
    let document = stored.chunks.iter().map(|c| &c.label.document).find(|d| !d.is_empty()).cloned();
    let state = states(&stored.chunks).into_iter().rev().find(all);
    Ok(state.map(|s| (document.unwrap_or_default(), s)))
}

/// The content of the latest state in `chunks`, reading nothing else of it.
pub(crate) fn content(chunks: &[u8]) -> Result<Option<String>, ChunkError> {
    let Some((_, state)) = latest(chunks)? else {
        return Ok(None);
    };
    Ok(Some(Snapshot::of(&state, true)?.texts.remove(&None).unwrap_or_default().text))
}

/// A log and what else is in an app's stored chunks.
pub struct Opened<T: Element> {
    pub log: OpLog<T>,
    /// Holds the chunks that follow what isn't there.
    pub inbox: Inbox,
    /// The document's items and its books, from its latest state, or as at
    /// the start if it has none that's any use: bring them up to the log's
    /// version with [`Accountant::merge`].
    pub items: Vec<T>,
    pub books: Accountant,
    /// Where the last whole chunk ends: keep adding from there.
    pub good: usize,
    /// Whether anything was cut off or damaged. What's whole around it is
    /// taken in; if edits are missing for it, the inbox needs them.
    pub damaged: bool,
    /// How many chunks were whole but don't hold what they say.
    pub refused: usize,
}

/// Opens stored chunks, as a log and its main sequence. No bytes at all are
/// an empty log.
pub fn open<T: Element + Codec>(bytes: &[u8]) -> Result<Opened<T>, ChunkError> {
    let loaded = load(bytes)?;
    let (_, items, books): (_, T::Held, _) = loaded.texts.into_iter().find(|t| t.0.is_none()).unwrap_or_default();
    let items = items.items(0..items.count()).collect();
    let Loaded { log, inbox, good, damaged, refused, .. } = loaded;
    Ok(Opened { log, inbox, items, books, good, damaged, refused })
}

/// [`Opened`], with every text.
pub(crate) struct Loaded<T: Element> {
    pub(crate) log: OpLog<T>,
    pub(crate) inbox: Inbox,
    pub(crate) texts: Vec<(Option<Lv>, T::Held, Accountant)>,
    pub(crate) good: usize,
    pub(crate) damaged: bool,
    pub(crate) refused: usize,
}

pub(crate) fn load<T: Element + Codec>(bytes: &[u8]) -> Result<Loaded<T>, ChunkError> {
    let stored = stored(bytes)?;
    let mut inbox = Inbox::default();
    inbox.check(&stored.chunks)?;
    let states = states(&stored.chunks);
    let mut log = OpLog::new();
    let mut arrived = crate::chunk::Arrived::default();
    for raw in stored.chunks {
        inbox.take(&mut log, raw, true, &mut arrived);
    }
    inbox.drop_old_pieces(log.view());
    // The latest whose edits are all here.
    let here = |s: &&Stands<'_>| s.edits().iter().all(|e| log.known(&e.writer) >= e.to);
    let mut refused = stored.malformed + arrived.refused;
    let mut texts = Vec::new();
    for s in states.iter().rev().filter(here) {
        match s.texts(&log) {
            Ok(t) => {
                texts = t;
                break;
            }
            // The one before, or none: the history has everything.
            Err(_) => refused += 1,
        }
    }
    Ok(Loaded { log, inbox, texts, good: stored.good, damaged: stored.damaged, refused })
}

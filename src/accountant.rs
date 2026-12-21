//! The Accountant: what a replica keeps beside its document, on the CRDT's
//! side, so merges stay cheap and nothing loses track of itself.
//!
//! The document is the replica's own: a `Vec`, a rope, anything that can
//! insert, delete and move items. It never holds CRDT state. The
//! accountant keeps the books instead: the version the document is at, who
//! each item is ([`Identities`]), the watched items ([`Anchors`]), the
//! outline (which items start sections: see `outline.rs`), and the moved
//! blocks (see `blocks.rs`). [`merge`](Accountant::merge) brings
//! them all up to a new version and hands back the [`Change`]s that bring
//! the document there too. That's the whole contract: changes out, books
//! kept.
//!
//! A local edit is an event like any other, made at the accountant's
//! version: the document makes the edit itself, adds the event to the log,
//! and [`record`](Accountant::record)s it, which keeps the books without
//! handing the edit back. Everything from elsewhere is
//! [`merge`](Accountant::merge)d, and its changes applied.

use crate::codec::{DecodeError, get_usize, put_usize};

use crate::anchors::Anchors;
use crate::oplog::Log;
use crate::blocks::Blocks;
use crate::ext::{Ghost, SnapshotExt};
use crate::ids::Identities;
use crate::follow::{Pin, Touched};
use crate::oplog::{Copied, Lv};
use crate::outline::{Ambiguity, Next, Outline, Policies, Policy, Section};
use crate::recent::Recent;
use crate::walk::Change;

#[derive(Clone)]
pub struct Accountant {
    version: Vec<Lv>,
    ids: Identities,
    anchors: Anchors,
    outline: Outline,
    blocks: Blocks,
    /// The books at the latest versions, for a merge to start from.
    pub(crate) recent: Recent,
    /// Each local writer's undo and redo stacks (see `undo.rs`): this
    /// replica's, not saved.
    pub(crate) history: crate::undo::Histories,
    /// The ranges the author defined (#32).
    pub(crate) ranges: crate::ranges::Ranges,
    /// Comments (#33).
    pub(crate) comments: crate::comments::Comments,
    /// Moves' copies (#68), and why each anchor is watched.
    moves: crate::follow::Moves,
    /// Each mark merged along a line (see `graves.rs`): the item it marked,
    /// and the level that item had just before. For an undo, which puts
    /// back the levels its step's marks replaced: memory only.
    pub(crate) marked: std::collections::HashMap<Lv, (Lv, u8)>,
    /// Whether an undo reverses its step's containers last-touched first:
    /// for tests that their reversals commute.
    pub(crate) units_backwards: bool,
}

impl Default for Accountant {
    fn default() -> Self {
        Self::with_window(Identities::WINDOW)
    }
}

impl Accountant {
    /// The books of an empty document.
    pub fn new() -> Self {
        Self::default()
    }

    /// Makes undos reverse their steps' containers in the opposite order:
    /// for tests that container reversals commute (`container.rs`).
    #[doc(hidden)]
    pub fn reverse_units_backwards(&mut self, on: bool) {
        self.units_backwards = on;
    }

    /// The books of an empty document, remembering the latest `window`
    /// deletes (see [`Identities::with_window`]).
    pub fn with_window(window: usize) -> Self {
        Accountant {
            version: Vec::new(),
            ids: Identities::with_window(window),
            anchors: Anchors::new(0),
            outline: Outline::default(),
            blocks: Blocks::default(),
            recent: Recent::default(),
            history: Default::default(),
            ranges: Default::default(),
            comments: crate::comments::Comments::new(0),
            moves: Default::default(),
            marked: Default::default(),
            units_backwards: false,
        }
    }

    /// The version the document is at.
    pub fn version(&self) -> &[Lv] {
        &self.version
    }

    /// Who each of the document's items is.
    pub fn identities(&self) -> &Identities {
        &self.ids
    }

    /// The watched items, and where they are.
    pub fn anchors(&self) -> &Anchors {
        &self.anchors
    }

    /// How many items the document has.
    pub fn len(&self) -> usize {
        self.ids.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Watches the item at `pos`, so it can be found again after any edit,
    /// merge or undo. Returns who it is.
    pub fn watch(&mut self, pos: usize) -> Lv {
        let item = self.ids.item(pos);
        self.moves.watch(&mut self.anchors, &self.ids, pos, item);
        item
    }

    /// Stops watching `item`.
    pub fn unwatch(&mut self, item: Lv) {
        self.moves.unwatch(&mut self.anchors, item);
    }

    /// Where watched `item` is now, following moves (#68): where it shows,
    /// or, if a move took it, where its copy shows. See `follow.rs`.
    pub fn follow(&self, item: Lv) -> crate::Follow {
        self.moves.follow(&self.anchors, item)
    }

    /// The item a move copied `item` from, if a move made it (#68).
    pub fn moved_from(&self, item: Lv) -> Option<Lv> {
        self.moves.source(item)
    }

    /// The copies moves made of `item`.
    pub fn copies(&self, item: Lv) -> Vec<Lv> {
        self.moves.copies_of(item)
    }

    /// The moves `events` (not merged yet) make, undo or redo, in runs:
    /// from their pastes' lineage, and from the deletes they undo. For
    /// saying a move happened (`currens::text`'s `Edit::Moved`): the merge
    /// never needs it.
    pub fn moves_among<T: Clone>(&self, log: Log<'_, T>, events: std::ops::Range<Lv>) -> Vec<Copied> {
        let mut runs = log.copied(events.clone());
        let mut undone = Vec::new();
        for (first, len, run) in log.run_pieces(events) {
            if !matches!(run.op, crate::oplog::RunOp::Undelete { .. }) {
                continue;
            }
            for x in first..first + len {
                let Some(item) = self.ids.removed(log.undeleted(x)) else {
                    continue;
                };
                if let Some(source) = self.moved_from(item) {
                    undone.push((item, source));
                }
                undone.extend(self.copies(item).into_iter().map(|c| (c, item)));
            }
        }
        undone.sort_unstable();
        undone.dedup();
        runs.extend(Copied::runs(undone));
        runs
    }

    /// The sections the document shows, in order: each marked item, where
    /// it is (or, its heading deleted, was), its level, and how it starts.
    pub fn sections(&self) -> Vec<Section> {
        self.outline.sections()
    }

    /// The section `item` starts: from it to the next section at its level
    /// or above, or the end. `None` if it starts none now. Moving a section
    /// is moving this range: [`OpLog::add_move`], then [`merge`](Self::merge).
    pub fn section_range(&self, item: Lv) -> Option<std::ops::Range<usize>> {
        self.outline.range(item)
    }

    /// The moved blocks the document shows, sorted: each active move with
    /// something visible in it, and the positions it covers. For tests.
    #[doc(hidden)]
    pub fn moved_blocks(&self) -> Vec<(Lv, std::ops::Range<usize>, bool, bool)> {
        self.blocks
            .sorted()
            .into_iter()
            .map(|b| (b.lv, b.span, b.hidden.head, b.hidden.tail))
            .collect()
    }

    /// What's been reported since the last time this was called: each
    /// heading deleted, and each such ambiguity resolved (see
    /// [`Ambiguity`]). [`merge`](Self::merge) and [`record`](Self::record)
    /// both report, in the order of the changes that caused them.
    pub fn take_ambiguities(&mut self) -> Vec<Ambiguity> {
        self.outline.take_reports()
    }

    /// The sections whose heading is deleted, and which this replica keeps
    /// a place for (whatever the policy shows): the open ambiguities.
    pub fn headless(&self) -> Vec<Lv> {
        self.outline.headless()
    }

    /// What the outline makes of a section whose heading is deleted, for
    /// each case. The replica's own setting: it isn't saved with the books,
    /// and replicas needn't agree.
    pub fn policies(&self) -> Policies {
        self.outline.policies
    }

    /// Sets what the outline makes of a deleted heading followed by `next`.
    pub fn set_policy(&mut self, next: Next, policy: Policy) {
        self.outline.policies.set(next, policy);
    }

    /// The ranges the author defined that the document shows, by where they
    /// start (see `ranges.rs`).
    pub fn ranges(&self) -> Vec<crate::AuthorRange> {
        self.ranges.all(&|i| self.moved(i))
    }

    /// Range `id`, if the document shows it.
    pub fn range(&self, id: Lv) -> Option<crate::AuthorRange> {
        self.ranges.get(id, &|i| self.moved(i))
    }

    /// Where `item` is now, if a move carried it: its one copy that shows.
    fn moved(&self, item: Lv) -> Option<usize> {
        match self.moves.follow(&self.anchors, item) {
            crate::Follow::Moved(pos) => Some(pos),
            _ => None,
        }
    }

    /// What's pinned to text (comments and ranges) that moving the text at
    /// `stretches` (positions now) would touch, and how: for the editor of
    /// whoever's moving it to ask about before it does (#79, #85).
    pub fn pins_touching(&self, stretches: &[std::ops::Range<usize>]) -> Vec<Touched> {
        let mut stretches: Vec<_> = stretches.iter().filter(|s| !s.is_empty()).cloned().collect();
        stretches.sort_unstable_by_key(|s| s.start);
        let mut out = Vec::new();
        for c in self.comments() {
            if let Some(touch) = crate::follow::touch(&c.span, &stretches) {
                out.push(Touched { pin: Pin::Comment(c.id), touch });
            }
        }
        for r in self.ranges() {
            if let Some(touch) = crate::follow::touch(&r.span, &stretches) {
                out.push(Touched { pin: Pin::Range(r.id), touch });
            }
        }
        out.sort_unstable();
        out
    }

    /// [`merge`](Self::merge), and what's pinned to text that the moves it
    /// brings touched, and how (#85): moves, and undos and redos of them,
    /// from here or elsewhere. For the editor of whoever the pinned thing
    /// is to ask about (#79). A paste moves nothing, so touches nothing.
    pub fn merge_noting_pins<'a, T: Clone>(
        &mut self,
        log: Log<'a, T>,
        to: &[Lv],
    ) -> (Vec<Change<'a, T>>, Vec<Touched>) {
        let all = log.union(&self.version, to);
        let (_, mut new) = log.diff(&self.version, &all);
        new.sort_unstable();
        let mut sides = Vec::new();
        for events in ranges_of(&new) {
            for r in self.moves_among(log, events) {
                sides.push(r.copy..r.copy + r.len);
                sides.push(r.source..r.source + r.len);
            }
        }
        let was = self.ids.shown(&sides);
        // The pinned things' spans before, to classify against what left.
        let spans: Vec<(Pin, std::ops::Range<usize>)> = if was.is_empty() {
            Vec::new()
        } else {
            let mut spans: Vec<_> = self.comments().into_iter().map(|c| (Pin::Comment(c.id), c.span)).collect();
            spans.extend(self.ranges().into_iter().map(|r| (Pin::Range(r.id), r.span)));
            spans
        };
        let changes = self.merge(log, to);
        if was.is_empty() {
            return (changes, Vec::new());
        }
        // What showed before and doesn't now: the text the moves took away,
        // at its positions before.
        let still: Vec<std::ops::Range<Lv>> = self.ids.shown(&sides).into_iter().map(|(r, _)| r).collect();
        let mut stretches: Vec<std::ops::Range<usize>> = Vec::new();
        for (piece, pos) in was {
            for gone in minus(piece.clone(), &still) {
                let at = pos + (gone.start - piece.start);
                stretches.push(at..at + gone.len());
            }
        }
        stretches.sort_unstable_by_key(|s| s.start);
        let mut joined: Vec<std::ops::Range<usize>> = Vec::new();
        for s in stretches {
            match joined.last_mut() {
                Some(j) if s.start <= j.end => j.end = j.end.max(s.end),
                _ => joined.push(s),
            }
        }
        let mut touched: Vec<Touched> = spans
            .into_iter()
            .filter_map(|(pin, span)| crate::follow::touch(&span, &joined).map(|touch| Touched { pin, touch }))
            .collect();
        touched.sort_unstable();
        (changes, touched)
    }

    /// The items `pin` is pinned to now, its first and last: the ones it
    /// was added on, or the latest re-pin's (#85).
    pub fn ends(&self, pin: Pin) -> Option<(Lv, Lv)> {
        match pin {
            Pin::Comment(id) => self.comments.ends(id),
            Pin::Range(id) => self.ranges.ends(id),
        }
    }

    /// Pins the ends of the ranges and comments `events` add, so they can
    /// follow moves (#85).
    fn pin_ends<T: Clone>(&mut self, log: Log<'_, T>, events: &[Lv]) {
        for &lv in events {
            if let crate::Op::Aside(
                crate::Aside::RangeAdd { start, end, .. }
                | crate::Aside::CommentAdd { start, end }
                | crate::Aside::Repin { start, end, .. },
            ) = log.event(lv).op
            {
                for item in [start, end] {
                    self.moves.pin(&mut self.anchors, &self.ids, item);
                }
            }
        }
    }

    /// Pins `items`, characters a map's value refers to (#6): the ends of
    /// a thing pinned to the text in a list of the app's, a stroke of ink,
    /// say. They're watched for as long as the books are kept, wherever
    /// they are, following moves, as ranges' and comments' ends are.
    fn pin_items(&mut self, items: &[Lv]) {
        for &item in items {
            self.moves.pin(&mut self.anchors, &self.ids, item);
        }
    }

    /// The ranges covering position `pos`.
    pub fn ranges_at(&self, pos: usize) -> Vec<crate::AuthorRange> {
        self.ranges()
            .into_iter()
            .filter(|r| r.span.contains(&pos))
            .collect()
    }

    /// The ranges overlapping positions `span`.
    pub fn ranges_overlapping(&self, span: std::ops::Range<usize>) -> Vec<crate::AuthorRange> {
        self.ranges()
            .into_iter()
            .filter(|r| r.span.start < span.end && span.start < r.span.end)
            .collect()
    }

    /// The comments the document shows, by where they start (see
    /// `comments.rs`): open and resolved, not removed.
    pub fn comments(&self) -> Vec<crate::Comment> {
        self.comments.all(&|i| self.moved(i))
    }

    /// Comment `id`, if the document shows it.
    pub fn comment(&self, id: Lv) -> Option<crate::Comment> {
        self.comments.get(id, &|i| self.moved(i))
    }

    /// The comments covering position `pos`.
    pub fn comments_at(&self, pos: usize) -> Vec<crate::Comment> {
        self.comments()
            .into_iter()
            .filter(|c| c.span.contains(&pos))
            .collect()
    }

    /// Comment `id`'s body, at this version.
    pub fn comment_body<T: Clone>(&self, log: Log<'_, T>, id: Lv) -> String {
        log.comment_body(id, &self.version)
    }

    /// The level of the section `item` starts: 0 if none.
    pub fn level(&self, item: Lv) -> u8 {
        self.outline.level(item)
    }

    /// Brings the books up to everything in the current version and `to`,
    /// and returns the changes that bring the document there.
    pub fn merge<'a, T: Clone>(&mut self, log: Log<'a, T>, to: &[Lv]) -> Vec<Change<'a, T>> {
        let to = log.union(&self.version, to);
        // Ranges read from a file are rebuilt from the log first.
        // What the books hold already, for rebuilding what a file left
        // stale: worked out once, as it costs the whole log.
        let held = (self.ranges.stale || self.moves.stale || self.comments.stale)
            .then(|| log.closure(&self.version));
        let held_asides = || -> Vec<Lv> {
            let held = held.as_ref().expect("worked out when something's stale");
            (0..log.len())
                .filter(|&lv| held[lv] && log.kind(lv) == crate::oplog::Kind::Aside)
                .collect()
        };
        if self.ranges.stale {
            self.ranges = Default::default();
            self.ranges.resize(self.ids.len());
            let all = held_asides();
            self.ranges.take_in(log, &all, &self.ids);
        }
        if self.moves.stale {
            self.moves.rebuild(log, &self.version);
            let all = held_asides();
            self.pin_ends(log, &all);
            let held = held.as_ref().expect("worked out when something's stale");
            let refs = text_refs(log, &(0..log.len()).filter(|&lv| held[lv]).collect::<Vec<_>>());
            self.pin_items(&refs);
        }
        if self.comments.stale {
            self.comments = crate::comments::Comments::new(self.ids.len());
            let all = held_asides();
            self.comments.take_in(log, &all, &self.ids);
        }
        let (_, mut new) = log.diff(&self.version, &to);
        new.sort_unstable();
        let copied = copied_among(log, &new);
        let refs = text_refs(log, &new);
        let line = log.line(&self.version, &new);
        let out = log.changes_kept(
            &self.version,
            &to,
            line.as_deref(),
            &mut self.ids,
            &mut self.blocks,
            &self.recent,
        );
        // Along a line, each mark makes one change, in order: noted, with
        // the level its item had just before.
        let mut marks: Vec<Lv> = match &line {
            Some(_) => new
                .iter()
                .copied()
                .filter(|&lv| matches!(log.op(lv), crate::Op::Mark { .. }))
                .collect(),
            None => Vec::new(),
        };
        let made = out.iter().filter(|c| matches!(c, Change::Mark { .. })).count();
        if made != marks.len() {
            marks.clear();
        }
        let mut marks = marks.into_iter();
        new.retain(|&lv| log.kind(lv) == crate::oplog::Kind::Aside);
        for change in &out {
            if let Change::Mark { item, .. } = *change
                && let Some(mark) = marks.next()
            {
                self.marked.insert(mark, (item, self.outline.level(item)));
            }
            self.anchors.apply(change);
            self.outline.apply(change);
            self.ranges.apply(change);
            self.comments.apply(change);
        }
        self.ranges.take_in(log, &new, &self.ids);
        self.comments.take_in(log, &new, &self.ids);
        self.moves.take_in(&copied, &mut self.anchors, &self.ids);
        self.pin_ends(log, &new);
        self.pin_items(&refs);
        self.version = to;
        self.recent.keep(&self.version, &self.ids.ids, &self.blocks);
        out
    }

    /// Records events the document has already made: local edits, added to
    /// the log at [`version`](Self::version). The books come up to date,
    /// and nothing is handed back, so the edit isn't made twice. For
    /// anything from elsewhere, use [`merge`](Self::merge).
    ///
    /// ```
    /// use currens::{Accountant, OpLog};
    ///
    /// let mut log = OpLog::new();
    /// let me = log.agent("me");
    /// let mut books = Accountant::new();
    /// let mut doc = String::new();
    ///
    /// // The user types: the document has it already.
    /// doc.insert_str(0, "hello");
    /// let v = log.add_insert(None, me, books.version(), 0, "hello".chars());
    /// books.record(log.view(), &v);
    /// assert_eq!(books.len(), doc.chars().count());
    /// ```
    pub fn record<T: Clone>(&mut self, log: Log<'_, T>, to: &[Lv]) {
        self.merge(log, to);
    }

    /// Appends the books' bytes: the version, the identities, the anchors,
    /// the outline, the blocks.
    pub(crate) fn encode(&self, out: &mut Vec<u8>) {
        put_usize(out, self.version.len());
        for &lv in &self.version {
            put_usize(out, lv);
        }
        self.ids.encode(out);
        self.anchors.encode(out);
        self.outline.encode(out);
        self.blocks.encode(out);
    }

    /// What the books carry beside their bytes: side data, written as
    /// JSON after them (see `ext.rs`).
    pub(crate) fn side(&self) -> SnapshotExt {
        SnapshotExt {
            ghosts: self
                .outline
                .ghosts()
                .into_iter()
                .map(|(item, place)| Ghost { item, place })
                .collect(),
        }
    }

    /// Puts back what [`side`](Self::side) took out, after
    /// [`decode`](Self::decode).
    pub(crate) fn apply_side(&mut self, side: &SnapshotExt) -> Result<(), DecodeError> {
        let ghosts: Vec<(Lv, usize)> = side.ghosts.iter().map(|g| (g.item, g.place)).collect();
        self.outline.place_ghosts(&ghosts)
    }

    /// Reads books [`encode`](Self::encode) wrote, for a log of `events`
    /// events. Side data comes after: [`apply_side`](Self::apply_side).
    pub(crate) fn decode(input: &mut &[u8], events: usize) -> Result<Self, DecodeError> {
        let n = get_usize(input)?;
        let mut version = Vec::with_capacity(n.min(input.len()));
        for _ in 0..n {
            let lv = get_usize(input)?;
            if lv >= events {
                return Err(DecodeError::Invalid("a version this log doesn't have"));
            }
            version.push(lv);
        }
        let ids = Identities::decode(input, events)?;
        let anchors = Anchors::decode(input, events)?;
        let outline = Outline::decode(input, events)?;
        let blocks = Blocks::decode(input, events, ids.len())?;
        let mut recent = Recent::default();
        recent.keep(&version, &ids.ids, &blocks);
        Ok(Accountant {
            version,
            ids,
            anchors,
            outline,
            blocks,
            recent,
            history: Default::default(),
            ranges: crate::ranges::Ranges::stale(),
            comments: crate::comments::Comments::stale(),
            moves: crate::follow::Moves::stale(),
            marked: Default::default(),
            units_backwards: false,
        })
    }
}

/// The characters that map writes among `events` refer to (#6): what
/// [`Value::Ref`](crate::Value::Ref) names that the text inserted.
fn text_refs<T: Clone>(log: Log<'_, T>, events: &[Lv]) -> Vec<Lv> {
    events
        .iter()
        .filter_map(|&lv| match log.write(lv) {
            Some((_, _, Some(crate::Value::Ref(r)))) if *r < log.len() && log.kind(*r) == crate::oplog::Kind::Insert => {
                Some(*r)
            }
            _ => None,
        })
        .collect()
}

/// The copies pastes and moves made among `events` (sorted), in runs.
fn copied_among<T: Clone>(log: Log<'_, T>, events: &[Lv]) -> Vec<Copied> {
    ranges_of(events).into_iter().flat_map(|r| log.copied(r)).collect()
}

/// `events` (sorted) as ranges of events one after another.
fn ranges_of(events: &[Lv]) -> Vec<std::ops::Range<Lv>> {
    let mut out: Vec<std::ops::Range<Lv>> = Vec::new();
    for &lv in events {
        match out.last_mut() {
            Some(r) if r.end == lv => r.end += 1,
            _ => out.push(lv..lv + 1),
        }
    }
    out
}

/// `piece` without `not` (sorted ranges, apart).
fn minus(piece: std::ops::Range<Lv>, not: &[std::ops::Range<Lv>]) -> Vec<std::ops::Range<Lv>> {
    let mut out = Vec::new();
    let mut at = piece.start;
    let i = not.partition_point(|n| n.end <= piece.start);
    for n in not[i..].iter().take_while(|n| n.start < piece.end) {
        if n.start > at {
            out.push(at..n.start);
        }
        at = at.max(n.end);
    }
    if at < piece.end {
        out.push(at..piece.end);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::OpLog;

    /// The books, moved blocks and all, read back as saved.
    #[test]
    fn the_books_round_trip() {
        let mut log = OpLog::<char>::new();
        let a = log.agent("a");
        let v = log.add_insert(None, a, &[], 0, "abcdef".chars());
        let v = log.add_move(None, a, &v, 1..3, 5);
        let mut books = Accountant::new();
        books.merge(log.view(), &v);
        books.watch(2);
        let mut bytes = Vec::new();
        books.encode(&mut bytes);
        let back = Accountant::decode(&mut bytes.as_slice(), log.len()).unwrap();
        assert_eq!(back.version, books.version);
        assert_eq!(back.len(), books.len());
        assert_eq!(back.anchors.position(back.ids.item(2)), Some(2));
    }
}

#[cfg(test)]
mod outline_tests {
    use super::*;
    use crate::OpLog;

    /// The outline is in the books, and reads back as saved.
    #[test]
    fn the_outline_round_trips() {
        let mut log = OpLog::<char>::new();
        let a = log.agent("a");
        let v = log.add_insert(None, a, &[], 0, "abcdef".chars());
        let v = log.add_mark(None, a, &v, 1, 2);
        let v = log.add_mark(None, a, &v, 4, 1);
        let v = log.add_delete(None, a, &v, 4..5);
        let mut books = Accountant::new();
        books.merge(log.view(), &v);
        let mut bytes = Vec::new();
        books.encode(&mut bytes);
        let mut back = Accountant::decode(&mut bytes.as_slice(), log.len()).unwrap();
        // The ghost goes beside the books, as JSON.
        let side = serde_json::to_string(&books.side()).unwrap();
        assert_eq!(side, r#"{"ghosts":[{"item":4,"place":4}]}"#);
        back.apply_side(&serde_json::from_str(&side).unwrap()).unwrap();
        assert_eq!(back.sections(), books.sections());
        assert_eq!(back.level(4), 1, "a deleted item keeps its mark");
        // And its section, headless, at its place (#19).
        assert_eq!(back.sections().len(), 2);
        assert_eq!(back.sections()[1].start, crate::Start::Headless);
        assert_eq!(back.sections()[1].pos, 4);
        assert_eq!(back.headless(), vec![4]);
    }
}

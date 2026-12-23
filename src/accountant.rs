//! The Accountant: what a replica keeps beside its document, on the CRDT's
//! side, so merges stay cheap and nothing loses track of itself.
//!
//! The document is the replica's own: a `Vec`, a rope, anything that can
//! insert and delete items. It never holds CRDT state. The
//! accountant keeps the books instead: the version the document is at, who
//! each item is ([`Identities`]), the watched items ([`Anchors`]), and the
//! outline (which items start sections: see `outline.rs`). [`merge`](Accountant::merge) brings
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
use crate::ext::{Ghost, SnapshotExt};
use crate::ids::Identities;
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
    /// The books at the latest versions, for a merge to start from.
    pub(crate) recent: Recent,
    /// Each local writer's undo and redo stacks (see `undo.rs`): this
    /// replica's, not saved.
    pub(crate) history: crate::undo::Histories,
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
            recent: Recent::default(),
            history: Default::default(),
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
    /// is moving this range.
    pub fn section_range(&self, item: Lv) -> Option<std::ops::Range<usize>> {
        self.outline.range(item)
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

    /// Pins `items`, characters a map's value refers to (#6): the ends of
    /// a thing pinned to the text in a list of the app's, a stroke of ink,
    /// say. They're watched for as long as the books are kept, wherever
    /// they are, following moves.
    fn pin_items(&mut self, items: &[Lv]) {
        for &item in items {
            self.moves.pin(&mut self.anchors, &self.ids, item);
        }
    }

    /// The level of the section `item` starts: 0 if none.
    pub fn level(&self, item: Lv) -> u8 {
        self.outline.level(item)
    }

    /// Brings the books up to everything in the current version and `to`,
    /// and returns the changes that bring the document there.
    pub fn merge<'a, T: Clone>(&mut self, log: Log<'a, T>, to: &[Lv]) -> Vec<Change<'a, T>> {
        let to = log.union(&self.version, to);
        // Moves' copies aren't in a file: rebuilt from the log first.
        if self.moves.stale {
            self.moves.rebuild(log, &self.version);
            let held = log.closure(&self.version);
            let refs = text_refs(log, &(0..log.len()).filter(|&lv| held[lv]).collect::<Vec<_>>());
            self.pin_items(&refs);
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
        for change in &out {
            if let Change::Mark { item, .. } = *change
                && let Some(mark) = marks.next()
            {
                self.marked.insert(mark, (item, self.outline.level(item)));
            }
            self.anchors.apply(change);
            self.outline.apply(change);
        }
        self.moves.take_in(&copied, &mut self.anchors, &self.ids);
        self.pin_items(&refs);
        self.version = to;
        self.recent.keep(&self.version, &self.ids.ids);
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
    /// the outline.
    pub(crate) fn encode(&self, out: &mut Vec<u8>) {
        put_usize(out, self.version.len());
        for &lv in &self.version {
            put_usize(out, lv);
        }
        self.ids.encode(out);
        self.anchors.encode(out);
        self.outline.encode(out);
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
        let mut recent = Recent::default();
        recent.keep(&version, &ids.ids);
        Ok(Accountant {
            version,
            ids,
            anchors,
            outline,
            recent,
            history: Default::default(),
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::OpLog;

    /// The books read back as saved.
    #[test]
    fn the_books_round_trip() {
        let mut log = OpLog::<char>::new();
        let a = log.agent("a");
        let v = log.add_insert(None, a, &[], 0, "abcdef".chars());
        let v = log.add_delete(None, a, &v, 1..3);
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

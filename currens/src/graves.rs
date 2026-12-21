//! Graves: the document's items in order, deleted ones too, for bringing
//! items back without a merge (#7; the third item of PR #100).
//!
//! The walk can only bring back an item it has a record of, so a merge
//! with an undelete starts from before the delete it undoes. A redo's
//! undeletes undo an undo's deletes, whose step undid the redo before it,
//! and so on back to the first: every round replayed the whole chain.
//!
//! A replica's own undo is merged right onto the version it was made at:
//! each of its events saw everything before it. Then nothing is
//! concurrent, and each event lands as its author saw it: an insert right
//! after the item before it, ahead of any deleted ones there (the walk's
//! rule for a new insert, see `walk.rs`'s `place`), and an undelete where
//! its item lies. Knowing where deleted items lie is all it takes.
//!
//! So the books keep this, beside [`Ids`]: kept exact by merges like that
//! one, where each event saw the last (a line of them), and dropped after
//! any other, to start again from the document as it is. It's memory only
//! and never saved: a file opened knows none, and undo starts empty after
//! a load anyway. An item that died by a delete these don't know about
//! isn't here, and bringing it back takes the merge, as before.

use std::cmp::Ordering;

use meitar::sumtree::cursor::Bias;
use meitar::sumtree::{Dimension, Item, SeekTarget, SumTree, Summary};

use crate::ids::Ids;
use crate::oplog::Lv;

/// Items `first..first + len`, side by side, all showing or all deleted.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Grave {
    first: Lv,
    len: usize,
    /// Deleted: by which deletes.
    killed: Option<Killers>,
}

/// Which deletes removed a run's items: `first`'s removed item `first` of
/// the run, and each next item's is one more, or one less (`down`, as
/// backspacing makes).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Killers {
    first: Lv,
    down: bool,
}

impl Killers {
    /// The delete that removed the run's `k`th item.
    fn at(&self, k: usize) -> Lv {
        if self.down {
            self.first - k
        } else {
            self.first + k
        }
    }
}

impl Grave {
    fn showing(first: Lv, len: usize) -> Self {
        Grave {
            first,
            len,
            killed: None,
        }
    }

    /// The first `k` items.
    fn head(&self, k: usize) -> Self {
        Grave { len: k, ..*self }
    }

    /// All but the first `k` items.
    fn tail(&self, k: usize) -> Self {
        Grave {
            first: self.first + k,
            len: self.len - k,
            killed: self.killed.map(|c| Killers {
                first: c.at(k),
                ..c
            }),
        }
    }

    /// `next` carried on after this, as one run, if it does.
    fn joined(&self, next: &Self) -> Option<Self> {
        if self.first + self.len != next.first {
            return None;
        }
        let killed = match (self.killed, next.killed) {
            (None, None) => None,
            (Some(a), Some(b)) => {
                let last = a.at(self.len - 1);
                // A run of one goes either way.
                let up_ok = (self.len == 1 || !a.down) && (next.len == 1 || !b.down);
                let down_ok = (self.len == 1 || a.down) && (next.len == 1 || b.down);
                if up_ok && last.checked_add(1) == Some(b.first) {
                    Some(Killers {
                        first: a.first,
                        down: false,
                    })
                } else if down_ok && last.checked_sub(1) == Some(b.first) {
                    Some(Killers {
                        first: a.first,
                        down: true,
                    })
                } else {
                    return None;
                }
            }
            _ => return None,
        };
        Some(Grave {
            first: self.first,
            len: self.len + next.len,
            killed,
        })
    }
}

/// How many items show, and how many in all.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Tally {
    shown: usize,
    all: usize,
}

impl Summary for Tally {
    fn empty() -> Self {
        Tally::default()
    }
    fn concat(&mut self, other: &Self) {
        self.shown += other.shown;
        self.all += other.all;
    }
}

impl Item for Grave {
    type Summary = Tally;
    fn summary(&self) -> Tally {
        Tally {
            shown: if self.killed.is_none() { self.len } else { 0 },
            all: self.len,
        }
    }
}

/// The `n`th item that shows: a target that passes over deleted runs.
struct Shown(usize);

impl SeekTarget<Tally, Tally> for Shown {
    fn cmp_position(&self, position: &Tally) -> Ordering {
        self.0.cmp(&position.shown)
    }
}

/// The `n`th item, deleted or not.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
struct All(usize);

impl Dimension<Tally> for All {
    fn zero() -> Self {
        All(0)
    }
    fn add_summary(&mut self, summary: &Tally) {
        self.0 += summary.all;
    }
}

/// Why an event can't land here: the merge must take it.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Unknown;

#[derive(Clone, Default)]
pub(crate) struct Graves {
    runs: SumTree<Grave>,
}

impl Graves {
    /// A document's, knowing none of its deleted items.
    pub(crate) fn of(ids: &Ids) -> Self {
        let mut runs = SumTree::new();
        runs.extend(ids.runs().map(|r| Grave::showing(r.start, r.len())));
        Graves { runs }
    }

    /// How many items show.
    pub(crate) fn len(&self) -> usize {
        self.runs.summary().shown
    }

    /// The item that shows at `pos`, and where it is among all of them.
    fn find(&self, pos: usize) -> (Lv, usize) {
        let mut cursor = self.runs.cursor::<Tally>();
        cursor.seek(&Shown(pos), Bias::Right);
        let run = cursor.item().expect("the position is in the document");
        debug_assert!(run.killed.is_none());
        let k = pos - cursor.start().shown;
        (run.first + k, cursor.start().all + k)
    }

    /// The insert the item at `pos` came from.
    pub(crate) fn item(&self, pos: usize) -> Lv {
        self.find(pos).0
    }

    /// Items `first..first + len` go in at `pos`: right after the item
    /// showing before it, ahead of any deleted ones there.
    pub(crate) fn insert(&mut self, pos: usize, first: Lv, len: usize) {
        if len == 0 {
            return;
        }
        let at = match pos {
            0 => 0,
            _ => self.find(pos - 1).1 + 1,
        };
        self.splice(at..at, [Grave::showing(first, len)]);
    }

    /// Deletes `killer..killer + len`, each removing the item at `pos`:
    /// deleting forward. Returns the items they removed, as runs.
    pub(crate) fn delete(&mut self, pos: usize, killer: Lv, len: usize) -> Vec<(Lv, usize)> {
        let mut gone = Vec::new();
        let mut k = 0;
        while k < len {
            // The run showing at `pos`: as much of it as these delete.
            let mut cursor = self.runs.cursor::<Tally>();
            cursor.seek(&Shown(pos), Bias::Right);
            let run = *cursor.item().expect("the position is in the document");
            let off = pos - cursor.start().shown;
            let at = cursor.start().all + off;
            let n = (run.len - off).min(len - k);
            let first = run.first + off;
            self.splice(
                at..at + n,
                [Grave {
                    first,
                    len: n,
                    killed: Some(Killers {
                        first: killer + k,
                        down: false,
                    }),
                }],
            );
            gone.push((first, n));
            k += n;
        }
        gone
    }

    /// Undeletes of deletes `killer..killer + len`, in order, bring back
    /// the items they removed, `item..item + len`. Returns where each piece
    /// of them shows now (items side by side, at positions side by side),
    /// with its first item and length; or [`Unknown`], changing nothing,
    /// if these don't hold each as removed by its delete alone.
    pub(crate) fn undelete(
        &mut self,
        killer: Lv,
        item: Lv,
        len: usize,
    ) -> Result<Vec<(usize, Lv, usize)>, Unknown> {
        let mut out = Vec::new();
        let mut k = 0;
        while k < len {
            let (at, run) = self.locate(item + k).ok_or(Unknown)?;
            let off = item + k - run.first;
            let Some(killed) = run.killed else {
                return Err(Unknown);
            };
            // As many as the run holds, each the next delete's.
            let mut n = 0;
            while k + n < len && off + n < run.len && killed.at(off + n) == killer + k + n {
                n += 1;
            }
            if n == 0 {
                return Err(Unknown);
            }
            out.push((at, n));
            k += n;
        }
        // All found: now bring them back. Positions among all items don't
        // change, only which show.
        let mut pieces = Vec::with_capacity(out.len());
        let mut k = 0;
        for (at, n) in out {
            self.splice(at..at + n, [Grave::showing(item + k, n)]);
            let pos = self.shown_before(at);
            pieces.push((pos, item + k, n));
            k += n;
        }
        Ok(pieces)
    }

    /// Where each of `items` shows, of those that do: one pass over the
    /// runs.
    pub(crate) fn positions(&self, items: &std::collections::BTreeSet<Lv>) -> Vec<(Lv, usize)> {
        let mut out = Vec::new();
        let mut pos = 0;
        for run in self.runs.iter().filter(|g| g.killed.is_none()) {
            for &item in items.range(run.first..run.first + run.len) {
                out.push((item, pos + (item - run.first)));
            }
            pos += run.len;
        }
        out
    }

    /// Where item `item` is among all of them, and its run: one pass over
    /// the runs.
    fn locate(&self, item: Lv) -> Option<(usize, Grave)> {
        let mut cursor = self.runs.cursor::<All>();
        cursor.next();
        while let Some(run) = cursor.item() {
            if (run.first..run.first + run.len).contains(&item) {
                return Some((cursor.start().0 + (item - run.first), *run));
            }
            cursor.next();
        }
        None
    }

    /// How many items show before the `at`th of all of them.
    fn shown_before(&self, at: usize) -> usize {
        let mut cursor = self.runs.cursor::<Tally>();
        cursor.seek(&AllTarget(at), Bias::Right);
        let start = *cursor.start();
        match cursor.item() {
            Some(run) if run.killed.is_none() => start.shown + (at - start.all),
            _ => start.shown,
        }
    }

    /// Items `range` (among all of them) become `with`.
    fn splice<const N: usize>(&mut self, range: std::ops::Range<usize>, with: [Grave; N]) {
        let tree = std::mem::take(&mut self.runs);
        let (mut out, rest) = split(tree, range.start);
        let (_, after) = split(rest, range.len());
        for g in with {
            push(&mut out, g);
        }
        join(&mut out, after);
        self.runs = out;
    }

    /// The items that show, in order: for checking against [`Ids`].
    #[cfg(test)]
    fn shown(&self) -> Vec<Lv> {
        self.runs
            .iter()
            .filter(|g| g.killed.is_none())
            .flat_map(|g| g.first..g.first + g.len)
            .collect()
    }
}

/// The `n`th item, deleted or not, as a seek target over [`Tally`].
struct AllTarget(usize);

impl SeekTarget<Tally, Tally> for AllTarget {
    fn cmp_position(&self, position: &Tally) -> Ordering {
        self.0.cmp(&position.all)
    }
}

/// `tree` cut before its `at`th item: a run across it is cut in two.
fn split(tree: SumTree<Grave>, at: usize) -> (SumTree<Grave>, SumTree<Grave>) {
    let mut cursor = tree.cursor::<All>();
    let mut before = cursor.slice(&All(at), Bias::Right);
    let mut cut = None;
    if let Some(run) = cursor.item() {
        let start = cursor.start().0;
        if start < at {
            before.push(run.head(at - start));
            cut = Some(run.tail(at - start));
            cursor.next();
        }
    }
    let mut after = cursor.suffix();
    if let Some(tail) = cut {
        after.prepend(SumTree::from_items([tail]));
    }
    (before, after)
}

/// `g` onto the end of `tree`, joined to the last run if it carries on.
fn push(tree: &mut SumTree<Grave>, g: Grave) {
    if let Some(joined) = tree.last().and_then(|last| last.joined(&g)) {
        tree.update_last(|last| *last = joined);
    } else {
        tree.push(g);
    }
}

/// `b` after `a`, joining the runs where they meet if they carry on.
fn join(a: &mut SumTree<Grave>, mut b: SumTree<Grave>) {
    if let (Some(last), Some(first)) = (a.last(), b.first())
        && let Some(joined) = last.joined(first)
    {
        a.update_last(|last| *last = joined);
        b.remove_at::<All>(&All(0), Bias::Right);
    }
    a.append(b);
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    /// A plain model: every item in order, with the delete that removed
    /// it if one did.
    fn model_insert(all: &mut Vec<(Lv, Option<Lv>)>, pos: usize, first: Lv, len: usize) {
        let at = if pos == 0 {
            0
        } else {
            let mut seen = 0;
            let mut i = 0;
            loop {
                if all[i].1.is_none() {
                    seen += 1;
                    if seen == pos {
                        break i + 1;
                    }
                }
                i += 1;
            }
        };
        all.splice(at..at, (first..first + len).map(|lv| (lv, None)));
    }

    fn model_shown_index(all: &[(Lv, Option<Lv>)], pos: usize) -> usize {
        all.iter()
            .enumerate()
            .filter(|(_, (_, d))| d.is_none())
            .nth(pos)
            .expect("in the document")
            .0
    }

    proptest! {
        /// Inserts, deletes and undeletes land where a plain list of every
        /// item puts them, and the items that show stay `Ids`'s.
        #[test]
        fn matches_a_list(ops in prop::collection::vec((0u8..3, any::<prop::sample::Index>(), 1usize..5), 1..120)) {
            let mut graves = Graves::default();
            let mut ids = Ids::default();
            let mut all: Vec<(Lv, Option<Lv>)> = Vec::new();
            // Deletes made, by run: (killer, item, len) as they removed them.
            let mut deletes: Vec<(Lv, Vec<(Lv, usize)>)> = Vec::new();
            let mut next: Lv = 0;
            for (op, at, n) in ops {
                let shown = ids.len();
                match op {
                    0 => {
                        let pos = at.index(shown + 1);
                        graves.insert(pos, next, n);
                        ids.insert(pos, next, n);
                        model_insert(&mut all, pos, next, n);
                        next += n;
                    }
                    1 if shown > 0 => {
                        let pos = at.index(shown);
                        let n = n.min(shown - pos);
                        let gone = graves.delete(pos, next, n);
                        for k in 0..n {
                            let i = model_shown_index(&all, pos);
                            prop_assert_eq!(gone.iter().flat_map(|&(f, l)| f..f + l).nth(k), Some(all[i].0));
                            all[i].1 = Some(next + k);
                        }
                        ids.remove(pos..pos + n);
                        deletes.push((next, gone));
                        next += n;
                    }
                    2 if !deletes.is_empty() => {
                        // Undo a run of deletes, each piece as an undelete
                        // run would: item by item, in order.
                        let (killer, gone) = deletes.remove(at.index(deletes.len()));
                        let mut k = 0;
                        for (item, len) in gone {
                            let got = graves.undelete(killer + k, item, len);
                            let pieces = got.expect("its own deletes");
                            let mut j = 0;
                            for (pos, first, m) in pieces {
                                prop_assert_eq!(first, item + j);
                                ids.insert(pos, first, m);
                                for x in 0..m {
                                    let i = all.iter().position(|e| e.0 == first + x).unwrap();
                                    prop_assert_eq!(all[i].1, Some(killer + k + j + x));
                                    all[i].1 = None;
                                    let p = all[..i].iter().filter(|e| e.1.is_none()).count();
                                    prop_assert_eq!(p, pos + x);
                                }
                                j += m;
                            }
                            k += len;
                        }
                    }
                    _ => {}
                }
                graves.runs.check().map_err(TestCaseError::fail)?;
                let want: Vec<Lv> = all.iter().filter(|e| e.1.is_none()).map(|e| e.0).collect();
                prop_assert_eq!(graves.shown(), want.clone());
                prop_assert_eq!(ids.runs().flatten().collect::<Vec<_>>(), want);
                let every: Vec<Lv> = graves.runs.iter().flat_map(|g| g.first..g.first + g.len).collect();
                prop_assert_eq!(every, all.iter().map(|e| e.0).collect::<Vec<_>>());
            }
        }
    }

    #[test]
    fn an_undelete_of_another_delete_is_unknown() {
        let mut g = Graves::default();
        g.insert(0, 0, 5);
        g.delete(1, 10, 2);
        assert_eq!(g.undelete(11, 2, 1), Ok(vec![(1, 2, 1)]));
        // Item 1's delete was 10, not 12; and item 2 shows now.
        assert_eq!(g.undelete(12, 1, 1), Err(Unknown));
        assert_eq!(g.undelete(11, 2, 1), Err(Unknown));
        assert_eq!(g.undelete(10, 1, 1), Ok(vec![(1, 1, 1)]));
        assert_eq!(g.shown(), [0, 1, 2, 3, 4]);
    }

    #[test]
    fn backspacing_makes_one_run() {
        let mut g = Graves::default();
        g.insert(0, 0, 5);
        for k in 0..3 {
            g.delete(4 - k, 10 + k, 1);
        }
        assert_eq!(g.runs.items().len(), 2);
        assert_eq!(g.undelete(11, 3, 1), Ok(vec![(2, 3, 1)]));
        assert_eq!(g.shown(), [0, 1, 3]);
    }

    #[test]
    fn an_insert_goes_ahead_of_deleted_items() {
        let mut g = Graves::default();
        g.insert(0, 0, 3);
        g.delete(1, 10, 1);
        g.insert(1, 20, 1);
        assert_eq!(g.undelete(10, 1, 1), Ok(vec![(2, 1, 1)]));
        assert_eq!(g.shown(), [0, 20, 1, 2]);
    }
}

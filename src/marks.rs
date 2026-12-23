//! Marks: a number on an item, and where the marked items are. Kept by the
//! [`Accountant`](crate::Accountant) from the changes it hands out.
//!
//! A mark is an edit of its own (see `Op::Mark`), not anything in the
//! text, and it's on the item, not at a position: it goes where the item
//! goes, through edits, merges and undo. An item has one mark or none:
//! when two are made at once, one wins, the same one everywhere. What the
//! number means is the app's to say: a heading's level, a paragraph's
//! kind, a breakpoint.
//!
//! A deleted item keeps its mark, but it's nowhere to be seen: it shows
//! again if an undo brings the item back.

use std::collections::BTreeMap;

use crate::anchors::Anchors;
use crate::codec::DecodeError;
use crate::ids::Identities;
use crate::items::Element;
use crate::oplog::Lv;
use crate::walk::Change;

/// A mark, as the document shows it now.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Mark {
    /// The item it's on.
    pub item: Lv,
    /// Where that item is.
    pub pos: usize,
    pub level: u8,
}

#[derive(Clone, Default)]
pub(crate) struct Marks {
    /// Every marked item's level, shown or not.
    levels: BTreeMap<Lv, u8>,
    /// Where the marked items are. Its own anchors, so nothing else
    /// watching or unwatching an item touches them.
    anchors: Anchors,
}

impl Marks {
    pub(crate) fn apply<T: Element>(&mut self, change: &Change<'_, T>) {
        match *change {
            Change::Mark { item, level: 0, .. } => {
                self.levels.remove(&item);
                self.anchors.unwatch(item);
            }
            Change::Mark { item, pos, level } => {
                self.levels.insert(item, level);
                match pos {
                    Some(pos) => self.anchors.watch(pos, item),
                    None => self.anchors.watch_deleted(item),
                }
            }
            _ => self.anchors.apply(change),
        }
    }

    /// An item's level: 0 if it has no mark.
    pub(crate) fn level(&self, item: Lv) -> u8 {
        self.levels.get(&item).copied().unwrap_or(0)
    }

    /// The marks whose items show, in order.
    pub(crate) fn shown(&self) -> Vec<Mark> {
        let shown = |(&item, &level): (&Lv, &u8)| Some(Mark { item, pos: self.anchors.position(item)?, level });
        let mut marks: Vec<Mark> = self.levels.iter().filter_map(shown).collect();
        marks.sort_unstable_by_key(|m| m.pos);
        marks
    }

    /// The marked items that are deleted, and their levels.
    pub(crate) fn hidden(&self) -> Vec<(Lv, u8)> {
        self.levels.iter().filter(|&(&item, _)| self.anchors.position(item).is_none()).map(|(&i, &l)| (i, l)).collect()
    }

    /// Of a document of `ids`, with these marks at positions, and
    /// [`hidden`](Self::hidden) ones.
    pub(crate) fn standing(ids: &Identities, shown: &[(usize, u8)], hidden: &[(Lv, u8)]) -> Result<Self, DecodeError> {
        let mut out = Marks { levels: BTreeMap::new(), anchors: Anchors::new(ids.len()) };
        let shown = shown.iter().map(|&(pos, level)| (ids.item(pos), level, Some(pos)));
        for (item, level, pos) in shown.chain(hidden.iter().map(|&(item, level)| (item, level, None))) {
            if level == 0 || out.levels.insert(item, level).is_some() {
                return Err(DecodeError::Invalid("a mark that can't be"));
            }
            match pos {
                Some(pos) => out.anchors.watch(pos, item),
                None => out.anchors.watch_deleted(item),
            }
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Bytes from elsewhere can say anything: an item marked twice, or
    /// with no mark, is no state.
    #[test]
    fn marks_that_cant_be_are_refused() {
        let mut ids = Identities::new();
        ids.insert(0, 0, 3);
        assert!(Marks::standing(&ids, &[(0, 1), (2, 1)], &[(7, 2)]).is_ok());
        assert!(Marks::standing(&ids, &[(0, 1), (0, 1)], &[]).is_err());
        assert!(Marks::standing(&ids, &[], &[(7, 2), (7, 2)]).is_err());
        assert!(Marks::standing(&ids, &[(0, 0)], &[]).is_err());
    }
}

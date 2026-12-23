//! The books a replica had at its latest versions: who each item was, at
//! each.
//!
//! An undo can need to know which item a delete removed, as the books had
//! it just before, after the books themselves have forgotten. The replica
//! was at that version a moment ago, usually, so the accountant keeps its
//! books at each of its latest ones. They share nearly everything
//! (identities are a persistent tree), so each costs little to keep.

use std::collections::VecDeque;

use crate::ids::Ids;
use crate::oplog::Lv;

/// The books at one version.
#[derive(Clone)]
pub(crate) struct Kept {
    /// Sorted.
    pub(crate) version: Vec<Lv>,
    pub(crate) ids: Ids,
}

/// The books at the latest versions, newest last.
#[derive(Clone, Default)]
pub(crate) struct Recent(VecDeque<Kept>);

impl Recent {
    /// How many versions are kept: a live replica moves on a version an
    /// edit, so this is some seconds of typing, and a base older than all of
    /// them is found from nothing.
    pub(crate) const KEEP: usize = 256;

    /// The books at `version`.
    pub(crate) fn keep(&mut self, version: &[Lv], ids: &Ids) {
        let mut version = version.to_vec();
        version.sort_unstable();
        if self.0.back().is_some_and(|k| k.version == version) {
            return;
        }
        if self.0.len() == Self::KEEP {
            self.0.pop_front();
        }
        self.0.push_back(Kept {
            version,
            ids: ids.clone(),
        });
    }

    /// The books at `version` exactly, if kept.
    pub(crate) fn at(&self, version: &[Lv]) -> Option<&Kept> {
        let mut version = version.to_vec();
        version.sort_unstable();
        self.0.iter().rev().find(|k| k.version == version)
    }
}

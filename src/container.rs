//! The container trait (#115): currens decides *which* events and *which*
//! step; a container decides *what they mean*.
//!
//! **The rule.** A container's state is a function of its own events and
//! the causal graph, nothing else. What crosses containers (a map holding a
//! list, a tree's node being a map, a span between items) is a reference,
//! resolved when read. So containers' undos commute: one step's events in
//! a list, a map and a tree are reversed container by container, in any
//! order, to the same document. And a container's kept state stays true
//! while other containers' events land: it's [trusted](Container::trusted)
//! until events of its own do. Debug builds check that against the history
//! each time an undo reads kept state.
//!
//! **Growth.** What a container keeps that grows with use and the history
//! can recompute (undo notes; a tree's kept moves) it reports in
//! [`growth`](Container::growth). Keeping or dropping it is the app's call
//! (#115): handing it out and taking it back, in chunks, comes with
//! save/provide.
//!
//! Text isn't a container here yet: its state is the accountant's books,
//! and it joins when the Doc splits them out (#115 step 4).

use std::collections::HashSet;

use crate::items::Element;
use crate::accountant::Accountant;
use crate::oplog::{AgentId, Log, Lv, OpLog};

/// What a container's part of an undo is told about the step it reverses.
pub struct Reversal<'s> {
    /// The step's first event: where its notes are kept.
    pub(crate) step: Lv,
    /// The undo's own first event: where it notes, for its redo.
    pub(crate) undo: Lv,
    /// The books' version when the undo began.
    pub(crate) now: &'s [Lv],
    /// The log's version when the undo began.
    pub(crate) undo_from: &'s [Lv],
    /// The version the step began at.
    pub(crate) before: &'s [Lv],
    /// Every event of the step.
    pub(crate) in_step: &'s HashSet<Lv>,
    /// The books, for reading sequences.
    pub(crate) books: &'s Accountant,
}

/// One kind of container: its state for every container of the kind in a
/// document, kept at the log's latest version.
pub trait Container: Sized {
    /// Which container of the kind: a list's or a tree's id, a map's
    /// (`None`: the root map).
    type Id: Copy + Eq + Ord + std::fmt::Debug;
    /// What taking in events reports as changed.
    type Changed;

    /// Takes in the log's events since last time.
    fn catch_up<T: Element>(&mut self, log: Log<'_, T>) -> Vec<Self::Changed>;

    /// How many of the log's events are taken in.
    fn seen(&self) -> usize;

    /// The container of this kind event `e` is in, if it's one of this
    /// kind's.
    fn container_of<T: Element>(log: Log<'_, T>, e: Lv) -> Option<Self::Id>;

    /// Whether what's kept of container `id` is true at the log's latest
    /// version: no event of its own has landed since it last took events
    /// in. Others' events don't change it.
    fn trusted<T: Element>(&self, log: Log<'_, T>, id: Self::Id) -> bool {
        (self.seen()..log.len()).all(|e| Self::container_of(log, e) != Some(id))
    }

    /// Reverses `evs`, the step's events in container `id`: appends the
    /// events that undo them, from version `v`, and returns the version
    /// after. With `kept` ([trusted](Self::trusted) for `id`), reads and
    /// notes there; else reads the history.
    #[allow(clippy::too_many_arguments)]
    fn reverse<T: Element>(
        kept: Option<&mut Self>,
        log: &mut OpLog<T>,
        agent: AgentId,
        r: &Reversal<'_>,
        id: Self::Id,
        evs: &[Lv],
        v: Vec<Lv>,
    ) -> Vec<Lv>;

    /// Panics unless what's kept of `id` is what the history says at the
    /// log's latest version. For debug builds: call only when trusted.
    fn check<T: Element>(&self, log: Log<'_, T>, id: Self::Id);

    /// Roughly how many bytes it keeps that grow with use and the history
    /// can recompute.
    fn growth(&self) -> usize;
}

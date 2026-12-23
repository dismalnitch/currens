//! How a log holds the items its inserts put in (#122): all of them end to
//! end, in one place, in the order they were learned. A run of inserts
//! says only where its own start. So an item type can hold them in
//! whatever way suits it: a text's letters as text, not a `Vec` of them
//! for every few words typed.

use std::fmt::Debug;
use std::ops::Range;

use crate::value::Value;

/// Something a sequence can be of.
pub trait Element: Clone + Debug + PartialEq + 'static {
    /// Many of them, held together.
    type Held: Held<Self>;
}

/// Many items, end to end: only ever added to.
pub trait Held<T>: Clone + Debug + Default {
    fn count(&self) -> usize;
    fn put(&mut self, item: T);
    /// Item `k`: a cheap thing to ask of any of them.
    fn item(&self, k: usize) -> T;
    /// Items `range`, in order.
    fn items(&self, range: Range<usize>) -> impl Iterator<Item = T> + '_;
}

impl<T: Clone + Debug> Held<T> for Vec<T> {
    fn count(&self) -> usize {
        self.len()
    }
    fn put(&mut self, item: T) {
        push(self, item);
    }
    fn item(&self, k: usize) -> T {
        self[k].clone()
    }
    fn items(&self, range: Range<usize>) -> impl Iterator<Item = T> + '_ {
        self[range].iter().cloned()
    }
}

macro_rules! held_as_they_are {
    ($($t:ty),*) => { $(impl Element for $t { type Held = Vec<$t>; })* };
}
held_as_they_are!(char, bool, u8, u16, u32, u64, usize, i32, i64, String, Value);

/// Adds `item` to `v`, making room for an eighth more when there's none, not
/// for as many again: a long history is most of what a document takes, and
/// what's added to it is a little at a time.
pub(crate) fn push<T>(v: &mut Vec<T>, item: T) {
    if v.len() == v.capacity() {
        v.reserve_exact((v.len() / 8).max(4));
    }
    v.push(item);
}

/// Some of the items a log holds, side by side: what a change puts in.
pub struct Items<'a, T: Element> {
    held: &'a T::Held,
    start: usize,
    len: usize,
}

impl<'a, T: Element> Items<'a, T> {
    /// Items `range` of `held`.
    pub fn new(held: &'a T::Held, range: Range<usize>) -> Self {
        assert!(range.start <= range.end && range.end <= held.count(), "items that aren't held");
        Items { held, start: range.start, len: range.len() }
    }

    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    pub fn iter(&self) -> impl Iterator<Item = T> + 'a {
        self.held.items(self.start..self.start + self.len)
    }
}

impl<T: Element> Clone for Items<'_, T> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<T: Element> Copy for Items<'_, T> {}

impl<T: Element> Debug for Items<'_, T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_list().entries(self.iter()).finish()
    }
}

impl<T: Element> PartialEq for Items<'_, T> {
    fn eq(&self, other: &Self) -> bool {
        self.len == other.len && self.iter().eq(other.iter())
    }
}

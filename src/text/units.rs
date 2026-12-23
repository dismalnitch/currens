//! Counting and seeking by unit (#31): words, sentences, paragraphs, for
//! the whole text or any range, in byte offsets. Each is a seek in the rope's tree, O(log n) whatever the count,
//! so they're the base for vim motions with counts (`3)`, `500}`).
//!
//! The text's measure must count the unit: a `Doc<Units>` counts every
//! [`Unit`] but markdown's sections. Asking a text for a unit its measure
//! doesn't count panics, as asking its rope does.
//!
//! Units are numbered from 0 in order of their starts. "Units in a range"
//! are those that start in it, so a word straddling an end of the range is
//! counted where it starts.

use std::ops::Range;

use meitar::{Measure, Unit};

use crate::text::{TextError, TextRef};

impl<M: Measure> TextRef<'_, M> {
    /// How many of `unit` the text holds.
    pub fn count(&self, unit: Unit) -> usize {
        self.st().rope.count(unit)
    }

    /// How many of `unit` start in `range`.
    pub fn count_in(&self, range: Range<usize>, unit: Unit) -> Result<usize, TextError> {
        self.st().check_range(&range)?;
        Ok(self.starts_in(range, unit))
    }

    fn starts_in(&self, range: Range<usize>, unit: Unit) -> usize {
        let before = |at: usize| {
            if at == self.len() {
                self.count(unit)
            } else {
                self.st().rope.units_before(at, unit)
            }
        };
        before(range.end) - before(range.start)
    }

    /// How many of `unit` start before byte `at`: the number of the unit
    /// at or after it.
    pub fn units_before(&self, at: usize, unit: Unit) -> Result<usize, TextError> {
        self.st().check_at(at)?;
        Ok(if at == self.len() {
            self.count(unit)
        } else {
            self.st().rope.units_before(at, unit)
        })
    }

    /// Where unit `n` starts, if there are that many.
    pub fn unit_start(&self, n: usize, unit: Unit) -> Option<usize> {
        self.st().rope.unit_start(n, unit)
    }

    /// Where unit `n` ends (just past it), if there are that many.
    pub fn unit_end(&self, n: usize, unit: Unit) -> Option<usize> {
        self.st().rope.unit_end(n, unit)
    }

    /// Where unit `n` starts and ends, if there are that many.
    pub fn unit_range(&self, n: usize, unit: Unit) -> Option<Range<usize>> {
        self.st().rope.unit_range(n, unit)
    }

    /// The unit holding byte `at`, if any: none between words, say.
    pub fn unit_at(&self, at: usize, unit: Unit) -> Result<Option<usize>, TextError> {
        self.st().check_at(at)?;
        Ok(if at == self.len() {
            None
        } else {
            self.st().rope.unit_at(at, unit)
        })
    }

    /// Where the unit holding byte `at` starts: "the start of this
    /// paragraph". `None` between units.
    pub fn start_of(&self, at: usize, unit: Unit) -> Result<Option<usize>, TextError> {
        Ok(self
            .unit_at(at, unit)?
            .and_then(|n| self.unit_start(n, unit)))
    }

    /// Where the `n`th unit starting after byte `at` starts (`n` from 1):
    /// "the 3rd sentence after here" is `next_start(at, Sentence, 3)`.
    /// `None` if there aren't that many.
    pub fn next_start(&self, at: usize, unit: Unit, n: usize) -> Result<Option<usize>, TextError> {
        let mut k = self.units_before(at, unit)?;
        if self.unit_start(k, unit) == Some(at) {
            k += 1;
        }
        Ok(n.checked_sub(1).and_then(|n| self.unit_start(k + n, unit)))
    }

    /// Where the `n`th unit starting before byte `at` starts (`n` from 1).
    /// `None` if there aren't that many.
    pub fn prev_start(&self, at: usize, unit: Unit, n: usize) -> Result<Option<usize>, TextError> {
        let k = self.units_before(at, unit)?;
        Ok(k.checked_sub(n).and_then(|i| self.unit_start(i, unit)))
    }
}

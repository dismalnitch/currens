//! A fast hasher for small integer keys (event numbers, indices), for the
//! sets and maps on hot paths like opening a file. Std's default hasher is
//! SipHash, which resists keys chosen to collide; these keys are numbers a
//! log gave out itself, and SipHash made decoding a history spend most of
//! its time hashing.
//!
//! The mix is a multiply by a large odd constant, then a rotate so the
//! well-mixed high bits land where hashbrown reads them, as rustc's own
//! `FxHasher` does.

use std::collections::{HashMap, HashSet};
use std::hash::{BuildHasherDefault, Hasher};

/// A set of small integers, fast to hash.
pub(crate) type FastSet<K> = HashSet<K, BuildHasherDefault<IntHasher>>;
/// A map from small integers, fast to hash.
pub(crate) type FastMap<K, V> = HashMap<K, V, BuildHasherDefault<IntHasher>>;

#[derive(Default, Clone, Copy)]
pub(crate) struct IntHasher(u64);

const K: u64 = 0xf135_7aea_2e62_a9c5;

impl IntHasher {
    #[inline]
    fn add(&mut self, word: u64) {
        self.0 = (self.0.rotate_left(5) ^ word).wrapping_mul(K);
    }
}

impl Hasher for IntHasher {
    #[inline]
    fn finish(&self) -> u64 {
        self.0.rotate_left(26)
    }

    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        // Not the hot path (integers come through the methods below), but
        // whole: any key still hashes.
        for chunk in bytes.chunks(8) {
            let mut word = [0u8; 8];
            word[..chunk.len()].copy_from_slice(chunk);
            self.add(u64::from_le_bytes(word));
        }
    }

    #[inline]
    fn write_u8(&mut self, n: u8) {
        self.add(n as u64);
    }
    #[inline]
    fn write_u16(&mut self, n: u16) {
        self.add(n as u64);
    }
    #[inline]
    fn write_u32(&mut self, n: u32) {
        self.add(n as u64);
    }
    #[inline]
    fn write_u64(&mut self, n: u64) {
        self.add(n);
    }
    #[inline]
    fn write_usize(&mut self, n: usize) {
        self.add(n as u64);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Dense keys spread: a run of numbers, as a log gives them out,
    /// doesn't pile into a few buckets.
    #[test]
    fn dense_keys_spread() {
        let set: FastSet<usize> = (0..100_000).collect();
        assert_eq!(set.len(), 100_000);
        assert!((0..100_000).all(|k| set.contains(&k)));
        let mut low = std::collections::HashSet::new();
        for k in 0..4096usize {
            let mut h = IntHasher::default();
            h.write_usize(k);
            // hashbrown takes its bucket from the low bits, its tag from
            // the top seven.
            low.insert((h.finish() & 0xfff, h.finish() >> 57));
        }
        assert!(low.len() > 3500, "{} of 4096 distinct", low.len());
    }
}

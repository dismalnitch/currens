//! A persistent ordered map on meitar's sum tree (#115): its entries in key
//! order, each node summing the largest key under it, so a lookup is a
//! seek. Cloning it shares every node; an edit copies only the path down
//! to what it changes. For state kept at many versions at once, as a
//! list's live places are for undo.

use std::cmp::Ordering;

use meitar::sumtree::cursor::Bias;
use meitar::sumtree::{Item, SeekTarget, SumTree, Summary};

#[derive(Clone, Debug)]
struct Entry<K, V> {
    key: K,
    value: V,
}

/// The largest key in a stretch of entries: its last.
#[derive(Clone, Debug)]
struct Last<K>(Option<K>);

impl<K: Clone> Summary for Last<K> {
    fn empty() -> Self {
        Last(None)
    }
    fn concat(&mut self, other: &Self) {
        if other.0.is_some() {
            self.0.clone_from(&other.0);
        }
    }
}

impl<K: Clone, V: Clone> Item for Entry<K, V> {
    type Summary = Last<K>;
    fn summary(&self) -> Last<K> {
        Last(Some(self.key.clone()))
    }
}

/// Seeks the first entry whose key is `key` or after it (with
/// [`Bias::Left`]).
struct At<'k, K>(&'k K);

impl<K: Ord + Clone> SeekTarget<Last<K>, Last<K>> for At<'_, K> {
    fn cmp_position(&self, position: &Last<K>) -> Ordering {
        match &position.0 {
            Some(last) => self.0.cmp(last),
            None => Ordering::Greater,
        }
    }
}

#[derive(Clone)]
pub(crate) struct PMap<K: Ord + Clone, V: Clone> {
    tree: SumTree<Entry<K, V>>,
}

impl<K: Ord + Clone, V: Clone> Default for PMap<K, V> {
    fn default() -> Self {
        PMap { tree: SumTree::new() }
    }
}

impl<K: Ord + Clone, V: Clone> PMap<K, V> {
    pub(crate) fn get(&self, key: &K) -> Option<&V> {
        let mut cursor = self.tree.cursor::<Last<K>>();
        cursor.seek(&At(key), Bias::Left);
        cursor.item().filter(|e| e.key == *key).map(|e| &e.value)
    }

    pub(crate) fn contains_key(&self, key: &K) -> bool {
        self.get(key).is_some()
    }

    /// Sets `key` to `value`.
    pub(crate) fn insert(&mut self, key: K, value: V) {
        if self.contains_key(&key) {
            self.tree.update_at::<Last<K>, _>(&At(&key), Bias::Left, |e| e.value = value);
        } else {
            let at = key.clone();
            self.tree.insert::<Last<K>>(&At(&at), Bias::Left, [Entry { key, value }]);
        }
    }

    /// Changes `key`'s value in place, if it has one.
    pub(crate) fn update<R>(&mut self, key: &K, f: impl FnOnce(&mut V) -> R) -> Option<R> {
        if !self.contains_key(key) {
            return None;
        }
        self.tree.update_at::<Last<K>, _>(&At(key), Bias::Left, |e| f(&mut e.value))
    }

    pub(crate) fn remove(&mut self, key: &K) -> Option<V> {
        if !self.contains_key(key) {
            return None;
        }
        self.tree.remove_at::<Last<K>>(&At(key), Bias::Left).map(|e| e.value)
    }

    /// Every entry, in key order.
    #[cfg(test)]
    pub(crate) fn iter(&self) -> impl Iterator<Item = (&K, &V)> {
        self.tree.iter().map(|e| (&e.key, &e.value))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    #[test]
    fn matches_a_btree_map() {
        let mut m: PMap<usize, usize> = PMap::default();
        let mut want = BTreeMap::new();
        let mut x: usize = 7;
        for i in 0..2000 {
            x = x.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            let k = (x >> 33) % 300;
            match i % 3 {
                0 | 1 => {
                    m.insert(k, i);
                    want.insert(k, i);
                }
                _ => assert_eq!(m.remove(&k), want.remove(&k)),
            }
            assert_eq!(m.get(&k), want.get(&k));
        }
        let got: Vec<_> = m.iter().map(|(&k, &v)| (k, v)).collect();
        let want: Vec<_> = want.into_iter().collect();
        assert_eq!(got, want);
        let snapshot = m.clone();
        m.insert(1000, 1);
        assert!(!snapshot.contains_key(&1000), "a clone is its own version");
    }
}

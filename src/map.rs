//! Maps (#70): keys to values, in the one log with everything else (#69).
//!
//! A write sets a key or removes it. Of a key's writes in a version, the
//! latest wins: in Lamport time, then the order concurrent inserts use, the
//! same everywhere. The writes it beat that it never saw are kept, and
//! reported beside it, so an editor can say "Kat also set this": currens
//! reports, the editor asks (#79's line).
//!
//! A nested map, or a text in a map, is a container of its own (#69): the
//! write of [`Value::New`] made it, and that write is its id.

use std::collections::BTreeMap;

use crate::items::Element;
use crate::oplog::{Lv, RunOp};
use crate::oplog::Log;
use crate::value::{ContainerKind, Value};

/// A key's winning write in a version, and the writes it beat that it
/// didn't see.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Written {
    /// The value it holds; `None` if the winning write removed it.
    pub value: Option<Value>,
    /// The winning write.
    pub by: Lv,
    /// Concurrent writes that lost, latest first: what the editor can
    /// report.
    pub also: Vec<Lv>,
}

impl Written {
    /// The container the key holds, if it holds one: made by the winning
    /// write, or named by a reference (as an undo puts one back).
    pub fn container<T: Element>(&self, log: Log<'_, T>) -> Option<(Lv, ContainerKind)> {
        match self.value {
            Some(Value::New(kind)) => Some((self.by, kind)),
            Some(Value::Ref(r)) => log.container_kind(r).map(|kind| (r, kind)),
            _ => None,
        }
    }
}

impl<'a, T: Element> Log<'a, T> {
    /// Every key map `map` (`None`: the root map) has had a write to by
    /// `version`, with its winning write: removed keys too.
    pub fn map_writes(&self, map: Option<Lv>, version: &[Lv]) -> BTreeMap<String, Written> {
        let seen = self.closure(version);
        let mut by_key: BTreeMap<&str, Vec<Lv>> = BTreeMap::new();
        for run in self.runs_iter() {
            if run.target != map || !seen[run.start] {
                continue;
            }
            if let RunOp::Set { key, .. } | RunOp::Remove { key } = run.op {
                by_key.entry(key).or_default().push(run.start);
            }
        }
        by_key
            .into_iter()
            .map(|(key, mut writes)| {
                let order = |w: &Lv| (self.lamport(*w), self.order_key(*w));
                writes.sort_by(|a, b| order(b).cmp(&order(a)));
                let by = writes[0];
                let also = if writes.len() > 1 {
                    let past = self.closure(&[by]);
                    writes[1..].iter().copied().filter(|&w| !past[w]).collect()
                } else {
                    Vec::new()
                };
                let value = self.write(by).and_then(|(_, _, v)| v.cloned());
                (key.to_string(), Written { value, by, also })
            })
            .collect()
    }

    /// Whether write `a` beats write `b` to the same key: the later in
    /// Lamport time, then by the order concurrent inserts use, as
    /// [`map_writes`](Self::map_writes) decides. Both are fixed when an
    /// event is added, so a replica keeping each key's winner as writes
    /// arrive decides alike.
    pub fn write_beats(&self, a: Lv, b: Lv) -> bool {
        (self.lamport(a), self.order_key(a)) > (self.lamport(b), self.order_key(b))
    }

    /// Of `writes` to one key, the ones its winner `by` hadn't seen, latest
    /// first: what [`map_writes`](Self::map_writes) reports as
    /// [`Written::also`].
    pub fn unseen_by(&self, by: Lv, writes: &[Lv]) -> Vec<Lv> {
        let past = self.closure(&[by]);
        let mut also: Vec<Lv> = writes.iter().copied().filter(|&w| !past[w]).collect();
        let order = |w: &Lv| (self.lamport(*w), self.order_key(*w));
        also.sort_by(|a, b| order(b).cmp(&order(a)));
        also
    }

    /// Map `map`'s keys and values at `version` (`None`: the root map).
    pub fn map(&self, map: Option<Lv>, version: &[Lv]) -> BTreeMap<String, Value> {
        self.map_writes(map, version)
            .into_iter()
            .filter_map(|(k, w)| Some((k, w.value?)))
            .collect()
    }

    /// Text container `text`'s items at `version` (#69).
    pub fn text_in(&self, text: Lv, version: &[Lv]) -> Vec<T> {
        self.view_of(text).checkout(version)
    }
}

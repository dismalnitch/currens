//! Sync: what a replica has, in a few bytes, and what another is missing.
//!
//! Every event of an agent includes the one before (it saw its own edits),
//! so a replica always has a prefix of each agent's events, and saying how
//! many it has of each says exactly what it has. A replica sends that
//! ([`Log::known_chunk`]); the other answers with chunks of the events it
//! has beyond it ([`Log::chunks_since`]). See `chunk.rs`.

use std::collections::BTreeMap;
use std::ops::Range;

use crate::items::Element;
use crate::oplog::Lv;
use crate::oplog::Log;

/// How many events of each agent a replica has, and whether the last of
/// them ends a step there: an end can come after the events it's for.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Summary {
    counts: BTreeMap<String, (u64, bool)>,
}

impl Summary {
    /// From each agent's name, how many of its events, and whether the last
    /// ends a step.
    pub(crate) fn of(counts: impl IntoIterator<Item = (String, u64, bool)>) -> Self {
        Summary { counts: counts.into_iter().map(|(a, n, ended)| (a, (n, ended))).collect() }
    }

    /// How many of `agent`'s events it covers.
    pub(crate) fn count(&self, agent: &str) -> u64 {
        self.counts.get(agent).map_or(0, |c| c.0)
    }

    /// Whether the last of `agent`'s events it covers is known to end a
    /// step.
    pub(crate) fn ended(&self, agent: &str) -> bool {
        self.counts.get(agent).is_some_and(|c| c.1)
    }

    /// Whether everything `other` covers, this does too.
    pub(crate) fn covers(&self, other: &Summary) -> bool {
        other
            .counts
            .iter()
            .all(|(a, &(n, ended))| self.count(a) > n || (self.count(a) == n && self.ended(a) >= ended))
    }
}

impl<'a, T: Element> Log<'a, T> {
    /// What this log has: how many events of each agent.
    pub(crate) fn summary(&self) -> Summary {
        Summary {
            counts: self
                .agents
                .iter()
                .zip(&self.next_seq)
                .zip(&self.step_ends)
                .filter(|&((_, &n), _)| n > 0)
                .map(|((a, &n), ends)| (a.clone(), (n, ends.contains(&(n - 1)))))
                .collect(),
        }
    }

    /// The events this log has that a replica with `theirs` doesn't, as
    /// sorted spans of this log's numbering: what to send it. An event it
    /// has is among them if it ends a step and `theirs` doesn't know so:
    /// only an agent's last can be, as a chunk with the first event of a
    /// step says where the one before ended.
    pub(crate) fn missing(&self, theirs: &Summary) -> Vec<Range<Lv>> {
        let mut spans: Vec<Range<Lv>> = Vec::new();
        for ((agent, by_seq), ends) in self.agents.iter().zip(&self.spans).zip(&self.step_ends) {
            let mut have = theirs.count(agent);
            // The last event it has again, if that ends a step and it
            // doesn't know (its message was lost, say): the end goes along.
            if have > 0 && !theirs.ended(agent) && ends.contains(&(have - 1)) {
                have -= 1;
            }
            // The stretch holding `have`, from there on; then the rest.
            let from = by_seq
                .range(..=have)
                .next_back()
                .map(|(&s, _)| s)
                .unwrap_or(0);
            for (&seq, &(lv, len)) in by_seq.range(from..) {
                let end = seq + len as u64;
                if end <= have {
                    continue;
                }
                let skip = have.saturating_sub(seq) as usize;
                spans.push(lv + skip..lv + len);
            }
        }
        spans.sort_by_key(|s| s.start);
        // Join spans that touch.
        let mut joined: Vec<Range<Lv>> = Vec::new();
        for s in spans {
            match joined.last_mut() {
                Some(last) if last.end == s.start => last.end = s.end,
                _ => joined.push(s),
            }
        }
        joined
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::OpLog;

    /// What `missing` gives is exactly what the other side lacks: every
    /// event past its count of that agent, and nothing else.
    #[test]
    fn missing_is_exact() {
        let mut log: OpLog<char> = OpLog::new();
        let (a, b) = (log.agent("a"), log.agent("b"));
        let mut v = Vec::new();
        for k in 0..6 {
            v = log.add_insert(None, if k % 2 == 0 { a } else { b }, &v, 0, "abc".chars());
        }
        for a_has in 0..=12u64 {
            for b_has in 0..=9u64 {
                let theirs = [("a", a_has), ("b", b_has), ("nobody", 3)].map(|(w, n)| (w.to_string(), n, true));
                let sent: Vec<Lv> = log.view().missing(&Summary::of(theirs)).into_iter().flatten().collect();
                let want: Vec<Lv> = (0..log.len())
                    .filter(|&lv| {
                        let e = log.view().event(lv);
                        e.seq >= if e.agent == a { a_has } else { b_has }
                    })
                    .collect();
                assert_eq!(sent, want, "{a_has} of a's, {b_has} of b's");
            }
        }
    }
}

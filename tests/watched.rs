//! What's watched on text follows a move of it (#68), whatever else three
//! writers do at once: `moved.rs` has the plain cases.

use std::collections::BTreeSet;

use currens::{Accountant, AgentId, Change, Follow, Lv, OpLog, reference};
use proptest::prelude::*;

struct Writer {
    me: AgentId,
    books: Accountant,
    doc: Vec<char>,
}

impl Writer {
    fn new(log: &mut OpLog<char>, name: &str) -> Self {
        Writer {
            me: log.agent(name),
            books: Accountant::new(),
            doc: Vec::new(),
        }
    }

    fn apply(&mut self, changes: Vec<Change<'_, char>>) {
        for c in changes {
            c.apply(&mut self.doc);
        }
    }

    fn merge(&mut self, log: &OpLog<char>, to: &[Lv]) {
        let changes = self.books.merge(log.view(), to);
        self.apply(changes);
    }

    fn item(&self, pos: usize) -> Lv {
        self.books.identities().item(pos)
    }

    /// Moves `range` to position `to` (outside it, before the move), as
    /// `currens::text` does: a delete and a paste of what it deleted, in one
    /// step.
    fn move_items(&mut self, log: &mut OpLog<char>, range: std::ops::Range<usize>, to: usize) {
        let sources: Vec<Lv> = range.clone().map(|p| self.item(p)).collect();
        log.begin_group(self.me);
        let v = log.add_delete(None, self.me, self.books.version(), range.clone());
        self.merge(log, &v);
        let at = if to > range.start { to - range.len() } else { to };
        let v = log.add_paste(None, self.me, self.books.version(), at, &sources);
        self.merge(log, &v);
        log.end_group(self.me);
    }
}

#[derive(Clone, Debug)]
enum Act {
    Type(usize, prop::sample::Index, char),
    Delete(usize, prop::sample::Index),
    Move(usize, prop::sample::Index, prop::sample::Index, prop::sample::Index),
    Watch(usize, prop::sample::Index),
    Undo(usize),
    Sync(usize, usize),
}

fn acts() -> impl Strategy<Value = Vec<Act>> {
    let i = || any::<prop::sample::Index>();
    let act = prop_oneof![
        4 => (0..3usize, i(), prop::char::range('a', 'e')).prop_map(|(w, p, c)| Act::Type(w, p, c)),
        2 => (0..3usize, i()).prop_map(|(w, p)| Act::Delete(w, p)),
        3 => (0..3usize, i(), i(), i()).prop_map(|(w, a, b, t)| Act::Move(w, a, b, t)),
        3 => (0..3usize, i()).prop_map(|(w, p)| Act::Watch(w, p)),
        1 => (0..3usize).prop_map(Act::Undo),
        2 => (0..3usize, 0..3usize).prop_map(|(a, b)| Act::Sync(a, b)),
    ];
    prop::collection::vec(act, 1..40)
}

/// Where `item` is in a document of `shown`, by definition: where it shows,
/// or its copies that show, following copies of those that don't.
fn follow_slowly(log: &OpLog<char>, shown: &[Lv], item: Lv) -> Follow {
    let at = |x: Lv| shown.iter().position(|&s| s == x);
    if let Some(pos) = at(item) {
        return Follow::Here(pos);
    }
    let mut found = BTreeSet::new();
    let mut todo = vec![item];
    while let Some(x) = todo.pop() {
        for copy in (0..log.len()).filter(|&c| log.view().source(c) == Some(x)) {
            match at(copy) {
                Some(pos) => drop(found.insert(pos)),
                None => todo.push(copy),
            }
        }
    }
    let found: Vec<usize> = found.into_iter().collect();
    match found[..] {
        [] => Follow::Gone,
        [one] => Follow::Moved(one),
        _ => Follow::Ambiguous(found),
    }
}

proptest! {
    // The default config (256 cases) so `PROPTEST_CASES` can raise it.
    #![proptest_config(ProptestConfig::default())]

    /// Three writers typing, deleting, moving text (as a delete and a
    /// paste), undoing and watching characters: once everyone has
    /// everything, each finds what it watched where the log says.
    #[test]
    fn watched_characters_follow_moves(acts in acts()) {
        let mut log = OpLog::new();
        let mut ws: Vec<Writer> = ["a", "b", "c"].iter().map(|n| Writer::new(&mut log, n)).collect();
        let mut watched: Vec<BTreeSet<Lv>> = vec![BTreeSet::new(); 3];
        for act in acts {
            match act {
                Act::Type(w, p, c) => {
                    let (me, len) = (ws[w].me, ws[w].doc.len());
                    log.begin_group(me);
                    let v = log.add_insert(None, me, ws[w].books.version(), p.index(len + 1), [c]);
                    ws[w].merge(&log, &v);
                    log.end_group(me);
                }
                Act::Delete(w, p) if !ws[w].doc.is_empty() => {
                    let (me, at) = (ws[w].me, p.index(ws[w].doc.len()));
                    log.begin_group(me);
                    let v = log.add_delete(None, me, ws[w].books.version(), at..at + 1);
                    ws[w].merge(&log, &v);
                    log.end_group(me);
                }
                Act::Move(w, a, b, t) if !ws[w].doc.is_empty() => {
                    let len = ws[w].doc.len();
                    let (a, b) = (a.index(len), b.index(len));
                    let (a, b) = (a.min(b), a.max(b) + 1);
                    let to = t.index(len + 1);
                    if to <= a || to >= b {
                        ws[w].move_items(&mut log, a..b, to);
                    }
                }
                Act::Watch(w, p) if !ws[w].doc.is_empty() => {
                    let pos = p.index(ws[w].doc.len());
                    let item = ws[w].books.watch(pos);
                    watched[w].insert(item);
                }
                Act::Undo(w) => {
                    let me = ws[w].me;
                    if let Some(changes) = ws[w].books.undo_group(&mut log, me) {
                        ws[w].apply(changes);
                    }
                }
                Act::Sync(a, b) => {
                    let to = ws[a].books.version().to_vec();
                    ws[b].merge(&log, &to);
                }
                _ => {}
            }
        }
        let all = log.version().to_vec();
        let shown = reference::identities(log.view(), &all);
        for (w, watched) in ws.iter_mut().zip(watched) {
            w.merge(&log, &all);
            for item in watched {
                prop_assert_eq!(w.books.follow(item), follow_slowly(&log, &shown, item), "item {}", item);
            }
        }
        prop_assert_eq!(&ws[0].doc, &ws[1].doc);
        prop_assert_eq!(&ws[1].doc, &ws[2].doc);
    }
}

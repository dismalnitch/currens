//! The simple walk: the same algorithm as the fast one, with records in a
//! plain list and the prepare version tracked over the whole log. It's
//! kept as an oracle: the fast walk must produce exactly these changes.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::hash::{BuildHasherDefault, Hasher};
use std::rc::Rc;

use crate::oplog::Log;
use crate::oplog::{Kind, Lv, Op};
use crate::order::{Placed, place};
use crate::walk::{Change, Changes};

/// A map keyed by ids or indices, hashed cheaply: the walk looks records
/// up all the time, and nothing here is chosen by an adversary.
pub(crate) type Map<K, V> = HashMap<K, V, BuildHasherDefault<IdHasher>>;
pub(crate) type Set = HashSet<Lv, BuildHasherDefault<IdHasher>>;

#[derive(Default)]
pub(crate) struct IdHasher(u64);

impl Hasher for IdHasher {
    fn write(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.write_u64(b as u64);
        }
    }
    fn write_u64(&mut self, n: u64) {
        self.0 = (self.0.rotate_left(5) ^ n).wrapping_mul(0x517c_c1b7_2722_0a95);
    }
    fn write_usize(&mut self, n: usize) {
        self.write_u64(n as u64);
    }
    fn finish(&self) -> u64 {
        self.0
    }
}

/// Ids at or above this name items of the base document, by position.
const BASE_ITEM: usize = 1 << 62;
/// How long the placeholder is: more than any real document.
const UNDERWATER: usize = 1 << 61;

/// A record's state in the prepare version.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Prepare {
    /// Its insert isn't in the version: concurrent, or later.
    NotYet,
    Inserted,
    /// Deleted by this many deletes in the version.
    Deleted(u32),
}

/// One inserted item, or a run of the base document's items.
#[derive(Clone)]
struct Record {
    /// The insert's local version, or `BASE_ITEM` plus the first base
    /// item's position.
    id: usize,
    /// 1, except for a run of base items.
    len: usize,
    left: Option<usize>,
    right: Option<usize>,
    prepare: Prepare,
    /// How many deletes replayed so far removed it, not undone: it shows in
    /// the effect version if none.
    dead: u32,
}

impl Placed for Record {
    fn id(&self) -> Lv {
        self.id
    }
    fn left(&self) -> Option<Lv> {
        self.left
    }
    fn right(&self) -> Option<Lv> {
        self.right
    }
}

struct Walk<'a, T> {
    log: Log<'a, T>,
    records: Vec<Record>,
    /// The prepare version beyond the base, as a set.
    prepared: Set,
    /// The events stepped so far, in order: all the prepare version can
    /// hold beyond the base.
    stepped: Vec<Lv>,
    /// Which record each delete replayed so far removed.
    targets: HashMap<Lv, usize>,
    /// How many undeletes of each delete the prepare version holds.
    undos: HashMap<Lv, u32>,
    /// The deletes undone in the effect version.
    undone: HashSet<Lv>,
    /// Which insert each base item came from, once asked: the reference's.
    base_ids: Option<Vec<Lv>>,
    /// The base, as a set.
    base: Vec<bool>,
    /// Each marked record's winning mark among those replayed.
    marks: HashMap<usize, (u64, (&'a str, u64))>,
    /// Where each record is, by id, once asked: thrown away whenever a
    /// record goes in.
    index: RefCell<Option<Rc<Map<usize, usize>>>>,
}

impl<'a, T: Clone> Log<'a, T> {
    /// `changes`, by the simple walk: for testing the fast one against.
    #[doc(hidden)]
    pub fn changes_simple(&self, from: &[Lv], to: &[Lv]) -> Vec<Change<'a, T>> {
        self.walk_simple(from, to)
    }

    fn walk_simple(&self, from: &[Lv], to: &[Lv]) -> Vec<Change<'a, T>> {
        let have = self.closure(from);
        let mut want = self.closure(to);
        for (w, &h) in want.iter_mut().zip(&have) {
            *w |= h;
        }
        if want == have {
            return Vec::new();
        }
        let base = self.base_simple(&have, &want);
        let mut walk = Walk::new(self.view(), base.clone());
        // First what the document already holds past the base, to set up
        // its state, then what's new. Parents come first either way:
        // `from` holds all its events' parents.
        for lv in (0..self.len()).filter(|&lv| have[lv] && !base[lv]) {
            walk.step(lv, None);
        }
        let mut out = Changes::new(self.view());
        for lv in (0..self.len()).filter(|&lv| want[lv] && !have[lv]) {
            walk.step(lv, Some(&mut out));
        }
        out.out
    }

    /// The latest version inside `have` that every event to be replayed
    /// includes: the new events, and whatever of `have` isn't in the base.
    /// Shrinking the base can bring more of `have` into the replay, whose
    /// parents may shrink it further, so it's found by shrinking until it
    /// holds.
    fn base_simple(&self, have: &[bool], want: &[bool]) -> Vec<bool> {
        let mut base = have.to_vec();
        loop {
            let mut next = base.clone();
            for lv in (0..self.len()).filter(|&lv| want[lv] && !base[lv]) {
                let parents = self.closure(&self.parents(lv).collect::<Vec<_>>());
                for (b, p) in next.iter_mut().zip(parents) {
                    *b &= p;
                }
                // An undelete needs its delete replayed too, so the item it
                // brings back is known: the base can't hold the delete.
                if self.kind(lv) == Kind::Undelete {
                    let d = self.undeleted(lv);
                    if base[d] {
                        for x in (0..self.len()).filter(|&x| base[x]) {
                            if self.closure(&[x])[d] {
                                next[x] = false;
                            }
                        }
                    }
                }
            }
            if next == base {
                return base;
            }
            base = next;
        }
    }
}

impl<'a, T: Clone> Walk<'a, T> {
    /// A walk from `base`, with the document there as the placeholder.
    fn new(log: Log<'a, T>, base: Vec<bool>) -> Self {
        Walk {
            log,
            records: vec![Record {
                id: BASE_ITEM,
                len: UNDERWATER,
                left: None,
                right: None,
                prepare: Prepare::Inserted,
                dead: 0,
            }],
            prepared: Set::default(),
            stepped: Vec::new(),
            targets: HashMap::new(),
            undos: HashMap::new(),
            undone: HashSet::new(),
            base_ids: None,
            base,
            marks: HashMap::new(),
            index: RefCell::new(None),
        }
    }

    /// The records' indices, by id, found again if a record went in since.
    fn index(&self) -> Rc<Map<usize, usize>> {
        let mut index = self.index.borrow_mut();
        let by_id = || Rc::new(self.records.iter().enumerate().map(|(i, r)| (r.id, i)).collect());
        index.get_or_insert_with(by_id).clone()
    }

    /// Puts `record` in at `i`.
    fn insert_record(&mut self, i: usize, record: Record) {
        self.records.insert(i, record);
        *self.index.get_mut() = None;
    }

    fn step(&mut self, lv: Lv, out: Option<&mut Changes<'a, T>>) {
        let event = self.log.event(lv);
        // Move the prepare version to this event's parents: take back what
        // it shouldn't hold, latest first, then add what it's missing,
        // earliest first, so a delete is never undone before its insert.
        // The base is in every replayed event's parents, so it never moves,
        // and only stepped events can: what the parents hold above the
        // base is found by walking back to it.
        let mut above: HashSet<Lv, BuildHasherDefault<IdHasher>> = HashSet::default();
        let mut stack: Vec<Lv> = event.parents.clone();
        while let Some(x) = stack.pop() {
            if !self.base[x] && above.insert(x) {
                stack.extend(self.log.parents(x));
            }
        }
        for k in (0..self.stepped.len()).rev() {
            let x = self.stepped[k];
            if self.prepared.contains(&x) && !above.contains(&x) {
                self.retreat(x);
                self.prepared.remove(&x);
            }
        }
        for k in 0..self.stepped.len() {
            let x = self.stepped[k];
            if !self.prepared.contains(&x) && above.contains(&x) {
                self.advance(x);
                self.prepared.insert(x);
            }
        }
        let at = self.stepped.partition_point(|&x| x < lv);
        self.stepped.insert(at, lv);
        match &event.op {
            Op::Insert { pos, .. } => self.insert(lv, *pos, out),
            Op::Delete { pos } => self.delete(lv, *pos, out),
            Op::Undelete { target } => self.undelete(*target, out),
            &Op::Mark { pos, level } => self.mark(lv, pos, level, out),
            Op::Aside(_) | Op::Elsewhere => {}
        }
        self.prepared.insert(lv);
    }

    fn index_of(&self, id: usize) -> usize {
        *self
            .index()
            .get(&id)
            .expect("every event's record is in the list")
    }

    fn retreat(&mut self, x: Lv) {
        match self.log.kind(x) {
            Kind::Undelete => return self.shift_undelete(x, false),
            Kind::Mark | Kind::Aside | Kind::Elsewhere => return,
            _ => {}
        }
        let insert = self.log.is_insert(x);
        let i = if insert {
            self.index_of(x)
        } else {
            self.index_of(self.targets[&x])
        };
        let record = &mut self.records[i];
        record.prepare = match (insert, record.prepare) {
            (true, Prepare::Inserted) => Prepare::NotYet,
            (false, Prepare::Deleted(1)) => Prepare::Inserted,
            (false, Prepare::Deleted(n)) => Prepare::Deleted(n - 1),
            (_, state) => unreachable!("retreating {x} from {state:?}"),
        };
    }

    fn advance(&mut self, x: Lv) {
        match self.log.kind(x) {
            Kind::Undelete => return self.shift_undelete(x, true),
            Kind::Mark | Kind::Aside | Kind::Elsewhere => return,
            _ => {}
        }
        let insert = self.log.is_insert(x);
        let i = if insert {
            self.index_of(x)
        } else {
            self.index_of(self.targets[&x])
        };
        let record = &mut self.records[i];
        record.prepare = match (insert, record.prepare) {
            (true, Prepare::NotYet) => Prepare::Inserted,
            (false, Prepare::Inserted) => Prepare::Deleted(1),
            (false, Prepare::Deleted(n)) => Prepare::Deleted(n + 1),
            (_, state) => unreachable!("advancing {x} from {state:?}"),
        };
    }

    /// Adds (`forward`) or takes back undelete `x` in the prepare version:
    /// its delete is live there while no undelete of it is.
    fn shift_undelete(&mut self, x: Lv, forward: bool) {
        let d = self.log.undeleted(x);
        let before = self.undos.get(&d).copied().unwrap_or(0);
        let after = if forward { before + 1 } else { before - 1 };
        self.undos.insert(d, after);
        // Only the first undelete of a delete changes anything.
        if (before == 0) == (after == 0) {
            return;
        }
        let i = self.index_of(self.targets[&d]);
        let record = &mut self.records[i];
        record.prepare = match (forward, record.prepare) {
            (true, Prepare::Deleted(1)) => Prepare::Inserted,
            (true, Prepare::Deleted(n)) => Prepare::Deleted(n - 1),
            (false, Prepare::Inserted) => Prepare::Deleted(1),
            (false, Prepare::Deleted(n)) => Prepare::Deleted(n + 1),
            (_, state) => unreachable!("shifting undelete {x} from {state:?}"),
        };
    }

    /// Undoes delete `d`: the item it removed shows again if nothing else
    /// still removes it.
    fn undelete(&mut self, d: Lv, out: Option<&mut Changes<'a, T>>) {
        let count = self.undos.get(&d).copied().unwrap_or(0) + 1;
        self.undos.insert(d, count);
        let first_here = count == 1;
        let i = self.index_of(self.targets[&d]);
        if first_here {
            let record = &mut self.records[i];
            record.prepare = match record.prepare {
                Prepare::Deleted(1) => Prepare::Inserted,
                Prepare::Deleted(n) => Prepare::Deleted(n - 1),
                state => unreachable!("undoing delete {d} of an item {state:?}"),
            };
        }
        // Already undone in the effect version by a concurrent undelete.
        if !self.undone.insert(d) {
            return;
        }
        self.records[i].dead -= 1;
        if self.records[i].dead == 0
            && let Some(out) = out
        {
            let id = self.identity(i);
            out.insert(self.effect_pos(i), id);
        }
    }

    /// The insert record `i`'s item came from: a base item's is found by
    /// its place in the base document.
    fn identity(&mut self, i: usize) -> Lv {
        let id = self.records[i].id;
        if id < BASE_ITEM {
            return id;
        }
        let (log, base) = (self.log, &self.base);
        self.base_ids.get_or_insert_with(|| crate::reference::visible_ids(log, base))[id - BASE_ITEM]
    }

    /// The index of the record holding the `pos`th item visible in the
    /// prepare version, split out into a record of its own if it's inside
    /// a run of base items. The placeholder never runs out, so there
    /// always is one.
    fn prepared_at(&mut self, pos: usize) -> usize {
        let mut seen = 0;
        let shown = |r: &Record| if r.prepare == Prepare::Inserted { r.len } else { 0 };
        let at = self
            .records
            .iter()
            .position(|r| {
                seen += shown(r);
                pos < seen
            })
            .expect("the placeholder is longer than any document");
        let offset = pos - (seen - self.records[at].len);
        self.isolate(at, offset)
    }

    /// Splits item `offset` of record `i` into a record of its own, so
    /// origins and deletes can name it; returns its index.
    fn isolate(&mut self, i: usize, offset: usize) -> usize {
        let i = if offset > 0 {
            self.split(i, offset);
            i + 1
        } else {
            i
        };
        if self.records[i].len > 1 {
            self.split(i, 1);
        }
        i
    }

    /// Splits a run of base items in two at `at`.
    fn split(&mut self, i: usize, at: usize) {
        let r = &mut self.records[i];
        debug_assert!(r.id >= BASE_ITEM && at < r.len, "only base runs split");
        let mut rest = r.clone();
        r.len = at;
        rest.id += at;
        rest.len -= at;
        self.insert_record(i + 1, rest);
    }

    /// How many items the effect version shows before record `i`.
    fn effect_pos(&self, i: usize) -> usize {
        self.records[..i].iter().filter(|r| r.dead == 0).map(|r| r.len).sum()
    }

    /// The origins for an insert at visible position `pos` of the prepare
    /// version. An insert sticks to what's before it: its left origin is
    /// the visible item just before the position (none at the start), and
    /// its right is whatever came next in that version, deleted or not.
    /// Concurrent items, not in the version, don't count. (diamond-types'
    /// convention, and the intent: "at the start" stays at the start,
    /// wherever tombstones lie.)
    fn origins(&mut self, pos: usize) -> (Option<usize>, Option<usize>) {
        let left = pos.checked_sub(1).map(|p| self.prepared_at(p));
        let after = left.map_or(0, |i| i + 1);
        let right = self.records[after..].iter().find(|r| r.prepare != Prepare::NotYet);
        (left.map(|i| self.records[i].id), right.map(|r| r.id))
    }

    fn insert(&mut self, lv: Lv, pos: usize, out: Option<&mut Changes<'a, T>>) {
        let (left, right) = self.origins(pos);
        let index = self.index();
        let me = self.log.order_key(lv);
        let dest = place(
            &self.records,
            left,
            right,
            |id| index[&id],
            |other| me.cmp(&self.log.order_key(other)),
        );
        self.insert_record(
            dest,
            Record {
                id: lv,
                len: 1,
                left,
                right,
                prepare: Prepare::Inserted,
                dead: 0,
            },
        );
        if let Some(out) = out {
            out.insert(self.effect_pos(dest), lv);
        }
    }

    fn delete(&mut self, lv: Lv, pos: usize, out: Option<&mut Changes<'a, T>>) {
        let at = self.prepared_at(pos);
        self.records[at].prepare = Prepare::Deleted(1);
        self.targets.insert(lv, self.records[at].id);
        let Some(out) = out else {
            self.records[at].dead += 1;
            return;
        };
        // What it removed, for an undo later on.
        let item = self.identity(at);
        out.learned.push((lv, item));
        // Already deleted in the effect version by a concurrent delete:
        // nothing more to do to the document.
        if self.records[at].dead == 0 {
            out.delete(self.effect_pos(at));
        }
        self.records[at].dead += 1;
    }

    /// A mark of the item at `pos`: it wins if it's the latest of the item's
    /// marks so far.
    fn mark(&mut self, lv: Lv, pos: usize, level: u8, out: Option<&mut Changes<'a, T>>) {
        let at = self.prepared_at(pos);
        let id = self.records[at].id;
        let me = (self.log.lamport(lv), self.log.order_key(lv));
        if self.marks.get(&id).is_some_and(|won| *won > me) {
            return;
        }
        self.marks.insert(id, me);
        if let Some(out) = out {
            let item = self.identity(at);
            let pos = (self.records[at].dead == 0).then(|| self.effect_pos(at));
            out.mark(item, pos, level);
        }
    }
}

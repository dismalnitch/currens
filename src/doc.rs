//! A document (currens#115): one writer's replica of one log, and every
//! container in it. Like a `Y.Doc` or a `LoroDoc`, not a product's idea of
//! a document: a book, a notebook, a page of ink are the app's.
//!
//! The **content** is the document's main text: [`content`](Doc::content)
//! to read it, [`content_mut`](Doc::content_mut) to edit it. A document
//! needn't have one: [`has_content`](Doc::has_content) says whether
//! anything was ever written to it. Other texts, maps, lists and trees hang
//! off the root map, each by the write that made it; every text is equal,
//! the content and the rest, and is edited through a handle:
//! [`text_mut`](Doc::text_mut) gives a [`TextMut`].
//!
//! The document holds what's one for all of them: one history, one undo
//! ([`undo`](Doc::undo), across every container a step touched), one sync
//! ([`hello`](Doc::hello) and [`receive`](Doc::receive)), one store
//! ([`append`](Doc::append) and [`open`](Doc::open)). It never touches a
//! file or a network itself: it gives out bytes, and takes them in.
//!
//! Every text is kept in a meitar [`Rope`], so a text's bytes, units and
//! anchors read straight from its handle. Every change says what it did,
//! text by text, as [`Edit`]s: an editor with a buffer of its own keeps it
//! in step from them.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::ops::Range;

use meitar::{Measure, Plain};

use crate::items::Held;
use crate::chunk::{self, ChunkError, Inbox, Span};
use crate::text::{
    Action, Changes, ContainerKind, Edit, ListId, MapId, Piece, Received, Step, TextError,
    TextId, TextMut, TextRef, TextState, TreeId, Value,
};
use crate::oplog::Kind;
use crate::state;
use crate::sync::Summary;
use crate::{AgentId, Lv, OpLog};

/// One writer's replica of a document: its history, every container in
/// it, and the books that keep merges cheap.
///
/// What its texts count beyond bytes, chars and lines is the measure `M`,
/// chosen with its type: a plain `Doc` counts nothing more, a
/// `Doc<Units>` counts words, sentences and paragraphs (#31) in every text,
/// so each can count and seek by them in O(log n). A document that doesn't
/// use them doesn't pay for bigger summaries.
pub struct Doc<M: Measure = Plain> {
    pub(crate) log: OpLog<Piece>,
    pub(crate) me: AgentId,
    /// Which edits the app has stored, by what it's been given to
    /// ([`Doc::append`]) or it opened.
    saved: Summary,
    /// The document's id, and the chunks that came before what they follow.
    inbox: Inbox,
    /// The most bytes a chunk it gives out has.
    limit: usize,
    /// Where the history was when the editor's outermost group began.
    group_from: Lv,
    /// The content: the text with no container. Its books are the
    /// document's, and hold every writer's undo history.
    pub(crate) content: TextState<M>,
    /// Whether anything was ever written to the content.
    has_content: bool,
    /// The document's other texts, by the event that made each: each
    /// caught up with the log, as the content is.
    pub(crate) texts: HashMap<Lv, TextState<M>>,
    /// Every map's keys as they are now, kept as events land (currens#103),
    /// with what each step's writes replaced, for undo (currens#113).
    pub(crate) maps: crate::MapState,
    /// Every list's places as they are now, worked out again only from
    /// what's new (currens#103).
    pub(crate) lists: crate::ListState,
    /// Every tree as it is now (#71, currens#115).
    pub(crate) trees: crate::TreeState,
}

impl Doc {
    /// An empty document, edited by `writer`. Writers must be unique: two
    /// replicas (two devices, two windows) never share a name. A user on a
    /// device, say, `"zach@aperol"`.
    pub fn new(writer: &str) -> Self {
        Doc::with_measure(writer)
    }

    /// Opens a document from its stored chunks, end to end, to be edited by
    /// `writer` (see [`new`](Self::new)): what [`append`](Self::append),
    /// [`since`](Self::since) or [`state`](Self::state) gave, or another
    /// replica sent, in any order. No bytes at all are an empty document. A
    /// chunk that's cut off or damaged is passed over:
    /// [`open_to_append`](Self::open_to_append) says so.
    pub fn open(writer: &str, chunks: &[u8]) -> Result<Doc, ChunkError> {
        Doc::open_with_measure(writer, chunks)
    }

    /// [`open`](Self::open), for an app that keeps appending to one place
    /// ([`append`](Self::append)), with what it found there.
    pub fn open_to_append(writer: &str, chunks: &[u8]) -> Result<OpenedDoc, ChunkError> {
        Doc::open_to_append_with_measure(writer, chunks)
    }

    /// [`new`](Self::new), with the user `writer` writes for (#84): the
    /// app's id for them, sent with the writer's edits, as
    /// [`set_user`](Self::set_user).
    pub fn new_for(writer: &str, user: &str) -> Self {
        let mut d = Doc::new(writer);
        d.set_user(user);
        d
    }

    /// [`open`](Self::open), with the user `writer` writes for (#84). If
    /// the chunks already say `writer` writes for someone, that stays.
    pub fn open_for(writer: &str, user: &str, chunks: &[u8]) -> Result<Doc, ChunkError> {
        let mut d = Doc::open(writer, chunks)?;
        d.set_user(user);
        Ok(d)
    }

    /// The content stored chunks hold, read from the latest state among them
    /// without reading the history: what [`open`](Self::open) would show,
    /// at the cost of the content's size, not the history's. `None` when
    /// that can't be told so cheaply (they have edits after the state, or
    /// something's damaged): then open them. For the rest of the document
    /// too, see [`Snapshot`](crate::Snapshot).
    pub fn saved_content(chunks: &[u8]) -> Option<String> {
        state::content(chunks).ok()?
    }
}

impl<M: Measure> Doc<M> {
    /// An empty document whose texts count what `M` counts, edited by
    /// `writer`: as [`Doc::new`], say `Doc::<Units>::with_measure("me")`.
    pub fn with_measure(writer: &str) -> Self {
        let mut log = OpLog::new();
        let me = log.agent(writer);
        Doc {
            log,
            me,
            saved: Summary::default(),
            inbox: Inbox::default(),
            limit: chunk::LIMIT,
            group_from: 0,
            content: TextState::new(),
            has_content: false,
            texts: HashMap::new(),
            maps: crate::MapState::default(),
            lists: crate::ListState::new(),
            trees: crate::TreeState::new(),
        }
    }

    /// Whether anything was ever written to the content, here or by
    /// another replica: still so once it's all deleted. A document with
    /// none, a notebook of pages, say, holds no text of its own.
    pub fn has_content(&self) -> bool {
        self.has_content
    }

    /// The content, if anything was ever written to it.
    pub fn content(&self) -> Option<TextRef<'_, M>> {
        self.has_content.then_some(TextRef { doc: self, text: None })
    }

    /// The content, to edit: there from the first thing written to it.
    pub fn content_mut(&mut self) -> TextMut<'_, M> {
        TextMut { doc: self, text: None }
    }

    /// Text `id`, if it's one of this document's.
    pub fn text(&self, id: TextId) -> Option<TextRef<'_, M>> {
        self.texts.contains_key(&id.0).then_some(TextRef { doc: self, text: Some(id.0) })
    }

    /// Text `id`, to edit, if it's one of this document's.
    pub fn text_mut(&mut self, id: TextId) -> Option<TextMut<'_, M>> {
        self.texts.contains_key(&id.0).then_some(TextMut { doc: self, text: Some(id.0) })
    }

    /// Text `t`'s state: the content's (`None`), or a container's.
    pub(crate) fn st(&self, t: Option<Lv>) -> &TextState<M> {
        match t {
            None => &self.content,
            Some(c) => &self.texts[&c],
        }
    }

    pub(crate) fn st_mut(&mut self, t: Option<Lv>) -> &mut TextState<M> {
        match t {
            None => &mut self.content,
            Some(c) => self.texts.get_mut(&c).expect("a text of this document"),
        }
    }

    /// Text `t`'s state, the log and this writer, apart: to make an event
    /// in the text and record it in its books.
    pub(crate) fn parts(&mut self, t: Option<Lv>) -> (&mut TextState<M>, &mut OpLog<Piece>, AgentId) {
        let st = match t {
            None => &mut self.content,
            Some(c) => self.texts.get_mut(&c).expect("a text of this document"),
        };
        (st, &mut self.log, self.me)
    }

    /// Runs `f` as one step: one undo, unless it's inside a group the
    /// editor began, which it's then part of.
    pub(crate) fn stepped<R>(&mut self, f: impl FnOnce(&mut Self) -> R) -> R {
        self.log.begin_group(self.me);
        let r = f(self);
        self.log.end_group(self.me);
        r
    }

    /// Runs `f`, an edit of text `t`, as a step (see
    /// [`stepped`](Self::stepped)): what it did, with what changed
    /// elsewhere and the message to send (#83).
    pub(crate) fn local<R>(
        &mut self,
        t: Option<Lv>,
        f: impl FnOnce(&mut Self) -> Result<(R, Vec<Edit>), TextError>,
    ) -> Result<(R, Changes), TextError> {
        let fresh = self.log.len();
        let (r, edits) = self.stepped(f)?;
        Ok((r, self.settle(fresh, Some((t, edits)), true)))
    }

    /// [`local`](Self::local), for an edit that's only its edits.
    pub(crate) fn local_edits(
        &mut self,
        t: Option<Lv>,
        f: impl FnOnce(&mut Self) -> Result<Vec<Edit>, TextError>,
    ) -> Result<Changes, TextError> {
        self.local(t, |d| Ok(((), f(d)?))).map(|(_, c)| c)
    }

    /// Runs `f`, which makes events in the log, as a step (see
    /// [`stepped`](Self::stepped)): every container caught up with them,
    /// and what changed.
    pub(crate) fn write<R>(
        &mut self,
        f: impl FnOnce(&mut Self) -> Result<(R, Vec<Lv>), TextError>,
    ) -> Result<(R, Changes), TextError> {
        let fresh = self.log.len();
        let (r, _) = self.stepped(f)?;
        Ok((r, self.settle(fresh, None, true)))
    }

    /// Events `events` as chunks, end to end.
    pub(crate) fn message(&self, events: Range<Lv>) -> Vec<u8> {
        self.log.view().chunks(self.id(), &[events], self.limit).concat()
    }

    /// Brings every container up to the log, for events from `fresh` on,
    /// and says what changed: each text that changed, with its edits (the
    /// moves among them hinted, [`Edit::Moved`]), the keys written in each
    /// map, the lists and trees that changed. Text `done.0`, if given, is
    /// caught up already, with edits `done.1`. For a `local` edit, the
    /// message to send.
    pub(crate) fn settle(&mut self, fresh: Lv, done: Option<(Option<Lv>, Vec<Edit>)>, local: bool) -> Changes {
        // The content always: its books are the document's, and hold the
        // undo history, so they're kept at the log's version.
        let mut dirty: BTreeSet<Option<Lv>> = BTreeSet::from([None]);
        let mut maps: BTreeMap<Option<Lv>, BTreeSet<String>> = BTreeMap::new();
        for lv in fresh..self.log.len() {
            let log = self.log.view();
            if let Some((map, key, value)) = log.write(lv) {
                maps.entry(map).or_default().insert(key.to_string());
                if let Some(Value::New(ContainerKind::Text)) = value {
                    self.texts.entry(lv).or_insert_with(TextState::new);
                }
            } else if log.raw_kind(lv) != Kind::Nothing {
                match log.target(lv) {
                    None => self.has_content = true,
                    Some(t) if log.container_kind(t) == Some(ContainerKind::Text) => {
                        dirty.insert(Some(t));
                    }
                    Some(_) => {}
                }
            }
        }
        self.maps.catch_up(self.log.view());
        // The lists events changed, and those a node (#71) moved out of or
        // into, whichever list the events were in.
        let lists = self.lists.catch_up(self.log.view());
        // The trees the new events moved in, or made: the writes here took
        // in their own already, so read them from the events.
        self.trees.catch_up(self.log.view());
        let mut trees: BTreeSet<Lv> = BTreeSet::new();
        for lv in fresh..self.log.len() {
            let log = self.log.view();
            if let Some(tree) = log.moved_in(lv) {
                trees.insert(tree);
            } else if let Some((_, _, Some(Value::New(ContainerKind::Tree)))) = log.write(lv) {
                trees.insert(lv);
            }
        }
        let (done_text, done_edits) = match done {
            Some((t, edits)) => (Some(t), edits),
            None => (None, Vec::new()),
        };
        let mut content = Vec::new();
        let mut texts = Vec::new();
        if done_text == Some(None) {
            content = done_edits;
        } else if let Some(Some(c)) = done_text
            && !done_edits.is_empty()
        {
            texts.push((TextId(c), done_edits));
        }
        let to = self.log.version().to_vec();
        for t in dirty {
            if done_text == Some(t) {
                continue;
            }
            let edits = self.catch_up_hinting(t, fresh, &to);
            match t {
                None => content = edits,
                Some(c) if !edits.is_empty() => texts.push((TextId(c), edits)),
                Some(_) => {}
            }
        }
        texts.sort_by_key(|(id, _)| *id);
        let len = self.log.len();
        let send = (local && len > fresh).then(|| self.message(fresh..len));
        Changes {
            content,
            texts,
            maps: maps.into_iter().map(|(m, keys)| (MapId(m), keys.into_iter().collect())).collect(),
            lists: lists.into_iter().map(ListId).collect(),
            trees: trees.into_iter().map(TreeId).collect(),
            send,
        }
    }

    /// Starts a group: every edit from here to the matching
    /// [`end_group`](Self::end_group) is one step, undone as one (a typed
    /// word, say, or whatever the editor calls a step), whichever
    /// containers it touches. Groups nest, and only the outermost counts.
    /// Outside a group, each call that edits is a step of its own.
    pub fn begin_group(&mut self) {
        if !self.log.in_group(self.me) {
            self.group_from = self.log.len();
        }
        self.log.begin_group(self.me);
    }

    /// Ends the group [`begin_group`](Self::begin_group) started. Each
    /// edit in it sent its own events; ending the outermost group says to
    /// other replicas that the step is whole, in `send` (it carries the
    /// step's last event again, with its end). Nothing else changes.
    ///
    /// # Panics
    ///
    /// Without a `begin_group` to end.
    pub fn end_group(&mut self) -> Changes {
        self.log.end_group(self.me);
        if self.log.in_group(self.me) {
            return Changes::default();
        }
        let last = (self.group_from..self.log.len())
            .rev()
            .find(|&lv| self.log.view().event(lv).agent == self.me);
        Changes {
            send: last.map(|lv| self.message(lv..lv + 1)),
            ..Changes::default()
        }
    }

    /// Whether a group is open.
    pub fn in_group(&self) -> bool {
        self.log.in_group(self.me)
    }

    /// Starts a group, as [`begin_group`](Self::begin_group) does, whose
    /// step is `action` (#84): what the app says it was, by a stable code
    /// (`"highlight.add"`), and maybe display text and a little data. It's
    /// saved and sent with the step, the same on every replica, and never
    /// changes.
    pub fn begin_group_named(&mut self, action: Action) {
        self.begin_group();
        self.name_step(action);
    }

    /// Says what the step the open group makes is (see
    /// [`begin_group_named`](Self::begin_group_named)). Saying it again
    /// before the group ends replaces it. A step with nothing in it takes
    /// none.
    ///
    /// # Panics
    ///
    /// Outside a group.
    pub fn name_step(&mut self, action: Action) {
        assert!(self.in_group(), "a step is named inside its group");
        self.log.name_step(self.me, action);
    }

    /// The action of the step [`undo`](Self::undo) would undo next, if it
    /// has one: for an undo menu's "Undo Add highlight".
    pub fn undo_action(&self) -> Option<Action> {
        let step = self.content.books.next_undo(self.log.view(), self.me)?;
        self.log.step_name(step.agent, step.end).cloned()
    }

    /// The action of the step [`redo`](Self::redo) would redo next, if it
    /// has one.
    pub fn redo_action(&self) -> Option<Action> {
        let step = self.content.books.next_redo(self.log.view(), self.me)?;
        self.log.step_name(step.agent, step.end).cloned()
    }

    /// Says this writer writes for `user` (#84): the app's id for them,
    /// sent with this writer's edits. Said once: if it's already said
    /// (here, or in a file opened), that stays. Whether `user` is what's
    /// held now. A claim, until edits are signed (#9).
    pub fn set_user(&mut self, user: &str) -> bool {
        self.log.set_user(self.me, user)
    }

    /// The user `writer` writes for, if known here (#84).
    pub fn user_of(&self, writer: &str) -> Option<&str> {
        self.log.user(self.log.agent_by_name(writer)?)
    }

    /// Every whole step in the history, every writer's, in the order this
    /// replica has them: who made it, who for, and its action if it has
    /// one (#84). An undo or a redo is a step of its own, with no action.
    pub fn history(&self) -> Vec<Step> {
        self.log
            .step_history()
            .into_iter()
            .map(|(step, action)| Step {
                writer: self.log.agent_name(step.agent).to_string(),
                user: self.log.user(step.agent).map(str::to_string),
                action: action.cloned(),
            })
            .collect()
    }

    /// Makes an undo or a redo with the kept states, `undo` saying which,
    /// among the steps with `label`: then catches everything up with it.
    fn reversal(&mut self, undo: bool, label: Option<&str>) -> Option<Changes> {
        let fresh = self.log.len();
        let kept = crate::Kept {
            lists: &mut self.lists,
            maps: &mut self.maps,
            trees: &mut self.trees,
            texts: self.texts.iter().map(|(&c, t)| (c, &t.books)).collect(),
        };
        let books = &mut self.content.books;
        if undo {
            books.make_undo_kept(&mut self.log, self.me, label, Some(kept))?;
        } else {
            books.make_redo_kept(&mut self.log, self.me, label, Some(kept))?;
        }
        Some(self.settle(fresh, None, true))
    }

    /// Undoes the latest step that isn't undone of the person this writer
    /// writes for ([`set_user`](Self::set_user)), on whichever device, in
    /// every container it touched: what changed, or `None` if there's
    /// nothing to undo. Only the step's own effects are reversed: what other writers
    /// did at the same time stays. Moved text goes back where it came from. The undo is a step of its own, in the history and sent to
    /// others like any edit.
    ///
    /// It carries on where the person left off, after
    /// [`open`](Doc::open) too: each undo and redo is in the history. A
    /// writer with no user undoes its own steps only.
    ///
    /// # Panics
    ///
    /// Inside a group.
    pub fn undo(&mut self) -> Option<Changes> {
        self.reversal(true, None)
    }

    /// Redoes the step [`undo`](Self::undo) last undid, if the person
    /// has made no step since: what changed, or `None`.
    ///
    /// # Panics
    ///
    /// Inside a group.
    pub fn redo(&mut self) -> Option<Changes> {
        self.reversal(false, None)
    }

    /// Puts this writer's steps from its next on under `label` (`None`:
    /// none): an app's page, say, so [`undo_in`](Self::undo_in) on one page
    /// takes back only that page's steps. A step takes the label in force
    /// at its first edit. It's saved and sent with the step; what it means
    /// is the app's.
    pub fn set_label(&mut self, label: Option<&str>) {
        self.log.set_label(self.me, label);
    }

    /// Undoes the latest step with `label` that isn't undone, as
    /// [`undo`](Self::undo) does, whatever was done since under others:
    /// that stays, as someone else's would.
    ///
    /// # Panics
    ///
    /// Inside a group.
    pub fn undo_in(&mut self, label: &str) -> Option<Changes> {
        self.reversal(true, Some(label))
    }

    /// Redoes the step with `label` last undone, if there's been no new
    /// step with it since.
    ///
    /// # Panics
    ///
    /// Inside a group.
    pub fn redo_in(&mut self, label: &str) -> Option<Changes> {
        self.reversal(false, Some(label))
    }

    /// Whether [`undo_in`](Self::undo_in) has a step to undo.
    pub fn can_undo_in(&self, label: &str) -> bool {
        self.content.books.next_undo_in(self.log.view(), self.me, Some(label)).is_some()
    }

    /// Whether [`redo_in`](Self::redo_in) has a step to redo.
    pub fn can_redo_in(&self, label: &str) -> bool {
        self.content.books.next_redo_in(self.log.view(), self.me, Some(label)).is_some()
    }

    /// The action of the step [`undo_in`](Self::undo_in) would undo next,
    /// if it has one.
    pub fn undo_action_in(&self, label: &str) -> Option<Action> {
        let step = self.content.books.next_undo_in(self.log.view(), self.me, Some(label))?;
        self.log.step_name(step.agent, step.end).cloned()
    }

    /// The action of the step [`redo_in`](Self::redo_in) would redo next,
    /// if it has one.
    pub fn redo_action_in(&self, label: &str) -> Option<Action> {
        let step = self.content.books.next_redo_in(self.log.view(), self.me, Some(label))?;
        self.log.step_name(step.agent, step.end).cloned()
    }

    /// Starts undo here: nothing so far is undone by [`undo`](Self::undo)
    /// or [`undo_in`](Self::undo_in), for as long as the document is open.
    /// For an app that wants undo to start afresh when a document is
    /// opened.
    pub fn start_undo(&mut self) {
        self.content.books.start_undo(self.log.view(), self.me);
    }

    /// Starts undo under `label` here: nothing so far is undone by
    /// [`undo_in`](Self::undo_in) with it. For a history that holds only
    /// what's done after it starts (a page's, from when it's shown).
    pub fn start_undo_in(&mut self, label: &str) {
        self.content.books.start_undo_in(self.log.view(), self.me, Some(label));
    }

    /// The document's id, as the app gave it ([`set_id`](Self::set_id)) or
    /// the first chunk with one said: empty if neither has.
    pub fn id(&self) -> &[u8] {
        self.inbox.document()
    }

    /// Gives the document an id: any bytes, the app's own. Every chunk it
    /// gives out says it, and it takes in none that says another. Give it
    /// before anything's given out. Whether it had none, or this one.
    pub fn set_id(&mut self, id: &[u8]) -> bool {
        if self.id().is_empty() {
            self.inbox = Inbox::new(id);
        }
        self.id() == id
    }

    /// Asks for chunks of at most `bytes` bytes, for storage or a network
    /// that takes no more: [`chunk::LIMIT`] otherwise, and at most. One
    /// that has to be bigger than a very small limit is.
    pub fn set_chunk_limit(&mut self, bytes: usize) {
        self.limit = bytes.min(chunk::LIMIT);
    }

    /// Which edits this replica has, as a chunk: send it to another, and it
    /// answers with what this one is missing (and asks for what it is). Or
    /// keep it, as the point to give out what's new [since](Self::since).
    pub fn hello(&self) -> Vec<u8> {
        self.log.view().known_chunk(self.id(), self.limit)
    }

    /// Everything that's happened since `point`, a [`hello`](Self::hello)
    /// of this replica's or another's, as chunks: all of it, if `point` is
    /// empty.
    pub fn since(&self, point: &[u8]) -> Result<Vec<Vec<u8>>, ChunkError> {
        let theirs = if point.is_empty() {
            Vec::new()
        } else {
            let mut inbox = Inbox::new(self.id());
            inbox.receive(&mut OpLog::<Piece>::new(), point)?.known
        };
        if !point.is_empty() && theirs.len() != 1 {
            return Err(ChunkError::Malformed);
        }
        Ok(self.log.view().chunks_since(self.id(), theirs.first(), self.limit))
    }

    /// Takes in chunks, one or any number placed end to end, from another
    /// replica or the app's storage, in any order: brings the document up
    /// to date with them, and says what to send back and what changed. One
    /// that comes before what it follows changes nothing yet: it's
    /// [held](Self::unmerged), and what it [needs](Self::needs) asked for.
    /// An error means nothing was taken in.
    pub fn receive(&mut self, chunks: &[u8]) -> Result<Received, ChunkError> {
        let mut out = Received::default();
        let fresh = self.log.len();
        let arrived = self.inbox.receive(&mut self.log, chunks)?;
        out.refused = arrived.refused;
        out.changes = self.settle(fresh, None, false);
        let mut ask = arrived.held > 0 && self.inbox.is_waiting();
        for theirs in &arrived.known {
            out.reply.extend(self.log.view().chunks_since(self.id(), Some(theirs), self.limit));
            ask |= !self.log.view().summary().covers(&theirs.summary());
        }
        if ask {
            out.reply.push(self.hello());
        }
        Ok(out)
    }

    /// The edits this document needs and doesn't have: those that chunks
    /// already here follow, and the ends of steps undo would come to. Get
    /// them however suits, and [`receive`](Self::receive) them: from
    /// storage, [`chunk::answering`] picks the chunks. More than was asked
    /// for is fine. If they can't be had, say so
    /// ([`cant_get`](Self::cant_get)).
    pub fn needs(&self) -> Vec<Span> {
        self.inbox.needs(self.log.view())
    }

    /// Says that `edits` can't be had: they're not asked for again. Edits
    /// that follow them stay [unmerged](Self::unmerged), and are merged if
    /// they come after all.
    pub fn cant_get(&mut self, edits: &[Span]) {
        self.inbox.cant_get(&mut self.log, edits);
    }

    /// Edits that are here but not in the document, as what they follow
    /// isn't: they're merged when it comes.
    pub fn unmerged(&self) -> Vec<Span> {
        self.inbox.held()
    }

    /// The document as it stands, as chunks: with these in the app's
    /// storage, opening it needn't replay the edits before, and
    /// [`Snapshot`](crate::Snapshot) shows it with no history. They take
    /// the place of any state stored before, but not of the edits.
    pub fn state(&self) -> Vec<Vec<u8>> {
        let log = self.log.view();
        log.state_with(self.id(), self.limit, |w| {
            if self.has_content {
                w.text(None, self.content.markers.pieces(self.content.rope.chars()), &self.content.books);
            }
            let texts: BTreeMap<Lv, &TextState<M>> = self.texts.iter().map(|(&c, t)| (c, t)).collect();
            for (c, t) in texts {
                w.text(Some(c), t.markers.pieces(t.rope.chars()), &t.books);
            }
            let maps: BTreeSet<Option<Lv>> = self.maps.written().collect();
            for m in maps {
                let value = |by: Lv| log.write(by).expect("a write").2;
                let keys: Vec<_> = self.maps.keys(m).map(|(k, w)| (k, w.by, value(w.by))).collect();
                w.map(m, &keys);
            }
            for l in self.lists.all() {
                w.list(l, &self.lists.list(l).expect("listed"));
            }
            for (t, nodes) in self.trees.all() {
                w.tree(t, &nodes);
            }
        })
    }

    /// Adds to `chunks`, the document's stored chunks (begin with an empty
    /// `Vec`), whatever they don't have yet and the document as it is now.
    pub fn save(&mut self, chunks: &mut Vec<u8>) {
        if chunks.is_empty() {
            self.saved = Summary::default();
            self.inbox.forget_saved();
        }
        chunks.extend(self.append(true));
    }

    /// What to add to the document's stored chunks, those it was opened
    /// from or that this gave before: the edits since, those
    /// [unmerged](Self::unmerged) too, and with `state`, the document as it
    /// is now ([`state`](Self::state)). Without one, it's only what
    /// changed; opening then replays the edits since the last state, so
    /// take one now and then (when the document is closed, say).
    ///
    /// Edits stored a few at a time each take a chunk of their own. To
    /// store them closer together, now and then store all of them anew:
    /// [`since`](Self::since) the beginning.
    pub fn append(&mut self, state: bool) -> Vec<u8> {
        let log = self.log.view();
        let mut out = log.chunks(self.id(), &log.missing(&self.saved), self.limit).concat();
        self.saved = log.summary();
        out.extend(self.inbox.unsaved().concat());
        if state {
            out.extend(self.state().concat());
        }
        out
    }

    /// [`Doc::open`], its texts counting what `M` counts. The measure isn't
    /// stored: open it however the document wants it counted.
    pub fn open_with_measure(writer: &str, chunks: &[u8]) -> Result<Self, ChunkError> {
        Self::open_to_append_with_measure(writer, chunks).map(|o| o.doc)
    }

    /// [`Doc::open_to_append`], counting what `M` counts.
    pub fn open_to_append_with_measure(writer: &str, chunks: &[u8]) -> Result<OpenedDoc<M>, ChunkError> {
        let state::Loaded { mut log, inbox, texts, good, damaged, refused } = state::load::<Piece>(chunks)?;
        let me = log.agent(writer);
        let mut doc = Doc::with_measure(writer);
        doc.me = me;
        doc.saved = log.view().summary();
        doc.log = log;
        doc.inbox = inbox;
        for (c, items, books) in texts {
            let mut text = String::new();
            let mut st = TextState::new();
            for (pos, piece) in items.items(0..items.count()).enumerate() {
                match piece {
                    Piece::Char(c) => text.push(c),
                    marker => st.markers.insert(pos, marker),
                }
            }
            st.rope.push_str(&text);
            st.books = books;
            match c {
                None => doc.content = st,
                Some(c) => drop(doc.texts.insert(c, st)),
            }
        }
        doc.stand();
        Ok(OpenedDoc { doc, good, damaged, refused })
    }

    /// Brings every container up to a log just opened: the texts from the
    /// state they were opened with, the others from the start.
    fn stand(&mut self) {
        let log = self.log.view();
        for (lv, ..) in log.run_pieces(0..log.len()) {
            // A write is a run of its own.
            if let Some((_, _, value)) = log.write(lv) {
                if let Some(Value::New(ContainerKind::Text)) = value {
                    self.texts.entry(lv).or_insert_with(TextState::new);
                }
            } else if !self.has_content {
                self.has_content = log.raw_kind(lv) != Kind::Nothing && log.target(lv).is_none();
            }
        }
        self.maps.catch_up(log);
        self.lists.catch_up(log);
        self.trees.catch_up(log);
        let to = log.version().to_vec();
        let texts: Vec<Lv> = self.texts.keys().copied().collect();
        for t in texts.into_iter().map(Some).chain([None]) {
            self.catch_up(t, &to);
        }
    }
}

/// A document opened from its stored chunks, and what was found there.
pub struct OpenedDoc<M: Measure = Plain> {
    pub doc: Doc<M>,
    /// Where the last whole chunk ends. After a crash while storing there
    /// may be part of one after it: whatever's added next can go in its
    /// place.
    pub good: usize,
    /// Whether anything was cut off or damaged. The rest is taken in; if
    /// edits it follows are gone, the document [needs](Doc::needs) them.
    pub damaged: bool,
    /// How many chunks were whole but don't hold what they say.
    pub refused: usize,
}

//! Pending changes on the client.
//!
//! What programs see has two layers: `synced` nodes are what the server last
//! said and are read from the database when needed. One [`Record`] per locally
//! changed node lies on top. A record describes the wanted result, not the
//! steps that led to it.
//!
//! Once a change was sent, it stays in `inflight` unchanged until the server
//! answers, because it may have been applied even if the answer was lost.
//! Later edits are collected beside it and sent afterwards.

mod recovery;

pub use recovery::{Recovered, Recovery};

use crate::disk::{ClientDisk, ClientLists, Result, Stopped};
use crate::parts::Hash as PartHash;
use crate::places::{FIRST, LAST};
use crate::protocol::{
    Action, Attributes, Change, ChangeId, Content, Id, Kind, MAX_COMPARED, Node, NodeId, Outcome, Position, ROOT,
    Refusal, Request, Response, Seq,
};
use serde::{Deserialize, Serialize};
use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::ops::{Bound, Range};

#[derive(Debug, Clone, Copy)]
pub struct Limits {
    pub part_size: u64,
    /// How much content one `poll` hands out, so that memory stays small and
    /// other messages get their turn. See [`Client::set_upload_limit`].
    pub upload_per_poll: u64,
    /// Parts whose hashes one `poll` sends, see [`Client::to_compare`].
    pub compare_per_poll: u64,
    /// How many changes one `poll` looks at and sends. More only go together if
    /// they depend on each other.
    pub changes_per_poll: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            part_size: 256 * 1024,
            upload_per_poll: 8 * 1024 * 1024,
            compare_per_poll: MAX_COMPARED,
            changes_per_poll: 10_000,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Record {
    pub id: NodeId,
    pub kind: Kind,
    /// Wanted place; valid while `moved`, `created` or being sent.
    pub parent: NodeId,
    pub name: String,
    /// Wanted content; valid while `edited`, `created` or being sent.
    pub content: Option<Content>,
    /// Wanted attributes; valid with the content or while `touched`.
    pub attributes: Attributes,
    /// The server does not know this node yet.
    pub created: bool,
    pub edited: bool,
    /// Only the attributes differ. Never set together with `edited`.
    pub touched: bool,
    pub moved: bool,
    pub deleted: bool,
    pub base_content: Seq,
    pub base_place: Seq,
    /// In a box because there may be millions of records.
    pub inflight: Option<Box<Change>>,
    pub attention: Option<Refusal>,
    /// The content may not have reached the disk yet. Until then, `fallback`
    /// keeps what it replaced.
    pub unsynced: bool,
    pub fallback: Vec<Content>,
}

impl Record {
    fn of(node: &Node) -> Self {
        Self {
            id: node.id,
            kind: node.kind,
            parent: node.parent,
            name: node.name.clone(),
            content: node.content,
            attributes: node.attributes,
            created: false,
            edited: false,
            touched: false,
            moved: false,
            deleted: false,
            base_content: node.content_version,
            base_place: node.place_version,
            inflight: None,
            attention: None,
            unsynced: false,
            fallback: Vec::new(),
        }
    }

    /// The same as a new file or folder. The numbers of another one's versions
    /// mean nothing for it, and could later be taken for its own.
    fn renewed(self, id: NodeId) -> Self {
        Self {
            id,
            created: true,
            edited: false,
            touched: false,
            moved: false,
            deleted: false,
            base_content: 0,
            base_place: 0,
            inflight: None,
            attention: None,
            ..self
        }
    }

    /// What we have sent became a conflict copy. Later edits and deletes were
    /// meant for our version, so they go to the copy, and this returns them.
    /// But if the user has `seen` the copy already, it isn't deleted.
    fn conflicted(&mut self, original: &Node, copy: &Node, seen: bool) -> Option<Self> {
        let fallback = std::mem::take(&mut self.fallback);
        let of_copy = Self::of(copy);
        let later = if self.edited {
            let (content, attributes, unsynced) = (self.content, self.attributes, self.unsynced);
            Some(Self { edited: true, content, attributes, unsynced, fallback, ..of_copy })
        } else if self.deleted {
            (!seen).then_some(Self { deleted: true, ..of_copy })
        } else {
            self.touched.then_some(Self { touched: true, attributes: self.attributes, ..of_copy })
        };
        self.edited = false;
        self.touched = false;
        self.deleted = false;
        self.unsynced = false;
        self.base_content = original.content_version;
        later
    }

    fn sending(&self, matches: impl Fn(&Action) -> bool) -> bool {
        self.inflight.as_ref().is_some_and(|c| matches(&c.action))
    }

    fn own_place(&self) -> bool {
        self.created || self.moved || self.sending(|a| matches!(a, Action::Move { .. }))
    }

    fn own_content(&self) -> bool {
        self.created || self.edited || self.sending(|a| matches!(a, Action::SetContent { .. }))
    }

    fn own_attributes(&self) -> bool {
        self.own_content() || self.touched || self.sending(|a| matches!(a, Action::SetAttributes { .. }))
    }

    fn finished(&self) -> bool {
        !(self.created || self.edited || self.touched || self.moved || self.deleted || self.inflight.is_some())
    }

    /// Where the node should be, and where a change on its way puts it.
    fn places(&self) -> impl Iterator<Item = (NodeId, &str)> {
        let sending = self.inflight.as_ref().and_then(|c| match &c.action {
            Action::Create { parent, name, .. } | Action::Move { parent, name, .. } => Some((*parent, name.as_str())),
            Action::SetContent { .. } | Action::SetAttributes { .. } | Action::Delete { .. } => None,
        });
        std::iter::once((self.parent, self.name.as_str())).chain(sending)
    }

    /// All content that must not be deleted because of this record.
    fn contents(&self) -> impl Iterator<Item = Content> + '_ {
        let own = self.content.filter(|_| self.own_content());
        let sending = self.inflight.as_ref().and_then(|c| c.action.content());
        self.fallback.iter().copied().chain(own).chain(sending)
    }

    /// `None` if it waits for the user.
    fn rank(&self) -> Option<Rank> {
        let id = (u64::from(self.id.device) << 32) | u64::from(self.id.number);
        if self.attention.is_some() {
            return None;
        }
        let (step, order) = if self.inflight.is_some() {
            (Step::Sent, 0)
        } else if self.deleted && self.kind == Kind::Folder {
            // Those inside are usually newer.
            (Step::DeleteFolder, u64::MAX - id)
        } else {
            match self.content.filter(|_| self.created || (self.edited && !self.moved && !self.deleted)) {
                Some(content) => (Step::Content, content.size),
                None => (Step::Quick, 0),
            }
        };
        Some((step, order, self.id))
    }
}

/// The order in which changes are sent, as far as they don't depend on others.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Step {
    /// The server may know them already.
    Sent,
    Quick,
    /// Small ones first; many of them fit in the time of one large file.
    Content,
    /// Usually has to wait for everything inside.
    DeleteFolder,
}

type Rank = (Step, u64, NodeId);

/// Enough to find a record in little memory. Who needs to be sure looks at the
/// record itself.
fn short(value: impl Hash) -> u64 {
    let mut hasher = DefaultHasher::new();
    value.hash(&mut hasher);
    hasher.finish()
}

/// The part of the client's database that is kept in memory: what is pending.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ClientState {
    pub next_node: u32,
    pub next_change: u64,
    pub cursor: Seq,
    /// The last position the server has told us. Changes it confirmed may be
    /// newer than `cursor`.
    pub reached: Option<Position>,
    /// Every start of the server we have heard of.
    pub runs: BTreeMap<u32, Id>,
    /// Set after the server was restored from a backup, until its whole list is
    /// here. Meanwhile, nothing is sent, and the old list is shown.
    pub recovery: Option<Recovery>,
    /// The complete list was received once. Until then, a folder may contain
    /// more than is known here.
    pub listed: bool,
    pub records: BTreeMap<NodeId, Box<Record>>,
    /// Content that is no longer needed and can be deleted.
    pub trash: BTreeSet<Content>,
    /// Where records are, were or will be. Deleted ones come last.
    places: BTreeSet<(bool, NodeId, u64, NodeId)>,
    sending: BTreeMap<ChangeId, NodeId>,
    /// Everything pending, except what needs attention.
    queue: BTreeSet<Rank>,
    attention: BTreeSet<NodeId>,
    unsynced: BTreeSet<NodeId>,
    /// Those that aren't deleted and are where the server says.
    unplaced: BTreeSet<NodeId>,
    /// Which records have which content, see `short`.
    contents: BTreeSet<(u64, NodeId)>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum ClientWrite {
    Counters {
        next_node: u32,
        next_change: u64,
    },
    Cursor(Seq),
    Listed,
    /// Only in the lists, not in the state.
    Synced(Node),
    Record(Record),
    DropRecord(NodeId),
    Trash(Content),
    DropTrash(Content),
    Reached(Position),
    Run(Position),
    Recovery(Recovery),
    EndRecovery,
    /// Only in the lists: a node of the restored server.
    Incoming(Node),
    ForgetIncoming,
    /// The server doesn't know this node any more.
    Forget(NodeId),
}

impl ClientState {
    /// Pending content that must be on the disk. Anything else that is found
    /// there may be damaged, even if a record still mentions it.
    pub fn synced_contents(&self) -> BTreeSet<Content> {
        let mut synced = BTreeSet::new();
        for record in self.records.values() {
            synced.extend(record.content.filter(|_| record.own_content() && !record.unsynced));
            // Nothing is sent before it is synced.
            synced.extend(record.inflight.as_ref().and_then(|c| c.action.content()));
        }
        synced
    }

    /// The record of a node that is known to have one.
    fn pending(&self, id: NodeId) -> &Record {
        self.records.get(&id).expect("only nodes with a record have pending changes")
    }

    /// Records that wait for the user.
    pub fn attention(&self) -> impl ExactSizeIterator<Item = &Record> {
        self.attention.iter().map(|id| self.pending(*id))
    }

    /// Records whose content may not have reached the disk yet.
    fn unsynced(&self) -> impl Iterator<Item = &Record> {
        self.unsynced.iter().map(|id| self.pending(*id))
    }

    /// Every record that is, was or will be in this folder.
    fn inside(&self, folder: NodeId) -> impl Iterator<Item = NodeId> {
        let found = [false, true].map(|d| self.places.range((d, folder, 0, FIRST)..=(d, folder, u64::MAX, LAST)));
        found.into_iter().flatten().map(|(.., id)| *id)
    }

    /// The same for one name, but may also find others.
    fn named(&self, folder: NodeId, name: &str) -> impl Iterator<Item = NodeId> {
        let hash = short(name);
        let found = [false, true].map(|d| self.places.range((d, folder, hash, FIRST)..=(d, folder, hash, LAST)));
        found.into_iter().flatten().map(|(.., id)| *id)
    }

    /// Every folder that has records in it that aren't deleted.
    fn filled(&self) -> impl Iterator<Item = NodeId> {
        let first = |from| {
            let next = self.places.range((from, Bound::Excluded((true, FIRST, 0, FIRST)))).next();
            next.map(|(_, folder, ..)| *folder)
        };
        // Skips the rest of each folder, which may be a lot.
        std::iter::successors(first(Bound::Unbounded), move |last| {
            first(Bound::Excluded((false, *last, u64::MAX, LAST)))
        })
    }

    /// Records that need this content.
    fn using(&self, content: Content) -> impl Iterator<Item = &Record> {
        let hash = short(content);
        let found = self.contents.range((hash, FIRST)..=(hash, LAST)).map(|(_, id)| self.pending(*id));
        found.filter(move |r| r.contents().any(|c| c == content))
    }

    pub fn apply(&mut self, write: &ClientWrite) {
        match write {
            ClientWrite::Counters { next_node, next_change } => {
                self.next_node = *next_node;
                self.next_change = *next_change;
            }
            ClientWrite::Cursor(seq) => self.cursor = *seq,
            ClientWrite::Reached(position) => self.reached = Some(*position),
            ClientWrite::Listed => self.listed = true,
            ClientWrite::Run(start) => {
                self.runs.insert(start.run, start.run_id);
            }
            ClientWrite::Recovery(recovery) => self.recovery = Some(recovery.clone()),
            ClientWrite::EndRecovery => self.recovery = None,
            ClientWrite::Synced(_)
            | ClientWrite::Incoming(_)
            | ClientWrite::ForgetIncoming
            | ClientWrite::Forget(_) => {}
            ClientWrite::Record(r) => {
                self.drop_record(r.id);
                self.places.extend(r.places().map(|(parent, name)| (r.deleted, parent, short(name), r.id)));
                self.sending.extend(r.inflight.as_ref().map(|c| (c.id, r.id)));
                self.queue.extend(r.rank());
                self.attention.extend(r.attention.map(|_| r.id));
                self.unsynced.extend(r.unsynced.then_some(r.id));
                self.unplaced.extend((!r.own_place() && !r.deleted).then_some(r.id));
                self.contents.extend(r.contents().map(|c| (short(c), r.id)));
                self.records.insert(r.id, Box::new(r.clone()));
            }
            ClientWrite::DropRecord(id) => self.drop_record(*id),
            ClientWrite::Trash(h) => {
                self.trash.insert(*h);
            }
            ClientWrite::DropTrash(h) => {
                self.trash.remove(h);
            }
        }
    }

    fn drop_record(&mut self, id: NodeId) {
        if let Some(old) = self.records.remove(&id) {
            for (parent, name) in old.places() {
                self.places.remove(&(old.deleted, parent, short(name), id));
            }
            if let Some(change) = &old.inflight {
                self.sending.remove(&change.id);
            }
            if let Some(rank) = old.rank() {
                self.queue.remove(&rank);
            }
            self.attention.remove(&id);
            self.unsynced.remove(&id);
            self.unplaced.remove(&id);
            for content in old.contents() {
                self.contents.remove(&(short(content), id));
            }
        }
    }
}

/// Nodes with what the server last said about them.
type Known = BTreeMap<NodeId, Option<Node>>;

/// A node as programs see it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct View {
    pub id: NodeId,
    pub parent: NodeId,
    pub name: String,
    pub kind: Kind,
    pub content: Option<Content>,
    pub attributes: Attributes,
}

/// An open file. Remembers what the program saw when it opened the file.
#[derive(Debug, Clone)]
pub struct Handle {
    node: NodeId,
    seen: Option<Content>,
    base: Seq,
    /// `Client::histories` at that time.
    history: u64,
}

impl Handle {
    pub fn node(&self) -> NodeId {
        self.node
    }
}

/// Something only the server knows so far, see [`Client::ask`].
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum Unknown {
    /// What is in this folder.
    Folder(NodeId),
    /// Whether this folder contains something with this name.
    Name(NodeId, String),
}

/// After asking for this many names in a folder, it is loaded along the way.
const MANY_NAMES: usize = 16;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    Stopped,
    NotFound,
    Exists,
    NotEmpty,
    Invalid,
    NotLoaded(Unknown),
}

impl From<Stopped> for Error {
    fn from(_: Stopped) -> Self {
        Error::Stopped
    }
}

/// Messages that must wait until the database is synced. Otherwise a power cut
/// could undo here what the server already knows.
#[derive(Debug)]
pub struct Prepared {
    requests: Vec<Request>,
    commits: u64,
}

#[derive(Default)]
struct Candidates {
    batch: BTreeMap<NodeId, Action>,
    /// Content that has to be uploaded first, in this order.
    wanted: Vec<Content>,
    /// All content these changes need.
    needed: BTreeSet<Content>,
    /// There are more that could be sent.
    more: bool,
}

enum Upload {
    Asking,
    /// The server has an older version of this file, which may have the same
    /// parts from number `first` on.
    Comparing {
        node: NodeId,
        first: u64,
        /// `None` until the caller has calculated them.
        hashes: Option<Vec<PartHash>>,
        /// In case that isn't possible.
        offsets: Vec<u64>,
    },
    Missing(Vec<u64>),
    Complete,
}

pub struct Client<D> {
    pub disk: D,
    device: u32,
    limits: Limits,
    state: ClientState,
    uploads: BTreeMap<Content, Upload>,
    /// Nodes that turned out to exist on the server under another ID.
    merged: BTreeMap<NodeId, NodeId>,
    /// Files that took over the edits of a merged one. A program that has such
    /// a file open may not know these edits.
    absorbed: BTreeSet<NodeId>,
    /// Files being written. Their content is sent when they are closed.
    held: BTreeSet<NodeId>,
    /// Those of them whose content is sent once anyway.
    early: BTreeSet<NodeId>,
    /// Folders whose content was received before the complete list.
    loaded: BTreeSet<NodeId>,
    /// Folders of which only a part was received, and the last name in it.
    loading: BTreeMap<NodeId, String>,
    /// Names the server was asked for in folders that aren't loaded. If nothing
    /// has such a name here, the server had nothing either.
    names: BTreeMap<NodeId, BTreeSet<String>>,
    /// All commits are numbered. This is the last one.
    commits: u64,
    /// The last one that matters after a power cut.
    needed: u64,
    /// Up to here, they survive a power cut.
    synced: u64,
    /// The commit that made each content trash. Before that is synced, a power
    /// cut could bring back a record that needs the content.
    trashed: BTreeMap<Content, u64>,
    /// Trash that was replaced before it was sent. Forgotten after a restart.
    unsent: BTreeSet<Content>,
    /// Counts restored servers. Versions from before can't be compared.
    histories: u64,
}

impl<D: ClientDisk> Client<D> {
    /// See `restart` for the content it returns.
    pub fn start(disk: D, device: u32, limits: Limits) -> Result<(Self, Vec<Content>)> {
        let mut client = Self {
            disk,
            device,
            limits,
            state: ClientState::default(),
            uploads: BTreeMap::new(),
            merged: BTreeMap::new(),
            absorbed: BTreeSet::new(),
            held: BTreeSet::new(),
            early: BTreeSet::new(),
            loaded: BTreeSet::new(),
            loading: BTreeMap::new(),
            names: BTreeMap::new(),
            commits: 0,
            needed: 0,
            synced: 0,
            trashed: BTreeMap::new(),
            unsent: BTreeSet::new(),
            histories: 0,
        };
        let lost = client.restart()?;
        Ok((client, lost))
    }

    /// Forgets everything that is not on the disk and repairs what a crash
    /// left behind. Returns content that belongs to no record; it must be
    /// shown to the user, never deleted.
    pub fn restart(&mut self) -> Result<Vec<Content>> {
        self.state = self.disk.load()?;
        self.uploads.clear();
        self.merged.clear();
        self.absorbed.clear();
        self.held.clear();
        self.early.clear();
        self.loaded.clear();
        self.loading.clear();
        self.names.clear();
        // What was loaded may not be synced.
        self.commits += 1;
        self.needed = self.commits;
        self.trashed = self.state.trash.iter().map(|c| (*c, self.commits)).collect();
        self.unsent.clear();

        let mut writes = Vec::new();
        for record in self.state.unsynced() {
            let mut record = record.clone();
            let sending = record.inflight.as_ref().and_then(|c| c.action.content());
            let mut usable = None;
            for hash in record.content.into_iter().chain(record.fallback.iter().rev().copied()) {
                if self.disk.is_intact(hash)? {
                    usable = Some(hash);
                    break;
                }
            }
            if usable == record.content {
                continue;
            }
            // The newest save never reached the disk. Use the one before it.
            match usable {
                Some(hash) => {
                    record.content = Some(hash);
                    record.fallback.retain(|h| *h != hash);
                }
                None if record.created && record.inflight.is_none() => {
                    writes.push(ClientWrite::DropRecord(record.id));
                    continue;
                }
                None => {
                    if let Some(
                        Action::Create { attributes, .. }
                        | Action::SetContent { attributes, .. }
                        | Action::SetAttributes { attributes, .. },
                    ) = record.inflight.as_ref().map(|c| &c.action)
                    {
                        record.attributes = *attributes;
                    }
                    record.content = sending.or(record.content);
                    record.edited = false;
                    record.unsynced = false;
                    record.fallback.clear();
                }
            }
            writes.push(if record.finished() {
                ClientWrite::DropRecord(record.id)
            } else {
                ClientWrite::Record(record)
            });
        }
        if !writes.is_empty() {
            self.commit(writes)?;
            // Otherwise another power cut could undo what the user sees now.
            self.disk.sync_db()?;
        }

        self.adopt_changes()?;

        let mut lost = self.disk.list_contents()?;
        lost.retain(|c| !self.state.trash.contains(c) && !self.is_used(*c));
        Ok(lost)
    }

    /// Changes wait until everything that one `poll` has handed out is sent. So
    /// it should be less over a slow connection.
    pub fn set_upload_limit(&mut self, bytes: u64) {
        self.limits.upload_per_poll = bytes;
    }

    pub fn device(&self) -> u32 {
        self.device
    }

    pub fn state(&self) -> &ClientState {
        &self.state
    }

    /// Everything done so far survives a power cut.
    pub fn is_durable(&self) -> bool {
        // A synced record may still point to content that isn't.
        self.synced >= self.needed && self.state.unsynced.is_empty()
    }

    fn commit(&mut self, writes: Vec<ClientWrite>) -> Result<()> {
        if writes.is_empty() {
            return Ok(());
        }
        self.disk.commit(&writes)?;
        self.commits += 1;
        for write in &writes {
            if let ClientWrite::DropTrash(content) = write {
                // If this gets lost, the content is just deleted again.
                self.trashed.remove(content);
                self.unsent.remove(content);
                continue;
            }
            if let ClientWrite::Trash(content) = write {
                self.unsent.remove(content);
                self.trashed.insert(*content, self.commits);
            }
            self.needed = self.commits;
        }
        for write in &writes {
            if let ClientWrite::Synced(Node { id, .. }) | ClientWrite::Record(Record { id, .. }) = write {
                // Whatever exists is itself: a restored server gives the IDs of
                // its conflict copies to other files.
                self.merged.remove(id);
            }
            self.state.apply(write);
        }
        Ok(())
    }

    fn pending(&self, id: NodeId) -> &Record {
        self.state.pending(id)
    }

    fn is_used(&self, content: Content) -> bool {
        self.state.using(content).next().is_some()
    }

    /// Current content of files the server has not confirmed yet.
    pub fn unconfirmed(&self) -> impl Iterator<Item = Content> + '_ {
        self.state.records.values().filter(|r| r.own_content() && !r.deleted).filter_map(|r| r.content)
    }

    // ---- What the server said ----

    fn synced(&self, id: NodeId) -> Option<Node> {
        self.disk.lists().synced(id)
    }

    fn known(&self, synced: Vec<Node>, records: impl Iterator<Item = NodeId>) -> Known {
        let mut known: Known = synced.into_iter().map(|n| (n.id, Some(n))).collect();
        for id in records {
            known.entry(id).or_insert_with(|| self.synced(id));
        }
        known
    }

    /// Every node that is, was or will be in this folder.
    fn around(&self, folder: NodeId) -> Known {
        self.known(self.disk.lists().synced_inside(folder), self.state.inside(folder))
    }

    /// The same for one name.
    fn around_name(&self, folder: NodeId, name: &str) -> Known {
        self.known(self.disk.lists().synced_named(folder, name), self.state.named(folder, name))
    }

    /// Whether everything in this folder is known, apart from recent changes.
    fn is_loaded(&self, folder: NodeId) -> bool {
        self.state.listed || self.loaded.contains(&folder) || self.state.records.get(&folder).is_some_and(|r| r.created)
    }

    /// What to send to find out. Has to be repeated until there is nothing left
    /// to ask, because large folders arrive in several parts.
    pub fn ask(&self, unknown: &Unknown) -> Vec<Request> {
        let page = |folder| {
            let after = self.loading.get(&folder).cloned().unwrap_or_default();
            Request::Folder { folder, after }
        };
        match unknown {
            Unknown::Folder(folder) if self.is_loaded(*folder) => Vec::new(),
            Unknown::Folder(folder) => vec![page(*folder)],
            Unknown::Name(folder, name) if self.is_name_known(*folder, name) => Vec::new(),
            Unknown::Name(folder, name) => {
                let mut requests = vec![Request::Name { folder: *folder, name: name.clone() }];
                if self.names.get(folder).is_some_and(|names| names.len() >= MANY_NAMES) {
                    requests.push(page(*folder));
                }
                requests
            }
        }
    }

    /// Whether a name that isn't here is free, apart from recent changes.
    fn is_name_known(&self, folder: NodeId, name: &str) -> bool {
        self.is_loaded(folder) || self.names.get(&folder).is_some_and(|names| names.contains(name))
    }

    // ---- What programs see ----

    fn view(&self, id: NodeId, synced: Option<Node>) -> Option<(View, bool)> {
        let Some(r) = self.state.records.get(&id) else {
            let n = synced?;
            let view =
                View { id, parent: n.parent, name: n.name, kind: n.kind, content: n.content, attributes: n.attributes };
            return Some((view, !n.deleted));
        };
        let gone = synced.as_ref().is_some_and(|n| n.deleted) && !r.own_content();
        let content = match &synced {
            Some(n) if !r.own_content() => n.content,
            _ => r.content,
        };
        let attributes = match &synced {
            Some(n) if !r.own_attributes() => n.attributes,
            _ => r.attributes,
        };
        let (parent, name) = match synced {
            Some(n) if !r.own_place() => (n.parent, n.name),
            _ => (r.parent, r.name.clone()),
        };
        Some((View { id, parent, name, kind: r.kind, content, attributes }, !r.deleted && !gone))
    }

    /// A folder deleted elsewhere stays visible while it holds local changes.
    ///
    /// Searches upwards from the folders with changes: there may be far more
    /// deleted files, and far more changes. Half-received moves can form a loop,
    /// so each folder is passed only once.
    fn holds_changes(&self, folder: NodeId) -> bool {
        // What the server says about our new files makes no difference.
        let synced = |id: NodeId| match self.state.records.get(&id) {
            Some(r) if r.created => None,
            _ => self.synced(id),
        };
        let parent = |id: NodeId| self.view(id, synced(id)).filter(|(_, live)| *live).map(|(v, _)| v.parent);
        let own = self.state.filled().filter(|f| self.state.inside(*f).any(|id| parent(id) == Some(*f)));
        let others = self.state.unplaced.iter().filter_map(|id| parent(*id));
        let mut next: BTreeSet<NodeId> = own.chain(others).collect();
        let mut passed = BTreeSet::new();
        while let Some(id) = next.pop_first() {
            if id == folder {
                return true;
            }
            if !passed.insert(id) {
                continue;
            }
            let synced = synced(id);
            next.extend(synced.as_ref().filter(|n| n.deleted && n.kind == Kind::Folder).map(|n| n.parent));
            if self.state.records.contains_key(&id) {
                next.extend(self.view(id, synced).filter(|(v, _)| v.kind == Kind::Folder).map(|(v, _)| v.parent));
            }
        }
        false
    }

    /// Follows a file that turned out to exist on the server under another ID.
    pub fn resolve(&self, id: NodeId) -> NodeId {
        let mut id = id;
        while let Some(next) = self.merged.get(&id) {
            id = *next;
        }
        id
    }

    pub fn get(&self, id: NodeId) -> Option<View> {
        self.live(id, self.synced(id))
    }

    fn live(&self, id: NodeId, synced: Option<Node>) -> Option<View> {
        let (view, live) = self.view(id, synced)?;
        let kept = || {
            view.kind == Kind::Folder
                && !self.state.records.get(&id).is_some_and(|r| r.deleted)
                && self.holds_changes(id)
        };
        (live || kept()).then_some(view)
    }

    pub fn children(&self, folder: NodeId) -> Result<Vec<View>, Error> {
        if self.is_loaded(folder) {
            Ok(self.known_children(folder))
        } else {
            Err(Error::NotLoaded(Unknown::Folder(folder)))
        }
    }

    /// Like `children`, but there may be more. Never show this to programs.
    pub fn known_children(&self, folder: NodeId) -> Vec<View> {
        let around = self.around(folder).into_iter().filter(|(id, _)| *id != ROOT);
        around.filter_map(|(id, synced)| self.live(id, synced)).filter(|v| v.parent == folder).collect()
    }

    /// If two nodes share a name for a moment, the local one is meant, or else
    /// the one the server changed last.
    pub fn lookup(&self, folder: NodeId, name: &str) -> Result<Option<View>, Error> {
        let around = self.around_name(folder, name).into_iter().filter(|(id, _)| *id != ROOT);
        let found = around
            .filter_map(|(id, synced)| {
                // Deleted and still visible means that it holds local changes.
                let local = self.state.records.contains_key(&id) || synced.as_ref().is_some_and(|n| n.deleted);
                let seq = synced.as_ref().map_or(0, |n| n.seq);
                Some((self.live(id, synced)?, (!local, Reverse(seq))))
            })
            .filter(|(v, _)| v.parent == folder && v.name == name)
            .min_by_key(|(_, rank)| *rank)
            .map(|(v, _)| v);
        if found.is_none() && !self.is_name_known(folder, name) {
            return Err(Error::NotLoaded(Unknown::Name(folder, name.to_owned())));
        }
        Ok(found)
    }

    // ---- What programs do ----

    fn folder(&self, id: NodeId) -> Result<(), Error> {
        if id == ROOT || self.get(id).is_some_and(|v| v.kind == Kind::Folder) { Ok(()) } else { Err(Error::NotFound) }
    }

    /// The record for a node, or a new one based on what is visible now.
    fn record(&self, id: NodeId) -> Result<Record, Error> {
        match self.state.records.get(&id) {
            Some(r) => Ok(Record::clone(r)),
            None => self.synced(id).as_ref().map(Record::of).ok_or(Error::NotFound),
        }
    }

    /// Only for nodes that are visible and have no own content or place: then
    /// the server knows them.
    fn versions(&self, id: NodeId) -> (Seq, Seq) {
        let node = self.synced(id).expect("everything visible is on the server or has a record");
        (node.content_version, node.place_version)
    }

    fn save_record(&mut self, record: Record, mut writes: Vec<ClientWrite>) -> Result<()> {
        writes.push(ClientWrite::Record(record));
        self.commit(writes)
    }

    fn create(
        &mut self,
        parent: NodeId,
        name: &str,
        kind: Kind,
        content: Option<Content>,
        attributes: Attributes,
    ) -> Result<NodeId, Error> {
        self.folder(parent)?;
        if self.lookup(parent, name)?.is_some() {
            return Err(Error::Exists);
        }
        let id = NodeId { device: self.device, number: self.state.next_node };
        let record = Record {
            id,
            kind,
            parent,
            name: name.to_owned(),
            content,
            attributes,
            created: true,
            edited: false,
            touched: false,
            moved: false,
            deleted: false,
            base_content: 0,
            base_place: 0,
            inflight: None,
            attention: None,
            unsynced: content.is_some(),
            fallback: Vec::new(),
        };
        let counters =
            ClientWrite::Counters { next_node: self.state.next_node + 1, next_change: self.state.next_change };
        self.save_record(record, vec![counters])?;
        Ok(id)
    }

    pub fn create_folder(&mut self, parent: NodeId, name: &str, attributes: Attributes) -> Result<NodeId, Error> {
        self.create(parent, name, Kind::Folder, None, attributes)
    }

    pub fn create_file(
        &mut self,
        parent: NodeId,
        name: &str,
        source: D::Source,
        attributes: Attributes,
    ) -> Result<NodeId, Error> {
        self.folder(parent)?;
        if self.lookup(parent, name)?.is_some() {
            return Err(Error::Exists);
        }
        let content = self.disk.put_content(source)?;
        self.create(parent, name, Kind::File, Some(content), attributes)
    }

    /// The content of these files isn't sent for now.
    pub fn set_held(&mut self, held: BTreeSet<NodeId>) {
        let early = std::mem::take(&mut self.early);
        self.early = early.into_iter().map(|id| self.resolve(id)).filter(|id| held.contains(id)).collect();
        self.held = held;
    }

    /// Sends the content this file has now or a newer one, although it is held.
    /// Whatever is saved while it is uploaded waits again.
    ///
    /// Does nothing if someone else has changed the file: a program that keeps
    /// it open would get another conflict copy every time, not only one.
    pub fn send_early(&mut self, id: NodeId) {
        let id = self.resolve(id);
        let Some(record) = self.state.records.get(&id) else { return };
        let current = || self.synced(id).is_some_and(|n| n.content_version == record.base_content);
        if (record.created && record.inflight.is_none()) || (record.edited && current()) {
            self.early.insert(id);
        }
    }

    /// The content of this file that is on its way to the server, or about to
    /// be because of `send_early`.
    pub fn sending(&self, id: NodeId) -> Option<Content> {
        let record = self.state.records.get(&id)?;
        if self.early.contains(&id) { record.content } else { record.inflight.as_ref()?.action.content() }
    }

    pub fn open(&self, id: NodeId) -> Result<Handle, Error> {
        let view = self.get(id).filter(|v| v.kind == Kind::File).ok_or(Error::NotFound)?;
        let base = match self.state.records.get(&id) {
            Some(r) if r.own_content() => r.base_content,
            _ => self.versions(id).0,
        };
        Ok(Handle { node: id, seen: view.content, base, history: self.histories })
    }

    /// Replaces the content of an open file. Works even if the file was
    /// deleted elsewhere in the meantime. Returns where the content is now.
    pub fn close(&mut self, handle: Handle, source: D::Source, attributes: Attributes) -> Result<NodeId, Error> {
        let id = self.resolve(handle.node);
        let mut record = self.record(id)?;
        let hash = self.disk.put_content(source)?;
        let unseen = record.own_content() && !record.deleted && record.content != handle.seen;
        let absorbed = handle.node == id && self.absorbed.contains(&id);
        // What a restored server lacks may be the work of others.
        let recovered = handle.history != self.histories;
        if unseen && (absorbed || recovered) {
            // The record may still contain a place that isn't meant any more.
            let (view, _) = self.view(id, self.synced(id)).expect("`record` has found it");
            let ours = Record {
                parent: view.parent,
                name: view.name,
                content: Some(hash),
                attributes,
                unsynced: true,
                inflight: None,
                fallback: Vec::new(),
                ..record
            };
            let mut writes = Vec::new();
            let id = self.as_new_file(ours, &mut writes);
            self.commit(writes)?;
            return Ok(id);
        }
        if !record.own_content() {
            // If the server's content is still what the program saw, its
            // version is the right base even if the number has changed.
            record.base_content = match self.synced(id) {
                Some(n) if n.content == handle.seen => n.content_version,
                _ if handle.history != self.histories => 0,
                _ => handle.base,
            };
        }
        Self::replace_content(&mut record, hash, attributes);
        self.save_record(record, Vec::new())?;
        Ok(id)
    }

    /// Changes attributes without touching the content, which may not even be
    /// on this device.
    pub fn set_attributes(&mut self, id: NodeId, attributes: Attributes) -> Result<(), Error> {
        let view = self.get(self.resolve(id)).ok_or(Error::NotFound)?;
        let mut record = self.record(view.id)?;
        if !record.own_content() {
            record.base_content = self.versions(view.id).0;
        }
        record.attributes = attributes;
        // Otherwise they go along with the content.
        record.touched = !(record.edited || (record.created && record.inflight.is_none()));
        Ok(self.save_record(record, Vec::new())?)
    }

    fn replace_content(record: &mut Record, hash: Content, attributes: Attributes) {
        let unsent = record.edited || (record.created && record.inflight.is_none());
        if unsent
            && let Some(old) = record.content
            && old != hash
        {
            record.fallback.push(old);
        }
        record.fallback.retain(|h| *h != hash);
        record.content = Some(hash);
        record.attributes = attributes;
        record.touched = false;
        record.edited = record.edited || !record.created || record.inflight.is_some();
        record.deleted = false;
        record.unsynced = true;
    }

    fn inside(&self, id: NodeId, folder: NodeId) -> bool {
        let mut at = id;
        let mut passed = BTreeSet::new();
        // Half-received moves can form a loop for a moment.
        while passed.insert(at) {
            if at == folder {
                return true;
            }
            match self.view(at, self.synced(at)) {
                Some((v, _)) if at != ROOT => at = v.parent,
                _ => return false,
            }
        }
        true
    }

    /// Moves or renames, replacing a file or empty folder at the target.
    pub fn rename(&mut self, id: NodeId, parent: NodeId, name: &str) -> Result<(), Error> {
        let source = self.get(id).ok_or(Error::NotFound)?;
        self.folder(parent)?;
        if self.inside(parent, id) {
            return Err(Error::Invalid);
        }
        let target = self.lookup(parent, name)?.filter(|t| t.id != id);
        let mut record = self.record(id)?;
        let mut writes = Vec::new();
        if let Some(target) = target {
            if target.kind != source.kind {
                return Err(Error::Exists);
            }
            if record.created && record.inflight.is_none() && record.kind == Kind::File {
                // Saving through a temporary file: a new version of the target.
                let mut kept = self.record(target.id)?;
                if !kept.own_content() {
                    kept.base_content = self.versions(target.id).0;
                }
                let content = record.content.expect("files have content");
                Self::replace_content(&mut kept, content, record.attributes);
                kept.fallback.extend(record.fallback.iter().filter(|h| **h != content));
                writes.push(ClientWrite::DropRecord(id));
                return Ok(self.save_record(kept, writes)?);
            }
            writes = self.removal(target.id)?;
        }
        if !record.own_place() {
            record.base_place = self.versions(id).1;
        }
        record.moved = record.moved || !record.created || record.inflight.is_some();
        record.parent = parent;
        record.name = name.to_owned();
        Ok(self.save_record(record, writes)?)
    }

    fn removal(&self, id: NodeId) -> Result<Vec<ClientWrite>, Error> {
        let view = self.get(id).ok_or(Error::NotFound)?;
        if view.kind == Kind::Folder && !self.children(id)?.is_empty() {
            return Err(Error::NotEmpty);
        }
        let mut record = self.record(id)?;
        let mut unused: Vec<Content> = std::mem::take(&mut record.fallback);
        if record.edited || (record.created && record.inflight.is_none()) {
            unused.extend(record.content);
        }
        let mut writes: Vec<ClientWrite> = unused.into_iter().map(ClientWrite::Trash).collect();
        if record.created && record.inflight.is_none() {
            writes.push(ClientWrite::DropRecord(id));
            // Something deleted elsewhere may still have been meant to move here.
            let children = self.state.inside(id).map(|c| self.pending(c));
            for child in children.filter(|c| c.moved && c.parent == id) {
                let stays = Record { moved: false, ..child.clone() };
                writes.push(if stays.finished() {
                    ClientWrite::DropRecord(child.id)
                } else {
                    ClientWrite::Record(stays)
                });
            }
            return Ok(writes);
        }
        if !record.own_content() {
            record.base_content = self.versions(id).0;
        }
        record.deleted = true;
        record.content = record.inflight.as_ref().and_then(|c| c.action.content()).or(record.content);
        record.edited = false;
        record.touched = false;
        record.moved = false;
        record.unsynced = false;
        writes.push(ClientWrite::Record(record));
        Ok(writes)
    }

    pub fn remove(&mut self, id: NodeId) -> Result<(), Error> {
        let writes = self.removal(id)?;
        Ok(self.commit(writes)?)
    }

    // ---- Surviving a power cut ----
    //
    // Syncing takes long, so nobody should have to wait for it. It is split into
    // steps, and anything may happen between them:
    //
    // 1. `unsynced`, then sync this content.
    // 2. `contents_synced`, `prepare` and `commits`, then sync the database.
    // 3. `db_synced`, then `release` the messages and `clean_up`.
    //
    // Only `clean_up` deletes content, so nobody else may be at one of these
    // steps at the same time.

    /// Content that has to be synced first.
    pub fn unsynced(&self) -> Vec<Content> {
        let contents: BTreeSet<Content> = self.state.unsynced().filter_map(|r| r.content).collect();
        contents.into_iter().collect()
    }

    /// Records that this content is on the disk now.
    pub fn contents_synced(&mut self, synced: &[Content]) -> Result<()> {
        let synced: BTreeSet<&Content> = synced.iter().collect();
        let mut writes = Vec::new();
        let mut unsent: Vec<Content> = Vec::new();
        for record in self.state.unsynced() {
            // Others were saved too late.
            if record.content.is_some_and(|c| synced.contains(&c)) {
                unsent.extend(record.fallback.iter().filter(|c| !self.state.trash.contains(c)));
                writes.extend(record.fallback.iter().copied().map(ClientWrite::Trash));
                writes.push(ClientWrite::Record(Record { unsynced: false, fallback: Vec::new(), ..record.clone() }));
            }
        }
        self.commit(writes)?;
        self.unsent.extend(unsent);
        Ok(())
    }

    /// The number of the last commit, for `db_synced`.
    pub fn commits(&self) -> u64 {
        self.commits
    }

    /// The database was synced after this commit.
    pub fn db_synced(&mut self, commits: u64) {
        self.synced = self.synced.max(commits);
    }

    /// Deletes content that is no longer needed, not even after a power cut.
    /// Returns whether there may be more than `at_most`.
    pub fn clean_up(&mut self, at_most: usize) -> Result<bool> {
        let unneeded = self.trashed.iter().filter(|(_, at)| **at <= self.synced);
        let trash: Vec<Content> = unneeded.map(|(c, _)| *c).take(at_most).collect();
        for content in &trash {
            if !self.is_used(*content) {
                self.disk.delete_content(*content, self.unsent.contains(content))?;
            }
        }
        let more = trash.len() == at_most;
        self.commit(trash.into_iter().map(ClientWrite::DropTrash).collect())?;
        Ok(more)
    }

    /// The messages, once a power cut can't undo any more what they say.
    pub fn release(&self, prepared: Prepared) -> Option<Vec<Request>> {
        (self.synced >= prepared.commits).then_some(prepared.requests)
    }

    /// All steps at once.
    pub fn flush(&mut self) -> Result<()> {
        if self.is_durable() {
            return Ok(());
        }
        let unsynced = self.unsynced();
        self.disk.sync_contents(&unsynced)?;
        self.contents_synced(&unsynced)?;
        self.sync_db()
    }

    fn sync_db(&mut self) -> Result<()> {
        self.disk.sync_db()?;
        self.db_synced(self.commits);
        self.clean_up(usize::MAX).map(|_| ())
    }

    // ---- Talking to the server ----

    /// Tries refused changes again.
    pub fn retry(&mut self) -> Result<()> {
        let refused = self.state.attention();
        let writes = refused.map(|r| ClientWrite::Record(Record { attention: None, ..r.clone() })).collect();
        self.commit(writes)
    }

    /// The next change for a record without one, if it can be sent now.
    fn next_action(r: &Record) -> Option<Action> {
        if r.created {
            let (name, attributes) = (r.name.clone(), r.attributes);
            Some(Action::Create { parent: r.parent, name, kind: r.kind, content: r.content, attributes })
        } else if r.deleted {
            Some(Action::Delete { base: r.base_content })
        } else if r.moved {
            // Separate from the content, so a rename never waits for an upload.
            Some(Action::Move { base: r.base_place, parent: r.parent, name: r.name.clone() })
        } else if r.edited {
            let content = r.content.expect("files have content");
            Some(Action::SetContent { base: r.base_content, content, attributes: r.attributes })
        } else if r.touched {
            Some(Action::SetAttributes { base: r.base_content, attributes: r.attributes })
        } else {
            None
        }
    }

    /// Like `prepare`, with all steps until the messages can be sent.
    pub fn poll(&mut self) -> Result<Vec<Request>> {
        self.flush()?;
        let prepared = self.prepare()?;
        if !self.is_durable() {
            self.sync_db()?;
        }
        Ok(self.release(prepared).expect("everything is synced"))
    }

    /// Everything worth sending now, except files whose content isn't synced
    /// yet. Safe to call at any time and to lose: the next call includes again
    /// whatever is still unanswered.
    pub fn prepare(&mut self) -> Result<Prepared> {
        if let Some(recovery) = &self.state.recovery {
            let requests = vec![Request::Feed { since: recovery.cursor }];
            return Ok(Prepared { requests, commits: self.needed });
        }
        let mut requests = vec![Request::Feed { since: self.state.cursor }];
        let mut looked_at = self.limits.changes_per_poll;
        let Candidates { mut batch, wanted, needed, .. } = loop {
            let mut found = self.candidates(looked_at);
            self.hold_back(&mut found.batch);
            if !found.more || !found.batch.is_empty() || !found.wanted.is_empty() {
                break found;
            }
            // They all wait for something that comes later.
            looked_at *= 4;
        };
        self.shrink(&mut batch);

        let mut changes = Vec::new();
        let mut writes = Vec::new();
        let mut number = self.state.next_change;
        for (node, action) in self.in_order(batch) {
            let mut record = self.pending(node).clone();
            if let Some(change) = &record.inflight {
                changes.push(Change::clone(change));
                continue;
            }
            match action {
                Action::Create { .. } | Action::Delete { .. } => {}
                Action::Move { .. } => record.moved = false,
                Action::SetContent { .. } => record.edited = false,
                Action::SetAttributes { .. } => record.touched = false,
            }
            let change = Change { id: ChangeId { device: self.device, number }, node, action };
            number += 1;
            if change.action.content().is_some() {
                self.early.remove(&node);
            }
            record.inflight = Some(Box::new(change.clone()));
            changes.push(change);
            writes.push(ClientWrite::Record(record));
        }
        if !writes.is_empty() {
            writes.push(ClientWrite::Counters { next_node: self.state.next_node, next_change: number });
            self.commit(writes)?;
        }
        if !changes.is_empty() {
            requests.push(Request::Commit { changes });
        }
        self.uploads.retain(|c, _| needed.contains(c));
        let mut budget = self.limits.upload_per_poll;
        for content in wanted.into_iter().take(self.limits.changes_per_poll) {
            self.upload(content, &mut budget, &mut requests)?;
        }
        Ok(Prepared { requests, commits: self.needed })
    }

    /// The first changes that could be sent now, if they didn't depend on others.
    fn candidates(&self, count: usize) -> Candidates {
        let mut found = Candidates::default();
        let mut left = count;
        for (_, _, id) in &self.state.queue {
            let r = self.pending(*id);
            let early = r.inflight.is_none() && self.early.contains(id);
            let action = match &r.inflight {
                Some(change) => change.action.clone(),
                None if r.unsynced => continue,
                None => match Self::next_action(r) {
                    Some(action) if action.content().is_none() || early || !self.held.contains(id) => action,
                    _ => continue,
                },
            };
            if left == 0 {
                found.more = true;
                break;
            }
            left -= 1;
            if let Some(content) = action.content() {
                let new = found.needed.insert(content);
                // An early one begins without its content, which the server then
                // asks for. Otherwise the next save would replace it, and a
                // program that saves all the time would never get it uploaded.
                if !early && !matches!(self.uploads.get(&content), Some(Upload::Complete)) {
                    found.wanted.extend(new.then_some(content));
                    continue;
                }
            }
            found.batch.insert(*id, action);
        }
        found
    }

    /// Holds back changes that depend on something not in this batch.
    /// Changes that depend on each other go together: the server handles a
    /// batch as one unit.
    ///
    /// This includes changes sent before: a crash may have kept only part of the
    /// answer, and not sending again is always safe.
    fn hold_back(&self, batch: &mut BTreeMap<NodeId, Action>) {
        let mut check: BTreeSet<NodeId> = batch.keys().copied().collect();
        while !check.is_empty() {
            let mut held = false;
            while let Some(id) = check.pop_first() {
                if batch.get(&id).is_some_and(|action| self.is_blocked(id, action, batch)) {
                    batch.remove(&id);
                    held = true;
                    check.extend(self.may_wait_for(id));
                }
            }
            if held {
                // These depend on all folders above.
                check.extend(batch.iter().filter(|(_, a)| matches!(a, Action::Move { .. })).map(|(id, _)| *id));
            }
        }
        debug_assert!(!batch.iter().any(|(id, action)| self.is_blocked(*id, action, batch)), "still blocked");
    }

    fn is_blocked(&self, id: NodeId, action: &Action, batch: &BTreeMap<NodeId, Action>) -> bool {
        match action {
            Action::Create { parent, name, .. } => {
                self.parent_missing(*parent, batch) || self.name_taken(id, *parent, name, batch)
            }
            Action::Move { parent, name, .. } => {
                self.parent_missing(*parent, batch)
                    || self.name_taken(id, *parent, name, batch)
                    || self.parent_still_inside(id, *parent, batch)
            }
            Action::Delete { .. } => self.still_filled(id, batch),
            Action::SetContent { .. } | Action::SetAttributes { .. } => false,
        }
    }

    /// Whatever could be blocked because this isn't sent: what goes into this
    /// folder, or gets one of its names, and the folders it is in. Moves can
    /// also wait for others.
    fn may_wait_for(&self, id: NodeId) -> Vec<NodeId> {
        let mut waiting: Vec<NodeId> = self.state.inside(id).collect();
        let synced = self.synced(id);
        let old = synced.as_ref().map(|n| (n.parent, n.name.as_str()));
        for (parent, name) in self.pending(id).places().chain(old) {
            waiting.push(parent);
            waiting.extend(self.state.named(parent, name));
        }
        waiting
    }

    /// Takes only a part of too many changes. Whatever they wait for, one of
    /// them waits for no other, or some wait for each other. So one half has
    /// changes that can go alone, unless some in both wait for each other.
    fn shrink(&self, batch: &mut BTreeMap<NodeId, Action>) {
        while batch.len() > self.limits.changes_per_poll {
            let Some(middle) = batch.keys().nth(batch.len() / 2).copied() else { return };
            let mut first = batch.clone();
            let mut second = first.split_off(&middle);
            self.hold_back(&mut second);
            if second.is_empty() {
                self.hold_back(&mut first);
                second = first;
            }
            if second.is_empty() {
                return;
            }
            *batch = second;
        }
    }

    fn parent_missing(&self, parent: NodeId, batch: &BTreeMap<NodeId, Action>) -> bool {
        self.state.records.get(&parent).is_some_and(|p| p.created) && !batch.contains_key(&parent)
    }

    /// Folders above a node on the server once this batch is done.
    fn parents_after(&self, id: NodeId, batch: &BTreeMap<NodeId, Action>) -> Vec<NodeId> {
        let mut above = Vec::new();
        let mut at = id;
        while at != ROOT {
            let parent = match batch.get(&at) {
                Some(Action::Create { parent, .. } | Action::Move { parent, .. }) => Some(*parent),
                _ => self.synced(at).map(|n| n.parent),
            };
            match parent {
                // Moves made elsewhere can form a loop here until the server decides.
                Some(parent) if !above.contains(&parent) => {
                    above.push(parent);
                    at = parent;
                }
                _ => break,
            }
        }
        above
    }

    /// The new parent lies inside this node and has yet to be moved out.
    fn parent_still_inside(&self, id: NodeId, parent: NodeId, batch: &BTreeMap<NodeId, Action>) -> bool {
        let sent = self.pending(id).inflight.is_some();
        let mut will_move = false;
        for at in std::iter::once(parent).chain(self.parents_after(parent, batch)) {
            if at == id {
                return will_move && !sent;
            }
            let sends_place = matches!(batch.get(&at), Some(Action::Move { .. } | Action::Create { .. }));
            let undecided = self
                .state
                .records
                .get(&at)
                .is_some_and(|r| r.sending(|a| matches!(a, Action::Move { .. } | Action::Create { .. })));
            if undecided && !sends_place {
                return true; // Unknown where this folder is now.
            }
            will_move |= self.state.records.get(&at).is_some_and(|r| {
                // Sent before, but the user has moved it again since.
                (r.moved && r.inflight.is_some()) || (r.own_place() && !sends_place)
            });
        }
        false
    }

    /// The name still belongs, on the server, to a node that will leave it.
    fn name_taken(&self, id: NodeId, parent: NodeId, name: &str, batch: &BTreeMap<NodeId, Action>) -> bool {
        let leaves = |other: NodeId| matches!(batch.get(&other), Some(Action::Move { .. } | Action::Delete { .. }));
        // A change sent before only waits for others sent before. Newer ones
        // may be waiting for it.
        let sent = self.pending(id).inflight.is_some();
        let around = self.around_name(parent, name);
        let records = around.iter().filter_map(|(at, synced)| Some((self.state.records.get(at)?, synced)));
        records.filter(|(r, _)| r.id != id).any(|(r, synced)| {
            let leaving = || {
                if sent {
                    r.sending(|a| matches!(a, Action::Move { .. } | Action::Delete { .. }))
                } else {
                    r.deleted || r.own_place()
                }
            };
            let there = synced.as_ref().is_some_and(|n| !n.deleted && n.parent == parent && n.name == name);
            // A change on its way may already have taken the name.
            let arriving = r.sending(|a| match a {
                Action::Create { parent: p, name: n, .. } | Action::Move { parent: p, name: n, .. } => {
                    *p == parent && n == name
                }
                Action::SetContent { .. } | Action::SetAttributes { .. } | Action::Delete { .. } => false,
            });
            (arriving && !sent) || (there && leaving() && !leaves(r.id))
        })
    }

    /// A folder can go only when everything we moved or deleted from it goes too.
    fn still_filled(&self, folder: NodeId, batch: &BTreeMap<NodeId, Action>) -> bool {
        let around = self.around(folder);
        let sent = self.pending(folder).inflight.is_some();
        let records = around.iter().filter_map(|(at, synced)| Some((self.state.records.get(at)?, synced)));
        records.filter(|(r, _)| r.id != folder).any(|(r, synced)| {
            if sent && !r.sending(|a| matches!(a, Action::Move { .. } | Action::Delete { .. })) {
                // As with names: a change sent before never waits for newer
                // ones. If something was added meanwhile, the folder stays.
                return false;
            }
            let inside = r.parent == folder
                || synced.as_ref().is_some_and(|n| !n.deleted && n.parent == folder)
                || r.sending(
                    |a| matches!(a, Action::Create { parent, .. } | Action::Move { parent, .. } if *parent == folder),
                );
            let leaves = match batch.get(&r.id) {
                Some(Action::Delete { .. }) => true,
                Some(Action::Move { parent, .. }) => *parent != folder,
                _ => false,
            };
            inside && !leaves
        })
    }

    /// New folders come before their contents, moves run from the top of the
    /// final tree down, which avoids loops, and folders go after their contents.
    fn in_order(&self, mut batch: BTreeMap<NodeId, Action>) -> Vec<(NodeId, Action)> {
        let mut order: Vec<(usize, usize, NodeId)> = batch
            .iter()
            .map(|(id, action)| {
                let new = |id: &NodeId| matches!(batch.get(id), Some(Action::Create { .. }));
                let above = self.parents_after(*id, &batch);
                match action {
                    Action::Create { .. } => (0, above.iter().take_while(|id| new(id)).count(), *id),
                    Action::Move { .. } | Action::SetContent { .. } | Action::SetAttributes { .. } => {
                        (1, above.len(), *id)
                    }
                    Action::Delete { .. } => (2, usize::MAX - above.len(), *id),
                }
            })
            .collect();
        order.sort_unstable();
        order.into_iter().map(|(_, _, id)| (id, batch.remove(&id).expect("each once"))).collect()
    }

    /// Parts of pending content whose hashes (see [`crate::parts::leaf`]) are
    /// needed next, so that only what has changed is sent. Reading them takes
    /// long, so the caller does it and then calls `compare`.
    pub fn to_compare(&self) -> Vec<(Content, Range<u64>)> {
        let mut left = self.limits.compare_per_poll;
        let mut found = Vec::new();
        for (content, upload) in &self.uploads {
            if let Upload::Comparing { first, hashes: None, .. } = upload
                && left > 0
            {
                let end = content.size.div_ceil(self.limits.part_size).min(first + left);
                left -= end - first;
                found.push((*content, *first..end));
            }
        }
        found
    }

    /// The hashes for `to_compare`, or `None` if the content can't be read.
    pub fn compare(&mut self, content: Content, found: Option<Vec<PartHash>>) {
        if let Some(upload) = self.uploads.get_mut(&content)
            && let Upload::Comparing { hashes, offsets, .. } = upload
        {
            match found {
                None => *upload = Upload::Missing(std::mem::take(offsets)),
                found => *hashes = found,
            }
        }
    }

    fn upload(&mut self, content: Content, budget: &mut u64, requests: &mut Vec<Request>) -> Result<()> {
        let upload = self.uploads.get(&content);
        if matches!(upload, Some(Upload::Comparing { hashes: None, .. })) {
            return Ok(()); // The caller has to do something first.
        }
        if *budget == 0 && matches!(upload, Some(Upload::Comparing { .. } | Upload::Missing(_))) {
            return Ok(()); // Its turn comes later. Asking again would tell nothing new.
        }
        if let Some(Upload::Comparing { node, first, hashes: Some(hashes), .. }) = upload {
            *budget = budget.saturating_sub(size_of_val(hashes.as_slice()) as u64);
            requests.push(Request::Compare { content, node: *node, first: *first, hashes: hashes.clone() });
        }
        if let Some(Upload::Missing(offsets)) = upload {
            let mut sent = 0;
            for offset in offsets {
                if *budget == 0 {
                    break;
                }
                let len = content.size.saturating_sub(*offset).min(self.limits.part_size);
                let Some(bytes) = self.disk.read_content(content, *offset, len)? else {
                    // Something outside this program has damaged it.
                    return self.not_uploaded(content, Refusal::Unreadable);
                };
                *budget = budget.saturating_sub(len.max(1));
                requests.push(Request::Part { content, offset: *offset, bytes });
                sent += 1;
            }
            // Asking after every round would cost a round trip each time. If some
            // of them get lost, the last answer shows it.
            if let Some(Upload::Missing(offsets)) = self.uploads.get_mut(&content)
                && sent < offsets.len()
            {
                offsets.drain(..sent);
                return Ok(());
            }
        }
        self.uploads.insert(content, Upload::Asking);
        requests.push(Request::Offer { content });
        Ok(())
    }

    /// Stops trying until the user asks for it.
    fn not_uploaded(&mut self, content: Content, reason: Refusal) -> Result<()> {
        self.uploads.remove(&content);
        let affected = self.state.using(content);
        let writes = affected.map(|r| ClientWrite::Record(Record { attention: Some(reason), ..r.clone() })).collect();
        self.commit(writes)
    }

    fn news(&self, nodes: Vec<Node>) -> Vec<ClientWrite> {
        nodes.into_iter().filter(|n| self.is_news(n)).map(ClientWrite::Synced).collect()
    }

    /// What to tell the server about the last change we have heard of.
    pub fn reached(&self) -> Option<Position> {
        self.state.recovery.as_ref().map_or(self.state.reached, |r| r.reached)
    }

    /// Up to here, the server's changes were received.
    pub fn cursor(&self) -> Seq {
        self.state.recovery.as_ref().map_or(self.state.cursor, |r| r.cursor)
    }

    /// Must be called before handling the answers that came with it. Without it,
    /// a server restored from a backup would not be noticed.
    pub fn reach(&mut self, position: Position) -> Result<()> {
        if let Some(recovery) = &self.state.recovery {
            if recovery.reached.is_some_and(|p| p.seq >= position.seq) {
                return Ok(());
            }
            let recovery = Recovery { reached: Some(position), ..recovery.clone() };
            return self.commit(vec![ClientWrite::Recovery(recovery)]);
        }
        if self.state.reached.is_some_and(|p| p.seq >= position.seq) {
            return Ok(()); // An old answer, or nothing new.
        }
        let mut writes = vec![ClientWrite::Reached(position)];
        if self.state.runs.get(&position.run) != Some(&position.run_id) {
            writes.push(ClientWrite::Run(position));
        }
        self.commit(writes)
    }

    pub fn handle(&mut self, response: Response) -> Result<()> {
        match response {
            Response::Feed { since, upto, complete, nodes } if self.state.recovery.is_some() => {
                self.receive_list(since, upto, complete, nodes)
            }
            // Asked before we knew. They would mix both lists.
            Response::Folder { .. } | Response::Name { .. } if self.state.recovery.is_some() => Ok(()),
            Response::Feed { since, upto, complete, nodes } => {
                if since != self.state.cursor {
                    return Ok(()); // An old answer.
                }
                let mut writes = self.news(nodes);
                if upto != since {
                    writes.push(ClientWrite::Cursor(upto));
                }
                if complete && !self.state.listed {
                    writes.push(ClientWrite::Listed);
                    self.loaded.clear();
                    self.loading.clear();
                    self.names.clear();
                }
                self.commit(writes)
            }
            Response::Folder { folder, after, complete, nodes } => {
                if self.is_loaded(folder) || self.loading.get(&folder).map_or("", String::as_str) != after {
                    return Ok(()); // An old answer.
                }
                // The folder itself may follow after what is inside.
                let last = nodes.iter().rfind(|n| n.id != folder).map(|n| n.name.clone());
                self.commit(self.news(nodes))?;
                if complete {
                    self.loading.remove(&folder);
                    self.names.remove(&folder);
                    self.loaded.insert(folder);
                } else {
                    self.loading.extend(last.map(|name| (folder, name)));
                }
                Ok(())
            }
            Response::Name { folder, name, nodes } => {
                self.commit(self.news(nodes))?;
                if !self.is_loaded(folder) {
                    self.names.entry(folder).or_default().insert(name);
                }
                Ok(())
            }
            Response::Missing { content, offsets, compared } => {
                if self.uploads.contains_key(&content) {
                    let parts = content.size.div_ceil(self.limits.part_size);
                    // A single part is sent just as fast.
                    let similar = (parts > 1 && compared < parts).then(|| self.known_file(content)).flatten();
                    let upload = match similar {
                        _ if offsets.is_empty() => Upload::Complete,
                        Some(node) => Upload::Comparing { node, first: compared, hashes: None, offsets },
                        None => Upload::Missing(offsets),
                    };
                    self.uploads.insert(content, upload);
                }
                Ok(())
            }
            Response::Denied { content } => self.not_uploaded(content, Refusal::NoAccess),
            Response::Results(results) => {
                for (id, outcome) in results {
                    self.answered(id, outcome)?;
                }
                Ok(())
            }
        }
    }

    /// A file with this new content that the server has another version of.
    fn known_file(&self, content: Content) -> Option<NodeId> {
        self.state.using(content).find(|r| !r.created).map(|r| r.id)
    }

    /// This device hasn't given this ID to anything yet, so nobody can know it.
    fn is_unused(&self, id: NodeId) -> bool {
        id.device == self.device && id.number >= self.state.next_node
    }

    /// A file never becomes a folder, whatever the server says. Its content would be
    /// forgotten.
    fn can_be(&self, node: &Node) -> bool {
        !self.is_unused(node.id)
            && self.state.records.get(&node.id).is_none_or(|r| r.kind == node.kind)
            && self.synced(node.id).is_none_or(|old| old.kind == node.kind)
    }

    fn is_news(&self, node: &Node) -> bool {
        self.can_be(node) && self.synced(node.id).is_none_or(|old| node.seq > old.seq)
    }

    /// Whether the server can have answered this. Believing anything else could e.g.
    /// turn two files into each other.
    fn fits(&self, record: &Record, outcome: &Outcome) -> bool {
        let same = |n: &Node| n.id == record.id && n.kind == record.kind;
        match outcome {
            Outcome::Done(n) => same(n),
            // Only something new, which then doesn't exist itself.
            Outcome::Merged(n) => {
                record.sending(|a| matches!(a, Action::Create { .. }))
                    && n.id != record.id
                    && n.kind == record.kind
                    && self.can_be(n)
                    && self.synced(record.id).is_none()
            }
            Outcome::Conflict { original, copy } => {
                record.sending(|a| matches!(a, Action::SetContent { .. }))
                    && same(original)
                    && copy.id != record.id
                    && copy.kind == Kind::File
                    && self.can_be(copy)
            }
            Outcome::NeedContent | Outcome::Refused(_) => true,
        }
    }

    fn answered(&mut self, id: ChangeId, outcome: Outcome) -> Result<()> {
        let Some(node) = self.state.sending.get(&id) else {
            return Ok(()); // Answered before.
        };
        let mut record = self.pending(*node).clone();
        if !self.fits(&record, &outcome) {
            return Ok(()); // It is sent again.
        }
        let mut writes = Vec::new();
        let learn = |writes: &mut Vec<ClientWrite>, node: &Node| {
            if self.is_news(node) {
                writes.push(ClientWrite::Synced(node.clone()));
            }
        };
        match &outcome {
            Outcome::NeedContent => {
                if let Some(content) = record.inflight.and_then(|c| c.action.content()) {
                    self.uploads.remove(&content);
                    if !self.disk.is_intact(content)? {
                        return self.not_uploaded(content, Refusal::Unreadable);
                    }
                }
                return Ok(());
            }
            Outcome::Refused(reason) => {
                // The change stays as it is, so sending it again is safe.
                record.attention = Some(*reason);
                return self.save_record(record, writes);
            }
            Outcome::Done(_) | Outcome::Merged(_) | Outcome::Conflict { .. } => {}
        }

        let change = record.inflight.take().expect("found by its change");
        writes.extend(change.action.content().map(ClientWrite::Trash));
        match outcome {
            Outcome::NeedContent | Outcome::Refused(_) => return Ok(()), // Handled above.
            Outcome::Done(node) => {
                learn(&mut writes, &node);
                match change.action {
                    Action::Create { .. } => {
                        record.created = false;
                        if node.kind == Kind::Folder && !self.state.listed {
                            self.loaded.insert(node.id);
                        }
                        record.base_content = node.content_version;
                        record.base_place = node.place_version;
                    }
                    Action::SetContent { .. } => record.base_content = node.content_version,
                    Action::SetAttributes { .. } => {}
                    Action::Move { .. } => record.base_place = node.place_version,
                    // If it stays, someone has changed it. A program that saves
                    // it now hasn't seen that, so the base stays the same.
                    Action::Delete { .. } => record.deleted = false,
                }
            }
            Outcome::Conflict { original, copy } => {
                learn(&mut writes, &original);
                learn(&mut writes, &copy);
                let later = record.conflicted(&original, &copy, self.synced(copy.id).is_some());
                match later {
                    // The user has already worked on the copy.
                    Some(later) if self.state.records.contains_key(&copy.id) => {
                        if later.edited {
                            self.as_new_file(later, &mut writes);
                        }
                    }
                    Some(later) => writes.push(ClientWrite::Record(later)),
                    None => {}
                }
            }
            Outcome::Merged(node) => {
                learn(&mut writes, &node);
                self.merge(record, &node, &mut writes);
                return self.commit(writes);
            }
        }
        writes.push(if record.finished() { ClientWrite::DropRecord(record.id) } else { ClientWrite::Record(record) });
        self.commit(writes)
    }

    /// Keeps the content of a record as a new file. It always gets a new ID:
    /// the server may know the old one already.
    fn as_new_file(&self, record: Record, writes: &mut Vec<ClientWrite>) -> NodeId {
        let id = NodeId { device: self.device, number: self.state.next_node };
        writes.push(ClientWrite::Counters { next_node: id.number + 1, next_change: self.state.next_change });
        writes.push(ClientWrite::Record(record.renewed(id)));
        id
    }

    /// Our new node already exists on the server as `node`.
    fn merge(&mut self, record: Record, node: &Node, writes: &mut Vec<ClientWrite>) {
        self.merged.insert(record.id, node.id);
        writes.push(ClientWrite::DropRecord(record.id));
        for child in self.state.inside(record.id).map(|id| self.pending(id)) {
            if child.parent != record.id {
                continue; // Moved away again, or already on its way out.
            }
            writes.push(ClientWrite::Record(Record { parent: node.id, ..child.clone() }));
        }
        let existing = self.state.records.get(&node.id).map(|r| &**r);
        if let Some(existing) = existing
            && existing.moved
            && self.inside(node.id, record.id)
        {
            // It was moved into ours, but both are one folder: it stays.
            let stays = Record { moved: false, ..existing.clone() };
            writes.push(if stays.finished() { ClientWrite::DropRecord(node.id) } else { ClientWrite::Record(stays) });
        }
        if record.deleted {
            return; // We only wanted ours gone, not the one that was there.
        }
        let unsent_delete = |r: &&Record| r.deleted && !r.sending(|a| matches!(a, Action::Delete { .. }));
        if let Some(existing) = existing.filter(unsent_delete) {
            // Deleted and created again: it should exist after all.
            let stays = Record { deleted: false, ..existing.clone() };
            writes.push(if stays.finished() { ClientWrite::DropRecord(node.id) } else { ClientWrite::Record(stays) });
        } else if existing.is_some() {
            if record.edited {
                // Both have own edits; ours becomes a separate file.
                let old = record.id;
                let new = self.as_new_file(record, writes);
                self.merged.insert(old, new);
            }
            return;
        }
        if record.edited || record.moved || record.touched {
            if record.edited {
                self.absorbed.insert(node.id);
            }
            writes.push(ClientWrite::Record(Record {
                id: node.id,
                created: false,
                base_content: node.content_version,
                base_place: node.place_version,
                ..record
            }));
        }
    }
}

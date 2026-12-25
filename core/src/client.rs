//! Pending changes on the client.
//!
//! The local state has two layers: `synced` is what the server last said, and
//! one [`Record`] per locally changed node lies on top. A record describes the
//! wanted result, not the steps that led to it.
//!
//! Once a change was sent, it stays in `inflight` unchanged until the server
//! answers, because it may have been applied even if the answer was lost.
//! Later edits are collected beside it and sent afterwards.

use crate::disk::{ClientDisk, Result, Stopped};
use crate::places::Places;
use crate::protocol::*;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Debug, Clone, Copy)]
pub struct Limits {
    pub part_size: u64,
    /// How much content one `poll` hands out, so that memory stays small and
    /// other messages get their turn.
    pub upload_per_poll: u64,
}

impl Default for Limits {
    fn default() -> Self {
        Self { part_size: 256 * 1024, upload_per_poll: 8 * 1024 * 1024 }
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
    pub inflight: Option<Change>,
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
            _ => None,
        });
        std::iter::once((self.parent, self.name.as_str())).chain(sending)
    }

    fn uses(&self, hash: Content) -> bool {
        (self.own_content() && self.content == Some(hash))
            || self.fallback.contains(&hash)
            || self.inflight.as_ref().and_then(|c| c.action.content()) == Some(hash)
    }
}

/// The client's database. Held in memory here; the real client will read it
/// from SQLite.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ClientState {
    pub next_node: u32,
    pub next_change: u64,
    pub cursor: Seq,
    pub synced: BTreeMap<NodeId, Node>,
    pub records: BTreeMap<NodeId, Record>,
    /// Content that is no longer needed and can be deleted.
    pub trash: BTreeSet<Content>,
    synced_places: Places,
    record_places: Places,
    sending: BTreeMap<ChangeId, NodeId>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum ClientWrite {
    Counters { next_node: u32, next_change: u64 },
    Cursor(Seq),
    Synced(Node),
    Record(Record),
    DropRecord(NodeId),
    Trash(Content),
    DropTrash(Content),
}

impl ClientState {
    pub fn apply(&mut self, write: &ClientWrite) {
        match write {
            ClientWrite::Counters { next_node, next_change } => {
                self.next_node = *next_node;
                self.next_change = *next_change;
            }
            ClientWrite::Cursor(seq) => self.cursor = *seq,
            ClientWrite::Synced(n) => {
                if let Some(old) = self.synced.insert(n.id, n.clone()) {
                    self.synced_places.remove(old.parent, &old.name, old.id);
                }
                self.synced_places.add(n.parent, &n.name, n.id);
            }
            ClientWrite::Record(r) => {
                self.drop_record(r.id);
                r.places().for_each(|(parent, name)| self.record_places.add(parent, name, r.id));
                self.sending.extend(r.inflight.as_ref().map(|c| (c.id, r.id)));
                self.records.insert(r.id, r.clone());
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
            old.places().for_each(|(parent, name)| self.record_places.remove(parent, name, id));
            if let Some(change) = &old.inflight {
                self.sending.remove(&change.id);
            }
        }
    }

    /// Every node that is, was or will be in this folder.
    fn around(&self, folder: NodeId) -> BTreeSet<NodeId> {
        self.synced_places.inside(folder).chain(self.record_places.inside(folder)).collect()
    }

    /// The same for one name.
    fn around_name(&self, folder: NodeId, name: &str) -> BTreeSet<NodeId> {
        self.synced_places.named(folder, name).chain(self.record_places.named(folder, name)).collect()
    }
}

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
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error {
    Stopped,
    NotFound,
    Exists,
    NotEmpty,
    Invalid,
}

impl From<Stopped> for Error {
    fn from(_: Stopped) -> Self {
        Error::Stopped
    }
}

type OpResult<T> = std::result::Result<T, Error>;

enum Upload {
    Asking,
    Missing(Vec<u64>),
    Complete,
}

pub struct Client {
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
    /// Commits since the last sync.
    unsynced: bool,
}

impl Client {
    /// Starts from the disk, also after a crash. Returns content that belongs
    /// to no record; it must be shown to the user, never deleted.
    pub fn start(disk: &mut impl ClientDisk, device: u32, limits: Limits) -> Result<(Self, Vec<Content>)> {
        let state = disk.load()?;
        let mut client = Self {
            device,
            limits,
            state,
            uploads: BTreeMap::new(),
            merged: BTreeMap::new(),
            absorbed: BTreeSet::new(),
            held: BTreeSet::new(),
            unsynced: true,
        };

        let mut writes = Vec::new();
        for record in client.state.records.values().filter(|r| r.unsynced) {
            let mut record = record.clone();
            let sending = record.inflight.as_ref().and_then(|c| c.action.content());
            let mut usable = None;
            for hash in record.content.into_iter().chain(record.fallback.iter().rev().copied()) {
                if disk.is_intact(hash)? {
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
            client.commit(disk, writes)?;
            // Otherwise another power cut could undo what the user sees now.
            disk.sync_db()?;
        }

        let lost = disk
            .list_contents()?
            .into_iter()
            .filter(|h| !client.state.trash.contains(h) && !client.in_use(*h))
            .collect();
        Ok((client, lost))
    }

    pub fn device(&self) -> u32 {
        self.device
    }

    pub fn state(&self) -> &ClientState {
        &self.state
    }

    /// Everything done so far survives a power cut.
    pub fn is_durable(&self) -> bool {
        !self.unsynced
    }

    fn commit(&mut self, disk: &mut impl ClientDisk, writes: Vec<ClientWrite>) -> Result<()> {
        if writes.is_empty() {
            return Ok(());
        }
        disk.commit(&writes)?;
        self.unsynced = true;
        for write in &writes {
            self.state.apply(write);
        }
        Ok(())
    }

    fn in_use(&self, hash: Content) -> bool {
        self.state.records.values().any(|r| r.uses(hash))
    }

    /// Current content of files the server has not confirmed yet.
    pub fn unconfirmed(&self) -> impl Iterator<Item = Content> + '_ {
        self.state.records.values().filter(|r| r.own_content() && !r.deleted).filter_map(|r| r.content)
    }

    // ---- What programs see ----

    fn view(&self, id: NodeId) -> Option<(View, bool)> {
        let synced = self.state.synced.get(&id);
        let Some(r) = self.state.records.get(&id) else {
            let n = synced?;
            let (name, attributes) = (n.name.clone(), n.attributes);
            let view = View { id, parent: n.parent, name, kind: n.kind, content: n.content, attributes };
            return Some((view, !n.deleted));
        };
        let (parent, name) = match synced {
            Some(n) if !r.own_place() => (n.parent, &n.name),
            _ => (r.parent, &r.name),
        };
        let content = match synced {
            Some(n) if !r.own_content() => n.content,
            _ => r.content,
        };
        let attributes = match synced {
            Some(n) if !r.own_attributes() => n.attributes,
            _ => r.attributes,
        };
        let gone = synced.is_some_and(|n| n.deleted) && !r.own_content();
        Some((View { id, parent, name: name.clone(), kind: r.kind, content, attributes }, !r.deleted && !gone))
    }

    /// A folder deleted elsewhere stays visible while it holds local changes.
    fn holds_changes(&self, folder: NodeId, depth: u32) -> bool {
        depth > 0
            && self.state.around(folder).into_iter().any(|id| {
                let deeper = || self.holds_changes(id, depth - 1);
                let changed = self.state.records.contains_key(&id)
                    && self
                        .view(id)
                        .is_some_and(|(v, live)| v.parent == folder && (live || (v.kind == Kind::Folder && deeper())));
                let gone = |n: &Node| n.deleted && n.kind == Kind::Folder && n.parent == folder && id != folder;
                changed || (self.state.synced.get(&id).is_some_and(gone) && deeper())
            })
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
        self.live(id)
    }

    fn live(&self, id: NodeId) -> Option<View> {
        let (view, live) = self.view(id)?;
        let kept = || {
            view.kind == Kind::Folder
                && !self.state.records.get(&id).is_some_and(|r| r.deleted)
                && self.holds_changes(id, 64)
        };
        (live || kept()).then_some(view)
    }

    pub fn children(&self, folder: NodeId) -> Vec<View> {
        let around = self.state.around(folder).into_iter().filter(|id| *id != ROOT);
        around.filter_map(|id| self.live(id)).filter(|v| v.parent == folder).collect()
    }

    /// If two nodes share a name for a moment, the local one is meant.
    pub fn lookup(&self, folder: NodeId, name: &str) -> Option<View> {
        let around = self.state.around_name(folder, name).into_iter().filter(|id| *id != ROOT);
        around
            .filter_map(|id| self.live(id))
            .filter(|v| v.parent == folder && v.name == name)
            .min_by_key(|v| !self.state.records.contains_key(&v.id))
    }

    // ---- What programs do ----

    fn folder(&self, id: NodeId) -> OpResult<()> {
        if id == ROOT || self.live(id).is_some_and(|v| v.kind == Kind::Folder) { Ok(()) } else { Err(Error::NotFound) }
    }

    /// The record for a node, or a new one based on what is visible now.
    fn record(&self, id: NodeId) -> OpResult<Record> {
        match self.state.records.get(&id) {
            Some(r) => Ok(r.clone()),
            None => self.state.synced.get(&id).map(Record::of).ok_or(Error::NotFound),
        }
    }

    fn save_record(&mut self, disk: &mut impl ClientDisk, record: Record, mut writes: Vec<ClientWrite>) -> Result<()> {
        writes.push(ClientWrite::Record(record));
        self.commit(disk, writes)
    }

    fn create(
        &mut self,
        disk: &mut impl ClientDisk,
        parent: NodeId,
        name: &str,
        kind: Kind,
        content: Option<Content>,
        attributes: Attributes,
    ) -> OpResult<NodeId> {
        self.folder(parent)?;
        if self.lookup(parent, name).is_some() {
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
        self.save_record(disk, record, vec![counters])?;
        Ok(id)
    }

    pub fn create_folder(
        &mut self,
        disk: &mut impl ClientDisk,
        parent: NodeId,
        name: &str,
        attributes: Attributes,
    ) -> OpResult<NodeId> {
        self.create(disk, parent, name, Kind::Folder, None, attributes)
    }

    pub fn create_file<D: ClientDisk>(
        &mut self,
        disk: &mut D,
        parent: NodeId,
        name: &str,
        source: D::Source,
        attributes: Attributes,
    ) -> OpResult<NodeId> {
        self.folder(parent)?;
        if self.lookup(parent, name).is_some() {
            return Err(Error::Exists);
        }
        let content = disk.put_content(source)?;
        self.create(disk, parent, name, Kind::File, Some(content), attributes)
    }

    /// The content of these files isn't sent for now.
    pub fn set_held(&mut self, held: BTreeSet<NodeId>) {
        self.held = held;
    }

    pub fn open(&self, id: NodeId) -> OpResult<Handle> {
        let view = self.live(id).filter(|v| v.kind == Kind::File).ok_or(Error::NotFound)?;
        let base = match self.state.records.get(&id) {
            Some(r) if r.own_content() => r.base_content,
            _ => self.state.synced.get(&id).map_or(0, |n| n.content_version),
        };
        Ok(Handle { node: id, seen: view.content, base })
    }

    /// Replaces the content of an open file. Works even if the file was
    /// deleted elsewhere in the meantime. Returns where the content is now.
    pub fn close<D: ClientDisk>(
        &mut self,
        disk: &mut D,
        handle: Handle,
        source: D::Source,
        attributes: Attributes,
    ) -> OpResult<NodeId> {
        let id = self.resolve(handle.node);
        let mut record = self.record(id)?;
        let hash = disk.put_content(source)?;
        let unseen = record.own_content() && record.content != handle.seen;
        if unseen && handle.node == id && self.absorbed.contains(&id) {
            let ours = Record {
                content: Some(hash),
                attributes,
                unsynced: true,
                inflight: None,
                fallback: Vec::new(),
                ..record
            };
            let mut writes = Vec::new();
            let id = self.as_new_file(ours, &mut writes);
            self.commit(disk, writes)?;
            return Ok(id);
        }
        if !record.own_content() {
            // If the server's content is still what the program saw, its
            // version is the right base even if the number has changed.
            record.base_content = match self.state.synced.get(&id) {
                Some(n) if n.content == handle.seen => n.content_version,
                _ => handle.base,
            };
        }
        Self::replace_content(&mut record, hash, attributes);
        self.save_record(disk, record, Vec::new())?;
        Ok(id)
    }

    /// Changes attributes without touching the content, which may not even be
    /// on this device.
    pub fn set_attributes(&mut self, disk: &mut impl ClientDisk, id: NodeId, attributes: Attributes) -> OpResult<()> {
        let view = self.live(self.resolve(id)).ok_or(Error::NotFound)?;
        let mut record = self.record(view.id)?;
        if !record.own_content() {
            record.base_content = self.state.synced[&view.id].content_version;
        }
        record.attributes = attributes;
        // Otherwise they go along with the content.
        record.touched = !(record.edited || (record.created && record.inflight.is_none()));
        Ok(self.save_record(disk, record, Vec::new())?)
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
        // Half-received moves can form a loop for a moment.
        for _ in 0..=self.state.synced.len() + self.state.records.len() {
            if at == folder {
                return true;
            }
            match self.view(at) {
                Some((v, _)) if at != ROOT => at = v.parent,
                _ => return false,
            }
        }
        true
    }

    /// Moves or renames, replacing a file or empty folder at the target.
    pub fn rename(&mut self, disk: &mut impl ClientDisk, id: NodeId, parent: NodeId, name: &str) -> OpResult<()> {
        let source = self.live(id).ok_or(Error::NotFound)?;
        self.folder(parent)?;
        if self.inside(parent, id) {
            return Err(Error::Invalid);
        }
        let target = self.lookup(parent, name).filter(|t| t.id != id);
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
                    kept.base_content = self.state.synced[&target.id].content_version;
                }
                let content = record.content.expect("files have content");
                Self::replace_content(&mut kept, content, record.attributes);
                kept.fallback.extend(record.fallback.iter().filter(|h| **h != content));
                writes.push(ClientWrite::DropRecord(id));
                return Ok(self.save_record(disk, kept, writes)?);
            }
            writes = self.removal(target.id)?;
        }
        if !record.own_place() {
            record.base_place = self.state.synced[&id].place_version;
        }
        record.moved = record.moved || !record.created || record.inflight.is_some();
        record.parent = parent;
        record.name = name.to_owned();
        Ok(self.save_record(disk, record, writes)?)
    }

    fn removal(&self, id: NodeId) -> OpResult<Vec<ClientWrite>> {
        let view = self.live(id).ok_or(Error::NotFound)?;
        if view.kind == Kind::Folder && !self.children(id).is_empty() {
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
            let children = self.state.record_places.inside(id).map(|c| &self.state.records[&c]);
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
            record.base_content = self.state.synced[&id].content_version;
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

    pub fn remove(&mut self, disk: &mut impl ClientDisk, id: NodeId) -> OpResult<()> {
        let writes = self.removal(id)?;
        Ok(self.commit(disk, writes)?)
    }

    /// Content that `flush` has to sync. Syncing it earlier makes `flush` faster.
    pub fn unsynced_contents(&self) -> Vec<Content> {
        self.state.records.values().filter(|r| r.unsynced).filter_map(|r| r.content).collect()
    }

    /// Makes everything done so far survive a power cut: content first, then
    /// the records that point to it. Only then is old content deleted.
    pub fn flush(&mut self, disk: &mut impl ClientDisk) -> Result<()> {
        if !self.unsynced {
            return Ok(());
        }
        let mut writes = Vec::new();
        let mut contents = Vec::new();
        for record in self.state.records.values().filter(|r| r.unsynced) {
            contents.push(record.content.expect("only content can be unsynced"));
            writes.extend(record.fallback.iter().copied().map(ClientWrite::Trash));
            writes.push(ClientWrite::Record(Record { unsynced: false, fallback: Vec::new(), ..record.clone() }));
        }
        disk.sync_contents(&contents)?;
        self.commit(disk, writes)?;
        disk.sync_db()?;
        self.unsynced = false;

        let trash: Vec<Content> = self.state.trash.iter().copied().collect();
        for hash in &trash {
            if !self.in_use(*hash) {
                disk.delete_content(*hash)?;
            }
        }
        if !trash.is_empty() {
            self.commit(disk, trash.into_iter().map(ClientWrite::DropTrash).collect())?;
            disk.sync_db()?;
            self.unsynced = false;
        }
        Ok(())
    }

    // ---- Talking to the server ----

    /// Tries refused changes again.
    pub fn retry(&mut self, disk: &mut impl ClientDisk) -> Result<()> {
        let writes = self
            .state
            .records
            .values()
            .filter(|r| r.attention.is_some())
            .map(|r| ClientWrite::Record(Record { attention: None, ..r.clone() }))
            .collect();
        self.commit(disk, writes)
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

    /// Everything worth sending now. Safe to call at any time and to lose:
    /// the next call sends again whatever is still unanswered.
    pub fn poll(&mut self, disk: &mut impl ClientDisk) -> Result<Vec<Request>> {
        // Nothing may be sent that a power cut could still undo here.
        self.flush(disk)?;
        let mut requests = vec![Request::Feed { since: self.state.cursor }];
        let mut wanted = BTreeSet::new();
        let mut batch: BTreeMap<NodeId, Action> = BTreeMap::new();
        for r in self.state.records.values().filter(|r| r.attention.is_none()) {
            let action = match &r.inflight {
                Some(change) => change.action.clone(),
                None => match Self::next_action(r) {
                    Some(action) if action.content().is_none() || !self.held.contains(&r.id) => action,
                    _ => continue,
                },
            };
            if let Some(content) = action.content()
                && !matches!(self.uploads.get(&content), Some(Upload::Complete))
            {
                wanted.insert(content);
                continue;
            }
            batch.insert(r.id, action);
        }
        self.hold_back(&mut batch);

        let mut changes = Vec::new();
        let mut writes = Vec::new();
        let mut number = self.state.next_change;
        for (node, action) in self.in_order(batch) {
            let mut record = self.state.records[&node].clone();
            if let Some(change) = &record.inflight {
                changes.push(change.clone());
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
            record.inflight = Some(change.clone());
            changes.push(change);
            writes.push(ClientWrite::Record(record));
        }
        if !writes.is_empty() {
            writes.push(ClientWrite::Counters { next_node: self.state.next_node, next_change: number });
            self.commit(disk, writes)?;
            self.flush(disk)?;
        }
        if !changes.is_empty() {
            requests.push(Request::Commit { changes });
        }
        self.uploads.retain(|h, u| wanted.contains(h) || matches!(u, Upload::Complete));
        // Small files first; many of them fit in the time of one large file.
        let mut wanted: Vec<Content> = wanted.into_iter().collect();
        wanted.sort_by_key(|c| c.size);
        let mut budget = self.limits.upload_per_poll;
        for content in wanted {
            self.upload(disk, content, &mut budget, &mut requests)?;
        }
        Ok(requests)
    }

    /// Holds back changes that depend on something not in this batch.
    /// Changes that depend on each other go together: the server handles a
    /// batch as one unit.
    ///
    /// This includes changes sent before: a crash may have kept only part of the
    /// answer, and not sending again is always safe.
    fn hold_back(&self, batch: &mut BTreeMap<NodeId, Action>) {
        loop {
            let blocked: Vec<NodeId> = batch
                .iter()
                .filter(|(id, action)| match action {
                    Action::Create { parent, name, .. } => {
                        self.parent_missing(*parent, batch) || self.name_taken(**id, *parent, name, batch)
                    }
                    Action::Move { parent, name, .. } => {
                        self.parent_missing(*parent, batch)
                            || self.name_taken(**id, *parent, name, batch)
                            || self.parent_still_inside(**id, *parent, batch)
                    }
                    Action::Delete { .. } => self.still_filled(**id, batch),
                    Action::SetContent { .. } | Action::SetAttributes { .. } => false,
                })
                .map(|(id, _)| *id)
                .collect();
            if blocked.is_empty() {
                return;
            }
            for id in blocked {
                batch.remove(&id);
            }
        }
    }

    fn parent_missing(&self, parent: NodeId, batch: &BTreeMap<NodeId, Action>) -> bool {
        self.state.records.get(&parent).is_some_and(|p| p.created) && !batch.contains_key(&parent)
    }

    /// Folders above a node on the server once this batch is done.
    fn parents_after<'a>(
        &'a self,
        id: NodeId,
        batch: &'a BTreeMap<NodeId, Action>,
    ) -> impl Iterator<Item = NodeId> + 'a {
        let up = move |id: &NodeId| match batch.get(id) {
            _ if *id == ROOT => None,
            Some(Action::Create { parent, .. } | Action::Move { parent, .. }) => Some(*parent),
            _ => self.state.synced.get(id).map(|n| n.parent),
        };
        // Moves made elsewhere can form a loop here until the server decides.
        let limit = self.state.synced.len() + self.state.records.len();
        std::iter::successors(up(&id), up).take(limit)
    }

    /// The new parent lies inside this node and has yet to be moved out.
    fn parent_still_inside(&self, id: NodeId, parent: NodeId, batch: &BTreeMap<NodeId, Action>) -> bool {
        let sent = self.state.records[&id].inflight.is_some();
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
        let sent = self.state.records[&id].inflight.is_some();
        let around = self.state.around_name(parent, name);
        around.iter().filter_map(|at| self.state.records.get(at)).filter(|r| r.id != id).any(|r| {
            let leaving = || {
                if sent {
                    r.sending(|a| matches!(a, Action::Move { .. } | Action::Delete { .. }))
                } else {
                    r.deleted || r.own_place()
                }
            };
            let there =
                self.state.synced.get(&r.id).is_some_and(|n| !n.deleted && n.parent == parent && n.name == name);
            // A change on its way may already have taken the name.
            let arriving = r.sending(|a| match a {
                Action::Create { parent: p, name: n, .. } | Action::Move { parent: p, name: n, .. } => {
                    *p == parent && n == name
                }
                _ => false,
            });
            (arriving && !sent) || (there && leaving() && !leaves(r.id))
        })
    }

    /// A folder can go only when everything we moved or deleted from it goes too.
    fn still_filled(&self, folder: NodeId, batch: &BTreeMap<NodeId, Action>) -> bool {
        let around = self.state.around(folder);
        let sent = self.state.records[&folder].inflight.is_some();
        let mut others = around.iter().filter_map(|at| self.state.records.get(at)).filter(|r| r.id != folder);
        others.any(|r| {
            if sent && !r.sending(|a| matches!(a, Action::Move { .. } | Action::Delete { .. })) {
                // As with names: a change sent before never waits for newer
                // ones. If something was added meanwhile, the folder stays.
                return false;
            }
            let inside = r.parent == folder
                || self.state.synced.get(&r.id).is_some_and(|n| !n.deleted && n.parent == folder)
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
                    Action::Create { .. } => (0, above.take_while(new).count(), *id),
                    Action::Move { .. } | Action::SetContent { .. } | Action::SetAttributes { .. } => {
                        (1, above.count(), *id)
                    }
                    Action::Delete { .. } => (2, usize::MAX - above.count(), *id),
                }
            })
            .collect();
        order.sort_unstable();
        order.into_iter().map(|(_, _, id)| (id, batch.remove(&id).expect("each once"))).collect()
    }

    fn upload(
        &mut self,
        disk: &mut impl ClientDisk,
        content: Content,
        budget: &mut u64,
        requests: &mut Vec<Request>,
    ) -> Result<()> {
        if let Some(Upload::Missing(offsets)) = self.uploads.get(&content) {
            for offset in offsets {
                if *budget == 0 {
                    break;
                }
                let len = content.size.saturating_sub(*offset).min(self.limits.part_size);
                let Some(bytes) = disk.read_content(content, *offset, len)? else {
                    // Something outside this program has damaged it.
                    return self.not_uploaded(disk, content, Refusal::Unreadable);
                };
                *budget = budget.saturating_sub(len.max(1));
                requests.push(Request::Part { content, offset: *offset, bytes });
            }
        }
        self.uploads.insert(content, Upload::Asking);
        requests.push(Request::Offer { content });
        Ok(())
    }

    /// Stops trying until the user asks for it.
    fn not_uploaded(&mut self, disk: &mut impl ClientDisk, content: Content, reason: Refusal) -> Result<()> {
        self.uploads.remove(&content);
        let affected = self.state.records.values().filter(|r| r.uses(content));
        let writes = affected.map(|r| ClientWrite::Record(Record { attention: Some(reason), ..r.clone() })).collect();
        self.commit(disk, writes)
    }

    pub fn handle(&mut self, disk: &mut impl ClientDisk, response: Response) -> Result<()> {
        match response {
            Response::Feed { since, upto, nodes } => {
                if since != self.state.cursor {
                    return Ok(()); // An old answer.
                }
                let mut writes: Vec<ClientWrite> =
                    nodes.into_iter().filter(|n| self.is_news(n)).map(ClientWrite::Synced).collect();
                if upto != since {
                    writes.push(ClientWrite::Cursor(upto));
                }
                self.commit(disk, writes)
            }
            Response::Missing { content, offsets } => {
                if let Some(upload) = self.uploads.get_mut(&content) {
                    *upload = if offsets.is_empty() { Upload::Complete } else { Upload::Missing(offsets) };
                }
                Ok(())
            }
            Response::Denied { content } => self.not_uploaded(disk, content, Refusal::NoAccess),
            Response::Results(results) => {
                for (id, outcome) in results {
                    self.answered(disk, id, outcome)?;
                }
                Ok(())
            }
        }
    }

    fn is_news(&self, node: &Node) -> bool {
        self.state.synced.get(&node.id).is_none_or(|old| node.seq > old.seq)
    }

    fn answered(&mut self, disk: &mut impl ClientDisk, id: ChangeId, outcome: Outcome) -> Result<()> {
        let Some(node) = self.state.sending.get(&id) else {
            return Ok(()); // Answered before.
        };
        let mut record = self.state.records[node].clone();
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
                    if !disk.is_intact(content)? {
                        return self.not_uploaded(disk, content, Refusal::Unreadable);
                    }
                }
                return Ok(());
            }
            Outcome::Refused(reason) => {
                // The change stays as it is, so sending it again is safe.
                record.attention = Some(*reason);
                return self.save_record(disk, record, writes);
            }
            _ => {}
        }

        let change = record.inflight.take().expect("found by its change");
        writes.extend(change.action.content().map(ClientWrite::Trash));
        match outcome {
            Outcome::NeedContent | Outcome::Refused(_) => unreachable!("handled above"),
            Outcome::Done(node) => {
                learn(&mut writes, &node);
                match change.action {
                    Action::Create { .. } => {
                        record.created = false;
                        record.base_content = node.content_version;
                        record.base_place = node.place_version;
                    }
                    Action::SetContent { .. } => record.base_content = node.content_version,
                    Action::SetAttributes { .. } => {}
                    Action::Move { .. } => record.base_place = node.place_version,
                    Action::Delete { .. } => {
                        record.deleted = false;
                        if record.edited {
                            record.base_content = node.content_version;
                        }
                    }
                }
            }
            Outcome::Conflict { original, copy } => {
                learn(&mut writes, &original);
                learn(&mut writes, &copy);
                // Later edits and deletes were meant for our version. But the
                // user may already have seen the copy and worked on it.
                if record.edited {
                    let ours = Record {
                        edited: true,
                        content: record.content,
                        attributes: record.attributes,
                        unsynced: record.unsynced,
                        fallback: std::mem::take(&mut record.fallback),
                        ..Record::of(&copy)
                    };
                    if self.state.records.contains_key(&copy.id) {
                        self.as_new_file(ours, &mut writes);
                    } else {
                        writes.push(ClientWrite::Record(ours));
                    }
                } else if record.deleted && !self.state.synced.contains_key(&copy.id) {
                    writes.push(ClientWrite::Record(Record { deleted: true, ..Record::of(&copy) }));
                } else if record.touched && !self.state.records.contains_key(&copy.id) {
                    let attributes = record.attributes;
                    writes.push(ClientWrite::Record(Record { touched: true, attributes, ..Record::of(&copy) }));
                }
                record.edited = false;
                record.touched = false;
                record.deleted = false;
                record.unsynced = false;
                record.base_content = original.content_version;
            }
            Outcome::Merged(node) => {
                learn(&mut writes, &node);
                self.merge(record, &node, &mut writes);
                return self.commit(disk, writes);
            }
        }
        writes.push(if record.finished() { ClientWrite::DropRecord(record.id) } else { ClientWrite::Record(record) });
        self.commit(disk, writes)
    }

    /// Keeps the content of a record as a new file. It always gets a new ID:
    /// the server may know the old one already.
    fn as_new_file(&self, record: Record, writes: &mut Vec<ClientWrite>) -> NodeId {
        let id = NodeId { device: self.device, number: self.state.next_node };
        writes.push(ClientWrite::Counters { next_node: id.number + 1, next_change: self.state.next_change });
        writes.push(ClientWrite::Record(Record {
            id,
            created: true,
            edited: false,
            touched: false,
            moved: false,
            attention: None,
            ..record
        }));
        id
    }

    /// Our new node already exists on the server as `node`.
    fn merge(&mut self, record: Record, node: &Node, writes: &mut Vec<ClientWrite>) {
        self.merged.insert(record.id, node.id);
        writes.push(ClientWrite::DropRecord(record.id));
        for child in self.state.records.values().filter(|c| c.parent == record.id) {
            writes.push(ClientWrite::Record(Record { parent: node.id, ..child.clone() }));
        }
        let existing = self.state.records.get(&node.id);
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

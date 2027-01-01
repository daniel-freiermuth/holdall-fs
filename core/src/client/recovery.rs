//! Going on with a server that was restored from a backup.
//!
//! The restored server lacks its newest changes, and it uses their numbers a
//! second time. So no number above the last shared change can be compared.
//!
//! The client keeps its old list and sends nothing until it has received the
//! whole list of the restored server beside it. Then a single transaction
//! replaces the old list and turns what the server lacks into pending changes.
//!
//! A device that was added again goes the same way: it can't ask any more what
//! became of the changes it sent with its old number, but the list shows it.

use super::{Client, ClientWrite, Record};
use crate::disk::{ClientDisk, ClientLists, Result};
use crate::protocol::{Action, Content, Id, Kind, Node, NodeId, Position, RECOVERED, ROOT, Seq};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Recovery {
    /// Up to this change, the server has the history we know. `ALL` if only this
    /// device has changed.
    pub shared: Seq,
    /// Like the fields of `ClientState`, for the list that is being received.
    pub cursor: Seq,
    pub reached: Option<Position>,
    pub complete: bool,
}

/// No version is above this one.
const ALL: Seq = Seq::MAX;

impl Recovery {
    pub fn is_server_restored(&self) -> bool {
        self.shared != ALL
    }
}

/// What `finish_recovery` has done.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Recovered {
    /// Nothing yet. First, somebody has to find out whether this content is on
    /// this device, and make it pending content if so.
    Needs(Vec<Content>),
    /// The new IDs of what the server doesn't know any more. It may give the old
    /// ones to other files, so `resolve` can't be asked.
    Done(BTreeMap<NodeId, NodeId>),
}

/// The last change that both histories have in common, or an earlier one. Every
/// start of the server has a random ID, so a start both know is a shared one.
fn last_shared(known: impl Fn(u32) -> Option<Id>, server: &[Position]) -> Seq {
    let Some(at) = server.iter().rposition(|start| known(start.run) == Some(start.run_id)) else { return 0 };
    let next = server.get(at + 1).or_else(|| server.get(at));
    next.map_or(0, |start| start.seq)
}

impl<D: ClientDisk> Client<D> {
    /// The server says that it doesn't know the last change we have heard of.
    /// `runs` are all its starts, in their order.
    pub fn server_restored(&mut self, runs: &[Position]) -> Result<()> {
        let reached = self.state.reached;
        let known = |run| {
            let last = reached.filter(|p| p.run == run).map(|p| p.run_id);
            last.or_else(|| self.state.runs.get(&run).copied())
        };
        let shared = last_shared(known, runs);
        let start = Recovery { shared, cursor: 0, reached: None, complete: false };
        self.commit(vec![ClientWrite::ForgetIncoming, ClientWrite::Recovery(start)])
    }

    /// The server only accepts new files and changes with the number of this
    /// device. If it was added again, some may have its old number.
    pub(super) fn adopt_changes(&mut self) -> Result<()> {
        let foreign = |r: &Record| {
            (r.created && r.id.device != self.device) || r.inflight.as_ref().is_some_and(|c| c.id.device != self.device)
        };
        if self.state.recovery.is_some() || !self.state.records.values().any(|r| foreign(r)) {
            return Ok(());
        }
        // With `reached`, a restored server is still noticed.
        let start = Recovery { shared: ALL, cursor: 0, reached: self.state.reached, complete: false };
        self.commit(vec![ClientWrite::ForgetIncoming, ClientWrite::Recovery(start)])
    }

    pub(super) fn receive_list(&mut self, since: Seq, upto: Seq, complete: bool, nodes: Vec<Node>) -> Result<()> {
        let Some(recovery) = self.state.recovery.clone().filter(|r| r.cursor == since) else { return Ok(()) };
        let mut writes: Vec<ClientWrite> =
            nodes.into_iter().filter(|n| !self.is_unused(n.id)).map(ClientWrite::Incoming).collect();
        let complete = complete || recovery.complete;
        if upto != since || complete != recovery.complete {
            writes.push(ClientWrite::Recovery(Recovery { cursor: upto, complete, ..recovery }));
        }
        self.commit(writes)
    }

    /// Those in the new list with content that is on its way.
    fn conflict_copies(&self) -> BTreeMap<Content, Vec<Node>> {
        let sending = |r: &Record| {
            let Action::SetContent { content, .. } = r.inflight.as_ref()?.action else { return None };
            Some((content, Vec::new()))
        };
        let mut copies: BTreeMap<_, _> = self.state.records.values().filter_map(|r| sending(r)).collect();
        if !copies.is_empty() {
            for copy in self.disk.lists().incoming_copies() {
                if let Some(same) = copy.content.and_then(|c| copies.get_mut(&c)) {
                    same.push(copy);
                }
            }
        }
        copies
    }

    /// Whether `finish_recovery` can be called.
    pub fn can_finish_recovery(&self) -> bool {
        self.state.recovery.as_ref().is_some_and(|r| r.complete)
    }

    /// Replaces the old list and goes on. `found` says for each content whether
    /// it is pending content now. Syncing it before makes this faster.
    pub fn finish_recovery(&mut self, found: &BTreeMap<Content, bool>) -> Result<Recovered> {
        let Some(recovery) = self.state.recovery.clone().filter(|r| r.complete) else {
            return Ok(Recovered::Done(BTreeMap::new()));
        };
        let differences = self.disk.lists().differences();
        let mut plan = Plan {
            client: self,
            shared: recovery.shared,
            found,
            needed: BTreeSet::new(),
            records: self.state.records.iter().map(|(id, r)| (*id, Record::clone(r))).collect(),
            ids: BTreeMap::new(),
            next_node: self.state.next_node,
            missing: Vec::new(),
            copies: self.conflict_copies(),
        };
        plan.make(&differences);
        let Plan { needed, records, ids, next_node, missing, .. } = plan;
        if !needed.is_empty() {
            return Ok(Recovered::Needs(needed.into_iter().collect()));
        }

        let mut writes = Vec::new();
        for (old, new) in differences {
            writes.extend(match (old, new) {
                (_, Some(node)) => Some(ClientWrite::Synced(node)),
                (Some(node), None) => Some(ClientWrite::Forget(node.id)),
                (None, None) => None,
            });
        }
        let dropped = self.state.records.keys().filter(|id| !records.contains_key(id));
        writes.extend(dropped.map(|id| ClientWrite::DropRecord(*id)));
        let used: BTreeSet<Content> = records.values().flat_map(Record::contents).collect();
        let before: BTreeSet<Content> = self.state.records.values().flat_map(|r| r.contents()).collect();
        writes.extend(before.difference(&used).copied().map(ClientWrite::Trash));
        let changed = records.into_iter().filter(|(id, r)| self.state.records.get(id).is_none_or(|old| **old != *r));
        writes.extend(changed.map(|(_, r)| ClientWrite::Record(r)));
        writes.push(ClientWrite::Counters { next_node, next_change: self.state.next_change });
        writes.push(ClientWrite::Cursor(recovery.cursor));
        writes.push(ClientWrite::Listed);
        if let Some(position) = recovery.reached {
            writes.extend([ClientWrite::Reached(position), ClientWrite::Run(position)]);
        }
        writes.extend([ClientWrite::ForgetIncoming, ClientWrite::EndRecovery]);
        if !missing.is_empty() {
            self.disk.note_missing(&missing)?;
        }
        // Without the old list, nothing else remembers these files.
        let restored: Vec<Content> = used.into_iter().filter(|c| found.get(c) == Some(&true)).collect();
        self.disk.sync_contents(&restored)?;
        self.commit(writes)?;
        for to in self.merged.values_mut() {
            *to = ids.get(to).copied().unwrap_or(*to);
        }
        self.merged.extend(ids.iter().map(|(old, new)| (*old, *new)));
        // Whatever exists is itself. After several restores, these could
        // otherwise point at each other.
        let mut merged = std::mem::take(&mut self.merged);
        merged.retain(|id, _| !self.state.records.contains_key(id) && self.synced(*id).is_none());
        self.merged = merged;
        self.histories += 1;
        self.uploads.clear();
        self.loaded.clear();
        self.loading.clear();
        self.names.clear();
        Ok(Recovered::Done(ids))
    }
}

struct Plan<'a, D> {
    client: &'a Client<D>,
    shared: Seq,
    found: &'a BTreeMap<Content, bool>,
    needed: BTreeSet<Content>,
    /// What will be pending.
    records: BTreeMap<NodeId, Record>,
    /// New IDs of what the server doesn't know any more.
    ids: BTreeMap<NodeId, NodeId>,
    next_node: u32,
    /// Files that are neither on the server nor here.
    missing: Vec<(String, Content)>,
    /// Conflict copies on the server that may be ours.
    copies: BTreeMap<Content, Vec<Node>>,
}

impl<D: ClientDisk> Plan<'_, D> {
    fn make(&mut self, differences: &[(Option<Node>, Option<Node>)]) {
        let changed: BTreeSet<NodeId> = differences.iter().filter_map(|(old, _)| old.as_ref()).map(|n| n.id).collect();
        let pending: Vec<NodeId> = self.records.keys().copied().collect();
        for id in &pending {
            let Some(mut record) = self.records.remove(id) else { continue };
            if let Some((original, copy)) = self.became_a_copy(&record) {
                record.inflight = None;
                record.attention = None;
                let later = record.conflicted(&original, &copy, self.client.synced(copy.id).is_some());
                match later {
                    // The user has already worked on the copy.
                    Some(later) if self.client.state.records.contains_key(&copy.id) => {
                        if later.edited {
                            self.create(later);
                        }
                    }
                    Some(later) => _ = self.records.insert(copy.id, later),
                    None => {}
                }
                self.records.insert(*id, record);
                continue;
            }
            let Some(record) = self.unsend(record) else { continue };
            let sent = self.client.state.records.get(id).is_some_and(|r| r.inflight.is_some());
            // This device may have been added again, with another number.
            let foreign = id.device != self.client.device;
            let taken = self.client.disk.lists().incoming(*id).is_some_and(|n| n.kind != record.kind);
            if record.created && (foreign || taken || (sent && record.inflight.is_none())) {
                // The server may know the old ID, as something it has merged.
                let new = self.create(record);
                self.ids.insert(*id, new);
            } else {
                self.records.insert(*id, record);
            }
        }
        let pending: BTreeSet<NodeId> = pending.into_iter().chain(self.records.keys().copied()).collect();
        for id in changed.into_iter().chain(pending).collect::<BTreeSet<_>>() {
            // The list may already have what we have just created, if only the
            // answer is missing. Then our record knows more.
            let record = self.client.state.records.get(&id).map(|r| &**r).or_else(|| self.records.get(&id));
            if record.is_some_and(|r| r.created) {
                if let Some(mut record) = self.records.remove(&id) {
                    record.parent = self.place_of(&record);
                    self.records.insert(id, record);
                }
                continue;
            }
            let Some(old) = self.client.synced(id) else { continue };
            match self.restored(id) {
                Some(new) => self.changed(&old, &new),
                None if old.kind == Kind::File => self.lost_file(&old),
                None => {
                    let deleted = self.records.get(&id).map_or(old.deleted, |r| r.deleted);
                    if deleted {
                        self.records.remove(&id);
                    } else {
                        self.place(id);
                    }
                }
            }
        }
        // Deleting a folder waits for everything we have pending in it, which
        // in turn waits for the folder. So one that is still needed stays.
        let filled: BTreeSet<NodeId> =
            self.records.values().filter(|r| !r.deleted && (r.created || r.moved)).map(|r| r.parent).collect();
        self.records.retain(|id, r| {
            r.deleted &= !filled.contains(id);
            !r.finished()
        });
    }

    fn is_lost(&self, version: Seq) -> bool {
        version > self.shared
    }

    /// The same node on the restored server.
    ///
    /// What was made after the backup may be something else now. The server picks
    /// the IDs of conflict copies a second time, and gives the numbers of devices
    /// that it doesn't remember to new ones, which then use the same IDs.
    fn restored(&self, id: NodeId) -> Option<Node> {
        let new = self.client.disk.lists().incoming(id)?;
        let Some(old) = self.client.synced(id) else { return Some(new) };
        let shared = |n: &Node| !self.is_lost(n.content_version.min(n.place_version));
        let existed = shared(&old) || shared(&new);
        let same_place = (old.parent, &old.name) == (new.parent, &new.name);
        let same_content = old.content.is_some() && old.content == new.content;
        let same = old.kind == new.kind && (existed || (id.device != 0 && (same_place || same_content)));
        same.then_some(new)
    }

    fn is_on_server(&self, id: NodeId) -> bool {
        id == ROOT || self.restored(id).is_some()
    }

    /// Whether this content is here. The first time, nobody knows yet.
    fn has(&mut self, content: Content) -> bool {
        self.found.get(&content).copied().unwrap_or_else(|| {
            self.needed.insert(content);
            true
        })
    }

    /// The file and the conflict copy that the server has made of our version, if
    /// only the answer is missing. Sent again, it would become a second copy.
    fn became_a_copy(&mut self, record: &Record) -> Option<(Node, Node)> {
        let change = record.inflight.as_ref()?;
        let Action::SetContent { base, content, .. } = change.action else { return None };
        let original = self.restored(record.id)?;
        // Then there was no conflict, so an equal copy is an older one.
        if original.content_version == base || original.content == Some(content) {
            return None;
        }
        let by_us = format!(", device {})", change.id.device);
        let ours = self.copies.get(&content)?.iter().position(|copy| {
            let newer = base == RECOVERED || copy.content_version > base;
            // Whoever has moved it may also have changed its name.
            let moved = copy.place_version != copy.content_version;
            newer && !self.is_lost(copy.content_version) && (moved || copy.name.contains(&by_us))
        })?;
        Some((original, self.copies.get_mut(&content)?.swap_remove(ours)))
    }

    fn arrived(&self, record: &Record) -> Option<Node> {
        self.client.disk.lists().incoming(record.id).filter(|n| n.kind == record.kind)
    }

    /// Takes back changes on their way: what they were based on is uncertain.
    /// If one of them was done before the backup, the list shows it.
    fn unsend(&self, mut record: Record) -> Option<Record> {
        record.attention = None;
        let Some(change) = &record.inflight else { return Some(record) };
        if let Action::Create { content, .. } = change.action
            && record.id.device != self.client.device
            && let Some(node) = self.arrived(&record)
            && !self.is_lost(node.content_version.min(node.place_version))
        {
            // It has arrived. Whatever others did since then hasn't been seen
            // here, so nothing may replace it. Equal versions alone don't prove
            // that it is new: a deleted file that comes back has them as well.
            let same_content = node.content == content;
            let same_place = same_content && node.place_version == node.content_version;
            record.base_content = if same_content { node.content_version } else { 0 };
            record.base_place = if same_place { node.place_version } else { 0 };
            record.created = false;
            record.inflight = None;
            return Some(record);
        }
        match change.action {
            // It was done before the backup, so its answer is stored as well.
            Action::Create { .. } if record.id.device == self.client.device && self.arrived(&record).is_some() => {
                return Some(record);
            }
            Action::Create { .. } if record.deleted => return None,
            Action::Create { .. } => {
                record.edited = false;
                record.touched = false;
                record.moved = false;
            }
            Action::SetContent { .. } => {
                record.edited = !record.deleted;
                record.touched = false;
            }
            Action::SetAttributes { .. } => record.touched = !record.edited && !record.deleted,
            Action::Move { .. } => record.moved = !record.deleted,
            Action::Delete { .. } => record.deleted = !record.edited,
        }
        // The newest version may not have reached the disk yet.
        let older = change.action.content().filter(|c| record.unsynced && record.content != Some(*c));
        record.fallback.splice(0..0, older);
        record.inflight = None;
        Some(record)
    }

    fn create(&mut self, record: Record) -> NodeId {
        let id = NodeId { device: self.client.device, number: self.next_node };
        self.next_node += 1;
        self.records.insert(id, record.renewed(id));
        id
    }

    /// The same thing if another device has brought it back already. What we
    /// know ourselves is something else, e.g. what had this name before.
    fn existing(&self, parent: NodeId, name: &str, kind: Kind, content: Option<Content>) -> Option<NodeId> {
        if !self.is_on_server(parent) {
            return None;
        }
        let there = self.client.disk.lists().incoming_named(parent, name).into_iter();
        let unknown = |n: &Node| self.client.synced(n.id).is_none() || self.restored(n.id).is_none();
        there.filter(|n| !n.deleted && unknown(n)).find(|n| (n.kind, n.content) == (kind, content)).map(|n| n.id)
    }

    /// The folder to use for something that was in this one. If the server
    /// doesn't have it, it is created again, with all folders above it.
    fn place(&mut self, folder: NodeId) -> NodeId {
        if self.is_on_server(folder) || self.records.get(&folder).is_some_and(|r| r.created) {
            return folder;
        }
        if let Some(id) = self.ids.get(&folder) {
            return *id;
        }
        let Some(old) = self.client.synced(folder).filter(|n| n.kind == Kind::Folder) else { return ROOT };
        // Half-received moves can form a loop, which ends here.
        self.ids.insert(folder, ROOT);
        let record = self.records.remove(&folder).unwrap_or_else(|| Record::of(&old));
        // Moves on several devices can put folders into each other. The server
        // lets one stay where it was, but these would wait for each other forever.
        let moved = record.moved && !self.client.inside(record.parent, folder);
        let (parent, name) = if moved { (record.parent, record.name.clone()) } else { (old.parent, old.name) };
        let parent = self.place(parent);
        let id = self
            .existing(parent, &name, Kind::Folder, None)
            .unwrap_or_else(|| self.create(Record { parent, name, ..record }));
        self.ids.insert(folder, id);
        id
    }

    /// What is deleted doesn't need its folder any more.
    fn place_of(&mut self, record: &Record) -> NodeId {
        match record.deleted {
            true if self.is_on_server(record.parent) => record.parent,
            true => ROOT,
            false => self.place(record.parent),
        }
    }

    fn note_missing(&mut self, node: &Node) {
        let Some(content) = node.content else { return };
        let mut names = vec![node.name.clone()];
        let mut at = node.parent;
        while let Some(folder) = self.client.synced(at).filter(|_| names.len() < 64) {
            names.push(folder.name);
            at = folder.parent;
        }
        names.reverse();
        self.missing.push((names.join("/"), content));
    }

    /// A version made by someone else that the server lacks. It is kept beside
    /// ours.
    fn keep_beside(&mut self, old: &Node) {
        let Some(content) = old.content else { return };
        if self.has(content) {
            let parent = self.place(old.parent);
            self.create(Record { parent, unsynced: true, ..Record::of(old) });
        } else {
            self.note_missing(old);
        }
    }

    /// Whether our edit or delete replaces something it wasn't based on, and
    /// that the server lacks.
    fn hides_other_version(&self, record: &Record, old: &Node) -> bool {
        // We may have made it ourselves, and only the answer is missing.
        let sent = self.client.state.records.get(&old.id).and_then(|r| r.inflight.as_ref()?.action.content());
        !old.deleted
            && sent != old.content
            && record.base_content != old.content_version
            && record.content != old.content
            && self.is_lost(old.content_version)
    }

    fn lost_file(&mut self, old: &Node) {
        let record = self.records.remove(&old.id).unwrap_or_else(|| Record::of(old));
        let edited = record.edited;
        // The server wouldn't have deleted a version that nobody here has seen.
        if (edited || record.deleted) && self.hides_other_version(&record, old) {
            self.keep_beside(old);
        }
        if record.deleted || (old.deleted && !edited) {
            return;
        }
        let (parent, name) =
            if record.moved { (record.parent, record.name.clone()) } else { (old.parent, old.name.clone()) };
        let parent = self.place(parent);
        let new = if edited {
            Record { parent, name, ..record }
        } else {
            let attributes = if record.touched { record.attributes } else { old.attributes };
            if let Some(id) = self.existing(parent, &name, Kind::File, old.content) {
                // Another device was faster.
                self.ids.insert(old.id, id);
                return;
            }
            if !old.content.is_some_and(|c| self.has(c)) {
                self.note_missing(old);
                return;
            }
            Record { parent, name, content: old.content, attributes, unsynced: true, ..record }
        };
        let id = self.create(new);
        self.ids.insert(old.id, id);
    }

    /// The version a change is based on, in the numbers of the restored server.
    /// 0 means that both sides have changed, so nothing may be replaced.
    fn base(&self, base: Seq, old: Seq, new: Seq, same: bool) -> Seq {
        if base == RECOVERED || !self.is_lost(base) {
            base
        } else if !self.is_lost(new) || (same && base == old) {
            new
        } else {
            0
        }
    }

    /// The server knows this node, but perhaps not its last changes.
    fn changed(&mut self, old: &Node, new: &Node) {
        let mut record = self.records.remove(&old.id).unwrap_or_else(|| Record::of(new));
        let untouched = record.finished();
        let new_is_shared = !self.is_lost(new.seq);

        // Done before the backup, only the answer never came.
        let sent = self.client.state.records.get(&old.id).and_then(|r| Some(&r.inflight.as_ref()?.action));
        let content_arrived = sent.and_then(Action::content).is_some_and(|c| new.content == Some(c));
        let move_arrived = matches!(
            sent,
            Some(Action::Move { parent, name, .. }) if (*parent, name) == (new.parent, &new.name)
        );

        let same_content = old.content == new.content;
        if record.edited || record.deleted {
            if self.hides_other_version(&record, old) && !same_content {
                self.keep_beside(old);
            }
            record.base_content = if content_arrived {
                new.content_version
            } else {
                self.base(record.base_content, old.content_version, new.content_version, same_content)
            };
        } else if !old.deleted
            && self.is_lost(old.content_version)
            && (!same_content || (new.deleted && new_is_shared))
            && let Some(content) = old.content
        {
            if self.has(content) {
                record.attributes = if record.touched { record.attributes } else { old.attributes };
                record.content = Some(content);
                record.touched = false;
                record.edited = true;
                record.unsynced = true;
                let shared = !self.is_lost(new.content_version);
                record.base_content = if shared { new.content_version } else { RECOVERED };
            } else {
                self.note_missing(old);
            }
        } else if record.touched {
            record.base_content =
                self.base(record.base_content, old.content_version, new.content_version, same_content);
        } else if !old.deleted
            && old.content_version == new.content_version
            && old.attributes != new.attributes
            && self.is_lost(old.seq)
            && new_is_shared
        {
            record.attributes = old.attributes;
            record.touched = true;
            record.base_content = new.content_version;
        }

        let same_place = (old.parent, &old.name) == (new.parent, &new.name);
        if record.moved {
            record.base_place = if move_arrived {
                new.place_version
            } else {
                self.base(record.base_place, old.place_version, new.place_version, same_place)
            };
            record.parent = self.place_of(&record);
        } else if !same_place
            && ![record.deleted, old.deleted, new.deleted].contains(&true)
            && self.is_lost(old.place_version)
            && !self.is_lost(new.place_version)
        {
            record.parent = self.place(old.parent);
            record.name.clone_from(&old.name);
            record.moved = true;
            record.base_place = new.place_version;
        } else {
            record.parent = new.parent;
            record.name.clone_from(&new.name);
        }

        if untouched && old.deleted && !new.deleted && self.is_lost(old.seq) && new_is_shared {
            record.deleted = true;
            record.base_content = new.content_version;
        }
        if !record.finished() {
            self.records.insert(old.id, record);
        }
    }
}

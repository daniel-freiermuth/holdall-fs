//! Ordering, checking and recording changes on the server.
//!
//! Content is made durable first; one database transaction then makes the
//! change valid. Nothing is answered before that transaction is durable.

use crate::disk::{Disk, Result};
use crate::protocol::*;
use std::collections::{BTreeMap, BTreeSet};

#[derive(Debug, Clone, Copy)]
pub struct Limits {
    pub part_size: u64,
    pub feed_nodes: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Self { part_size: 256 * 1024, feed_nodes: 10_000 }
    }
}

/// The server's database. Held in memory here; the real server will read it
/// from SQLite with indexes on parent+name and seq.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServerState {
    pub seq: Seq,
    pub next_node: u32,
    pub nodes: BTreeMap<NodeId, Node>,
    /// Content that is completely and durably stored.
    pub contents: BTreeSet<Hash>,
    /// Every content a file ever had.
    pub versions: BTreeSet<(NodeId, Seq, Hash)>,
    pub applied: BTreeMap<ChangeId, Outcome>,
    /// New nodes that turned out to exist already. Clients may still use the
    /// ID they picked until they learn about it.
    pub merged: BTreeMap<NodeId, NodeId>,
}

impl Default for ServerState {
    fn default() -> Self {
        let root = Node {
            id: ROOT,
            parent: ROOT,
            name: String::new(),
            kind: Kind::Folder,
            content: None,
            deleted: false,
            content_version: 0,
            place_version: 0,
            seq: 0,
        };
        Self {
            seq: 0,
            next_node: 1,
            nodes: BTreeMap::from([(ROOT, root)]),
            contents: BTreeSet::new(),
            versions: BTreeSet::new(),
            applied: BTreeMap::new(),
            merged: BTreeMap::new(),
        }
    }
}

#[derive(Debug, Clone)]
pub enum ServerWrite {
    Counters { seq: Seq, next_node: u32 },
    Node(Node),
    Content(Hash),
    Version(NodeId, Seq, Hash),
    Applied(ChangeId, Outcome),
    Merged(NodeId, NodeId),
}

impl ServerState {
    pub fn apply(&mut self, write: &ServerWrite) {
        match write {
            ServerWrite::Counters { seq, next_node } => {
                self.seq = *seq;
                self.next_node = *next_node;
            }
            ServerWrite::Node(n) => {
                self.nodes.insert(n.id, n.clone());
            }
            ServerWrite::Content(h) => {
                self.contents.insert(*h);
            }
            ServerWrite::Version(n, s, h) => {
                self.versions.insert((*n, *s, *h));
            }
            ServerWrite::Applied(id, o) => {
                self.applied.insert(*id, o.clone());
            }
            ServerWrite::Merged(from, to) => {
                self.merged.insert(*from, *to);
            }
        }
    }
}

struct Staged {
    size: u64,
    parts: BTreeMap<u64, Vec<u8>>,
}

pub struct Server {
    state: ServerState,
    limits: Limits,
    /// Uploads in progress. Losing them only costs time.
    staged: BTreeMap<Hash, Staged>,
}

impl Server {
    pub fn start<D>(disk: &mut D, limits: Limits) -> Result<Self>
    where
        D: Disk<State = ServerState, Write = ServerWrite>,
    {
        let state = disk.load()?;
        // The loaded state may still be waiting to reach the disk.
        disk.sync_db()?;
        Ok(Self { state, limits, staged: BTreeMap::new() })
    }

    pub fn state(&self) -> &ServerState {
        &self.state
    }

    /// Handles one request of an authenticated device.
    pub fn handle<D>(
        &mut self,
        disk: &mut D,
        may_write: bool,
        device: u32,
        request: Request,
    ) -> Result<Option<Response>>
    where
        D: Disk<State = ServerState, Write = ServerWrite>,
    {
        Ok(match request {
            Request::Feed { since } => Some(self.feed(since)),
            Request::Offer { content, size } => {
                Some(Response::Missing { content, offsets: self.missing(content, size) })
            }
            Request::Part { content, size, offset, bytes } => {
                self.receive(content, size, offset, bytes);
                None
            }
            Request::Commit { changes } => Some(Response::Results(self.commit(disk, may_write, device, changes)?)),
        })
    }

    fn feed(&self, since: Seq) -> Response {
        let mut nodes: Vec<&Node> = self.state.nodes.values().filter(|n| n.seq > since).collect();
        nodes.sort_by_key(|n| n.seq);
        let complete = nodes.len() <= self.limits.feed_nodes;
        nodes.truncate(self.limits.feed_nodes);
        let upto = if complete { self.state.seq } else { nodes.last().map_or(since, |n| n.seq) };
        Response::Feed { since, upto, nodes: nodes.into_iter().cloned().collect() }
    }

    fn offsets(&self, size: u64) -> impl Iterator<Item = u64> + use<> {
        // Empty content still needs one (empty) part, so that it is offered.
        (0..size.max(1)).step_by(self.limits.part_size as usize)
    }

    fn missing(&self, content: Hash, size: u64) -> Vec<u64> {
        if self.state.contents.contains(&content) {
            return Vec::new();
        }
        let staged = self.staged.get(&content).filter(|s| s.size == size);
        self.offsets(size).filter(|o| staged.is_none_or(|s| !s.parts.contains_key(o))).collect()
    }

    fn receive(&mut self, content: Hash, size: u64, offset: u64, bytes: Vec<u8>) {
        let part = self.limits.part_size;
        let expected = size.saturating_sub(offset).min(part);
        let in_range = offset == 0 || offset < size;
        if self.state.contents.contains(&content)
            || !in_range
            || !offset.is_multiple_of(part)
            || bytes.len() as u64 != expected
        {
            return;
        }
        let staged = self.staged.entry(content).or_insert_with(|| Staged { size, parts: BTreeMap::new() });
        if staged.size == size {
            staged.parts.insert(offset, bytes);
        }
    }

    /// Checks a complete upload and makes it durable.
    fn store<D>(&mut self, disk: &mut D, content: Hash) -> Result<bool>
    where
        D: Disk<State = ServerState, Write = ServerWrite>,
    {
        let Some(size) = self.staged.get(&content).map(|s| s.size) else {
            return Ok(false);
        };
        if !self.missing(content, size).is_empty() {
            return Ok(false);
        }
        let staged = self.staged.remove(&content).expect("checked above");
        let bytes: Vec<u8> = staged.parts.into_values().flatten().collect();
        if Hash::of(&bytes) != content {
            return Ok(false);
        }
        disk.put_content(content, &bytes)?;
        disk.sync_content(content)?;
        Ok(true)
    }

    fn commit<D>(
        &mut self,
        disk: &mut D,
        may_write: bool,
        device: u32,
        changes: Vec<Change>,
    ) -> Result<Vec<(ChangeId, Outcome)>>
    where
        D: Disk<State = ServerState, Write = ServerWrite>,
    {
        let mut results = Vec::with_capacity(changes.len());
        let mut runnable = Vec::new();
        let mut stored = BTreeSet::new();
        for change in changes {
            // A repeated change gets the old answer, even if access has ended.
            if let Some(outcome) = self.state.applied.get(&change.id) {
                results.push((change.id, outcome.clone()));
                continue;
            }
            if !may_write || change.id.device != device {
                results.push((change.id, Outcome::Refused(Refusal::NoAccess)));
                continue;
            }
            if let Some(content) = change.action.content()
                && !self.state.contents.contains(&content)
                && !stored.contains(&content)
            {
                if !self.store(disk, content)? {
                    results.push((change.id, Outcome::NeedContent));
                    continue;
                }
                stored.insert(content);
            }
            runnable.push(change);
        }
        if runnable.is_empty() {
            return Ok(results);
        }

        let mut tx = Tx::new(&self.state, device);
        let done = tx.run(runnable);
        let mut writes: Vec<ServerWrite> = stored.into_iter().map(ServerWrite::Content).collect();
        writes.extend(tx.finish());
        for (id, outcome) in done {
            if !matches!(outcome, Outcome::Refused(_)) {
                writes.push(ServerWrite::Applied(id, outcome.clone()));
            }
            results.push((id, outcome));
        }
        disk.commit(&writes)?;
        disk.sync_db()?;
        for write in &writes {
            self.state.apply(write);
        }
        Ok(results)
    }
}

/// One transaction: reads fall through to the state, writes stay here.
struct Tx<'a> {
    state: &'a ServerState,
    device: u32,
    seq: Seq,
    next_node: u32,
    nodes: BTreeMap<NodeId, Node>,
    versions: Vec<(NodeId, Seq, Hash)>,
    merged: BTreeMap<NodeId, NodeId>,
    /// Nodes this batch is about to move or delete. Their old names are free,
    /// which makes swapping two names work.
    leaving: BTreeSet<NodeId>,
}

impl<'a> Tx<'a> {
    fn new(state: &'a ServerState, device: u32) -> Self {
        Self {
            state,
            device,
            seq: state.seq,
            next_node: state.next_node,
            nodes: BTreeMap::new(),
            versions: Vec::new(),
            merged: BTreeMap::new(),
            leaving: BTreeSet::new(),
        }
    }

    fn finish(self) -> Vec<ServerWrite> {
        let mut writes = vec![ServerWrite::Counters { seq: self.seq, next_node: self.next_node }];
        writes.extend(self.nodes.into_values().map(ServerWrite::Node));
        writes.extend(self.versions.into_iter().map(|(n, s, h)| ServerWrite::Version(n, s, h)));
        writes.extend(self.merged.into_iter().map(|(from, to)| ServerWrite::Merged(from, to)));
        writes
    }

    fn resolve(&self, id: NodeId) -> NodeId {
        self.merged.get(&id).or_else(|| self.state.merged.get(&id)).copied().unwrap_or(id)
    }

    fn get(&self, id: NodeId) -> Option<&Node> {
        self.nodes.get(&id).or_else(|| self.state.nodes.get(&id))
    }

    fn put(&mut self, mut node: Node) -> Node {
        node.seq = self.seq;
        self.nodes.insert(node.id, node.clone());
        node
    }

    fn next_seq(&mut self) -> Seq {
        self.seq += 1;
        self.seq
    }

    fn live(&self) -> impl Iterator<Item = &Node> {
        let old = self.state.nodes.values().filter(|n| !self.nodes.contains_key(&n.id));
        self.nodes.values().chain(old).filter(|n| !n.deleted && n.id != ROOT)
    }

    fn occupant(&self, parent: NodeId, name: &str, except: NodeId) -> Option<&Node> {
        self.live().find(|n| n.parent == parent && n.name == name && n.id != except && !self.leaving.contains(&n.id))
    }

    fn free_name(&self, parent: NodeId, name: &str, id: NodeId) -> String {
        if self.occupant(parent, name, id).is_none() {
            return name.to_owned();
        }
        let (stem, ext) = match name.rfind('.') {
            Some(dot) if dot > 0 => name.split_at(dot),
            _ => (name, ""),
        };
        (1..)
            .map(|n| match n {
                1 => format!("{stem} (conflict, device {}){ext}", self.device),
                n => format!("{stem} (conflict {n}, device {}){ext}", self.device),
            })
            .find(|candidate| self.occupant(parent, candidate, id).is_none())
            .expect("there is always a free number")
    }

    fn run(&mut self, changes: Vec<Change>) -> Vec<(ChangeId, Outcome)> {
        for change in &changes {
            let leaves = self.get(change.node).is_some_and(|n| match change.action {
                Action::Move { base, .. } => !n.deleted && n.place_version == base,
                Action::Delete { .. } => !n.deleted,
                _ => false,
            });
            if leaves {
                self.leaving.insert(change.node);
            }
        }
        changes.into_iter().map(|c| (c.id, self.one(c))).collect()
    }

    fn one(&mut self, change: Change) -> Outcome {
        match change.action {
            Action::Create { parent, name, kind, content } => self.create(change.node, parent, name, kind, content),
            Action::SetContent { base, content } => self.set_content(change.node, base, content),
            Action::Move { base, parent, name } => self.move_to(change.node, base, parent, name),
            Action::Delete { base } => self.delete(change.node, base),
        }
    }

    /// Something still needs this folder, so deleting it (and its parents) is undone.
    fn revive(&mut self, folder: NodeId) {
        let mut at = folder;
        while let Some(node) = self.get(at).filter(|n| n.deleted).cloned() {
            let version = self.next_seq();
            let name = self.free_name(node.parent, &node.name, node.id);
            at = node.parent;
            self.put(Node { deleted: false, name, place_version: version, ..node });
        }
    }

    fn create(&mut self, id: NodeId, parent: NodeId, name: String, kind: Kind, content: Option<Hash>) -> Outcome {
        let parent = self.resolve(parent);
        if self.get(parent).is_none_or(|p| p.kind != Kind::Folder) || self.get(id).is_some() {
            return Outcome::Refused(Refusal::UnknownNode);
        }
        self.revive(parent);
        if let Some(existing) = self.occupant(parent, &name, id)
            && existing.kind == kind
            && existing.content == content
        {
            let existing = existing.clone();
            self.merged.insert(id, existing.id);
            return Outcome::Merged(existing);
        }
        let name = self.free_name(parent, &name, id);
        let version = self.next_seq();
        if let Some(content) = content {
            self.versions.push((id, version, content));
        }
        Outcome::Done(self.put(Node {
            id,
            parent,
            name,
            kind,
            content,
            deleted: false,
            content_version: version,
            place_version: version,
            seq: version,
        }))
    }

    fn set_content(&mut self, id: NodeId, base: Seq, content: Hash) -> Outcome {
        let Some(node) = self.get(id).filter(|n| n.kind == Kind::File).cloned() else {
            return Outcome::Refused(Refusal::UnknownNode);
        };
        if node.content == Some(content) && !node.deleted {
            return Outcome::Done(node);
        }
        if node.content_version != base && !node.deleted {
            let copy = NodeId { device: 0, number: self.next_node };
            self.next_node += 1;
            let name = self.free_name(node.parent, &node.name, copy);
            let version = self.next_seq();
            self.versions.push((copy, version, content));
            let copy = self.put(Node {
                id: copy,
                name,
                content: Some(content),
                content_version: version,
                place_version: version,
                ..node.clone()
            });
            return Outcome::Conflict { original: node, copy };
        }
        // An edit wins over a delete.
        self.revive(node.parent);
        let version = self.next_seq();
        self.versions.push((id, version, content));
        let name = if node.deleted { self.free_name(node.parent, &node.name, id) } else { node.name.clone() };
        let place_version = if node.deleted { version } else { node.place_version };
        Outcome::Done(self.put(Node {
            name,
            content: Some(content),
            deleted: false,
            content_version: version,
            place_version,
            ..node
        }))
    }

    fn inside(&self, id: NodeId, folder: NodeId) -> bool {
        let mut at = id;
        loop {
            if at == folder {
                return true;
            }
            if at == ROOT {
                return false;
            }
            at = self.get(at).map_or(ROOT, |n| n.parent);
        }
    }

    fn move_to(&mut self, id: NodeId, base: Seq, parent: NodeId, name: String) -> Outcome {
        let parent = self.resolve(parent);
        let Some(node) = self.get(id).cloned() else {
            return Outcome::Refused(Refusal::UnknownNode);
        };
        if self.get(parent).is_none_or(|p| p.kind != Kind::Folder) {
            return Outcome::Refused(Refusal::UnknownNode);
        }
        self.leaving.remove(&id);
        if node.deleted || node.place_version != base {
            return Outcome::Done(node); // Someone else moved or deleted it first.
        }
        // Two moves elsewhere can turn a valid move into a loop; then it stays.
        let (parent, name) = if self.inside(parent, id) { (node.parent, node.name.clone()) } else { (parent, name) };
        self.revive(parent);
        let name = self.free_name(parent, &name, id);
        let version = self.next_seq();
        Outcome::Done(self.put(Node { parent, name, place_version: version, ..node }))
    }

    fn delete(&mut self, id: NodeId, base: Seq) -> Outcome {
        let Some(node) = self.get(id).filter(|n| n.id != ROOT).cloned() else {
            return Outcome::Refused(Refusal::UnknownNode);
        };
        let still_needed = match node.kind {
            Kind::File => node.content_version != base,
            Kind::Folder => self.live().any(|n| n.parent == id),
        };
        self.leaving.remove(&id);
        if node.deleted {
            return Outcome::Done(node);
        }
        if still_needed {
            // It stays, but this batch may have given its name away.
            let name = self.free_name(node.parent, &node.name, id);
            if name == node.name {
                return Outcome::Done(node);
            }
            let version = self.next_seq();
            return Outcome::Done(self.put(Node { name, place_version: version, ..node }));
        }
        self.next_seq();
        Outcome::Done(self.put(Node { deleted: true, ..node }))
    }
}

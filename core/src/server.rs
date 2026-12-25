//! Ordering, checking and recording changes on the server.
//!
//! Content is made durable first; one database transaction then makes the
//! change valid. Nothing is answered before that transaction is durable.

use crate::disk::{Result, ServerDisk};
use crate::places::Places;
use crate::protocol::*;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

/// Enough for a client to go on; it asks again for the rest.
const MAX_OFFSETS: usize = 1_000;
const MAX_NAME: usize = 255;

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
    pub contents: BTreeSet<Content>,
    /// Every content a file ever had.
    pub versions: BTreeSet<(NodeId, Seq, Content)>,
    pub applied: BTreeMap<ChangeId, Outcome>,
    /// New nodes that turned out to exist already. Clients may still use the
    /// ID they picked until they learn about it.
    pub merged: BTreeMap<NodeId, NodeId>,
    /// The data folder each device was first used with.
    pub installations: BTreeMap<u32, Id>,
    /// Where the nodes are that are not deleted.
    places: Places,
}

impl Default for ServerState {
    fn default() -> Self {
        let root = Node {
            id: ROOT,
            parent: ROOT,
            name: String::new(),
            kind: Kind::Folder,
            content: None,
            attributes: Attributes::default(),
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
            installations: BTreeMap::new(),
            places: Places::default(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum ServerWrite {
    Counters { seq: Seq, next_node: u32 },
    Node(Node),
    Content(Content),
    Version(NodeId, Seq, Content),
    Applied(ChangeId, Outcome),
    Merged(NodeId, NodeId),
    Installation(u32, Id),
}

impl ServerState {
    pub fn apply(&mut self, write: &ServerWrite) {
        match write {
            ServerWrite::Counters { seq, next_node } => {
                self.seq = *seq;
                self.next_node = *next_node;
            }
            ServerWrite::Node(n) => {
                if let Some(old) = self.nodes.insert(n.id, n.clone()) {
                    self.places.remove(old.parent, &old.name, old.id);
                }
                if !n.deleted {
                    self.places.add(n.parent, &n.name, n.id);
                }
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
            ServerWrite::Installation(device, id) => {
                self.installations.insert(*device, *id);
            }
        }
    }
}

pub struct Server {
    state: ServerState,
    limits: Limits,
    /// Received parts of uploads in progress. Losing them only costs time.
    staged: BTreeMap<Content, BTreeSet<u64>>,
}

impl Server {
    pub fn start(disk: &mut impl ServerDisk, limits: Limits) -> Result<Self> {
        let state = disk.load()?;
        // The loaded state may still be waiting to reach the disk.
        disk.sync_db()?;
        Ok(Self { state, limits, staged: BTreeMap::new() })
    }

    pub fn state(&self) -> &ServerState {
        &self.state
    }

    /// Handles everything one authenticated device sent at once.
    pub fn exchange(
        &mut self,
        disk: &mut impl ServerDisk,
        own_id: Id,
        may_write: bool,
        device: u32,
        envelope: Envelope,
    ) -> Result<Reply> {
        if let Some(halt) = self.mismatch(own_id, device, &envelope) {
            return Ok(Reply::Halt(halt));
        }
        if !self.state.installations.contains_key(&device) {
            let write = ServerWrite::Installation(device, envelope.installation);
            disk.commit(std::slice::from_ref(&write))?;
            disk.sync_db()?;
            self.state.apply(&write);
        }
        let mut responses = Vec::new();
        for request in envelope.requests {
            responses.extend(self.handle(disk, may_write, device, request)?);
        }
        Ok(Reply::Ok { server: own_id, seq: self.state.seq, responses })
    }

    /// Both sides count on numbers never being used twice. After a reset or a
    /// restored backup that no longer holds, and a new change could be mistaken
    /// for an old one.
    fn mismatch(&self, own_id: Id, device: u32, envelope: &Envelope) -> Option<Halt> {
        let first = ChangeId { device, number: 0 };
        let last = ChangeId { device, number: u64::MAX };
        if envelope.server.is_some_and(|id| id != own_id) {
            Some(Halt::OtherServer)
        } else if self.state.installations.get(&device).is_some_and(|id| *id != envelope.installation) {
            Some(Halt::OtherInstallation)
        } else if envelope.cursor > self.state.seq {
            Some(Halt::ServerIsOlder)
        } else if self.state.applied.range(first..=last).any(|(id, _)| id.number >= envelope.next_change) {
            Some(Halt::ClientIsOlder)
        } else {
            None
        }
    }

    /// Whether this content is, or once was, the content of this file.
    pub fn has_version(&self, node: NodeId, content: Content) -> bool {
        let first = (node, 0, Content { hash: [0; 32], size: 0 });
        self.state.versions.range(first..).take_while(|v| v.0 == node).any(|v| v.2 == content)
    }

    /// Handles one request of an authenticated device.
    pub fn handle(
        &mut self,
        disk: &mut impl ServerDisk,
        may_write: bool,
        device: u32,
        request: Request,
    ) -> Result<Option<Response>> {
        Ok(match request {
            Request::Feed { since } => Some(self.feed(since)),
            Request::Offer { content } if !may_write => Some(Response::Denied { content }),
            Request::Offer { content } => Some(Response::Missing { content, offsets: self.missing(content) }),
            Request::Part { content, offset, bytes } => {
                if may_write {
                    self.receive(disk, content, offset, &bytes)?;
                }
                None
            }
            Request::Commit { changes } => Some(Response::Results(self.commit(disk, may_write, device, changes)?)),
        })
    }

    fn feed(&self, since: Seq) -> Response {
        if since >= self.state.seq {
            return Response::Feed { since, upto: since, nodes: Vec::new() };
        }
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

    fn missing(&self, content: Content) -> Vec<u64> {
        if self.state.contents.contains(&content) {
            return Vec::new();
        }
        let staged = self.staged.get(&content);
        self.offsets(content.size).filter(|o| staged.is_none_or(|s| !s.contains(o))).take(MAX_OFFSETS).collect()
    }

    fn receive(&mut self, disk: &mut impl ServerDisk, content: Content, offset: u64, bytes: &[u8]) -> Result<()> {
        let part = self.limits.part_size;
        let expected = content.size.saturating_sub(offset).min(part);
        let in_range = offset == 0 || offset < content.size;
        if self.state.contents.contains(&content)
            || !in_range
            || !offset.is_multiple_of(part)
            || bytes.len() as u64 != expected
        {
            return Ok(());
        }
        disk.put_part(content, offset, bytes)?;
        self.staged.entry(content).or_default().insert(offset);
        Ok(())
    }

    /// Checks a complete upload.
    fn finish(&mut self, disk: &mut impl ServerDisk, content: Content) -> Result<bool> {
        if !self.staged.contains_key(&content) || !self.missing(content).is_empty() {
            return Ok(false);
        }
        self.staged.remove(&content);
        disk.finish_upload(content)
    }

    fn commit(
        &mut self,
        disk: &mut impl ServerDisk,
        may_write: bool,
        device: u32,
        changes: Vec<Change>,
    ) -> Result<Vec<(ChangeId, Outcome)>> {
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
                if !self.finish(disk, content)? {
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
        if !stored.is_empty() {
            disk.sync_uploads()?;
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
    versions: Vec<(NodeId, Seq, Content)>,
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

    fn occupant(&self, parent: NodeId, name: &str, except: NodeId) -> Option<&Node> {
        let old = self.state.places.named(parent, name).filter(|id| !self.nodes.contains_key(id));
        let old = old.map(|id| &self.state.nodes[&id]);
        let new = self.nodes.values().filter(|n| !n.deleted && n.parent == parent && n.name == name);
        new.chain(old).find(|n| n.id != except && n.id != ROOT && !self.leaving.contains(&n.id))
    }

    fn is_filled(&self, folder: NodeId) -> bool {
        self.state.places.inside(folder).any(|id| !self.nodes.contains_key(&id))
            || self.nodes.values().any(|n| !n.deleted && n.parent == folder)
    }

    fn free_name(&self, parent: NodeId, name: &str, id: NodeId) -> String {
        if self.occupant(parent, name, id).is_none() {
            return name.to_owned();
        }
        let (stem, ext) = match name.rfind('.') {
            Some(dot) if dot > 0 && name.len() - dot <= 32 => name.split_at(dot),
            _ => (name, ""),
        };
        // Leaves room for what is added below.
        let stem = &stem[..stem.floor_char_boundary(MAX_NAME - 32 - 48)];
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
        if let Action::Create { name, .. } | Action::Move { name, .. } = &change.action
            && !is_valid_name(name)
        {
            return Outcome::Refused(Refusal::InvalidName);
        }
        match change.action {
            Action::Create { parent, name, kind, content, attributes } => {
                self.create(change.node, parent, name, kind, content, attributes)
            }
            Action::SetContent { base, content, attributes } => {
                self.set_content(change.node, base, content, attributes)
            }
            Action::SetAttributes { base, attributes } => self.set_attributes(change.node, base, attributes),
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

    fn create(
        &mut self,
        id: NodeId,
        parent: NodeId,
        name: String,
        kind: Kind,
        content: Option<Content>,
        attributes: Attributes,
    ) -> Outcome {
        let parent = self.resolve(parent);
        let fits = content.is_some() == (kind == Kind::File);
        if !fits || self.get(parent).is_none_or(|p| p.kind != Kind::Folder) || self.get(id).is_some() {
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
            attributes,
            deleted: false,
            content_version: version,
            place_version: version,
            seq: version,
        }))
    }

    fn set_attributes(&mut self, id: NodeId, base: Seq, attributes: Attributes) -> Outcome {
        let Some(node) = self.get(id).filter(|n| n.id != ROOT).cloned() else {
            return Outcome::Refused(Refusal::UnknownNode);
        };
        if node.deleted || node.content_version != base || node.attributes == attributes {
            return Outcome::Done(node);
        }
        self.next_seq();
        Outcome::Done(self.put(Node { attributes, ..node }))
    }

    fn set_content(&mut self, id: NodeId, base: Seq, content: Content, attributes: Attributes) -> Outcome {
        let Some(node) = self.get(id).filter(|n| n.kind == Kind::File).cloned() else {
            return Outcome::Refused(Refusal::UnknownNode);
        };
        if node.content == Some(content) && !node.deleted {
            return self.set_attributes(id, base, attributes);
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
                attributes,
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
            attributes,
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
            Kind::Folder => self.is_filled(id),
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

/// Other clients show this name as it is, so it must not be able to point
/// anywhere else.
fn is_valid_name(name: &str) -> bool {
    !matches!(name, "" | "." | "..") && name.len() <= MAX_NAME && !name.contains(['/', '\0'])
}

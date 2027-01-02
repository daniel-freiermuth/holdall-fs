//! The databases in memory: simple enough to be obviously right.

use holdall_core::client::{ClientState, ClientWrite};
use holdall_core::disk::{ClientLists, ServerLists};
use holdall_core::places::Places;
use holdall_core::protocol::{ChangeId, Content, Node, NodeId, Outcome, ROOT, Seq};
use holdall_core::server::{Origin, ServerState, ServerWrite};
use std::collections::{BTreeMap, BTreeSet};

pub trait Tables: Clone + Default {
    type State: Clone;
    type Write: Clone;

    fn state(&self) -> &Self::State;
    fn write(&mut self, write: &Self::Write);
}

#[derive(Debug, Clone, Default)]
pub struct ClientTables {
    state: ClientState,
    synced: BTreeMap<NodeId, Node>,
    places: Places,
    incoming: BTreeMap<NodeId, Node>,
}

impl Tables for ClientTables {
    type State = ClientState;
    type Write = ClientWrite;

    fn state(&self) -> &ClientState {
        &self.state
    }

    fn write(&mut self, write: &ClientWrite) {
        self.state.apply(write);
        match write {
            ClientWrite::Synced(n) => {
                if let Some(old) = self.synced.insert(n.id, n.clone()) {
                    self.places.remove(old.parent, &old.name, old.id);
                }
                self.places.add(n.parent, &n.name, n.id);
            }
            ClientWrite::Forget(id) => {
                if let Some(old) = self.synced.remove(id) {
                    self.places.remove(old.parent, &old.name, old.id);
                }
            }
            ClientWrite::Incoming(n) => {
                self.incoming.insert(n.id, n.clone());
            }
            ClientWrite::ForgetIncoming => self.incoming.clear(),
            _ => {}
        }
    }
}

impl ClientLists for ClientTables {
    fn synced(&self, id: NodeId) -> Option<Node> {
        self.synced.get(&id).cloned()
    }

    fn synced_inside(&self, folder: NodeId) -> Vec<Node> {
        self.places.inside(folder).map(|id| self.synced[&id].clone()).collect()
    }

    fn synced_named(&self, folder: NodeId, name: &str) -> Vec<Node> {
        self.places.named(folder, name).map(|id| self.synced[&id].clone()).collect()
    }

    fn incoming(&self, id: NodeId) -> Option<Node> {
        self.incoming.get(&id).cloned()
    }

    fn incoming_named(&self, folder: NodeId, name: &str) -> Vec<Node> {
        self.incoming.values().filter(|n| n.parent == folder && n.name == name).cloned().collect()
    }

    fn incoming_copies(&self) -> Vec<Node> {
        self.incoming.values().filter(|n| n.id.device == 0 && n.id != ROOT).cloned().collect()
    }

    fn differences(&self) -> Vec<(Option<Node>, Option<Node>)> {
        let ids: BTreeSet<NodeId> = self.synced.keys().chain(self.incoming.keys()).copied().collect();
        let both = ids.into_iter().map(|id| (self.synced(id), self.incoming(id)));
        both.filter(|(old, new)| old != new).collect()
    }
}

#[derive(Debug, Clone, Default)]
pub struct ServerTables {
    state: ServerState,
    pub nodes: BTreeMap<NodeId, Node>,
    places: Places,
    contents: BTreeSet<Content>,
    pub history: BTreeMap<Seq, (Node, Origin)>,
    answers: BTreeMap<ChangeId, Outcome>,
    merged: BTreeMap<NodeId, NodeId>,
}

impl ServerTables {
    /// All files and folders as they were after this change, only from the history.
    pub fn at(&self, seq: Seq) -> BTreeMap<NodeId, Node> {
        // Later ones replace earlier ones.
        self.history.range(..=seq).map(|(_, (n, _))| (n.id, n.clone())).collect()
    }
}

impl Tables for ServerTables {
    type State = ServerState;
    type Write = ServerWrite;

    fn state(&self) -> &ServerState {
        &self.state
    }

    fn write(&mut self, write: &ServerWrite) {
        self.state.apply(write);
        match write {
            ServerWrite::Node(n) => {
                if let Some(old) = self.nodes.insert(n.id, n.clone()) {
                    self.places.remove(old.parent, &old.name, old.id);
                }
                if !n.deleted {
                    self.places.add(n.parent, &n.name, n.id);
                }
            }
            ServerWrite::Content(c) => {
                self.contents.insert(*c);
            }
            ServerWrite::History(n, origin) => {
                let old = self.history.insert(n.seq, (n.clone(), *origin));
                assert!(old.is_none(), "{n:?} takes the place of {old:?}");
            }
            ServerWrite::Applied(id, outcome) => {
                self.answers.insert(*id, outcome.clone());
            }
            ServerWrite::Merged(id, node) => {
                self.merged.insert(*id, *node);
            }
            ServerWrite::Counters { .. } | ServerWrite::Installation(..) | ServerWrite::Run(_) => {}
        }
    }
}

impl ServerLists for ServerTables {
    fn node(&self, id: NodeId) -> Option<Node> {
        self.nodes.get(&id).cloned()
    }

    fn named(&self, folder: NodeId, name: &str) -> Vec<Node> {
        self.places.named(folder, name).map(|id| self.nodes[&id].clone()).collect()
    }

    fn inside(&self, folder: NodeId, after: &str, limit: usize) -> Vec<Node> {
        let inside = self.places.inside(folder).map(|id| &self.nodes[&id]);
        inside.filter(|n| n.name.as_str() > after).take(limit).cloned().collect()
    }

    fn changed(&self, since: Seq, limit: usize) -> Vec<Node> {
        let mut nodes: Vec<Node> = self.nodes.values().filter(|n| n.seq > since).cloned().collect();
        nodes.sort_by_key(|n| n.seq);
        nodes.truncate(limit);
        nodes
    }

    fn has_content(&self, content: Content) -> bool {
        self.contents.contains(&content)
    }

    fn has_version(&self, node: NodeId, content: Content) -> bool {
        self.history.values().any(|(n, _)| (n.id, n.content) == (node, Some(content)))
    }

    fn versions(&self, node: NodeId, limit: usize) -> Vec<Content> {
        let mut found = Vec::new();
        for content in self.history.values().rev().filter(|(n, _)| n.id == node).filter_map(|(n, _)| n.content) {
            if !found.contains(&content) {
                found.push(content);
            }
        }
        found.truncate(limit);
        found
    }

    fn answer(&self, change: ChangeId) -> Option<Outcome> {
        self.answers.get(&change).cloned()
    }

    fn last_answer(&self, device: u32) -> Option<u64> {
        self.answers.keys().filter(|id| id.device == device).map(|id| id.number).max()
    }

    fn merged(&self, id: NodeId) -> Option<NodeId> {
        self.merged.get(&id).copied()
    }
}

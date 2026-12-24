//! Identifiers and messages shared by client and server.

use std::fmt;

/// Position in the server's order of changes.
pub type Seq = u64;

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Hash(pub [u8; 32]);

impl Hash {
    pub fn of(bytes: &[u8]) -> Self {
        Self(*blake3::hash(bytes).as_bytes())
    }
}

impl fmt::Debug for Hash {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "#{:02x}{:02x}{:02x}", self.0[0], self.0[1], self.0[2])
    }
}

/// Permanent identity of a file or folder. The creating device picks it, so
/// files can be created without a connection. Device 0 is the server.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct NodeId {
    pub device: u32,
    pub number: u32,
}

pub const ROOT: NodeId = NodeId { device: 0, number: 0 };

/// Lets the server recognise a repeated change.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ChangeId {
    pub device: u32,
    pub number: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Folder,
    File,
}

/// A file or folder as the server knows it.
///
/// Content and place have separate versions, so renaming a file on one device
/// does not conflict with editing it on another.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Node {
    pub id: NodeId,
    pub parent: NodeId,
    pub name: String,
    pub kind: Kind,
    pub content: Option<Hash>,
    pub deleted: bool,
    pub content_version: Seq,
    pub place_version: Seq,
    /// Last change of any sort.
    pub seq: Seq,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Change {
    pub id: ChangeId,
    pub node: NodeId,
    pub action: Action,
}

/// Every action names the version it is based on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    Create { parent: NodeId, name: String, kind: Kind, content: Option<Hash> },
    SetContent { base: Seq, content: Hash },
    Move { base: Seq, parent: NodeId, name: String },
    Delete { base: Seq },
}

impl Action {
    pub fn content(&self) -> Option<Hash> {
        match self {
            Action::Create { content, .. } => *content,
            Action::SetContent { content, .. } => Some(*content),
            Action::Move { .. } | Action::Delete { .. } => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// The change was handled; this is the node now. The server may have chosen
    /// another name, or kept a place or file that someone else changed first.
    Done(Node),
    /// The same folder or an identical file already existed under this name.
    Merged(Node),
    /// Someone else changed the content first. Both versions are stored.
    Conflict { original: Node, copy: Node },
    /// Not applied; may be sent again unchanged.
    Refused(Refusal),
    /// Not applied: the content has not arrived completely.
    NeedContent,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refusal {
    NoAccess,
    UnknownNode,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Request {
    /// Changes after `since`.
    Feed {
        since: Seq,
    },
    /// Which parts of this content are missing?
    Offer {
        content: Hash,
        size: u64,
    },
    Part {
        content: Hash,
        size: u64,
        offset: u64,
        bytes: Vec<u8>,
    },
    Commit {
        changes: Vec<Change>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Response {
    /// Every node changed in `since..=upto`, in its latest state.
    Feed {
        since: Seq,
        upto: Seq,
        nodes: Vec<Node>,
    },
    /// Offsets of missing parts; empty means the content is complete.
    Missing {
        content: Hash,
        offsets: Vec<u64>,
    },
    Results(Vec<(ChangeId, Outcome)>),
}

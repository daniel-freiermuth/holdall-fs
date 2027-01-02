//! What the core needs from storage.

use crate::client::{ClientState, ClientWrite};
use crate::parts::Hash;
use crate::protocol::{ChangeId, Content, Node, NodeId, Outcome, Seq};
use crate::server::{ServerState, ServerWrite};

/// The disk failed or the process is being stopped. Memory may differ from the
/// disk now, so the caller must `restart` before going on. Something that could
/// not be synced must be written again, because the system reports such an error
/// only once and then acts as if all was well.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Stopped;

pub type Result<T, E = Stopped> = std::result::Result<T, E>;

/// A transactional database.
///
/// A finished `commit` survives a process crash. It survives a power cut only
/// after `sync_db`; a power cut may lose the newest commits, never older ones
/// while keeping newer ones.
pub trait Database {
    /// The part that is small enough to be kept in memory.
    type State;
    type Write;
    /// Everything else, only read when needed.
    type Lists;

    fn load(&mut self) -> Result<Self::State>;
    fn commit(&mut self, writes: &[Self::Write]) -> Result<()>;
    /// The client also syncs without this, while it goes on, see `Client`.
    fn sync_db(&mut self) -> Result<()>;
    /// Includes everything committed so far.
    fn lists(&self) -> &Self::Lists;
}

/// What the server last said about each node, including deleted ones.
///
/// These methods can't fail: a database that can't be read must end the
/// process. Taking a failure for "does not exist" could lose files, while a
/// crash is always safe.
pub trait ClientLists {
    fn synced(&self, id: NodeId) -> Option<Node>;
    fn synced_inside(&self, folder: NodeId) -> Vec<Node>;
    fn synced_named(&self, folder: NodeId, name: &str) -> Vec<Node>;

    // The list of a restored server, while it is being received.

    fn incoming(&self, id: NodeId) -> Option<Node>;
    fn incoming_named(&self, folder: NodeId, name: &str) -> Vec<Node>;
    /// All conflict copies, also deleted ones: files whose ID the server picked.
    fn incoming_copies(&self) -> Vec<Node>;
    /// Nodes that aren't the same in both lists: first ours, then the incoming.
    fn differences(&self) -> Vec<(Option<Node>, Option<Node>)>;
}

/// The server's lists. As with [`ClientLists`], reading can't fail.
pub trait ServerLists {
    /// Also finds deleted nodes, but not the root, which is never stored.
    fn node(&self, id: NodeId) -> Option<Node>;
    /// Not deleted, with this name.
    fn named(&self, folder: NodeId, name: &str) -> Vec<Node>;
    /// Not deleted, with a name after this one, in order of their names.
    fn inside(&self, folder: NodeId, after: &str, limit: usize) -> Vec<Node>;
    /// Changed after `since`, in this order.
    fn changed(&self, since: Seq, limit: usize) -> Vec<Node>;
    /// This content is completely and durably stored.
    fn has_content(&self, content: Content) -> bool;
    /// This is, or once was, the content of this file.
    fn has_version(&self, node: NodeId, content: Content) -> bool;
    /// Every content that this file has or once had, the newest first.
    fn versions(&self, node: NodeId, limit: usize) -> Vec<Content>;
    fn answer(&self, change: ChangeId) -> Option<Outcome>;
    /// The highest number of a change that this device has an answer for.
    fn last_answer(&self, device: u32) -> Option<u64>;
    /// The node that a new one turned out to be. Clients may still use the ID
    /// they picked until they learn about it.
    fn merged(&self, id: NodeId) -> Option<NodeId>;
}

/// The client's storage for pending content.
///
/// Content survives a power cut only after `sync_contents`; before that it may
/// vanish or be damaged. Storing content again never harms an intact copy, not
/// even in a power cut.
pub trait ClientDisk: Database<State = ClientState, Write = ClientWrite, Lists: ClientLists> {
    /// Where new content comes from, e.g. the working copy of an open file.
    type Source;

    fn put_content(&mut self, source: Self::Source) -> Result<Content>;
    fn sync_contents(&mut self, contents: &[Content]) -> Result<()>;
    /// The content exists and matches its checksum.
    fn is_intact(&mut self, content: Content) -> Result<bool>;
    /// `None` if the content is gone or shorter than expected.
    fn read_content(&mut self, content: Content, offset: u64, len: u64) -> Result<Option<Vec<u8>>>;
    /// It may be kept as a copy of what the server has, but not if it is known
    /// to be `unsent`: nobody will ever ask for that.
    fn delete_content(&mut self, content: Content, unsent: bool) -> Result<()>;
    fn list_contents(&mut self) -> Result<Vec<Content>>;
    /// Keeps the paths of files that a restored server lacks and that aren't
    /// here either, for the user to see. May be called again with the same.
    fn note_missing(&mut self, files: &[(String, Content)]) -> Result<()>;
}

/// What a [`ServerDisk::Job`] has done.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Done {
    /// The numbers of the parts that were taken over.
    Copied(Vec<u64>),
    /// Whether the content is right. Then it survives a power cut from now on,
    /// otherwise its parts are gone.
    Checked(bool),
}

/// The server's storage for content.
pub trait ServerDisk: Database<State = ServerState, Write = ServerWrite, Lists: ServerLists> {
    /// Work on one upload that takes up to minutes. It is done while other
    /// requests go on. Never harms intact content, not even in a power cut or
    /// if nobody is interested in the result any more.
    type Job;

    fn put_part(&mut self, device: u32, content: Content, offset: u64, bytes: &[u8]) -> Result<()>;
    /// Takes over parts of a stored content that have these hashes, from number
    /// `first` on, as if this device had sent them. Whatever goes wrong, they
    /// just have to be sent.
    fn copy_parts(
        &mut self,
        device: u32,
        content: Content,
        old: Content,
        first: u64,
        hashes: Vec<Hash>,
    ) -> Result<Self::Job>;
    /// Stores the parts from this device if they match the checksum. Nothing can
    /// change them any more: parts that arrive now belong to another upload.
    fn check_upload(&mut self, device: u32, content: Content) -> Result<Self::Job>;
}

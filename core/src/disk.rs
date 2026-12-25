//! What the core needs from storage.

use crate::client::{ClientState, ClientWrite};
use crate::protocol::Content;
use crate::server::{ServerState, ServerWrite};

/// The disk failed or the process is being stopped. The caller must drop its
/// in-memory state and start again from what the disk holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Stopped;

pub type Result<T> = std::result::Result<T, Stopped>;

/// A transactional database.
///
/// A finished `commit` survives a process crash. It survives a power cut only
/// after `sync_db`; a power cut may lose the newest commits, never older ones
/// while keeping newer ones.
pub trait Database {
    type State;
    type Write;

    fn load(&mut self) -> Result<Self::State>;
    fn commit(&mut self, writes: &[Self::Write]) -> Result<()>;
    fn sync_db(&mut self) -> Result<()>;
}

/// The client's storage for pending content.
///
/// Content survives a power cut only after `sync_contents`; before that it may
/// vanish or be damaged. Storing content again never harms an intact copy.
pub trait ClientDisk: Database<State = ClientState, Write = ClientWrite> {
    /// Where new content comes from, e.g. the working copy of an open file.
    type Source;

    fn put_content(&mut self, source: Self::Source) -> Result<Content>;
    fn sync_contents(&mut self, contents: &[Content]) -> Result<()>;
    /// The content exists and matches its checksum.
    fn is_intact(&mut self, content: Content) -> Result<bool>;
    /// `None` if the content is gone or shorter than expected.
    fn read_content(&mut self, content: Content, offset: u64, len: u64) -> Result<Option<Vec<u8>>>;
    fn delete_content(&mut self, content: Content) -> Result<()>;
    fn list_contents(&mut self) -> Result<Vec<Content>>;
}

/// The server's storage for content.
pub trait ServerDisk: Database<State = ServerState, Write = ServerWrite> {
    fn put_part(&mut self, content: Content, offset: u64, bytes: &[u8]) -> Result<()>;
    /// Puts the received parts together if they match the checksum. Otherwise
    /// they are discarded.
    fn finish_upload(&mut self, content: Content) -> Result<bool>;
    /// All finished uploads survive a power cut from now on.
    fn sync_uploads(&mut self) -> Result<()>;
}

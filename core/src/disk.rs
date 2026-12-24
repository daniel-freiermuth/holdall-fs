//! What the core needs from storage.

use crate::protocol::Hash;

/// The disk failed or the process is being stopped. The caller must drop its
/// in-memory state and start again from what the disk holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Stopped;

pub type Result<T> = std::result::Result<T, Stopped>;

/// A transactional database plus a store of content files.
///
/// A finished `commit` survives a process crash. It survives a power cut only
/// after `sync_db`; a power cut may lose the newest commits, never older ones
/// while keeping newer ones. Content survives a power cut only after
/// `sync_content`; before that it may vanish or be damaged.
pub trait Disk {
    type State;
    type Write;

    fn load(&mut self) -> Result<Self::State>;
    fn commit(&mut self, writes: &[Self::Write]) -> Result<()>;
    fn sync_db(&mut self) -> Result<()>;

    fn put_content(&mut self, hash: Hash, bytes: &[u8]) -> Result<()>;
    fn sync_content(&mut self, hash: Hash) -> Result<()>;
    fn content(&mut self, hash: Hash) -> Result<Option<Vec<u8>>>;
    fn delete_content(&mut self, hash: Hash) -> Result<()>;
    fn list_content(&mut self) -> Result<Vec<Hash>>;
}

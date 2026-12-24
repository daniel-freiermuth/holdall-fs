use crate::Rng;
use fileserver_core::client::{ClientState, ClientWrite};
use fileserver_core::disk::{Disk, Result, Stopped};
use fileserver_core::protocol::Hash;
use fileserver_core::server::{ServerState, ServerWrite};
use std::collections::BTreeMap;

pub trait Database: Clone + Default {
    type Write: Clone;
    fn write(&mut self, write: &Self::Write);
}

impl Database for ClientState {
    type Write = ClientWrite;
    fn write(&mut self, write: &ClientWrite) {
        self.apply(write);
    }
}

impl Database for ServerState {
    type Write = ServerWrite;
    fn write(&mut self, write: &ServerWrite) {
        self.apply(write);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Crash {
    /// Only the process ends; everything written stays.
    Process,
    /// Everything not synced may be lost or damaged.
    Power,
}

struct Content {
    bytes: Vec<u8>,
    synced: bool,
}

pub struct SimDisk<S: Database> {
    durable: S,
    unsynced: Vec<Vec<S::Write>>,
    contents: BTreeMap<Hash, Content>,
    /// Stops at this many more operations.
    fuse: Option<usize>,
}

impl<S: Database> Default for SimDisk<S> {
    fn default() -> Self {
        Self { durable: S::default(), unsynced: Vec::new(), contents: BTreeMap::new(), fuse: None }
    }
}

impl<S: Database> SimDisk<S> {
    pub fn arm(&mut self, operations: usize) {
        self.fuse = Some(operations);
    }

    pub fn disarm(&mut self) {
        self.fuse = None;
    }

    pub fn crash(&mut self, crash: Crash, rng: &mut Rng) {
        self.fuse = None;
        if crash == Crash::Process {
            return;
        }
        let kept = rng.below(self.unsynced.len() + 1);
        for writes in self.unsynced.drain(..).take(kept) {
            writes.iter().for_each(|w| self.durable.write(w));
        }
        self.contents.retain(|_, c| {
            if !c.synced {
                match rng.below(4) {
                    0 => return false,
                    1 => c.bytes.truncate(rng.below(c.bytes.len() + 1)),
                    2 => c.bytes.iter_mut().for_each(|b| *b = 0),
                    _ => {}
                }
                c.synced = true;
            }
            true
        });
    }

    /// Looks at stored content without counting as an operation.
    pub fn peek(&self, hash: Hash) -> Option<&[u8]> {
        self.contents.get(&hash).map(|c| c.bytes.as_slice())
    }

    fn step(&mut self) -> Result<()> {
        match &mut self.fuse {
            Some(0) => Err(Stopped),
            Some(n) => {
                *n -= 1;
                Ok(())
            }
            None => Ok(()),
        }
    }
}

impl<S: Database> Disk for SimDisk<S> {
    type State = S;
    type Write = S::Write;

    fn load(&mut self) -> Result<S> {
        self.step()?;
        let mut state = self.durable.clone();
        self.unsynced.iter().flatten().for_each(|w| state.write(w));
        Ok(state)
    }

    fn commit(&mut self, writes: &[S::Write]) -> Result<()> {
        self.step()?;
        self.unsynced.push(writes.to_vec());
        Ok(())
    }

    fn sync_db(&mut self) -> Result<()> {
        self.step()?;
        for writes in self.unsynced.drain(..) {
            writes.iter().for_each(|w| self.durable.write(w));
        }
        Ok(())
    }

    fn put_content(&mut self, hash: Hash, bytes: &[u8]) -> Result<()> {
        self.step()?;
        // Files are replaced by renaming, so an intact copy stays intact.
        if self.contents.get(&hash).is_none_or(|c| c.bytes != bytes) {
            self.contents.insert(hash, Content { bytes: bytes.to_vec(), synced: false });
        }
        Ok(())
    }

    fn sync_content(&mut self, hash: Hash) -> Result<()> {
        self.step()?;
        self.contents.get_mut(&hash).expect("syncing content that does not exist").synced = true;
        Ok(())
    }

    fn content(&mut self, hash: Hash) -> Result<Option<Vec<u8>>> {
        self.step()?;
        Ok(self.contents.get(&hash).map(|c| c.bytes.clone()))
    }

    fn delete_content(&mut self, hash: Hash) -> Result<()> {
        self.step()?;
        self.contents.remove(&hash);
        Ok(())
    }

    fn list_content(&mut self) -> Result<Vec<Hash>> {
        self.step()?;
        Ok(self.contents.keys().copied().collect())
    }
}

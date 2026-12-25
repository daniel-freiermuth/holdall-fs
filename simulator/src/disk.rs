use crate::Rng;
use fileserver_core::client::{ClientState, ClientWrite};
use fileserver_core::disk::{ClientDisk, Database, Result, ServerDisk, Stopped};
use fileserver_core::protocol::Content;
use fileserver_core::server::{ServerState, ServerWrite};
use std::collections::BTreeMap;

pub trait State: Clone + Default {
    type Write: Clone;
    fn write(&mut self, write: &Self::Write);
}

impl State for ClientState {
    type Write = ClientWrite;
    fn write(&mut self, write: &ClientWrite) {
        self.apply(write);
    }
}

impl State for ServerState {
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

struct Stored {
    bytes: Vec<u8>,
    synced: bool,
}

pub struct SimDisk<S: State> {
    durable: S,
    unsynced: Vec<Vec<S::Write>>,
    contents: BTreeMap<Content, Stored>,
    parts: BTreeMap<Content, BTreeMap<u64, Vec<u8>>>,
    /// Stops at this many more operations.
    fuse: Option<usize>,
}

impl<S: State> Default for SimDisk<S> {
    fn default() -> Self {
        Self {
            durable: S::default(),
            unsynced: Vec::new(),
            contents: BTreeMap::new(),
            parts: BTreeMap::new(),
            fuse: None,
        }
    }
}

impl<S: State> SimDisk<S> {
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
        self.parts.clear();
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
    pub fn peek(&self, content: Content) -> Option<&[u8]> {
        self.contents.get(&content).map(|c| c.bytes.as_slice())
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

    fn store(&mut self, bytes: Vec<u8>) -> Content {
        let content = Content::of(&bytes);
        // Files are replaced by renaming, so an intact copy stays intact.
        if self.contents.get(&content).is_none_or(|c| c.bytes != bytes) {
            self.contents.insert(content, Stored { bytes, synced: false });
        }
        content
    }
}

impl<S: State> Database for SimDisk<S> {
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
}

impl ClientDisk for SimDisk<ClientState> {
    type Source = Vec<u8>;

    fn put_content(&mut self, source: Vec<u8>) -> Result<Content> {
        self.step()?;
        Ok(self.store(source))
    }

    fn sync_contents(&mut self, contents: &[Content]) -> Result<()> {
        for content in contents {
            self.step()?;
            self.contents.get_mut(content).expect("syncing content that does not exist").synced = true;
        }
        Ok(())
    }

    fn is_intact(&mut self, content: Content) -> Result<bool> {
        self.step()?;
        Ok(self.peek(content).is_some_and(|b| Content::of(b) == content))
    }

    fn read_content(&mut self, content: Content, offset: u64, len: u64) -> Result<Option<Vec<u8>>> {
        self.step()?;
        Ok(self.peek(content).and_then(|b| b.get(offset as usize..(offset + len) as usize)).map(<[u8]>::to_vec))
    }

    fn delete_content(&mut self, content: Content) -> Result<()> {
        self.step()?;
        self.contents.remove(&content);
        Ok(())
    }

    fn list_contents(&mut self) -> Result<Vec<Content>> {
        self.step()?;
        Ok(self.contents.keys().copied().collect())
    }
}

impl ServerDisk for SimDisk<ServerState> {
    fn put_part(&mut self, content: Content, offset: u64, bytes: &[u8]) -> Result<()> {
        self.step()?;
        self.parts.entry(content).or_default().insert(offset, bytes.to_vec());
        Ok(())
    }

    fn finish_upload(&mut self, content: Content) -> Result<bool> {
        self.step()?;
        let bytes: Vec<u8> = self.parts.remove(&content).unwrap_or_default().into_values().flatten().collect();
        let matches = Content::of(&bytes) == content;
        if matches {
            self.store(bytes);
        }
        Ok(matches)
    }

    fn sync_uploads(&mut self) -> Result<()> {
        self.step()?;
        self.contents.values_mut().for_each(|c| c.synced = true);
        Ok(())
    }
}

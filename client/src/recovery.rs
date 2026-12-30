//! Goes on with a server that was restored from a backup.
//!
//! `core` decides what the server lacks. Here, the content of these files goes
//! from the cache back to the pending content.

use crate::files::{Inode, Shared, State};
use holdall_core::client::Recovered;
use holdall_core::protocol::{Content, NodeId};
use std::collections::BTreeMap;
use std::io;

impl State {
    /// Programs that have files open go on with what became of them.
    fn follow_open_files(&mut self, before: Vec<(Inode, NodeId, Option<Content>)>, ids: &BTreeMap<NodeId, NodeId>) {
        for (inode, old, content) in before {
            let node = ids.get(&old).copied().unwrap_or(old);
            let Some(view) = self.client.get(node) else { continue };
            if node != old {
                self.move_inode(old, node, inode);
            }
            let seen = view.content == content;
            let handle = seen.then(|| self.client.open(node).ok()).flatten();
            self.follow(inode, node, handle);
        }
    }
}

impl Shared {
    /// Does nothing unless the whole list of a restored server has arrived.
    pub fn finish_recovery(&self) -> Result<(), String> {
        let mut found = BTreeMap::new();
        loop {
            let needed = {
                let mut state = self.lock();
                state.repair().map_err(|_| "local storage failed")?;
                if !state.client.can_finish_recovery() {
                    return Ok(());
                }
                // A program may have saved the same content and replaced it.
                let pending = state.client.disk.pending();
                found.retain(|content: &Content, here: &mut bool| !*here || pending.path(*content).exists());
                let open = state.open_files();
                match state.client.finish_recovery(&found) {
                    Ok(Recovered::Needs(contents)) => contents,
                    Ok(Recovered::Done(ids)) => {
                        state.follow_open_files(open, &ids);
                        break;
                    }
                    Err(_) => {
                        state.broken = true;
                        return Err("local storage failed".into());
                    }
                }
            };
            let taken = self.take_back(&needed).map_err(|e| format!("cached files can't be used: {e}"))?;
            found.extend(taken);
        }
        self.changed_elsewhere();
        Ok(())
    }

    /// Makes cached content pending, and tells for each whether it was there.
    fn take_back(&self, contents: &[Content]) -> io::Result<BTreeMap<Content, bool>> {
        let pending = self.lock().client.disk.pending();
        let mut found = BTreeMap::new();
        for content in contents {
            if content.size == 0 {
                pending.adopt_empty()?;
            }
            // Reading a large file takes long, so programs can go on meanwhile.
            let here = pending.is_intact(*content)?
                || (self.store.is_intact(*content)? && self.lock().client.disk.move_from_cache(*content)?);
            found.insert(*content, here);
        }
        let here: Vec<Content> = found.iter().filter(|(_, here)| **here).map(|(content, _)| *content).collect();
        pending.sync(&here)?;
        Ok(found)
    }
}

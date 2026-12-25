use crate::database::{Db, Upgrade, Write, put, remove};
use crate::nodes;
use fileserver_core::client::{ClientState, ClientWrite};
use fileserver_core::disk::ClientLists;
use fileserver_core::protocol::{Node, NodeId};
use rusqlite::Connection;

impl Write for ClientWrite {
    type State = ClientState;

    const SCHEMA: &'static str = "CREATE INDEX places ON nodes (parent, name);";

    /// `Reached` was added; nothing old changes.
    const UPGRADES: &'static [Upgrade] = &[|_| Ok(())];

    fn store(&self, to: &Connection) -> rusqlite::Result<()> {
        match self {
            ClientWrite::Counters { .. } => put(to, &0u8, self),
            ClientWrite::Cursor(_) => put(to, &1u8, self),
            ClientWrite::Listed => put(to, &2u8, self),
            ClientWrite::Record(r) => put(to, &(3u8, r.id), self),
            ClientWrite::DropRecord(id) => remove(to, &(3u8, id)),
            ClientWrite::Trash(c) => put(to, &(4u8, c), self),
            ClientWrite::DropTrash(c) => remove(to, &(4u8, c)),
            ClientWrite::Reached(_) => put(to, &5u8, self),
            ClientWrite::Synced(n) => nodes::put(to, n),
        }
    }

    fn apply(&self, state: &mut ClientState) {
        state.apply(self);
    }
}

impl ClientLists for Db<ClientWrite> {
    fn synced(&self, id: NodeId) -> Option<Node> {
        nodes::select(self.connection(), "WHERE id = ?1", [nodes::number(id)]).pop()
    }

    fn synced_inside(&self, folder: NodeId) -> Vec<Node> {
        nodes::select(self.connection(), "WHERE parent = ?1", [nodes::number(folder)])
    }

    fn synced_named(&self, folder: NodeId, name: &str) -> Vec<Node> {
        nodes::select(self.connection(), "WHERE parent = ?1 AND name = ?2", (nodes::number(folder), name))
    }
}

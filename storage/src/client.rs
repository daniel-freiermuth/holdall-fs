use crate::database::{Db, Upgrade, Write, put, remove};
use crate::nodes;
use holdall_core::client::{ClientState, ClientWrite};
use holdall_core::disk::ClientLists;
use holdall_core::protocol::{Content, Node, NodeId, ROOT};
use rusqlite::Connection;
use std::collections::BTreeSet;

/// As it was in format 4.
const INCOMING_4: &str = "
    CREATE TABLE incoming (
        id INTEGER PRIMARY KEY,
        parent INTEGER NOT NULL,
        name TEXT NOT NULL,
        folder INTEGER NOT NULL,
        hash BLOB,
        size INTEGER,
        modified INTEGER NOT NULL,
        executable INTEGER NOT NULL,
        deleted INTEGER NOT NULL,
        content_version INTEGER NOT NULL,
        place_version INTEGER NOT NULL,
        seq INTEGER NOT NULL
    ) STRICT;
    CREATE INDEX incoming_places ON incoming (parent, name);";

impl Write for ClientWrite {
    type State = ClientState;

    const SCHEMA: &'static str = concat!(
        "CREATE INDEX places ON nodes (parent, name);",
        nodes::table!("incoming"),
        "CREATE INDEX incoming_places ON incoming (parent, name);"
    );

    const UPGRADES: &'static [Upgrade] = &[
        // `Reached` was added; nothing old changes.
        |_| Ok(()),
        |db| db.execute_batch(INCOMING_4),
    ];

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
            ClientWrite::Run(start) => put(to, &(6u8, start.run), self),
            ClientWrite::Recovery(_) => put(to, &7u8, self),
            ClientWrite::EndRecovery => remove(to, &7u8),
            ClientWrite::Synced(n) => nodes::put(to, n),
            ClientWrite::Incoming(n) => nodes::put_into(to, "incoming", n),
            ClientWrite::ForgetIncoming => to.prepare_cached("DELETE FROM incoming")?.execute([]).map(|_| ()),
            ClientWrite::Forget(id) => {
                to.prepare_cached("DELETE FROM nodes WHERE id = ?1")?.execute([nodes::number(*id)]).map(|_| ())
            }
        }
    }

    fn apply(&self, state: &mut ClientState) {
        state.apply(self);
    }
}

impl Db<ClientWrite> {
    /// Everything the server's files had when we last heard of them.
    pub fn contents(&self) -> BTreeSet<Content> {
        nodes::contents(self.connection())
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

    fn incoming(&self, id: NodeId) -> Option<Node> {
        nodes::select_from(self.connection(), "incoming", "WHERE id = ?1", [nodes::number(id)]).pop()
    }

    fn incoming_named(&self, folder: NodeId, name: &str) -> Vec<Node> {
        let rest = "WHERE parent = ?1 AND name = ?2";
        nodes::select_from(self.connection(), "incoming", rest, (nodes::number(folder), name))
    }

    fn incoming_copies(&self) -> Vec<Node> {
        let last = NodeId { device: 0, number: u32::MAX };
        let range = (nodes::number(ROOT), nodes::number(last));
        nodes::select_from(self.connection(), "incoming", "WHERE id > ?1 AND id <= ?2", range)
    }

    fn differences(&self) -> Vec<(Option<Node>, Option<Node>)> {
        let mut ids = nodes::different(self.connection(), "nodes", "incoming");
        ids.extend(nodes::different(self.connection(), "incoming", "nodes"));
        ids.sort_unstable();
        ids.dedup();
        ids.into_iter().map(|id| (self.synced(id), self.incoming(id))).collect()
    }
}

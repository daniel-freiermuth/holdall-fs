use crate::database::{Db, Upgrade, Write, must, put};
use crate::nodes::{self, node_id, number};
use fileserver_core::disk::ServerLists;
use fileserver_core::protocol::{ChangeId, Content, Node, NodeId, Outcome, Seq};
use fileserver_core::server::{ServerState, ServerWrite};
use rusqlite::{Connection, OptionalExtension, Params};

const SCHEMA: &str = "
    CREATE INDEX places ON nodes (parent, name) WHERE NOT deleted;
    CREATE INDEX changes ON nodes (seq);
    CREATE TABLE contents (hash BLOB, size INTEGER, PRIMARY KEY (hash, size)) STRICT, WITHOUT ROWID;
    CREATE TABLE versions (
        node INTEGER, seq INTEGER, hash BLOB NOT NULL, size INTEGER NOT NULL, PRIMARY KEY (node, seq)
    ) STRICT, WITHOUT ROWID;
    CREATE TABLE answers (
        device INTEGER, change INTEGER, outcome BLOB NOT NULL, PRIMARY KEY (device, change)
    ) STRICT, WITHOUT ROWID;
    CREATE TABLE merged (id INTEGER PRIMARY KEY, node INTEGER NOT NULL) STRICT;";

fn execute(to: &Connection, sql: &str, params: impl Params) -> rusqlite::Result<()> {
    to.prepare_cached(sql)?.execute(params).map(|_| ())
}

impl Write for ServerWrite {
    type State = ServerState;

    const SCHEMA: &'static str = SCHEMA;

    /// `Run` was added; nothing old changes.
    const UPGRADES: &'static [Upgrade] = &[|_| Ok(())];

    fn store(&self, to: &Connection) -> rusqlite::Result<()> {
        match self {
            ServerWrite::Counters { .. } => put(to, &0u8, self),
            ServerWrite::Installation(device, _) => put(to, &(1u8, device), self),
            ServerWrite::Run(start) => put(to, &(2u8, start.run), self),
            ServerWrite::Node(n) => nodes::put(to, n),
            ServerWrite::Content(c) => {
                execute(to, "INSERT OR IGNORE INTO contents VALUES (?1, ?2)", (c.hash, c.size as i64))
            }
            ServerWrite::Version(node, seq, c) => execute(
                to,
                "INSERT OR REPLACE INTO versions VALUES (?1, ?2, ?3, ?4)",
                (number(*node), *seq as i64, c.hash, c.size as i64),
            ),
            ServerWrite::Applied(id, outcome) => execute(
                to,
                "INSERT OR REPLACE INTO answers VALUES (?1, ?2, ?3)",
                (id.device, id.number as i64, postcard::to_stdvec(outcome).expect("plain data")),
            ),
            ServerWrite::Merged(id, node) => {
                execute(to, "INSERT OR REPLACE INTO merged VALUES (?1, ?2)", (number(*id), number(*node)))
            }
        }
    }

    fn apply(&self, state: &mut ServerState) {
        state.apply(self);
    }
}

impl Db<ServerWrite> {
    fn exists(&self, sql: &str, params: impl Params) -> bool {
        must(self.connection().prepare_cached(sql).and_then(|mut s| s.exists(params)))
    }
}

impl ServerLists for Db<ServerWrite> {
    fn node(&self, id: NodeId) -> Option<Node> {
        nodes::select(self.connection(), "WHERE id = ?1", [number(id)]).pop()
    }

    fn named(&self, folder: NodeId, name: &str) -> Vec<Node> {
        nodes::select(self.connection(), "WHERE parent = ?1 AND name = ?2 AND NOT deleted", (number(folder), name))
    }

    fn inside(&self, folder: NodeId, after: &str, limit: usize) -> Vec<Node> {
        let rest = "WHERE parent = ?1 AND name > ?2 AND NOT deleted ORDER BY name LIMIT ?3";
        nodes::select(self.connection(), rest, (number(folder), after, limit as i64))
    }

    fn changed(&self, since: Seq, limit: usize) -> Vec<Node> {
        nodes::select(self.connection(), "WHERE seq > ?1 ORDER BY seq LIMIT ?2", (since as i64, limit as i64))
    }

    fn has_content(&self, c: Content) -> bool {
        self.exists("SELECT 1 FROM contents WHERE hash = ?1 AND size = ?2", (c.hash, c.size as i64))
    }

    fn has_version(&self, node: NodeId, c: Content) -> bool {
        let sql = "SELECT 1 FROM versions WHERE node = ?1 AND hash = ?2 AND size = ?3";
        self.exists(sql, (number(node), c.hash, c.size as i64))
    }

    fn answer(&self, id: ChangeId) -> Option<Outcome> {
        let read = || {
            let mut statement =
                self.connection().prepare_cached("SELECT outcome FROM answers WHERE device = ?1 AND change = ?2")?;
            statement.query_row((id.device, id.number as i64), |r| r.get::<_, Vec<u8>>(0)).optional()
        };
        must(read()).map(|bytes| must(postcard::from_bytes(&bytes)))
    }

    fn last_answer(&self, device: u32) -> Option<u64> {
        let sql = "SELECT max(change) FROM answers WHERE device = ?1";
        let last: Option<i64> = must(self.connection().query_row(sql, [device], |r| r.get(0)));
        last.map(|number| number as u64)
    }

    fn merged(&self, id: NodeId) -> Option<NodeId> {
        let read = || {
            let mut statement = self.connection().prepare_cached("SELECT node FROM merged WHERE id = ?1")?;
            statement.query_row([number(id)], |r| r.get(0)).optional()
        };
        must(read()).map(node_id)
    }
}

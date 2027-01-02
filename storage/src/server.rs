use crate::database::{Db, Reader, Upgrade, Write, must, put};
use crate::nodes::{self, node_id, number};
use holdall_core::disk::ServerLists;
use holdall_core::protocol::{ChangeId, Content, Node, NodeId, Outcome, Seq};
use holdall_core::server::{ServerState, ServerWrite};
use rusqlite::{Connection, OptionalExtension, Params, Row, params};

/// `history` has every state that a file or folder ever had. Those from before format
/// 4 have no `device` and `time`, and if they were replaced before, only the content.
const SCHEMA: &str = "
    CREATE TABLE history (
        seq INTEGER PRIMARY KEY,
        node INTEGER NOT NULL,
        parent INTEGER,
        name TEXT,
        hash BLOB,
        size INTEGER,
        modified INTEGER,
        executable INTEGER,
        deleted INTEGER NOT NULL,
        device INTEGER,
        time INTEGER
    ) STRICT;
    CREATE INDEX states ON history (node);
    CREATE INDEX places ON nodes (parent, name) WHERE NOT deleted;
    CREATE INDEX changes ON nodes (seq);
    CREATE TABLE contents (hash BLOB, size INTEGER, PRIMARY KEY (hash, size)) STRICT, WITHOUT ROWID;
    CREATE TABLE answers (
        device INTEGER, change INTEGER, outcome BLOB NOT NULL, PRIMARY KEY (device, change)
    ) STRICT, WITHOUT ROWID;
    CREATE TABLE merged (id INTEGER PRIMARY KEY, node INTEGER NOT NULL) STRICT;";

/// The present states are in `nodes`, and all contents in `versions`. If one of them
/// had the number of something else, this would fail and change nothing.
const HISTORY_4: &str = "
    CREATE TABLE history (
        seq INTEGER PRIMARY KEY,
        node INTEGER NOT NULL,
        parent INTEGER,
        name TEXT,
        hash BLOB,
        size INTEGER,
        modified INTEGER,
        executable INTEGER,
        deleted INTEGER NOT NULL,
        device INTEGER,
        time INTEGER
    ) STRICT;
    CREATE INDEX states ON history (node);
    INSERT INTO history (seq, node, parent, name, hash, size, modified, executable, deleted)
        SELECT seq, id, parent, name, hash, size, modified, executable, deleted FROM nodes;
    INSERT INTO history (seq, node, hash, size, deleted)
        SELECT seq, node, hash, size, 0 FROM versions v WHERE NOT EXISTS (
            SELECT 1 FROM history h WHERE h.seq = v.seq AND h.node = v.node AND h.hash = v.hash AND h.size = v.size
        );
    DROP TABLE versions;";

fn execute(to: &Connection, sql: &str, params: impl Params) -> rusqlite::Result<()> {
    to.prepare_cached(sql)?.execute(params).map(|_| ())
}

impl Write for ServerWrite {
    type State = ServerState;

    const SCHEMA: &'static str = SCHEMA;

    const UPGRADES: &'static [Upgrade] = &[
        // `Run` was added; nothing old changes.
        |_| Ok(()),
        |db| db.execute_batch(HISTORY_4),
    ];

    fn store(&self, to: &Connection) -> rusqlite::Result<()> {
        match self {
            ServerWrite::Counters { .. } => put(to, &0u8, self),
            ServerWrite::Installation(device, _) => put(to, &(1u8, device), self),
            ServerWrite::Run(start) => put(to, &(2u8, start.run), self),
            ServerWrite::Node(n) => nodes::put(to, n),
            ServerWrite::Content(c) => {
                execute(to, "INSERT OR IGNORE INTO contents VALUES (?1, ?2)", (c.hash, c.size as i64))
            }
            // Without REPLACE: nothing may ever take the place of an old state.
            ServerWrite::History(n, origin) => execute(
                to,
                "INSERT INTO history VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
                params![
                    n.seq as i64,
                    number(n.id),
                    number(n.parent),
                    n.name,
                    n.content.map(|c| c.hash),
                    n.content.map(|c| c.size as i64),
                    n.attributes.modified,
                    n.attributes.executable,
                    n.deleted,
                    origin.device,
                    origin.time,
                ],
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

fn exists(connection: &Connection, sql: &str, params: impl Params) -> bool {
    must(connection.prepare_cached(sql).and_then(|mut s| s.exists(params)))
}

fn has_version(connection: &Connection, node: NodeId, c: Content) -> bool {
    let sql = "SELECT 1 FROM history WHERE node = ?1 AND hash = ?2 AND size = ?3";
    exists(connection, sql, (number(node), c.hash, c.size as i64))
}

fn versions(connection: &Connection, node: NodeId, limit: usize) -> Vec<Content> {
    let read = || {
        let mut statement = connection.prepare_cached(
            "SELECT hash, size FROM history WHERE node = ?1 AND hash IS NOT NULL
             GROUP BY hash, size ORDER BY max(seq) DESC LIMIT ?2",
        )?;
        let content = |r: &Row| Ok(Content { hash: r.get(0)?, size: r.get::<_, i64>(1)? as u64 });
        statement.query_map((number(node), limit as i64), content)?.collect()
    };
    must(read())
}

/// What is needed to open files, see [`ServerLists`].
impl Reader {
    pub fn has_version(&self, node: NodeId, content: Content) -> bool {
        has_version(&self.connection(), node, content)
    }

    pub fn versions(&self, node: NodeId, limit: usize) -> Vec<Content> {
        versions(&self.connection(), node, limit)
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
        exists(self.connection(), "SELECT 1 FROM contents WHERE hash = ?1 AND size = ?2", (c.hash, c.size as i64))
    }

    fn has_version(&self, node: NodeId, c: Content) -> bool {
        has_version(self.connection(), node, c)
    }

    fn versions(&self, node: NodeId, limit: usize) -> Vec<Content> {
        versions(self.connection(), node, limit)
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

use fileserver_core::client::{ClientState, ClientWrite};
use fileserver_core::protocol::Id;
use fileserver_core::server::{ServerState, ServerWrite};
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Serialize, de::DeserializeOwned};
use std::io;
use std::marker::PhantomData;
use std::path::Path;

/// Changed whenever stored rows can no longer be read by older versions.
const FORMAT: i64 = 1;

/// A write that is kept as one row, until another with the same key follows.
pub trait Row: Serialize + DeserializeOwned {
    type State: Default;

    fn key(&self) -> Vec<u8>;
    /// Only removes the row with this key.
    fn removes(&self) -> bool;
    fn apply(&self, state: &mut Self::State);
}

fn key(table: u8, id: impl Serialize) -> Vec<u8> {
    postcard::to_stdvec(&(table, id)).expect("keys are plain data")
}

impl Row for ClientWrite {
    type State = ClientState;

    fn key(&self) -> Vec<u8> {
        match self {
            ClientWrite::Counters { .. } => key(0, ()),
            ClientWrite::Cursor(_) => key(1, ()),
            ClientWrite::Synced(n) => key(2, n.id),
            ClientWrite::Record(r) => key(3, r.id),
            ClientWrite::DropRecord(id) => key(3, id),
            ClientWrite::Trash(c) | ClientWrite::DropTrash(c) => key(4, c),
        }
    }

    fn removes(&self) -> bool {
        matches!(self, ClientWrite::DropRecord(_) | ClientWrite::DropTrash(_))
    }

    fn apply(&self, state: &mut ClientState) {
        state.apply(self);
    }
}

impl Row for ServerWrite {
    type State = ServerState;

    fn key(&self) -> Vec<u8> {
        match self {
            ServerWrite::Counters { .. } => key(0, ()),
            ServerWrite::Node(n) => key(1, n.id),
            ServerWrite::Content(c) => key(2, c),
            ServerWrite::Version(node, seq, content) => key(3, (node, seq, content)),
            ServerWrite::Applied(id, _) => key(4, id),
            ServerWrite::Merged(from, _) => key(5, from),
            ServerWrite::Installation(device, _) => key(6, device),
        }
    }

    fn removes(&self) -> bool {
        false
    }

    fn apply(&self, state: &mut ServerState) {
        state.apply(self);
    }
}

/// A SQLite database that no other process can open at the same time.
pub struct Db<W> {
    connection: Connection,
    rows: PhantomData<W>,
}

impl<W: Row> Db<W> {
    pub fn open(path: &Path) -> io::Result<Self> {
        let connection = Connection::open(path).map_err(error)?;
        let run = || -> rusqlite::Result<i64> {
            connection.pragma_update(None, "locking_mode", "EXCLUSIVE")?;
            connection.pragma_update(None, "journal_mode", "WAL")?;
            connection.pragma_update(None, "synchronous", "NORMAL")?;
            connection.execute_batch(
                "CREATE TABLE IF NOT EXISTS rows (key BLOB PRIMARY KEY, value BLOB NOT NULL) WITHOUT ROWID;
                 CREATE TABLE IF NOT EXISTS settings (name TEXT PRIMARY KEY, value BLOB NOT NULL) WITHOUT ROWID;",
            )?;
            let empty = connection.query_row("SELECT count(*) FROM settings", [], |r| r.get::<_, i64>(0))? == 0;
            if empty {
                connection.pragma_update(None, "user_version", FORMAT)?;
            }
            connection.query_row("PRAGMA user_version", [], |r| r.get(0))
        };
        let format = run().map_err(error)?;
        if format != FORMAT {
            return Err(io::Error::other(format!("{} has the unknown format {format}", path.display())));
        }
        Ok(Self { connection, rows: PhantomData })
    }

    /// A random ID that belongs to this database.
    pub fn identity(&mut self) -> io::Result<Id> {
        if let Some(id) = self.setting("identity")? {
            return id.try_into().map_err(|_| io::Error::other("damaged identity"));
        }
        let mut id = Id::default();
        getrandom::fill(&mut id).map_err(io::Error::other)?;
        self.set("identity", &id)?;
        Ok(id)
    }

    pub fn setting(&self, name: &str) -> io::Result<Option<Vec<u8>>> {
        let sql = "SELECT value FROM settings WHERE name = ?1";
        self.connection.query_row(sql, [name], |r| r.get(0)).optional().map_err(error)
    }

    pub fn set(&mut self, name: &str, value: &[u8]) -> io::Result<()> {
        let sql = "INSERT OR REPLACE INTO settings VALUES (?1, ?2)";
        self.connection.execute(sql, params![name, value]).map_err(error)?;
        self.sync()
    }

    pub fn load(&self) -> io::Result<W::State> {
        let mut state = W::State::default();
        let mut statement = self.connection.prepare("SELECT value FROM rows").map_err(error)?;
        let mut rows = statement.query([]).map_err(error)?;
        while let Some(row) = rows.next().map_err(error)? {
            let bytes = row.get_ref(0).map_err(error)?.as_blob().map_err(io::Error::other)?;
            postcard::from_bytes::<W>(bytes).map_err(io::Error::other)?.apply(&mut state);
        }
        Ok(state)
    }

    pub fn commit(&mut self, writes: &[W]) -> io::Result<()> {
        let transaction = self.connection.transaction().map_err(error)?;
        {
            let mut put = transaction.prepare_cached("INSERT OR REPLACE INTO rows VALUES (?1, ?2)").map_err(error)?;
            let mut remove = transaction.prepare_cached("DELETE FROM rows WHERE key = ?1").map_err(error)?;
            for write in writes {
                if write.removes() {
                    remove.execute([write.key()]).map_err(error)?;
                } else {
                    let value = postcard::to_stdvec(write).map_err(io::Error::other)?;
                    put.execute(params![write.key(), value]).map_err(error)?;
                }
            }
        }
        transaction.commit().map_err(error)
    }

    /// In this journal mode SQLite writes in order but syncs only when asked
    /// to: one synced transaction takes all earlier ones along.
    pub fn sync(&mut self) -> io::Result<()> {
        let run = || -> rusqlite::Result<()> {
            self.connection.pragma_update(None, "synchronous", "FULL")?;
            let written =
                self.connection.execute("INSERT OR REPLACE INTO settings VALUES ('synced', randomblob(8))", []);
            self.connection.pragma_update(None, "synchronous", "NORMAL")?;
            written.map(|_| ())
        };
        run().map_err(error)
    }
}

fn error(e: rusqlite::Error) -> io::Error {
    match e.sqlite_error_code() {
        Some(rusqlite::ErrorCode::DiskFull) => io::Error::from(io::ErrorKind::StorageFull),
        Some(rusqlite::ErrorCode::DatabaseBusy) => io::Error::other("another process is using this data folder"),
        _ => io::Error::other(e),
    }
}

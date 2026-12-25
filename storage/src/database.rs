use crate::nodes;
use fileserver_core::protocol::Id;
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Serialize, de::DeserializeOwned};
use std::io;
use std::marker::PhantomData;
use std::path::Path;

/// Changed whenever stored data can no longer be read by older versions.
const FORMAT: i64 = 2;
/// In KB. Enough for the inner pages of all indexes with millions of files.
const CACHE: i64 = 32 * 1024;

const SCHEMA: &str = "
    CREATE TABLE settings (name TEXT PRIMARY KEY, value BLOB NOT NULL) STRICT, WITHOUT ROWID;
    -- What is kept in memory: read completely at the start.
    CREATE TABLE state (key BLOB PRIMARY KEY, value BLOB NOT NULL) STRICT, WITHOUT ROWID;";

/// One write of a transaction. Those that belong to the state use `put` and
/// `remove`, all others have their own tables.
pub trait Write: Serialize + DeserializeOwned {
    type State: Default;

    const SCHEMA: &'static str;

    fn store(&self, to: &Connection) -> rusqlite::Result<()>;
    fn apply(&self, state: &mut Self::State);
}

fn bytes(value: &impl Serialize) -> Vec<u8> {
    postcard::to_stdvec(value).expect("plain data")
}

pub fn put(to: &Connection, key: &impl Serialize, value: &impl Serialize) -> rusqlite::Result<()> {
    let sql = "INSERT OR REPLACE INTO state VALUES (?1, ?2)";
    to.prepare_cached(sql)?.execute((bytes(key), bytes(value))).map(|_| ())
}

pub fn remove(to: &Connection, key: &impl Serialize) -> rusqlite::Result<()> {
    to.prepare_cached("DELETE FROM state WHERE key = ?1")?.execute([bytes(key)]).map(|_| ())
}

/// Ends the process if the database can't be read, see `ClientLists`.
pub fn must<T, E: std::fmt::Display>(read: Result<T, E>) -> T {
    read.unwrap_or_else(|e| {
        eprintln!("the database can't be read: {e}");
        std::process::exit(1)
    })
}

/// A SQLite database that no other process can open at the same time.
pub struct Db<W> {
    connection: Connection,
    writes: PhantomData<fn(W)>,
}

impl<W: Write> Db<W> {
    pub fn open(path: &Path) -> io::Result<Self> {
        let connection = Connection::open(path).map_err(error)?;
        connection.set_prepared_statement_cache_capacity(64);
        let run = || -> rusqlite::Result<i64> {
            connection.pragma_update(None, "locking_mode", "EXCLUSIVE")?;
            connection.pragma_update(None, "journal_mode", "WAL")?;
            connection.pragma_update(None, "synchronous", "NORMAL")?;
            connection.pragma_update(None, "cache_size", -CACHE)?;
            let format = || connection.query_row("PRAGMA user_version", [], |r| r.get(0));
            if format()? == 0 {
                let (nodes, own) = (nodes::SCHEMA, W::SCHEMA);
                connection
                    .execute_batch(&format!("BEGIN; {SCHEMA} {nodes} {own} PRAGMA user_version = {FORMAT}; COMMIT;"))?;
            }
            format()
        };
        let format = run().map_err(error)?;
        if format != FORMAT {
            return Err(io::Error::other(format!(
                "{} was written by another version (format {format} instead of {FORMAT})",
                path.display()
            )));
        }
        Ok(Self { connection, writes: PhantomData })
    }

    pub fn connection(&self) -> &Connection {
        &self.connection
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
        let mut statement = self.connection.prepare("SELECT value FROM state").map_err(error)?;
        let mut rows = statement.query([]).map_err(error)?;
        while let Some(row) = rows.next().map_err(error)? {
            let bytes = row.get_ref(0).map_err(error)?.as_blob().map_err(io::Error::other)?;
            postcard::from_bytes::<W>(bytes).map_err(io::Error::other)?.apply(&mut state);
        }
        Ok(state)
    }

    pub fn commit(&mut self, writes: &[W]) -> io::Result<()> {
        let transaction = self.connection.transaction().map_err(error)?;
        writes.iter().try_for_each(|w| w.store(&transaction)).map_err(error)?;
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

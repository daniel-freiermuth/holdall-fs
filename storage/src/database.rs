use crate::nodes;
use fileserver_core::protocol::Id;
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Serialize, de::DeserializeOwned};
use std::fs::{self, File};
use std::io;
use std::marker::PhantomData;
use std::path::Path;

/// The oldest format that can still be upgraded.
const OLDEST: i64 = 2;
/// In KB. Enough for the inner pages of all indexes with millions of files.
const CACHE: i64 = 32 * 1024;

const SCHEMA: &str = "
    CREATE TABLE settings (name TEXT PRIMARY KEY, value BLOB NOT NULL) STRICT, WITHOUT ROWID;
    -- What is kept in memory: read completely at the start.
    CREATE TABLE state (key BLOB PRIMARY KEY, value BLOB NOT NULL) STRICT, WITHOUT ROWID;";

pub(crate) type Upgrade = fn(&Connection) -> rusqlite::Result<()>;

/// One write of a transaction. Those that belong to the state use `put` and
/// `remove`, all others have their own tables.
pub trait Write: Serialize + DeserializeOwned {
    type State: Default;

    const SCHEMA: &'static str;
    /// One step from each format to the next, starting with `OLDEST`.
    ///
    /// Needed whenever stored data changes: tables, but also every type inside
    /// `state` or an answer. `tests/formats.rs` notices such changes. A step
    /// must not use these types, since they will change again.
    const UPGRADES: &'static [Upgrade];

    fn store(&self, to: &Connection) -> rusqlite::Result<()>;
    fn apply(&self, state: &mut Self::State);
}

fn bytes(value: &impl Serialize) -> Vec<u8> {
    postcard::to_stdvec(value).expect("plain data")
}

pub(crate) fn put(to: &Connection, key: &impl Serialize, value: &impl Serialize) -> rusqlite::Result<()> {
    let sql = "INSERT OR REPLACE INTO state VALUES (?1, ?2)";
    to.prepare_cached(sql)?.execute((bytes(key), bytes(value))).map(|_| ())
}

pub(crate) fn remove(to: &Connection, key: &impl Serialize) -> rusqlite::Result<()> {
    to.prepare_cached("DELETE FROM state WHERE key = ?1")?.execute([bytes(key)]).map(|_| ())
}

/// Ends the process if the database can't be read, see `ClientLists`.
pub(crate) fn must<T, E: std::fmt::Display>(read: Result<T, E>) -> T {
    read.unwrap_or_else(|e| {
        eprintln!("the database can't be read: {e}");
        std::process::exit(1)
    })
}

/// A SQLite database that no other process can open at the same time.
pub struct Db<W> {
    connection: Connection,
    /// Something may look synced but isn't: a sync failed, or we don't know what
    /// happened before this start.
    doubtful: bool,
    writes: PhantomData<fn(W)>,
}

fn format(connection: &Connection) -> io::Result<i64> {
    connection.query_row("PRAGMA user_version", [], |r| r.get(0)).map_err(error)
}

/// Goes through all steps at once or not at all, and keeps a copy of the old
/// database beside it.
fn upgrade<W: Write>(connection: &Connection, path: &Path, from: i64) -> io::Result<()> {
    let copy = path.with_added_extension(format!("format-{from}"));
    let unfinished = path.with_added_extension("copy");
    match fs::remove_file(&unfinished) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
        _ => {}
    }
    let name = unfinished.to_str().ok_or_else(|| io::Error::other("the path of the data folder is not valid text"))?;
    connection.execute("VACUUM INTO ?1", [name]).map_err(error)?;
    File::open(&unfinished)?.sync_all()?;
    fs::rename(&unfinished, &copy)?;
    if let Some(folder) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        File::open(folder)?.sync_all()?;
    }

    let run = || -> rusqlite::Result<()> {
        connection.pragma_update(None, "synchronous", "FULL")?;
        let transaction = connection.unchecked_transaction()?;
        let done = (from - OLDEST) as usize;
        W::UPGRADES.iter().skip(done).try_for_each(|step| step(&transaction))?;
        transaction.pragma_update(None, "user_version", Db::<W>::format())?;
        transaction.commit()
    };
    run().map_err(error)
}

impl<W: Write> Db<W> {
    pub fn format() -> i64 {
        OLDEST + W::UPGRADES.len() as i64
    }

    pub fn open(path: &Path) -> io::Result<Self> {
        let connection = Connection::open(path).map_err(error)?;
        connection.set_prepared_statement_cache_capacity(64);
        connection.pragma_update(None, "locking_mode", "EXCLUSIVE").map_err(error)?;
        let found = format(&connection)?;
        let newest = Self::format();
        // Before anything is written.
        if found != 0 && !(OLDEST..=newest).contains(&found) {
            let advice = if found > newest { "newer version; please update" } else { "version that is too old" };
            return Err(io::Error::other(format!("{} was written by a {advice}", path.display())));
        }
        let prepare = || -> rusqlite::Result<()> {
            connection.pragma_update(None, "journal_mode", "WAL")?;
            connection.pragma_update(None, "cache_size", -CACHE)?;
            if found == 0 {
                let (nodes, own) = (nodes::SCHEMA, W::SCHEMA);
                connection
                    .execute_batch(&format!("BEGIN; {SCHEMA} {nodes} {own} PRAGMA user_version = {newest}; COMMIT;"))?;
            }
            Ok(())
        };
        prepare().map_err(error)?;
        if found != 0 && found < newest {
            upgrade::<W>(&connection, path, found)?;
        }
        connection.pragma_update(None, "synchronous", "NORMAL").map_err(error)?;
        Ok(Self { connection, doubtful: true, writes: PhantomData })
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
        if std::mem::replace(&mut self.doubtful, true) {
            self.write_again()?;
        }
        let run = || -> rusqlite::Result<()> {
            self.connection.pragma_update(None, "synchronous", "FULL")?;
            let written =
                self.connection.execute("INSERT OR REPLACE INTO settings VALUES ('synced', randomblob(8))", []);
            self.connection.pragma_update(None, "synchronous", "NORMAL")?;
            written.map(|_| ())
        };
        run().map_err(error)?;
        self.doubtful = false;
        Ok(())
    }

    /// A failed sync is reported only once, and the next one succeeds without
    /// writing anything. Moving everything from the journal into the database
    /// file writes it a second time.
    fn write_again(&self) -> io::Result<()> {
        let sql = "PRAGMA wal_checkpoint(TRUNCATE)";
        let blocked: bool = self.connection.query_row(sql, [], |r| r.get(0)).map_err(error)?;
        if blocked { Err(io::Error::other("the journal of the database is in use")) } else { Ok(()) }
    }
}

fn error(e: rusqlite::Error) -> io::Error {
    match e.sqlite_error_code() {
        Some(rusqlite::ErrorCode::DiskFull) => io::Error::from(io::ErrorKind::StorageFull),
        Some(rusqlite::ErrorCode::DatabaseBusy) => io::Error::other("another process is using this data folder"),
        _ => io::Error::other(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde::Deserialize;
    use std::path::PathBuf;

    #[derive(Serialize, Deserialize)]
    struct Old(u8);
    #[derive(Serialize, Deserialize)]
    struct New(String);
    #[derive(Serialize, Deserialize)]
    struct Failing(String);

    fn to_text(db: &Connection) -> rusqlite::Result<()> {
        let old: Vec<u8> = db.query_row("SELECT value FROM state", [], |r| r.get(0))?;
        put(db, &0u8, &format!("number {}", old[0]))
    }

    macro_rules! stored {
        ($type:ty, $state:ty, $upgrades:expr) => {
            impl Write for $type {
                type State = $state;
                const SCHEMA: &'static str = "";
                const UPGRADES: &'static [Upgrade] = $upgrades;
                fn store(&self, to: &Connection) -> rusqlite::Result<()> {
                    put(to, &0u8, self)
                }
                fn apply(&self, state: &mut $state) {
                    *state = self.0.clone();
                }
            }
        };
    }
    stored!(Old, u8, &[]);
    stored!(New, String, &[to_text, |db| db.execute_batch("CREATE TABLE added (x)")]);
    stored!(Failing, String, &[to_text, |db| db.execute_batch("this is not SQL")]);

    fn old(name: &str) -> PathBuf {
        let folder = std::env::temp_dir().join(format!("fileserver-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&folder);
        fs::create_dir(&folder).unwrap();
        let path = folder.join("test.db");
        Db::<Old>::open(&path).unwrap().commit(&[Old(7)]).unwrap();
        path
    }

    fn files(path: &Path) -> Vec<(String, Vec<u8>)> {
        let files = fs::read_dir(path.parent().unwrap()).unwrap().map(|f| f.unwrap());
        let mut files: Vec<_> =
            files.map(|f| (f.file_name().into_string().unwrap(), fs::read(f.path()).unwrap())).collect();
        files.sort();
        files
    }

    #[test]
    fn upgrades_run_once_and_keep_a_copy() {
        let path = old("upgrade");
        for _ in 0..2 {
            let db = Db::<New>::open(&path).unwrap();
            assert_eq!(db.load().unwrap(), "number 7");
            db.connection().execute("INSERT INTO added VALUES (1)", []).unwrap();
        }
        let copy = path.with_added_extension("format-2");
        assert_eq!(Db::<Old>::open(&copy).unwrap().load().unwrap(), 7);
        fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }

    #[test]
    fn a_failed_upgrade_changes_nothing() {
        let path = old("failing");
        assert!(Db::<Failing>::open(&path).is_err());
        assert_eq!(Db::<Old>::open(&path).unwrap().load().unwrap(), 7);
        assert_eq!(Db::<New>::open(&path).unwrap().load().unwrap(), "number 7");
        fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }

    #[test]
    fn a_newer_database_is_left_alone() {
        let path = old("newer");
        drop(Db::<New>::open(&path).unwrap());
        let before = files(&path);
        let message = Db::<Old>::open(&path).err().unwrap().to_string();
        assert!(message.contains("newer version; please update"), "{message}");
        assert!(files(&path) == before, "files were changed");
        fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }
}

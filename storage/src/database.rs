use crate::contents::create_new;
use crate::nodes;
use holdall_core::protocol::Id;
use rusqlite::{Connection, OptionalExtension, Row, params};
use serde::{Serialize, de::DeserializeOwned};
use std::fs::{self, File, TryLockError};
use std::io;
use std::marker::PhantomData;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread::{self, JoinHandle};

/// The oldest format that can still be upgraded.
const OLDEST: i64 = 2;
/// In KB. Enough for the inner pages of all indexes with millions of files.
const CACHE: i64 = 32 * 1024;
/// How large the journal gets before it is moved into the database.
/// Pages that change often are then only written to the database once.
const JOURNAL: u64 = 32 * 1024 * 1024;
/// So much that moving it doesn't keep up. Then everyone has to wait.
const TOO_MUCH: u64 = 4 * JOURNAL;
/// Pages that are moved while others wait, unless they never get this few.
const FEW: i64 = 100;
/// How often to try that.
const MOST: u32 = 10;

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

#[derive(Clone, Copy, PartialEq)]
enum Doubt {
    Nothing,
    /// Nobody knows what happened before this start.
    Journal,
    /// Writing has failed. The system reports that only once; after that, a sync
    /// succeeds without writing. Writing to the same place again may not help
    /// either (on ext4), so only a new file can be trusted.
    Everything,
}

/// The journal, to sync it while others use the database. SQLite writes there
/// in order, so this takes along everything committed before.
pub struct Journal {
    file: File,
    /// The system reports a failure only once, but everyone has to know.
    failed: Mutex<bool>,
}

impl Journal {
    pub fn sync(&self) -> io::Result<()> {
        let mut failed = self.failed.lock().unwrap_or_else(PoisonError::into_inner);
        if *failed {
            return Err(io::Error::other("the journal of the database couldn't be written before"));
        }
        self.file.sync_data().inspect_err(|_| *failed = true)
    }

    fn has_failed(&self) -> bool {
        *self.failed.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// A SQLite database that no other process can open at the same time.
///
/// ```text
/// x.db         the database, with its journal in x.db-wal and x.db-shm
/// x.db.lock    locked as long as a process uses the database
/// x.db.failed  writing has failed, so x.db must be replaced
/// x.db.copy    unfinished, may be deleted
/// x.db.new     complete and synced; takes the place of x.db and its journal
/// ```
pub struct Db<W> {
    connection: Connection,
    path: PathBuf,
    doubt: Doubt,
    /// Opened after the first sync, so there is nothing it hasn't heard of.
    journal: Option<Arc<Journal>>,
    /// Moves the journal into the database while others go on.
    emptying: Option<JoinHandle<rusqlite::Result<u32>>>,
    /// For those who only read and don't wait for writing.
    reader: Option<Arc<Reader>>,
    writes: PhantomData<fn(W)>,
    // After the connection, so that is closed first.
    /// To sync the database itself. Closing it would also end the connection's locks.
    file: Arc<File>,
    lock: Arc<File>,
}

/// Reads the same database over a connection of its own.
pub struct Reader(Mutex<Connection>);

impl Reader {
    pub(crate) fn connection(&self) -> MutexGuard<'_, Connection> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

fn open_reader(path: &Path) -> io::Result<Connection> {
    let connection = Connection::open(path).map_err(error)?;
    connection.pragma_update(None, "query_only", true).map_err(error)?;
    Ok(connection)
}

impl<W> Drop for Db<W> {
    fn drop(&mut self) {
        // Otherwise it would go on without the lock. The next start finds out what
        // has failed.
        self.emptying.take().map(JoinHandle::join);
    }
}

/// Moves most of the journal into the database file, over a connection of its own.
/// What is written meanwhile stays in the journal. Returns how often it has looked.
fn move_journal(path: &Path, file: &File) -> rusqlite::Result<u32> {
    let connection = Connection::open(path)?;
    let mut moved = 0;
    for looked in 1..=MOST {
        let pages = |r: &Row| Ok((r.get::<_, i64>(1)?, r.get::<_, i64>(2)?));
        let (all, now) = connection.query_row("PRAGMA wal_checkpoint(PASSIVE)", [], pages)?;
        // Less each time, because less is written in a shorter time.
        if all - moved < FEW {
            return Ok(looked);
        }
        moved = now;
        // SQLite does that only if nothing was written meanwhile, and would leave all
        // the waiting to the last step.
        file.sync_data().map_err(|_| {
            // Untested: only a disk that fails gets here, see `just power`.
            let failure = rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_IOERR_FSYNC);
            rusqlite::Error::SqliteFailure(failure, None)
        })?;
    }
    Ok(MOST)
}

fn beside(path: &Path, name: &str) -> PathBuf {
    path.with_added_extension(name)
}

fn journal(path: &Path) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push("-wal");
    name.into()
}

fn remove_file(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

fn sync_folder_of(path: &Path) -> io::Result<()> {
    let folder = path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
    File::open(folder)?.sync_all()
}

/// Writes everything to a new, synced file with this name.
fn copy_to(connection: &Connection, path: &Path, to: &Path) -> io::Result<()> {
    let unfinished = beside(path, "copy");
    remove_file(&unfinished)?;
    let name = unfinished.to_str().ok_or_else(|| io::Error::other("the path of the data folder is not valid text"))?;
    connection.execute("VACUUM INTO ?1", [name]).map_err(error)?;
    File::open(&unfinished)?.sync_all()?;
    fs::rename(&unfinished, to)?;
    sync_folder_of(path)
}

/// Can be interrupted and repeated at any point: as long as the new database is
/// there, only that one counts.
fn finish_replacing(path: &Path) -> io::Result<()> {
    let new = beside(path, "new");
    if new.exists() {
        // This journal belongs to the old database and would damage the new one.
        remove_file(&journal(path))?;
        sync_folder_of(path)?;
        fs::rename(new, path)?;
        sync_folder_of(path)?;
        remove_file(&beside(path, "failed"))?;
    }
    Ok(())
}

fn format(connection: &Connection) -> io::Result<i64> {
    connection.query_row("PRAGMA user_version", [], |r| r.get(0)).map_err(error)
}

/// Goes through all steps at once or not at all, and keeps a copy of the old
/// database beside it.
fn upgrade<W: Write>(connection: &Connection, path: &Path, from: i64) -> io::Result<()> {
    copy_to(connection, path, &beside(path, &format!("format-{from}")))?;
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
        let lock = File::options().create(true).truncate(false).write(true).open(beside(path, "lock"))?;
        lock.try_lock().map_err(|e| match e {
            TryLockError::WouldBlock => io::Error::other("another process is using this data folder"),
            // Untested: only on a file system that can't lock.
            TryLockError::Error(e) => e,
        })?;
        Self::open_locked(path, lock.into())
    }

    fn open_locked(path: &Path, lock: Arc<File>) -> io::Result<Self> {
        finish_replacing(path)?;
        let file = File::options().create(true).truncate(false).write(true).open(path)?.into();
        let connection = Connection::open(path).map_err(error)?;
        connection.set_prepared_statement_cache_capacity(64);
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
            // SQLite would ignore errors on this occasion, see `commit`.
            connection.pragma_update(None, "wal_autocheckpoint", 0)?;
            if found == 0 {
                let (nodes, own) = (nodes::SCHEMA, W::SCHEMA);
                connection
                    .execute_batch(&format!("BEGIN; {SCHEMA} {nodes} {own} PRAGMA user_version = {newest}; COMMIT;"))?;
            }
            Ok(())
        };
        prepare().map_err(error)?;
        if found != 0 && found < newest {
            upgrade::<W>(&connection, path, found).inspect_err(|_| note_failure(path))?;
        }
        connection.pragma_update(None, "synchronous", "NORMAL").map_err(error)?;
        let doubt = if beside(path, "failed").exists() { Doubt::Everything } else { Doubt::Journal };
        let path = path.to_owned();
        Ok(Self {
            connection,
            path,
            doubt,
            journal: None,
            emptying: None,
            reader: None,
            writes: PhantomData,
            file,
            lock,
        })
    }

    pub fn connection(&self) -> &Connection {
        &self.connection
    }

    pub fn reader(&mut self) -> io::Result<Arc<Reader>> {
        let reader = match &self.reader {
            Some(reader) => reader.clone(),
            None => Arc::new(Reader(open_reader(&self.path)?.into())),
        };
        self.reader = Some(reader.clone());
        Ok(reader)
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
        let result = self.connection.execute(sql, params![name, value]);
        self.checked(result.map(|_| ()))?;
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

    fn checked(&mut self, result: rusqlite::Result<()>) -> io::Result<()> {
        if let Err(e) = &result {
            // A full disk is noticed before anything is written.
            if e.sqlite_error_code() == Some(rusqlite::ErrorCode::DiskFull) {
                self.doubt = if self.doubt == Doubt::Nothing { Doubt::Journal } else { self.doubt };
            } else {
                self.doubt = Doubt::Everything;
                note_failure(&self.path);
            }
        }
        result.map_err(error)
    }

    pub fn commit(&mut self, writes: &[W]) -> io::Result<()> {
        let mut run = || {
            let transaction = self.connection.transaction()?;
            writes.iter().try_for_each(|w| w.store(&transaction))?;
            transaction.commit()
        };
        let result = run();
        self.checked(result)?;
        if self.doubt == Doubt::Everything {
            // Trying again could succeed without writing, and then the journal with
            // the only safe copy would be gone. The next sync replaces everything.
            return Ok(());
        }
        let size = fs::metadata(journal(&self.path)).map_or(0, |m| m.len());
        let is_moved = self.emptying.as_ref().is_some_and(JoinHandle::is_finished);
        if is_moved || size > TOO_MUCH {
            // The commit itself has worked. The next sync deals with a failure.
            if let Err(e) = self.empty_journal() {
                eprintln!("the journal of the database can't be emptied: {e}");
            }
        } else if size > JOURNAL && self.emptying.is_none() {
            let (path, file) = (self.path.clone(), self.file.clone());
            self.emptying = Some(thread::spawn(move || move_journal(&path, &file)));
        }
        Ok(())
    }

    /// In this journal mode SQLite writes in order but syncs only when asked
    /// to: one synced transaction takes all earlier ones along.
    pub fn sync(&mut self) -> io::Result<()> {
        if self.journal.as_ref().is_some_and(|j| j.has_failed()) {
            self.doubt = Doubt::Everything;
            note_failure(&self.path);
        }
        match self.doubt {
            Doubt::Nothing => {}
            // Writes a second time what may only be in the system's memory.
            Doubt::Journal => self.empty_journal()?,
            Doubt::Everything => self.replace()?,
        }
        let run = || -> rusqlite::Result<()> {
            self.connection.pragma_update(None, "synchronous", "FULL")?;
            let written =
                self.connection.execute("INSERT OR REPLACE INTO settings VALUES ('synced', randomblob(8))", []);
            self.connection.pragma_update(None, "synchronous", "NORMAL")?;
            written.map(|_| ())
        };
        let result = run();
        self.checked(result)?;
        if self.journal.is_none() {
            let file = File::open(journal(&self.path))?;
            self.journal = Some(Arc::new(Journal { file, failed: Mutex::default() }));
        }
        self.doubt = Doubt::Nothing;
        Ok(())
    }

    /// Syncing this is enough, instead of `sync`. `None` after a failure.
    /// `finish_sync` has to follow.
    pub fn journal(&self) -> Option<Arc<Journal>> {
        self.journal.clone().filter(|_| self.doubt == Doubt::Nothing)
    }

    /// Everything committed before `journal` was called is durable if this
    /// succeeds.
    pub fn finish_sync(&mut self, journal: Option<&Arc<Journal>>) -> io::Result<()> {
        let same = |now: Arc<Journal>| journal.is_some_and(|j| Arc::ptr_eq(&now, j) && !j.has_failed());
        if self.journal().is_some_and(same) { Ok(()) } else { self.sync() }
    }

    /// Moves everything from the journal into the database file.
    fn empty_journal(&mut self) -> io::Result<()> {
        if let Some(moving) = self.emptying.take() {
            self.checked(moving.join().expect("moving the journal has crashed").map(|_| ()))?;
        }
        let sql = "PRAGMA wal_checkpoint(TRUNCATE)";
        let result = self.connection.query_row(sql, [], |r| r.get(0));
        let blocked = matches!(result, Ok(true));
        self.checked(result.map(|_: bool| ()))?;
        if blocked { Err(io::Error::other("the journal of the database is in use")) } else { Ok(()) }
    }

    /// Goes on with a complete copy in a new file.
    fn replace(&mut self) -> io::Result<()> {
        eprintln!("writing to {} has failed; replacing it with a copy", self.path.display());
        // It would go on in the old file, which is replaced because of a failure.
        self.emptying.take().map(JoinHandle::join);
        copy_to(&self.connection, &self.path, &beside(&self.path, "new"))?;
        // From here on only the copy counts. If something fails, the empty
        // database makes the next access end the process, and the next start
        // goes on from here.
        let empty = || Connection::open_in_memory().map_err(error);
        let reader = self.reader.clone();
        // Whoever reads waits until the new one is there.
        let mut reading = reader.as_ref().map(|r| r.connection());
        if let Some(reading) = &mut reading {
            **reading = empty()?;
        }
        self.connection = empty()?;
        *self = Self::open_locked(&self.path, self.lock.clone())?;
        if let Some(reading) = &mut reading {
            **reading = open_reader(&self.path)?;
        }
        drop(reading);
        self.reader = reader;
        Ok(())
    }
}

/// So that the next start knows of it, too. If not even this can be written,
/// only a restart of the system helps, which reads everything from the disk.
fn note_failure(path: &Path) {
    let note = beside(path, "failed");
    if !note.exists()
        && let Err(e) = create_new(&note)
    {
        eprintln!("the failure can't be noted: {e}");
    }
}

fn error(e: rusqlite::Error) -> io::Error {
    match e.sqlite_error_code() {
        Some(rusqlite::ErrorCode::DiskFull) => io::Error::from(io::ErrorKind::StorageFull),
        _ => io::Error::other(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde::Deserialize;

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
        let folder = std::env::temp_dir().join(format!("holdall-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&folder);
        fs::create_dir(&folder).unwrap();
        let path = folder.join("test.db");
        Db::<Old>::open(&path).unwrap().commit(&[Old(7)]).unwrap();
        path
    }

    #[test]
    fn a_failure_leads_to_a_new_file() {
        let path = old("failed");
        let mut db = Db::<Old>::open(&path).unwrap();
        db.sync().unwrap();
        let inode = |path: &Path| std::os::unix::fs::MetadataExt::ino(&fs::metadata(path).unwrap());
        let first = inode(&path);
        db.commit(&[Old(8)]).unwrap();
        db.sync().unwrap();
        assert_eq!(inode(&path), first, "replaced without need");

        let failure = rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_IOERR_FSYNC);
        assert!(db.checked(Err(rusqlite::Error::SqliteFailure(failure, None))).is_err());
        db.sync().unwrap();
        let replaced = inode(&path);
        assert_ne!(replaced, first, "still the same file");
        assert!(db.checked(Err(rusqlite::Error::SqliteFailure(failure, None))).is_err());
        // The next start knows of it as well.
        drop(db);
        let mut db = Db::<Old>::open(&path).unwrap();
        db.commit(&[Old(9)]).unwrap();
        db.sync().unwrap();
        assert_ne!(inode(&path), replaced, "still the same file after a restart");
        assert_eq!(db.load().unwrap(), 9);
        let second = inode(&path);
        db.commit(&[Old(10)]).unwrap();
        db.sync().unwrap();
        drop(db);
        assert_eq!(Db::<Old>::open(&path).unwrap().load().unwrap(), 10);
        assert_eq!(inode(&path), second, "replaced again");
        fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }

    #[test]
    fn a_failure_outside_leads_to_a_new_file() {
        let path = old("outside");
        let mut db = Db::<Old>::open(&path).unwrap();
        assert!(db.journal().is_none(), "nobody knows what happened before");
        db.finish_sync(None).unwrap();
        let inode = || std::os::unix::fs::MetadataExt::ino(&fs::metadata(&path).unwrap());
        let first = inode();
        db.commit(&[Old(8)]).unwrap();
        let journal = db.journal().unwrap();
        journal.sync().unwrap();
        db.finish_sync(Some(&journal)).unwrap();
        assert_eq!(inode(), first, "replaced without need");

        *journal.failed.lock().unwrap() = true;
        assert!(journal.sync().is_err(), "a failure was forgotten");
        let reader = db.reader().unwrap();
        let read = || reader.connection().query_row("SELECT value FROM state", [], |r| r.get::<_, Vec<u8>>(0)).unwrap();
        assert_eq!(read(), [8]);
        db.finish_sync(Some(&journal)).unwrap();
        assert_eq!(read(), [8]);
        let second = inode();
        assert_ne!(second, first, "still the same file");
        // It belongs to the old file, so it says nothing about this one.
        db.commit(&[Old(9)]).unwrap();
        db.finish_sync(Some(&journal)).unwrap();
        assert_eq!(inode(), second, "replaced again");
        assert_eq!(db.load().unwrap(), 9);
        assert_eq!(read(), [9], "still reads the old file");

        // The same if that one hasn't failed itself.
        let journal = db.journal().unwrap();
        db.doubt = Doubt::Everything;
        db.sync().unwrap();
        db.commit(&[Old(10)]).unwrap();
        let before = db.setting("synced").unwrap();
        db.finish_sync(Some(&journal)).unwrap();
        assert_ne!(db.setting("synced").unwrap(), before, "taken for synced because of another file");

        // This can't be synced. The system would report it every time, but a
        // disk does so only once.
        let journal = Journal { file: File::open("/dev/null").unwrap(), failed: Mutex::default() };
        assert!(journal.sync().is_err());
        assert!(journal.has_failed(), "a failure was forgotten");
        fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }

    #[test]
    fn replacing_can_be_interrupted() {
        for step in 0..3 {
            let path = old(&format!("interrupted-{step}"));
            let mut db = Db::<Old>::open(&path).unwrap();
            db.commit(&[Old(8)]).unwrap();
            let new = beside(&path, "new");
            copy_to(&db.connection, &path, &new).unwrap();
            // Nothing written after the copy counts, nor does the old journal.
            db.commit(&[Old(9)]).unwrap();
            let left = fs::read(journal(&path)).unwrap();
            drop(db);
            match step {
                0 => fs::write(journal(&path), left).unwrap(),
                1 => {}
                _ => fs::rename(&new, &path).unwrap(),
            }
            assert_eq!(Db::<Old>::open(&path).unwrap().load().unwrap(), 8, "step {step}");
            assert!(!new.exists());
            fs::remove_dir_all(path.parent().unwrap()).unwrap();
        }
    }

    #[test]
    fn the_journal_stays_small() {
        let path = old("journal");
        let mut db = Db::<Old>::open(&path).unwrap();
        let size = || fs::metadata(journal(&path)).unwrap().len();
        let (mut before, mut emptied) = (size(), 0);
        // More than `TOO_MUCH`, in case emptying is slow.
        for n in 0..40_000 {
            db.commit(&[Old(n as u8)]).unwrap();
            assert!(size() < TOO_MUCH * 11 / 10);
            emptied += u32::from(size() < before);
            before = size();
        }
        assert!(emptied > 0);
        drop(db);
        assert_eq!(Db::<Old>::open(&path).unwrap().load().unwrap(), (39_999 % 256) as u8);
        fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }

    /// Writes more than fits into the journal.
    fn fill_journal(db: &mut Db<Old>) {
        db.connection.execute_batch("CREATE TABLE IF NOT EXISTS large (x)").unwrap();
        db.connection.execute("INSERT INTO large VALUES (randomblob(?1))", [JOURNAL as i64]).unwrap();
    }

    #[test]
    fn a_failure_while_emptying_leads_to_a_new_file() {
        let path = old("emptying");
        let mut db = Db::<Old>::open(&path).unwrap();
        db.sync().unwrap();
        let inode = || std::os::unix::fs::MetadataExt::ino(&fs::metadata(&path).unwrap());
        let first = inode();
        fill_journal(&mut db);
        db.commit(&[Old(8)]).unwrap();
        let moving = db.emptying.take().expect("the journal is full");
        moving.join().unwrap().unwrap();

        let failure = rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_IOERR_FSYNC);
        db.emptying = Some(thread::spawn(move || Err(rusqlite::Error::SqliteFailure(failure, None))));
        while !db.emptying.as_ref().unwrap().is_finished() {
            thread::yield_now();
        }
        db.commit(&[Old(9)]).unwrap();
        assert!(db.journal().is_none(), "a failure was forgotten");
        // It has the only copy that is certainly on the disk.
        let size = || fs::metadata(journal(&path)).unwrap().len();
        let before = size();
        db.commit(&[Old(9)]).unwrap();
        assert!(db.emptying.is_none() && size() >= before, "tries again and throws the journal away");
        db.sync().unwrap();
        assert_ne!(inode(), first, "still the same file");
        assert_eq!(db.load().unwrap(), 9);
        fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }

    /// Otherwise everyone would wait for the disk.
    #[test]
    fn the_journal_is_emptied_beside_everything_else() {
        let path = old("beside");
        let mut db = Db::<Old>::open(&path).unwrap();
        fill_journal(&mut db);
        assert_eq!(move_journal(&path, &db.file).unwrap(), 2, "once more for what came meanwhile");
        assert!(fs::metadata(&path).unwrap().len() > JOURNAL, "it isn't in the database");

        let (release, wait) = std::sync::mpsc::channel();
        db.emptying = Some(thread::spawn(move || {
            // Not forever, if someone waits for this by mistake.
            let _ = wait.recv_timeout(std::time::Duration::from_secs(5));
            Ok(0)
        }));
        db.commit(&[Old(8)]).unwrap();
        assert!(fs::metadata(journal(&path)).unwrap().len() > JOURNAL, "waited for it");
        release.send(()).expect("nobody waits for it");
        while !db.emptying.as_ref().unwrap().is_finished() {
            thread::yield_now();
        }
        db.commit(&[Old(9)]).unwrap();
        assert_eq!(fs::metadata(journal(&path)).unwrap().len(), 0);
        drop(db);
        assert_eq!(Db::<Old>::open(&path).unwrap().load().unwrap(), 9);
        fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }

    #[test]
    fn too_much_makes_everyone_wait() {
        let path = old("too-much");
        let mut db = Db::<Old>::open(&path).unwrap();
        (0..4).for_each(|_| fill_journal(&mut db));
        db.emptying = Some(thread::spawn(|| {
            thread::sleep(std::time::Duration::from_millis(500));
            Ok(0)
        }));
        db.commit(&[Old(8)]).unwrap();
        assert!(db.emptying.is_none(), "the journal grows without an end");
        assert_eq!(fs::metadata(journal(&path)).unwrap().len(), 0);
        fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }

    #[test]
    fn a_few_pages_are_left_for_the_last_step() {
        let path = old("few");
        let mut db = Db::<Old>::open(&path).unwrap();
        db.empty_journal().unwrap();
        for more in [-1, 0] {
            // 32 bytes at the start, and 24 before each page.
            let all = || fs::metadata(journal(&path)).unwrap().len().saturating_sub(32) as i64 / (4096 + 24);
            (0..FEW + more - all()).for_each(|n| db.commit(&[Old(n as u8)]).unwrap());
            assert_eq!(all(), FEW + more, "each change adds one page");
            assert_eq!(i64::from(move_journal(&path, &db.file).unwrap()), 2 + more);
            db.empty_journal().unwrap();
        }
        drop(db);
        fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }

    /// Another process may use the database right afterwards.
    #[test]
    fn closing_waits_until_nobody_uses_it() {
        let path = old("closing");
        let mut db = Db::<Old>::open(&path).unwrap();
        let ended = Arc::new(Mutex::new(false));
        let ends = ended.clone();
        db.emptying = Some(thread::spawn(move || {
            thread::sleep(std::time::Duration::from_millis(200));
            *ends.lock().unwrap() = true;
            Ok(0)
        }));
        drop(db);
        assert!(*ended.lock().unwrap());
        fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }

    /// Then the cache is emptied, and it is tried again.
    #[test]
    fn a_full_disk_is_recognized() {
        let full = rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_FULL);
        assert_eq!(error(rusqlite::Error::SqliteFailure(full, None)).kind(), io::ErrorKind::StorageFull);
    }

    #[test]
    fn only_one_can_use_a_database() {
        let path = old("locked");
        let mut db = Db::<Old>::open(&path).unwrap();
        let refused = || Db::<Old>::open(&path).err().unwrap().to_string();
        assert_eq!(refused(), "another process is using this data folder");
        db.doubt = Doubt::Everything;
        db.sync().unwrap();
        assert_eq!(refused(), "another process is using this data folder");
        drop(db);
        assert!(Db::<Old>::open(&path).is_ok());
        fs::remove_dir_all(path.parent().unwrap()).unwrap();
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

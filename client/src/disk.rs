use crate::cache::{Cache, Item, Place};
use fileserver_core::client::{ClientState, ClientWrite};
use fileserver_core::disk::{ClientDisk, Database, Result, Stopped};
use fileserver_core::protocol::{Content, Id};
use fileserver_storage::{Contents, Db, Journal, has_one_name, parse_name};
use std::fs::{self, File};
use std::io;
use std::os::unix::fs::{FileExt, MetadataExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

/// New content for a file.
pub enum Saved {
    Empty,
    /// A finished working copy.
    Copy(PathBuf, Content),
}

/// What can be removed at any time, because the server has it.
pub struct Store {
    whole: Contents,
    partial: PathBuf,
}

impl Store {
    fn partial_path(&self, content: Content) -> PathBuf {
        let path = self.whole.path(content);
        self.partial.join(path.file_name().expect("contents have names"))
    }

    /// `None` if it isn't here, or if the file can't be the right one.
    fn open_whole(&self, content: Content) -> Option<File> {
        let path = self.whole.path(content);
        let file = File::open(&path).ok()?;
        let right = file.metadata().is_ok_and(|m| m.len() == content.size) && has_one_name(&file).is_ok_and(|one| one);
        if !right {
            eprintln!("{} is not the right file; it will be fetched again", path.display());
            let _ = fs::remove_file(path);
            return None;
        }
        touch(&file);
        Some(file)
    }

    /// The file that collects the parts, where to remember which are there,
    /// and which were there last time.
    pub fn open_download(&self, content: Content) -> io::Result<(File, PathBuf, Option<Vec<u8>>)> {
        let path = self.partial_path(content);
        let known = path.with_added_extension("known");
        if File::open(&path).and_then(|f| has_one_name(&f)).is_ok_and(|one| !one) {
            fs::remove_file(&path)?; // Writing to it would damage another file.
        }
        let file = File::options().read(true).write(true).create(true).truncate(false).open(&path)?;
        touch(&file);
        if content.size > 0 && file.metadata()?.len() == content.size {
            let saved = match fs::read(&known) {
                Err(e) if e.kind() == io::ErrorKind::NotFound => None,
                saved => Some(saved?),
            };
            return Ok((file, known, saved));
        }
        // A new file. What is known about an older one doesn't apply to it,
        // and must not come back after a power cut.
        if known.exists() {
            fs::remove_file(&known)?;
            File::open(&self.partial)?.sync_all()?;
        }
        file.set_len(content.size)?;
        Ok((file, known, None))
    }

    /// All parts are there and synced.
    pub fn finish_download(&self, content: Content) -> io::Result<()> {
        let path = self.partial_path(content);
        self.whole.adopt(&path, content)?;
        match fs::remove_file(path.with_added_extension("known")) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        }
    }

    pub fn items(&self) -> io::Result<Vec<Item>> {
        let whole = self.whole.list_with_times()?.into_iter();
        let mut items: Vec<Item> =
            whole.map(|(content, used)| Item { content, place: Place::Whole, used, bytes: content.size }).collect();
        for file in fs::read_dir(&self.partial)? {
            let file = file?;
            let Some(content) = file.file_name().to_str().and_then(parse_name) else { continue };
            match file.metadata() {
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                data => {
                    let data = data?;
                    let (used, bytes) = (data.modified()?, data.blocks() * 512);
                    items.push(Item { content, place: Place::Partial, used, bytes });
                }
            }
        }
        Ok(items)
    }

    pub fn remove(&self, content: Content, place: Place) -> io::Result<()> {
        match place {
            Place::Whole => fs::remove_file(self.whole.path(content)),
            Place::Partial => {
                let path = self.partial_path(content);
                fs::remove_file(&path)?;
                match fs::remove_file(path.with_added_extension("known")) {
                    Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
                    _ => Ok(()),
                }
            }
        }
    }
}

/// Remembers that a file was used, for `Item::used`.
fn touch(file: &File) {
    let now = SystemTime::now();
    let recent = file
        .metadata()
        .and_then(|m| m.modified())
        .is_ok_and(|t| now.duration_since(t).is_ok_and(|age| age < Duration::from_secs(1)));
    if !recent {
        // Without it, the file is only removed too early.
        let _ = file.set_modified(now);
    }
}

/// ```text
/// client.db  file list and pending changes
/// pending/   content the server has not confirmed; never cleaned up
/// cache/     content the server has; may be deleted at any time
/// partial/   content of which only some parts are here
/// open/      working copies of files being written
/// recovered/ working copies left over from a crash
/// ```
pub struct Disk {
    folder: PathBuf,
    db: Db<ClientWrite>,
    pending: Arc<Contents>,
    pub store: Arc<Store>,
    pub cache: Arc<Cache>,
    next_file: u64,
    /// Why the last operation was stopped.
    pub failure: Option<i32>,
    /// Counts everything that was written or read again.
    pub changes: u64,
}

impl Disk {
    pub fn open(folder: &Path, cache: Arc<Cache>) -> io::Result<Self> {
        fs::create_dir_all(folder.join("open"))?;
        fs::create_dir_all(folder.join("recovered"))?;
        fs::create_dir_all(folder.join("partial"))?;
        let mut disk = Self {
            db: Db::open(&folder.join("client.db"))?,
            pending: Arc::new(Contents::open(folder.join("pending"))?),
            store: Arc::new(Store { whole: Contents::open(folder.join("cache"))?, partial: folder.join("partial") }),
            cache,
            folder: folder.to_owned(),
            next_file: 0,
            failure: None,
            changes: 0,
        };
        disk.recover()?;
        for content in disk.pending.list()? {
            if !disk.pending.separate(content)? {
                disk.set_aside(&disk.pending.path(content))?;
            }
        }
        Ok(disk)
    }

    /// Working copies that still exist were being written when the client died.
    fn recover(&mut self) -> io::Result<()> {
        for file in fs::read_dir(self.folder.join("open"))? {
            let file = file?;
            if file.metadata()?.len() == 0 {
                fs::remove_file(file.path())?;
            } else {
                self.set_aside(&file.path())?;
            }
        }
        Ok(())
    }

    /// Pending content that no record uses, because the power went off while it
    /// was saved. It may be damaged, so it must not stand in for a file with the
    /// same content.
    pub fn set_unused_aside(&mut self, contents: Vec<Content>) -> io::Result<()> {
        for content in contents {
            let path = self.pending.path(content);
            if fs::metadata(&path)?.len() == 0 {
                fs::remove_file(path)?;
            } else {
                self.set_aside(&path)?;
            }
        }
        Ok(())
    }

    /// Keeps a file that can't be stored where it belongs.
    pub fn set_aside(&mut self, file: &Path) -> io::Result<()> {
        let name = file.file_name().expect("working copies have names").to_string_lossy();
        let folder = self.folder.join("recovered");
        let free = (0..u32::MAX).map(|n| folder.join(format!("{n}-{name}"))).find(|p| !p.exists());
        fs::rename(file, free.expect("there is always a free number"))
    }

    pub fn recovered(&self) -> io::Result<Vec<PathBuf>> {
        fs::read_dir(self.folder.join("recovered"))?.map(|f| Ok(f?.path())).collect()
    }

    pub fn identity(&mut self) -> io::Result<Id> {
        self.db.identity()
    }

    pub fn db(&mut self) -> &mut Db<ClientWrite> {
        &mut self.db
    }

    /// A new empty file. Its name helps to recognise it after a crash.
    pub fn working_copy(&mut self, name: &str) -> io::Result<(PathBuf, File)> {
        loop {
            self.next_file += 1;
            let name = &name[..name.floor_char_boundary(200)];
            let path = self.folder.join("open").join(format!("{}-{name}", self.next_file));
            match File::options().read(true).write(true).create_new(true).open(&path) {
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
                file => return Ok((path, file?)),
            }
        }
    }

    pub fn open_content(&self, content: Content) -> Option<File> {
        File::open(self.pending.path(content)).ok().or_else(|| self.store.open_whole(content))
    }

    pub fn pending(&self) -> Arc<Contents> {
        self.pending.clone()
    }

    /// See `Db::finish_sync`.
    pub fn finish_sync(&mut self, journal: Option<&Arc<Journal>>) -> Result<()> {
        self.db.finish_sync(journal).map_err(|e| self.stop(e))
    }

    fn move_to_cache(&self, content: Content) -> io::Result<()> {
        let path = self.pending.path(content);
        // Without this a power cut could leave a damaged cached file.
        match self.pending.sync_bytes(content) {
            Ok(()) => {
                self.store.whole.adopt(&path, content)?;
                self.cache.added(content.size);
                Ok(())
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(e) => {
                eprintln!("can't keep an uploaded file: {e}");
                fs::remove_file(&path)
            }
        }
    }

    pub fn stop(&mut self, e: io::Error) -> Stopped {
        eprintln!("local storage failed: {e}");
        self.failure = Some(match e.kind() {
            io::ErrorKind::StorageFull => libc::ENOSPC,
            _ => e.raw_os_error().unwrap_or(libc::EIO),
        });
        Stopped
    }
}

impl Database for Disk {
    type State = ClientState;
    type Write = ClientWrite;
    type Lists = Db<ClientWrite>;

    fn load(&mut self) -> Result<ClientState> {
        self.changes += 1;
        let state = self.db.load().map_err(|e| self.stop(e))?;
        // Syncing anything else may have failed before, which the system reports
        // only once, perhaps to a process that has ended.
        let synced = state.synced_contents();
        let found = self.pending.list().map_err(|e| self.stop(e))?;
        found.into_iter().filter(|c| !synced.contains(c)).for_each(|c| self.pending.distrust(c));
        Ok(state)
    }

    fn commit(&mut self, writes: &[ClientWrite]) -> Result<()> {
        self.changes += 1;
        self.db.commit(writes).map_err(|e| self.stop(e))
    }

    fn sync_db(&mut self) -> Result<()> {
        self.db.sync().map_err(|e| self.stop(e))
    }

    fn lists(&self) -> &Db<ClientWrite> {
        &self.db
    }
}

impl ClientDisk for Disk {
    type Source = Saved;

    fn put_content(&mut self, source: Saved) -> Result<Content> {
        let (content, stored) = match source {
            Saved::Empty => (Content::of(&[]), self.pending.adopt_empty()),
            Saved::Copy(path, content) => (content, self.pending.adopt(&path, content)),
        };
        stored.map_err(|e| self.stop(e))?;
        Ok(content)
    }

    fn sync_contents(&mut self, contents: &[Content]) -> Result<()> {
        self.pending.sync(contents).map_err(|e| self.stop(e))
    }

    fn is_intact(&mut self, content: Content) -> Result<bool> {
        self.pending.is_intact(content).map_err(|e| self.stop(e))
    }

    fn read_content(&mut self, content: Content, offset: u64, len: u64) -> Result<Option<Vec<u8>>> {
        let mut bytes = vec![0; len as usize];
        let read = File::open(self.pending.path(content)).and_then(|f| f.read_exact_at(&mut bytes, offset));
        Ok(read.is_ok().then_some(bytes))
    }

    fn delete_content(&mut self, content: Content) -> Result<()> {
        self.move_to_cache(content).map_err(|e| self.stop(e))
    }

    fn list_contents(&mut self) -> Result<Vec<Content>> {
        self.pending.list().map_err(|e| self.stop(e))
    }
}

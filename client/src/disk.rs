use fileserver_core::client::{ClientState, ClientWrite};
use fileserver_core::disk::{ClientDisk, Database, Result, Stopped};
use fileserver_core::protocol::{Content, Id};
use fileserver_storage::{Contents, Db};
use std::fs::{self, File};
use std::io;
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// A finished working copy.
pub struct Saved {
    pub path: PathBuf,
    pub content: Content,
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
    cache: Contents,
    next_file: u64,
    /// Why the last operation was stopped.
    pub failure: Option<i32>,
}

impl Disk {
    pub fn open(folder: &Path) -> io::Result<Self> {
        fs::create_dir_all(folder.join("open"))?;
        fs::create_dir_all(folder.join("recovered"))?;
        fs::create_dir_all(folder.join("partial"))?;
        let mut disk = Self {
            db: Db::open(&folder.join("client.db"))?,
            pending: Arc::new(Contents::open(folder.join("pending"))?),
            cache: Contents::open(folder.join("cache"))?,
            folder: folder.to_owned(),
            next_file: 0,
            failure: None,
        };
        disk.recover()?;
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

    /// Keeps a file that can't be stored where it belongs.
    pub fn set_aside(&mut self, file: &Path) -> io::Result<()> {
        let name = file.file_name().expect("working copies have names").to_string_lossy();
        let folder = self.folder.join("recovered");
        let free = (0..).map(|n| folder.join(format!("{n}-{name}"))).find(|p| !p.exists());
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

    fn partial(&self, content: Content) -> PathBuf {
        let path = self.cache.path(content);
        self.folder.join("partial").join(path.file_name().expect("contents have names"))
    }

    /// The file that collects the parts, where to remember which are there,
    /// and which were there last time.
    pub fn open_download(&self, content: Content) -> io::Result<(File, PathBuf, Option<Vec<u8>>)> {
        let path = self.partial(content);
        let known = path.with_added_extension("known");
        let file = File::options().read(true).write(true).create(true).truncate(false).open(&path)?;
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
            File::open(self.folder.join("partial"))?.sync_all()?;
        }
        file.set_len(content.size)?;
        Ok((file, known, None))
    }

    /// All parts are there and synced.
    pub fn finish_download(&self, content: Content) -> io::Result<()> {
        let path = self.partial(content);
        self.cache.adopt(&path, content)?;
        match fs::remove_file(path.with_added_extension("known")) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        }
    }

    pub fn open_content(&self, content: Content) -> Option<File> {
        [&self.pending, &self.cache].into_iter().find_map(|c| File::open(c.path(content)).ok())
    }

    pub fn pending(&self) -> Arc<Contents> {
        self.pending.clone()
    }

    pub fn pending_path(&self, content: Content) -> PathBuf {
        self.pending.path(content)
    }

    fn move_to_cache(&self, content: Content) -> io::Result<()> {
        let path = self.pending.path(content);
        match File::open(&path) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
            file => {
                // Without this a power cut could leave a damaged cached file.
                file?.sync_all()?;
                self.cache.adopt(&path, content)
            }
        }
    }

    fn stop(&mut self, e: io::Error) -> Stopped {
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
        self.db.load().map_err(|e| self.stop(e))
    }

    fn commit(&mut self, writes: &[ClientWrite]) -> Result<()> {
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
        self.pending.adopt(&source.path, source.content).map_err(|e| self.stop(e))?;
        Ok(source.content)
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

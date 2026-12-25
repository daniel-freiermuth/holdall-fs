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
/// open/      working copies of files being written, and downloads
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
            let name = file.file_name();
            if name.as_encoded_bytes().starts_with(b"download-") || file.metadata()?.len() == 0 {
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

    pub fn download(&mut self) -> io::Result<(PathBuf, File)> {
        self.next_file += 1;
        let path = self.folder.join("open").join(format!("download-{}", self.next_file));
        let file = File::options().read(true).write(true).create(true).truncate(true).open(&path)?;
        Ok((path, file))
    }

    /// Takes a complete and synced download.
    pub fn add_to_cache(&self, path: &Path, content: Content) -> io::Result<()> {
        self.cache.adopt(path, content)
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

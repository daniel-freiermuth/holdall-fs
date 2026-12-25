use fileserver_core::disk::{Database, Result, ServerDisk, Stopped};
use fileserver_core::protocol::{Content, Id};
use fileserver_core::server::{ServerState, ServerWrite};
use fileserver_storage::{Contents, Db, hash_file};
use std::fs::{self, File, Permissions};
use std::io;
use std::os::unix::fs::{FileExt, PermissionsExt};
use std::path::{Path, PathBuf};

pub struct Disk {
    db: Db<ServerWrite>,
    contents: Contents,
    /// Parts of uploads in progress. Worthless after a restart.
    uploads: PathBuf,
    finished: Vec<Content>,
}

impl Disk {
    pub fn open(folder: &Path) -> io::Result<Self> {
        fs::create_dir_all(folder)?;
        let db = Db::open(&folder.join("server.db"))?;
        let uploads = folder.join("uploads");
        if uploads.exists() {
            fs::remove_dir_all(&uploads)?;
        }
        fs::create_dir(&uploads)?;
        let contents = Contents::open(folder.join("contents"))?;
        Ok(Self { db, contents, uploads, finished: Vec::new() })
    }

    pub fn identity(&mut self) -> io::Result<Id> {
        self.db.identity()
    }

    pub fn path(&self, content: Content) -> PathBuf {
        self.contents.path(content)
    }

    fn upload(&self, content: Content) -> PathBuf {
        self.uploads.join(self.contents.path(content).file_name().expect("contents have names"))
    }

    fn write_part(&self, content: Content, offset: u64, bytes: &[u8]) -> io::Result<()> {
        let file = File::options().create(true).truncate(false).write(true).open(self.upload(content))?;
        file.write_all_at(bytes, offset)
    }

    fn finish(&mut self, content: Content) -> io::Result<bool> {
        let upload = self.upload(content);
        let file = File::open(&upload)?;
        if hash_file(&file)? != content {
            fs::remove_file(&upload)?;
            return Ok(false);
        }
        file.set_permissions(Permissions::from_mode(0o444))?;
        self.contents.adopt(&upload, content)?;
        self.finished.push(content);
        Ok(true)
    }
}

fn stop(e: io::Error) -> Stopped {
    eprintln!("storage failed: {e}");
    Stopped
}

impl Database for Disk {
    type State = ServerState;
    type Write = ServerWrite;
    type Lists = Db<ServerWrite>;

    fn load(&mut self) -> Result<ServerState> {
        self.db.load().map_err(stop)
    }

    fn commit(&mut self, writes: &[ServerWrite]) -> Result<()> {
        self.db.commit(writes).map_err(stop)
    }

    fn sync_db(&mut self) -> Result<()> {
        self.db.sync().map_err(stop)
    }

    fn lists(&self) -> &Db<ServerWrite> {
        &self.db
    }
}

impl ServerDisk for Disk {
    fn put_part(&mut self, content: Content, offset: u64, bytes: &[u8]) -> Result<()> {
        self.write_part(content, offset, bytes).map_err(stop)
    }

    fn finish_upload(&mut self, content: Content) -> Result<bool> {
        self.finish(content).map_err(stop)
    }

    fn sync_uploads(&mut self) -> Result<()> {
        self.contents.sync(&self.finished).map_err(stop)?;
        self.finished.clear();
        Ok(())
    }
}

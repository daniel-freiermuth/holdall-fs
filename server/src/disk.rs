use crate::trees::Trees;
use fileserver_core::disk::{Database, Result, ServerDisk, Stopped};
use fileserver_core::protocol::{Content, Id};
use fileserver_core::server::{ServerState, ServerWrite};
use fileserver_storage::{Contents, Db, hash_tree};
use std::fs::{self, DirBuilder, File, Permissions};
use std::io;
use std::os::unix::fs::{DirBuilderExt, FileExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// Nobody else on this machine may read what is inside.
pub(crate) fn create_folder(folder: &Path) -> io::Result<()> {
    DirBuilder::new().recursive(true).mode(0o700).create(folder)
}

pub(crate) struct Disk {
    db: Db<ServerWrite>,
    contents: Contents,
    pub trees: Arc<Trees>,
    /// Parts of uploads in progress. Worthless after a restart.
    uploads: PathBuf,
    finished: Vec<Content>,
}

impl Disk {
    pub(crate) fn open(folder: &Path) -> io::Result<Self> {
        create_folder(folder)?;
        let db = Db::open(&folder.join("server.db"))?;
        let uploads = folder.join("uploads");
        if uploads.exists() {
            fs::remove_dir_all(&uploads)?;
        }
        fs::create_dir(&uploads)?;
        let contents = Contents::open(folder.join("contents"))?;
        let trees = Arc::new(Trees::open(folder.join("trees"))?);
        Ok(Self { db, contents, trees, uploads, finished: Vec::new() })
    }

    pub(crate) fn identity(&mut self) -> io::Result<Id> {
        self.db.identity()
    }

    pub(crate) fn path(&self, content: Content) -> PathBuf {
        self.contents.path(content)
    }

    fn upload(&self, device: u32, content: Content) -> PathBuf {
        let hash = blake3::Hash::from_bytes(content.hash).to_hex();
        self.uploads.join(format!("{device}-{hash}.{}", content.size))
    }

    fn write_part(&self, device: u32, content: Content, offset: u64, bytes: &[u8]) -> io::Result<()> {
        let file = File::options().create(true).truncate(false).write(true).open(self.upload(device, content))?;
        file.write_all_at(bytes, offset)
    }

    fn finish(&mut self, device: u32, content: Content) -> io::Result<bool> {
        let upload = self.upload(device, content);
        let file = File::open(&upload)?;
        let (found, tree) = hash_tree(&file)?;
        if found != content {
            fs::remove_file(&upload)?;
            return Ok(false);
        }
        file.set_permissions(Permissions::from_mode(0o444))?;
        self.contents.replace(&upload, content)?;
        self.trees.write(content, &tree);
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
        // Parts that arrived before are forgotten, and with them these.
        self.finished.clear();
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
    fn put_part(&mut self, device: u32, content: Content, offset: u64, bytes: &[u8]) -> Result<()> {
        self.write_part(device, content, offset, bytes).map_err(stop)
    }

    fn finish_upload(&mut self, device: u32, content: Content) -> Result<bool> {
        self.finish(device, content).map_err(stop)
    }

    fn sync_uploads(&mut self) -> Result<()> {
        self.contents.sync(&self.finished).map_err(stop)?;
        self.finished.clear();
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_intact_uploads_are_stored() {
        let folder = std::env::temp_dir().join(format!("fileserver-uploads-{}", std::process::id()));
        let _ = fs::remove_dir_all(&folder);
        let mut disk = Disk::open(&folder).unwrap();
        let content = Content::of(b"0123456789");

        disk.put_part(1, content, 0, b"01234").unwrap();
        disk.put_part(2, content, 5, b"wrong").unwrap();
        disk.put_part(2, content, 0, b"01234").unwrap();
        assert!(!disk.finish_upload(2, content).unwrap());
        assert!(!disk.path(content).exists(), "damaged content was stored");

        // The other device is not affected.
        disk.put_part(1, content, 5, b"56789").unwrap();
        assert!(disk.finish_upload(1, content).unwrap());
        disk.sync_uploads().unwrap();
        assert_eq!(fs::read(disk.path(content)).unwrap(), b"0123456789");
        assert_eq!(fs::metadata(disk.path(content)).unwrap().permissions().mode() & 0o777, 0o444);
        assert_eq!(fs::read_dir(folder.join("uploads")).unwrap().count(), 0);

        // What a failed attempt left behind is replaced, not trusted.
        fs::set_permissions(disk.path(content), Permissions::from_mode(0o644)).unwrap();
        fs::write(disk.path(content), b"damaged").unwrap();
        disk.put_part(1, content, 0, b"0123456789").unwrap();
        assert!(disk.finish_upload(1, content).unwrap());
        assert_eq!(fs::read(disk.path(content)).unwrap(), b"0123456789");
        fs::remove_dir_all(&folder).unwrap();
    }
}

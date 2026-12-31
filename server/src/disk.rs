use crate::trees::Trees;
use holdall_core::disk::{Database, Result, ServerDisk, Stopped};
use holdall_core::parts::{Hash, PART};
use holdall_core::protocol::{Content, Id};
use holdall_core::server::{ServerState, ServerWrite};
use holdall_storage::{Contents, Db, hash_tree};
use std::fs::{self, DirBuilder, File, Permissions};
use std::io::{self, Read, Seek, SeekFrom};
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
        self.open_upload(device, content)?.write_all_at(bytes, offset)
    }

    fn open_upload(&self, device: u32, content: Content) -> io::Result<File> {
        File::options().create(true).truncate(false).write(true).open(self.upload(device, content))
    }

    /// Adds the parts with these hashes to `copied`. Where the file system can,
    /// both files share them on the disk.
    fn copy(
        &self,
        device: u32,
        content: Content,
        old: Content,
        first: u64,
        hashes: &[Hash],
        copied: &mut Vec<u64>,
    ) -> io::Result<()> {
        let mut from = File::open(self.contents.path(old))?;
        let known = self.trees.leaves(&from, old, first..first + hashes.len() as u64)?;
        let pairs = (first..).zip(hashes.iter().zip(&known));
        let same: Vec<u64> = pairs.filter(|(_, (new, old))| new == old).map(|(part, _)| part).collect();
        if same.is_empty() {
            return Ok(());
        }
        let mut to = self.open_upload(device, content)?;
        for together in same.chunk_by(|a, b| a + 1 == *b) {
            let start = together.first().expect("no group is empty") * PART;
            let len = (together.len() as u64 * PART).min(old.size - start);
            from.seek(SeekFrom::Start(start))?;
            to.seek(SeekFrom::Start(start))?;
            if io::copy(&mut (&from).take(len), &mut to)? != len {
                return Err(io::ErrorKind::UnexpectedEof.into());
            }
            copied.extend(together);
        }
        Ok(())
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

    fn copy_parts(
        &mut self,
        device: u32,
        content: Content,
        old: Content,
        first: u64,
        hashes: &[Hash],
    ) -> Result<Vec<u64>> {
        let mut copied = Vec::new();
        if let Err(e) = self.copy(device, content, old, first, hashes, &mut copied) {
            eprintln!("can't take over parts of {old:?}, so the client sends them: {e}");
        }
        Ok(copied)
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
    use holdall_core::parts::leaf;

    #[test]
    fn equal_parts_come_from_the_old_version() {
        let folder = std::env::temp_dir().join(format!("holdall-copies-{}", std::process::id()));
        let _ = fs::remove_dir_all(&folder);
        let mut disk = Disk::open(&folder).unwrap();
        let part = |n: u8, len: usize| vec![n; len];
        let full = PART as usize;
        let send = |disk: &mut Disk, bytes: &[u8]| {
            let content = Content::of(bytes);
            for (offset, bytes) in (0..).step_by(full).zip(bytes.chunks(full)) {
                disk.put_part(1, content, offset, bytes).unwrap();
            }
            assert!(disk.finish_upload(1, content).unwrap());
            content
        };
        let old_bytes = [part(1, full), part(2, full), part(3, full), part(4, full), part(5, 100)].concat();
        let old = send(&mut disk, &old_bytes);
        let single = send(&mut disk, &part(1, full));

        // Changed in the middle and longer.
        let new_bytes =
            [part(1, full), part(9, full), part(3, full), part(4, full), part(5, 100), part(6, full)].concat();
        let new = Content::of(&new_bytes);
        let hashes: Vec<Hash> = (0..).zip(new_bytes.chunks(full)).map(|(n, bytes)| leaf(n, bytes)).collect();
        let take = |disk: &mut Disk, old, first: usize, end: usize| {
            disk.copy_parts(1, new, old, first as u64, &hashes[first..end]).unwrap()
        };
        for lost in [false, true] {
            if lost {
                fs::remove_dir_all(folder.join("trees")).unwrap();
                fs::create_dir(folder.join("trees")).unwrap();
            }
            assert_eq!(take(&mut disk, old, 0, 2), [0]);
            assert_eq!(take(&mut disk, old, 2, hashes.len()), [2, 3], "hashes were lost: {lost}");
            assert_eq!(take(&mut disk, old, 5, 6), [0u64; 0], "the old one is shorter");
            assert_eq!(take(&mut disk, single, 0, 2), [0u64; 0], "a single part has no tree");
            for n in [1, 4, 5] {
                let bytes = new_bytes.chunks(full).nth(n).unwrap();
                disk.put_part(1, new, n as u64 * PART, bytes).unwrap();
            }
            assert!(disk.finish_upload(1, new).unwrap(), "hashes were lost: {lost}");
            assert!(fs::read(disk.path(new)).unwrap() == new_bytes);
            assert!(fs::read(disk.path(old)).unwrap() == old_bytes, "the old version was changed");
        }

        // The end of a file has another length than the others.
        let same_end = [part(7, 4 * full), part(5, 100)].concat();
        let content = Content::of(&same_end);
        let end = leaf(4, &part(5, 100));
        assert_eq!(disk.copy_parts(1, content, old, 4, &[end]).unwrap(), [4]);
        for n in 0..4 {
            disk.put_part(1, content, n * PART, &part(7, full)).unwrap();
        }
        assert!(disk.finish_upload(1, content).unwrap());

        // Whatever is wrong, the client just has to send everything.
        fs::set_permissions(disk.path(old), Permissions::from_mode(0o644)).unwrap();
        File::options().write(true).open(disk.path(old)).unwrap().set_len(PART + 1).unwrap();
        let shorter = take(&mut disk, old, 0, 4);
        assert_eq!(shorter, [0], "took over something that isn't there");
        fs::remove_file(disk.path(old)).unwrap();
        assert_eq!(take(&mut disk, old, 0, 4), [0u64; 0]);
        fs::remove_dir_all(&folder).unwrap();
    }

    #[test]
    fn only_intact_uploads_are_stored() {
        let folder = std::env::temp_dir().join(format!("holdall-uploads-{}", std::process::id()));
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

use crate::trees::Trees;
use holdall_core::disk::{Database, Done, Result, ServerDisk, Stopped};
use holdall_core::parts::{Hash, PART};
use holdall_core::protocol::{Content, Id, Part, ReadRequest};
use holdall_core::server::{ServerState, ServerWrite, Work, WorkId};
use holdall_storage::{Contents, Db, Journal, Reader, hash_tree};
use std::collections::BTreeMap;
use std::fs::{self, DirBuilder, File, Permissions};
use std::io::{self, Read, Seek, SeekFrom};
use std::os::unix::fs::{DirBuilderExt, FileExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// Nobody else on this machine may read what is inside.
pub(crate) fn create_folder(folder: &Path) -> io::Result<()> {
    DirBuilder::new().recursive(true).mode(0o700).create(folder)
}

/// What is used while other requests go on.
pub(crate) struct Files {
    contents: Contents,
    trees: Trees,
}

/// Takes over parts of a stored content.
pub(crate) struct Copy {
    content: Content,
    first: u64,
    hashes: Vec<Hash>,
    to: File,
}

/// A complete upload in a file that nobody else uses any more.
pub(crate) struct Check {
    file: PathBuf,
    content: Content,
    /// See `Contents::store`.
    failures: u64,
}

pub(crate) enum Job {
    Copy(Copy),
    Check(Check),
}

impl Files {
    pub(crate) fn path(&self, content: Content) -> PathBuf {
        self.contents.path(content)
    }

    pub(crate) fn read_part(&self, request: &ReadRequest) -> io::Result<Part> {
        self.trees.read_part(&self.path(request.content), request)
    }

    /// Everything that is checked reaches the disk together.
    pub(crate) fn run(&self, work: Vec<Work<Job>>) -> Vec<(WorkId, Result<Done>)> {
        let (mut results, mut ids, mut checks) = (Vec::new(), Vec::new(), Vec::new());
        for Work { id, job } in work {
            match job {
                Job::Copy(copy) => results.push((id, Ok(Done::Copied(self.copy(copy))))),
                Job::Check(check) => {
                    ids.push(id);
                    checks.push(check);
                }
            }
        }
        match self.check(&checks) {
            Ok(right) => results.extend(ids.into_iter().zip(right).map(|(id, right)| (id, Ok(Done::Checked(right))))),
            Err(e) => {
                let stopped = stop(e);
                // Not needed any more, and some are gone already.
                checks.iter().for_each(|c| drop(fs::remove_file(&c.file)));
                results.extend(ids.into_iter().map(|id| (id, Err(stopped))));
            }
        }
        results
    }

    fn copy(&self, copy: Copy) -> Vec<u64> {
        let mut copied = Vec::new();
        let old = copy.content;
        if let Err(e) = self.copy_parts(copy, &mut copied) {
            eprintln!("can't take over parts of {old:?}, so the client sends them: {e}");
        }
        copied
    }

    /// Adds the parts with these hashes to `copied`. Where the file system can,
    /// both files share them on the disk.
    fn copy_parts(&self, copy: Copy, copied: &mut Vec<u64>) -> io::Result<()> {
        let Copy { content, first, hashes, mut to } = copy;
        let mut from = File::open(self.path(content))?;
        let known = self.trees.leaves(&from, content, first..first + hashes.len() as u64)?;
        let pairs = (first..).zip(hashes.iter().zip(&known));
        let same: Vec<u64> = pairs.filter(|(_, (new, old))| new == old).map(|(part, _)| part).collect();
        for together in same.chunk_by(|a, b| a + 1 == *b) {
            let start = together.first().expect("no group is empty") * PART;
            let len = (together.len() as u64 * PART).min(content.size - start);
            from.seek(SeekFrom::Start(start))?;
            to.seek(SeekFrom::Start(start))?;
            if io::copy(&mut (&from).take(len), &mut to)? != len {
                return Err(io::ErrorKind::UnexpectedEof.into());
            }
            copied.extend(together);
        }
        Ok(())
    }

    /// Stores the right ones and removes the others.
    fn check(&self, checks: &[Check]) -> io::Result<Vec<bool>> {
        let mut right = Vec::with_capacity(checks.len());
        let mut files = Vec::with_capacity(checks.len());
        for check in checks {
            let file = File::open(&check.file)?;
            let (found, tree) = hash_tree(&file)?;
            right.push(found == check.content);
            if found == check.content {
                file.set_permissions(Permissions::from_mode(0o444))?;
                self.trees.write(found, &tree);
                files.push((check.file.clone(), found));
            } else {
                fs::remove_file(&check.file)?;
            }
        }
        // All of them began at the same time.
        self.contents.store(&files, checks.first().map_or(0, |c| c.failures))?;
        Ok(right)
    }
}

pub(crate) struct Disk {
    db: Db<ServerWrite>,
    pub files: Arc<Files>,
    /// Parts of uploads in progress. Worthless after a restart.
    uploads: PathBuf,
    /// The file of each upload. A new upload never uses an old one, because work
    /// on that may still go on.
    names: BTreeMap<(u32, Content), PathBuf>,
    last_name: u64,
    failures: u64,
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
        let trees = Trees::open(folder.join("trees"))?;
        let files = Arc::new(Files { contents, trees });
        Ok(Self { db, files, uploads, names: BTreeMap::new(), last_name: 0, failures: 0 })
    }

    pub(crate) fn identity(&mut self) -> io::Result<Id> {
        self.db.identity()
    }

    pub(crate) fn reader(&mut self) -> io::Result<Arc<Reader>> {
        self.db.reader()
    }

    /// See `Db::journal`.
    pub(crate) fn journal(&self) -> Option<Arc<Journal>> {
        self.db.journal()
    }

    /// See `Db::finish_sync`.
    pub(crate) fn finish_sync(&mut self, journal: Option<&Arc<Journal>>) -> Result<()> {
        self.db.finish_sync(journal).map_err(stop)
    }

    fn open_upload(&mut self, device: u32, content: Content) -> io::Result<File> {
        let new = || {
            self.last_name += 1;
            self.uploads.join(self.last_name.to_string())
        };
        let file = self.names.entry((device, content)).or_insert_with(new);
        File::options().create(true).truncate(false).write(true).open(file)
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
        // Parts that arrived before are forgotten, and with them every failure.
        // Files that can't be removed now are removed by `open`.
        self.failures = self.files.contents.failures();
        std::mem::take(&mut self.names).values().for_each(|file| drop(fs::remove_file(file)));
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
    type Job = Job;

    fn put_part(&mut self, device: u32, content: Content, offset: u64, bytes: &[u8]) -> Result<()> {
        self.open_upload(device, content).and_then(|file| file.write_all_at(bytes, offset)).map_err(stop)
    }

    fn copy_parts(
        &mut self,
        device: u32,
        content: Content,
        old: Content,
        first: u64,
        hashes: Vec<Hash>,
    ) -> Result<Job> {
        let to = self.open_upload(device, content).map_err(stop)?;
        Ok(Job::Copy(Copy { content: old, first, hashes, to }))
    }

    fn check_upload(&mut self, device: u32, content: Content) -> Result<Job> {
        let file = self.names.remove(&(device, content)).expect("a complete upload has parts");
        Ok(Job::Check(Check { file, content, failures: self.failures }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use holdall_core::parts::leaf;

    fn check(disk: &mut Disk, device: u32, content: Content) -> Check {
        let Job::Check(check) = disk.check_upload(device, content).unwrap() else { panic!("wrong job") };
        check
    }

    fn finish(disk: &mut Disk, device: u32, content: Content) -> bool {
        let check = check(disk, device, content);
        disk.files.check(&[check]).unwrap()[0]
    }

    fn copy(disk: &mut Disk, content: Content, old: Content, first: u64, hashes: &[Hash]) -> Copy {
        let job = disk.copy_parts(1, content, old, first, hashes.to_vec()).unwrap();
        let Job::Copy(copy) = job else { panic!("wrong job") };
        copy
    }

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
            assert!(finish(disk, 1, content));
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
            let copy = copy(disk, new, old, first as u64, &hashes[first..end]);
            disk.files.copy(copy)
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
            assert!(finish(&mut disk, 1, new), "hashes were lost: {lost}");
            assert!(fs::read(disk.files.path(new)).unwrap() == new_bytes);
            assert!(fs::read(disk.files.path(old)).unwrap() == old_bytes, "the old version was changed");
        }

        // The end of a file has another length than the others.
        let same_end = [part(7, 4 * full), part(5, 100)].concat();
        let content = Content::of(&same_end);
        let end = leaf(4, &part(5, 100));
        let last = copy(&mut disk, content, old, 4, &[end]);
        assert_eq!(disk.files.copy(last), [4]);
        for n in 0..4 {
            disk.put_part(1, content, n * PART, &part(7, full)).unwrap();
        }
        assert!(finish(&mut disk, 1, content));

        // Whatever is wrong, the client just has to send everything.
        fs::set_permissions(disk.files.path(old), Permissions::from_mode(0o644)).unwrap();
        File::options().write(true).open(disk.files.path(old)).unwrap().set_len(PART + 1).unwrap();
        let shorter = take(&mut disk, old, 0, 4);
        assert_eq!(shorter, [0], "took over something that isn't there");
        fs::remove_file(disk.files.path(old)).unwrap();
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
        assert!(!finish(&mut disk, 2, content));
        assert!(!disk.files.path(content).exists(), "damaged content was stored");

        // The other device is not affected.
        disk.put_part(1, content, 5, b"56789").unwrap();
        assert!(finish(&mut disk, 1, content));
        assert_eq!(fs::read(disk.files.path(content)).unwrap(), b"0123456789");
        assert_eq!(fs::metadata(disk.files.path(content)).unwrap().permissions().mode() & 0o777, 0o444);
        assert_eq!(fs::read_dir(folder.join("uploads")).unwrap().count(), 0);

        // What a failed attempt left behind is replaced, not trusted.
        fs::set_permissions(disk.files.path(content), Permissions::from_mode(0o644)).unwrap();
        fs::write(disk.files.path(content), b"damaged").unwrap();
        disk.put_part(1, content, 0, b"0123456789").unwrap();
        assert!(finish(&mut disk, 1, content));
        assert_eq!(fs::read(disk.files.path(content)).unwrap(), b"0123456789");
        fs::remove_dir_all(&folder).unwrap();
    }

    /// After a failure the server forgets all uploads, but not everything that
    /// works on them ends at once.
    #[test]
    fn late_work_harms_nothing() {
        let folder = std::env::temp_dir().join(format!("holdall-late-{}", std::process::id()));
        let _ = fs::remove_dir_all(&folder);
        let mut disk = Disk::open(&folder).unwrap();
        let full = PART as usize;
        let bytes = [vec![1; full], vec![2; full]].concat();
        let (old, new) = (Content::of(&[vec![1; full], vec![3; full]].concat()), Content::of(&bytes));
        disk.put_part(1, old, 0, &bytes[..full]).unwrap();
        disk.put_part(1, old, PART, &vec![3; full]).unwrap();
        assert!(finish(&mut disk, 1, old));

        // It would copy damaged parts.
        fs::set_permissions(disk.files.path(old), Permissions::from_mode(0o644)).unwrap();
        fs::write(disk.files.path(old), vec![0; 2 * full]).unwrap();
        let late_copy = copy(&mut disk, new, old, 0, &[leaf(0, &bytes[..full])]);
        disk.put_part(2, new, 0, b"wrong").unwrap();
        let late_check = check(&mut disk, 2, new);
        disk.load().unwrap();

        for (n, part) in (0..).zip(bytes.chunks(full)) {
            disk.put_part(1, new, n * PART, part).unwrap();
        }
        let current = check(&mut disk, 1, new);
        assert_eq!(disk.files.copy(late_copy), [0]);
        assert_eq!(disk.files.check(&[current]).unwrap(), [true], "somebody else changed it");
        assert_eq!(disk.files.check(&[late_check]).unwrap(), [false]);
        assert!(fs::read(disk.files.path(new)).unwrap() == bytes);
        assert_eq!(fs::read_dir(folder.join("uploads")).unwrap().count(), 0);
        fs::remove_dir_all(&folder).unwrap();
    }

    /// Clients stop if it changes, and two servers must not have the same.
    #[test]
    fn every_server_keeps_its_own_identity() {
        let folder = std::env::temp_dir().join(format!("holdall-identity-{}", std::process::id()));
        let _ = fs::remove_dir_all(&folder);
        let identity = |name: &str| Disk::open(&folder.join(name)).unwrap().identity().unwrap();
        assert_eq!(identity("a"), identity("a"));
        assert_ne!(identity("a"), identity("b"));
        fs::remove_dir_all(&folder).unwrap();
    }
}

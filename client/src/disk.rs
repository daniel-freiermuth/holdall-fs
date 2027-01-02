use crate::cache::{Cache, Item, Place};
use crate::status::one_line;
use holdall_core::client::{ClientState, ClientWrite};
use holdall_core::disk::{ClientDisk, Database, Result, Stopped};
use holdall_core::parts::PART;
use holdall_core::protocol::{Content, Id};
use holdall_storage::{Contents, Db, Journal, content_name, has_one_name, parse_name};
use std::collections::BTreeSet;
use std::fs::{self, File};
use std::io::{self, Write as _};
use std::os::unix::fs::{FileExt, MetadataExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

/// The list of files that a restored server lacks and that aren't here either.
const MISSING: &str = "missing files.txt";
/// An open file as it was at one moment, until its content is known.
pub(crate) const INSTANT_COPY: &str = "instant copy";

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
    pub fn is_intact(&self, content: Content) -> io::Result<bool> {
        self.whole.is_intact(content)
    }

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

    pub fn has(&self, content: Content) -> bool {
        self.whole.path(content).exists() || self.partial_path(content).exists()
    }

    /// What is here of this part. It may be damaged or from a hole.
    pub fn read_part(&self, content: Content, part: u64, len: u64) -> Option<Vec<u8>> {
        let file = File::open(self.whole.path(content)).or_else(|_| File::open(self.partial_path(content))).ok()?;
        let mut bytes = vec![0; len as usize];
        file.read_exact_at(&mut bytes, part * PART).ok().map(|()| bytes)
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

/// Remembers that a file was used, for `Item::used`. Open ones stay anyway, so
/// this is for closed ones.
pub(crate) fn touch(file: &File) {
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
/// recovered/ working copies left over from a crash, and `MISSING`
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
        // Parts that the last run forgot will be freed. So no older file that
        // still mentions them may come back after a power cut.
        File::open(folder.join("partial"))?.sync_all()?;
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
        // Usually there is none. If one can't be removed, making the next says so.
        let _ = fs::remove_file(folder.join(INSTANT_COPY));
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
        let listed = if contents.is_empty() { BTreeSet::new() } else { self.db.contents() };
        for content in contents {
            let path = self.pending.path(content);
            if fs::metadata(&path)?.len() == 0 {
                fs::remove_file(path)?;
            } else if listed.contains(&content) && self.pending.is_intact(content)? {
                // Going on with a restored server was interrupted.
                self.move_to_cache(content)?;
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
        let files = fs::read_dir(self.folder.join("recovered"))?.map(|f| Ok(f?.path()));
        files.filter(|path| path.as_ref().map_or(true, |p| *p != self.missing_file())).collect()
    }

    pub fn missing_file(&self) -> PathBuf {
        self.folder.join("recovered").join(MISSING)
    }

    /// Each line has a path and the name of the content after a tab.
    fn read_missing(&self) -> io::Result<BTreeSet<String>> {
        match fs::read_to_string(self.missing_file()) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(BTreeSet::new()),
            text => Ok(text?.lines().map(str::to_owned).collect()),
        }
    }

    fn write_missing(&self, lines: &BTreeSet<String>) -> io::Result<()> {
        let path = self.missing_file();
        if lines.is_empty() {
            return fs::remove_file(path);
        }
        let new = self.folder.join("missing.new");
        let mut file = File::create(&new)?;
        lines.iter().try_for_each(|line| writeln!(file, "{line}"))?;
        file.sync_all()?;
        fs::rename(new, path)?;
        File::open(self.folder.join("recovered"))?.sync_all()
    }

    /// Paths from `note_missing`, without those that another device has brought
    /// back since.
    pub fn still_missing(&self) -> Vec<String> {
        let read = || -> io::Result<BTreeSet<String>> {
            let mut lines = self.read_missing()?;
            let before = lines.len();
            if before > 0 {
                let there = self.db.contents();
                let content = |line: &str| line.rsplit_once('\t').and_then(|(_, name)| parse_name(name));
                lines.retain(|line| content(line).is_none_or(|c| !there.contains(&c)));
            }
            if lines.len() != before {
                self.write_missing(&lines)?;
            }
            Ok(lines)
        };
        match read() {
            Ok(lines) => lines.iter().map(|l| l.rsplit_once('\t').map_or(&**l, |(path, _)| path).to_owned()).collect(),
            Err(e) => vec![format!("unknown, the list can't be used: {e}")],
        }
    }

    /// The server may not have it any more. Returns whether it was still there.
    pub fn move_from_cache(&mut self, content: Content) -> io::Result<bool> {
        let moved = self.store.whole.separate(content).and_then(|intact| {
            intact.then(|| self.pending.adopt(&self.store.whole.path(content), content)).transpose()
        });
        match moved {
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
            moved => {
                let moved = moved?.is_some();
                if moved {
                    self.cache.moved_away(content.size);
                }
                Ok(moved)
            }
        }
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

    fn delete_content(&mut self, content: Content, unsent: bool) -> Result<()> {
        let done = if unsent { fs::remove_file(self.pending.path(content)) } else { self.move_to_cache(content) };
        done.map_err(|e| self.stop(e))
    }

    fn list_contents(&mut self) -> Result<Vec<Content>> {
        self.pending.list().map_err(|e| self.stop(e))
    }

    fn note_missing(&mut self, files: &[(String, Content)]) -> Result<()> {
        let noted = self.read_missing().and_then(|mut lines| {
            lines.extend(files.iter().map(|(path, content)| format!("{}\t{}", one_line(path), content_name(*content))));
            self.write_missing(&lines)
        });
        noted.map_err(|e| self.stop(e))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cache::Policy;

    fn disk(test: &str) -> (PathBuf, Disk) {
        let folder = std::env::temp_dir().join(format!("holdall-{test}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&folder);
        let cache = Arc::new(Cache::new(Policy { max_size: 1000, keep_free: 0 }));
        let disk = Disk::open(&folder, cache).unwrap();
        (folder, disk)
    }

    #[test]
    fn what_vanished_from_the_cache_is_missing_but_errors_are_not_hidden() {
        let (folder, mut disk) = disk("vanished");
        let content = Content::of(b"content");
        assert!(!disk.move_from_cache(content).unwrap());
        let cached = disk.store.whole.path(content);
        fs::write(&cached, "content").unwrap();
        assert!(disk.move_from_cache(content).unwrap());
        assert!(disk.pending.is_intact(content).unwrap() && !cached.exists());
        // This can't be read as a file.
        fs::create_dir(&cached).unwrap();
        assert!(disk.move_from_cache(content).is_err());
        fs::remove_dir_all(folder).unwrap();
    }

    #[test]
    fn an_unreadable_list_of_missing_files_is_not_an_empty_one() {
        let (folder, disk) = disk("unreadable");
        assert_eq!(disk.still_missing(), Vec::<String>::new());
        fs::create_dir(disk.missing_file()).unwrap();
        let named = disk.still_missing();
        assert!(named.len() == 1 && named[0].contains("can't be used"), "{named:?}");
        fs::remove_dir_all(folder).unwrap();
    }
}

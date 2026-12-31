use holdall_core::parts::{Hash, PART, TreeBuilder};
use holdall_core::protocol::Content;
use std::collections::BTreeSet;
use std::fs::{self, File};
use std::io::{self, Read, Seek, Write};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::SystemTime;

/// With more files than this, syncing the whole file system is faster.
const SYNC_ONE_BY_ONE: usize = 16;

/// A folder of content files named after their checksum and size.
pub struct Contents {
    root: PathBuf,
    /// Kept open, because it hears of failed writes only while it is.
    opened: File,
    /// May look synced but isn't. A failed write is reported only once; after
    /// that, syncing succeeds without writing anything.
    doubtful: Mutex<BTreeSet<Content>>,
    /// Held while syncing, so nobody else takes the report of a failure and
    /// drops it. How often `store` has failed to sync everything.
    syncing: Mutex<u64>,
}

impl Contents {
    pub fn open(root: PathBuf) -> io::Result<Self> {
        for n in 0..=255u8 {
            fs::create_dir_all(root.join(format!("{n:02x}")))?;
        }
        let opened = File::open(&root)?;
        opened.sync_all()?;
        if let Some(parent) = root.parent() {
            sync_folder(parent)?;
        }
        Ok(Self { root, opened, doubtful: Mutex::default(), syncing: Mutex::default() })
    }

    fn doubtful(&self) -> MutexGuard<'_, BTreeSet<Content>> {
        self.doubtful.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The next sync writes this content again. For content found at the start,
    /// since nobody knows whether syncing it has failed before.
    pub fn distrust(&self, content: Content) {
        self.doubtful().insert(content);
    }

    pub fn path(&self, content: Content) -> PathBuf {
        let name = content_name(content);
        // Two digits give 256 folders, so that none gets too large.
        let (start, _) = name.split_at(2);
        self.root.join(start).join(&name)
    }

    /// Moves a file in, whose content the caller has checked.
    pub fn adopt(&self, file: &Path, content: Content) -> io::Result<()> {
        // Others may rely on an intact copy, which may be synced already while
        // the new one is not. A power cut may have damaged it, though.
        let trusted = !self.doubtful().contains(&content);
        if trusted && self.is_intact(content)? {
            return fs::remove_file(file);
        }
        if !trusted {
            // Others may use the old one, which may be on the disk after all.
            File::open(file)?.sync_all()?;
        }
        self.replace(file, content)
    }

    /// Like `adopt` with an empty file. Every new file starts empty, so this
    /// avoids making a file only to find that there is one already.
    pub fn adopt_empty(&self) -> io::Result<()> {
        let empty = Content::of(&[]);
        let path = self.path(empty);
        if !self.doubtful().contains(&empty) && fs::metadata(&path).is_ok_and(|m| m.len() == 0) {
            return Ok(());
        }
        // Not a content's name, so `list` skips it if it is left behind.
        let new = self.root.join("00").join("empty");
        create_new(&new)?;
        self.adopt(&new, empty)
    }

    /// Like `adopt`, for content nobody relies on yet. A copy left behind by a
    /// failed attempt looks intact but may never have reached the disk.
    fn replace(&self, file: &Path, content: Content) -> io::Result<()> {
        fs::rename(file, self.path(content))?;
        self.doubtful().remove(&content);
        Ok(())
    }

    /// See `store`.
    pub fn failures(&self) -> u64 {
        *self.syncing.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Moves files in, whose content the caller has checked and nobody changes
    /// any more. They survive a power cut from now on. Others may already rely
    /// on the same content, so it is only replaced by what is on the disk.
    ///
    /// `failures` is how many there were before these files were written. The
    /// system reports a failure only once, maybe to somebody else.
    pub fn store(&self, files: &[(PathBuf, Content)], failures: u64) -> io::Result<()> {
        let all_at_once = files.len() > SYNC_ONE_BY_ONE;
        if all_at_once {
            self.sync_everything(failures)?;
        } else {
            files.iter().try_for_each(|(file, _)| File::open(file)?.sync_all())?;
        }
        let mut folders = BTreeSet::new();
        for (file, content) in files {
            let path = self.path(*content);
            fs::rename(file, &path)?;
            folders.extend(path.parent().map(Path::to_owned));
        }
        if all_at_once { self.sync_everything(failures) } else { folders.iter().try_for_each(|f| sync_folder(f)) }
    }

    fn sync_everything(&self, failures: u64) -> io::Result<()> {
        let mut failed = self.syncing.lock().unwrap_or_else(PoisonError::into_inner);
        rustix::fs::syncfs(&self.opened).inspect_err(|_| *failed += 1)?;
        if *failed != failures {
            return Err(io::Error::other("an earlier failure may concern these files"));
        }
        Ok(())
    }

    /// Everything survives a power cut from now on. After a failure, the next
    /// attempt writes it all again.
    pub fn sync(&self, contents: &[Content]) -> io::Result<()> {
        let _one = self.syncing.lock().unwrap_or_else(PoisonError::into_inner);
        self.noting_failure(contents, || self.sync_now(contents))
    }

    /// Like `sync`, but the file itself may still vanish.
    pub fn sync_bytes(&self, content: Content) -> io::Result<()> {
        let _one = self.syncing.lock().unwrap_or_else(PoisonError::into_inner);
        self.noting_failure(&[content], || {
            if self.doubtful().contains(&content) {
                return self.write_again(content);
            }
            File::open(self.path(content))?.sync_all()
        })
    }

    fn noting_failure(&self, contents: &[Content], sync: impl FnOnce() -> io::Result<()>) -> io::Result<()> {
        let result = sync();
        let mut doubtful = self.doubtful();
        for content in contents {
            if result.is_ok() {
                doubtful.remove(content);
            } else {
                doubtful.insert(*content);
            }
        }
        result
    }

    /// Whether the content is intact. If its file has a second name, it gets one
    /// of its own.
    pub fn separate(&self, content: Content) -> io::Result<bool> {
        if has_one_name(&File::open(self.path(content))?)? {
            return Ok(true);
        }
        let intact = self.is_intact(content)?;
        if intact {
            self.write_again(content)?;
        }
        Ok(intact)
    }

    /// As a new file, because the old one won't be written any more.
    fn write_again(&self, content: Content) -> io::Result<()> {
        let path = self.path(content);
        let mut old = File::open(&path)?;
        // Not a content's name, so `list` skips it if it is left behind.
        let new = self.root.join("00").join("again");
        let mut file = create_new(&new)?;
        file.set_permissions(old.metadata()?.permissions())?;
        let mut hasher = blake3::Hasher::new();
        let mut buffer = vec![0; 256 * 1024];
        loop {
            // Not `io::copy`: it may let both files share the damaged blocks.
            let bytes = match old.read(&mut buffer)? {
                0 => break,
                n => buffer.get(..n).expect("at most a buffer was read"),
            };
            hasher.update(bytes);
            file.write_all(bytes)?;
        }
        if (Content { hash: *hasher.finalize().as_bytes(), size: hasher.count() }) != content {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "stored content is damaged"));
        }
        file.sync_all()?;
        fs::rename(new, path)
    }

    fn sync_now(&self, contents: &[Content]) -> io::Result<()> {
        let again: Vec<Content> = {
            let doubtful = self.doubtful();
            contents.iter().filter(|c| doubtful.contains(c)).copied().collect()
        };
        again.into_iter().try_for_each(|c| self.write_again(c))?;
        if contents.len() > SYNC_ONE_BY_ONE {
            rustix::fs::syncfs(&self.opened)?;
            return Ok(());
        }
        let mut folders = BTreeSet::new();
        for content in contents {
            let path = self.path(*content);
            File::open(&path)?.sync_all()?;
            folders.extend(path.parent().map(Path::to_owned));
        }
        folders.iter().try_for_each(|f| sync_folder(f))
    }

    pub fn is_intact(&self, content: Content) -> io::Result<bool> {
        match File::open(self.path(content)) {
            Ok(file) => Ok(hash_file(&file)? == content),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(e),
        }
    }

    /// With the time of the last change.
    pub fn list_with_times(&self) -> io::Result<Vec<(Content, SystemTime)>> {
        let mut found = Vec::new();
        for content in self.list()? {
            match fs::metadata(self.path(content)) {
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                file => found.push((content, file?.modified()?)),
            }
        }
        Ok(found)
    }

    pub fn list(&self) -> io::Result<Vec<Content>> {
        let mut found = Vec::new();
        for folder in fs::read_dir(&self.root)? {
            for file in fs::read_dir(folder?.path())? {
                found.extend(file?.file_name().to_str().and_then(parse_name));
            }
        }
        Ok(found)
    }
}

/// The name of the file in [`Contents::path`].
pub fn content_name(content: Content) -> String {
    format!("{}.{}", blake3::Hash::from_bytes(content.hash).to_hex(), content.size)
}

/// The reverse of [`content_name`].
pub fn parse_name(name: &str) -> Option<Content> {
    let (hash, size) = name.split_once('.')?;
    Some(Content { hash: *blake3::Hash::from_hex(hash).ok()?.as_bytes(), size: size.parse().ok()? })
}

/// We never give a file a second name. But after a power cut, Btrfs sometimes
/// gives the name of one file to another one, so one of the names is wrong.
pub fn has_one_name(file: &File) -> io::Result<bool> {
    Ok(file.metadata()?.nlink() == 1)
}

/// Never writes into a file that is already there: due to such a wrong name, it
/// could be a different one.
pub fn create_new(path: &Path) -> io::Result<File> {
    match fs::remove_file(path) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
        _ => File::options().read(true).write(true).create_new(true).open(path),
    }
}

fn sync_folder(folder: &Path) -> io::Result<()> {
    File::open(folder)?.sync_all()
}

/// Reads the whole file; its position moves.
pub fn hash_file(mut file: &File) -> io::Result<Content> {
    file.rewind()?;
    let mut hasher = blake3::Hasher::new();
    let mut buffer = vec![0; 256 * 1024];
    loop {
        match file.read(&mut buffer)? {
            0 => return Ok(Content { hash: *hasher.finalize().as_bytes(), size: hasher.count() }),
            n => hasher.update(buffer.get(..n).expect("at most a buffer was read")),
        };
    }
}

/// Like [`hash_file`], with the hashes that prove single parts.
pub fn hash_tree(mut file: &File) -> io::Result<(Content, Vec<Hash>)> {
    file.rewind()?;
    let mut tree = TreeBuilder::default();
    let mut part = Vec::with_capacity(PART as usize);
    loop {
        part.clear();
        if file.take(PART).read_to_end(&mut part)? == 0 {
            return Ok(tree.finish());
        }
        tree.add(&part);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::OpenOptionsExt;

    #[test]
    fn doubtful_content_gets_a_new_file() {
        let folder = std::env::temp_dir().join(format!("holdall-contents-{}", std::process::id()));
        let _ = fs::remove_dir_all(&folder);
        let contents = Contents::open(folder.join("contents")).unwrap();
        let content = Content::of(b"important");
        let path = contents.path(content);
        let put = || {
            fs::write(folder.join("new"), b"important").unwrap();
            contents.adopt(&folder.join("new"), content).unwrap();
            fs::metadata(&path).unwrap().ino()
        };
        let first = put();
        contents.sync(&[content]).unwrap();
        assert_eq!(put(), first, "an intact file was replaced");

        contents.distrust(content);
        contents.sync(&[content]).unwrap();
        let second = fs::metadata(&path).unwrap().ino();
        assert_ne!(second, first, "synced the same file again");
        contents.sync_bytes(content).unwrap();
        assert_eq!(fs::metadata(&path).unwrap().ino(), second, "written again without need");

        // One failure in a group makes all of it doubtful.
        assert!(contents.sync(&[content, Content::of(b"missing")]).is_err());
        assert_ne!(put(), second, "a doubtful file was kept");
        contents.sync(&[content]).unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"important");

        // The same for the empty file.
        let empty = contents.path(Content::of(b""));
        let put = || {
            contents.adopt_empty().unwrap();
            fs::metadata(&empty).unwrap().ino()
        };
        let first = put();
        assert_eq!(put(), first, "an intact file was replaced");
        contents.distrust(Content::of(b""));
        assert_ne!(put(), first, "a doubtful file was kept");
        fs::write(&empty, b"damaged").unwrap();
        put();
        assert_eq!(fs::read(&empty).unwrap(), b"");
        fs::remove_file(&empty).unwrap();

        // What is damaged can't be saved by writing it again.
        contents.distrust(content);
        fs::write(&path, b"zeros").unwrap();
        assert!(contents.sync(&[content]).is_err());
        assert_eq!(contents.list().unwrap(), [content]);
        fs::remove_dir_all(&folder).unwrap();
    }

    #[test]
    fn an_earlier_failure_concerns_everything_synced_together() {
        let folder = std::env::temp_dir().join(format!("holdall-store-{}", std::process::id()));
        let _ = fs::remove_dir_all(&folder);
        let mut contents = Contents::open(folder.join("contents")).unwrap();
        let store = |contents: &Contents, from: u8, count: u8, failures| {
            let new = |n: u8| {
                let file = folder.join(format!("new {n}"));
                fs::write(&file, [n]).unwrap();
                (file, Content::of(&[n]))
            };
            let files: Vec<_> = (from..from + count).map(new).collect();
            let stored = contents.store(&files, failures);
            let there = files.iter().all(|(_, c)| contents.is_intact(*c).unwrap());
            assert!(stored.is_err() || files.iter().all(|(file, _)| !file.exists()));
            (stored.is_ok(), there)
        };
        assert_eq!(contents.failures(), 0);
        assert_eq!(store(&contents, 0, 16, 0), (true, true));
        assert_eq!(store(&contents, 100, 17, 0), (true, true));
        // Again, now that they exist.
        assert_eq!(store(&contents, 100, 17, 0), (true, true));
        // The system can't sync this way.
        let flags = rustix::fs::OFlags::PATH.bits().cast_signed();
        let useless = File::options().read(true).custom_flags(flags).open(&folder).unwrap();
        let useful = std::mem::replace(&mut contents.opened, useless);
        assert_eq!(store(&contents, 0, 16, 0), (true, true), "these are synced one by one");
        assert_eq!(store(&contents, 50, 17, 0), (false, false));
        contents.opened = useful;
        assert_eq!(contents.failures(), 1);
        assert_eq!(store(&contents, 50, 17, 0), (false, false), "moved in what may not be on the disk");
        assert_eq!(store(&contents, 50, 17, 1), (true, true));
        // Each file reports its own failure.
        assert_eq!(store(&contents, 0, 16, 0), (true, true));
        fs::remove_dir_all(&folder).unwrap();
    }
}

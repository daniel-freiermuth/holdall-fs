use fileserver_core::parts::{Hash, PART, TreeBuilder};
use fileserver_core::protocol::Content;
use std::collections::BTreeSet;
use std::fs::{self, File};
use std::io::{self, Read, Seek};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

/// With more files than this, syncing the whole file system is faster.
const SYNC_ONE_BY_ONE: usize = 16;

/// A folder of content files named after their checksum and size.
pub struct Contents {
    root: PathBuf,
    /// Kept open, because it hears of failed writes only while it is.
    opened: File,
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
        Ok(Self { root, opened })
    }

    pub fn path(&self, content: Content) -> PathBuf {
        let hex = blake3::Hash::from_bytes(content.hash).to_hex();
        // Two digits give 256 folders, so that none gets too large.
        let (start, _) = hex.split_at(2);
        self.root.join(start).join(format!("{hex}.{}", content.size))
    }

    /// Moves a file in, whose content the caller has checked.
    pub fn adopt(&self, file: &Path, content: Content) -> io::Result<()> {
        // Others may rely on an intact copy, which may be synced already while
        // the new one is not. A power cut may have damaged it, though.
        if self.is_intact(content)? { fs::remove_file(file) } else { self.replace(file, content) }
    }

    /// Like `adopt`, for content nobody relies on yet. A copy left behind by a
    /// failed attempt looks intact but may never have reached the disk.
    pub fn replace(&self, file: &Path, content: Content) -> io::Result<()> {
        fs::rename(file, self.path(content))
    }

    pub fn sync(&self, contents: &[Content]) -> io::Result<()> {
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

/// The reverse of the names in [`Contents::path`].
pub fn parse_name(name: &str) -> Option<Content> {
    let (hash, size) = name.split_once('.')?;
    Some(Content { hash: *blake3::Hash::from_hex(hash).ok()?.as_bytes(), size: size.parse().ok()? })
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

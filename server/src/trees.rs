//! Hash trees of large contents, to prove single parts of them.
//!
//! They only save time: a missing or damaged one is calculated again.

use fileserver_core::parts::{Hash, PART, is_part, part_len, proof};
use fileserver_core::protocol::{Content, Part};
use fileserver_storage::{create_new, hash_tree};
use std::fs::{self, File};
use std::io::{self, Write};
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};

pub(crate) struct Trees {
    folder: PathBuf,
    /// Calculating takes long, so only one request does it.
    calculating: Mutex<()>,
}

impl Trees {
    pub(crate) fn open(folder: PathBuf) -> io::Result<Self> {
        fs::create_dir_all(&folder)?;
        Ok(Self { folder, calculating: Mutex::new(()) })
    }

    fn path(&self, content: Content) -> PathBuf {
        self.folder.join(format!("{}.{}", blake3::Hash::from_bytes(content.hash).to_hex(), content.size))
    }

    pub(crate) fn write(&self, content: Content, tree: &[Hash]) {
        if !tree.is_empty()
            && let Err(e) = create_new(&self.path(content)).and_then(|mut f| f.write_all(tree.as_flattened()))
        {
            eprintln!("can't save the hashes of {content:?}: {e}");
        }
    }

    fn proof(&self, content: Content, part: u64) -> io::Result<Vec<Hash>> {
        let wanted = proof(part, content.size);
        if wanted.is_empty() {
            return Ok(Vec::new());
        }
        let file = File::open(self.path(content))?;
        let read = |at: &u64| {
            let mut hash = Hash::default();
            file.read_exact_at(&mut hash, at * size_of::<Hash>() as u64).map(|()| hash)
        };
        wanted.iter().map(read).collect()
    }

    /// Reads a part, which must exist. Never returns damaged data.
    pub(crate) fn read_part(&self, file: &Path, content: Content, part: u64) -> io::Result<Part> {
        let file = File::open(file)?;
        let mut bytes = vec![0; part_len(content.size, part) as usize];
        file.read_exact_at(&mut bytes, part * PART)?;
        let proven = || self.proof(content, part).ok().filter(|p| is_part(content, part, &bytes, p));
        if let Some(proof) = proven() {
            return Ok(Part { proof, bytes });
        }
        let _one = self.calculating.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(proof) = proven() {
            return Ok(Part { proof, bytes });
        }
        let (found, tree) = hash_tree(&file)?;
        if found != content {
            return Err(io::Error::other(format!("stored content {content:?} is damaged")));
        }
        self.write(content, &tree);
        // Not read back, since there may be no space for saving it.
        let hashes = proof(part, content.size).into_iter().map(|at| tree.get(at as usize).copied());
        let proof = hashes.collect::<Option<Vec<Hash>>>().filter(|p| is_part(content, part, &bytes, p));
        let proof = proof.ok_or_else(|| io::Error::other(format!("{content:?} can't be proven")))?;
        Ok(Part { proof, bytes })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hashes_that_cannot_be_saved_are_still_used() {
        let folder = std::env::temp_dir().join(format!("fileserver-trees-{}", std::process::id()));
        let _ = fs::remove_dir_all(&folder);
        let trees = Trees::open(folder.join("trees")).unwrap();
        let bytes: Vec<u8> = (0..PART * 2 + 7).map(|n| (n % 251) as u8).collect();
        let (file, content) = (folder.join("file"), Content::of(&bytes));
        fs::write(&file, &bytes).unwrap();
        fs::remove_dir(folder.join("trees")).unwrap();
        for part in 0..3 {
            let read = trees.read_part(&file, content, part).unwrap();
            assert!(is_part(content, part, &read.bytes, &read.proof), "part {part}");
        }
        let damaged = [&bytes[1..], &[0]].concat();
        fs::write(&file, damaged).unwrap();
        assert!(trees.read_part(&file, content, 0).is_err());
        fs::remove_dir_all(&folder).unwrap();
    }
}

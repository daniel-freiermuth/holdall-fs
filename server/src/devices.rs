//! The devices that may connect, in a plain text file. It is read for every
//! request, so removing a line takes effect at once.

use crate::disk::create_folder;
use fileserver_storage::create_new;
use std::fs::{self, File};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

fn file(folder: &Path) -> PathBuf {
    folder.join("devices")
}

fn read(folder: &Path) -> io::Result<String> {
    match fs::read_to_string(file(folder)) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(String::new()),
        text => text,
    }
}

fn entries(folder: &Path) -> io::Result<Vec<(u32, blake3::Hash)>> {
    let parse = |line: &str| {
        let mut words = line.split(' ');
        Some((words.next()?.parse().ok()?, blake3::Hash::from_hex(words.next()?).ok()?))
    };
    Ok(read(folder)?.lines().filter_map(parse).collect())
}

/// Completely or not at all, even in a power cut.
fn replace(path: &Path, text: &str) -> io::Result<()> {
    let unfinished = path.with_added_extension("new");
    let mut file = create_new(&unfinished)?;
    file.write_all(text.as_bytes())?;
    file.sync_all()?;
    fs::rename(&unfinished, path)?;
    path.parent().map_or(Ok(()), |folder| File::open(folder)?.sync_all())
}

/// Adds a device and returns its token, which is not stored.
pub fn add(folder: &Path, name: &str) -> io::Result<String> {
    create_folder(folder)?;
    // Two at once would get the same number.
    let lock = File::options().create(true).truncate(false).write(true).open(folder.join("devices.lock"))?;
    lock.lock()?;
    // Numbers are never reused, even if lines were removed.
    let counter = folder.join("devices.next");
    let next = match fs::read_to_string(&counter) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => 1,
        text => text?.trim().parse().map_err(|_| io::Error::other(format!("{} is damaged", counter.display())))?,
    };
    let used = entries(folder)?.iter().map(|e| e.0).max().unwrap_or(0);
    let number = next.max(used + 1);
    replace(&counter, &format!("{}\n", number + 1))?;

    let mut secret = [0; 32];
    getrandom::fill(&mut secret).map_err(io::Error::other)?;
    let token = format!("{number}:{}", blake3::Hash::from_bytes(secret).to_hex());
    let old = read(folder)?;
    let end = if old.is_empty() || old.ends_with('\n') { "" } else { "\n" };
    let hash = blake3::hash(token.as_bytes()).to_hex();
    let devices = format!("{old}{end}{number} {hash} {}\n", name.replace(['\n', '\r'], " "));
    replace(&file(folder), &devices)?;
    Ok(token)
}

pub fn find(folder: &Path, token: &str) -> io::Result<Option<u32>> {
    let hash = blake3::hash(token.as_bytes());
    Ok(entries(folder)?.into_iter().find(|(_, h)| *h == hash).map(|(number, _)| number))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;
    use std::os::unix::fs::PermissionsExt;

    fn folder(name: &str) -> PathBuf {
        let folder = std::env::temp_dir().join(format!("fileserver-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&folder);
        folder
    }

    #[test]
    fn numbers_are_used_once() {
        let folder = folder("devices");
        let adding: Vec<_> = (0..8)
            .map(|_| {
                let folder = folder.clone();
                std::thread::spawn(move || add(&folder, "a\nname").unwrap())
            })
            .collect();
        let tokens: Vec<String> = adding.into_iter().map(|t| t.join().unwrap()).collect();
        let numbers: BTreeSet<u32> = tokens.iter().map(|t| find(&folder, t).unwrap().unwrap()).collect();
        assert_eq!(numbers, (1..=8).collect());
        assert_eq!(fs::metadata(&folder).unwrap().permissions().mode() & 0o777, 0o700);

        // Removed by hand, together with the last line break.
        let text = fs::read_to_string(file(&folder)).unwrap();
        let first = text.lines().next().unwrap();
        fs::write(file(&folder), first).unwrap();
        let new = add(&folder, "new").unwrap();
        assert_eq!(find(&folder, &new).unwrap(), Some(9));
        assert_eq!(entries(&folder).unwrap().len(), 2);

        fs::write(folder.join("devices.next"), "").unwrap();
        assert!(add(&folder, "unsafe").is_err(), "a number could be used twice");
        fs::remove_dir_all(&folder).unwrap();
    }
}

//! The devices that may connect, in a plain text file. It is read for every
//! request, so removing a line takes effect at once.

use std::fs::{self, File};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

fn file(folder: &Path) -> PathBuf {
    folder.join("devices")
}

fn entries(folder: &Path) -> io::Result<Vec<(u32, blake3::Hash)>> {
    let text = match fs::read_to_string(file(folder)) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => String::new(),
        text => text?,
    };
    let parse = |line: &str| {
        let mut words = line.split(' ');
        Some((words.next()?.parse().ok()?, blake3::Hash::from_hex(words.next()?).ok()?))
    };
    Ok(text.lines().filter_map(parse).collect())
}

/// Adds a device and returns its token, which is not stored.
pub fn add(folder: &Path, name: &str) -> io::Result<String> {
    fs::create_dir_all(folder)?;
    // Numbers are never reused, even if lines were removed.
    let counter = folder.join("devices.next");
    let used = entries(folder)?.iter().map(|e| e.0).max().unwrap_or(0);
    let next = fs::read_to_string(&counter).ok().and_then(|t| t.trim().parse().ok()).unwrap_or(1);
    let number = next.max(used + 1);
    fs::write(&counter, format!("{}\n", number + 1))?;
    File::open(&counter)?.sync_all()?;

    let mut secret = [0; 32];
    getrandom::fill(&mut secret).map_err(io::Error::other)?;
    let token = format!("{number}:{}", blake3::Hash::from_bytes(secret).to_hex());
    let mut devices = File::options().create(true).append(true).open(file(folder))?;
    writeln!(devices, "{number} {} {}", blake3::hash(token.as_bytes()).to_hex(), name.replace(['\n', '\r'], " "))?;
    devices.sync_all()?;
    Ok(token)
}

pub fn find(folder: &Path, token: &str) -> io::Result<Option<u32>> {
    let hash = blake3::hash(token.as_bytes());
    Ok(entries(folder)?.into_iter().find(|(_, h)| *h == hash).map(|(number, _)| number))
}

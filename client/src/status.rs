//! Answers the most important question: can the laptop be put away?
//!
//! The running client is asked every time. A stored answer could be outdated,
//! and would still be there after a crash.

use crate::disk::Disk;
use crate::files::{Shared, State};
use crate::remote::BUSY;
use holdall_core::client::{Client, Record};
use holdall_core::protocol::{Halt, NodeId, ROOT, Refusal};
use std::fmt::Write;
use std::fs::{self, File};
use std::io::{self, Read, Write as _};
use std::os::fd::AsRawFd;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, SystemTime};

const LISTED: usize = 50;
const SOCKET: &str = "status.socket";
/// Nobody may wait forever for a program that hangs.
const PATIENCE: Duration = Duration::from_secs(30);

pub struct Status {
    /// The server has everything.
    pub safe: bool,
    pub text: String,
}

fn path(client: &Client<Disk>, id: NodeId) -> String {
    let mut names = Vec::new();
    let mut at = client.get(id);
    while let Some(view) = at.filter(|_| names.len() < 64) {
        names.push(view.name);
        at = (view.parent != ROOT).then(|| client.get(view.parent)).flatten();
    }
    names.reverse();
    one_line(&names.join("/"))
}

/// A name may contain line breaks, and could otherwise pretend to be a status.
pub(crate) fn one_line(text: &str) -> String {
    let mut out = String::new();
    for c in text.chars() {
        if c.is_control() { out.extend(c.escape_default()) } else { out.push(c) }
    }
    out
}

fn reason(refusal: Refusal) -> &'static str {
    match refusal {
        Refusal::NoAccess => "no write access",
        Refusal::UnknownNode => "the server doesn't know this file",
        Refusal::InvalidName => "the server doesn't allow this name",
        Refusal::Unreadable => "the pending content on this device is damaged",
    }
}

pub(crate) fn halted(halt: &Halt) -> &'static str {
    match halt {
        Halt::OtherInstallation => "this device token belongs to another data folder; add a new device",
        Halt::OtherServer => "this is not the server this data folder belongs to",
        Halt::ServerIsOlder(_) => "the server was restored from a backup; its list is needed first",
        Halt::ClientIsOlder => "this data folder was restored from a backup; add a new device",
    }
}

fn describe(client: &Client<Disk>, record: &Record) -> String {
    let what = if record.deleted { "deleted " } else { "" };
    match (path(client, record.id), record.attention) {
        (path, None) => format!("{what}{path}"),
        (path, Some(refusal)) => format!("{what}{path}: {}", reason(refusal)),
    }
}

fn describe_open(client: &Client<Disk>, id: NodeId, uploaded: Option<SystemTime>) -> String {
    let path = path(client, id);
    match uploaded {
        None => path,
        Some(at) => {
            let minutes = at.elapsed().unwrap_or_default().as_secs() / 60 + 1;
            format!("{path}: except for the last {minutes} min, the server has it")
        }
    }
}

fn connection(problem: Option<&str>) -> String {
    match problem {
        None => "Connected\n".into(),
        Some(BUSY) => "Connected, but very slowly\n".into(),
        Some(problem) => format!("Not connected: {problem}\n"),
    }
}

fn status(state: &mut State) -> Status {
    if state.repair().is_err() {
        // What is in memory may differ from what is on the disk.
        return Status { safe: false, text: "The local storage can't be used\n".into() };
    }
    let client = &state.client;
    let records = &client.state().records;
    let mut attention = client.state().attention();
    let refused = attention.len();
    // There may be millions, so only those that are shown are looked at.
    let pending = records.len() - refused;
    let mut waiting = records.values().filter(|r| r.attention.is_none());
    let recovered = state.client.disk.recovered().unwrap_or_default();
    let missing = state.client.disk.still_missing();
    let writing = state.unsaved();
    let unclear = refused + recovered.len() + missing.len();

    let mut out = String::new();
    out.push_str(&connection(state.problem.as_ref().or(state.uploads.problem.as_ref()).map(String::as_str)));
    if !client.state().listed {
        out.push_str("Still loading the file list; opened folders come first\n");
    }
    if state.halted {
        out.push_str("It is not certain that the server still has everything\n");
    } else if let Some(recovery) = &client.state().recovery {
        out.push_str(if recovery.is_server_restored() {
            "The server was restored from a backup; finding out what it lacks\n"
        } else {
            "This device was added again; finding out what the server lacks\n"
        });
    } else if pending == 0 && unclear == 0 && writing.is_empty() {
        out.push_str("All safe\n");
        return Status { safe: true, text: out };
    }
    // Finding the paths takes time, so only those that are shown count.
    let mut section = |title: &str, count: usize, lines: &mut dyn Iterator<Item = String>| {
        if count > 0 {
            let _ = writeln!(out, "{count} {title}");
            lines.take(LISTED).for_each(|l| out.extend(["  ", &l, "\n"]));
            if count > LISTED {
                let _ = writeln!(out, "  and {} more", count - LISTED);
            }
        }
    };
    let file = |p: &PathBuf| one_line(&p.display().to_string());
    section("pending", pending, &mut waiting.by_ref().map(|r| describe(client, r)));
    section("open, not uploaded", writing.len(), &mut writing.iter().map(|(id, at)| describe_open(client, *id, *at)));
    section("need attention", refused, &mut attention.by_ref().map(|r| describe(client, r)));
    section("recovered after a crash", recovered.len(), &mut recovered.iter().map(file));
    let title = format!(
        "not on the restored server and not on this device; another device may still bring them back. \
         Delete \"{}\" if they are no longer needed",
        one_line(&client.disk.missing_file().display().to_string())
    );
    section(&title, missing.len(), &mut missing.iter().cloned());
    Status { safe: false, text: out }
}

/// The path of a socket may only have about 100 bytes; this one is short.
fn address(folder: &File) -> PathBuf {
    format!("/proc/self/fd/{}/{SOCKET}", folder.as_raw_fd()).into()
}

fn answer(shared: &Shared, mut to: UnixStream) -> io::Result<()> {
    to.set_write_timeout(Some(PATIENCE))?;
    let status = status(&mut shared.lock());
    to.write_all(&[u8::from(status.safe)])?;
    to.write_all(status.text.as_bytes())
}

/// Answers everyone who asks for the status. Nobody else may use the data
/// folder, so a socket that exists is left over from a crash.
pub(crate) fn serve(shared: &Arc<Shared>) -> io::Result<()> {
    let folder = File::open(&shared.folder)?;
    let address = address(&folder);
    match fs::remove_file(&address) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
        _ => {}
    }
    let listener = UnixListener::bind(&address)?;
    let shared = shared.clone();
    thread::spawn(move || {
        loop {
            let answered = listener.accept().and_then(|(to, _)| answer(&shared, to));
            if let Err(e) = answered {
                eprintln!("can't tell the status: {e}");
                thread::sleep(Duration::from_millis(100));
            }
        }
    });
    Ok(())
}

/// Asks the client that uses this data folder. `None` if there isn't one.
pub fn ask(folder: &Path) -> io::Result<Option<Status>> {
    let folder = File::open(folder)?;
    let mut client = match UnixStream::connect(address(&folder)) {
        Err(e) if matches!(e.kind(), io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused) => return Ok(None),
        client => client?,
    };
    client.set_read_timeout(Some(PATIENCE))?;
    let mut answer = Vec::new();
    client.read_to_end(&mut answer)?;
    // Without an answer, it has just ended.
    let Some((safe, text)) = answer.split_first() else { return Ok(None) };
    Ok(Some(Status { safe: *safe == 1, text: String::from_utf8_lossy(text).into_owned() }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_slow_connection_is_not_called_a_lost_one() {
        assert_eq!(connection(None), "Connected\n");
        assert_eq!(connection(Some(BUSY)), "Connected, but very slowly\n");
        assert_eq!(connection(Some("offline")), "Not connected: offline\n");
    }
}

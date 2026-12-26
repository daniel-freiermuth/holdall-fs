//! Answers the most important question: can the laptop be put away?

use crate::disk::Disk;
use crate::files::State;
use fileserver_core::client::{Client, Record};
use fileserver_core::protocol::{Halt, NodeId, ROOT, Refusal};
use fileserver_storage::create_new;
use std::fmt::Write;
use std::fs;
use std::io::Write as _;
use std::path::PathBuf;

const LISTED: usize = 50;

fn path(client: &Client<Disk>, id: NodeId) -> String {
    let mut names = Vec::new();
    let mut at = client.get(id);
    while let Some(view) = at.filter(|_| names.len() < 64) {
        names.push(view.name);
        at = (view.parent != ROOT).then(|| client.get(view.parent)).flatten();
    }
    names.reverse();
    names.join("/")
}

fn reason(refusal: Refusal) -> &'static str {
    match refusal {
        Refusal::NoAccess => "no write access",
        Refusal::UnknownNode => "the server doesn't know this file",
        Refusal::InvalidName => "the server doesn't allow this name",
        Refusal::Unreadable => "the pending content on this device is damaged",
    }
}

pub(crate) fn halted(halt: Halt) -> &'static str {
    match halt {
        Halt::OtherInstallation => "this device token belongs to another data folder; add a new device",
        Halt::OtherServer => "this is not the server this data folder belongs to",
        Halt::ServerIsOlder => "the server was restored from a backup and is older than this device",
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

pub(crate) fn text(state: &State) -> String {
    let client = &state.client;
    let (attention, pending): (Vec<&Record>, Vec<&Record>) =
        client.state().records.values().partition(|r| r.attention.is_some());
    let recovered = state.client.disk.recovered().unwrap_or_default();
    let writing = state.being_written();
    let unclear = attention.len() + recovered.len();

    let mut out = String::new();
    let _ = match &state.problem {
        Some(problem) => writeln!(out, "Not connected: {problem}"),
        None => writeln!(out, "Connected"),
    };
    if !client.state().listed {
        out.push_str("Still loading the file list; opened folders come first\n");
    }
    if pending.is_empty() && unclear == 0 && writing.is_empty() {
        out.push_str("All safe\n");
        return out;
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
    let file = |p: &PathBuf| p.display().to_string();
    section("pending", pending.len(), &mut pending.iter().map(|r| describe(client, r)));
    section("open, not uploaded", writing.len(), &mut writing.iter().map(|id| path(client, *id)));
    section("need attention", attention.len(), &mut attention.iter().map(|r| describe(client, r)));
    section("recovered after a crash", recovered.len(), &mut recovered.iter().map(file));
    out
}

/// Writes the status where it can be read without the client's help.
pub(crate) fn publish(state: &mut State) {
    let text = text(state);
    if text != state.published {
        let new = state.folder.join("status.new");
        let write = || {
            create_new(&new)?.write_all(text.as_bytes())?;
            fs::rename(&new, state.folder.join("status"))
        };
        if write().is_ok() {
            state.published = text;
        }
    }
}

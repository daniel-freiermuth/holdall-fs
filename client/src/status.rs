//! Answers the most important question: can the laptop be put away?

use crate::files::State;
use fileserver_core::client::{Client, Record};
use fileserver_core::protocol::{Halt, NodeId, ROOT, Refusal};
use std::fmt::Write;
use std::fs;

const LISTED: usize = 50;

fn path(client: &Client, id: NodeId) -> String {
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

pub fn halted(halt: Halt) -> &'static str {
    match halt {
        Halt::OtherInstallation => "this device token belongs to another data folder; add a new device",
        Halt::OtherServer => "this is not the server this data folder belongs to",
        Halt::ServerIsOlder => "the server was restored from a backup and is older than this device",
        Halt::ClientIsOlder => "this data folder was restored from a backup; add a new device",
    }
}

fn describe(client: &Client, record: &Record) -> String {
    let what = if record.deleted { "deleted " } else { "" };
    match (path(client, record.id), record.attention) {
        (path, None) => format!("  {what}{path}"),
        (path, Some(refusal)) => format!("  {what}{path}: {}", reason(refusal)),
    }
}

pub fn text(state: &State) -> String {
    let client = &state.client;
    let (attention, pending): (Vec<&Record>, Vec<&Record>) =
        client.state().records.values().partition(|r| r.attention.is_some());
    let recovered = state.disk.recovered().unwrap_or_default();
    let writing = state.being_written();
    let unclear = attention.len() + recovered.len() + state.lost.len();

    let mut out = String::new();
    let _ = match &state.problem {
        Some(problem) => writeln!(out, "Not connected: {problem}"),
        None => writeln!(out, "Connected"),
    };
    if pending.is_empty() && unclear == 0 && writing.is_empty() {
        out.push_str("All safe\n");
        return out;
    }
    let mut section = |title: &str, lines: Vec<String>| {
        if !lines.is_empty() {
            let _ = writeln!(out, "{} {title}", lines.len());
            lines.iter().take(LISTED).for_each(|l| out.extend([l, "\n"]));
            if lines.len() > LISTED {
                let _ = writeln!(out, "  and {} more", lines.len() - LISTED);
            }
        }
    };
    section("pending", pending.iter().map(|r| describe(client, r)).collect());
    section("open, not uploaded", writing.iter().map(|id| format!("  {}", path(client, *id))).collect());
    section("need attention", attention.iter().map(|r| describe(client, r)).collect());
    section("recovered after a crash", recovered.iter().map(|p| format!("  {}", p.display())).collect());
    section("without a name", state.lost.iter().map(|p| format!("  {}", p.display())).collect());
    out
}

/// Writes the status where it can be read without the client's help.
pub fn publish(state: &mut State) {
    let text = text(state);
    if text != state.published {
        let new = state.folder.join("status.new");
        if fs::write(&new, &text).and_then(|()| fs::rename(&new, state.folder.join("status"))).is_ok() {
            state.published = text;
        }
    }
}

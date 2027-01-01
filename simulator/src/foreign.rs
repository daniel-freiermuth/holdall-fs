//! What others may send, as bytes. `fuzz/` looks for inputs that reach new code, and
//! `tests/hostile.rs` repeats what it has found.

use crate::{PART, Rng, SERVER_LIMITS, SimDisk, client_limits, handle, hostile_client, hostile_server, work};
use holdall_core::client::Client;
use holdall_core::disk::Database;
use holdall_core::protocol::{
    Action, Attributes, Change, ChangeId, Content, Envelope, Halt, Kind, NodeId, ROOT, Reply, Request, Response,
};
use holdall_core::server::{Origin, Server};
use serde::Serialize;
use serde::de::DeserializeOwned;

/// Whatever can be read must mean the same after writing it again.
pub(crate) fn read<T: Serialize + DeserializeOwned>(bytes: &[u8]) -> Option<T> {
    let message: T = postcard::from_bytes(bytes).ok()?;
    let written = postcard::to_stdvec(&message).expect("plain data");
    let again: T = postcard::from_bytes(&written).expect("just written");
    assert!(postcard::to_stdvec(&again).expect("plain data") == written, "changed by sending it");
    Some(message)
}

/// Sends a message. Sometimes a byte of it is wrong: then it may be another one,
/// or can't be read.
pub(crate) fn transmit<T: Serialize + DeserializeOwned>(rng: &mut Rng, message: &T) -> Option<T> {
    let mut bytes = postcard::to_stdvec(message).expect("plain data");
    if rng.percent(10) {
        let at = rng.below(bytes.len());
        bytes[at] ^= 1 + rng.below(255) as u8;
    }
    read(&bytes)
}

fn create(device: u32, number: u32, kind: Kind, content: Option<Content>) -> Request {
    let (parent, name, attributes) = (ROOT, format!("{number}"), Attributes::default());
    let action = Action::Create { parent, name, kind, content, attributes };
    let id = ChangeId { device, number: number.into() };
    Request::Commit { changes: vec![Change { id, node: NodeId { device, number }, action }] }
}

/// A message from a device that may do everything.
pub fn message_to_server(bytes: &[u8]) {
    let Some(envelope) = read::<Envelope>(bytes) else { return };
    let mut server = Server::start(SimDisk::default(), SERVER_LIMITS, [1; 16]).expect("nothing fails here");
    let content = Content::of(b"content");
    let offsets = (0..content.size).step_by(PART as usize);
    let part = |offset: u64| {
        let end = content.size.min(offset + PART) as usize;
        Request::Part { content, offset, bytes: b"content"[offset as usize..end].into() }
    };
    let file = create(2, 1, Kind::File, Some(content));
    for request in offsets.map(part).chain([file, create(2, 2, Kind::Folder, None)]) {
        handle(&mut server, true, 2, request).expect("nothing fails here");
    }
    for request in &envelope.requests {
        for begun in server.begin(true, 1, request).expect("a request must not stop the server") {
            work(&mut server, begun).expect("nothing fails here");
        }
    }
    let origin = Origin { device: 1, time: 1 };
    let answer = server.exchange([2; 16], true, origin, envelope).expect("a request must not stop the server");
    let answer = postcard::to_stdvec(&answer.content).expect("plain data");
    assert!(read::<Reply>(&answer).is_some(), "nobody can read the answer");
    let history = server.disk.lists().history.values();
    assert_eq!(history.take(2).filter(|(n, _)| n.id.device == 2).count(), 2, "the history was changed");
    assert_eq!(server.disk.peek(content), Some(b"content".as_slice()), "an old version was deleted");
}

/// An answer to a client that has changed something.
pub fn answer_to_client(bytes: &[u8]) {
    let Some(reply) = read::<Reply>(bytes) else { return };
    let (mut client, _) = Client::start(SimDisk::default(), 1, client_limits(2)).expect("nothing fails here");
    let attributes = Attributes::default();
    let list = Response::Feed { since: 0, upto: 0, complete: true, nodes: Vec::new() };
    client.handle(list).expect("nothing fails here");
    let folder = client.create_folder(ROOT, "folder", attributes).expect("nothing is there yet");
    client.create_file(folder, "file", b"saved here".into(), attributes).expect("nothing is there yet");
    client.poll().expect("nothing fails here");
    match reply {
        Reply::Ok { position, responses, .. } => {
            client.reach(position).expect("an answer must not stop the client");
            for response in responses {
                client.handle(response).expect("an answer must not stop the client");
            }
        }
        Reply::Halt(Halt::ServerIsOlder(runs)) => client.server_restored(&runs).expect("nothing fails here"),
        Reply::Halt(_) => {}
    }
    let saved = Content::of(b"saved here");
    assert!(
        !client.unconfirmed().any(|c| c == saved) || client.disk.peek(saved).is_some(),
        "the only copy was deleted"
    );
    client.restart().expect("nothing fails here");
    client.poll().expect("nothing fails here");
}

type Reader = fn(&[u8]);

/// All of them, as they are called in `fuzz/`.
pub const FOREIGN: [(&str, Reader); 4] = [
    ("message_to_server", message_to_server),
    ("answer_to_client", answer_to_client),
    ("hostile_client", |bytes| hostile_client(Rng::from_bytes(bytes))),
    ("hostile_server", |bytes| hostile_server(Rng::from_bytes(bytes))),
];

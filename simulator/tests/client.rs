//! Situations that are too rare to rely on random runs.

use fileserver_core::client::{Client, Limits};
use fileserver_core::protocol::{Attributes, Content, Kind, Node, NodeId, ROOT, Response, Seq};
use fileserver_simulator::SimDisk;
use std::time::{Duration, Instant};

fn id(number: u32) -> NodeId {
    NodeId { device: 2, number }
}

fn node(number: u32, parent: NodeId, kind: Kind, seq: Seq, deleted: bool) -> Node {
    Node {
        id: id(number),
        parent,
        name: format!("{kind:?} {number}"),
        kind,
        content: (kind == Kind::File).then(|| Content::of(&number.to_le_bytes())),
        attributes: Attributes::default(),
        deleted,
        content_version: 1,
        place_version: seq,
        seq,
    }
}

fn feed(since: Seq, upto: Seq, nodes: Vec<Node>) -> Response {
    Response::Feed { since, upto, complete: true, nodes }
}

/// Moves on several devices can arrive half: then folders seem to contain each
/// other. Searching them must end.
#[test]
fn deleted_folders_that_contain_each_other_are_searched_once() {
    let (mut client, _) = Client::start(SimDisk::default(), 1, Limits::default()).unwrap();
    let folder = |number, parent, seq, deleted| node(number, parent, Kind::Folder, seq, deleted);
    client.handle(feed(0, 2, vec![folder(1, ROOT, 1, false), folder(2, ROOT, 2, false)])).unwrap();
    for number in [1, 2] {
        client.set_attributes(id(number), Attributes { modified: 5, executable: false }).unwrap();
    }
    client.handle(feed(2, 4, vec![folder(1, id(2), 3, true), folder(2, id(1), 4, true)])).unwrap();
    assert!(client.get(id(1)).is_none());
}

/// Someone deletes a large folder and creates it again, e.g. `node_modules`.
#[test]
fn deleted_files_do_not_slow_down_a_new_folder_with_the_same_name() {
    let (mut client, _) = Client::start(SimDisk::default(), 1, Limits::default()).unwrap();
    let mut nodes = vec![node(1, ROOT, Kind::Folder, 1, true)];
    nodes.extend((2..50_000).map(|n| node(n, id(1), Kind::File, u64::from(n), true)));
    client.handle(feed(0, 50_000, nodes)).unwrap();
    let new = client.create_folder(ROOT, "Folder 1", Attributes::default()).unwrap();
    let start = Instant::now();
    for _ in 0..1000 {
        assert_eq!(client.lookup(ROOT, "Folder 1").unwrap().map(|v| v.id), Some(new));
    }
    // Takes a few milliseconds, but reading all deleted files every time would
    // take many seconds.
    assert!(start.elapsed() < Duration::from_secs(2), "{:?}", start.elapsed());
}

/// After a failure the client starts again while the answer is still coming.
#[test]
fn late_answers_do_not_complete_a_folder() {
    let (mut client, _) = Client::start(SimDisk::default(), 1, Limits::default()).unwrap();
    let after = "File 7".to_owned();
    client.handle(Response::Folder { folder: ROOT, after, complete: true, nodes: Vec::new() }).unwrap();
    assert!(client.children(ROOT).is_err(), "only the end of the folder was received");
}

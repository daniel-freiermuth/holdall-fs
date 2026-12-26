//! Situations that are too rare to rely on random runs.

use fileserver_core::client::{Client, Limits};
use fileserver_core::disk::Database;
use fileserver_core::protocol::{
    Action, Attributes, Change, Content, Kind, Node, NodeId, Outcome, ROOT, Request, Response, Seq,
};
use fileserver_simulator::{ClientTables, Crash, Rng, SimDisk};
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

/// A file is deleted here while a program still has it open and someone else
/// saves a new version. The delete fails, and then the program saves.
#[test]
fn a_failed_delete_does_not_hide_what_someone_else_has_saved() {
    let (mut client, _) = Client::start(SimDisk::default(), 1, Limits::default()).unwrap();
    let old = node(1, ROOT, Kind::File, 1, false);
    client.handle(feed(0, 1, vec![old.clone()])).unwrap();
    let program = client.open(id(1)).unwrap();
    client.remove(id(1)).unwrap();
    let delete = sent(&mut client).expect("the delete is sent");
    client.close(program, b"ours".to_vec(), Attributes::default()).unwrap();
    let theirs = Node { content: Some(Content::of(b"theirs")), content_version: 2, seq: 2, ..old };
    client.handle(Response::Results(vec![(delete.id, Outcome::Done(theirs))])).unwrap();

    client.poll().unwrap(); // Offers the content.
    client.handle(Response::Missing { content: Content::of(b"ours"), offsets: Vec::new() }).unwrap();
    let action = sent(&mut client).expect("the new version is sent").action;
    assert!(matches!(action, Action::SetContent { base: 1, .. }), "nobody has seen theirs: {action:?}");
}

/// A power cut takes the newest version of a file whose first one is on its
/// way. Then its time must go as well.
#[test]
fn a_lost_version_takes_its_attributes_along() {
    let (mut lost, attributes) = (0, |modified| Attributes { modified, executable: false });
    for seed in 0..20 {
        let (mut client, _) = Client::start(SimDisk::default(), 1, Limits::default()).unwrap();
        client.handle(feed(0, 0, Vec::new())).unwrap();
        let file = client.create_file(ROOT, "file", b"old".to_vec(), attributes(1)).unwrap();
        client.poll().unwrap();
        client.handle(Response::Missing { content: Content::of(b"old"), offsets: Vec::new() }).unwrap();
        assert!(sent(&mut client).is_some());
        let handle = client.open(file).unwrap();
        client.close(handle, b"new".to_vec(), attributes(2)).unwrap();
        client.disk.sync_db().unwrap(); // But not the content.
        client.disk.crash(Crash::Power, &mut Rng::new(seed));
        client.restart().unwrap();
        let view = client.get(file).unwrap();
        let old = view.content == Some(Content::of(b"old"));
        lost += u32::from(old);
        assert_eq!(view.attributes.modified, if old { 1 } else { 2 });
    }
    assert!(lost > 0, "nothing was lost");
}

/// The only change in the next messages.
fn sent(client: &mut Client<SimDisk<ClientTables>>) -> Option<Change> {
    client.poll().unwrap().into_iter().find_map(|request| match request {
        Request::Commit { mut changes } => changes.pop(),
        _ => None,
    })
}

/// After a failure the client starts again while the answer is still coming.
#[test]
fn late_answers_do_not_complete_a_folder() {
    let (mut client, _) = Client::start(SimDisk::default(), 1, Limits::default()).unwrap();
    let after = "File 7".to_owned();
    client.handle(Response::Folder { folder: ROOT, after, complete: true, nodes: Vec::new() }).unwrap();
    assert!(client.children(ROOT).is_err(), "only the end of the folder was received");
}

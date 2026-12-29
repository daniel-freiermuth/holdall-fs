//! Situations that are too rare to rely on random runs.

use holdall_core::client::{Client, Limits, Recovered};
use holdall_core::disk::Database;
use holdall_core::protocol::{
    Action, Attributes, Change, Content, Kind, Node, NodeId, Outcome, ROOT, Request, Response, Seq,
};
use holdall_simulator::{ClientTables, Crash, Rng, SimDisk};
use std::collections::{BTreeMap, BTreeSet};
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
    client.handle(feed(0, 3, (1..4).map(|n| folder(n, ROOT, n.into(), false)).collect())).unwrap();
    client.create_file(id(1), "new", b"new".to_vec(), Attributes::default()).unwrap();
    let deleted = vec![folder(1, id(2), 4, true), folder(2, id(1), 5, true), folder(3, ROOT, 6, true)];
    client.handle(feed(3, 6, deleted)).unwrap();
    // The search starts at the new file and never gets to the last folder.
    assert_eq!([1, 2, 3].map(|n| client.get(id(n)).is_some()), [true, true, false]);
}

/// Otherwise files that haven't arrived yet would seem to be deleted.
#[test]
fn half_a_list_is_not_complete() {
    let (mut client, _) = Client::start(SimDisk::default(), 1, Limits::default()).unwrap();
    let file = |number, seq| node(number, ROOT, Kind::File, seq, false);
    client.handle(Response::Feed { since: 0, upto: 1, complete: false, nodes: vec![file(1, 1)] }).unwrap();
    assert!(client.children(ROOT).is_err());
    client.handle(feed(1, 2, vec![file(2, 2)])).unwrap();
    assert_eq!(client.children(ROOT).unwrap().len(), 2);
}

/// Someone moves a file into a folder and deletes that, while the file is
/// changed here.
#[test]
fn a_deleted_folder_stays_while_a_file_in_it_is_changed_here() {
    let (mut client, _) = Client::start(SimDisk::default(), 1, Limits::default()).unwrap();
    let nodes = |seq, deleted| {
        let folder = |number, parent| node(number, parent, Kind::Folder, seq, deleted);
        let file = node(4, if deleted { id(2) } else { ROOT }, Kind::File, seq, deleted);
        vec![folder(1, ROOT), folder(2, id(1)), folder(3, ROOT), file]
    };
    client.handle(feed(0, 1, nodes(1, false))).unwrap();
    let handle = client.open(id(4)).unwrap();
    client.close(handle, b"new".to_vec(), Attributes::default()).unwrap();
    client.handle(feed(1, 2, nodes(2, true))).unwrap();
    let there = |number| client.get(id(number)).is_some();
    assert_eq!([1, 2, 3, 4].map(there), [true, true, false, true]);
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

/// Searching a deleted folder must not look at everything that is pending.
#[test]
fn pending_changes_do_not_slow_down_deleted_folders() {
    let (mut client, _) = Client::start(SimDisk::default(), 1, Limits::default()).unwrap();
    let mut nodes = vec![node(1, ROOT, Kind::Folder, 1, true), node(2, ROOT, Kind::Folder, 1, false)];
    nodes.extend((3..20_000).map(|n| node(n, id(2), Kind::File, 1, false)));
    client.handle(feed(0, 1, nodes)).unwrap();
    for n in 3..20_000 {
        client.remove(id(n)).unwrap();
        client.create_file(id(2), &format!("new {n}"), Vec::new(), Attributes::default()).unwrap();
    }
    let start = Instant::now();
    for _ in 0..1000 {
        assert_eq!(client.lookup(ROOT, "Folder 1"), Ok(None));
    }
    assert!(start.elapsed() < Duration::from_secs(1), "{:?}", start.elapsed());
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

/// A file is on its way when the device is added again.
fn added_again(server_has: Vec<Node>) -> Client<SimDisk<ClientTables>> {
    let (mut client, _) = Client::start(SimDisk::default(), 1, Limits::default()).unwrap();
    client.handle(feed(0, 0, Vec::new())).unwrap();
    client.create_file(ROOT, "file", b"old".to_vec(), Attributes::default()).unwrap();
    client.poll().unwrap(); // Offers the content.
    client.handle(Response::Missing { content: Content::of(b"old"), offsets: Vec::new() }).unwrap();
    sent(&mut client).expect("the file is sent");
    let (mut client, _) = Client::start(std::mem::take(&mut client.disk), 2, Limits::default()).unwrap();
    let file = client.lookup(ROOT, "file").unwrap().expect("still there");
    let program = client.open(file.id).unwrap();
    client.close(program, b"new".to_vec(), Attributes::default()).unwrap();
    client.handle(feed(0, 5, server_has)).unwrap();
    assert!(matches!(client.finish_recovery(&BTreeMap::new()).unwrap(), Recovered::Done(_)));
    client
}

/// The newest version isn't on the disk yet, and the server never got the old one.
#[test]
fn a_device_that_is_added_again_keeps_the_older_version() {
    for seed in 0..20 {
        let mut client = added_again(Vec::new());
        client.disk.sync_db().unwrap();
        client.disk.crash(Crash::Power, &mut Rng::new(seed));
        client.restart().unwrap();
        let file = client.lookup(ROOT, "file").unwrap().expect("one of both versions");
        let content = file.content.unwrap();
        assert!([Content::of(b"old"), Content::of(b"new")].contains(&content));
        assert_eq!(client.disk.peek(content).map(Content::of), Some(content), "damaged");
    }
}

/// The file has arrived, but someone has deleted it and someone else saved a new
/// version, which brought it back. Then all its versions are the same again.
#[test]
fn a_device_that_is_added_again_replaces_nothing_unseen() {
    let theirs = Node {
        id: NodeId { device: 1, number: 0 },
        name: "file".into(),
        content: Some(Content::of(b"theirs")),
        content_version: 5,
        ..node(0, ROOT, Kind::File, 5, false)
    };
    let mut client = added_again(vec![theirs]);
    client.poll().unwrap(); // Offers the content.
    client.handle(Response::Missing { content: Content::of(b"new"), offsets: Vec::new() }).unwrap();
    let change = sent(&mut client).expect("the new version is sent");
    assert_eq!(change.node, NodeId { device: 1, number: 0 }, "the file exists already");
    assert!(matches!(change.action, Action::SetContent { base: 0, .. }), "nobody has seen theirs: {change:?}");
}

/// The only change in the next messages.
fn sent(client: &mut Client<SimDisk<ClientTables>>) -> Option<Change> {
    client.poll().unwrap().into_iter().find_map(|request| match request {
        Request::Commit { mut changes } => changes.pop(),
        _ => None,
    })
}

/// A database is saved again and again while it is open. What is on its way
/// must arrive, not start over with every new version.
#[test]
fn what_is_sent_early_is_not_replaced() {
    let (mut client, _) = Client::start(SimDisk::default(), 1, Limits::default()).unwrap();
    client.handle(feed(0, 0, Vec::new())).unwrap();
    let file = client.create_file(ROOT, "file", b"early".to_vec(), Attributes::default()).unwrap();
    client.set_held(BTreeSet::from([file]));
    assert_eq!(sent(&mut client), None, "it is still open");
    assert_eq!(client.sending(file), None);
    client.send_early(file);
    let early = Content::of(b"early");
    assert_eq!(client.sending(file), Some(early));
    let change = sent(&mut client).unwrap();
    assert_eq!(change.action.content(), Some(early));

    let handle = client.open(file).unwrap();
    client.close(handle, b"later".to_vec(), Attributes::default()).unwrap();
    assert_eq!(client.sending(file), Some(early));
    client.handle(Response::Results(vec![(change.id, Outcome::NeedContent)])).unwrap();
    let offered: Vec<_> = client.poll().unwrap().into_iter().filter(|r| matches!(r, Request::Offer { .. })).collect();
    assert_eq!(offered, [Request::Offer { content: early }]);
    client.handle(Response::Missing { content: early, offsets: Vec::new() }).unwrap();
    assert_eq!(sent(&mut client), Some(change.clone()));
    let node = Node { id: file, name: "file".into(), content: Some(early), ..node(1, ROOT, Kind::File, 1, false) };
    client.handle(Response::Results(vec![(change.id, Outcome::Done(node))])).unwrap();

    assert_eq!(sent(&mut client), None, "the later one waits until the file is closed");
    client.set_held(BTreeSet::new());
    client.poll().unwrap();
    client.handle(Response::Missing { content: Content::of(b"later"), offsets: Vec::new() }).unwrap();
    assert_eq!(sent(&mut client).unwrap().action.content(), Some(Content::of(b"later")));
}

/// Many files are renamed, each to the old name of another. However they depend
/// on each other, a message has at most `at_once` changes, unless they only
/// work together.
#[test]
fn many_changes_go_in_several_messages() {
    const FILES: u32 = 100;
    let limits = |changes_per_poll| Limits { changes_per_poll, ..Limits::default() };
    let largest = |at_once, new_name: &dyn Fn(u32) -> u32| {
        let (mut client, _) = Client::start(SimDisk::default(), 1, limits(at_once)).unwrap();
        let mut files: Vec<Node> = (1..=FILES).map(|n| node(n, ROOT, Kind::File, n.into(), false)).collect();
        client.handle(feed(0, FILES.into(), files.clone())).unwrap();
        for step in ["moving", ""] {
            for n in 1..=FILES {
                client.rename(id(n), ROOT, &format!("{step}File {}", new_name(n))).unwrap();
            }
        }
        let (mut largest, mut seq) = (0, u64::from(FILES));
        while !client.state().records.is_empty() {
            let mut requests = client.poll().unwrap();
            let Some(Request::Commit { changes }) = requests.pop() else { panic!("nothing is sent any more") };
            largest = largest.max(changes.len());
            let moved: BTreeSet<NodeId> = changes.iter().map(|c| c.node).collect();
            let results = changes.into_iter().map(|change| {
                let Action::Move { name, .. } = change.action else { panic!("{change:?}") };
                let taken = files.iter().find(|f| f.name == name && !moved.contains(&f.id));
                assert_eq!(taken, None, "the name isn't free yet");
                seq += 1;
                let file = files.iter_mut().find(|f| f.id == change.node).unwrap();
                *file = Node { name, place_version: seq, seq, ..file.clone() };
                (change.id, Outcome::Done(file.clone()))
            });
            let results = results.collect();
            client.handle(Response::Results(results)).unwrap();
        }
        assert!(files.iter().all(|f| f.name == format!("File {}", new_name(f.id.number))));
        largest
    };
    for at_once in [1, 7, 1_000] {
        let expected = at_once.min(FILES as usize);
        assert!(largest(at_once, &|n| n + 1000) <= expected);
        assert!(largest(at_once, &|n| n + 1) <= expected, "each waits for the next");
        assert!(largest(at_once, &|n| n - 1) <= expected, "each waits for the one before");
        // Pairs, and all of them in a circle.
        assert!(largest(at_once, &|n| ((n - 1) ^ 1) + 1) <= expected.max(2));
        assert_eq!(largest(at_once, &|n| n % FILES + 1), FILES as usize);
    }
}

/// After a failure the client starts again while the answer is still coming.
#[test]
fn late_answers_do_not_complete_a_folder() {
    let (mut client, _) = Client::start(SimDisk::default(), 1, Limits::default()).unwrap();
    let after = "File 7".to_owned();
    client.handle(Response::Folder { folder: ROOT, after, complete: true, nodes: Vec::new() }).unwrap();
    assert!(client.children(ROOT).is_err(), "only the end of the folder was received");
}

//! Situations that are too rare to rely on random runs.

use holdall_core::client::{Client, Limits, Recovered};
use holdall_core::disk::{ClientLists, Database};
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
    client.handle(Response::Missing { content: Content::of(b"ours"), offsets: Vec::new(), compared: 0 }).unwrap();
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
        client.handle(Response::Missing { content: Content::of(b"old"), offsets: Vec::new(), compared: 0 }).unwrap();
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

/// The same if only a new time is on its way.
#[test]
fn a_lost_version_brings_back_the_time_that_is_on_its_way() {
    let mut lost = 0;
    for seed in 0..20 {
        let (mut client, _) = Client::start(SimDisk::default(), 1, Limits::default()).unwrap();
        client.handle(feed(0, 1, vec![file_1()])).unwrap();
        let touched = Attributes { modified: 5, executable: false };
        client.set_attributes(id(1), touched).unwrap();
        assert!(sent(&mut client).is_some());
        save(&mut client, b"new");
        client.disk.sync_db().unwrap(); // But not the content.
        client.disk.crash(Crash::Power, &mut Rng::new(seed));
        client.restart().unwrap();
        let view = client.get(id(1)).unwrap();
        let old = view.content != Some(Content::of(b"new"));
        lost += u32::from(old);
        assert_eq!(view.attributes, if old { touched } else { CHANGED });
    }
    assert!(lost > 0, "nothing was lost");
}

/// A file is on its way when the device is added again.
fn added_again(server_has: Vec<Node>) -> Client<SimDisk<ClientTables>> {
    let (mut client, _) = Client::start(SimDisk::default(), 1, Limits::default()).unwrap();
    client.handle(feed(0, 0, Vec::new())).unwrap();
    client.create_file(ROOT, "file", b"old".to_vec(), Attributes::default()).unwrap();
    client.poll().unwrap(); // Offers the content.
    client.handle(Response::Missing { content: Content::of(b"old"), offsets: Vec::new(), compared: 0 }).unwrap();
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
    client.handle(Response::Missing { content: Content::of(b"new"), offsets: Vec::new(), compared: 0 }).unwrap();
    let change = sent(&mut client).expect("the new version is sent");
    assert_eq!(change.node, NodeId { device: 1, number: 0 }, "the file exists already");
    assert!(matches!(change.action, Action::SetContent { base: 0, .. }), "nobody has seen theirs: {change:?}");
}

/// How a device learns that its version became a conflict copy.
#[derive(Clone, Copy)]
enum Learns {
    FromTheAnswer,
    /// It is added again before it hears the answer.
    FromTheList,
}

const BOTH: [Learns; 2] = [Learns::FromTheAnswer, Learns::FromTheList];

type User = fn(&mut Client<SimDisk<ClientTables>>);

const COPY: NodeId = NodeId { device: 0, number: 1 };
const CHANGED: Attributes = Attributes { modified: 7, executable: true };

fn file_1() -> Node {
    node(1, ROOT, Kind::File, 1, false)
}

fn theirs() -> Node {
    Node { content: Some(Content::of(b"theirs")), content_version: 2, seq: 2, ..file_1() }
}

fn conflict_copy() -> Node {
    Node {
        id: COPY,
        name: "File 1 (conflict, device 1)".into(),
        content: Some(Content::of(b"ours")),
        content_version: 3,
        ..node(1, ROOT, Kind::File, 3, false)
    }
}

fn save(client: &mut Client<SimDisk<ClientTables>>, bytes: &[u8]) {
    let program = client.open(id(1)).unwrap();
    client.close(program, bytes.to_vec(), CHANGED).unwrap();
}

/// A new version of a file is sent. The server then has `now` and `copy`, and
/// the user goes on before the device learns that.
fn after_a_conflict(
    learns: Learns,
    now: Node,
    copy: Node,
    copy_is_known: bool,
    user: User,
) -> Client<SimDisk<ClientTables>> {
    let (mut client, _) = Client::start(SimDisk::default(), 1, Limits::default()).unwrap();
    client.handle(feed(0, 1, vec![file_1()])).unwrap();
    let program = client.open(id(1)).unwrap();
    client.close(program, b"ours".to_vec(), Attributes::default()).unwrap();
    client.poll().unwrap(); // Offers the content.
    client.handle(Response::Missing { content: Content::of(b"ours"), offsets: Vec::new(), compared: 0 }).unwrap();
    let change = sent(&mut client).expect("our version is sent");
    if copy_is_known {
        client.handle(feed(1, 3, vec![now.clone(), copy.clone()])).unwrap();
    }
    user(&mut client);
    match learns {
        Learns::FromTheAnswer => {
            let outcome = Outcome::Conflict { original: now, copy };
            client.handle(Response::Results(vec![(change.id, outcome)])).unwrap();
        }
        Learns::FromTheList => {
            // A new number: nothing was made with it yet.
            client = Client::start(std::mem::take(&mut client.disk), 4, Limits::default()).unwrap().0;
            client.handle(feed(0, 3, vec![now, copy])).unwrap();
            assert!(matches!(client.finish_recovery(&BTreeMap::new()).unwrap(), Recovered::Done(_)));
        }
    }
    client
}

/// What is still sent, and for which file.
fn sent_after_a_conflict(
    learns: Learns,
    now: Node,
    copy: Node,
    copy_is_known: bool,
    user: User,
) -> Vec<(NodeId, Action)> {
    let mut client = after_a_conflict(learns, now, copy, copy_is_known, user);
    for bytes in [b"ours".as_slice(), b"later"] {
        client.poll().unwrap(); // Offers the content.
        client.handle(Response::Missing { content: Content::of(bytes), offsets: Vec::new(), compared: 0 }).unwrap();
    }
    let device = client.device();
    let requests = client.poll().unwrap().into_iter();
    let changes = requests.filter_map(|r| if let Request::Commit { changes } = r { Some(changes) } else { None });
    let changes = changes.flatten().inspect(|c| assert_eq!(c.id.device, device, "the server takes no others"));
    changes.map(|c| (c.node, c.action)).collect()
}

#[test]
fn a_device_that_is_added_again_knows_its_conflict_copies() {
    let renamed = Node { name: "mine".into(), place_version: 4, ..conflict_copy() };
    let deleted = Node { deleted: true, ..conflict_copy() };
    for known in [false, true] {
        for copy in [conflict_copy(), renamed.clone(), deleted.clone()] {
            assert_eq!(sent_after_a_conflict(Learns::FromTheList, theirs(), copy, known, |_| {}), []);
        }
    }
}

/// They were meant for our version, not for theirs, which nobody here has seen.
#[test]
fn later_changes_follow_a_conflict_copy() {
    for learns in BOTH {
        let sent = |user| sent_after_a_conflict(learns, theirs(), conflict_copy(), false, user);
        let later = Action::SetContent { base: 3, content: Content::of(b"later"), attributes: CHANGED };
        assert_eq!(sent(|c| save(c, b"later")), [(COPY, later)]);
        assert_eq!(sent(|c| c.remove(id(1)).unwrap()), [(COPY, Action::Delete { base: 3 })]);
        let touched = Action::SetAttributes { base: 3, attributes: CHANGED };
        assert_eq!(sent(|c| c.set_attributes(id(1), CHANGED).unwrap()), [(COPY, touched)]);
    }
}

/// Then it is a file like any other: it keeps what the user did with it.
#[test]
fn a_conflict_copy_that_was_seen_is_left_alone() {
    let renamed = (COPY, Action::Move { base: 3, parent: ROOT, name: "mine".into() });
    for learns in BOTH {
        let sent = |user| sent_after_a_conflict(learns, theirs(), conflict_copy(), true, user);
        assert_eq!(sent(|c| c.remove(id(1)).unwrap()), []);
        let touched = sent(|c| {
            c.rename(COPY, ROOT, "mine").unwrap();
            c.set_attributes(id(1), CHANGED).unwrap();
        });
        assert_eq!(touched, std::slice::from_ref(&renamed));
        let saved = sent(|c| {
            c.rename(COPY, ROOT, "mine").unwrap();
            save(c, b"later");
        });
        let later = Some(Content::of(b"later"));
        let is_new = |a: &Action| matches!(a, Action::Create { content, .. } if *content == later);
        assert!(saved.len() == 2 && saved.contains(&renamed) && saved.iter().any(|(_, a)| is_new(a)), "{saved:?}");
    }
}

/// The later versions aren't on the disk yet when the answer comes.
#[test]
fn a_conflict_copy_keeps_the_newest_intact_version() {
    let mut found = BTreeSet::new();
    for seed in 0..50 {
        let mut client = after_a_conflict(Learns::FromTheAnswer, theirs(), conflict_copy(), false, |c| {
            save(c, b"later");
            save(c, b"newest");
        });
        client.disk.sync_db().unwrap(); // But not the content.
        client.disk.crash(Crash::Power, &mut Rng::new(seed));
        let intact = |bytes: &&[u8]| client.disk.peek(Content::of(bytes)).is_some_and(|b| b == *bytes);
        let expected = [b"newest".as_slice(), b"later"].into_iter().find(intact).unwrap_or(b"ours");
        client.restart().unwrap();
        assert_eq!(client.get(COPY).unwrap().content, Some(Content::of(expected)));
        found.insert(expected);
    }
    assert_eq!(found.len(), 3, "not every case was tried");
}

/// Nobody has changed the file since, so an equal conflict copy is an older one.
#[test]
fn without_a_conflict_a_version_is_sent_again() {
    let sent = sent_after_a_conflict(Learns::FromTheList, file_1(), conflict_copy(), false, |_| {});
    assert!(matches!(sent[..], [(_, Action::SetContent { base: 1, .. })]), "{sent:?}");
}

/// Otherwise our version would never arrive.
#[test]
fn other_conflict_copies_do_not_count_as_ours() {
    let by_others = Node { name: "File 1 (conflict, device 3)".into(), ..conflict_copy() };
    let other_content = Node { content: Some(Content::of(b"other")), ..conflict_copy() };
    let older = Node { content_version: 1, place_version: 1, ..conflict_copy() };
    for copy in [by_others, other_content, older] {
        let sent = sent_after_a_conflict(Learns::FromTheList, theirs(), copy, false, |_| {});
        assert!(matches!(sent[..], [(_, Action::SetContent { base: 1, .. })]), "{sent:?}");
    }
}

/// Deleting a file also takes back where the user had moved it. The folder may be
/// gone as well, and then the server refused the new file.
#[test]
fn a_separate_version_is_where_the_file_was() {
    let (mut client, _) = Client::start(SimDisk::default(), 1, Limits::default()).unwrap();
    client.handle(feed(0, 1, vec![file_1()])).unwrap();
    let programs = [client.open(id(1)).unwrap(), client.open(id(1)).unwrap()];
    client.server_restored(&[]).unwrap();
    client.handle(feed(0, 1, vec![file_1()])).unwrap();
    client.finish_recovery(&BTreeMap::new()).unwrap();

    let folder = client.create_folder(ROOT, "folder", Attributes::default()).unwrap();
    client.rename(id(1), folder, "moved").unwrap();
    client.remove(id(1)).unwrap();
    client.remove(folder).unwrap();
    let [first, second] = programs;
    assert_eq!(client.close(first, b"first".into(), CHANGED), Ok(id(1)));
    let other = client.close(second, b"second".into(), CHANGED).unwrap();
    let place = |id| client.get(id).map(|v| (v.parent, v.name));
    assert_ne!(other, id(1), "replaced a version that it hasn't seen");
    assert_eq!(place(id(1)), Some((ROOT, "File 1".into())));
    assert_eq!(place(other), place(id(1)));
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
    client.handle(Response::Missing { content: early, offsets: Vec::new(), compared: 0 }).unwrap();
    assert_eq!(sent(&mut client), Some(change.clone()));
    let node = Node { id: file, name: "file".into(), content: Some(early), ..node(1, ROOT, Kind::File, 1, false) };
    client.handle(Response::Results(vec![(change.id, Outcome::Done(node))])).unwrap();

    assert_eq!(sent(&mut client), None, "the later one waits until the file is closed");
    client.set_held(BTreeSet::new());
    client.poll().unwrap();
    client.handle(Response::Missing { content: Content::of(b"later"), offsets: Vec::new(), compared: 0 }).unwrap();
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

/// Other changes wait until everything from one `poll` is sent. Whatever has to
/// wait for the next one isn't asked for again, which would only take time.
#[test]
fn only_a_limited_amount_is_uploaded_at_once() {
    let (mut client, _) = Client::start(SimDisk::default(), 1, Limits::default()).unwrap();
    client.handle(feed(0, 0, Vec::new())).unwrap();
    for name in ["a", "b", "c"] {
        client.create_file(ROOT, name, name.repeat(100).into(), Attributes::default()).unwrap();
    }
    client.set_upload_limit(150);
    let mut uploads = || {
        let requests = client.poll().unwrap();
        let mut found = Vec::new();
        for request in requests {
            match request {
                Request::Offer { content } => {
                    found.push("asks");
                    client.handle(Response::Missing { content, offsets: vec![0], compared: 0 }).unwrap();
                }
                Request::Part { bytes, .. } => {
                    assert_eq!(bytes.len(), 100);
                    found.push("sends");
                }
                _ => {}
            }
        }
        found
    };
    assert_eq!(uploads(), ["asks"; 3]);
    assert_eq!(uploads(), ["sends", "asks", "sends", "asks"]);
}

/// Asking after every round would cost a round trip each time.
#[test]
fn the_server_is_asked_again_only_after_all_missing_parts() {
    let limits = Limits { part_size: 5, ..Limits::default() };
    let (mut client, _) = Client::start(SimDisk::default(), 1, limits).unwrap();
    client.handle(feed(0, 0, Vec::new())).unwrap();
    let bytes = b"aaaaabbbbbcccccddddd";
    let content = Content::of(bytes);
    client.create_file(ROOT, "file", bytes.to_vec(), Attributes::default()).unwrap();
    client.set_upload_limit(10);
    let offer = Request::Offer { content };
    let part = |offset: u64| Request::Part { content, offset, bytes: bytes[offset as usize..][..5].into() };
    let missing = |offsets| Response::Missing { content, offsets, compared: 0 };
    assert_eq!(about_content(&mut client), std::slice::from_ref(&offer));
    client.handle(missing(vec![0, 5, 10, 15])).unwrap();
    assert_eq!(about_content(&mut client), [part(0), part(5)]);
    client.set_upload_limit(0);
    assert_eq!(about_content(&mut client), []);
    client.set_upload_limit(10);
    assert_eq!(about_content(&mut client), [part(10), part(15), offer.clone()]);
    // Until there is an answer, also if it gets lost.
    assert_eq!(about_content(&mut client), std::slice::from_ref(&offer));
    // This one was lost on its way.
    client.handle(missing(vec![5])).unwrap();
    assert_eq!(about_content(&mut client), [part(5), offer]);
    client.handle(missing(Vec::new())).unwrap();
    assert!(sent(&mut client).is_some());
}

/// The messages about content that are sent next.
fn about_content(client: &mut Client<SimDisk<ClientTables>>) -> Vec<Request> {
    let requests = client.poll().unwrap().into_iter();
    requests.filter(|r| !matches!(r, Request::Feed { .. } | Request::Commit { .. })).collect()
}

#[test]
fn only_changed_parts_are_sent() {
    let limits = Limits { part_size: 5, compare_per_poll: 2, ..Limits::default() };
    let (mut client, _) = Client::start(SimDisk::default(), 1, limits).unwrap();
    client.handle(feed(0, 1, vec![file_1()])).unwrap();
    let new = b"aaaaabbbbbccccc";
    save(&mut client, new);
    let content = Content::of(new);
    let offer = Request::Offer { content };
    assert_eq!(about_content(&mut client), std::slice::from_ref(&offer));
    assert_eq!(client.to_compare(), []);
    let missing = |offsets, compared| Response::Missing { content, offsets, compared };

    client.handle(missing(vec![0, 5, 10], 0)).unwrap();
    assert_eq!(client.to_compare(), [(content, 0..2)]);
    assert_eq!(about_content(&mut client), [], "sent before it was compared");
    let hashes = vec![[1; 32], [2; 32]];
    client.compare(content, Some(hashes.clone()));
    assert_eq!(client.to_compare(), [], "asks for them twice");
    let compare = Request::Compare { content, node: id(1), first: 0, hashes };
    client.set_upload_limit(0);
    assert_eq!(about_content(&mut client), [], "it has to wait for its turn");
    client.set_upload_limit(64);
    assert_eq!(about_content(&mut client), [compare, offer.clone()]);

    client.handle(missing(vec![5, 10], 2)).unwrap();
    assert_eq!(client.to_compare(), [(content, 2..3)]);
    client.compare(content, Some(vec![[3; 32]]));
    about_content(&mut client);
    client.handle(missing(vec![5], 3)).unwrap();
    assert_eq!(client.to_compare(), []);
    let part = Request::Part { content, offset: 5, bytes: b"bbbbb".into() };
    assert_eq!(about_content(&mut client), [part, offer.clone()]);

    // After it has lost everything, the server takes the parts without hashes.
    client.handle(missing(vec![0, 5, 10], 0)).unwrap();
    client.compare(content, None);
    assert_eq!(about_content(&mut client).len(), 4, "three parts and an offer");
    client.handle(missing(Vec::new(), 0)).unwrap();
    assert_eq!(client.to_compare(), [], "nothing is missing");
    assert!(sent(&mut client).is_some());
}

#[test]
fn small_and_new_files_are_not_compared() {
    let limits = Limits { part_size: 5, ..Limits::default() };
    let (mut client, _) = Client::start(SimDisk::default(), 1, limits).unwrap();
    client.handle(feed(0, 1, vec![file_1()])).unwrap();
    save(&mut client, b"small");
    client.create_file(ROOT, "new", b"new and long".to_vec(), Attributes::default()).unwrap();
    for request in about_content(&mut client) {
        let Request::Offer { content } = request else { panic!("unexpected {request:?}") };
        client.handle(Response::Missing { content, offsets: vec![0], compared: 0 }).unwrap();
    }
    assert_eq!(client.to_compare(), []);
    assert_eq!(about_content(&mut client).len(), 4);
}

/// Reading all of them at once would hold up everything else.
#[test]
fn many_changed_files_are_compared_one_after_the_other() {
    let limits = Limits { part_size: 5, compare_per_poll: 3, ..Limits::default() };
    let (mut client, _) = Client::start(SimDisk::default(), 1, limits).unwrap();
    client.handle(feed(0, 4, (1..5).map(|n| node(n, ROOT, Kind::File, 1, false)).collect())).unwrap();
    for n in 1..5 {
        let program = client.open(id(n)).unwrap();
        client.close(program, format!("1234567 {n}").into_bytes(), CHANGED).unwrap();
    }
    let mut parts = 0;
    for _ in 0..4 {
        for (content, range) in client.to_compare() {
            assert!(!range.is_empty() && range.end <= 2, "{range:?}");
            parts += range.end - range.start;
            client.compare(content, Some(vec![[0; 32]; (range.end - range.start) as usize]));
        }
        for request in about_content(&mut client) {
            if let Request::Offer { content } = request {
                client.handle(Response::Missing { content, offsets: vec![0, 5], compared: 0 }).unwrap();
            }
        }
        let next: u64 = client.to_compare().iter().map(|(_, range)| range.end - range.start).sum();
        assert_eq!(next, 3);
    }
    assert_eq!(parts, 9);
}

/// After a failure the client starts again while the answer is still coming.
#[test]
fn late_answers_do_not_complete_a_folder() {
    let (mut client, _) = Client::start(SimDisk::default(), 1, Limits::default()).unwrap();
    let after = "File 7".to_owned();
    client.handle(Response::Folder { folder: ROOT, after, complete: true, nodes: Vec::new() }).unwrap();
    assert!(client.children(ROOT).is_err(), "only the end of the folder was received");
}

fn first_change(client: &mut Client<SimDisk<ClientTables>>, bytes: &[u8]) -> Change {
    client.poll().unwrap(); // Offers the content.
    client.handle(Response::Missing { content: Content::of(bytes), offsets: Vec::new(), compared: 0 }).unwrap();
    sent(client).expect("the change is sent")
}

/// A new file that is on its way, and its content.
fn new_file() -> (Client<SimDisk<ClientTables>>, Change, Node) {
    let (mut client, _) = Client::start(SimDisk::default(), 1, Limits::default()).unwrap();
    client.handle(feed(0, 1, vec![file_1()])).unwrap();
    let file = client.create_file(ROOT, "file", b"ours".to_vec(), Attributes::default()).unwrap();
    let change = first_change(&mut client, b"ours");
    let (name, content) = ("file".into(), Some(Content::of(b"ours")));
    let node = Node { id: file, name, content, content_version: 2, ..node(0, ROOT, Kind::File, 2, false) };
    (client, change, node)
}

fn folder(node: Node) -> Node {
    Node { kind: Kind::Folder, content: None, ..node }
}

/// A server that somebody has taken over could otherwise make the client delete
/// the only copy, or turn files into each other, which looks for the last one
/// forever.
#[test]
fn answers_that_do_not_fit_are_ignored() {
    let (_, _, ours) = new_file();
    let other = Node { id: id(7), ..ours.clone() };
    let conflict = |original: &Node, copy: &Node| Outcome::Conflict { original: original.clone(), copy: copy.clone() };
    let to_new = [
        Outcome::Done(other.clone()),
        Outcome::Done(folder(ours.clone())),
        Outcome::Merged(ours.clone()),
        Outcome::Merged(folder(other.clone())),
        conflict(&ours, &other),
    ];
    for outcome in to_new {
        let (mut client, change, _) = new_file();
        client.handle(Response::Results(vec![(change.id, outcome.clone())])).unwrap();
        assert_eq!(client.unconfirmed().collect::<Vec<_>>(), [Content::of(b"ours")], "{outcome:?}");
        assert_eq!(client.resolve(ours.id), ours.id);
    }
    // The server has it already, so it can't have become part of another one.
    let (mut client, change, _) = new_file();
    client.handle(feed(1, 2, vec![ours.clone()])).unwrap();
    client.handle(Response::Results(vec![(change.id, Outcome::Merged(other.clone()))])).unwrap();
    assert_eq!(client.unconfirmed().count(), 1);

    let to_edited = [
        Outcome::Done(other.clone()),
        Outcome::Done(folder(theirs())),
        Outcome::Merged(other.clone()),
        conflict(&other, &conflict_copy()),
        conflict(&folder(theirs()), &conflict_copy()),
        conflict(&theirs(), &theirs()),
        conflict(&theirs(), &folder(conflict_copy())),
    ];
    for outcome in to_edited {
        let (mut client, _) = Client::start(SimDisk::default(), 1, Limits::default()).unwrap();
        client.handle(feed(0, 1, vec![file_1()])).unwrap();
        save(&mut client, b"ours");
        let change = first_change(&mut client, b"ours");
        client.handle(Response::Results(vec![(change.id, outcome.clone())])).unwrap();
        assert_eq!(client.unconfirmed().collect::<Vec<_>>(), [Content::of(b"ours")], "{outcome:?}");
    }
}

/// Otherwise its content would be forgotten.
#[test]
fn a_file_never_becomes_a_folder() {
    let (mut client, _, ours) = new_file();
    client.handle(feed(1, 3, vec![folder(theirs()), folder(ours.clone())])).unwrap();
    assert_eq!(client.get(id(1)).unwrap().kind, Kind::File);
    let list = |client: &Client<SimDisk<ClientTables>>, id| client.disk.lists().synced(id);
    assert_eq!(list(&client, id(1)), Some(file_1()));
    assert_eq!(list(&client, ours.id), None, "ours is a file");
}

/// The server can't know what was never sent. The next new file would get the
/// same number.
#[test]
fn nobody_else_uses_the_next_numbers_of_this_device() {
    for restored in [false, true] {
        let (mut client, _, ours) = new_file();
        let next = NodeId { number: ours.id.number + 1, ..ours.id };
        let since = u64::from(!restored);
        if restored {
            client.server_restored(&[]).unwrap();
        }
        client.handle(feed(since, 3, vec![file_1(), Node { id: next, ..ours.clone() }, ours.clone()])).unwrap();
        client.finish_recovery(&BTreeMap::new()).unwrap();
        assert!(client.get(next).is_none());
        assert_eq!(client.disk.lists().synced(ours.id), Some(ours), "but those before");
    }
}

/// The restored server has a folder with the ID of a new file.
#[test]
fn a_new_file_gives_way_to_a_folder_on_a_restored_server() {
    for was_sent in [false, true] {
        let (mut client, _, ours) = new_file();
        let file = if was_sent {
            ours.id
        } else {
            client.create_file(ROOT, "other", b"ours".to_vec(), Attributes::default()).unwrap()
        };
        client.server_restored(&[]).unwrap();
        client.handle(feed(0, 3, vec![file_1(), Node { id: file, ..folder(ours) }])).unwrap();
        let Recovered::Done(ids) = client.finish_recovery(&BTreeMap::new()).unwrap() else { panic!("all is here") };
        let new = ids.get(&file).expect("it has another ID now");
        assert_eq!(client.get(*new).unwrap().content, Some(Content::of(b"ours")));
        assert_eq!(client.get(file).unwrap().kind, Kind::Folder);
    }
}

/// An ID that means a file here and a folder on the restored server.
#[test]
fn a_file_is_brought_back_beside_a_folder_with_its_id() {
    let (mut client, _) = Client::start(SimDisk::default(), 1, Limits::default()).unwrap();
    client.handle(feed(0, 1, vec![file_1()])).unwrap();
    client.server_restored(&[]).unwrap();
    client.handle(feed(0, 1, vec![folder(file_1())])).unwrap();
    let needed = client.finish_recovery(&BTreeMap::new()).unwrap();
    assert_eq!(needed, Recovered::Needs(vec![file_1().content.unwrap()]), "the file isn't the folder");
}

/// The same for an answer that turns a new file into a folder known already. A
/// fuzzer has found this one.
#[test]
fn a_new_file_never_becomes_part_of_a_folder() {
    let known = folder(Node { id: id(7), ..conflict_copy() });
    let as_file = Node { id: id(7), ..conflict_copy() };
    for has_changed in [false, true] {
        let (mut client, change, _) = new_file();
        client.handle(feed(1, 3, vec![known.clone()])).unwrap();
        if has_changed {
            client.set_attributes(id(7), CHANGED).unwrap();
        }
        client.handle(Response::Results(vec![(change.id, Outcome::Merged(as_file.clone()))])).unwrap();
        assert_eq!(client.unconfirmed().count(), 1);

        let (mut client, _) = Client::start(SimDisk::default(), 1, Limits::default()).unwrap();
        client.handle(feed(0, 3, vec![file_1(), known.clone()])).unwrap();
        save(&mut client, b"ours");
        let change = first_change(&mut client, b"ours");
        let outcome = Outcome::Conflict { original: theirs(), copy: as_file.clone() };
        client.handle(Response::Results(vec![(change.id, outcome)])).unwrap();
        assert_eq!(client.unconfirmed().count(), 1);
    }
}

/// After a restore, the server may give an ID a second time. Which files then
/// still are the same one, and keep their ID?
#[test]
fn the_same_place_or_content_means_the_same_file_after_a_restore() {
    let moved = |n: Node| Node { name: "moved".into(), ..n };
    let other = |n: Node| Node { content: Some(Content::of(b"theirs")), ..n };
    let (ours, copy) = (file_1(), Node { id: COPY, ..file_1() });
    let cases = [
        (&ours, ours.clone(), true),
        (&ours, moved(ours.clone()), true),
        (&ours, other(ours.clone()), true),
        (&ours, other(moved(ours.clone())), false),
        // The server chooses the IDs of conflict copies, so they say nothing.
        (&copy, moved(copy.clone()), false),
        (&copy, other(copy.clone()), false),
    ];
    for (known, now, same) in cases {
        let (mut client, _) = Client::start(SimDisk::default(), 1, Limits::default()).unwrap();
        client.handle(feed(0, 1, vec![known.clone()])).unwrap();
        let content = known.content.unwrap();
        client.disk.cache.insert(content, 1u32.to_le_bytes().to_vec());
        assert!(client.disk.restore(content));
        client.server_restored(&[]).unwrap();
        client.handle(feed(0, 1, vec![now.clone()])).unwrap();
        let Recovered::Done(ids) = client.finish_recovery(&BTreeMap::from([(content, true)])).unwrap() else {
            panic!("everything is here")
        };
        assert_eq!(!ids.contains_key(&known.id), same, "{now:?}");
    }
}

/// An answer that was overtaken by others.
#[test]
fn only_later_changes_are_news() {
    let (mut client, _) = Client::start(SimDisk::default(), 1, Limits::default()).unwrap();
    client.handle(feed(0, 2, vec![Node { seq: 2, ..file_1() }])).unwrap();
    for (seq, is_news) in [(1, false), (2, false), (3, true)] {
        let node = Node { name: "moved".into(), seq, ..file_1() };
        client.handle(Response::Name { folder: ROOT, name: "moved".into(), nodes: vec![node] }).unwrap();
        assert_eq!(client.get(id(1)).unwrap().name == "moved", is_news, "{seq}");
    }
}

//! The server is restored from a backup, again and again, at any moment. Clients
//! must notice, bring back what the backup lacks, and overwrite nothing newer.
//!
//! `SEEDS=100000` runs more sequences, `SEED=42` repeats one and prints it.

use fileserver_core::client::{Client, Error, Handle, Recovered, Unknown, View};
use fileserver_core::disk::{ClientLists, Database};
use fileserver_core::protocol::*;
use fileserver_core::server::{Limits, Server};
use fileserver_simulator::{ClientTables, Crash, Rng, ServerTables, SimDisk, client_limits};
use std::collections::{BTreeMap, BTreeSet};
use std::panic::catch_unwind;

const PART: u64 = 5;
const SERVER: Limits = Limits { part_size: PART, feed_nodes: 3 };

type Device = Client<SimDisk<ClientTables>>;
type Tree = BTreeMap<String, (Option<Content>, Attributes)>;

#[derive(Default, Debug)]
struct Stats {
    restores: u32,
    noticed: u32,
    interrupted: u32,
    recovered: u32,
    conflicts: u32,
    missing: usize,
}

struct World {
    rng: Rng,
    server: Server<SimDisk<ServerTables>>,
    backup: SimDisk<ServerTables>,
    clients: Vec<Device>,
    texts: u32,
    runs: u32,
    /// Saved content that no user has replaced or deleted.
    wanted: BTreeSet<Content>,
    /// Saved on each device, but a power cut could still undo it.
    recent: Vec<Vec<Content>>,
    /// Files that programs have open.
    open: Vec<Vec<(Handle, Option<Content>)>>,
    /// With one device, everything must be as the user left it.
    exact: bool,
    /// The last change in the oldest backup since the only device was in sync.
    restored: Seq,
    /// The same, but only for restores it hasn't noticed yet.
    unnoticed: Seq,
    /// Caches may lose content.
    evict: bool,
    lossy: bool,
    log: bool,
    stats: Stats,
}

fn lines(items: impl IntoIterator<Item = impl std::fmt::Debug>) -> String {
    items.into_iter().fold(String::new(), |lines, i| lines + &format!("\n     {i:?}"))
}

fn walk(client: &Device) -> Vec<(String, View)> {
    let mut all = Vec::new();
    let mut folders = vec![(String::new(), ROOT)];
    while let Some((path, folder)) = folders.pop() {
        for view in client.known_children(folder) {
            let path = format!("{path}/{}", view.name);
            if view.kind == Kind::Folder {
                folders.push((path.clone(), view.id));
            }
            all.push((path, view));
        }
    }
    all
}

fn tree(client: &Device) -> Tree {
    let mut tree = Tree::new();
    for (path, v) in walk(client) {
        assert!(tree.insert(path.clone(), (v.content, v.attributes)).is_none(), "two entries named {path}");
    }
    tree
}

impl World {
    fn new(seed: u64, clients: u32, log: bool) -> Self {
        let server = Server::start(SimDisk::default(), SERVER, [0; 16]).unwrap();
        Self {
            rng: Rng::new(seed),
            backup: server.disk.clone(),
            server,
            clients: (1..=clients)
                .map(|d| Client::start(SimDisk::default(), d, client_limits(seed)).unwrap().0)
                .collect(),
            texts: 0,
            runs: 0,
            wanted: BTreeSet::new(),
            recent: vec![Vec::new(); clients as usize],
            open: (0..clients).map(|_| Vec::new()).collect(),
            exact: clients == 1,
            restored: Seq::MAX,
            unnoticed: Seq::MAX,
            evict: clients > 1 && seed.is_multiple_of(4),
            lossy: true,
            log,
            stats: Stats::default(),
        }
    }

    fn log(&self, text: impl FnOnce() -> String) {
        if self.log {
            println!("{}", text());
        }
    }

    fn start_server(&mut self, disk: SimDisk<ServerTables>) {
        self.runs += 1;
        let mut id = [0; 16];
        id[..4].copy_from_slice(&self.runs.to_le_bytes());
        self.server = Server::start(disk, SERVER, id).unwrap();
    }

    fn back_up(&mut self) {
        self.backup = self.server.disk.clone();
    }

    fn restore(&mut self) {
        self.stats.restores += 1;
        self.start_server(self.backup.clone());
    }

    fn text(&mut self) -> Vec<u8> {
        self.texts += 1;
        format!("{}:{}", self.texts, "x".repeat(self.rng.below(9))).into_bytes()
    }

    /// Something a user does.
    fn work(&mut self, i: usize) {
        let name = ["a", "b", "c", "d.txt"][self.rng.below(4)];
        let attributes = Attributes { modified: self.rng.below(1000) as i64, executable: false };
        let all = walk(&self.clients[i]);
        let any = self.rng.pick(&all).cloned();
        let folders: Vec<NodeId> =
            all.iter().filter(|(_, v)| v.kind == Kind::Folder).map(|(_, v)| v.id).chain([ROOT]).collect();
        let folder = *self.rng.pick(&folders).unwrap();
        let text = self.text();
        let content = Content::of(&text);
        let kind = self.rng.below(15);
        let last = self.open[i].len();
        let open = (last > 0).then(|| self.rng.below(last));
        let client = &mut self.clients[i];
        let target = client.lookup(folder, name);
        let mut saved = None;
        let mut replaced = None;
        let what;
        let result = match (kind, target, any) {
            (_, Err(e), _) => {
                what = "nothing".into();
                Err(e)
            }
            (0..2, Ok(_), _) => {
                what = format!("create folder {name}");
                client.create_folder(folder, name, attributes).map(|_| ())
            }
            (12, Ok(_), Some((path, v))) if v.kind == Kind::File => {
                self.open[i].push((client.open(v.id).unwrap(), v.content));
                self.log(|| format!("{}: open {path}", i + 1));
                return;
            }
            (13..15, Ok(_), _) if open.is_some() => {
                let (handle, seen) = self.open[i].swap_remove(open.unwrap());
                // On the same device, the last program wins.
                let node = client.resolve(handle.node());
                // Saving over a version it hasn't seen leads to a conflict copy.
                self.exact &= client.get(node).is_some_and(|v| v.content == seen);
                let pending = client.state().records.get(&node).and_then(|r| r.content);
                pending.iter().for_each(|c| {
                    self.wanted.remove(c);
                });
                what = format!("close a file that was {seen:?}, now {content:?}");
                (saved, replaced) = (Some(content), seen);
                client.close(handle, text, attributes).map(|_| ())
            }
            (2..7, Ok(None), _) => {
                what = format!("create {name} {content:?}");
                saved = Some(content);
                client.create_file(folder, name, text, attributes).map(|_| ())
            }
            (2..7, Ok(Some(v)), _) if v.kind == Kind::File => {
                what = format!("change {name} from {:?} to {content:?}", v.content);
                (saved, replaced) = (Some(content), v.content);
                let handle = client.open(v.id).unwrap();
                client.close(handle, text, attributes).map(|_| ())
            }
            (7..9, Ok(target), Some((path, v))) => {
                what = format!("move {path} to {name}");
                replaced = target.filter(|t| t.id != v.id).and_then(|t| t.content);
                client.rename(v.id, folder, name)
            }
            (9, Ok(_), Some((path, v))) => {
                what = format!("delete {path}");
                replaced = v.content;
                client.remove(v.id)
            }
            (10, Ok(_), Some((path, v))) => {
                what = format!("touch {path}");
                client.set_attributes(v.id, attributes)
            }
            _ => return,
        };
        self.log(|| format!("{}: {what} {result:?}", i + 1));
        match result {
            Ok(()) => {
                self.wanted.extend(saved);
                self.recent[i].extend(saved);
                replaced.iter().for_each(|c| {
                    self.wanted.remove(c);
                });
            }
            Err(Error::Stopped) => panic!("nothing fails here"),
            Err(_) => {}
        }
    }

    fn exchange(&mut self, i: usize, requests: Vec<Request>) {
        self.log(|| format!("{}: {requests:?}", i + 1));
        let client = &mut self.clients[i];
        let envelope = Envelope {
            installation: [i as u8; 16],
            server: None,
            reached: client.reached(),
            next_change: client.state().next_change,
            requests,
        };
        if self.lossy && self.rng.percent(5) {
            return; // Lost on its way.
        }
        let reply = self.server.exchange([0; 16], true, i as u32 + 1, envelope).unwrap();
        if self.lossy && self.rng.percent(10) {
            self.log(|| format!("{}: the answer is lost", i + 1));
            return;
        }
        self.log(|| format!("{}: {reply:?}", i + 1));
        let client = &mut self.clients[i];
        match reply {
            Reply::Halt(Halt::ServerIsOlder(runs)) => {
                self.stats.noticed += 1;
                self.stats.interrupted += u32::from(client.state().recovery.is_some());
                client.server_restored(&runs).unwrap();
                self.restored = self.restored.min(std::mem::replace(&mut self.unnoticed, Seq::MAX));
                // A device that was never connected before the backup can't tell
                // what was deleted afterwards.
                self.exact &= client.state().recovery.as_ref().unwrap().shared >= self.restored;
            }
            Reply::Halt(halt) => panic!("stopped: {halt:?}"),
            Reply::Ok { position, responses, .. } => {
                self.unnoticed = Seq::MAX;
                client.reach(position).unwrap();
                for response in responses {
                    if let Response::Results(results) = &response {
                        let conflicts = results.iter().filter(|r| matches!(r.1, Outcome::Conflict { .. }));
                        self.stats.conflicts += conflicts.count() as u32;
                        let refused = results.iter().find(|r| matches!(r.1, Outcome::Refused(_)));
                        assert_eq!(refused, None);
                    }
                    client.handle(response).unwrap();
                }
            }
        }
    }

    fn sync(&mut self, i: usize) {
        if self.clients[i].can_finish_recovery() {
            self.finish(i);
        } else if self.lossy && self.rng.percent(10) && self.clients[i].state().recovery.is_none() {
            let requests = self.clients[i].ask(&Unknown::Folder(ROOT));
            if !requests.is_empty() {
                self.exchange(i, requests);
            }
        } else {
            let requests = self.clients[i].poll().unwrap();
            self.recent[i].clear();
            self.exchange(i, requests);
        }
    }

    fn finish(&mut self, i: usize) {
        // With others, two may have the same name until the server decides.
        // The same if a program saves a file that was open before.
        self.exact &= self.open[i].is_empty();
        self.restored = Seq::MAX;
        let before = self.exact.then(|| tree(&self.clients[i]));
        self.log(|| {
            format!(
                "{}: differences {}\nrecords {}",
                i + 1,
                lines(self.clients[i].disk.lists().differences()),
                lines(self.clients[i].state().records.values())
            )
        });
        let client = &mut self.clients[i];
        let mut found = BTreeMap::new();
        while let Recovered::Needs(contents) = client.finish_recovery(&found).unwrap() {
            for content in contents {
                assert!(found.insert(content, client.disk.restore(content)).is_none(), "asked twice");
            }
        }
        self.stats.recovered += 1;
        self.stats.missing += client.disk.missing.len();
        assert!(client.state().recovery.is_none());
        self.log(|| format!("{}: recovered {}", i + 1, lines(self.clients[i].state().records.values())));
        if let Some(before) = before {
            let after = tree(&self.clients[i]);
            let changed = |a: &Tree, b: &Tree| {
                a.iter().filter(|e| b.get(e.0) != Some(e.1)).map(|e| format!("{e:?}")).collect::<Vec<_>>()
            };
            assert_eq!(changed(&before, &after), changed(&after, &before), "the user sees something else");
        }
    }

    fn step(&mut self, crashes: bool) {
        let i = self.rng.below(self.clients.len());
        match self.rng.below(100) {
            0..35 => self.work(i),
            35..90 => self.sync(i),
            90..93 => {
                self.log(|| "backup".into());
                self.back_up();
            }
            93..96 => {
                self.log(|| format!("restored to {:?}", self.backup.lists().nodes.len()));
                let last = self.backup.lists().nodes.values().map(|n| n.seq).max().unwrap_or(0);
                self.unnoticed = self.unnoticed.min(last);
                self.restore();
            }
            96..98 => {
                self.log(|| "server starts again".into());
                self.start_server(self.server.disk.clone());
            }
            98 if crashes => {
                let crash = [Crash::Process, Crash::Power][self.rng.below(2)];
                self.log(|| format!("{}: {crash:?}, starts again", i + 1));
                let client = &mut self.clients[i];
                client.disk.crash(crash, &mut self.rng);
                client.restart().unwrap();
                self.open[i].clear();
                if crash == Crash::Power {
                    self.recent[i].drain(..).for_each(|c| {
                        self.wanted.remove(&c);
                    });
                }
            }
            99 if self.evict => {
                let cache = &mut self.clients[i].disk.cache;
                cache.retain(|_, _| self.rng.percent(50));
            }
            _ => {}
        }
    }

    fn settle_one(&mut self, i: usize) {
        while !self.clients[i].state().records.is_empty() {
            self.sync(i);
        }
    }

    fn settle(&mut self) {
        self.lossy = false;
        for _ in 0..3_000 {
            for i in 0..self.clients.len() {
                self.sync(i);
            }
            let seq = self.server.state().seq;
            let done = |c: &Device| {
                let state = c.state();
                state.recovery.is_none() && state.records.is_empty() && state.listed && state.cursor == seq
            };
            if self.clients.iter().all(done) {
                return;
            }
        }
        panic!("changes never finished: {:#?}", self.clients.iter().map(Client::state).collect::<Vec<_>>());
    }

    fn check(&self) {
        let trees: Vec<Tree> = self.clients.iter().map(tree).collect();
        let lists = self.server.disk.lists();
        let live: Vec<&Node> = lists.nodes.values().filter(|n| !n.deleted).collect();
        for tree in &trees {
            assert_eq!(*tree, trees[0], "clients disagree");
            assert_eq!(tree.len(), live.len(), "client and server disagree");
        }
        for (i, client) in self.clients.iter().enumerate() {
            for node in lists.nodes.values() {
                assert_eq!(client.disk.lists().synced(node.id).as_ref(), Some(node), "client {i} has an old list");
            }
        }
        for node in &live {
            assert!(node.parent == ROOT || !lists.nodes[&node.parent].deleted, "{node:?} is in a deleted folder");
        }
        let there: BTreeSet<Content> = live.iter().filter_map(|n| n.content).collect();
        for content in &there {
            assert_eq!(self.server.disk.peek(*content).map(Content::of), Some(*content), "content is missing");
        }
        if !self.evict {
            let lost: Vec<_> = self.wanted.difference(&there).collect();
            assert!(lost.is_empty(), "lost {lost:?}");
        }
    }
}

fn run(seed: u64, clients: u32, log: bool) -> Stats {
    let mut world = World::new(seed, clients, log);
    for _ in 0..world.rng.below(400) {
        world.step(true);
    }
    let expected = world.exact.then(|| tree(&world.clients[0]));
    world.settle();
    world.check();
    if let Some(expected) = expected.filter(|_| world.exact) {
        assert_eq!(tree(&world.clients[0]), expected, "the result isn't what the user did");
    }
    world.stats
}

fn check(name: &str, clients: u32) {
    let number = |name| std::env::var(name).ok().map(|v: String| v.parse::<u64>().expect("a number"));
    if let Some(seed) = number("SEED") {
        println!("{:?}", run(seed, clients, true));
        return;
    }
    let seeds = number("SEEDS").unwrap_or(1_000);
    let mut total = Stats::default();
    let mut failed = Vec::new();
    let from = number("FROM").unwrap_or(0);
    for seed in from..from + seeds {
        match catch_unwind(|| run(seed, clients, false)) {
            Ok(s) => {
                total.restores += s.restores;
                total.noticed += s.noticed;
                total.interrupted += s.interrupted;
                total.recovered += s.recovered;
                total.conflicts += s.conflicts;
            }
            Err(_) => failed.push(seed),
        }
        if failed.len() == 5 {
            break;
        }
    }
    assert!(failed.is_empty(), "{name}: failing seeds {failed:?}");
    println!("{name}: {seeds} runs, {total:?}");
    // With one device, nothing changes on the server while it recovers.
    let interrupted = clients == 1 || total.interrupted > 0;
    assert!(total.noticed > 0 && total.recovered > 0 && interrupted, "too little was tested: {total:?}");
}

#[test]
fn one_client_brings_back_exactly_what_the_user_did() {
    check("one client", 1);
}

#[test]
fn several_clients_bring_back_everything() {
    check("three clients", 3);
}

// Situations that random runs reach too rarely.

const ATTRIBUTES: Attributes = Attributes { modified: 5, executable: false };

impl World {
    fn quiet(clients: u32) -> Self {
        let mut world = Self { exact: false, ..Self::new(1, clients, false) };
        world.settle();
        world
    }

    fn save(&mut self, i: usize, name: &str, text: &str) -> NodeId {
        let client = &mut self.clients[i];
        match client.lookup(ROOT, name).unwrap() {
            Some(v) => {
                let handle = client.open(v.id).unwrap();
                client.close(handle, text.into(), ATTRIBUTES).unwrap()
            }
            None => client.create_file(ROOT, name, text.into(), ATTRIBUTES).unwrap(),
        }
    }

    /// Without sending anything that was changed here.
    fn recover(&mut self, i: usize) {
        self.sync(i);
        assert!(self.clients[i].state().recovery.is_some(), "the restore wasn't noticed");
        while self.clients[i].state().recovery.is_some() {
            self.sync(i);
        }
    }

    fn catch_up(&mut self, i: usize) {
        while self.clients[i].state().cursor < self.server.state().seq {
            self.sync(i);
        }
    }

    /// Everything the server has now.
    fn texts(&mut self) -> Vec<String> {
        self.settle();
        let nodes = self.server.disk.lists().nodes.values().filter(|n| !n.deleted);
        let text = |c| String::from_utf8(self.server.disk.peek(c).unwrap().to_vec()).unwrap();
        let mut texts: Vec<_> = nodes.filter_map(|n| n.content).map(text).collect();
        texts.sort();
        texts
    }
}

/// The server picks the IDs of conflict copies, and after a restore it picks
/// the same ones for other files.
#[test]
fn an_id_that_is_given_out_again_means_another_file() {
    let mut world = World::quiet(2);
    let conflict = |world: &mut World, name: &str| {
        world.save(0, name, "both");
        world.settle();
        world.save(0, name, &format!("{name} one"));
        world.save(1, name, &format!("{name} two"));
        world.settle();
        let nodes = world.server.disk.lists().nodes.values();
        nodes.filter(|n| n.id.device == 0).map(|n| n.id).collect::<Vec<_>>()
    };
    world.back_up();
    let before = conflict(&mut world, "f");
    world.restore();
    assert_eq!(world.texts(), ["f one", "f two"]);
    let after = conflict(&mut world, "g");
    assert_eq!((before.len(), &before), (1, &after));
    for (i, text) in [(0, "changed"), (1, "changed again")] {
        let handle = world.clients[i].open(after[0]).unwrap();
        world.clients[i].close(handle, text.into(), ATTRIBUTES).unwrap();
        assert_eq!(world.texts(), [text, "f one", "f two", "g one"]);
    }
}

/// The same, before a device knows about the restore.
#[test]
fn conflict_copies_from_before_a_restore_keep_their_names() {
    let mut world = World::quiet(3);
    let conflict = |world: &mut World, name: &str, one: usize, two: usize| {
        world.save(one, name, "both");
        world.settle_one(one);
        world.catch_up(two);
        world.save(one, name, &format!("{name} one"));
        world.save(two, name, &format!("{name} two"));
        world.settle_one(one);
        world.settle_one(two);
    };
    world.back_up();
    conflict(&mut world, "f", 0, 1);
    world.settle();
    world.restore();
    world.recover(0);
    world.recover(2);
    conflict(&mut world, "g", 0, 2);
    assert_eq!(world.texts(), ["f one", "f two", "g one", "g two"]);
    for (path, view) in walk(&world.clients[0]) {
        let text = world.server.disk.peek(view.content.unwrap()).unwrap();
        assert_eq!(path.as_bytes()[1], text[0], "{path} has another file's content");
    }
}

/// A restored server doesn't know a device that was added after the backup, and
/// gives its number to another one. The first one gets a new number and keeps
/// its data folder.
#[test]
fn a_device_number_that_is_given_out_again_means_another_device() {
    let mut world = World::quiet(2);
    let known = world.server.disk.clone();
    let add = |world: &mut World, disk, number| {
        world.clients.push(Client::start(disk, number, client_limits(0)).unwrap().0);
        world.recent.push(Vec::new());
        world.open.push(Vec::new());
    };
    add(&mut world, SimDisk::default(), 3);
    world.settle();
    world.save(2, "file", "file");
    let folder = world.clients[2].create_folder(ROOT, "folder", ATTRIBUTES).unwrap();
    world.clients[2].create_file(folder, "inside", b"inside".to_vec(), ATTRIBUTES).unwrap();
    world.settle();
    world.save(2, "pending", "pending");
    world.backup = known;
    world.restore();

    let old = world.clients.pop().unwrap();
    add(&mut world, SimDisk::default(), 3);
    world.recover(0);
    world.sync(2);
    world.catch_up(2);
    world.clients[2].create_folder(ROOT, "another folder", ATTRIBUTES).unwrap();
    for name in ["other", "one more", "the last"] {
        world.save(2, name, name);
    }
    world.settle_one(2);
    add(&mut world, old.disk, 4);
    assert_eq!(world.texts(), ["file", "inside", "one more", "other", "pending", "the last"]);
    for (path, view) in walk(&world.clients[0]) {
        let name = path.rsplit('/').next().unwrap();
        assert!(view.content.is_none_or(|c| c == Content::of(name.as_bytes())), "{path} has another file's content");
    }
}

/// Each folder is moved into the other one on another device. The server decides
/// which move counts, unless it has lost both.
#[test]
fn folders_inside_each_other_come_back() {
    let mut world = World::quiet(2);
    world.back_up();
    let a = world.clients[0].create_folder(ROOT, "a", ATTRIBUTES).unwrap();
    let b = world.clients[0].create_folder(ROOT, "b", ATTRIBUTES).unwrap();
    world.settle();
    let new = world.clients[0].create_folder(b, "new", ATTRIBUTES).unwrap();
    world.clients[0].create_file(new, "file", b"file".to_vec(), ATTRIBUTES).unwrap();
    world.clients[0].rename(a, new, "a").unwrap();
    world.clients[1].rename(b, a, "b").unwrap();
    world.settle_one(1);
    // Only hears about it, and sends nothing yet.
    let since = world.clients[0].state().cursor;
    world.exchange(0, vec![Request::Feed { since }]);
    world.restore();
    world.recover(0);
    world.settle_one(0);
    assert_eq!(world.texts(), ["file"]);
}

/// Every device that has it brings it back.
#[test]
fn a_version_is_brought_back_once() {
    let mut world = World::quiet(2);
    world.save(0, "f", "old");
    world.settle();
    world.back_up();
    world.save(0, "f", "lost");
    world.settle();
    let cached = world.clients[0].disk.cache.clone();
    world.clients[1].disk.cache.extend(cached);
    world.restore();
    world.recover(0);
    world.settle_one(0);
    world.save(0, "f", "newer");
    world.settle_one(0);
    assert_eq!(world.texts(), ["newer"]);
}

#[test]
fn newer_versions_stay_even_after_two_restores() {
    let mut world = World::quiet(2);
    world.save(0, "f", "old");
    world.settle();
    world.back_up();
    world.save(0, "f", "lost");
    world.settle();
    world.restore();
    world.recover(1);
    world.save(1, "f", "newer");
    world.settle_one(1);
    world.back_up();
    world.save(1, "g", "after the second backup");
    world.settle_one(1);
    world.recover(0);
    world.restore();
    assert_eq!(world.texts(), ["after the second backup", "lost", "newer"]);
}

/// Without a restore, the server refuses to delete what nobody here has seen.
#[test]
fn a_version_that_nobody_has_seen_is_not_deleted() {
    let mut world = World::quiet(2);
    world.back_up();
    let file = world.save(0, "f", "one");
    world.settle();
    let program = world.clients[1].open(file).unwrap();
    world.save(0, "f", "two");
    world.settle();
    world.clients[1].close(program, b"three".to_vec(), ATTRIBUTES).unwrap();
    world.clients[1].remove(file).unwrap();
    // Only this device can still bring it back.
    let cached = std::mem::take(&mut world.clients[0].disk.cache);
    world.clients[1].disk.cache.extend(cached);
    world.restore();
    assert_eq!(world.texts(), ["two"]);
}

#[test]
fn numbers_of_old_versions_mean_nothing_for_a_new_file() {
    let mut world = World::quiet(1);
    let empty = world.server.disk.clone();
    let file = world.save(0, "f", "one");
    world.settle();
    world.back_up();
    let program = world.clients[0].open(file).unwrap();
    world.save(0, "f", "two");
    world.settle();
    world.restore();
    world.recover(0);
    // Nobody who had it open before may replace what was recovered.
    let new = world.clients[0].close(program, b"three".to_vec(), ATTRIBUTES).unwrap();
    assert_ne!(new, file);
    world.backup = empty;
    world.restore();
    world.recover(0);
    let program = world.clients[0].open(new).unwrap();
    world.clients[0].remove(file).ok();
    let other = world.clients[0].open(new).unwrap();
    world.clients[0].close(other, b"four".to_vec(), ATTRIBUTES).unwrap();
    world.texts();
    world.clients[0].close(program, b"five".to_vec(), ATTRIBUTES).unwrap();
    let texts = world.texts();
    assert!(texts.contains(&"four".into()) && texts.contains(&"five".into()), "{texts:?}");
}

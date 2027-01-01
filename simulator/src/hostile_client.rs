//! A client that sends anything it likes. The server has to stay correct and
//! must not lose anything, and other clients have to be able to go on.

use crate::foreign::{read, transmit};
use crate::{
    ClientTables, Job, PART, Rng, SERVER_LIMITS, ServerTables, SimDisk, ask, client_limits, compare_parts, handle,
    sync, work,
};
use holdall_core::client::Client;
use holdall_core::disk::{Database, ServerLists};
use holdall_core::parts::leaf;
use holdall_core::protocol::{
    Action, Attributes, Change, ChangeId, Content, Kind, NodeId, ROOT, Request, Response, Seq,
};
use holdall_core::server::{Server, Work};
use std::collections::{BTreeMap, BTreeSet};

const HONEST: u32 = 1;
const HOSTILE: u32 = 2;
const NAMES: [&str; 9] = ["a", "b", "c.txt", "", "..", "x/y", "nul\0", "a (conflict, device 2)", "ü"];

type Disk = SimDisk<ServerTables>;

struct World {
    rng: Rng,
    server: Server<Disk>,
    /// Work for the hostile client that isn't finished.
    working: Vec<Work<Job>>,
    honest: Client<SimDisk<ClientTables>>,
    before: ServerTables,
    changes: u64,
}

fn text(n: usize) -> Vec<u8> {
    format!("content {n}").into_bytes()
}

impl World {
    fn id(&mut self) -> NodeId {
        let known: Vec<NodeId> = self.server.disk.lists().nodes.keys().copied().collect();
        if self.rng.percent(50)
            && let Some(id) = self.rng.pick(&known)
        {
            return *id;
        }
        let number = [0, 1, 2, 3, 4, 5, u32::MAX][self.rng.below(7)];
        NodeId { device: [0, HONEST, HOSTILE, HOSTILE, u32::MAX][self.rng.below(5)], number }
    }

    fn base(&mut self, id: NodeId) -> Seq {
        let node = self.server.disk.lists().nodes.get(&id);
        let (content, place) = node.map_or((0, 0), |n| (n.content_version, n.place_version));
        [content, content, place, place, 0, u64::MAX][self.rng.below(6)]
    }

    fn content(&mut self) -> Content {
        let real = Content::of(&text(self.rng.below(6)));
        match self.rng.below(12) {
            0 => Content { size: [0, 1, u64::MAX, 1 << 63][self.rng.below(4)], ..real },
            1 => Content { hash: [0; 32], ..real },
            _ => real,
        }
    }

    fn action(&mut self, id: NodeId) -> Action {
        let attributes = Attributes { modified: [0, i64::MIN, i64::MAX][self.rng.below(3)], executable: true };
        let name = match self.rng.below(12) {
            0 => "x".repeat([255, 256][self.rng.below(2)]),
            1 => "ü".repeat(127),
            _ => NAMES[self.rng.below(NAMES.len())].to_owned(),
        };
        let base = self.base(id);
        match self.rng.below(9) {
            0..3 => {
                let kind = if self.rng.percent(50) { Kind::Folder } else { Kind::File };
                let fits = (kind == Kind::File) != self.rng.percent(5);
                let content = if fits { Some(self.content()) } else { None };
                Action::Create { parent: self.id(), name, kind, content, attributes }
            }
            3 => Action::SetContent { base, content: self.content(), attributes },
            4 => Action::SetAttributes { base, attributes },
            5..7 => Action::Move { base, parent: self.id(), name },
            _ => Action::Delete { base },
        }
    }

    fn change(&mut self) -> Change {
        self.changes += 1;
        let number = if self.rng.percent(90) { self.changes } else { [0, 1, u64::MAX - 1][self.rng.below(3)] };
        let device = if self.rng.percent(90) { HOSTILE } else { [0, HONEST][self.rng.below(2)] };
        let node = self.id();
        Change { id: ChangeId { device, number }, node, action: self.action(node) }
    }

    fn request(&mut self) -> Request {
        match self.rng.below(14) {
            0 => Request::Feed { since: [0, 5, u64::MAX][self.rng.below(3)] },
            1 => Request::Folder { folder: self.id(), after: NAMES[self.rng.below(NAMES.len())].into() },
            2 => Request::Name { folder: self.id(), name: NAMES[self.rng.below(NAMES.len())].into() },
            3 => Request::Offer { content: self.content() },
            4..8 => {
                let bytes = text(self.rng.below(6));
                let content = if self.rng.percent(85) { Content::of(&bytes) } else { self.content() };
                let at = self.rng.below(bytes.len().div_ceil(PART as usize)) * PART as usize;
                let mut part = bytes[at..bytes.len().min(at + PART as usize)].to_vec();
                if self.rng.percent(5) {
                    part.push(1);
                }
                let strange = [1, 7, u64::MAX, u64::MAX - u64::MAX % PART, 1 << 62][self.rng.below(5)];
                let offset = if self.rng.percent(90) { at as u64 } else { strange };
                Request::Part { content, offset, bytes: part }
            }
            8..10 => {
                let bytes = text(self.rng.below(6));
                let content = if self.rng.percent(85) { Content::of(&bytes) } else { self.content() };
                let mut hashes: Vec<_> =
                    (0..).zip(bytes.chunks(PART as usize)).map(|(part, bytes)| leaf(part, bytes)).collect();
                let first = if self.rng.percent(90) { self.rng.below(3) } else { [3, usize::MAX][self.rng.below(2)] };
                hashes.drain(..first.min(hashes.len()));
                hashes.truncate(self.rng.below(4));
                if self.rng.percent(10) {
                    hashes.push([0; 32]);
                }
                Request::Compare { content, node: self.id(), first: first as u64, hashes }
            }
            _ => Request::Commit { changes: (0..=self.rng.below(5)).map(|_| self.change()).collect() },
        }
    }

    fn attack(&mut self) {
        let requests: Vec<Request> = (0..=self.rng.below(4)).map(|_| self.request()).collect();
        for request in requests {
            let Some(request) = transmit(&mut self.rng, &request) else { continue };
            // After its highest number, the server takes it for older than its own
            // answers and refuses it. So it would only lock itself out.
            if matches!(&request, Request::Commit { changes } if changes.iter().any(|c| c.id.number == u64::MAX)) {
                continue;
            }
            let sent = request.clone();
            self.working
                .extend(self.server.begin(true, HOSTILE, &request).expect("a request must not stop the server"));
            if self.rng.percent(70) {
                for begun in self.working.drain(..) {
                    work(&mut self.server, begun).expect("no crash armed");
                }
            }
            let answer = ask(&mut self.server, true, HOSTILE, request).expect("a request must not stop the server");
            // It is also stored. If it couldn't be read, the server wouldn't start.
            let answer = postcard::to_stdvec(&answer.content).expect("plain data");
            assert!(read::<Option<Response>>(&answer).is_some(), "nobody can read the answer");
            if self.rng.percent(70) {
                sync(&mut self.server).expect("no crash armed");
            }
            self.check(&sent);
        }
    }

    /// An ordinary user on another device.
    fn work(&mut self) {
        self.changes += 1;
        let bytes = format!("honest {}", self.changes).into_bytes();
        let name = format!("honest {}", self.rng.below(3));
        let attributes = Attributes::default();
        let _ = match self.honest.lookup(ROOT, &name) {
            Ok(Some(view)) if view.kind == Kind::File => {
                let handle = self.honest.open(view.id).expect("just seen");
                self.honest.close(handle, bytes, attributes).is_ok()
            }
            Ok(None) => self.honest.create_file(ROOT, &name, bytes, attributes).is_ok(),
            _ => false,
        };
    }

    fn sync(&mut self) {
        compare_parts(&mut self.honest, &mut self.rng);
        for request in self.honest.poll().expect("no crash armed") {
            let sent = request.clone();
            if let Some(response) = handle(&mut self.server, true, HONEST, request).expect("no crash armed") {
                self.honest.handle(response).expect("no crash armed");
            }
            self.check(&sent);
        }
    }

    /// What always has to be true, and what may never be lost.
    fn check(&mut self, after: &Request) {
        let now = self.server.disk.lists();
        let state = self.server.state();
        let mut names = BTreeSet::new();
        for n in now.nodes.values() {
            let valid = !["", ".", ".."].contains(&n.name.as_str()) && !n.name.contains(['/', '\0']);
            assert!(valid && n.name.len() <= 255, "invalid name {n:?} after {after:?}");
            assert_eq!(n.kind == Kind::File, n.content.is_some(), "{n:?} after {after:?}");
            assert!(n.seq <= state.seq && n.content_version <= n.seq && n.place_version <= n.seq, "{n:?}");
            if let Some(content) = n.content {
                assert!(now.has_content(content), "{n:?} without content after {after:?}");
                let made = now.history.get(&n.content_version).map(|(n, _)| (n.id, n.content));
                assert_eq!(made, Some((n.id, Some(content))), "{n:?} has no version");
            }
            if n.deleted {
                continue;
            }
            assert!(names.insert((n.parent, n.name.clone())), "two files share a name: {n:?} after {after:?}");
            let (mut at, mut steps) = (n.parent, 0);
            while at != ROOT {
                let above = now.nodes.get(&at).unwrap_or_else(|| panic!("{n:?} has no parent after {after:?}"));
                assert!(above.kind == Kind::Folder && !above.deleted, "{n:?} is out of reach after {after:?}");
                at = above.parent;
                steps += 1;
                assert!(steps <= now.nodes.len(), "{n:?} is in a loop after {after:?}");
            }
        }
        let lost = self.before.history.iter().find(|(seq, old)| now.history.get(seq) != Some(old));
        assert_eq!(lost, None, "an old state was lost after {after:?}");
        assert_eq!(now.at(state.seq), now.nodes, "the history lacks something after {after:?}");
        for (id, old) in &self.before.nodes {
            let new = now.nodes.get(id).unwrap_or_else(|| panic!("{old:?} vanished after {after:?}"));
            assert_eq!((new.kind, new.seq >= old.seq), (old.kind, true), "{old:?} became {new:?} after {after:?}");
            let new_place = (&new.parent, &new.name) != (&old.parent, &old.name) || (old.deleted && !new.deleted);
            assert!(!new_place || new.place_version > old.place_version, "{new:?} moved without a new version");
            // Only a change of this file may replace its content.
            if new.content != old.content {
                assert!(new.content_version > old.content_version, "{new:?} changed without a new version");
                let Request::Commit { changes } = after else { panic!("{old:?} changed after {after:?}") };
                assert!(changes.iter().any(|c| c.node == *id), "{old:?} became {new:?} after {after:?}");
            }
        }
        self.before = now.clone();
    }
}

/// `rng` decides everything.
pub fn hostile_client(mut rng: Rng) {
    let seed = rng.below(3) as u64;
    let server = Server::start(Disk::default(), SERVER_LIMITS, [1; 16]);
    let (honest, _) = Client::start(SimDisk::default(), HONEST, client_limits(seed)).expect("no crash armed");
    let mut world = World {
        working: Vec::new(),
        rng,
        server: server.expect("no crash armed"),
        honest,
        before: ServerTables::default(),
        changes: 0,
    };
    for _ in 0..120 {
        if world.rng.is_used_up() {
            break;
        }
        match world.rng.below(10) {
            0..7 => world.attack(),
            7 => world.work(),
            _ => world.sync(),
        }
    }
    for _ in 0..200 {
        if world.honest.state().records.is_empty() && world.working.is_empty() {
            break;
        }
        world.sync();
    }
    let pending: BTreeMap<_, _> = world.honest.state().records.iter().collect();
    assert!(pending.is_empty(), "the honest client is stuck with {pending:?}");
    let versions: BTreeSet<Content> =
        world.server.disk.lists().history.values().filter_map(|(n, _)| n.content).collect();
    // Nothing is pending any more, so what the user sees has to be there.
    for name in 0..3 {
        if let Ok(Some(view)) = world.honest.lookup(ROOT, &format!("honest {name}")) {
            assert!(view.content.is_none_or(|c| versions.contains(&c)), "{view:?} was lost");
        }
    }
}

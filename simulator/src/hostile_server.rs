//! A server that answers anything it likes, e.g. because somebody has taken it over.
//! It can show wrong lists, but it must not be able to crash the client, make it
//! hang, or take away what was saved on this device and isn't on the server yet.

use crate::foreign::transmit;
use crate::{ClientTables, Rng, SERVER_LIMITS, ServerTables, SimDisk, client_limits, compare_parts, handle};
use holdall_core::client::{Client, Recovered, Unknown};
use holdall_core::disk::ClientDisk;
use holdall_core::protocol::{Attributes, Content, Kind, Node, NodeId, Outcome, Position, ROOT, Refusal, Response};
use holdall_core::server::Server;
use std::collections::{BTreeMap, BTreeSet};

const DEVICE: u32 = 1;
const NAMES: [&str; 8] = ["a", "b", "c", "", "..", "x/y", "nul\0", "a (conflict, device 1)"];

struct World {
    rng: Rng,
    /// Gives most answers before they are changed. So they often fit.
    server: Server<SimDisk<ServerTables>>,
    client: Client<SimDisk<ClientTables>>,
    texts: u64,
    /// What the user has saved here.
    saved: BTreeSet<Content>,
    /// Answers that may arrive again.
    old: Vec<Response>,
}

fn number(rng: &mut Rng, near: u64) -> u64 {
    match rng.below(8) {
        0..3 => near,
        3 => near.wrapping_add(1),
        4 => near.wrapping_sub(1),
        5 => 0,
        6 => rng.below(20) as u64,
        _ => u64::MAX - rng.below(2) as u64,
    }
}

fn content(rng: &mut Rng) -> Content {
    Content { hash: [rng.below(3) as u8; 32], size: number(rng, 7) }
}

impl World {
    fn id(&mut self) -> NodeId {
        let known: Vec<NodeId> = self.client.state().records.keys().copied().collect();
        if self.rng.percent(40)
            && let Some(id) = self.rng.pick(&known)
        {
            return *id;
        }
        NodeId { device: [0, DEVICE, 2][self.rng.below(3)], number: self.rng.below(6) as u32 }
    }

    /// Nothing has to fit together.
    fn spoil_node(&mut self, n: &mut Node) {
        match self.rng.below(12) {
            0 => n.id = self.id(),
            1 => n.parent = self.id(),
            2 => n.parent = n.id,
            3 => n.name = NAMES[self.rng.below(NAMES.len())].into(),
            4 => n.kind = if n.kind == Kind::File { Kind::Folder } else { Kind::File },
            5 => n.content = if n.content.is_some() { None } else { Some(content(&mut self.rng)) },
            6 => n.content = Some(content(&mut self.rng)),
            7 => n.deleted = !n.deleted,
            8 => n.content_version = number(&mut self.rng, n.content_version),
            9 => n.place_version = number(&mut self.rng, n.place_version),
            10 => n.seq = number(&mut self.rng, n.seq),
            _ => n.attributes.modified = i64::MIN,
        }
    }

    fn node(&mut self) -> Node {
        let kind = if self.rng.percent(50) { Kind::File } else { Kind::Folder };
        let seq = self.rng.below(20) as u64;
        let mut node = Node {
            id: self.id(),
            parent: if self.rng.percent(50) { ROOT } else { self.id() },
            name: NAMES[self.rng.below(NAMES.len())].into(),
            kind,
            content: (kind == Kind::File).then(|| content(&mut self.rng)),
            attributes: Attributes::default(),
            deleted: self.rng.percent(20),
            content_version: seq,
            place_version: seq,
            seq,
        };
        if self.rng.percent(20) {
            self.spoil_node(&mut node);
        }
        node
    }

    fn spoil_nodes(&mut self, nodes: &mut Vec<Node>) {
        for _ in 0..=self.rng.below(3) {
            if nodes.is_empty() || self.rng.percent(30) {
                let node = self.node();
                nodes.push(node);
            } else {
                let at = self.rng.below(nodes.len());
                let mut node = nodes[at].clone();
                self.spoil_node(&mut node);
                match self.rng.below(3) {
                    0 => nodes[at] = node,
                    1 => nodes.push(node),
                    _ => drop(nodes.remove(at)),
                }
            }
        }
    }

    fn outcome(&mut self) -> Outcome {
        match self.rng.below(7) {
            0..2 => Outcome::Done(self.node()),
            2 => Outcome::Merged(self.node()),
            3 => Outcome::Conflict { original: self.node(), copy: self.node() },
            4 => Outcome::NeedContent,
            5 => Outcome::Refused(Refusal::UnknownNode),
            _ => Outcome::Refused(Refusal::NoAccess),
        }
    }

    fn spoil(&mut self, response: &mut Response) {
        match response {
            Response::Feed { since, upto, complete, nodes } => match self.rng.below(5) {
                0 => *since = number(&mut self.rng, *since),
                1 => *upto = number(&mut self.rng, *upto),
                2 => *complete = !*complete,
                _ => self.spoil_nodes(nodes),
            },
            Response::Folder { folder, after, complete, nodes } => match self.rng.below(5) {
                0 => *folder = self.id(),
                1 => *after = NAMES[self.rng.below(NAMES.len())].into(),
                2 => *complete = !*complete,
                _ => self.spoil_nodes(nodes),
            },
            Response::Name { folder, name, nodes } => match self.rng.below(4) {
                0 => *folder = self.id(),
                1 => *name = NAMES[self.rng.below(NAMES.len())].into(),
                _ => self.spoil_nodes(nodes),
            },
            Response::Missing { content: of, offsets, compared } => match self.rng.below(4) {
                0 => *of = content(&mut self.rng),
                1 => *compared = number(&mut self.rng, *compared),
                2 => offsets.clear(),
                _ => {
                    let near = offsets.first().copied().unwrap_or(0);
                    offsets.push(number(&mut self.rng, near));
                }
            },
            Response::Denied { content: of } => *of = content(&mut self.rng),
            Response::Results(results) => match results.len() {
                0 => {}
                count => {
                    let at = self.rng.below(count);
                    let (mut id, mut outcome) = results[at].clone();
                    match self.rng.below(5) {
                        0 => id.number = number(&mut self.rng, id.number),
                        1 => outcome = self.outcome(),
                        _ => match &mut outcome {
                            Outcome::Done(n) | Outcome::Merged(n) => self.spoil_node(n),
                            Outcome::Conflict { original, copy } => {
                                let n = if self.rng.percent(50) { original } else { copy };
                                self.spoil_node(n);
                            }
                            Outcome::NeedContent | Outcome::Refused(_) => {}
                        },
                    }
                    if self.rng.percent(70) { results[at] = (id, outcome) } else { results.push((id, outcome)) }
                }
            },
        }
    }

    fn position(&mut self) -> Position {
        let real = self.server.state();
        let (run, run_id) = (real.runs.len() as u64, [1; 16]);
        let mut position = Position { run: run as u32, run_id, seq: real.seq };
        match self.rng.below(12) {
            0 => position.run = number(&mut self.rng, run) as u32,
            1 => position.run_id = [self.rng.below(3) as u8; 16],
            2 => position.seq = number(&mut self.rng, position.seq),
            _ => {}
        }
        position
    }

    fn answer(&mut self, mut response: Response) {
        if self.rng.percent(15) {
            self.old.push(response.clone());
        }
        if self.rng.percent(25) {
            self.spoil(&mut response);
        }
        // Impossible ones don't get through.
        let Some(response) = transmit(&mut self.rng, &response) else { return };
        let position = self.position();
        self.client.reach(position).expect("the server must not stop the client");
        self.client.handle(response).expect("the server must not stop the client");
        self.check();
    }

    /// Something a user does.
    fn work(&mut self) {
        let attributes = Attributes { modified: self.texts as i64, executable: false };
        let all = self.visible();
        let any = self.rng.pick(&all).copied();
        let folder = any.filter(|id| self.client.get(*id).is_some_and(|v| v.kind == Kind::Folder)).unwrap_or(ROOT);
        let name = NAMES[self.rng.below(3)];
        self.texts += 1;
        let text = format!("{} of this device", self.texts).into_bytes();
        self.saved.insert(Content::of(&text));
        // Most of it may fail, e.g. because something isn't there.
        let _ = match (self.rng.below(8), any) {
            (0..3, _) => self.client.create_file(folder, name, text, attributes).is_ok(),
            (3, _) => self.client.create_folder(folder, name, attributes).is_ok(),
            (4, Some(id)) => match self.client.open(id) {
                Ok(file) => self.client.close(file, text, attributes).is_ok(),
                Err(_) => false,
            },
            (5, Some(id)) => self.client.remove(id).is_ok(),
            (6, Some(id)) => self.client.rename(id, folder, name).is_ok(),
            (_, Some(id)) => self.client.set_attributes(id, attributes).is_ok(),
            (_, None) => false,
        };
        self.check();
    }

    fn sync(&mut self) {
        compare_parts(&mut self.client, &mut self.rng);
        let requests = if self.rng.percent(20) {
            let folder = self.id();
            self.client.ask(&Unknown::Folder(folder))
        } else {
            self.client.poll().expect("nothing fails here")
        };
        for request in requests {
            if let Some(response) = handle(&mut self.server, true, DEVICE, request).expect("nothing fails here") {
                self.answer(response);
            }
        }
        self.recover();
    }

    fn recover(&mut self) {
        if !self.client.can_finish_recovery() {
            return;
        }
        let mut found = BTreeMap::new();
        while let Recovered::Needs(contents) = self.client.finish_recovery(&found).expect("nothing fails here") {
            for content in contents {
                let here = self.client.disk.restore(content);
                assert!(found.insert(content, here).is_none(), "asked twice");
            }
        }
        self.check();
    }

    /// Everything that can be reached from the top. Wrong lists may contain loops.
    fn visible(&self) -> Vec<NodeId> {
        let mut all = Vec::new();
        let mut folders = vec![ROOT];
        while let Some(folder) = folders.pop() {
            for view in self.client.known_children(folder) {
                if !all.contains(&view.id) {
                    all.push(view.id);
                    folders.extend((view.kind == Kind::Folder).then_some(view.id));
                }
            }
        }
        all
    }

    fn check(&mut self) {
        let pending: Vec<Content> = self.client.unconfirmed().filter(|c| self.saved.contains(c)).collect();
        for content in pending {
            let here = self.client.disk.is_intact(content).expect("nothing fails here");
            assert!(here, "the only copy of {content:?} was deleted");
        }
    }
}

/// `rng` decides everything.
pub fn hostile_server(mut rng: Rng) {
    let limits = client_limits(rng.below(3) as u64);
    let (client, _) = Client::start(SimDisk::default(), DEVICE, limits).expect("nothing fails here");
    let server = Server::start(SimDisk::default(), SERVER_LIMITS, [1; 16]).expect("nothing fails here");
    let mut world = World { rng, server, client, texts: 0, saved: BTreeSet::new(), old: Vec::new() };
    for _ in 0..120 {
        if world.rng.is_used_up() {
            break;
        }
        match world.rng.below(20) {
            0..8 => world.work(),
            8..17 => world.sync(),
            17 => {
                if let Some(old) = world.rng.pick(&world.old).cloned() {
                    world.answer(old);
                }
            }
            18 => {
                let runs: Vec<Position> = (0..world.rng.below(4)).map(|_| world.position()).collect();
                world.client.server_restored(&runs).expect("nothing fails here");
            }
            _ => {
                // The next start must cope with everything that was stored.
                world.client.restart().expect("nothing fails here");
                world.check();
            }
        }
    }
    world.visible();
}

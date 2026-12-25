//! The server is restored from a backup and goes on with other changes. No
//! client may take the restored server for the one it knew.
//!
//! `SEEDS=100000` runs more sequences, `SEED=42` repeats one.

use fileserver_core::client::{self, Client};
use fileserver_core::disk::{ClientLists, Database, ServerLists};
use fileserver_core::protocol::*;
use fileserver_core::server::{Limits, Server};
use fileserver_simulator::{ClientTables, Rng, ServerTables, SimDisk};

const PART: u64 = 5;
const SERVER: Limits = Limits { part_size: PART, feed_nodes: 3 };

struct World {
    rng: Rng,
    server: Server<SimDisk<ServerTables>>,
    clients: Vec<Client<SimDisk<ClientTables>>>,
    halted: Vec<bool>,
    count: u64,
    runs: u8,
}

impl World {
    fn start_server(&mut self, disk: SimDisk<ServerTables>) {
        self.runs += 1;
        self.server = Server::start(disk, SERVER, [self.runs; 16]).expect("no crash armed");
    }

    fn work(&mut self, i: usize) {
        self.count += 1;
        let bytes = format!("text {}", self.count).into_bytes();
        let client = &mut self.clients[i];
        let name = format!("file {}", self.rng.below(4));
        match client.lookup(ROOT, &name) {
            Ok(Some(view)) => {
                let handle = client.open(view.id).expect("just seen");
                client.close(handle, bytes, Attributes::default()).expect("no crash armed");
            }
            Ok(None) => {
                client.create_file(ROOT, &name, bytes, Attributes::default()).expect("no crash armed");
            }
            Err(_) => {} // Not listed yet.
        }
    }

    fn sync(&mut self, i: usize) {
        if self.halted[i] {
            return;
        }
        let client = &mut self.clients[i];
        let mut requests = client.poll().expect("no crash armed");
        if self.rng.percent(30) {
            // A client may hear of its own changes long before those of others.
            requests.retain(|r| !matches!(r, Request::Feed { .. }));
        }
        let (installation, next_change) = ([i as u8; 16], client.state().next_change);
        let envelope = Envelope { installation, server: None, reached: client.state().reached, next_change, requests };
        let device = i as u32 + 1;
        match self.server.exchange([0; 16], true, device, envelope).expect("no crash armed") {
            Reply::Halt(halt) => {
                assert_eq!(halt, Halt::ServerIsOlder);
                self.halted[i] = true;
            }
            Reply::Ok { position, responses, .. } => {
                client.reach(position).expect("no crash armed");
                for response in responses {
                    client.handle(response).expect("no crash armed");
                }
                // Everything the client believes to be on the server is there.
                let lists = self.server.disk.lists();
                for known in client.disk.lists().synced_inside(ROOT) {
                    let real = lists.node(known.id).filter(|n| n.seq >= known.seq);
                    let real = real.unwrap_or_else(|| panic!("the server doesn't know {known:?} any more"));
                    let content = known.content.expect("only files");
                    assert!(lists.has_version(known.id, content), "{known:?} became {real:?}");
                }
            }
        }
    }

    fn some(&mut self, steps: usize) {
        for _ in 0..steps {
            let i = self.rng.below(self.clients.len());
            if self.rng.percent(40) { self.work(i) } else { self.sync(i) }
        }
    }
}

/// Returns whether a client noticed the older server.
fn run(seed: u64) -> bool {
    let limits = client::Limits { part_size: PART, upload_per_poll: 4 * PART };
    let mut world = World {
        rng: Rng::new(seed),
        server: Server::start(SimDisk::default(), SERVER, [0; 16]).expect("no crash armed"),
        clients: (1..4).map(|d| Client::start(SimDisk::default(), d, limits).expect("no crash armed").0).collect(),
        halted: vec![false; 3],
        count: 0,
        runs: 0,
    };
    let steps = |world: &mut World| world.rng.below(60);
    let n = steps(&mut world);
    world.some(n);
    let backup = world.server.disk.clone();
    let mut reached = Vec::new();
    for restart in 0..3 {
        let n = steps(&mut world);
        world.some(n);
        assert!(!world.halted.contains(&true), "an ordinary restart stopped a client");
        reached = world.clients.iter().map(|c| c.state().reached.map_or(0, |p| p.seq)).collect();
        if restart < 2 && world.rng.percent(50) {
            let disk = world.server.disk.clone();
            world.start_server(disk);
        }
    }
    world.start_server(backup);
    let restored = world.server.state().seq;
    // Often one client gets the server past what the others knew.
    let first = world.rng.below(3);
    for _ in 0..steps(&mut world) {
        world.work(first);
        world.sync(first);
    }
    let n = steps(&mut world);
    world.some(n);
    for i in 0..3 {
        world.sync(i);
        assert_eq!(world.halted[i], reached[i] > restored, "client {i} knew {}, restored {restored}", reached[i]);
    }
    world.halted.contains(&true)
}

#[test]
fn a_restored_server_is_noticed() {
    let number = |name| std::env::var(name).ok().map(|v: String| v.parse::<u64>().expect("a number"));
    if let Some(seed) = number("SEED") {
        run(seed);
        return;
    }
    let seeds = number("SEEDS").unwrap_or(2_000);
    let noticed = (0..seeds).filter(|seed| run(*seed)).count() as u64;
    assert!(noticed > seeds / 2 && noticed < seeds, "only one of the cases was tested: {noticed} of {seeds}");
}

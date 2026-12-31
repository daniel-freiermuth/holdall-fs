//! Real file systems, real processes and real power cuts.
//!
//! The test starts a small virtual machine with the kernel of this system. In
//! it, client and server get disks that can lose power at any moment or refuse
//! writes. Needs KVM and QEMU, but no special rights. See `just power`.

mod power {
    pub(crate) mod disk;
    pub(crate) mod machine;
    pub(crate) mod model;
    pub(crate) mod vm;
}
#[path = "../../server/tests/common/mod.rs"]
mod common;

use holdall_core::client::ClientWrite;
use holdall_core::disk::ClientLists;
use holdall_core::protocol::{Attributes, Content, Kind, Node, NodeId, ROOT, Request};
use holdall_simulator::Rng;
use holdall_storage::{Contents, Db};
use power::disk::Refuse;
use power::machine::{BROKEN, Machine, World};
use power::vm;
use std::fs;
use std::path::Path;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

/// Not a test: the process that `World` starts as the server.
#[test]
fn server_process() {
    let Some(folder) = std::env::var_os(power::machine::SERVE) else { return };
    let runtime = tokio::runtime::Runtime::new().unwrap();
    runtime.block_on(async {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:7070").await.unwrap();
        holdall_server::serve(Path::new(&folder), listener).await.unwrap();
    });
}

fn number(name: &str, usual: u64) -> u64 {
    std::env::var(name).map_or(usual, |n| n.parse().unwrap())
}

#[test]
#[ignore = "needs a virtual machine, see `just power`"]
fn nothing_synced_is_ever_lost() {
    if !vm::inside("nothing_synced_is_ever_lost") {
        return;
    }
    let seeds = match std::env::var("SEED") {
        Ok(seed) => vec![seed.parse().unwrap()],
        Err(_) => (number("FROM", 0)..).take(number("SEEDS", 6) as usize).collect(),
    };
    let most = 1 + seeds.len() / 5;
    let mut broken = 0;
    for seed in seeds {
        for system in ["ext4", "btrfs"] {
            if std::env::var("SYSTEM").is_ok_and(|only| only != system) {
                continue;
            }
            let Err(why) = std::panic::catch_unwind(|| run(seed, system)) else { continue };
            // Rarely, Linux can't mount Btrfs any more. That says nothing about
            // us, and the other runs still count.
            let known = system == "btrfs" && why.downcast_ref::<String>().is_some_and(|w| w.starts_with(BROKEN));
            if !known {
                std::panic::resume_unwind(why);
            }
            println!("seed {seed} on {system}: {BROKEN}");
            broken += 1;
        }
    }
    assert!(broken <= most, "{BROKEN} {broken} times");
}

fn run(seed: u64, system: &'static str) {
    let mut rng = Rng::new(seed);
    let mut world = World::new(system, format!("seed {seed} on {system}"));
    for _ in 0..number("ROUNDS", 12) {
        world.work(&mut rng, 25);
        match rng.below(8) {
            0..3 => world.cut_laptop(&mut rng),
            3 | 4 => world.cut_server(&mut rng),
            5 => {
                let what = world.something_to_refuse(&mut rng, true);
                world.laptop_refuses(&mut rng, what);
            }
            6 => {
                let what = world.something_to_refuse(&mut rng, false);
                world.server_refuses(&mut rng, what);
            }
            _ => world.kill_both(),
        }
    }
    world.finish();
    for _ in 0..4 {
        let what = if rng.percent(50) { Refuse::Contents } else { Refuse::Nothing };
        world.cut_while_downloading(&mut rng, what);
    }
    println!("{}: {}", world.name, world.summary());
}

const LONG_NAME: usize = 3000;

/// The name fills most of a page and marks it for the disk.
fn row(number: u32) -> ClientWrite {
    let mark = std::str::from_utf8(power::disk::MARK).unwrap();
    ClientWrite::Synced(Node {
        id: NodeId { device: 1, number },
        parent: ROOT,
        name: format!("{number} {}", mark.repeat(LONG_NAME / mark.len())),
        kind: Kind::Folder,
        content: None,
        attributes: Attributes::default(),
        deleted: false,
        content_version: 1,
        place_version: 1,
        seq: 1,
    })
}

/// The random runs rarely hit these moments: the system writes on its own while
/// the disk refuses, and only later someone asks.
#[test]
#[ignore = "needs a virtual machine, see `just power`"]
fn failures_noticed_late_lose_nothing() {
    if !vm::inside("failures_noticed_late_lose_nothing") {
        return;
    }
    World::new("btrfs", "copy".into()).copy_after_failure(&mut Rng::new(1));
    for system in ["ext4", "btrfs"] {
        journal_fails(system);
        database_fails(system);
        content_fails(system);
        World::new(system, format!("open on {system}")).go_on_after_failure(&mut Rng::new(1));
        World::new(system, format!("append on {system}")).append_after_failure(&mut Rng::new(1));
        World::new(system, format!("replace on {system}")).replace_after_failure(&mut Rng::new(1));
        println!("failures noticed late on {system}: fine");
    }
}

/// Tries like the client until it works, then cuts the power.
fn sync_and_cut(machine: &mut Machine, mut db: Db<ClientWrite>, expected: &[u32]) {
    assert!((0..5).any(|_| db.sync().is_ok()), "the database does not recover");
    machine.disk.cut_everything();
    drop(db);
    machine.power_on();
    let db = Db::<ClientWrite>::open(&machine.folder.join("test.db")).unwrap();
    let missing = |number: &&u32| db.synced(NodeId { device: 1, number: **number }).is_none();
    let missing: Vec<_> = expected.iter().filter(missing).collect();
    assert!(missing.is_empty(), "{} of {} synced rows are gone", missing.len(), expected.len());
}

/// Writing the journal fails, and someone empties it before the next sync.
fn journal_fails(system: &'static str) {
    let mut machine = Machine::new("journal", system);
    let mut db = Db::open(&machine.folder.join("test.db")).unwrap();
    db.commit(&[row(1)]).unwrap();
    db.sync().unwrap();
    let mut written = vec![1];
    for number in 2..600 {
        if number == 100 {
            machine.disk.refuse(Refuse::Journals);
        }
        if db.commit(&[row(number)]).is_ok() {
            written.push(number);
        }
        if number == 150 {
            machine.write_back();
            machine.disk.refuse(Refuse::Nothing);
        }
    }
    assert!(machine.disk.refused() > 0, "nothing was refused");
    sync_and_cut(&mut machine, db, &written);
}

/// The journal is fine, but moving it into the database fails.
fn database_fails(system: &'static str) {
    let mut machine = Machine::new("database", system);
    let mut db = Db::open(&machine.folder.join("test.db")).unwrap();
    let numbers: Vec<u32> = (1..200).collect();
    for number in &numbers {
        db.commit(&[row(*number)]).unwrap();
    }
    machine.disk.refuse(Refuse::Databases);
    assert!(db.sync().is_err(), "nothing was refused");
    machine.disk.refuse(Refuse::Nothing);
    sync_and_cut(&mut machine, db, &numbers);
}

/// Saved content fails in the background, before anyone syncs it.
fn content_fails(system: &'static str) {
    let mut machine = Machine::new("content", system);
    let contents = Contents::open(machine.folder.join("contents")).unwrap();
    let bytes = power::model::contents(&mut Rng::new(1), 100_000);
    let content = Content::of(&bytes);
    let new = machine.folder.join("new");
    fs::write(&new, &*bytes).unwrap();
    contents.adopt(&new, content).unwrap();
    machine.disk.refuse(Refuse::Contents);
    machine.write_back();
    machine.disk.refuse(Refuse::Nothing);
    // It may be gone, but then syncing must not succeed.
    let synced = (0..3).any(|_| contents.sync(&[content]).is_ok());
    machine.disk.cut_everything();
    drop(contents);
    machine.power_on();
    let contents = Contents::open(machine.folder.join("contents")).unwrap();
    assert!(!synced || contents.is_intact(content).unwrap(), "synced content is damaged");
}

/// What one device waits for while others save, on something like a hard disk.
#[test]
#[ignore = "needs a virtual machine, see `just power`"]
fn others_save_on_a_slow_disk() {
    if !vm::inside("others_save_on_a_slow_disk") {
        return;
    }
    for system in ["ext4", "btrfs"] {
        let machine = Machine::new("slow", system);
        machine.disk.slow_down();
        let server = common::Server::start(machine.folder.join("data"));
        let numbers = AtomicU64::new(1);
        let save = || {
            let n = numbers.fetch_add(1, Ordering::Relaxed);
            let content = server.upload(1, |_| n.to_le_bytes().to_vec(), 1);
            server.create(1, n, content)
        };
        let file = save();
        let folder = NodeId { device: 1, number: 0 };
        let ask = |request: &Request| drop(server.exchange(2, vec![request.clone()]));
        let list = Request::Folder { folder, after: String::new() };
        let news = Request::Feed { since: 0 };
        for (beside, savers, parts) in [("one saves", 1, 0), ("five save", 5, 0), ("five save beside 50 MB", 5, 200)] {
            let measure = |what: &str, others: &(dyn Fn(u64) + Sync)| {
                let saved = Mutex::new(Vec::new());
                let end = Instant::now() + Duration::from_secs(5);
                let saver = || {
                    while Instant::now() < end {
                        let start = Instant::now();
                        save();
                        saved.lock().unwrap().push(start.elapsed());
                    }
                };
                let work = |server: &common::Server| {
                    std::thread::scope(|s| {
                        (0..savers).for_each(|_| drop(s.spawn(saver)));
                        if parts > 0 {
                            let n = numbers.fetch_add(1, Ordering::Relaxed);
                            let content = server.upload(2, |part| common::noise((n << 32) + part), parts);
                            server.create(2, n, content);
                        }
                    });
                };
                let (_, mut waited) = common::meanwhile(&server, Duration::from_millis(3), others, work);
                let saved = common::typical(saved.into_inner().unwrap());
                println!("{system}, {beside}, {what}: {}; saving: {saved}", common::typical(waited.clone()));
                waited.sort();
                waited[waited.len() * 95 / 100]
            };
            // One flush alone takes 20 ms, and a change needs several.
            let limit = Duration::from_millis(20);
            assert!(measure("opening", &|_| drop(server.read(2, file.id, file.content.unwrap()))) < limit);
            assert!(measure("listing", &|_| ask(&list)) < limit);
            // These wait until they are durable.
            measure("changes", &|_| ask(&news));
        }
        drop(server);
    }
}

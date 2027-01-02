//! SQLite must answer exactly like the simple tables that the simulator uses.

use holdall_core::client::ClientWrite;
use holdall_core::disk::{ClientLists, ServerLists};
use holdall_core::protocol::*;
use holdall_core::server::{Origin, ServerWrite};
use holdall_simulator::{ClientTables, Rng, ServerTables, Tables};
use holdall_storage::Db;
use std::path::{Path, PathBuf};

/// SQLite has its own ideas about some of these.
const NAMES: [&str; 9] = ["a", "A", "ä", "a%", "_", "it's", "10", "9", "\u{1F600}"];
const LARGE: u64 = 1 << 40;

fn path(name: &str) -> PathBuf {
    let path = Path::new(env!("CARGO_TARGET_TMPDIR")).join(name);
    for suffix in ["", "-wal", "-shm"] {
        let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
    }
    path
}

fn id(rng: &mut Rng) -> NodeId {
    let device = [0, 1, u32::MAX][rng.below(3)];
    NodeId { device, number: [0, 1, 2, 3, u32::MAX][rng.below(5)] }
}

fn content(rng: &mut Rng) -> Content {
    Content { hash: [rng.below(4) as u8; 32], size: [0, 1, LARGE][rng.below(3)] }
}

fn node(rng: &mut Rng, seq: Seq) -> Node {
    let file = rng.percent(60);
    Node {
        id: Some(id(rng)).filter(|id| *id != ROOT).unwrap_or(NodeId { device: 1, number: 0 }),
        parent: id(rng),
        name: NAMES[rng.below(NAMES.len())].into(),
        kind: if file { Kind::File } else { Kind::Folder },
        content: file.then(|| content(rng)),
        attributes: Attributes { modified: [-1, 0, i64::MAX][rng.below(3)], executable: rng.percent(50) },
        deleted: rng.percent(30),
        content_version: rng.below(seq as usize + 1) as u64,
        place_version: rng.below(seq as usize + 1) as u64,
        seq,
    }
}

fn sorted(mut nodes: Vec<Node>) -> Vec<Node> {
    nodes.sort_by_key(|n| n.id);
    nodes
}

/// The newest states in the database's history.
fn last_states(db: &Db<ServerWrite>, count: usize) -> Vec<(Node, Origin)> {
    let sql = "SELECT seq, node, parent, name, hash, size, modified, executable, deleted, device, time
               FROM history ORDER BY seq DESC LIMIT ?1";
    let id = |number: i64| NodeId { device: (number as u64 >> 32) as u32, number: number as u32 };
    let mut statement = db.connection().prepare(sql).unwrap();
    let states = statement.query_map([count as i64], |r| {
        let content = r.get::<_, Option<[u8; 32]>>(4)?.zip(r.get::<_, Option<i64>>(5)?);
        let node = Node {
            id: id(r.get(1)?),
            parent: id(r.get(2)?),
            name: r.get(3)?,
            kind: if content.is_some() { Kind::File } else { Kind::Folder },
            content: content.map(|(hash, size)| Content { hash, size: size as u64 }),
            attributes: Attributes { modified: r.get(6)?, executable: r.get(7)? },
            deleted: r.get(8)?,
            content_version: 0,
            place_version: 0,
            seq: r.get::<_, i64>(0)? as u64,
        };
        Ok((node, Origin { device: r.get(9)?, time: r.get(10)? }))
    });
    states.unwrap().collect::<Result<_, _>>().unwrap()
}

#[test]
fn the_server_lists_match() {
    let path = path("server-lists.db");
    let mut rng = Rng::new(1);
    let (mut db, mut tables) = (Db::<ServerWrite>::open(&path).unwrap(), ServerTables::default());
    for seq in 1..3_000u64 {
        let change = |rng: &mut Rng| ChangeId { device: rng.below(3) as u32, number: LARGE + rng.below(20) as u64 };
        let writes = vec![
            ServerWrite::Counters { seq, next_node: seq as u32 },
            ServerWrite::Node(node(&mut rng, seq)),
            ServerWrite::Content(content(&mut rng)),
            ServerWrite::History(node(&mut rng, seq), Origin { device: rng.below(3) as u32, time: -(seq as i64) }),
            ServerWrite::Applied(change(&mut rng), Outcome::Done(node(&mut rng, seq))),
            ServerWrite::Merged(id(&mut rng), id(&mut rng)),
            ServerWrite::Installation(rng.below(3) as u32, [seq as u8; 16]),
        ];
        db.commit(&writes).unwrap();
        writes.iter().for_each(|w| tables.write(w));
        if seq % 500 == 0 {
            drop(db);
            db = Db::open(&path).unwrap();
        }

        let (node, folder, name) = (id(&mut rng), id(&mut rng), NAMES[rng.below(NAMES.len())]);
        let (c, change, device, limit) = (content(&mut rng), change(&mut rng), rng.below(4) as u32, rng.below(5));
        let since = seq.saturating_sub(rng.below(10) as u64);
        assert_eq!(db.node(node), tables.node(node));
        assert_eq!(sorted(db.named(folder, name)), sorted(tables.named(folder, name)));
        assert_eq!(
            db.inside(folder, "", 100).iter().map(|n| &n.name).collect::<Vec<_>>(),
            tables.inside(folder, "", 100).iter().map(|n| &n.name).collect::<Vec<_>>()
        );
        assert_eq!(sorted(db.inside(folder, name, 100)), sorted(tables.inside(folder, name, 100)));
        assert_eq!(db.changed(since, limit), tables.changed(since, limit));
        assert_eq!(db.has_content(c), tables.has_content(c));
        assert_eq!(db.has_version(node, c), tables.has_version(node, c));
        assert_eq!(db.versions(node, limit), tables.versions(node, limit));
        let reader = db.reader().unwrap();
        assert_eq!(reader.has_version(node, c), tables.has_version(node, c));
        assert_eq!(reader.versions(node, limit), tables.versions(node, limit));
        let states = tables.history.values().rev().take(3);
        // The history doesn't need the other two numbers: they are in there, too.
        let states = states.map(|(n, o)| (Node { content_version: 0, place_version: 0, ..n.clone() }, *o));
        assert_eq!(last_states(&db, 3), states.collect::<Vec<_>>());
        assert_eq!(db.answer(change), tables.answer(change));
        assert_eq!(db.last_answer(device), tables.last_answer(device));
        assert_eq!(db.merged(node), tables.merged(node));
        assert_eq!(db.load().unwrap(), *tables.state());
    }
}

#[test]
fn the_client_lists_match() {
    let path = path("client-lists.db");
    let mut rng = Rng::new(2);
    let (mut db, mut tables) = (Db::<ClientWrite>::open(&path).unwrap(), ClientTables::default());
    for seq in 1..3_000u64 {
        let writes = vec![
            ClientWrite::Counters { next_node: seq as u32, next_change: LARGE + seq },
            ClientWrite::Cursor(seq),
            ClientWrite::Synced(node(&mut rng, seq)),
            ClientWrite::Trash(content(&mut rng)),
            ClientWrite::DropTrash(content(&mut rng)),
            match rng.below(100) {
                0 => ClientWrite::ForgetIncoming,
                1..20 => ClientWrite::Forget(id(&mut rng)),
                // Sometimes the same as in the list.
                20..60 => tables.synced(id(&mut rng)).map_or(ClientWrite::EndRecovery, ClientWrite::Incoming),
                _ => ClientWrite::Incoming(node(&mut rng, seq)),
            },
        ];
        db.commit(&writes).unwrap();
        writes.iter().for_each(|w| tables.write(w));
        if seq == 1_500 {
            db.commit(&[ClientWrite::Listed]).unwrap();
            tables.write(&ClientWrite::Listed);
            drop(db);
            db = Db::open(&path).unwrap();
        }
        let (node, folder, name) = (id(&mut rng), id(&mut rng), NAMES[rng.below(NAMES.len())]);
        assert_eq!(db.synced(node), tables.synced(node));
        assert_eq!(sorted(db.synced_inside(folder)), sorted(tables.synced_inside(folder)));
        assert_eq!(sorted(db.synced_named(folder, name)), sorted(tables.synced_named(folder, name)));
        assert_eq!(db.incoming(node), tables.incoming(node));
        assert_eq!(sorted(db.incoming_named(folder, name)), sorted(tables.incoming_named(folder, name)));
        assert_eq!(sorted(db.incoming_copies()), sorted(tables.incoming_copies()));
        assert_eq!(db.differences(), tables.differences());
        assert_eq!(db.load().unwrap(), *tables.state());
    }
}

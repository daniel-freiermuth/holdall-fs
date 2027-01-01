//! Databases of every format must stay readable.
//!
//! `formats/` contains a sample of each format, written by the version that
//! introduced it. They are never changed. If a test fails here, the stored data
//! has changed: add a step to `UPGRADES`, then write samples of the new format
//! with `cargo test -p holdall-storage --test formats write -- --ignored`.

use holdall_core::client::{ClientWrite, Record, Recovery};
use holdall_core::disk::{ClientLists, ServerLists};
use holdall_core::protocol::*;
use holdall_core::server::{Origin, ServerWrite};
use holdall_simulator::{ClientTables, ServerTables, Tables};
use holdall_storage::Db;
use std::fs;
use std::path::{Path, PathBuf};

const OLDEST: i64 = 2;

fn id(number: u32) -> NodeId {
    NodeId { device: 300, number }
}

fn content(n: u8) -> Content {
    Content { hash: [n; 32], size: 1_000 * u64::from(n) }
}

fn attributes(n: i64) -> Attributes {
    Attributes { modified: 1_000_000 * n, executable: n % 2 == 1 }
}

fn node(number: u32) -> Node {
    let file = ![0, 3, 6].contains(&number);
    Node {
        id: id(number),
        parent: if number < 3 { ROOT } else { id(3) },
        name: format!("näme {number}"),
        kind: if file { Kind::File } else { Kind::Folder },
        content: file.then(|| content(number as u8)),
        attributes: attributes(number.into()),
        deleted: number == 5,
        content_version: 100 + u64::from(number),
        place_version: 200 + u64::from(number),
        seq: 300 + u64::from(number),
    }
}

/// Every variant, since they are stored by position.
fn actions() -> Vec<Action> {
    let (parent, name, base) = (id(3), "new".to_owned(), 77);
    vec![
        Action::Create {
            parent,
            name: name.clone(),
            kind: Kind::File,
            content: Some(content(1)),
            attributes: attributes(1),
        },
        Action::Create { parent, name: name.clone(), kind: Kind::Folder, content: None, attributes: attributes(2) },
        Action::SetContent { base, content: content(2), attributes: attributes(3) },
        Action::SetAttributes { base, attributes: attributes(4) },
        Action::Move { base, parent, name },
        Action::Delete { base },
    ]
}

const REFUSALS: [Refusal; 4] = [Refusal::NoAccess, Refusal::UnknownNode, Refusal::InvalidName, Refusal::Unreadable];

/// Without what the format didn't have yet.
fn client_samples(format: i64) -> Vec<ClientWrite> {
    let mut writes = vec![
        ClientWrite::Counters { next_node: 1_000, next_change: 1 << 40 },
        ClientWrite::Cursor(12_345),
        ClientWrite::Listed,
        ClientWrite::Trash(content(9)),
    ];
    if format > 2 {
        writes.push(ClientWrite::Reached(Position { run: 3, run_id: [4; 16], seq: 12_400 }));
    }
    if format > 3 {
        let position = Position { run: 5, run_id: [6; 16], seq: 12_300 };
        writes.push(ClientWrite::Run(Position { run: 2, run_id: [5; 16], seq: 9_000 }));
        writes.push(ClientWrite::Run(position));
        writes.push(ClientWrite::Recovery(Recovery {
            shared: 9_100,
            cursor: 9_200,
            reached: Some(position),
            complete: true,
        }));
        writes.extend((3..7).map(|n| ClientWrite::Incoming(node(n))));
    }
    writes.extend((1..9).map(|n| ClientWrite::Synced(node(n))));
    for (n, action) in actions().into_iter().enumerate() {
        let number = 20 + n as u32;
        writes.push(ClientWrite::Record(Record {
            id: id(number),
            kind: Kind::File,
            parent: id(3),
            name: format!("record {n}"),
            content: (n != 1).then(|| content(10 + n as u8)),
            attributes: attributes(n as i64),
            created: n == 0,
            edited: n == 1,
            touched: n == 2,
            moved: n == 3,
            deleted: n == 4,
            base_content: 500 + n as u64,
            base_place: 600 + n as u64,
            inflight: Some(Box::new(Change {
                id: ChangeId { device: 300, number: n as u64 },
                node: id(number),
                action,
            })),
            attention: REFUSALS.get(n).copied(),
            unsynced: n == 5,
            fallback: (0..n as u8).map(content).collect(),
        }));
    }
    writes
}

fn server_samples(format: i64) -> Vec<ServerWrite> {
    let mut writes = vec![
        ServerWrite::Counters { seq: 400, next_node: 50 },
        ServerWrite::Installation(300, [3; 16]),
        ServerWrite::Merged(id(40), id(4)),
    ];
    if format > 2 {
        writes.push(ServerWrite::Run(Position { run: 3, run_id: [4; 16], seq: 390 }));
    }
    writes.extend((1..9).map(|n| ServerWrite::Node(node(n))));
    writes.extend((1..5).map(|n| ServerWrite::Content(content(n))));
    // The older samples have the same contents of this file, and nothing else.
    let old = |n: u8| Node { content: Some(content(n)), seq: n.into(), ..node(4) };
    let origin = |n: Seq| Origin { device: 300 + n as u32, time: 1_000_000 * n as i64 };
    writes.extend((1..5).map(old).chain((1..9).map(node)).map(|n| ServerWrite::History(n.clone(), origin(n.seq))));
    writes.extend(
        outcomes()
            .into_iter()
            .zip(0..)
            .map(|(outcome, number)| ServerWrite::Applied(ChangeId { device: 300, number }, outcome)),
    );
    writes
}

fn outcomes() -> Vec<Outcome> {
    let mut outcomes = vec![
        Outcome::Done(node(1)),
        Outcome::Merged(node(3)),
        Outcome::Conflict { original: node(4), copy: node(5) },
        Outcome::NeedContent,
    ];
    outcomes.extend(REFUSALS.map(Outcome::Refused));
    outcomes
}

/// Number, file, place, name, content, attributes, deleted, device and time.
type State = (i64, i64, Option<i64>, Option<String>, Option<i64>, Option<(i64, bool)>, bool, Option<(u32, i64)>);

fn history(db: &Db<ServerWrite>) -> Vec<State> {
    let sql = "SELECT seq, node, parent, name, hash, size, modified, executable, deleted, device, time
               FROM history ORDER BY seq";
    let mut statement = db.connection().prepare(sql).unwrap();
    let rows = statement.query_map([], |r| {
        let size: Option<i64> = r.get(5)?;
        // Each content has its own size here.
        assert_eq!(r.get::<_, Option<[u8; 32]>>(4)?, size.map(|size| content((size / 1_000) as u8).hash));
        let attributes = r.get::<_, Option<i64>>(6)?.zip(r.get(7)?);
        let origin = r.get::<_, Option<u32>>(9)?.zip(r.get(10)?);
        Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, size, attributes, r.get(8)?, origin))
    });
    rows.unwrap().collect::<Result<_, _>>().unwrap()
}

/// Before format 4, only the contents were kept and the present state of everything.
fn expected_history(tables: &ServerTables, format: i64) -> Vec<State> {
    let number = |id: NodeId| (i64::from(id.device) << 32) | i64::from(id.number);
    let state = |(n, origin): &(Node, Origin)| {
        let known = format > 3 || tables.nodes.get(&n.id) == Some(n);
        let attributes = (n.attributes.modified, n.attributes.executable);
        (
            n.seq as i64,
            number(n.id),
            known.then_some(number(n.parent)),
            known.then(|| n.name.clone()),
            n.content.map(|c| c.size as i64),
            known.then_some(attributes),
            n.deleted,
            (format > 3).then_some((origin.device, origin.time)),
        )
    };
    tables.history.values().map(state).collect()
}

fn sample(side: &str, format: i64) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join(format!("tests/formats/{side}-{format}.db"))
}

/// Tests must not change the samples.
fn copy(side: &str, format: i64) -> PathBuf {
    let folder = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("{side}-{format}"));
    let _ = fs::remove_dir_all(&folder);
    fs::create_dir_all(&folder).unwrap();
    let path = folder.join("sample.db");
    fs::copy(sample(side, format), &path)
        .unwrap_or_else(|_| panic!("there is no sample of format {format}, see the start of this file"));
    path
}

fn sorted(mut nodes: Vec<Node>) -> Vec<Node> {
    nodes.sort_by_key(|n| n.id);
    nodes
}

/// Tables and indexes, however they came to be.
fn schema(path: &Path) -> Vec<String> {
    let db = rusqlite::Connection::open(path).unwrap();
    let mut statement = db.prepare("SELECT sql FROM sqlite_master WHERE sql IS NOT NULL").unwrap();
    let rows = statement.query_map([], |r| r.get::<_, String>(0)).unwrap();
    let mut all: Vec<String> = rows.map(|sql| sql.unwrap().split_whitespace().collect::<Vec<_>>().join(" ")).collect();
    all.sort();
    all
}

fn new_schema<W: holdall_storage::Write>(side: &str) -> Vec<String> {
    let path = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("{side}-schema.db"));
    let _ = fs::remove_file(&path);
    drop(Db::<W>::open(&path).unwrap());
    schema(&path)
}

#[test]
fn every_client_format_is_readable() {
    for format in OLDEST..=Db::<ClientWrite>::format() {
        let mut tables = ClientTables::default();
        client_samples(format).iter().for_each(|w| tables.write(w));
        let path = copy("client", format);
        let db = Db::<ClientWrite>::open(&path).unwrap();
        assert_eq!(db.load().unwrap(), *tables.state(), "format {format}");
        assert_eq!(sorted(db.synced_inside(id(3))), sorted(tables.synced_inside(id(3))));
        assert_eq!(sorted(db.synced_inside(ROOT)), sorted(tables.synced_inside(ROOT)));
        assert_eq!(db.differences(), tables.differences(), "format {format}");
        drop(db);
        assert_eq!(schema(&path), new_schema::<ClientWrite>("client"), "format {format}");
    }
}

#[test]
fn every_server_format_is_readable() {
    for format in OLDEST..=Db::<ServerWrite>::format() {
        let mut tables = ServerTables::default();
        server_samples(format).iter().for_each(|w| tables.write(w));
        let path = copy("server", format);
        let db = Db::<ServerWrite>::open(&path).unwrap();
        assert_eq!(db.load().unwrap(), *tables.state(), "format {format}");
        assert_eq!(db.changed(0, 100), tables.changed(0, 100));
        assert_eq!(db.changed(0, 100).len(), 8);
        for (outcome, number) in outcomes().into_iter().zip(0..) {
            assert_eq!(db.answer(ChangeId { device: 300, number }), Some(outcome), "format {format}");
        }
        for n in 0..10 {
            assert_eq!(db.has_content(content(n)), (1..5).contains(&n));
            assert_eq!(db.has_version(id(4), content(n)), (1..5).contains(&n));
        }
        assert_eq!(db.merged(id(40)), Some(id(4)));
        assert_eq!(history(&db), expected_history(&tables, format), "format {format}");
        drop(db);
        assert_eq!(schema(&path), new_schema::<ServerWrite>("server"), "format {format}");
    }
}

/// Not a test, see the start of this file.
#[test]
#[ignore = "writes samples"]
fn write_samples_of_the_current_format() {
    // Existing samples must never change.
    let format = Db::<ClientWrite>::format();
    let path = sample("client", format);
    if !path.exists() {
        Db::<ClientWrite>::open(&path).unwrap().commit(&client_samples(format)).unwrap();
    }
    let format = Db::<ServerWrite>::format();
    let path = sample("server", format);
    if !path.exists() {
        Db::<ServerWrite>::open(&path).unwrap().commit(&server_samples(format)).unwrap();
    }
}

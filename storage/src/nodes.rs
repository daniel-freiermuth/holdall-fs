//! Files and folders as rows with columns, so that SQLite can search them.

use crate::database::must;
use fileserver_core::protocol::{Attributes, Content, Kind, Node, NodeId};
use rusqlite::{Connection, Params, Row, params};
use std::collections::BTreeSet;

macro_rules! table {
    ($name:literal) => {
        concat!(
            "CREATE TABLE ",
            $name,
            " (
                id INTEGER PRIMARY KEY,
                parent INTEGER NOT NULL,
                name TEXT NOT NULL,
                folder INTEGER NOT NULL,
                hash BLOB,
                size INTEGER,
                modified INTEGER NOT NULL,
                executable INTEGER NOT NULL,
                deleted INTEGER NOT NULL,
                content_version INTEGER NOT NULL,
                place_version INTEGER NOT NULL,
                seq INTEGER NOT NULL
            ) STRICT;"
        )
    };
}
pub(crate) use table;

pub(crate) const SCHEMA: &str = table!("nodes");

const COLUMNS: &str =
    "id, parent, name, folder, hash, size, modified, executable, deleted, content_version, place_version, seq";

/// SQLite only has signed numbers. The order of IDs doesn't matter.
pub(crate) fn number(id: NodeId) -> i64 {
    ((u64::from(id.device) << 32) | u64::from(id.number)) as i64
}

pub(crate) fn node_id(number: i64) -> NodeId {
    NodeId { device: (number as u64 >> 32) as u32, number: number as u32 }
}

fn node(row: &Row) -> rusqlite::Result<Node> {
    let hash: Option<[u8; 32]> = row.get(4)?;
    let size: Option<i64> = row.get(5)?;
    Ok(Node {
        id: node_id(row.get(0)?),
        parent: node_id(row.get(1)?),
        name: row.get(2)?,
        kind: if row.get(3)? { Kind::Folder } else { Kind::File },
        content: hash.zip(size).map(|(hash, size)| Content { hash, size: size as u64 }),
        attributes: Attributes { modified: row.get(6)?, executable: row.get(7)? },
        deleted: row.get(8)?,
        content_version: row.get::<_, i64>(9)? as u64,
        place_version: row.get::<_, i64>(10)? as u64,
        seq: row.get::<_, i64>(11)? as u64,
    })
}

/// Of files that aren't deleted.
pub(crate) fn contents(connection: &Connection) -> BTreeSet<Content> {
    let read = || -> rusqlite::Result<BTreeSet<Content>> {
        let mut statement =
            connection.prepare_cached("SELECT hash, size FROM nodes WHERE hash IS NOT NULL AND NOT deleted")?;
        let content = |row: &Row| Ok(Content { hash: row.get(0)?, size: row.get::<_, i64>(1)? as u64 });
        statement.query_map([], content)?.collect()
    };
    must(read())
}

/// `rest` is what follows `FROM nodes`.
pub(crate) fn select(connection: &Connection, rest: &str, params: impl Params) -> Vec<Node> {
    select_from(connection, "nodes", rest, params)
}

pub(crate) fn select_from(connection: &Connection, table: &str, rest: &str, params: impl Params) -> Vec<Node> {
    let read = || -> rusqlite::Result<Vec<Node>> {
        let mut statement = connection.prepare_cached(&format!("SELECT {COLUMNS} FROM {table} {rest}"))?;
        statement.query_map(params, node)?.collect()
    };
    must(read())
}

/// The IDs of all rows in `a` that `b` doesn't have or has with other values.
pub(crate) fn different(connection: &Connection, a: &str, b: &str) -> Vec<NodeId> {
    let columns = |table: &str| COLUMNS.split(", ").map(|c| format!("{table}.{c}")).collect::<Vec<_>>().join(", ");
    let sql = format!(
        "SELECT {a}.id FROM {a} LEFT JOIN {b} ON {b}.id = {a}.id WHERE ({}) IS NOT ({})",
        columns(a),
        columns(b)
    );
    let read = || -> rusqlite::Result<Vec<NodeId>> {
        let mut statement = connection.prepare_cached(&sql)?;
        statement.query_map([], |r| r.get(0).map(node_id))?.collect()
    };
    must(read())
}

pub(crate) fn put(connection: &Connection, n: &Node) -> rusqlite::Result<()> {
    put_into(connection, "nodes", n)
}

pub(crate) fn put_into(connection: &Connection, table: &str, n: &Node) -> rusqlite::Result<()> {
    // Unlike REPLACE, this leaves the indexes alone if their columns are the same.
    let mut statement = connection.prepare_cached(&format!(
        "INSERT INTO {table} VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)
         ON CONFLICT (id) DO UPDATE SET
             parent = ?2, name = ?3, folder = ?4, hash = ?5, size = ?6, modified = ?7, executable = ?8,
             deleted = ?9, content_version = ?10, place_version = ?11, seq = ?12"
    ))?;
    statement.execute(params![
        number(n.id),
        number(n.parent),
        n.name,
        n.kind == Kind::Folder,
        n.content.map(|c| c.hash),
        n.content.map(|c| c.size as i64),
        n.attributes.modified,
        n.attributes.executable,
        n.deleted,
        n.content_version as i64,
        n.place_version as i64,
        n.seq as i64,
    ])?;
    Ok(())
}

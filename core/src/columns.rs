//! Many nodes in one message, one column after the other. Similar values next
//! to each other compress much better, and most differ little from the last.

use crate::protocol::{Attributes, Content, Kind, Node, NodeId};
use serde::de::Error;
use serde::{Deserialize, Deserializer, Serialize, Serializer};

const FOLDER: u8 = 1;
const CONTENT: u8 = 2;
const EXECUTABLE: u8 = 4;
const DELETED: u8 = 8;

#[derive(Default, Serialize, Deserialize)]
struct Columns {
    flags: Vec<u8>,
    ids: Vec<i64>,
    parents: Vec<i64>,
    name_lengths: Vec<u32>,
    names: String,
    /// Only of nodes with content.
    sizes: Vec<u64>,
    hashes: Vec<[u8; 32]>,
    modified: Vec<i64>,
    seqs: Vec<i64>,
    /// How much older than `seq`, usually nothing.
    content_versions: Vec<i64>,
    place_versions: Vec<i64>,
}

/// Turns values into differences and back. Wraps around instead of failing.
#[derive(Default)]
struct Last(u64);

impl Last {
    fn step(&mut self, value: u64) -> i64 {
        value.wrapping_sub(std::mem::replace(&mut self.0, value)) as i64
    }

    fn value(&mut self, step: i64) -> u64 {
        self.0 = self.0.wrapping_add(step as u64);
        self.0
    }
}

fn number(id: NodeId) -> u64 {
    (u64::from(id.device) << 32) | u64::from(id.number)
}

fn node_id(number: u64) -> NodeId {
    NodeId { device: (number >> 32) as u32, number: number as u32 }
}

pub(crate) fn serialize<S: Serializer>(nodes: &[Node], to: S) -> Result<S::Ok, S::Error> {
    let mut columns = Columns::default();
    let (mut id, mut parent, mut modified, mut seq) = <(Last, Last, Last, Last)>::default();
    for n in nodes {
        let flag = |set: bool, flag: u8| if set { flag } else { 0 };
        columns.flags.push(
            flag(n.kind == Kind::Folder, FOLDER)
                | flag(n.content.is_some(), CONTENT)
                | flag(n.attributes.executable, EXECUTABLE)
                | flag(n.deleted, DELETED),
        );
        columns.ids.push(id.step(number(n.id)));
        columns.parents.push(parent.step(number(n.parent)));
        columns.name_lengths.push(n.name.len() as u32);
        columns.names.push_str(&n.name);
        columns.sizes.extend(n.content.map(|c| c.size));
        columns.hashes.extend(n.content.map(|c| c.hash));
        columns.modified.push(modified.step(n.attributes.modified as u64));
        columns.seqs.push(seq.step(n.seq));
        columns.content_versions.push(n.seq.wrapping_sub(n.content_version) as i64);
        columns.place_versions.push(n.seq.wrapping_sub(n.place_version) as i64);
    }
    columns.serialize(to)
}

pub(crate) fn deserialize<'de, D: Deserializer<'de>>(from: D) -> Result<Vec<Node>, D::Error> {
    rows(Columns::deserialize(from)?).ok_or_else(|| D::Error::custom("the columns don't fit together"))
}

fn rows(columns: Columns) -> Option<Vec<Node>> {
    let (mut id, mut parent, mut modified, mut seq) = <(Last, Last, Last, Last)>::default();
    let (mut sizes, mut hashes) = (columns.sizes.into_iter(), columns.hashes.into_iter());
    let mut names = columns.names.as_str();
    let mut nodes = Vec::with_capacity(columns.flags.len());
    for (i, flags) in columns.flags.iter().enumerate() {
        let (name, rest) = names.split_at_checked(*columns.name_lengths.get(i)? as usize)?;
        names = rest;
        let content =
            if flags & CONTENT != 0 { Some(Content { hash: hashes.next()?, size: sizes.next()? }) } else { None };
        let seq = seq.value(*columns.seqs.get(i)?);
        let node = Node {
            id: node_id(id.value(*columns.ids.get(i)?)),
            parent: node_id(parent.value(*columns.parents.get(i)?)),
            name: name.to_owned(),
            kind: if flags & FOLDER != 0 { Kind::Folder } else { Kind::File },
            content,
            attributes: Attributes {
                modified: modified.value(*columns.modified.get(i)?) as i64,
                executable: flags & EXECUTABLE != 0,
            },
            deleted: flags & DELETED != 0,
            content_version: seq.wrapping_sub(*columns.content_versions.get(i)? as u64),
            place_version: seq.wrapping_sub(*columns.place_versions.get(i)? as u64),
            seq,
        };
        nodes.push(Some(node).filter(Node::is_possible)?);
    }
    Some(nodes)
}

//! Lists of nodes must arrive exactly as they were sent.

use holdall_core::protocol::*;
use holdall_simulator::Rng;

fn node(rng: &mut Rng) -> Node {
    fn any(rng: &mut Rng) -> u64 {
        [0, 1, u64::MAX, u64::MAX - 1, 1 << 63][rng.below(5)].wrapping_add(rng.below(3) as u64)
    }
    let id = |rng: &mut Rng| NodeId { device: any(rng) as u32, number: any(rng) as u32 };
    let kind = if rng.percent(50) { Kind::Folder } else { Kind::File };
    let (content_version, place_version) = (any(rng), any(rng));
    Node {
        id: Some(id(rng)).filter(|id| *id != ROOT).unwrap_or(NodeId { device: 1, number: 0 }),
        parent: id(rng),
        name: ["b", "a", "ä", "\u{1F600}\n", "a longer name"][rng.below(5)].into(),
        kind,
        content: (kind == Kind::File).then(|| Content { hash: [rng.below(256) as u8; 32], size: any(rng) }),
        attributes: Attributes { modified: any(rng) as i64, executable: rng.percent(50) },
        deleted: rng.percent(50),
        content_version,
        place_version,
        seq: any(rng).max(content_version).max(place_version),
    }
}

#[test]
fn nodes_arrive_as_they_were_sent() {
    for seed in 0..5_000 {
        let mut rng = Rng::new(seed);
        let nodes: Vec<Node> = (0..rng.below(20)).map(|_| node(&mut rng)).collect();
        let sent = Response::Feed { since: 1, upto: 2, complete: true, nodes };
        let mut bytes = postcard::to_stdvec(&sent).unwrap();
        assert_eq!(postcard::from_bytes::<Response>(&bytes).unwrap(), sent, "seed {seed}");

        // Nonsense may be refused or be other nodes, but must not crash.
        for _ in 0..5 {
            let at = rng.below(bytes.len());
            bytes[at] = bytes[at].wrapping_add(1 + rng.below(255) as u8);
            let _ = postcard::from_bytes::<Response>(&bytes);
        }
    }
}

/// Otherwise everything that uses one would have to expect it.
#[test]
fn impossible_nodes_are_refused() {
    let content = Some(Content { hash: [7; 32], size: 7 });
    let file = Node {
        id: NodeId { device: 1, number: 2 },
        parent: ROOT,
        name: "file".into(),
        kind: Kind::File,
        content,
        attributes: Attributes::default(),
        deleted: false,
        content_version: 3,
        place_version: 3,
        seq: 3,
    };
    let arrives = |node: &Node| {
        let (node, good) = (|| node.clone(), || file.clone());
        let messages = [
            Response::Feed { since: 1, upto: 3, complete: true, nodes: vec![good(), node()] },
            Response::Folder { folder: ROOT, after: String::new(), complete: true, nodes: vec![node()] },
            Response::Name { folder: ROOT, name: "file".into(), nodes: vec![node()] },
            Response::Results(vec![(ChangeId { device: 1, number: 1 }, Outcome::Done(node()))]),
            Response::Results(vec![(ChangeId { device: 1, number: 1 }, Outcome::Merged(node()))]),
            Response::Results(vec![(
                ChangeId { device: 1, number: 1 },
                Outcome::Conflict { original: node(), copy: good() },
            )]),
            Response::Results(vec![(
                ChangeId { device: 1, number: 1 },
                Outcome::Conflict { original: good(), copy: node() },
            )]),
        ];
        messages.map(|m| postcard::from_bytes::<Response>(&postcard::to_stdvec(&m).unwrap()).is_ok())
    };
    assert_eq!(arrives(&file), [true; 7]);
    let named = |name: &str| Node { name: name.into(), ..file.clone() };
    assert_eq!(arrives(&named(&"n".repeat(255))), [true; 7]);
    let impossible = [
        named(""),
        named("."),
        named(".."),
        named("a/b"),
        named("a\0"),
        named(&"n".repeat(256)),
        Node { id: ROOT, ..file.clone() },
        Node { content: None, ..file.clone() },
        Node { kind: Kind::Folder, ..file.clone() },
        Node { content_version: 4, ..file.clone() },
        Node { place_version: 4, ..file.clone() },
    ];
    for node in impossible {
        assert_eq!(arrives(&node), [false; 7], "{node:?}");
    }
}

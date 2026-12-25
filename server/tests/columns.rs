//! Lists of nodes must arrive exactly as they were sent.

use fileserver_core::protocol::*;
use fileserver_simulator::Rng;

fn node(rng: &mut Rng) -> Node {
    fn any(rng: &mut Rng) -> u64 {
        [0, 1, u64::MAX, u64::MAX - 1, 1 << 63][rng.below(5)].wrapping_add(rng.below(3) as u64)
    }
    let id = |rng: &mut Rng| NodeId { device: any(rng) as u32, number: any(rng) as u32 };
    Node {
        id: id(rng),
        parent: id(rng),
        name: ["", "a", "ä", "\u{1F600}/\n", "a longer name"][rng.below(5)].into(),
        kind: if rng.percent(50) { Kind::Folder } else { Kind::File },
        content: rng.percent(50).then(|| Content { hash: [rng.below(256) as u8; 32], size: any(rng) }),
        attributes: Attributes { modified: any(rng) as i64, executable: rng.percent(50) },
        deleted: rng.percent(50),
        content_version: any(rng),
        place_version: any(rng),
        seq: any(rng),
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

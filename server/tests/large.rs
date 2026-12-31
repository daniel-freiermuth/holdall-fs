//! A large upload must not hold up the others.

mod common;

use common::{Server, meanwhile, noise, typical};
use holdall_core::protocol::Request;
use std::fs;
use std::path::PathBuf;
use std::time::Duration;

fn start(name: &str) -> (PathBuf, Server) {
    let folder = std::env::temp_dir().join(format!("holdall-{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&folder);
    (folder.clone(), Server::start(folder))
}

#[test]
fn others_go_on_while_a_large_upload_is_checked() {
    let (folder, server) = start("large");
    let content = server.upload(1, noise, 1024);
    let feed = |_| drop(server.exchange(2, vec![Request::Feed { since: 0 }]));
    let (took, waited) = meanwhile(&server, Duration::ZERO, feed, |s| {
        let node = s.create(1, 1, content);
        assert!(s.read(2, node.id, content).len() > 256 * 1024);
    });
    // Usually hundreds. A single one may wait for a busy disk.
    assert!(waited.len() > 20, "the check took {took:?}, and others got only {} answers", waited.len());
    fs::remove_dir_all(&folder).unwrap();
}

/// For example `GB=4 cargo test --release -p holdall-server --test large -- --ignored --nocapture`.
#[test]
#[ignore = "takes long and only measures"]
fn others_during_a_large_check() {
    let gb: u64 = std::env::var("GB").map_or(4, |gb| gb.parse().unwrap());
    let (folder, server) = start("large-measured");
    let content = server.upload(1, noise, gb * 4096);
    let feed = |_| drop(server.exchange(2, vec![Request::Feed { since: 0 }]));
    let save = |n: u64| {
        let content = server.upload(2, |_| n.to_le_bytes().to_vec(), 1);
        server.create(2, n, content);
    };
    let print = |what: &str, (took, waited): (Duration, Vec<Duration>)| {
        println!("{what}: {took:.2?}, others waited {}", typical(waited));
    };
    print("reading while it is checked", meanwhile(&server, Duration::ZERO, feed, |s| drop(s.create(1, 1, content))));
    let content = server.upload(1, |n| noise(n + (1 << 40)), gb * 4096);
    print("saving while it is checked", meanwhile(&server, Duration::ZERO, save, |s| drop(s.create(1, 2, content))));
    fs::remove_dir_all(&folder).unwrap();
}

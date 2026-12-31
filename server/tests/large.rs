//! A large upload must not hold up the others.

use holdall_core::parts::PART;
use holdall_core::protocol::*;
use std::fs;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

struct Server {
    folder: PathBuf,
    address: SocketAddr,
    tokens: [String; 2],
}

impl Server {
    fn start(name: &str) -> Self {
        let folder = std::env::temp_dir().join(format!("holdall-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&folder);
        let tokens = ["a", "b"].map(|name| holdall_server::devices::add(&folder, name).unwrap());
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let listener = runtime.block_on(tokio::net::TcpListener::bind("127.0.0.1:0")).unwrap();
        let address = listener.local_addr().unwrap();
        let data = folder.clone();
        thread::spawn(move || runtime.block_on(holdall_server::serve(&data, listener)));
        let server = Self { folder, address, tokens };
        // The first exchange of a device waits for the disk.
        for device in [1, 2] {
            server.exchange(device, Vec::new());
        }
        server
    }

    /// As device 1 or 2.
    fn exchange(&self, device: usize, requests: Vec<Request>) -> Vec<Response> {
        let envelope = Envelope {
            installation: [device as u8; 16],
            server: None,
            reached: None,
            next_change: 1_000_000,
            requests,
        };
        let body = postcard::to_stdvec(&envelope).unwrap();
        let mut stream = TcpStream::connect(self.address).unwrap();
        let head = format!(
            "POST /exchange HTTP/1.1\r\nhost: a\r\nconnection: close\r\nauthorization: Bearer {}\r\n\
             {PROTOCOL_HEADER}: {PROTOCOL}\r\ncontent-length: {}\r\n\r\n",
            self.tokens[device - 1],
            body.len()
        );
        stream.write_all(head.as_bytes()).unwrap();
        stream.write_all(&body).unwrap();
        let mut answer = Vec::new();
        stream.read_to_end(&mut answer).unwrap();
        assert!(answer.starts_with(b"HTTP/1.1 200"), "{}", String::from_utf8_lossy(&answer));
        let start = answer.windows(4).position(|w| w == b"\r\n\r\n").unwrap() + 4;
        let reply = zstd::decode_all(&answer[start..]).unwrap();
        match postcard::from_bytes(&reply).unwrap() {
            Reply::Ok { responses, .. } => responses,
            Reply::Halt(halt) => panic!("stopped: {halt:?}"),
        }
    }

    /// Sends new bytes and returns the content, without using it for a file.
    fn upload(&self, device: usize, bytes: impl Fn(u64) -> Vec<u8>, parts: u64) -> Content {
        let mut hasher = blake3::Hasher::new();
        (0..parts).for_each(|n| {
            hasher.update(&bytes(n));
        });
        let content = Content { hash: *hasher.finalize().as_bytes(), size: hasher.count() };
        for first in (0..parts).step_by(32) {
            let part = |n| Request::Part { content, offset: n * PART, bytes: bytes(n) };
            self.exchange(device, (first..parts.min(first + 32)).map(part).collect());
        }
        content
    }

    /// Until the server has checked the content.
    fn create(&self, device: usize, number: u64, content: Content) -> Node {
        let id = ChangeId { device: device as u32, number };
        let node = NodeId { device: device as u32, number: number as u32 };
        let name = format!("{device} {number}");
        let attributes = Attributes::default();
        let action = Action::Create { parent: ROOT, name, kind: Kind::File, content: Some(content), attributes };
        loop {
            let changes = vec![Change { id, node, action: action.clone() }];
            match self.exchange(device, vec![Request::Commit { changes }]).as_slice() {
                [Response::Results(results)] => match results.as_slice() {
                    [(_, Outcome::Done(node))] => return node.clone(),
                    [(_, Outcome::NeedContent)] => {}
                    other => panic!("unexpected {other:?}"),
                },
                other => panic!("unexpected {other:?}"),
            }
        }
    }
}

/// No part is like another.
fn noise(n: u64) -> Vec<u8> {
    let mut bytes = vec![0; PART as usize];
    blake3::Hasher::new().update(&n.to_le_bytes()).finalize_xof().fill(&mut bytes);
    bytes
}

/// What others wait for while `work` is done: how long that took, and each answer.
fn meanwhile(server: &Server, others: impl Fn(u64) + Sync, work: impl FnOnce(&Server)) -> (Duration, Vec<Duration>) {
    /// Also if something fails, or the others would go on forever.
    struct Ends<'a>(&'a AtomicBool);
    impl Drop for Ends<'_> {
        fn drop(&mut self) {
            self.0.store(true, Ordering::Relaxed);
        }
    }

    let done = AtomicBool::new(false);
    thread::scope(|s| {
        let waited = s.spawn(|| {
            let mut waited = Vec::new();
            for n in 1.. {
                if done.load(Ordering::Relaxed) {
                    break;
                }
                let start = Instant::now();
                others(n);
                waited.push(start.elapsed());
            }
            waited
        });
        let ends = Ends(&done);
        let start = Instant::now();
        work(server);
        let took = start.elapsed();
        drop(ends);
        (took, waited.join().unwrap())
    })
}

#[test]
fn others_go_on_while_a_large_upload_is_checked() {
    let server = Server::start("large");
    let content = server.upload(1, noise, 1024);
    let feed = |_| drop(server.exchange(2, vec![Request::Feed { since: 0 }]));
    let (took, waited) = meanwhile(&server, feed, |s| drop(s.create(1, 1, content)));
    // Usually hundreds. A single one may wait for a busy disk.
    assert!(waited.len() > 20, "the check took {took:?}, and others got only {} answers", waited.len());
    fs::remove_dir_all(&server.folder).unwrap();
}

/// For example `GB=4 cargo test --release -p holdall-server --test large -- --ignored --nocapture`.
#[test]
#[ignore = "takes long and only measures"]
fn others_during_a_large_check() {
    let gb: u64 = std::env::var("GB").map_or(4, |gb| gb.parse().unwrap());
    let server = Server::start("large-measured");
    let content = server.upload(1, noise, gb * 4096);
    let feed = |_| drop(server.exchange(2, vec![Request::Feed { since: 0 }]));
    let save = |n: u64| {
        let content = server.upload(2, |_| n.to_le_bytes().to_vec(), 1);
        server.create(2, n, content);
    };
    let print = |what: &str, (took, mut waited): (Duration, Vec<Duration>)| {
        waited.sort();
        let (typical, longest) = (waited[waited.len() / 2], waited[waited.len() - 1]);
        println!("{what}: {took:.2?}, others waited {typical:.1?}, at most {longest:.1?}");
    };
    print("reading while it is checked", meanwhile(&server, feed, |s| drop(s.create(1, 1, content))));
    let content = server.upload(1, |n| noise(n + (1 << 40)), gb * 4096);
    print("saving while it is checked", meanwhile(&server, save, |s| drop(s.create(1, 2, content))));
    fs::remove_dir_all(&server.folder).unwrap();
}

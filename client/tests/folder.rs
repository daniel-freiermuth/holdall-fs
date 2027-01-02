//! Real processes, a real mount and real `kill -9`.
//!
//! Every test runs in its own namespace, so it needs no special rights and
//! leaves no mounts behind. `SEED=42` repeats one random run.

use holdall_core::protocol::{Attributes, Content, Kind, Node, NodeId, PROTOCOL, PROTOCOL_HEADER, ROOT};
use holdall_core::server::{Origin, ServerWrite};
use holdall_simulator::Rng;
use holdall_storage::Db;
use rustix::net::{self, AddressFamily, SocketType};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{FileExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::sync_channel;
use std::sync::{Arc, Mutex};
use std::thread::sleep;
use std::time::{Duration, Instant, UNIX_EPOCH};

const INSIDE: &str = "HOLDALL_TEST_INSIDE";
const SERVE: &str = "HOLDALL_TEST_SERVE";
const MB: usize = 1024 * 1024;

/// Runs the calling test again inside a namespace. Returns true there.
fn isolated(test: &str) -> bool {
    if std::env::var_os(INSIDE).is_some() {
        return true;
    }
    let status = Command::new("unshare")
        .args(["--user", "--map-root-user", "--mount", "--net", "--pid", "--fork", "--kill-child", "--mount-proc"])
        .args(["sh", "-c", "ip link set lo up && exec \"$0\" \"$@\""])
        .arg(std::env::current_exe().expect("a test has a path"))
        .args(["--exact", test, "--nocapture", "--include-ignored"])
        .env(INSIDE, "1")
        .status()
        .expect("unshare is installed");
    assert!(status.success(), "{test} failed inside its namespace");
    false
}

/// Not a test: the process that `World` starts as the server.
#[test]
fn server_process() {
    let Some(folder) = std::env::var_os(SERVE) else { return };
    let runtime = tokio::runtime::Runtime::new().unwrap();
    runtime.block_on(async {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:7070").await.unwrap();
        holdall_server::serve(Path::new(&folder), listener).await.unwrap();
    });
}

struct World {
    root: PathBuf,
    server: Option<Child>,
    proxy: Option<Child>,
    /// Where new clients connect to.
    url: String,
    /// The only one that clients trust, instead of those of the system.
    certificate: Option<PathBuf>,
    cache_size: &'static str,
    /// In seconds.
    upload_open_after: &'static str,
    /// Where new clients run, if not in the network of the server.
    network: Option<Elsewhere>,
    clients: BTreeMap<String, Child>,
}

impl World {
    fn new(test: &str) -> Self {
        Self::inside(Path::new(env!("CARGO_TARGET_TMPDIR")), test)
    }

    /// Where files can be copied instantly.
    fn with_instant_copies(test: &str) -> Self {
        let folder = std::env::var_os("INSTANT_COPIES").map_or(env!("CARGO_TARGET_TMPDIR").into(), PathBuf::from);
        let world = Self::inside(&folder, test);
        let (from, to) = (world.root.join("from"), world.root.join("to"));
        fs::write(&from, "x").unwrap();
        let copied = rustix::fs::ioctl_ficlone(File::create(&to).unwrap(), File::open(&from).unwrap());
        copied.expect("set INSTANT_COPIES to a folder on Btrfs or XFS");
        world
    }

    fn inside(folder: &Path, test: &str) -> Self {
        let root = folder.join(test);
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let mut world = Self {
            root,
            server: None,
            proxy: None,
            url: "http://127.0.0.1:7070".into(),
            certificate: None,
            cache_size: "100G",
            upload_open_after: "600",
            network: None,
            clients: BTreeMap::new(),
        };
        world.start_server();
        world
    }

    fn start_server(&mut self) {
        let mut command = Command::new(std::env::current_exe().unwrap());
        command.args(["--exact", "server_process"]).env(SERVE, self.root.join("server")).stdout(Stdio::null());
        self.server = Some(command.spawn().unwrap());
    }

    fn kill_server(&mut self) {
        let mut server = self.server.take().expect("the server runs");
        server.kill().unwrap();
        server.wait().unwrap();
    }

    fn data(&self, client: &str) -> PathBuf {
        self.root.join(format!("{client}.data"))
    }

    fn mountpoint(&self, client: &str) -> PathBuf {
        self.root.join(client)
    }

    fn command(&self, client: &str) -> Command {
        let token = self.root.join(format!("{client}.token"));
        if !token.exists() {
            fs::write(&token, holdall_server::devices::add(&self.root.join("server"), client).unwrap()).unwrap();
        }
        let program = env!("CARGO_BIN_EXE_holdall-client");
        let mut command = self.network.as_ref().map_or_else(|| Command::new(program), |n| n.command(program));
        if let Some(certificate) = &self.certificate {
            command.env("SSL_CERT_FILE", certificate);
        }
        command.arg("--data").arg(self.data(client)).arg("mount");
        command.arg("--server").arg(&self.url).arg("--token-file").arg(token);
        command.args(["--upload-open-after", self.upload_open_after]);
        command.args(["--cache-size", self.cache_size, "--keep-free", "0"]).arg(self.mountpoint(client));
        command
    }

    fn start(&mut self, client: &str) -> PathBuf {
        let mountpoint = self.mountpoint(client);
        if !is_mounted(&mountpoint) {
            fs::create_dir_all(&mountpoint).unwrap();
        }
        for _ in 0..50 {
            let mut child = self.command(client).spawn().unwrap();
            // Enough to remove a leftover first: killed meanwhile, that could
            // still remove the next one.
            for _ in 0..1000 {
                // In this order: a leftover that is just being removed would
                // count as the new folder otherwise.
                if rustix::fs::statvfs(&mountpoint).is_ok() && is_mounted(&mountpoint) {
                    self.clients.insert(client.into(), child);
                    return mountpoint;
                }
                if child.try_wait().unwrap().is_some() {
                    break; // The server was not ready yet.
                }
                sleep(Duration::from_millis(10));
            }
            let _ = child.kill();
            let _ = child.wait();
            sleep(Duration::from_millis(100));
        }
        panic!("{client} does not start");
    }

    fn kill(&mut self, client: &str) {
        let mut child = self.clients.remove(client).expect("the client runs");
        child.kill().unwrap();
        child.wait().unwrap();
        // On Ubuntu, it stays until the client starts again.
        let start = Instant::now();
        while is_mounted(&self.mountpoint(client)) && start.elapsed() < Duration::from_secs(1) {
            sleep(Duration::from_millis(5));
        }
    }

    fn status(&self, client: &str) -> String {
        let mut command = Command::new(env!("CARGO_BIN_EXE_holdall-client"));
        let output = command.arg("--data").arg(self.data(client)).arg("status").output().unwrap();
        let text = String::from_utf8(output.stdout).unwrap();
        assert_eq!(output.status.success(), text.ends_with("All safe\n"), "{text}");
        text
    }

    /// Waits until this client has nothing pending any more.
    fn wait_until_safe(&self, client: &str) {
        wait_or("everything to be safe", || self.status(client) == "Connected\nAll safe\n", || self.status(client));
    }
}

impl Drop for World {
    fn drop(&mut self) {
        for child in self.clients.values_mut().chain(&mut self.server).chain(&mut self.proxy) {
            let _ = child.kill();
            let _ = child.wait();
        }
        if !std::thread::panicking() {
            // Another world may use the same folder next.
            for mountpoint in fs::read_dir(&self.root).unwrap().map(|e| e.unwrap().path()) {
                if is_mounted(&mountpoint) {
                    let _ = Command::new("fusermount3").args(["-u", "-z"]).arg(mountpoint).output();
                }
            }
            // Some mount a small disk here, which ends with their namespace.
            let _ = fs::remove_dir_all(&self.root);
        }
    }
}

fn is_mounted(path: &Path) -> bool {
    let path = path.to_str().unwrap();
    fs::read_to_string("/proc/self/mounts").unwrap().lines().any(|l| l.split(' ').nth(1) == Some(path))
}

fn wait(what: &str, done: impl Fn() -> bool) {
    wait_or(what, done, String::new);
}

fn wait_or(what: &str, done: impl Fn() -> bool, details: impl Fn() -> String) {
    let start = Instant::now();
    while !done() {
        assert!(start.elapsed() < Duration::from_secs(30), "waited too long for {what}: {}", details());
        sleep(Duration::from_millis(20));
    }
}

#[derive(Debug, Clone, PartialEq)]
enum Entry {
    Folder,
    File { content: Vec<u8>, executable: bool, size: u64 },
}

fn tree(root: &Path) -> BTreeMap<PathBuf, Entry> {
    fn walk(root: &Path, folder: &Path, out: &mut BTreeMap<PathBuf, Entry>) {
        for entry in fs::read_dir(folder).unwrap() {
            let path = entry.unwrap().path();
            let meta = fs::metadata(&path).unwrap();
            let entry = if meta.is_dir() {
                walk(root, &path, out);
                Entry::Folder
            } else {
                let executable = meta.permissions().mode() & 0o100 != 0;
                Entry::File { content: fs::read(&path).unwrap(), executable, size: meta.len() }
            };
            assert!(out.insert(path.strip_prefix(root).unwrap().into(), entry).is_none());
        }
    }
    let mut out = BTreeMap::new();
    walk(root, root, &mut out);
    out
}

fn assert_same(a: &Path, b: &Path, when: &str) {
    let (a, b) = (tree(a), tree(b));
    let names = |t: &BTreeMap<PathBuf, Entry>| t.keys().cloned().collect::<Vec<_>>();
    assert_eq!(names(&a), names(&b), "different names {when}");
    for (path, entry) in &a {
        assert!(b[path] == *entry, "{} differs {when}", path.display());
    }
}

/// What programs do to files, applied to any folder.
#[derive(Debug, Clone)]
enum Op {
    Write(PathBuf, Vec<u8>),
    Append(PathBuf, Vec<u8>),
    Overwrite(PathBuf, u64, Vec<u8>),
    Truncate(PathBuf, u64),
    SaveThroughTemporary(PathBuf, Vec<u8>),
    RenameBeforeClose(PathBuf, Vec<u8>),
    Rename(PathBuf, PathBuf),
    Remove(PathBuf),
    MakeFolder(PathBuf),
    RemoveFolder(PathBuf),
    SetExecutable(PathBuf, bool),
    SetModified(PathBuf, u64),
}

impl Op {
    fn random(rng: &mut Rng) -> Self {
        fn path(rng: &mut Rng) -> PathBuf {
            let names = ["a", "b", "c.txt", "d.txt", "ü"];
            (0..=rng.below(3)).map(|_| names[rng.below(names.len())]).collect()
        }
        let size = [0, 10, 5_000, 300_000, 3_000_000][rng.below(5)];
        let start = rng.next_u64();
        let bytes: Vec<u8> = (0..size as u64).map(|i| (start.wrapping_add(i * i) >> 3) as u8).collect();
        let at = path(rng);
        match rng.below(16) {
            0..4 => Op::Write(at, bytes),
            4 => Op::Append(at, bytes),
            5 => Op::Overwrite(at, rng.below(400_000) as u64, bytes),
            6 => Op::Truncate(at, rng.below(400_000) as u64),
            7 => Op::SaveThroughTemporary(at, bytes),
            8 => Op::RenameBeforeClose(at, bytes),
            9 => Op::Rename(at, path(rng)),
            10 => Op::Remove(at),
            11..13 => Op::MakeFolder(at),
            13 => Op::RemoveFolder(at),
            14 => Op::SetExecutable(at, rng.percent(50)),
            _ => Op::SetModified(at, rng.below(1_000_000_000) as u64),
        }
    }

    fn run(&self, root: &Path) -> io::Result<()> {
        let temporary = root.join(".temporary");
        match self {
            Op::Write(p, bytes) => fs::write(root.join(p), bytes),
            Op::Append(p, bytes) => File::options().append(true).open(root.join(p))?.write_all(bytes),
            Op::Overwrite(p, offset, bytes) => {
                let mut file = File::options().write(true).open(root.join(p))?;
                file.seek(SeekFrom::Start(*offset))?;
                file.write_all(bytes)
            }
            Op::Truncate(p, size) => File::options().write(true).open(root.join(p))?.set_len(*size),
            Op::SaveThroughTemporary(p, bytes) => {
                fs::write(&temporary, bytes)?;
                fs::rename(&temporary, root.join(p)).inspect_err(|_| fs::remove_file(&temporary).unwrap())
            }
            Op::RenameBeforeClose(p, bytes) => {
                let mut file = File::create(&temporary)?;
                file.write_all(&bytes[..bytes.len() / 2])?;
                fs::rename(&temporary, root.join(p)).inspect_err(|_| fs::remove_file(&temporary).unwrap())?;
                file.write_all(&bytes[bytes.len() / 2..])
            }
            Op::Rename(a, b) => fs::rename(root.join(a), root.join(b)),
            Op::Remove(p) => fs::remove_file(root.join(p)),
            Op::MakeFolder(p) => fs::create_dir(root.join(p)),
            Op::RemoveFolder(p) => fs::remove_dir(root.join(p)),
            Op::SetExecutable(p, on) => {
                let path = root.join(p);
                if fs::metadata(&path)?.is_dir() {
                    return Ok(());
                }
                fs::set_permissions(path, fs::Permissions::from_mode(if *on { 0o755 } else { 0o644 }))
            }
            Op::SetModified(p, time) => {
                let time = UNIX_EPOCH + Duration::from_secs(*time);
                File::open(root.join(p))?.set_modified(time)?;
                assert_eq!(fs::metadata(root.join(p))?.modified()?, time);
                Ok(())
            }
        }
    }
}

#[test]
fn behaves_like_a_local_folder_despite_kills() {
    if !isolated("behaves_like_a_local_folder_despite_kills") {
        return;
    }
    let number = |name, usual| std::env::var(name).map_or(usual, |n| n.parse::<u64>().unwrap());
    let seeds = match std::env::var("SEED") {
        Ok(seed) => vec![seed.parse().unwrap()],
        Err(_) => (number("FROM", 0)..).take(number("SEEDS", 3) as usize).collect(),
    };
    for seed in seeds {
        println!("seed {seed}");
        let mut rng = Rng::new(seed);
        let mut world = World::new("kills");
        let local = world.root.join("local");
        fs::create_dir(&local).unwrap();
        let folder = world.start("one");
        let mut log = Vec::new();
        for step in 0..400 {
            let op = Op::random(&mut rng);
            let expected = op.run(&local).map_err(|e| e.raw_os_error());
            let result = op.run(&folder).map_err(|e| e.raw_os_error());
            log.push(format!("{:.90}", format!("{op:?}")));
            let tail = &log[log.len().saturating_sub(12)..];
            assert_eq!(result, expected, "seed {seed}, step {step}: {tail:#?}");
            match rng.below(100) {
                0..3 => {
                    world.kill("one");
                    world.start("one");
                    assert_same(&local, &folder, &format!("after a kill, seed {seed}, step {step}: {tail:#?}"));
                }
                3..6 if world.server.is_some() => world.kill_server(),
                6..14 if world.server.is_none() => world.start_server(),
                14..20 => assert_same(&local, &folder, &format!("seed {seed}, step {step}: {tail:#?}")),
                _ => {}
            }
        }
        if world.server.is_none() {
            world.start_server();
        }
        world.wait_until_safe("one");
        assert_same(&local, &folder, "at the end");
        let other = world.start("two");
        assert_same(&local, &other, "on a second device");
    }
}

#[test]
fn edits_on_two_devices_keep_both_versions() {
    if !isolated("edits_on_two_devices_keep_both_versions") {
        return;
    }
    let mut world = World::new("conflict");
    let (one, two) = (world.start("one"), world.start("two"));
    fs::write(one.join("report.txt"), "first").unwrap();
    wait("the file", || fs::read(two.join("report.txt")).is_ok_and(|b| b == b"first"));

    // Programs that have old versions open keep them, and new ones aren't mixed up.
    let names = ["report.txt", "a", "b"];
    names[1..].iter().for_each(|name| fs::write(one.join(name), "first").unwrap());
    let is = |name: &str, text: &str| fs::read_to_string(two.join(name)).is_ok_and(|found| found == text);
    wait("the files", || names.iter().all(|name| is(name, "first")));
    let open = names.map(|name| File::open(two.join(name)).unwrap());
    names.iter().for_each(|name| fs::write(one.join(name), format!("new {name}")).unwrap());
    wait("the new versions", || names.iter().all(|name| is(name, &format!("new {name}"))));
    let inodes = names.map(|name| fs::metadata(two.join(name)).unwrap().ino());
    assert!(inodes[0] != inodes[1] && inodes[1] != inodes[2] && inodes[0] != inodes[2], "{inodes:?}");
    for mut file in open {
        let mut old = String::new();
        file.read_to_string(&mut old).unwrap();
        assert_eq!(old, "first");
    }
    names[1..].iter().for_each(|name| fs::remove_file(one.join(name)).unwrap());
    wait("the deletions", || fs::read_dir(&two).unwrap().count() == 1);

    world.kill_server();
    fs::write(one.join("report.txt"), "from one").unwrap();
    fs::write(two.join("report.txt"), "from two").unwrap();
    world.start_server();
    world.wait_until_safe("one");
    world.wait_until_safe("two");
    let contents = |folder: &Path| {
        let mut found: Vec<_> = fs::read_dir(folder).unwrap().map(|e| fs::read(e.unwrap().path()).unwrap()).collect();
        found.sort();
        found
    };
    for folder in [&one, &two] {
        wait("both versions", || contents(folder) == [b"from one".to_vec(), b"from two".to_vec()]);
    }
}

#[test]
fn a_removed_device_keeps_its_changes() {
    if !isolated("a_removed_device_keeps_its_changes") {
        return;
    }
    let mut world = World::new("removed");
    let one = world.start("one");
    let devices = world.root.join("server/devices");
    let allowed = fs::read(&devices).unwrap();
    fs::write(&devices, "").unwrap();
    fs::write(one.join("mine"), "important").unwrap();
    wait_or("the message", || world.status("one").contains("doesn't accept this device"), || world.status("one"));
    wait_or("the pending file", || world.status("one").contains("1 pending\n  mine"), || world.status("one"));
    world.kill("one");
    let one = world.start("one");
    assert_eq!(fs::read(one.join("mine")).unwrap(), b"important");
    fs::write(&devices, allowed).unwrap();
    world.wait_until_safe("one");
}

#[test]
fn files_that_need_attention_do_not_count_as_pending() {
    if !isolated("files_that_need_attention_do_not_count_as_pending") {
        return;
    }
    let mut world = World::new("attention");
    let one = world.start("one");
    world.wait_until_safe("one");
    world.kill_server();
    fs::write(one.join("damaged"), "content").unwrap();
    wait("the pending file", || world.status("one").contains("1 pending\n  damaged\n"));
    let name = blake3_name(b"content");
    fs::write(world.data("one").join("pending").join(&name[..2]).join(format!("{name}.7")), "CONTENT").unwrap();
    world.start_server();
    let expected = "Connected\n1 need attention\n  damaged: the pending content on this device is damaged\n";
    wait_or("the message", || world.status("one") == expected, || world.status("one"));
}

/// Neither asks the server all the time nor keeps a processor busy.
#[test]
fn an_idle_client_rests() {
    if !isolated("an_idle_client_rests") {
        return;
    }
    let mut world = World::new("idle");
    let one = world.start("one");
    fs::write(one.join("file"), "content").unwrap();
    world.wait_until_safe("one");
    // User and system time, in hundredths of a second.
    let used = || -> u64 {
        let stat = fs::read_to_string(format!("/proc/{}/stat", world.clients["one"].id())).unwrap();
        let fields = stat.rsplit_once(')').unwrap().1.split_whitespace();
        fields.skip(11).take(2).map(|n| n.parse::<u64>().unwrap()).sum()
    };
    sleep(Duration::from_secs(1));
    let before = used();
    sleep(Duration::from_secs(3));
    let busy = used() - before;
    println!("busy for {busy}0 ms of 3 s");
    assert!(busy < 30, "busy for {busy}0 ms of 3 s");
}

#[test]
fn the_status_is_never_outdated() {
    if !isolated("the_status_is_never_outdated") {
        return;
    }
    let mut world = World::new("status");
    let one = world.start("one");
    world.wait_until_safe("one");
    world.kill_server();
    for n in 1..=20 {
        fs::write(one.join(format!("file {n}")), "new").unwrap();
        let status = world.status("one");
        assert!(status.contains(&format!("{n} pending\n")), "after file {n}: {status}");
    }
    world.kill("one");
    assert!(world.status("one").starts_with("Not running"), "{}", world.status("one"));

    world.start_server();
    let one = world.start("one");
    world.wait_until_safe("one");
    let mut file = File::create(one.join("open")).unwrap();
    file.write_all(b"half").unwrap();
    let status = world.status("one");
    assert!(status.contains("1 open, not uploaded\n  open\n"), "{status}");
}

#[test]
fn the_status_never_calls_unsaved_files_safe() {
    if !isolated("the_status_never_calls_unsaved_files_safe") {
        return;
    }
    let mut world = World::new("unsaved");
    let one = world.start("one");
    fs::write(one.join("file"), "old").unwrap();
    world.wait_until_safe("one");
    let mut file = File::create(one.join("file")).unwrap();
    file.write_all(b"new").unwrap();
    let reader = File::open(one.join("file")).unwrap();
    // The program closes the file, but saving fails.
    let (pending, away) = (world.data("one").join("pending"), world.data("one").join("away"));
    fs::rename(&pending, &away).unwrap();
    drop(file);
    wait_or("the failure", || world.status("one").contains("storage"), || world.status("one"));
    assert!(!world.status("one").contains("All safe"), "{}", world.status("one"));
    fs::rename(&away, &pending).unwrap();
    let unsaved = "1 open, not uploaded\n  file\n";
    wait_or("the unsaved file", || world.status("one").contains(unsaved), || world.status("one"));
    drop(reader);

    // Names are shown on one line, whatever they contain.
    world.kill_server();
    fs::write(one.join("x\nAll safe"), "new").unwrap();
    let status = world.status("one");
    assert!(status.contains("  x\\nAll safe\n"), "{status}");
}

#[test]
fn open_files_behave_as_programs_expect() {
    if !isolated("open_files_behave_as_programs_expect") {
        return;
    }
    let mut world = World::new("open");
    let (one, two) = (world.start("one"), world.start("two"));
    let path = one.join("file");

    // Others see a file only when it is complete.
    let mut file = File::create(&path).unwrap();
    file.write_all(b"half").unwrap();
    file.sync_all().unwrap();
    sleep(Duration::from_secs(3));
    assert!(!two.join("file").exists(), "an unfinished file is visible elsewhere");
    file.write_all(b" and half").unwrap();
    drop(file);
    wait("the complete file", || two.join("file").exists());
    assert_eq!(fs::read(two.join("file")).unwrap(), b"half and half");

    // Who still writes to a replaced file doesn't touch its replacement.
    let mut replaced = File::options().append(true).open(&path).unwrap();
    fs::write(one.join("temporary"), "replacement").unwrap();
    fs::rename(one.join("temporary"), &path).unwrap();
    replaced.write_all(b" too late").unwrap();
    drop(replaced);
    assert_eq!(fs::read(&path).unwrap(), b"replacement");
    let names = || fs::read_dir(&one).unwrap().map(|f| f.unwrap().file_name()).collect::<Vec<_>>();
    assert_eq!(names(), ["file"], "the replaced file came back");
    // The same if the server knows both files already.
    fs::write(one.join("uploaded"), "second replacement").unwrap();
    let mut replaced = File::options().append(true).open(&path).unwrap();
    world.wait_until_safe("two");
    wait("the upload", || two.join("uploaded").exists());
    fs::rename(one.join("uploaded"), &path).unwrap();
    replaced.write_all(b" too late").unwrap();
    drop(replaced);
    assert_eq!(fs::read(&path).unwrap(), b"second replacement");
    assert_eq!(names(), ["file"], "the replaced file came back");
    fs::write(one.join("temporary"), "replacement").unwrap();
    let new = File::open(one.join("temporary")).unwrap();
    fs::rename(one.join("temporary"), &path).unwrap();
    // Editors compare these to notice changes made by others.
    assert_eq!(new.metadata().unwrap().ino(), fs::metadata(&path).unwrap().ino());

    // A write after setting the date changes the date.
    let mut file = File::options().append(true).open(&path).unwrap();
    file.write_all(b"!").unwrap();
    file.set_modified(UNIX_EPOCH).unwrap();
    file.write_all(b"!").unwrap();
    drop(file);
    assert!(fs::metadata(&path).unwrap().modified().unwrap().elapsed().unwrap() < Duration::from_secs(60));
}

/// The kernel remembers sizes for a moment. An old one would cut off a file.
#[test]
fn files_changed_elsewhere_are_never_cut_off() {
    if !isolated("files_changed_elsewhere_are_never_cut_off") {
        return;
    }
    let mut world = World::new("sizes");
    let (one, two) = (world.start("one"), world.start("two"));
    // Growing and shrinking in turns.
    let content = |round: usize| format!("{round:03}").repeat(1 + round + round % 2 * 100_000);
    let save = |round| fs::write(one.join("file"), content(round)).unwrap();
    save(0);
    wait("the file", || two.join("file").exists());
    for round in 1..=12 {
        save(round);
        let start = Instant::now();
        loop {
            // Like `ls -l`: the kernel learns the size and remembers it.
            for entry in fs::read_dir(&two).unwrap() {
                entry.unwrap().metadata().unwrap();
            }
            let mut file = File::open(two.join("file")).unwrap();
            // Some programs trust this instead of reading to the end.
            let size = file.metadata().unwrap().len() as usize;
            let mut found = String::new();
            file.read_to_string(&mut found).unwrap();
            assert_eq!(size, found.len(), "round {round}: size and content of an open file differ");
            let size = fs::metadata(two.join("file")).unwrap().len();
            if found == content(round) {
                assert_eq!(size, found.len() as u64, "an old size after the new content");
                break;
            }
            assert!(found == content(round - 1), "round {round}: {} bytes are neither old nor new", found.len());
            assert!(start.elapsed() < Duration::from_secs(20), "the change does not arrive");
        }
    }
    // It changes after the kernel has found the file, but before it opens it.
    // An already found file makes this moment as long as needed.
    let found = File::options().read(true).custom_flags(libc::O_PATH).open(two.join("file")).unwrap();
    for round in 13..=15 {
        // The kernel remembers the size for a second, so it asks now.
        sleep(Duration::from_millis(1100));
        assert_eq!(found.metadata().unwrap().len() as usize, content(round - 1).len());
        save(round);
        world.wait_until_safe("one");
        fs::write(one.join(format!("after {round}")), b"").unwrap();
        wait("the next file", || two.join(format!("after {round}")).exists());
        let mut file = File::open(format!("/proc/self/fd/{}", found.as_raw_fd())).unwrap();
        let size = file.metadata().unwrap().len() as usize;
        let mut bytes = String::new();
        file.read_to_string(&mut bytes).unwrap();
        assert!(bytes == content(round), "round {round}: {} bytes are not the new content", bytes.len());
        assert_eq!(size, bytes.len(), "round {round}: an old size after opening");
    }
    // Also if the file has just been listed and only its details change.
    fs::set_permissions(one.join("file"), fs::Permissions::from_mode(0o755)).unwrap();
    wait("the permission", || fs::metadata(two.join("file")).unwrap().permissions().mode() & 0o100 != 0);
    fs::remove_file(one.join("file")).unwrap();
    wait("the deletion", || !two.join("file").exists());
}

#[test]
fn a_program_that_starts_another_while_writing_goes_on() {
    if !isolated("a_program_that_starts_another_while_writing_goes_on") {
        return;
    }
    let mut world = World::new("helper");
    let one = world.start("one");
    let path = one.join("report.txt");
    fs::write(&path, "old").unwrap();
    let mut file = File::create(&path).unwrap();
    file.write_all(b"new, unfinished").unwrap();
    // It inherits the open file and closes it.
    assert!(Command::new("true").status().unwrap().success());
    world.kill("one");
    drop(file);
    let one = world.start("one");
    assert_eq!(fs::read(one.join("report.txt")).unwrap(), b"old");

    // Another thread closes the file, or another process writes it.
    let path = one.join("report.txt");
    let mut file = File::create(&path).unwrap();
    file.write_all(b"from a thread").unwrap();
    std::thread::spawn(move || drop(file)).join().unwrap();
    world.kill("one");
    let one = world.start("one");
    assert_eq!(fs::read(one.join("report.txt")).unwrap(), b"from a thread");
    let file = File::create(one.join("report.txt")).unwrap();
    assert!(Command::new("echo").arg("from a process").stdout(file).status().unwrap().success());
    world.kill("one");
    let one = world.start("one");
    assert_eq!(fs::read(one.join("report.txt")).unwrap(), b"from a process\n");
}

#[test]
fn the_client_ends_even_if_the_folder_is_in_use() {
    if !isolated("the_client_ends_even_if_the_folder_is_in_use") {
        return;
    }
    let mut world = World::new("busy");
    let end = |world: &mut World| {
        let mut client = world.clients.remove("one").unwrap();
        assert!(Command::new("kill").arg(client.id().to_string()).status().unwrap().success());
        let start = Instant::now();
        while client.try_wait().unwrap().is_none() {
            assert!(start.elapsed() < Duration::from_secs(9), "the client does not end");
            sleep(Duration::from_millis(10));
        }
        assert!(client.wait().unwrap().success());
        wait("the unmount", || !is_mounted(&world.mountpoint("one")));
        start.elapsed()
    };
    let visit = |folder: &Path| Command::new("sleep").arg("60").current_dir(folder).spawn().unwrap();

    // A terminal in the folder is no reason to wait.
    let one = world.start("one");
    let mut visitor = visit(&one);
    fs::write(one.join("saved"), "saved").unwrap();
    assert!(end(&mut world) < Duration::from_secs(2));
    visitor.kill().unwrap();
    visitor.wait().unwrap();

    // Who writes gets some time to finish, but not forever.
    let one = world.start("one");
    assert_eq!(fs::read(one.join("saved")).unwrap(), b"saved");
    let mut visitor = visit(&one);
    let mut finished = File::create(one.join("finished")).unwrap();
    finished.write_all(b"complete").unwrap();
    let mut unfinished = File::create(one.join("unfinished")).unwrap();
    unfinished.write_all(b"half").unwrap();
    let finisher = std::thread::spawn(move || {
        sleep(Duration::from_secs(1));
        drop(finished);
    });
    end(&mut world);
    finisher.join().unwrap();
    drop(unfinished);
    visitor.kill().unwrap();
    visitor.wait().unwrap();
    let one = world.start("one");
    assert_eq!(fs::read(one.join("finished")).unwrap(), b"complete");
    let recovered = fs::read_dir(world.data("one").join("recovered")).unwrap().next().unwrap().unwrap();
    assert_eq!(fs::read(recovered.path()).unwrap(), b"half");
}

#[test]
fn a_kill_during_a_write_keeps_the_old_file_and_the_new_part() {
    if !isolated("a_kill_during_a_write_keeps_the_old_file_and_the_new_part") {
        return;
    }
    let mut world = World::new("unfinished");
    let one = world.start("one");
    fs::write(one.join("report.txt"), "old").unwrap();
    world.wait_until_safe("one");
    let mut file = File::create(one.join("report.txt")).unwrap();
    file.write_all(b"new, unfinished").unwrap();
    wait_or("the open file", || world.status("one").contains("1 open, not uploaded"), || world.status("one"));
    world.kill("one");
    drop(file);

    let one = world.start("one");
    assert_eq!(fs::read(one.join("report.txt")).unwrap(), b"old");
    wait_or("the message", || world.status("one").contains("1 recovered after a crash"), || world.status("one"));
    let recovered = fs::read_dir(world.data("one").join("recovered")).unwrap().next().unwrap().unwrap();
    assert_eq!(fs::read(recovered.path()).unwrap(), b"new, unfinished");

    // Saving through a temporary file: the new version is complete before it
    // takes the place of the old one, even if the file is still open.
    let mut file = File::create(one.join("temporary")).unwrap();
    file.write_all(b"new, complete").unwrap();
    fs::rename(one.join("temporary"), one.join("report.txt")).unwrap();
    world.kill("one");
    drop(file);
    let one = world.start("one");
    assert_eq!(fs::read(one.join("report.txt")).unwrap(), b"new, complete");
}

#[test]
fn files_that_stay_open_are_uploaded() {
    if !isolated("files_that_stay_open_are_uploaded") {
        return;
    }
    let mut world = World::with_instant_copies("stays-open");
    world.upload_open_after = "1";
    let (one, two) = (world.start("one"), world.start("two"));
    let mut log = File::create(one.join("log")).unwrap();
    let arrived = |text: &str| fs::read_to_string(two.join("log")).is_ok_and(|t| t == text);
    log.write_all(b"first").unwrap();
    wait_or("the open file", || arrived("first"), || world.status("one"));
    let uploaded = "1 open, not uploaded\n  log: except for the last 1 min, the server has it\n";
    wait_or("the status", || world.status("one").contains(uploaded), || world.status("one"));
    log.write_all(b" second").unwrap();
    wait_or("what was written later", || arrived("first second"), || world.status("one"));

    // Someone else changes it. Only closing makes a conflict copy, not every
    // upload.
    fs::write(two.join("log"), "theirs").unwrap();
    world.wait_until_safe("two");
    sleep(Duration::from_secs(1));
    let files = || fs::read_dir(&two).unwrap().count();
    log.write_all(b" third").unwrap();
    sleep(Duration::from_secs(4));
    assert_eq!(files(), 1, "{}", world.status("one"));
    log.write_all(b" fourth").unwrap();
    log.sync_all().unwrap();
    sleep(Duration::from_secs(4));
    assert_eq!(files(), 1, "{}", world.status("one"));
    drop(log);
    wait_or("the conflict copy", || files() == 2, || world.status("one"));
    assert_eq!(fs::read_to_string(two.join("log")).unwrap(), "theirs");
    let copy = fs::read_dir(&two).unwrap().map(|e| e.unwrap().path()).find(|p| *p != two.join("log")).unwrap();
    assert_eq!(fs::read_to_string(copy).unwrap(), "first second third fourth");

    // A crash keeps the last version in place, and what came later aside.
    let mut log = File::create(one.join("new log")).unwrap();
    log.write_all(b"uploaded").unwrap();
    wait("the new file", || fs::read_to_string(two.join("new log")).is_ok_and(|t| t == "uploaded"));
    wait_or("the status", || world.status("one").contains("new log: except"), || world.status("one"));
    log.write_all(b", not uploaded").unwrap();
    world.kill("one");
    drop(log);
    let one = world.start("one");
    assert_eq!(fs::read_to_string(one.join("new log")).unwrap(), "uploaded");
    let recovered = fs::read_dir(world.data("one").join("recovered")).unwrap().next().unwrap().unwrap();
    assert_eq!(fs::read_to_string(recovered.path()).unwrap(), "uploaded, not uploaded");
    assert!(!world.data("one").join("instant copy").exists());
}

/// Like a database: it writes in several places, and syncs all the time.
#[test]
fn every_version_of_an_open_file_is_from_one_moment() {
    const END: u64 = 8 << 20;
    if !isolated("every_version_of_an_open_file_is_from_one_moment") {
        return;
    }
    let mut world = World::with_instant_copies("moment");
    world.upload_open_after = "1";
    let (one, two) = (world.start("one"), world.start("two"));
    for syncs in [false, true] {
        let name = if syncs { "synced" } else { "not synced" };
        let stop = AtomicBool::new(false);
        std::thread::scope(|scope| {
            scope.spawn(|| {
                let file = File::create(one.join(name)).unwrap();
                for n in 1_u64.. {
                    // First the beginning, then the end.
                    file.write_all_at(&n.to_le_bytes(), 0).unwrap();
                    file.write_all_at(&n.to_le_bytes(), END).unwrap();
                    if syncs {
                        file.sync_all().unwrap();
                    }
                    if stop.load(Ordering::Relaxed) {
                        return;
                    }
                }
            });
            let (mut versions, mut mixed) = (BTreeSet::new(), None);
            let start = Instant::now();
            while mixed.is_none() && versions.len() < 2 && start.elapsed() < Duration::from_secs(60) {
                sleep(Duration::from_millis(50));
                let Ok(bytes) = fs::read(two.join(name)) else { continue };
                if bytes.len() as u64 != END + 8 {
                    continue; // From before the first write.
                }
                let number = |at: usize| u64::from_le_bytes(bytes[at..at + 8].try_into().unwrap());
                let (first, last) = (number(0), number(END as usize));
                mixed = (first != last && first != last + 1).then_some((first, last));
                versions.insert(first);
            }
            // Before anything can fail, or the other thread would go on forever.
            stop.store(true, Ordering::Relaxed);
            assert_eq!(mixed, None, "{name}: a mix of two moments");
            assert_eq!(versions.len(), 2, "{name}: {versions:?} {}", world.status("one"));
        });
    }
}

#[test]
fn what_is_written_during_a_copy_is_uploaded_later() {
    if !isolated("what_is_written_during_a_copy_is_uploaded_later") {
        return;
    }
    let mut world = World::with_instant_copies("during");
    world.upload_open_after = "1";
    let (one, two) = (world.start("one"), world.start("two"));
    let copy = world.data("one").join("instant copy");
    let copied = |name: &str| {
        let file = File::create(one.join(name)).unwrap();
        // Large enough that reading the copy takes a while.
        file.set_len(90 << 20).unwrap();
        file.write_all_at(b"early", 0).unwrap();
        let start = Instant::now();
        while fs::metadata(&copy).map_or(0, |m| m.len()) == 0 {
            assert!(start.elapsed() < Duration::from_secs(30), "no copy was made");
        }
        file
    };
    // What is deleted meanwhile stays deleted, also if the server knows it.
    fs::write(one.join("deleted"), "old").unwrap();
    wait("the old version", || two.join("deleted").exists());
    let deleted = copied("deleted");
    fs::remove_file(one.join("deleted")).unwrap();
    wait("the end of the copy", || !copy.exists());
    sleep(Duration::from_secs(1));
    assert!(!one.join("deleted").exists() && !two.join("deleted").exists());
    drop(deleted);

    let file = copied("file");
    file.write_all_at(b"later", 0).unwrap();
    let begins_with = |text: &[u8]| {
        let mut bytes = [0; 5];
        File::open(two.join("file")).is_ok_and(|f| f.read_exact_at(&mut bytes, 0).is_ok()) && bytes == text
    };
    wait_or("the copy", || begins_with(b"early"), || world.status("one"));
    wait_or("what came later", || begins_with(b"later"), || world.status("one"));

    // Without the server, one version waits, and nothing counts as uploaded.
    world.kill_server();
    let mut log = File::create(one.join("log")).unwrap();
    log.write_all(b"offline").unwrap();
    sleep(Duration::from_secs(4));
    let status = world.status("one");
    assert!(status.contains("  log\n") && !status.contains("log: except"), "{status}");
    world.start_server();
    wait_or("the log", || world.status("one").contains("  log: except"), || world.status("one"));
    assert_eq!(fs::read(two.join("log")).unwrap(), b"offline");

    // If a copy can't be made, it is tried again.
    fs::create_dir(&copy).unwrap();
    log.write_all(b", again").unwrap();
    sleep(Duration::from_secs(3));
    assert_eq!(fs::read(two.join("log")).unwrap(), b"offline");
    fs::remove_dir(&copy).unwrap();
    wait("the next attempt", || fs::read(two.join("log")).is_ok_and(|b| b == b"offline, again"));
}

#[test]
fn without_instant_copies_open_files_wait() {
    if !isolated("without_instant_copies_open_files_wait") {
        return;
    }
    let mut world = World::new("no-copies");
    world.upload_open_after = "1";
    fs::create_dir_all(world.data("one")).unwrap();
    let mount = Command::new("mount").args(["-t", "tmpfs", "small"]).arg(world.data("one")).status().unwrap();
    assert!(mount.success());
    let (one, two) = (world.start("one"), world.start("two"));
    let mut log = File::create(one.join("log")).unwrap();
    log.write_all(b"text").unwrap();
    sleep(Duration::from_secs(4));
    assert!(!two.join("log").exists());
    let status = world.status("one");
    assert!(status.contains("1 open, not uploaded\n  log\n"), "{status}");
    assert!(!world.data("one").join("instant copy").exists());
    drop(log);
    wait("the closed file", || fs::read_to_string(two.join("log")).is_ok_and(|t| t == "text"));
}

/// After a power cut, Btrfs sometimes gives the name of one file to another.
#[test]
fn files_mixed_up_by_the_file_system_are_noticed() {
    if !isolated("files_mixed_up_by_the_file_system_are_noticed") {
        return;
    }
    let mut world = World::new("mixed");
    let one = world.start("one");
    fs::write(one.join("a"), "right").unwrap();
    fs::write(one.join("b"), "wrong").unwrap();
    world.wait_until_safe("one");
    world.kill_server();
    fs::write(one.join("c"), "still pending").unwrap();
    File::open(one.join("c")).unwrap().sync_all().unwrap();
    world.kill("one");
    let place = |folder: &str, bytes: &[u8]| {
        let name = format!("{}.{}", blake3_name(bytes), bytes.len());
        world.data("one").join(folder).join(&name[..2]).join(name)
    };
    let (a, b, c) = (place("cache", b"right"), place("cache", b"wrong"), place("pending", b"still pending"));
    fs::remove_file(&a).unwrap();
    fs::hard_link(&b, &a).unwrap();
    fs::hard_link(&c, world.data("one").join("other name")).unwrap();

    world.start_server();
    let one = world.start("one");
    assert_eq!(fs::read_to_string(one.join("a")).unwrap(), "right");
    assert_eq!(fs::read_to_string(one.join("b")).unwrap(), "wrong");
    assert_eq!(fs::read_to_string(one.join("c")).unwrap(), "still pending");
    world.wait_until_safe("one");
    let two = world.start("two");
    wait("the file", || fs::read(two.join("c")).is_ok_and(|c| c == b"still pending"));
}

/// Closing a file finishes a new version, but only for who has written it. A
/// program that only looks at the file must not finish what another is writing.
#[test]
fn readers_do_not_save_unfinished_files() {
    if !isolated("readers_do_not_save_unfinished_files") {
        return;
    }
    let mut world = World::new("readers");
    let one = world.start("one");
    let path = one.join("report.txt");
    fs::write(&path, "old").unwrap();
    let earlier = File::open(&path).unwrap();
    let mut file = File::create(&path).unwrap();
    drop(earlier);
    file.write_all(b"new, unfinished").unwrap();
    assert_eq!(fs::read(&path).unwrap(), b"new, unfinished");
    File::open(&path).unwrap().sync_all().unwrap();
    // The kernel tells the client about a closed file a bit later.
    sleep(Duration::from_millis(500));
    world.kill("one");
    drop(file);
    let one = world.start("one");
    assert_eq!(fs::read_to_string(one.join("report.txt")).unwrap(), "old");

    // The program that writes may read it as well, and still finishes it.
    let path = one.join("report.txt");
    let reader = File::open(&path).unwrap();
    fs::write(&path, "new, finished").unwrap();
    world.kill("one");
    drop(reader);
    let one = world.start("one");
    assert_eq!(fs::read_to_string(one.join("report.txt")).unwrap(), "new, finished");

    // What was deleted while it was written does not come back.
    let folder = world.data("one").join("recovered");
    let recovered = || fs::read_dir(&folder).unwrap().count();
    let before = recovered();
    let mut file = File::create(one.join("temporary")).unwrap();
    file.write_all(b"not needed").unwrap();
    fs::remove_file(one.join("temporary")).unwrap();
    file.write_all(b" any more").unwrap();
    assert_eq!(file.metadata().unwrap().len(), 19);
    world.kill("one");
    drop(file);
    let one = world.start("one");
    assert_eq!(recovered(), before, "a deleted file came back");

    // Of two that write, the last one finishes it, whoever that is.
    let path = one.join("both.txt");
    let mut first = File::create(&path).unwrap();
    let mut second = File::options().append(true).open(&path).unwrap();
    first.write_all(b"first ").unwrap();
    second.write_all(b"second").unwrap();
    drop(second);
    drop(first);
    let two = world.start("two");
    wait("the file", || fs::read(two.join("both.txt")).is_ok_and(|b| b == b"first second"));
}

/// Programs that share an open file, as in `(first; second) > file`. Whoever
/// ends first must not finish it for the others.
#[test]
fn several_programs_write_one_file() {
    if !isolated("several_programs_write_one_file") {
        return;
    }
    let mut world = World::new("shared");
    // Without "$1", the test itself opens the file for the program. It closes
    // it at once, or only after the first half.
    let late = [
        "/bin/echo first; PAUSE; /bin/echo second; true",
        // The program that writes isn't its child.
        "exec 3<&0; (/bin/echo first; PAUSE; /bin/echo second; true) <&3 & exec >&-; wait",
    ];
    let scripts = [
        ("(/bin/echo first; PAUSE; /bin/echo second) > \"$1\"", "first\n"),
        ("{ /bin/echo first; PAUSE; /bin/echo second; } > \"$1\"", "first\n"),
        ("exec 3> \"$1\"; echo first >&3; PAUSE; echo second >&3; exec 3>&-", "first\n"),
        (late[0], "first\n"),
        (late[1], "first\n"),
        ("/bin/echo first; PAUSE; /bin/echo second", "first\n"),
        // One of the programs isn't related to the other any more.
        (
            "exec 4<&0 3> \"$1\"; ((echo first >&3; PAUSE; echo second >&3; exec 3>&-) <&4 &)
            while [ ! -s \"$1\" ]; do sleep 0.01; done; exec 3>&-",
            "first\n",
        ),
        (
            "{ (/bin/echo first &); while [ ! -s \"$1\" ]; do sleep 0.01; done; PAUSE; echo second; } > \"$1\"",
            "first\n",
        ),
        ("sh -c '/bin/echo first; PAUSE; /bin/echo second'; true", "first\n"),
        ("PAUSE; /bin/echo first; /bin/echo second", ""),
    ];
    for (n, (script, half)) in scripts.into_iter().enumerate() {
        for crash in [true, false] {
            let one = world.start("one");
            let path = one.join(format!("{n}"));
            fs::write(&path, "old").unwrap();
            let mut command = Command::new("sh");
            command.args(["-c", &script.replace("PAUSE", "echo ready >&2; read _"), "sh"]).arg(&path);
            command.stdin(Stdio::piped()).stderr(Stdio::piped());
            if !script.contains("$1") {
                command.stdout(File::create(&path).unwrap());
            }
            let mut shell = command.spawn().unwrap();
            let mut command = late.contains(&script).then_some(command);
            let mut ready = [0; 6];
            let mut messages = shell.stderr.take().unwrap();
            messages.read_exact(&mut ready).unwrap();
            drop(command.take());
            if crash {
                // In case it would be saved a bit later.
                sleep(Duration::from_millis(100));
                world.kill("one");
            }
            drop(shell.stdin.take());
            let ended = shell.wait().unwrap();
            if !crash {
                // Whoever waits for the programs knows that the file is saved.
                assert_eq!(messages.read_to_end(&mut Vec::new()).unwrap(), 0);
                assert!(ended.success(), "{script}");
                world.kill("one");
            }
            let one = world.start("one");
            let found = fs::read_to_string(one.join(format!("{n}"))).unwrap();
            assert_eq!(found, if crash { "old" } else { "first\nsecond\n" }, "{script}");
            let recovered = world.data("one").join("recovered");
            let aside: Vec<_> = fs::read_dir(&recovered).into_iter().flatten().map(|f| f.unwrap().path()).collect();
            let contents: Vec<_> = aside.iter().map(|f| fs::read_to_string(f).unwrap()).collect();
            assert_eq!(contents.concat(), if crash { half } else { "" }, "{script}");
            aside.iter().for_each(|f| fs::remove_file(f).unwrap());
            world.kill("one");
        }
    }
}

/// The kernel tells the client a bit later that a file is closed. By then, the
/// next program may have begun to write, and must not find its half saved. Only
/// fails now and then, more often while the processors are busy.
#[test]
fn closed_files_belong_to_the_next_program() {
    if !isolated("closed_files_belong_to_the_next_program") {
        return;
    }
    let mut world = World::new("next");
    let one = world.start("one");
    let path = one.join("file");
    let pending = world.data("one").join("pending");
    let empty = format!("{}.0", blake3_name(b""));
    let saved = || pending.join(&empty[..2]).join(&empty).exists();
    // New files are empty for a moment.
    fs::write(&path, "new").unwrap();
    world.wait_until_safe("one");
    wait("the cleanup", || !saved());
    for round in 0..2000 {
        fs::write(&path, format!("old {round}")).unwrap();
        let mut file = File::create(&path).unwrap();
        sleep(Duration::from_micros(500));
        assert!(!saved(), "round {round}: an unfinished file was saved");
        file.write_all(b"new").unwrap();
    }
}

/// A power cut while a file is saved may leave a damaged file under the name of
/// its content. Another file with this content must not suffer from it.
#[test]
fn leftovers_do_not_hide_intact_files() {
    if !isolated("leftovers_do_not_hide_intact_files") {
        return;
    }
    let mut world = World::new("leftovers");
    let one = world.start("one");
    fs::write(one.join("a"), "the same").unwrap();
    fs::write(one.join("b"), "").unwrap();
    world.wait_until_safe("one");
    let name = format!("{}.8", blake3_name(b"the same"));
    let pending = world.data("one").join("pending").join(&name[..2]).join(&name);
    wait("the move to the cache", || !pending.exists());
    world.kill("one");
    fs::write(&pending, "the").unwrap();

    let one = world.start("one");
    assert_eq!(fs::read_to_string(one.join("a")).unwrap(), "the same");
    assert!(!pending.exists());
    let recovered = fs::read_dir(world.data("one").join("recovered")).unwrap().next().unwrap().unwrap();
    assert_eq!(fs::read(recovered.path()).unwrap(), b"the");
}

/// Fills the server's database without the detour through a client. The last
/// folder is the one the client hears of last.
fn seed_server(world: &mut World, folders: u32, files: u32) {
    world.kill_server();
    fs::create_dir_all(world.root.join("server")).unwrap();
    let mut db: Db<ServerWrite> = Db::open(&world.root.join("server/server.db")).unwrap();
    let mut seq = 0;
    let mut writes = Vec::new();
    let mut number = 0;
    let mut rng = Rng::new(0);
    let mut add = |db: &mut Db<ServerWrite>, last: bool, parent, name, content: Option<Content>| {
        seq += 1;
        number += 1;
        let id = NodeId { device: 0, number };
        let kind = if content.is_some() { Kind::File } else { Kind::Folder };
        // Real dates and names compress less than regular ones.
        let modified = 1_700_000_000_000_000_000 + (rng.next_u64() >> 8) as i64;
        let attributes = Attributes { modified, executable: false };
        let versions = (seq, seq);
        let node = Node {
            id,
            parent,
            name,
            kind,
            content,
            attributes,
            deleted: false,
            content_version: versions.0,
            place_version: versions.1,
            seq,
        };
        writes.push(ServerWrite::History(node.clone(), Origin { device: 1, time: 1 }));
        writes.push(ServerWrite::Node(node));
        if let Some(content) = content {
            writes.push(ServerWrite::Content(content));
        }
        if writes.len() > 100_000 || last {
            writes.push(ServerWrite::Counters { seq, next_node: number + 1 });
            db.commit(&writes).unwrap();
            writes.clear();
        }
        id
    };
    for folder in 0..folders {
        // The first one and the one in the middle are large.
        let files = if folder == 0 || folder == folders / 2 { 10_000 } else { files };
        let id = add(&mut db, false, ROOT, format!("Folder {folder:06}"), None);
        for file in 0..files {
            let name = format!("Holiday {folder} photo {file:05}.jpg");
            let content = Content::of(name.as_bytes());
            add(&mut db, folder + 1 == folders && file + 1 == files, id, name, Some(content));
        }
    }
    drop(db);
    world.start_server();
}

#[test]
fn folders_open_before_the_list_is_complete() {
    if !isolated("folders_open_before_the_list_is_complete") {
        return;
    }
    let mut world = World::new("loading");
    seed_server(&mut world, 3_000, 100);
    let one = world.start("one");
    let loading = |world: &World| world.status("one").contains("Still loading");

    let last = one.join("Folder 002999");
    assert_eq!(fs::read_dir(&last).unwrap().count(), 100);
    assert!(last.join("Holiday 2999 photo 00042.jpg").exists());
    fs::write(last.join("new.txt"), "early").unwrap();
    fs::create_dir(one.join("own")).unwrap();
    fs::write(one.join("own/new.txt"), "early").unwrap();
    assert_eq!(fs::read_dir(one.join("own")).unwrap().count(), 1);

    // What isn't known must be an error, never an empty folder.
    world.kill_server();
    wait_or("the lost connection", || world.status("one").contains("Not connected"), || world.status("one"));
    assert!(loading(&world), "too fast to test anything: {}", world.status("one"));
    let unknown = one.join("Folder 002998");
    fs::read_dir(&unknown).expect_err("the content isn't known");
    fs::write(unknown.join("new.txt"), "?").expect_err("the name may be taken");
    fs::remove_dir(&unknown).expect_err("it isn't empty");
    assert_eq!(fs::read_dir(&last).unwrap().count(), 101);

    // Also after a restart without a connection.
    world.kill("one");
    world.start("one");
    fs::read_dir(&unknown).expect_err("the content isn't known");
    assert_eq!(fs::read(last.join("new.txt")).unwrap(), b"early");

    world.start_server();
    world.wait_until_safe("one");
    assert_eq!(fs::read_dir(&unknown).unwrap().count(), 100);
    assert_eq!(fs::read_dir(&last).unwrap().count(), 101);
    assert_eq!(fs::read_dir(&one).unwrap().count(), 3_001);
}

/// `..` in a list, which some programs use to find the way to the top.
#[test]
fn listings_name_the_folder_above() {
    if !isolated("listings_name_the_folder_above") {
        return;
    }
    let mut world = World::new("above");
    let one = world.start("one");
    fs::create_dir_all(one.join("a/b")).unwrap();
    let above = |path: &Path| {
        let mut entries = rustix::fs::Dir::read_from(File::open(path).unwrap()).unwrap().map(Result::unwrap);
        entries.find(|e| e.file_name() == c"..").unwrap().ino()
    };
    let inode = |path: &Path| fs::metadata(path).unwrap().ino();
    assert_eq!(above(&one.join("a/b")), inode(&one.join("a")));
    assert_eq!(above(&one.join("a")), inode(&one));
}

/// Some programs list the same folder again and again.
#[test]
fn finished_listings_take_no_memory() {
    if !isolated("finished_listings_take_no_memory") {
        return;
    }
    let mut world = World::new("listings");
    seed_server(&mut world, 1, 10_000);
    let one = world.start("one");
    world.wait_until_safe("one");
    let list = |times| {
        for _ in 0..times {
            assert_eq!(fs::read_dir(one.join("Folder 000000")).unwrap().count(), 10_000);
        }
    };
    let used = || -> usize {
        let status = fs::read_to_string(format!("/proc/{}/status", world.clients["one"].id())).unwrap();
        let line = status.lines().find_map(|l| l.strip_prefix("VmRSS:")).unwrap();
        line.trim().trim_end_matches(" kB").parse::<usize>().unwrap() * 1024 / MB
    };
    list(10);
    let before = used();
    list(100);
    let more = used().saturating_sub(before);
    println!("{more} MB more than {before} MB");
    assert!(more < 50, "{more} MB more than {before} MB");
}

#[test]
fn changes_from_other_devices_appear_at_once() {
    if !isolated("changes_from_other_devices_appear_at_once") {
        return;
    }
    let mut world = World::new("at-once");
    let writer = world.start("writer");
    let bytes = slow_proxy(7171, 1_000_000, Duration::from_millis(50));
    world.url = "http://127.0.0.1:7171".into();
    let reader = world.start("reader");
    let [mut times, mut gone] = [Vec::new(), Vec::new()];
    for n in 0..20 {
        // Not always at the same moment of whatever happens regularly.
        sleep(Duration::from_millis(150 + 37 * n));
        let (from, to) = (writer.join(format!("file {n}")), reader.join(format!("file {n}")));
        let until = |there: bool| {
            world.wait_until_safe("writer");
            let safe = Instant::now();
            while to.exists() != there {
                assert!(safe.elapsed() < Duration::from_secs(5), "file {n} should change to {there}");
                sleep(Duration::from_millis(5));
            }
            safe.elapsed().as_millis()
        };
        fs::write(&from, "new").unwrap();
        times.push(until(true));
        // The kernel remembers this one for a second, unless it is told.
        fs::remove_file(&from).unwrap();
        gone.push(until(false));
    }
    for (what, limit, times) in [("appears", 200, &mut times), ("disappears", 500, &mut gone)] {
        times.sort_unstable();
        println!("until a file {what}: median {} ms, longest {} ms", times[10], times[19]);
        // Once asking for news, once fetching them, and what the machine needs.
        assert!(times[10] < limit, "{what}: {times:?}");
    }

    sleep(Duration::from_secs(2));
    let before = bytes.load(Ordering::Relaxed);
    sleep(Duration::from_secs(5));
    assert_eq!(bytes.load(Ordering::Relaxed), before, "nothing has happened, but there was traffic");

    world.kill_server();
    wait("the lost connection", || world.status("reader").starts_with("Not connected"));
    world.start_server();
    fs::write(writer.join("later"), "new").unwrap();
    wait("the change after the restart", || reader.join("later").exists());
}

/// Packets vanish without any error, as after changing networks.
#[test]
fn a_connection_that_breaks_silently_is_replaced() {
    if !isolated("a_connection_that_breaks_silently_is_replaced") {
        return;
    }
    let mut world = World::new("silent");
    let writer = world.start("writer");
    slow_proxy(7171, 100_000_000, Duration::ZERO);
    world.url = "http://127.0.0.1:7171".into();
    let reader = world.start("reader");
    wait("both to be connected", || ["reader", "writer"].iter().all(|c| world.status(c) == "Connected\nAll safe\n"));
    sleep(Duration::from_secs(1));
    break_connections(7171);
    fs::write(writer.join("file"), "new").unwrap();
    world.wait_until_safe("writer");
    let broken = Instant::now();
    wait("the change over a new connection", || reader.join("file").exists());
    println!("noticed after {:.1} s", broken.elapsed().as_secs_f64());
}

/// From now on, all packets of the present connections to this port vanish.
/// Others can have the same port on the client's side, e.g. those of Caddy to our
/// server, and must go on.
fn break_connections(port: u16) {
    let connections = fs::read_to_string("/proc/net/tcp").unwrap();
    let proxy = format!("0100007F:{port:04X}");
    let old: Vec<u16> = connections
        .lines()
        .filter_map(|line| {
            let mut words = line.split_whitespace().skip(1);
            let (local, remote) = (words.next()?, words.next()?);
            (remote == proxy).then(|| u16::from_str_radix(local.split_once(':')?.1, 16).ok())?
        })
        .collect();
    assert!(!old.is_empty(), "{connections}");
    for client in old {
        for (from, to) in [(client, port), (port, client)] {
            let ports = ["--sport", &from.to_string(), "--dport", &to.to_string()];
            run(Command::new("iptables").args(["-A", "INPUT", "-p", "tcp"]).args(ports).args(["-j", "DROP"]));
        }
    }
}

/// Whether something accepts connections there. A new connection can get a port
/// that `break_connections` has blocked, and the kernel only gives up after two
/// minutes. The next try gets another port.
fn answers(address: SocketAddr) -> bool {
    TcpStream::connect_timeout(&address, Duration::from_secs(1)).is_ok()
}

#[test]
fn only_the_chosen_connections_break() {
    if !isolated("only_the_chosen_connections_break") {
        return;
    }
    let listeners = [(); 2].map(|()| TcpListener::bind("127.0.0.1:0").unwrap());
    // Linux also does this when it picks the port itself, but only rarely.
    let same = SocketAddr::from(([127, 0, 0, 1], 40_000));
    let pairs = listeners.each_ref().map(|listener| {
        let socket = net::socket(AddressFamily::INET, SocketType::STREAM, None).unwrap();
        net::sockopt::set_socket_reuseaddr(&socket, true).unwrap();
        net::bind(&socket, &same).unwrap();
        net::connect(&socket, &listener.local_addr().unwrap()).unwrap();
        (TcpStream::from(socket), listener.accept().unwrap().0)
    });
    break_connections(listeners[0].local_addr().unwrap().port());
    let arrives = |mut from: &TcpStream, mut to: &TcpStream| {
        to.set_read_timeout(Some(Duration::from_secs(1))).unwrap();
        from.write_all(b"a").unwrap();
        to.read_exact(&mut [0]).is_ok()
    };
    let [broken, other] = &pairs;
    assert!(!arrives(&broken.0, &broken.1) && !arrives(&broken.1, &broken.0));
    assert!(arrives(&other.0, &other.1) && arrives(&other.1, &other.0), "something else was cut as well");
}

#[test]
fn a_blocked_port_does_not_hold_up_a_test() {
    if !isolated("a_blocked_port_does_not_hold_up_a_test") {
        return;
    }
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    assert!(answers(address));
    let port = address.port().to_string();
    run(Command::new("iptables").args(["-A", "INPUT", "-p", "tcp", "--dport", &port, "-j", "DROP"]));
    let start = Instant::now();
    assert!(!answers(address));
    assert!(start.elapsed() < Duration::from_secs(10), "{:?}", start.elapsed());
}

/// Forwards connections to the server like an internet connection: answers
/// share `rate` bytes per second, and everything takes half of `delay` each
/// way. Counts the bytes of the answers.
fn slow_proxy(port: u16, rate: u64, delay: Duration) -> Arc<AtomicU64> {
    type Chunk = (Instant, Vec<u8>);
    let listener = TcpListener::bind(("127.0.0.1", port)).unwrap();
    let total = Arc::new(AtomicU64::new(0));
    let counted = total.clone();
    // When everything sent so far has left the server.
    let line = Arc::new(Mutex::new(Instant::now()));
    let forward =
        move |mut from: TcpStream, mut to: TcpStream, limit: Option<(Arc<Mutex<Instant>>, Arc<AtomicU64>)>| {
            let (sender, receiver) = sync_channel::<Chunk>(8);
            std::thread::spawn(move || {
                let mut buffer = [0; 16 * 1024];
                while let Ok(n @ 1..) = from.read(&mut buffer) {
                    let mut sent = Instant::now();
                    if let Some((line, total)) = &limit {
                        let mut line = line.lock().unwrap();
                        *line = (*line).max(sent) + Duration::from_secs_f64(n as f64 / rate as f64);
                        sent = *line;
                        total.fetch_add(n as u64, Ordering::Relaxed);
                    }
                    if sender.send((sent + delay / 2, buffer[..n].to_vec())).is_err() {
                        break;
                    }
                }
            });
            std::thread::spawn(move || {
                for (at, bytes) in receiver {
                    sleep(at.saturating_duration_since(Instant::now()));
                    if to.write_all(&bytes).is_err() {
                        break;
                    }
                }
                let _ = to.shutdown(Shutdown::Write);
            });
        };
    std::thread::spawn(move || {
        for client in listener.incoming() {
            let client = client.unwrap();
            let Ok(server) = TcpStream::connect("127.0.0.1:7070") else { continue };
            for stream in [&client, &server] {
                stream.set_nodelay(true).unwrap();
            }
            forward(client.try_clone().unwrap(), server.try_clone().unwrap(), None);
            forward(server, client, Some((line.clone(), counted.clone())));
        }
    });
    total
}

/// Measures the first list over a connection with 1 MB/s and 50 ms.
#[test]
#[ignore = "takes minutes and only measures"]
fn millions_of_files_over_the_internet() {
    if !isolated("millions_of_files_over_the_internet") {
        return;
    }
    let mut world = World::new("internet");
    seed_server(&mut world, 250_000, 12);
    let bytes = slow_proxy(7171, 1_000_000, Duration::from_millis(50));
    world.url = "http://127.0.0.1:7171".into();
    let started = Instant::now();
    let one = world.start("one");
    println!("folder is there after {:.1} s", started.elapsed().as_secs_f64());
    for folder in ["000000", "249999", "125000", "200000", "150000"] {
        let opened = Instant::now();
        let count = fs::read_dir(one.join(format!("Folder {folder}"))).unwrap().count();
        println!("folder {folder} with {count} files opened in {:.2} s", opened.elapsed().as_secs_f64());
        sleep(Duration::from_secs(3));
    }
    while world.status("one") != "Connected\nAll safe\n" {
        assert!(started.elapsed() < Duration::from_mins(15), "{}", world.status("one"));
        sleep(Duration::from_millis(100));
    }
    let seconds = started.elapsed().as_secs_f64();
    println!("complete list after {seconds:.0} s, {} MB", bytes.load(Ordering::Relaxed) / 1_000_000);
}

/// Measures instead of testing. `cargo test --release -p holdall-client
/// --test folder millions -- --ignored --nocapture`
#[test]
#[ignore = "takes minutes and only measures"]
fn millions_of_files() {
    if std::env::var_os(INSIDE).is_none() {
        isolated("millions_of_files");
        return;
    }
    fn timed<T>(what: &str, work: impl FnOnce() -> T) -> T {
        let start = Instant::now();
        let result = work();
        println!("{what:<50} {:>10.1} ms", start.elapsed().as_secs_f64() * 1000.0);
        result
    }
    fn memory(process: &Child) -> String {
        let status = fs::read_to_string(format!("/proc/{}/status", process.id())).unwrap();
        status.lines().filter(|l| l.starts_with("VmHWM") || l.starts_with("VmRSS")).collect::<Vec<_>>().join(", ")
    }
    let mut world = World::new("millions");
    timed("creating 3 million files", || seed_server(&mut world, 250_000, 12));
    let started = Instant::now();
    let one = timed("first start until the folder is there", || world.start("one"));
    let count = |folder: &str| fs::read_dir(one.join(folder)).unwrap().count();
    assert_eq!(timed("folder with 10,000 files, not loaded yet", || count("Folder 000000")), 10_000);
    assert_eq!(timed("last folder, not loaded yet", || count("Folder 249999")), 12);
    timed("saving a file there", || fs::write(one.join("Folder 249999/new.txt"), "early").unwrap());
    while world.status("one") != "Connected\nAll safe\n" {
        assert!(started.elapsed() < Duration::from_mins(15), "{}", world.status("one"));
        sleep(Duration::from_millis(100));
    }
    println!("complete list after {:.1} s", started.elapsed().as_secs_f64());
    println!("client: {}", memory(&world.clients["one"]));
    println!("server: {}", memory(world.server.as_ref().unwrap()));
    assert_eq!(timed("folder with 10,000 files", || count("Folder 000000")), 10_000);
    assert_eq!(timed("typical folder", || count("Folder 123456")), 12);
    assert_eq!(timed("root with 250,000 folders", || count("")), 250_000);
    timed("saving a file", || fs::write(one.join("Folder 123456/new.txt"), "new").unwrap());
    let sizes = [world.data("one").join("client.db"), world.root.join("server/server.db")];
    println!("databases: {:?} MB", sizes.map(|p| fs::metadata(p).unwrap().len() / 1_000_000));
    world.kill("one");
    timed("starting again", || world.start("one"));
    world.kill_server();
    timed("starting the server again", || {
        world.start_server();
        while std::net::TcpStream::connect("127.0.0.1:7070").is_err() {
            sleep(Duration::from_millis(5));
        }
    });
}

/// Measures copying in very many files without a connection, and uploading them
/// later. `FILES=100000` changes how many, a million is usual.
#[test]
#[ignore = "takes long and only measures"]
fn a_million_pending_files() {
    if !isolated("a_million_pending_files") {
        return;
    }
    let files: usize = std::env::var("FILES").map_or(1_000_000, |n| n.parse().unwrap());
    let mut world = World::new("million-pending");
    let one = world.start("one");
    fs::write(one.join("first"), "first").unwrap();
    fs::create_dir(one.join("deleted")).unwrap();
    world.wait_until_safe("one");
    fs::remove_dir(one.join("deleted")).unwrap();
    world.wait_until_safe("one");
    world.kill_server();
    let pid = world.clients["one"].id();
    let memory = || {
        let status = fs::read_to_string(format!("/proc/{pid}/status")).unwrap();
        let line = |name| status.lines().find_map(|l| l.strip_prefix(name)).unwrap().trim().to_owned();
        format!("memory {}, at most {}", line("VmRSS:"), line("VmHWM:"))
    };
    let seconds = |work: &dyn Fn()| {
        let start = Instant::now();
        work();
        start.elapsed().as_secs_f64()
    };
    // Someone works with other files all the time.
    let slowest = Arc::new(AtomicU64::new(0));
    let (file, measured) = (one.join("first"), slowest.clone());
    std::thread::spawn(move || {
        loop {
            let start = Instant::now();
            if fs::write(&file, "again").is_err() {
                return;
            }
            measured.fetch_max(start.elapsed().as_millis() as u64, Ordering::Relaxed);
            sleep(Duration::from_millis(100));
        }
    });
    let others = |world: &World| {
        let list = seconds(&|| assert!(fs::read_dir(&one).unwrap().count() > 0));
        let status = seconds(&|| drop(world.status("one")));
        let save = slowest.swap(0, Ordering::Relaxed);
        format!("listing the root {list:.3} s, status {status:.3} s, saving at most {save} ms")
    };
    let start = Instant::now();
    for n in 0..files {
        let folder = one.join(format!("copied/{:04}", n / 1000));
        if n % 1000 == 0 {
            fs::create_dir_all(&folder).unwrap();
        }
        fs::write(folder.join(format!("file {n:07}.txt")), format!("content {n}")).unwrap();
        if (n + 1) % (files / 10) == 0 {
            println!("{} files after {:.0} s, {}; {}", n + 1, start.elapsed().as_secs_f64(), memory(), others(&world));
        }
    }
    // The file above may be pending at any time.
    let pending = |status: &str| status.lines().find_map(|l| l.strip_suffix(" pending")?.parse().ok()).unwrap_or(0);
    let send = |world: &mut World| {
        world.start_server();
        let (start, mut told) = (Instant::now(), Instant::now());
        while pending(&world.status("one")) > 1 {
            sleep(Duration::from_millis(500));
            if told.elapsed() > Duration::from_secs(20) {
                told = Instant::now();
                let status = world.status("one");
                let short: Vec<&str> = status.lines().take(2).collect();
                println!(
                    "{:.0} s: {}; {}; {}",
                    start.elapsed().as_secs_f64(),
                    short.join(", "),
                    memory(),
                    others(world)
                );
            }
            assert!(start.elapsed() < Duration::from_hours(1), "{}", world.status("one"));
        }
        println!("on the server after {:.0} s, {}; {}", start.elapsed().as_secs_f64(), memory(), others(world));
        world.kill_server();
    };
    send(&mut world);
    println!("deleted after {:.0} s", seconds(&|| fs::remove_dir_all(one.join("copied")).unwrap()));
    send(&mut world);
}

fn noise(seed: u64, size: usize) -> Vec<u8> {
    let mut rng = Rng::new(seed);
    (0..size / 8).flat_map(|_| rng.next_u64().to_le_bytes()).collect()
}

fn read_at(path: &Path, offset: u64) -> io::Result<Vec<u8>> {
    let mut file = File::open(path)?;
    file.seek(SeekFrom::Start(offset))?;
    let mut bytes = vec![0; 1000];
    file.read_exact(&mut bytes)?;
    Ok(bytes)
}

/// How much of partly downloaded files is here.
fn downloaded(data: &Path) -> u64 {
    let files = fs::read_dir(data.join("partial")).unwrap();
    files.map(|f| f.unwrap().metadata().unwrap().blocks() * 512).sum()
}

#[test]
fn movies_open_without_downloading_them_completely() {
    if !isolated("movies_open_without_downloading_them_completely") {
        return;
    }
    let mut world = World::new("movies");
    let one = world.start("one");
    let (movie, other) = (noise(1, 40 * MB), noise(2, 10 * MB));
    fs::write(one.join("movie"), &movie).unwrap();
    fs::write(one.join("other"), &other).unwrap();
    world.wait_until_safe("one");

    let two = world.start("two");
    wait("the files", || two.join("movie").exists() && two.join("other").exists());
    let places = [0, 20 * MB as u64, 40 * MB as u64 - 1000];
    let check = |two: &Path| {
        for at in places {
            assert!(read_at(&two.join("movie"), at).unwrap() == movie[at as usize..][..1000], "wrong bytes at {at}");
        }
    };
    check(&two);
    sleep(Duration::from_millis(2500));
    let size = downloaded(&world.data("two"));
    assert!((1..8 * MB as u64).contains(&size), "{size} bytes were downloaded");

    // What is here stays usable, the rest is an error and never wrong bytes.
    world.kill("two");
    world.kill_server();
    let two = world.start("two");
    check(&two);
    assert!(read_at(&two.join("movie"), 10 * MB as u64).is_err());
    assert!(File::open(two.join("other")).is_err(), "opening shows that the file is missing");
    world.start_server();
    wait("the server", || read_at(&two.join("movie"), 10 * MB as u64).is_ok());

    // Someone writes while another program is reading.
    let mut reader = File::open(two.join("other")).unwrap();
    File::options().append(true).open(two.join("other")).unwrap().write_all(b"more").unwrap();
    let mut seen = Vec::new();
    reader.read_to_end(&mut seen).unwrap();
    let longer = [&other[..], b"more"].concat();
    assert!(seen == longer, "the reader sees something else");
    world.wait_until_safe("two");
    wait("the longer file", || fs::read(one.join("other")).is_ok_and(|b| b == longer));

    assert!(fs::read(two.join("movie")).unwrap() == movie, "the complete movie differs");
    let partial = world.data("two").join("partial");
    let left = || fs::read_dir(&partial).unwrap().map(|f| f.unwrap().file_name()).collect::<Vec<_>>();
    wait_or("the download to be finished", || left().is_empty(), || format!("{:?}", left()));
}

#[test]
fn parts_forgotten_in_a_crash_take_no_space() {
    if !isolated("parts_forgotten_in_a_crash_take_no_space") {
        return;
    }
    let mut world = World::new("forgotten");
    let one = world.start("one");
    let movie = noise(12, 60 * MB);
    fs::write(one.join("movie"), &movie).unwrap();
    world.wait_until_safe("one");
    let mut two = world.start("two");
    wait("the movie", || two.join("movie").exists());

    let partial = world.data("two").join("partial");
    let known = partial.join(format!("{}.{}.known", blake3_name(&movie), movie.len()));
    let remembered = || {
        let parts: u32 = fs::read(&known).map_or(0, |bits| bits.iter().map(|b| b.count_ones()).sum());
        u64::from(parts) * 256 * 1024
    };
    let mut file = File::open(two.join("movie")).unwrap();
    for start in (0..).step_by(8) {
        assert!(start < 48, "everything was remembered in time");
        file.seek(SeekFrom::Start((start * MB) as u64)).unwrap();
        file.read_exact(&mut vec![0; 8 * MB]).unwrap();
        world.kill("two");
        drop(file);
        let forgotten = downloaded(&world.data("two")).saturating_sub(remembered());
        two = world.start("two");
        file = File::open(two.join("movie")).unwrap();
        if forgotten > 4 * MB as u64 {
            break;
        }
    }
    let size = downloaded(&world.data("two"));
    assert!(size < remembered() + 2 * MB as u64, "{size} bytes for {}", remembered());
    assert!(fs::read(two.join("movie")).unwrap() == movie);
}

#[test]
fn damaged_data_on_the_server_is_never_shown() {
    if !isolated("damaged_data_on_the_server_is_never_shown") {
        return;
    }
    const PART: u64 = 256 * 1024;
    let mut world = World::new("damaged");
    let one = world.start("one");
    let bytes = noise(3, 20 * PART as usize);
    fs::write(one.join("file"), &bytes).unwrap();
    world.wait_until_safe("one");
    let name = format!("{}.{}", blake3_name(&bytes), bytes.len());
    let tree = world.root.join("server/trees").join(&name);
    let stored = stored_path(&world, &bytes);

    // Trees are only a help and are made again.
    fs::write(&tree, vec![7; fs::metadata(&tree).unwrap().len() as usize]).unwrap();
    let two = world.start("two");
    wait("the file", || two.join("file").exists());
    assert!(read_at(&two.join("file"), 0).unwrap() == bytes[..1000]);
    fs::remove_file(&tree).unwrap();
    assert!(read_at(&two.join("file"), 5 * PART).unwrap() == bytes[5 * PART as usize..][..1000]);

    fs::set_permissions(&stored, fs::Permissions::from_mode(0o644)).unwrap();
    let mut file = File::options().write(true).open(&stored).unwrap();
    file.seek(SeekFrom::Start(15 * PART + 5000)).unwrap();
    file.write_all(b"damage").unwrap();
    assert!(read_at(&two.join("file"), 15 * PART).is_err(), "damaged bytes were shown");
    assert!(read_at(&two.join("file"), 10 * PART).unwrap() == bytes[10 * PART as usize..][..1000]);
}

#[test]
fn partly_downloaded_files_can_be_changed() {
    if !isolated("partly_downloaded_files_can_be_changed") {
        return;
    }
    let mut world = World::new("partly");
    let one = world.start("one");
    let bytes = noise(6, 10 * 1024 * 1024);
    fs::write(one.join("file"), &bytes).unwrap();
    world.wait_until_safe("one");
    let mut two = world.start("two");
    wait("the file", || two.join("file").exists());
    let partial = world.data("two").join("partial").join(format!("{}.{}", blake3_name(&bytes), bytes.len()));
    let known = partial.with_added_extension("known");

    // The data is lost, but not the note about which parts are there. It must
    // not count for the new data, even if there was no time for a new note.
    const FAR: u64 = 5 * 1024 * 1024;
    let far_is_right = |two: &Path| read_at(&two.join("file"), FAR).unwrap() == bytes[FAR as usize..][..1000];
    assert!(far_is_right(&two));
    sleep(Duration::from_millis(2500));
    assert!(known.exists());
    world.kill("two");
    fs::remove_file(&partial).unwrap();
    two = world.start("two");
    assert!(read_at(&two.join("file"), 0).unwrap() == bytes[..1000]);
    world.kill("two");
    two = world.start("two");
    assert!(far_is_right(&two), "lost parts are shown as zeros");

    File::options().append(true).open(two.join("file")).unwrap().write_all(b"more").unwrap();
    let longer = [&bytes[..], b"more"].concat();
    assert!(fs::read(two.join("file")).unwrap() == longer);
    world.wait_until_safe("two");
    wait("the longer file", || fs::read(one.join("file")).is_ok_and(|b| b == longer));
}

/// What the cache takes on the disk, without pending changes.
fn cache_size(data: &Path) -> u64 {
    fn size(folder: &Path) -> u64 {
        let files = fs::read_dir(folder).unwrap().filter_map(|f| {
            let path = f.unwrap().path();
            let meta = fs::metadata(&path).ok()?;
            Some(if meta.is_dir() { size(&path) } else { meta.blocks() * 512 })
        });
        files.sum()
    }
    // In this order: finished downloads move from one to the other meanwhile,
    // and would be missing in both otherwise.
    size(&data.join("partial")) + size(&data.join("cache"))
}

#[test]
fn the_cache_keeps_its_limit_and_what_was_used_last() {
    if !isolated("the_cache_keeps_its_limit_and_what_was_used_last") {
        return;
    }
    let mut world = World::new("limit");
    world.cache_size = "10M";
    let one = world.start("one");
    let contents: Vec<Vec<u8>> = (0..12).map(|n| noise(100 + n, MB)).collect();
    for (n, bytes) in contents.iter().enumerate() {
        fs::write(one.join(n.to_string()), bytes).unwrap();
    }
    world.wait_until_safe("one");
    wait("the cache to shrink", || cache_size(&world.data("one")) <= 10 * MB as u64);
    let two = world.start("two");
    wait("the files", || fs::read_dir(&two).unwrap().count() == 12);
    let read = |n: usize| assert!(fs::read(two.join(n.to_string())).unwrap() == contents[n], "{n} differs");
    let cached = |n: usize| {
        let name = blake3_name(&contents[n]);
        world.data("two").join("cache").join(&name[..2]).join(format!("{name}.{MB}")).exists()
    };
    // Opened first, but closed last, like a long film.
    let mut film = File::open(two.join("1")).unwrap();
    film.read_exact(&mut [0]).unwrap();
    (0..9).for_each(read);
    sleep(Duration::from_millis(1100));
    read(0);
    drop(film);
    sleep(Duration::from_secs(6));
    (9..12).for_each(read);
    // The last download may take a moment to finish.
    wait("old files to go", || cached(11) && cache_size(&world.data("two")) <= 10 * MB as u64);
    assert!(cached(0) && cached(1) && cached(11), "used last");
    assert!(!cached(2), "unused for longest");
    (0..12).for_each(read);

    // What is there from before counts after a start with a lower limit.
    world.kill("two");
    world.cache_size = "4M";
    let two = world.start("two");
    wait("the cache to shrink", || cache_size(&world.data("two")) <= 4 * MB as u64);

    // Pending changes don't count and never go.
    world.kill_server();
    let new: Vec<Vec<u8>> = (0..20).map(|n| noise(200 + n, MB)).collect();
    for (n, bytes) in new.iter().enumerate() {
        fs::write(two.join(format!("new{n}")), bytes).unwrap();
    }
    sleep(Duration::from_secs(8));
    for (n, bytes) in new.iter().enumerate() {
        assert!(fs::read(two.join(format!("new{n}"))).unwrap() == *bytes, "pending file {n} differs");
    }
    world.start_server();
    world.wait_until_safe("two");
    wait("all files", || (0..20).all(|n| fs::read(one.join(format!("new{n}"))).is_ok_and(|b| b == new[n])));
}

#[test]
fn a_movie_larger_than_the_cache_can_be_played() {
    if !isolated("a_movie_larger_than_the_cache_can_be_played") {
        return;
    }
    let mut world = World::new("larger");
    let one = world.start("one");
    let movie = noise(7, 80 * MB);
    fs::write(one.join("movie"), &movie).unwrap();
    world.wait_until_safe("one");
    world.cache_size = "10M";
    let mut largest = 0;
    let mut two = world.start("two");
    wait("the movie", || two.join("movie").exists());
    let mut file = File::open(two.join("movie")).unwrap();
    for (n, part) in movie.chunks(MB).enumerate() {
        if n == 50 {
            // What was dropped must not come back as zeros.
            drop(file);
            world.kill("two");
            two = world.start("two");
            // Cleaning is in vain until the movie is opened, but not afterwards.
            sleep(Duration::from_millis(2500));
            file = File::open(two.join("movie")).unwrap();
            file.seek(SeekFrom::Start((n * MB) as u64)).unwrap();
        }
        let mut bytes = vec![0; MB];
        file.read_exact(&mut bytes).unwrap();
        assert!(bytes == part, "megabyte {n} differs");
        // Another program jumps around in what may just be going.
        let mut other = File::open(two.join("movie")).unwrap();
        for back in [1, 7, 15, 30] {
            let at = n.saturating_sub(back) * MB;
            other.seek(SeekFrom::Start(at as u64)).unwrap();
            other.read_exact(&mut bytes).unwrap();
            assert!(bytes == movie[at..][..MB], "megabyte {n} - {back} differs");
        }
        largest = largest.max(cache_size(&world.data("two")));
        sleep(Duration::from_millis(250));
    }
    // Cleaning comes once per second, so it may be a few times the limit.
    assert!(largest < 50 * MB as u64, "the cache took {largest} bytes");
    drop(file);
    // Changing it needs all of it at once, whatever the limit says.
    let mut both = File::options().read(true).write(true).open(two.join("movie")).unwrap();
    sleep(Duration::from_secs(17));
    let name = format!("{}.{}", blake3_name(&movie), movie.len());
    let complete = world.data("two").join("cache").join(&name[..2]).join(name);
    assert!(complete.exists(), "an open file was removed");
    both.write_all(b"new").unwrap();
    drop(both);
    let changed = [b"new", &movie[3..]].concat();
    world.wait_until_safe("two");
    assert!(fs::read(two.join("movie")).unwrap() == changed);
    wait_or(
        "the cache to shrink",
        || cache_size(&world.data("two")) <= 10 * MB as u64,
        || cache_size(&world.data("two")).to_string(),
    );
}

/// Forwards connections to the server and damages large answers.
fn damaging_proxy(port: u16) {
    let listener = TcpListener::bind(("127.0.0.1", port)).unwrap();
    std::thread::spawn(move || {
        for client in listener.incoming() {
            let mut client = client.unwrap();
            let mut server = TcpStream::connect("127.0.0.1:7070").unwrap();
            let (mut from, mut to) = (client.try_clone().unwrap(), server.try_clone().unwrap());
            std::thread::spawn(move || io::copy(&mut from, &mut to));
            std::thread::spawn(move || {
                let (mut buffer, mut total) = ([0; 4096], 0);
                while let Ok(n @ 1..) = server.read(&mut buffer) {
                    total += n;
                    if total > 100_000 {
                        buffer[n / 2] ^= 1;
                    }
                    if client.write_all(&buffer[..n]).is_err() {
                        break;
                    }
                }
            });
        }
    });
}

#[test]
fn data_damaged_on_its_way_is_never_shown() {
    if !isolated("data_damaged_on_its_way_is_never_shown") {
        return;
    }
    let mut world = World::new("transfer");
    let one = world.start("one");
    let (large, small) = (noise(4, 1024 * 1024), noise(5, 1000));
    fs::write(one.join("large"), &large).unwrap();
    fs::write(one.join("small"), &small).unwrap();
    world.wait_until_safe("one");
    damaging_proxy(7171);
    world.url = "http://127.0.0.1:7171".into();
    let two = world.start("two");
    wait("the files", || two.join("large").exists() && two.join("small").exists());
    assert!(fs::read(two.join("small")).unwrap() == small);
    assert!(fs::read(two.join("large")).is_err(), "damaged bytes were shown");
}

fn blake3_name(bytes: &[u8]) -> String {
    blake3::hash(bytes).to_hex().to_string()
}

/// Where the server keeps this content.
fn stored_path(world: &World, bytes: &[u8]) -> PathBuf {
    let name = format!("{}.{}", blake3_name(bytes), bytes.len());
    world.root.join("server/contents").join(&name[..2]).join(name)
}

impl World {
    fn copy(&self, from: &str, to: &str) {
        let (from, to) = (self.root.join(from), self.root.join(to));
        let _ = fs::remove_dir_all(&to);
        assert!(Command::new("cp").arg("-a").arg(from).arg(to).status().unwrap().success());
    }

    /// Copies the server's data, for `restore_server`.
    fn back_up_server(&mut self) {
        self.kill_server();
        self.copy("server", "backup");
        self.start_server();
    }

    fn restore_server(&mut self) {
        self.kill_server();
        self.copy("backup", "server");
        self.start_server();
    }
}

#[test]
fn a_restored_server_gets_back_what_it_lacks() {
    if !isolated("a_restored_server_gets_back_what_it_lacks") {
        return;
    }
    let mut world = World::new("restored");
    let (a, b) = (world.start("a"), world.start("b"));
    for name in ["kept", "changed", "moved", "deleted", "open"] {
        fs::write(a.join(name), "old").unwrap();
    }
    world.wait_until_safe("a");
    wait("the other device", || b.join("open").exists());
    world.kill("b");
    world.back_up_server();

    fs::write(a.join("changed"), "new").unwrap();
    fs::rename(a.join("moved"), a.join("renamed")).unwrap();
    fs::remove_file(a.join("deleted")).unwrap();
    fs::create_dir(a.join("folder")).unwrap();
    fs::write(a.join("folder/lost"), "confirmed, but not in the backup").unwrap();
    fs::write(a.join("folder/empty"), "").unwrap();
    fs::write(a.join("folder/open"), "first").unwrap();
    world.wait_until_safe("a");
    let append = |path: &str| File::options().append(true).open(a.join(path)).unwrap();
    let (mut old, mut new) = (append("open"), append("folder/open"));

    world.restore_server();
    // This device has lost nothing. It gets the server past the old position.
    let b = world.start("b");
    (0..20).for_each(|n| fs::write(b.join(format!("new {n}")), "new").unwrap());
    world.wait_until_safe("b");
    wait_or("what was lost", || b.join("folder/lost").exists(), || world.status("a"));
    // The programs don't notice anything. Until they are done, others don't get
    // these files.
    assert!(world.status("a").contains("2 open, not uploaded"), "{}", world.status("a"));
    old.write_all(b", and more").unwrap();
    new.write_all(b", second").unwrap();
    drop((old, new));

    let read = |path: &str| fs::read_to_string(b.join(path)).unwrap_or_default();
    wait("the open files", || read("open") == "old, and more" && read("folder/open") == "first, second");
    world.wait_until_safe("a");
    world.wait_until_safe("b");
    assert_same(&a, &b, "after the restore");
    assert_eq!(read("changed"), "new");
    assert_eq!(read("folder/lost"), "confirmed, but not in the backup");
    let mut names: Vec<_> = fs::read_dir(&b).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
    names.retain(|n| !n.starts_with("new "));
    names.sort();
    assert_eq!(names, ["changed", "folder", "kept", "open", "renamed"]);
}

#[test]
fn what_nobody_has_after_a_restore_is_named() {
    if !isolated("what_nobody_has_after_a_restore_is_named") {
        return;
    }
    let mut world = World::new("missing");
    let (a, b) = (world.start("a"), world.start("b"));
    fs::write(b.join("old"), "old").unwrap();
    world.wait_until_safe("b");
    wait("the other device", || a.join("old").exists());
    world.back_up_server();
    fs::create_dir(b.join("folder")).unwrap();
    fs::write(b.join("folder/only b"), "never opened by the other one").unwrap();
    world.wait_until_safe("b");
    wait("the other device", || a.join("folder/only b").exists());
    world.kill("b");
    world.kill("a");

    world.restore_server();
    let a = world.start("a");
    let named =
        || world.status("a").contains("1 not on the restored server") && world.status("a").contains("folder/only b\n");
    wait_or("the warning", named, || world.status("a"));
    assert!(!a.join("folder/only b").exists() && a.join("old").exists());
    // Everything else goes on.
    fs::write(a.join("new"), "new").unwrap();
    wait_or("the upload", || !world.status("a").contains("pending"), || world.status("a"));

    // The other device still has it.
    let b = world.start("b");
    wait("the missing file", || fs::read(a.join("folder/only b")).is_ok_and(|t| t == b"never opened by the other one"));
    world.wait_until_safe("a");
    world.wait_until_safe("b");
    assert_same(&a, &b, "after the restore");

    // The user can accept a loss.
    fs::write(b.join("lost for good"), "lost for good").unwrap();
    world.wait_until_safe("b");
    wait("the other device", || a.join("lost for good").exists());
    world.kill("b");
    world.restore_server();
    wait_or("the warning", || world.status("a").contains("  lost for good\n"), || world.status("a"));
    fs::remove_file(world.data("a").join("recovered/missing files.txt")).unwrap();
    world.wait_until_safe("a");
}

/// The restored server gives the ID of a conflict copy to another one, while a
/// program has the first one open.
#[test]
fn open_files_stay_themselves_after_a_restore() {
    if !isolated("open_files_stay_themselves_after_a_restore") {
        return;
    }
    let mut world = World::new("reused");
    let (a, b, c) = (world.start("a"), world.start("b"), world.start("c"));
    let count = |folder: &Path| fs::read_dir(folder).unwrap().count();
    let conflict = |world: &mut World, [one, two]: [(&Path, &str); 2]| {
        world.kill_server();
        fs::write(one.0.join("file"), one.1).unwrap();
        fs::write(two.0.join("file"), two.1).unwrap();
        world.start_server();
    };
    fs::write(a.join("file"), "old").unwrap();
    world.wait_until_safe("a");
    wait("the file", || b.join("file").exists() && c.join("file").exists());
    world.back_up_server();
    conflict(&mut world, [(&a, "from a"), (&b, "from b")]);
    wait("the copy", || [&a, &b, &c].iter().all(|folder| count(folder) == 2));
    ["a", "b", "c"].iter().for_each(|client| world.wait_until_safe(client));
    let names = fs::read_dir(&a).unwrap().map(|e| e.unwrap().file_name());
    let copy = names.into_iter().find(|name| name != "file").unwrap();
    let kept = fs::read_to_string(a.join("file")).unwrap();
    let text = fs::read_to_string(a.join(&copy)).unwrap();
    // Whoever restores the server first must have the content.
    assert_eq!([&b, &c].map(|folder| fs::read_to_string(folder.join(&copy)).unwrap()), [&*text, &*text]);
    assert_eq!([&b, &c].map(|folder| fs::read_to_string(folder.join("file")).unwrap()), [&*kept, &*kept]);

    // Not opened here: whatever this process starts closes the file first, which
    // waits for the client.
    let mut writer = Command::new("sh");
    writer.args(["-c", "exec 3>>\"$0\"; echo; read -r _; printf ', and more' >&3"]).arg(a.join(&copy));
    let mut writer = writer.stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().unwrap();
    writer.stdout.take().unwrap().read_exact(&mut [0]).unwrap();
    let signal = |world: &World, name: &str| {
        let id = world.clients["a"].id().to_string();
        assert!(Command::new("kill").args([name, &id]).status().unwrap().success());
    };
    signal(&world, "-STOP");
    world.restore_server();
    wait("what was lost", || world.status("b").contains("All safe") && world.status("c").contains("All safe"));
    wait("the copy", || count(&b) == 2 && count(&c) == 2);
    conflict(&mut world, [(&b, "second from b"), (&c, "second from c")]);
    wait("another copy", || count(&b) == 3 && count(&c) == 3);
    ["b", "c"].iter().for_each(|client| world.wait_until_safe(client));
    signal(&world, "-CONT");
    // It can't know that others have replaced "file" on purpose since, so its
    // version of that comes back as well.
    wait_or("the restored list", || count(&a) == 4 && count(&b) == 4, || world.status("a"));
    writer.stdin.take().unwrap().write_all(b"\n").unwrap();
    assert!(writer.wait().unwrap().success());

    ["a", "b", "c"].iter().for_each(|client| world.wait_until_safe(client));
    let more = format!("{text}, and more");
    let names = || tree(&b).into_keys().collect::<Vec<_>>();
    let arrived = || fs::read_to_string(b.join(&copy)).is_ok_and(|text| text == more);
    wait_or("the open file", arrived, || format!("{:?}", names()));
    let mut found: Vec<_> = tree(&b).into_keys().map(|path| fs::read_to_string(b.join(path)).unwrap()).collect();
    found.sort();
    let mut expected = [&*kept, &*more, "second from b", "second from c"];
    expected.sort_unstable();
    assert_eq!(found, expected);
    assert_same(&a, &b, "after the restore");
}

#[test]
fn empty_and_damaged_files_after_a_restore() {
    if !isolated("empty_and_damaged_files_after_a_restore") {
        return;
    }
    let mut world = World::new("special");
    let one = world.start("one");
    fs::write(one.join("old"), "old").unwrap();
    world.wait_until_safe("one");
    world.back_up_server();
    fs::write(one.join("empty"), "").unwrap();
    world.wait_until_safe("one");
    let cached = |bytes: &[u8]| {
        let name = blake3_name(bytes);
        world.data("one").join("cache").join(&name[..2]).join(format!("{name}.{}", bytes.len()))
    };
    // Nobody needs a copy of nothing.
    let (empty, damaged) = (cached(b""), cached(b"content"));
    wait("the cached file", || empty.exists());
    fs::remove_file(empty).unwrap();
    world.restore_server();
    let two = world.start("two");
    wait_or("the empty file", || two.join("empty").exists(), || world.status("one"));
    world.wait_until_safe("one");

    fs::write(one.join("damaged"), "content").unwrap();
    world.wait_until_safe("one");
    wait("the cached file", || damaged.exists());
    wait("the other device", || two.join("damaged").exists());
    world.kill("two");
    fs::write(damaged, "CONTENT").unwrap();
    world.restore_server();
    // It must not take the place of the right one.
    wait_or("the warning", || world.status("one").contains("  damaged\n"), || world.status("one"));
    assert!(!one.join("damaged").exists() && one.join("empty").exists());
}

/// The server doesn't know this device any more. Adding it again is enough, with
/// the same data folder.
#[test]
fn a_device_added_after_the_backup_brings_its_files_back() {
    if !isolated("a_device_added_after_the_backup_brings_its_files_back") {
        return;
    }
    let mut world = World::new("added");
    let a = world.start("a");
    world.wait_until_safe("a");
    world.back_up_server();
    let b = world.start("b");
    fs::write(b.join("sent"), "sent").unwrap();
    world.wait_until_safe("b");
    world.restore_server();
    wait_or("the message", || world.status("b").contains("doesn't accept this device"), || world.status("b"));
    fs::write(b.join("pending"), "pending").unwrap();
    world.kill("b");

    fs::remove_file(world.root.join("b.token")).unwrap();
    // This one gets the old number.
    let c = world.start("c");
    ["x", "y", "z"].iter().for_each(|name| fs::write(c.join(name), "other").unwrap());
    world.wait_until_safe("c");
    let b = world.start("b");
    wait_or("the files", || a.join("sent").exists() && a.join("pending").exists(), || world.status("b"));
    ["a", "b", "c"].iter().for_each(|client| world.wait_until_safe(client));
    assert_eq!(fs::read_dir(&a).unwrap().count(), 5);
    assert_eq!(fs::read(a.join("sent")).unwrap(), b"sent");
    assert_same(&a, &b, "after adding it again");
    assert_same(&a, &c, "after adding it again");
}

/// Normally, `fusermount3` removes the folder. Ubuntu's rules forbid that.
#[test]
fn a_folder_left_behind_by_a_crash_can_be_used_again() {
    if !isolated("a_folder_left_behind_by_a_crash_can_be_used_again") {
        return;
    }
    let mut world = World::new("left");
    let one = world.start("one");
    fs::write(one.join("file"), "content").unwrap();
    assert!(Command::new("pkill").args(["-KILL", "fusermount3"]).status().unwrap().success());
    world.kill("one");
    assert!(is_mounted(&one) && fs::read(one.join("file")).is_err(), "it is left behind");
    // `start` would try again.
    let mut client = world.command("one").spawn().unwrap();
    wait("the folder", || fs::read(one.join("file")).is_ok_and(|b| b == b"content"));
    assert!(client.try_wait().unwrap().is_none());
    world.clients.insert("one".into(), client);
    world.wait_until_safe("one");
}

/// A device was removed and added again. It gets another number, and the server
/// refuses new files with the old one.
#[test]
fn a_device_that_is_added_again_sends_its_new_files() {
    if !isolated("a_device_that_is_added_again_sends_its_new_files") {
        return;
    }
    let mut world = World::new("readded");
    let (one, two) = (world.start("one"), world.start("two"));
    ["edited", "moved", "deleted"].iter().for_each(|name| fs::write(one.join(name), "old").unwrap());
    world.wait_until_safe("one");
    fs::write(world.root.join("server/devices"), "").unwrap();
    wait_or("the message", || world.status("one").contains("doesn't accept this device"), || world.status("one"));
    fs::create_dir_all(one.join("folder/inner")).unwrap();
    fs::write(one.join("folder/inner/new"), "new").unwrap();
    fs::write(one.join("edited"), "edited").unwrap();
    fs::rename(one.join("moved"), one.join("folder/moved")).unwrap();
    fs::remove_file(one.join("deleted")).unwrap();
    for client in ["one", "two"] {
        world.kill(client);
        fs::remove_file(world.root.join(format!("{client}.token"))).unwrap();
        world.start(client);
    }
    world.wait_until_safe("one");
    wait_or("the files", || two.join("folder/inner/new").exists(), || world.status("two"));
    world.wait_until_safe("two");
    assert_eq!(fs::read(two.join("folder/inner/new")).unwrap(), b"new");
    assert_eq!(fs::read(two.join("edited")).unwrap(), b"edited");
    assert_eq!(fs::read(two.join("folder/moved")).unwrap(), b"old");
    assert_eq!(fs::read_dir(&two).unwrap().count(), 2);
    assert_same(&one, &two, "after adding both again");
}

/// A crash can happen after content was taken from the cache, and before
/// anything uses it.
#[test]
fn an_interrupted_recovery_leaves_nothing_behind() {
    if !isolated("an_interrupted_recovery_leaves_nothing_behind") {
        return;
    }
    let mut world = World::new("interrupted");
    let one = world.start("one");
    fs::write(one.join("file"), "content").unwrap();
    world.wait_until_safe("one");
    let place = |folder: &str| {
        let folders = fs::read_dir(world.data("one").join(folder)).unwrap();
        folders
            .flat_map(|f| fs::read_dir(f.unwrap().path()).unwrap())
            .map(|f| f.unwrap().path())
            .find(|p| fs::read(p).unwrap() == b"content")
    };
    wait("the cached file", || place("cache").is_some());
    let cached = place("cache").unwrap();
    let pending = world.data("one").join("pending").join(cached.strip_prefix(world.data("one").join("cache")).unwrap());
    world.kill("one");
    fs::rename(&cached, &pending).unwrap();
    let one = world.start("one");
    world.wait_until_safe("one");
    assert!(cached.exists() && !pending.exists());
    assert_eq!(fs::read(one.join("file")).unwrap(), b"content");
}

#[test]
fn a_token_works_with_one_data_folder_only() {
    if !isolated("a_token_works_with_one_data_folder_only") {
        return;
    }
    let mut world = World::new("reset");
    let one = world.start("one");
    fs::write(one.join("file"), "content").unwrap();
    world.wait_until_safe("one");
    world.kill("one");
    fs::remove_dir_all(world.data("one")).unwrap();
    let output = world.command("one").output().unwrap();
    assert!(!output.status.success());
    let message = String::from_utf8_lossy(&output.stderr);
    assert!(message.contains("belongs to another data folder"), "{message}");
}

/// Answers every request like a server with this protocol, until told to stop.
fn other_server(version: Option<u32>, stop: Arc<AtomicBool>) -> std::thread::JoinHandle<()> {
    let listener = TcpListener::bind("127.0.0.1:7070").unwrap();
    listener.set_nonblocking(true).unwrap();
    std::thread::spawn(move || {
        while !stop.load(Ordering::Relaxed) {
            let Ok((mut client, _)) = listener.accept() else {
                sleep(Duration::from_millis(10));
                continue;
            };
            client.set_nonblocking(false).unwrap();
            client.set_read_timeout(Some(Duration::from_millis(300))).unwrap();
            let _ = client.read(&mut vec![0; 65536]);
            let header = version.map_or(String::new(), |v| format!("{PROTOCOL_HEADER}: {v}\r\n"));
            // Even a success must not be believed.
            let answer = format!("HTTP/1.1 200 OK\r\n{header}Content-Length: 3\r\nConnection: close\r\n\r\nabc");
            let _ = client.write_all(answer.as_bytes());
        }
    })
}

#[test]
fn other_versions_say_so_and_change_nothing() {
    if !isolated("other_versions_say_so_and_change_nothing") {
        return;
    }
    let mut world = World::new("versions");
    let one = world.start("one");
    fs::write(one.join("before"), "old").unwrap();
    world.wait_until_safe("one");

    // The server refuses other clients, whatever they send.
    for header in ["", "holdall-protocol: 999\r\n", "holdall-protocol: x\r\n"] {
        let mut connection = TcpStream::connect("127.0.0.1:7070").unwrap();
        let request =
            format!("POST /exchange HTTP/1.1\r\nHost: x\r\n{header}Content-Length: 3\r\nConnection: close\r\n\r\nabc");
        connection.write_all(request.as_bytes()).unwrap();
        let mut answer = String::new();
        connection.read_to_string(&mut answer).unwrap();
        assert!(answer.starts_with("HTTP/1.1 426"), "{answer}");
        assert!(answer.contains(&format!("{PROTOCOL_HEADER}: {PROTOCOL}")), "{answer}");
    }

    // The client keeps its changes until the versions fit.
    world.kill_server();
    let cases = [
        (Some(PROTOCOL + 1), "please update this client"),
        (Some(0), "please update the server"),
        (None, "doesn't answer like a file server"),
    ];
    for (n, (version, message)) in cases.into_iter().enumerate() {
        let stop = Arc::new(AtomicBool::new(false));
        let server = other_server(version, stop.clone());
        fs::write(one.join(format!("pending{n}")), "new").unwrap();
        wait_or("the message", || world.status("one").contains(message), || world.status("one"));
        assert!(world.status("one").contains(&format!("{} pending", n + 1)), "{}", world.status("one"));
        assert_eq!(fs::read(one.join("before")).unwrap(), b"old");
        // A client that starts for the first time ends with the same message.
        let output = world.command(&format!("new{n}")).output().unwrap();
        assert!(!output.status.success());
        assert!(String::from_utf8_lossy(&output.stderr).contains(message));
        stop.store(true, Ordering::Relaxed);
        server.join().unwrap();
    }
    world.start_server();
    world.wait_until_safe("one");
    let two = world.start("two");
    wait("all files", || (0..3).all(|n| fs::read(two.join(format!("pending{n}"))).is_ok_and(|b| b == b"new")));
}

/// Creates this folder on a disk of 30 MB.
fn small_disk(folder: &Path) {
    fs::create_dir(folder).unwrap();
    let mount = ["-t", "tmpfs", "-o", "size=30m", "small"];
    assert!(Command::new("mount").args(mount).arg(folder).status().unwrap().success());
}

#[test]
fn downloaded_content_makes_room_on_a_full_disk() {
    if !isolated("downloaded_content_makes_room_on_a_full_disk") {
        return;
    }
    let mut world = World::new("room");
    small_disk(&world.data("one"));
    let one = world.start("one");
    let (old, new) = (noise(8, 15_000_000), noise(9, 20_000_000));
    fs::write(one.join("old"), &old).unwrap();
    world.wait_until_safe("one");
    fs::write(one.join("new"), &new).unwrap();
    assert!(fs::read(one.join("new")).unwrap() == new);
    world.wait_until_safe("one");
    assert!(fs::read(one.join("old")).unwrap() == old);
    assert!(fs::read(one.join("new")).unwrap() == new);
}

#[test]
fn a_full_disk_is_reported_and_harms_nothing() {
    if !isolated("a_full_disk_is_reported_and_harms_nothing") {
        return;
    }
    let mut world = World::new("full");
    small_disk(&world.data("one"));
    let one = world.start("one");
    fs::write(one.join("small"), "kept").unwrap();
    fs::write(one.join("large"), vec![1; 5_000_000]).unwrap();

    let error = fs::write(one.join("large"), vec![2; 60_000_000]).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::StorageFull);
    assert_eq!(fs::read(one.join("small")).unwrap(), b"kept");
    // It must not stay full: uploading frees the space again.
    world.wait_until_safe("one");
    fs::write(one.join("next"), noise(10, 15_000_000)).unwrap();
    assert!(fs::read(one.join("next")).unwrap() == noise(10, 15_000_000));

    world.kill("one");
    let one = world.start("one");
    assert_eq!(fs::read(one.join("small")).unwrap(), b"kept");
    assert!(one.join("large").exists());
}

/// Measures instead of testing: what listing costs per file.
#[test]
#[ignore = "only measures"]
fn listing() {
    if !isolated("listing") {
        return;
    }
    let mut world = World::new("listing");
    seed_server(&mut world, 401, 25);
    let one = world.start("one");
    wait_or("the list", || world.status("one") == "Connected\nAll safe\n", || world.status("one"));
    let run = |what: &str, command: &str| {
        let mut times: Vec<_> = (0..5)
            .map(|_| {
                let start = Instant::now();
                let done = Command::new("sh").args(["-c", command]).current_dir(&one).stdout(Stdio::null()).status();
                assert!(done.unwrap().success());
                start.elapsed()
            })
            .collect();
        times.sort();
        println!("{what:<40} {:>8.1} ms", times[2].as_secs_f64() * 1000.0);
    };
    run("ls, 10,000 files", "ls -U 'Folder 000000'");
    run("ls -l, 10,000 files", "ls -l 'Folder 000000'");
    run("find, 10,000 files in 400 folders", "find . -path './Folder 000000' -prune -o -print");
    run("find -size, the same", "find . -path './Folder 000000' -prune -o -size +1 -print");
    fs::create_dir(one.join("own")).unwrap();
    (0..5_000).for_each(|n| fs::write(one.join(format!("own/file {n:05}.txt")), "x").unwrap());
    run("ls -l, 5,000 own files, just saved", "ls -l own");
    wait_or("all files", || world.status("one") == "Connected\nAll safe\n", || world.status("one"));
    run("ls -l, 5,000 own files, uploaded", "ls -l own");
    sleep(Duration::from_secs(5));
    run("ls -l, 5,000 own files, later", "ls -l own");
    if let Some(command) = std::env::var_os("THEN") {
        let pid = world.clients["one"].id().to_string();
        Command::new("sh").arg("-c").arg(command).env("PID", pid).current_dir(&one).status().unwrap();
    }
}

/// Calculating a checksum takes a while. Whatever happens to the file meanwhile,
/// it is never stored under the checksum of something else. Linux lets nobody
/// write during `fsync`, but it does while another program closes the file.
#[test]
fn files_changed_while_they_are_saved_get_the_right_checksum() {
    if !isolated("files_changed_while_they_are_saved_get_the_right_checksum") {
        return;
    }
    let mut world = World::new("while-saving");
    let (one, two) = (world.start("one"), world.start("two"));
    let pending = world.data("one").join("pending");
    let check = |when: &str| {
        let mut large = 0;
        for (path, entry) in tree(&pending) {
            let Entry::File { content, size, .. } = entry else { continue };
            let name = path.file_name().unwrap().to_str().unwrap().to_owned();
            assert!(name == format!("{}.{size}", blake3_name(&content)), "a wrong checksum {when}");
            large += usize::from(size > MB as u64);
        }
        assert!(large > 0, "nothing was saved {when}");
    };
    let path = one.join("file");
    let file = File::create(&path).unwrap();
    // Large enough that it takes longer than the pauses between the writes.
    file.set_len(90 << 20).unwrap();
    let stop = AtomicBool::new(false);
    // Only opens the file for writing and closes it.
    let another =
        || assert!(Command::new("sh").args(["-c", ": >> \"$1\"", "sh"]).arg(&path).status().unwrap().success());
    std::thread::scope(|scope| {
        scope.spawn(|| {
            for n in 1_u64.. {
                file.write_all_at(&n.to_le_bytes(), (n % 90) << 20).unwrap();
                if stop.load(Ordering::Relaxed) {
                    return;
                }
                sleep(Duration::from_millis(1));
            }
        });
        sleep(Duration::from_millis(10));
        another();
        stop.store(true, Ordering::Relaxed);
    });
    check("while someone writes");
    file.set_len(5 * MB as u64 + 1).unwrap();
    file.sync_all().unwrap();
    check("after cutting it");
    drop(file);
    world.wait_until_safe("one");
    wait("the file", || fs::metadata(two.join("file")).is_ok_and(|m| m.len() == 5 * MB as u64 + 1));
    assert!(fs::read(two.join("file")).unwrap() == fs::read(&path).unwrap());

    // What is deleted meanwhile stays deleted.
    let file = File::options().write(true).open(&path).unwrap();
    file.set_len(90 << 20).unwrap();
    std::thread::scope(|scope| {
        scope.spawn(another);
        sleep(Duration::from_millis(20));
        fs::remove_file(&path).unwrap();
    });
    drop(file);
    wait("the deletion", || !two.join("file").exists());
    sleep(Duration::from_secs(1));
    assert!(!path.exists() && !two.join("file").exists());
}

/// Otherwise a database that syncs all the time would push everything else out.
#[test]
fn versions_the_server_never_had_do_not_fill_the_cache() {
    if !isolated("versions_the_server_never_had_do_not_fill_the_cache") {
        return;
    }
    let mut world = World::new("never-sent");
    let one = world.start("one");
    let file = File::create(one.join("database")).unwrap();
    for n in 0..20_u8 {
        file.write_all_at(&[n; 1000], 0).unwrap();
        file.sync_all().unwrap();
    }
    drop(file);
    world.wait_until_safe("one");
    let files = |folder: &str| tree(&world.data("one").join(folder)).into_values().filter(|e| *e != Entry::Folder);
    let last = Entry::File { content: vec![19; 1000], executable: false, size: 1000 };
    let cached = || files("cache").filter(|e| !matches!(e, Entry::File { size: 0, .. })).collect::<Vec<_>>();
    wait_or("the last version", || cached() == [last.clone()], || format!("{} versions are cached", cached().len()));
    assert_eq!(files("pending").count(), 0);
}

/// Bytes sent so far in the network of this test, by all its processes.
fn traffic() -> u64 {
    let lines = fs::read_to_string("/proc/net/dev").unwrap();
    let line = lines.lines().find_map(|l| l.trim().strip_prefix("lo:")).expect("there is always a loopback");
    line.split_whitespace().next().unwrap().parse().unwrap()
}

#[test]
fn only_changed_parts_are_uploaded() {
    if !isolated("only_changed_parts_are_uploaded") {
        return;
    }
    const SIZE: usize = 20_000_000;
    let mut world = World::new("changed-parts");
    let (one, two) = (world.start("one"), world.start("two"));
    let (file, other) = (one.join("file"), two.join("file"));
    let mut bytes = noise(1, SIZE);
    fs::write(&file, &bytes).unwrap();
    world.wait_until_safe("one");
    assert!(traffic() > SIZE as u64, "{}", traffic());
    // The other device hears of it a moment later.
    wait("the new file", || other.exists());
    assert!(fs::read(&other).unwrap() == bytes);

    // Two parts are sent at most, and 2.5 KB of hashes. The rest are lists, and
    // the status that is asked for again and again.
    let small = |what: &str, world: &World, change: &dyn Fn()| {
        let before = traffic();
        change();
        world.wait_until_safe("one");
        let sent = traffic() - before;
        assert!((1_000..1_000_000).contains(&sent), "{what}: {sent} bytes");
    };
    bytes[9_000_000..9_004_096].fill(1);
    small("changed", &world, &|| {
        File::options().write(true).open(&file).unwrap().write_all_at(&[1; 4096], 9_000_000).unwrap();
    });
    bytes.extend([2; 1000]);
    small("appended", &world, &|| File::options().append(true).open(&file).unwrap().write_all(&[2; 1000]).unwrap());
    bytes[100] ^= 1;
    small("saved through a temporary file", &world, &|| {
        fs::write(one.join(".new"), &bytes).unwrap();
        fs::rename(one.join(".new"), &file).unwrap();
    });
    bytes.truncate(15_000_000);
    small("cut", &world, &|| File::options().write(true).open(&file).unwrap().set_len(15_000_000).unwrap());

    // Nothing but the file itself says which parts have changed.
    world.kill_server();
    bytes[1_000_000] ^= 1;
    File::options().write(true).open(&file).unwrap().write_all_at(&bytes[1_000_000..=1_000_000], 1_000_000).unwrap();
    world.kill("one");
    world.start_server();
    let before = traffic();
    world.start("one");
    world.wait_until_safe("one");
    assert!(traffic() - before < 1_000_000, "after a restart: {} bytes", traffic() - before);
    assert_eq!(fs::metadata(&other).unwrap().len(), 15_000_000);
    wait("the last change", || fs::read(&other).unwrap() == bytes);

    // The old version is damaged on the server, but nobody has noticed yet.
    let stored = stored_path(&world, &bytes);
    fs::set_permissions(&stored, fs::Permissions::from_mode(0o644)).unwrap();
    File::options().write(true).open(&stored).unwrap().write_all_at(&[3; 10], 12_000_000).unwrap();
    bytes[5] ^= 1;
    File::options().write(true).open(&file).unwrap().write_all_at(&bytes[5..6], 5).unwrap();
    world.wait_until_safe("one");
    assert!(fs::read(stored_path(&world, &bytes)).unwrap() == bytes, "damaged content became a new version");
}

#[test]
fn only_changed_parts_are_downloaded() {
    if !isolated("only_changed_parts_are_downloaded") {
        return;
    }
    const SIZE: usize = 20_000_000;
    let mut world = World::new("changed-downloads");
    let (one, mut two) = (world.start("one"), world.start("two"));
    let (file, other) = (one.join("file"), two.join("file"));
    let mut bytes = noise(1, SIZE);
    let save = |world: &World, bytes: &[u8]| {
        fs::write(&file, bytes).unwrap();
        world.wait_until_safe("one");
        let size = bytes.len() as u64;
        wait("the new version", || {
            fs::metadata(&other).is_ok_and(|m| m.len() == size)
                && fs::metadata(&other).unwrap().modified().unwrap() == fs::metadata(&file).unwrap().modified().unwrap()
        });
    };
    let received = |what: &dyn Fn()| {
        let before = traffic();
        what();
        traffic() - before
    };
    // Proofs, lists, and the status that is asked for again and again.
    let small = 1_500_000;
    save(&world, &bytes);
    assert!(received(&|| assert!(fs::read(&other).unwrap() == bytes)) > SIZE as u64);

    bytes[9_000_000..9_004_096].fill(1);
    bytes.extend([2; 1000]);
    save(&world, &bytes);
    let sent = received(&|| assert!(fs::read(&other).unwrap() == bytes));
    assert!(sent < small, "changed and longer: {sent} bytes");

    // Only the changed part of the next version is read. So it's only there, and
    // all others are only in the version before.
    bytes[5_000_000] ^= 1;
    save(&world, &bytes);
    assert!(read_at(&other, 5_000_000).unwrap() == bytes[5_000_000..][..1000]);
    // These are never read. Versions that aren't here don't get in the way.
    for _ in 0..4 {
        bytes[15_000_000] = bytes[15_000_000].wrapping_add(1);
        save(&world, &bytes);
    }
    world.kill("two");
    two = world.start("two");
    let sent = received(&|| assert!(fs::read(&other).unwrap() == bytes));
    assert!(sent < small, "after several changes and a restart: {sent} bytes");

    // Nothing is taken from a damaged version.
    let name = blake3_name(&bytes);
    let old = world.data("two").join("cache").join(&name[..2]).join(format!("{name}.{}", bytes.len()));
    wait("the download to be finished", || old.exists());
    fs::set_permissions(&old, fs::Permissions::from_mode(0o644)).unwrap();
    File::options().write(true).open(&old).unwrap().write_all_at(&[3; 10], 12_000_000).unwrap();
    bytes.truncate(15_000_000);
    save(&world, &bytes);
    // For writing, everything has to be here.
    let sent = received(&|| drop(File::options().append(true).open(two.join("file")).unwrap()));
    assert!(sent < small, "cut: {sent} bytes");
    assert!(fs::read(&other).unwrap() == bytes, "damaged parts became part of a new version");
}

/// Measures instead of testing: a small change in a large file, over 1 MB/s.
#[test]
#[ignore = "takes long and only measures"]
fn changing_a_large_file() {
    if !isolated("changing_a_large_file") {
        return;
    }
    let mut world = World::with_instant_copies("changing");
    let _line = BadLine::new(u64::MAX);
    world.url = "http://127.0.0.1:7171".into();
    let (one, two) = (world.start("one"), world.start("two"));
    for megabytes in [10_u64, 100, 1000] {
        let path = one.join(format!("{megabytes} MB"));
        let other = two.join(format!("{megabytes} MB"));
        let mut file = File::create(&path).unwrap();
        (0..megabytes).for_each(|n| file.write_all(&noise(megabytes + n, 1 << 20)).unwrap());
        drop(file);
        world.wait_until_safe("one");
        wait("the new file", || other.exists());
        io::copy(&mut File::open(&other).unwrap(), &mut io::sink()).unwrap();
        degrade_line("delay 25ms rate 8mbit");
        for change in 0..3 {
            let (before, start) = (traffic(), Instant::now());
            let file = File::options().write(true).open(&path).unwrap();
            file.write_all_at(&[change; 4096], (megabytes << 20) / 2).unwrap();
            drop(file);
            let saved = start.elapsed();
            world.wait_until_safe("one");
            // Everything is sent twice: to `BadLine` and from there to the server.
            let (sent, all) = ((traffic() - before) / 2000, start.elapsed());
            println!("{megabytes:>5} MB: saved after {saved:.1?}, uploaded after {all:.1?} with {sent} KB");
            let time = |path| fs::metadata(path).unwrap().modified().unwrap();
            wait("the new version", || time(&other) == time(&path));
            let (before, start) = (traffic(), Instant::now());
            io::copy(&mut File::open(&other).unwrap(), &mut io::sink()).unwrap();
            let received = (traffic() - before) / 2000;
            println!("{megabytes:>5} MB: read elsewhere after {:.1?} with {received} KB", start.elapsed());
        }
        tc("qdisc del dev lo root");
    }
}

/// Measures instead of testing: how long a small change with `fsync` takes in
/// files of different sizes, like a database that commits.
#[test]
#[ignore = "takes long and only measures"]
fn syncing_a_large_open_file() {
    if !isolated("syncing_a_large_open_file") {
        return;
    }
    let mut world = World::with_instant_copies("syncing");
    let one = world.start("one");
    for megabytes in [1_u64, 10, 100, 1000] {
        let path = one.join(format!("{megabytes} MB"));
        let mut file = File::create(&path).unwrap();
        let mut rng = Rng::new(megabytes);
        for _ in 0..megabytes {
            let block: Vec<u8> = (0..1 << 17).flat_map(|_| rng.next_u64().to_le_bytes()).collect();
            file.write_all(&block).unwrap();
        }
        file.sync_all().unwrap();
        let times: Vec<_> = (0..12)
            .map(|_| {
                let at = rng.next_u64() % (megabytes << 20) / 4096 * 4096;
                let start = Instant::now();
                file.write_all_at(&[rng.next_u64() as u8; 4096], at).unwrap();
                let written = start.elapsed();
                file.sync_all().unwrap();
                (written, start.elapsed())
            })
            .collect();
        let middle = |mut times: Vec<Duration>| {
            times.sort();
            times[times.len() / 2]
        };
        let writing = middle(times.iter().map(|t| t.0).collect());
        let all = middle(times.iter().map(|t| t.1).collect());
        println!("{megabytes:>5} MB: writing takes {writing:.1?}, with fsync {all:.1?}");
        drop(file);
        fs::remove_file(&path).unwrap();
    }
}

/// Measures copying many tiny files. `FOLDER=~/Fileserver-Test` measures there
/// instead, e.g. on a real desktop.
#[test]
#[ignore = "only measures"]
fn copying_small_files() {
    let measure = |folder: &Path| {
        for round in 0..3 {
            let folder = folder.join(format!("small {round}"));
            fs::create_dir(&folder).unwrap();
            let start = Instant::now();
            let mut times: Vec<_> = (0..10_000)
                .map(|n| {
                    let start = Instant::now();
                    fs::write(folder.join(format!("file {n:05}.txt")), format!("{round} {n}")).unwrap();
                    start.elapsed().as_secs_f64() * 1000.0
                })
                .collect();
            let total = start.elapsed().as_secs_f64();
            times.sort_by(f64::total_cmp);
            println!(
                "10,000 files in {total:.1} s; one takes {:.2} ms, 1% more than {:.1} ms, the slowest {:.0} ms",
                times[5000], times[9900], times[9999]
            );
        }
    };
    if let Some(folder) = std::env::var_os("FOLDER") {
        let folder = Path::new(&folder).join("copying small files");
        fs::create_dir(&folder).unwrap();
        measure(&folder);
        return fs::remove_dir_all(&folder).unwrap();
    }
    if !isolated("copying_small_files") {
        return;
    }
    let mut world = World::new("small");
    let one = world.start("one");
    let pid = world.clients["one"].id().to_string();
    let mut meanwhile =
        std::env::var_os("MEANWHILE").map(|c| Command::new("sh").arg("-c").arg(c).env("PID", pid).spawn().unwrap());
    let folder = one.join("copying");
    for what in ["", "Deleted and created again:"] {
        println!("{what}");
        fs::create_dir(&folder).unwrap();
        measure(&folder);
        fs::remove_dir_all(&folder).unwrap();
    }
    if let Some(command) = &mut meanwhile {
        command.wait().unwrap();
    }
    let start = Instant::now();
    wait_or("the upload", || world.status("one") == "Connected\nAll safe\n", || world.status("one"));
    println!("on the server {:.1} s later", start.elapsed().as_secs_f64());
    for (what, process) in [("client", &world.clients["one"]), ("server", world.server.as_ref().unwrap())] {
        let io = fs::read_to_string(format!("/proc/{}/io", process.id())).unwrap();
        let written = io.lines().find_map(|l| l.strip_prefix("write_bytes: ")).unwrap();
        println!("the {what} has written {} MB", written.parse::<u64>().unwrap() / 1_000_000);
    }
}

impl World {
    /// Starts a real Caddy in front of the server. `authority` is the folder
    /// with the keys for its certificates.
    fn start_proxy(&mut self, authority: &str, host: &str) {
        let caddyfile = self.root.join("Caddyfile");
        let (authority, log) = (self.root.join(authority), self.root.join("proxy.log"));
        let address = if host == "localhost" { "127.0.0.1" } else { host };
        let config = format!(
            "{{
                admin off
                skip_install_trust
                auto_https disable_redirects
                storage file_system {}
            }}
            https://{host}:7443 {{
                bind {address}
                tls internal
                log {{
                    output file {}
                }}
                reverse_proxy 127.0.0.1:7070
            }}",
            authority.display(),
            log.display()
        );
        fs::write(&caddyfile, config).unwrap();
        let messages = self.root.join("caddy.log");
        let mut command = Command::new(std::env::var_os("CADDY").unwrap_or("caddy".into()));
        command.args(["run", "--adapter", "caddyfile", "--config"]).arg(caddyfile);
        command.stderr(File::create(&messages).unwrap());
        self.proxy = Some(command.spawn().expect("Caddy is installed, or its path is in CADDY"));
        self.url = format!("https://{host}:7443");
        let address = SocketAddr::new(address.parse().unwrap(), 7443);
        wait_or("Caddy", || answers(address), || fs::read_to_string(&messages).unwrap());
    }

    fn kill_proxy(&mut self) {
        let mut proxy = self.proxy.take().expect("the proxy runs");
        proxy.kill().unwrap();
        proxy.wait().unwrap();
    }
}

#[test]
fn the_token_is_never_sent_unencrypted() {
    for url in ["http://192.0.2.1", "http://127.0.0.1.example.com", "http://localhost@example.com", "ftp://localhost"] {
        let error = holdall_client::Remote::new(url, "1:abc").err().expect(url);
        assert!(error.to_string().contains("https://"), "{url}: {error}");
    }
    for url in ["https://example.com", "http://127.0.0.1:7070", "http://[::1]:7070", "http://localhost:7070"] {
        assert!(holdall_client::Remote::new(url, "1:abc").is_ok(), "{url}");
    }
}

#[test]
#[ignore = "needs Caddy, see `just proxy`"]
fn works_behind_a_reverse_proxy() {
    if !isolated("works_behind_a_reverse_proxy") {
        return;
    }
    let mut world = World::new("proxy");
    let writer = world.start("writer");
    world.start_proxy("authority", "localhost");

    // Nothing vouches for this server, so the client must not talk to it.
    let output = world.command("reader").output().unwrap();
    assert!(!output.status.success());
    let message = String::from_utf8_lossy(&output.stderr);
    assert!(message.contains("no secure connection"), "{message}");
    assert_eq!(fs::read_to_string(world.root.join("proxy.log")).unwrap(), "", "a request was sent");

    world.certificate = Some(world.root.join("authority/pki/authorities/local/root.crt"));
    let reader = world.start("reader");
    let movie = noise(1, 60_000_000);
    fs::write(writer.join("movie"), &movie).unwrap();
    for n in 0..8 {
        fs::write(writer.join(format!("small {n}")), noise(10 + n, 100_000)).unwrap();
    }
    wait("the files", || reader.join("movie").exists() && reader.join("small 7").exists());
    let upload = noise(2, 60_000_000);
    fs::write(reader.join("upload"), &upload).unwrap();
    wait("the upload", || writer.join("upload").exists());
    assert!(fs::read(writer.join("upload")).unwrap() == upload);

    // The network changes while the movie is played.
    let mut file = File::open(reader.join("movie")).unwrap();
    let mut start = vec![0; 1_000_000];
    file.read_exact(&mut start).unwrap();
    // Leaves several unused connections behind.
    std::thread::scope(|scope| {
        for n in 0..8 {
            let small = reader.join(format!("small {n}"));
            scope.spawn(move || assert_eq!(fs::read(small).unwrap().len(), 100_000));
        }
    });
    break_connections(7443);
    let broken = Instant::now();
    let mut rest = Vec::new();
    file.read_to_end(&mut rest).unwrap();
    let seconds = broken.elapsed().as_secs_f64();
    println!("went on playing after {seconds:.1} s");
    assert!(seconds > 5.0, "the connection wasn't interrupted");
    assert!(seconds < 10.0, "too long for a film");
    assert!(start == movie[..start.len()] && rest == movie[start.len()..]);

    let mut pending = 0;
    let mut save_while = |world: &World, message: &str| {
        pending += 1;
        fs::write(reader.join(format!("pending {pending}")), "new").unwrap();
        wait_or(message, || world.status("reader").contains(message), || world.status("reader"));
        assert!(world.status("reader").contains(&format!("{pending} pending")), "{}", world.status("reader"));
    };
    world.kill_server();
    save_while(&world, "the reverse proxy doesn't reach the server");
    world.kill_proxy();
    save_while(&world, "offline");
    // Somebody else answers at this address.
    world.start_proxy("other-authority", "localhost");
    world.start_server();
    save_while(&world, "no secure connection");
    world.kill_proxy();
    world.start_proxy("authority", "localhost");
    world.wait_until_safe("reader");
    wait("all changes", || (1..=3).all(|n| writer.join(format!("pending {n}")).exists()));
}

/// Another machine, which can change between networks.
struct Elsewhere(Child);

impl Elsewhere {
    fn new() -> Self {
        // Its network exists as long as this program.
        let child = Command::new("unshare").args(["--net", "sleep", "infinity"]).spawn().unwrap();
        let network = |pid: &str| fs::read_link(format!("/proc/{pid}/ns/net")).unwrap();
        wait("the other machine", || network(&child.id().to_string()) != network("self"));
        let this = Self(child);
        let pid = this.0.id().to_string();
        run(Command::new("ip").args(["link", "add", "road", "type", "veth", "peer", "name", "wifi", "netns", &pid]));
        run(Command::new("ip").args(["addr", "add", "203.0.113.1/32", "dev", "road"]));
        for network in 1..10 {
            run(Command::new("ip").args(["addr", "add", &format!("10.{network}.0.1/24"), "dev", "road"]));
        }
        run(Command::new("ip").args(["link", "set", "road", "up"]));
        for device in ["lo", "wifi"] {
            run(this.command("ip").args(["link", "set", device, "up"]));
        }
        this
    }

    fn command(&self, program: &str) -> Command {
        let mut command = Command::new("nsenter");
        command.arg(format!("--net=/proc/{}/ns/net", self.0.id())).arg(program);
        command
    }

    fn leave(&self) {
        run(self.command("ip").args(["-4", "addr", "flush", "dev", "wifi"]));
    }

    fn join(&self, network: u8) {
        run(self.command("ip").args(["addr", "add", &format!("10.{network}.0.2/24"), "dev", "wifi"]));
        run(self.command("ip").args(["route", "add", "default", "via", &format!("10.{network}.0.1")]));
    }
}

impl Drop for Elsewhere {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn run(command: &mut Command) {
    assert!(command.status().unwrap().success(), "{command:?}");
}

#[test]
#[ignore = "needs Caddy, see `just proxy`"]
fn a_new_network_behind_a_reverse_proxy_is_used_at_once() {
    if !isolated("a_new_network_behind_a_reverse_proxy_is_used_at_once") {
        return;
    }
    let mut world = World::new("networks");
    let writer = world.start("writer");
    // More than what is read ahead has to come over each new network.
    const MORE: usize = 35_000_000;
    let movie = noise(1, 220_000_000);
    fs::write(writer.join("movie"), &movie).unwrap();
    world.wait_until_safe("writer");
    world.network = Some(Elsewhere::new());
    world.start_proxy("authority", "203.0.113.1");
    world.certificate = Some(world.root.join("authority/pki/authorities/local/root.crt"));
    let network = world.network.as_ref().unwrap();
    network.join(1);
    let reader = world.start("reader");
    let network = world.network.as_ref().unwrap();
    wait("the movie", || reader.join("movie").exists());

    let mut file = File::open(reader.join("movie")).unwrap();
    let mut at = 0;
    let mut play = |bytes: usize| {
        let start = Instant::now();
        let mut part = vec![0; bytes];
        file.read_exact(&mut part).unwrap();
        assert!(part == movie[at..][..bytes], "wrong bytes at {at}");
        at += bytes;
        start.elapsed().as_secs_f64()
    };
    play(5_000_000);

    // While playing, and while someone else saves. Never back to the same
    // network, because old connections would work again there.
    let mut slowest = [0.0_f64; 2];
    let mut networks = 2..;
    let mut change = || {
        sleep(Duration::from_secs(2));
        network.leave();
        network.join(networks.next().unwrap());
    };
    for n in 0..3 {
        change();
        slowest[0] = slowest[0].max(play(MORE));
        change();
        let start = Instant::now();
        fs::write(writer.join(format!("news {n}")), "new").unwrap();
        wait("the news", || reader.join(format!("news {n}")).exists());
        slowest[1] = slowest[1].max(start.elapsed().as_secs_f64());
    }
    println!("after changing networks: playing went on after {:.1} s, news took {:.1} s", slowest[0], slowest[1]);
    // Without noticing the network, it takes 6 s and longer.
    assert!(slowest.iter().all(|s| *s < 3.0), "{slowest:?}");

    // A tunnel: longer than any attempt to connect takes, but not for ever.
    network.leave();
    std::thread::scope(|scope| {
        let playing = scope.spawn(|| play(MORE));
        sleep(Duration::from_secs(15));
        assert!(!playing.is_finished(), "nobody waits for the connection");
        let back = Instant::now();
        network.join(8);
        let waited = playing.join().unwrap();
        println!("went on {:.1} s after the tunnel, {waited:.1} s in total", back.elapsed().as_secs_f64());
        assert!(back.elapsed() < Duration::from_secs(3), "the end of the tunnel isn't noticed");
    });

    network.leave();
    let start = Instant::now();
    let far = File::open(reader.join("movie")).unwrap();
    assert!(far.read_exact_at(&mut [0], 219_000_000).is_err(), "there is no connection");
    let waited = start.elapsed().as_secs_f64();
    assert!((20.0..45.0).contains(&waited), "failed after {waited} s");
    // Now everybody knows, so a folder with many files doesn't take for ever.
    let start = Instant::now();
    assert!(far.read_exact_at(&mut [0], 210_000_000).is_err());
    assert!(start.elapsed() < Duration::from_secs(10), "waits again although it has been offline for long");
    network.join(9);
    wait("the connection", || far.read_exact_at(&mut [0], 210_000_000).is_ok());
}

/// An internet connection to the server, for clients that use port 7171.
struct BadLine {
    connections: Arc<Mutex<Vec<TcpStream>>>,
}

impl BadLine {
    /// Each connection ends after so many bytes in one direction.
    fn new(limit: u64) -> Self {
        let connections = Arc::new(Mutex::new(Vec::new()));
        let listener = TcpListener::bind("127.0.0.1:7171").unwrap();
        let all = connections.clone();
        std::thread::spawn(move || {
            for client in listener.incoming() {
                let client = client.unwrap();
                let Ok(server) = TcpStream::connect("127.0.0.1:7070") else { continue };
                all.lock().unwrap().push(client.try_clone().unwrap());
                // Like a router, it holds nothing back. Otherwise each part would take
                // another round trip that no real connection has.
                client.set_nodelay(true).unwrap();
                server.set_nodelay(true).unwrap();
                for (from, to) in [(&client, &server), (&server, &client)] {
                    let (from, mut to) = (from.try_clone().unwrap(), to.try_clone().unwrap());
                    std::thread::spawn(move || {
                        let _ = io::copy(&mut from.take(limit), &mut to);
                        let _ = to.shutdown(Shutdown::Both);
                    });
                }
            }
        });
        Self { connections }
    }

    /// Ends all connections, as routers do.
    fn cut(&self) {
        for connection in self.connections.lock().unwrap().drain(..) {
            let _ = connection.shutdown(Shutdown::Both);
        }
    }
}

/// The kernel loses and delays real packets from now on, so TCP does what it
/// does on the road. Both directions are like `quality`, in the words of
/// `tc-netem`.
fn degrade_line(quality: &str) {
    // Packets as on the internet, not of 64 KB.
    run(Command::new("ip").args(["link", "set", "lo", "mtu", "1500", "gso_max_segs", "1"]));
    tc("qdisc add dev lo root handle 1: prio bands 3 priomap 2 2 2 2 2 2 2 2 2 2 2 2 2 2 2 2");
    for (band, side) in [(1, "dport"), (2, "sport")] {
        tc(&format!("qdisc add dev lo parent 1:{band} handle 1{band}: netem {quality}"));
        tc(&format!("filter add dev lo parent 1: protocol ip u32 match ip {side} 7171 0xffff flowid 1:{band}"));
    }
}

fn change_line(quality: &str) {
    for band in [1, 2] {
        tc(&format!("qdisc change dev lo parent 1:{band} handle 1{band}: netem {quality}"));
    }
}

fn tc(words: &str) {
    run(Command::new("tc").args(words.split(' ')));
}

/// What else uses the connection while someone opens a small file.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Load {
    Nothing,
    Movie,
    /// Needed completely, to change something in it.
    Editing,
    Upload,
}

/// Seconds until a file was opened, a change has arrived, and one has left, all
/// while something with `large` bytes uses the connection. Needs `BadLine`
/// and `degrade_line`.
fn wait_beside(load: Load, line: &str, large: usize, times: u64, rest: Duration) -> [Vec<f64>; 3] {
    change_line("delay 0ms rate 10gbit");
    let mut world = World::new(&format!("busy-line-{load:?}"));
    let home = world.start("home");
    world.url = "http://127.0.0.1:7171".into();
    let road = world.start("road");
    fs::write(home.join("large"), noise(1, large)).unwrap();
    for n in 0..times {
        fs::write(home.join(format!("small {n}")), noise(100 + n, 10_000)).unwrap();
    }
    world.wait_until_safe("home");
    let all = || road.join("large").exists() && (0..times).all(|n| road.join(format!("small {n}")).exists());
    wait("the files", all);
    change_line(line);
    let stop = Arc::new(AtomicBool::new(false));
    let ended = stop.clone();
    let path = road.join("large");
    // Not waited for at the end: at 10 KB/s that would take too long.
    let transfer = match load {
        Load::Nothing => None,
        Load::Movie => Some(std::thread::spawn(move || {
            let mut movie = File::open(path).unwrap();
            while !ended.load(Ordering::Relaxed) && matches!(movie.read(&mut [0; 4096]), Ok(1..)) {}
        })),
        Load::Editing => Some(std::thread::spawn(move || {
            // Fails when the folder disappears at the end.
            let _ = File::options().append(true).open(path);
        })),
        Load::Upload => {
            fs::write(road.join("new"), noise(2, large)).unwrap();
            None
        }
    };
    let mut waited = [Vec::new(), Vec::new(), Vec::new()];
    for n in 0..times {
        sleep(rest);
        let start = Instant::now();
        assert_eq!(fs::read(road.join(format!("small {n}"))).unwrap().len(), 10_000);
        waited[0].push(start.elapsed().as_secs_f64());
        for (kind, from, to) in [(1, &home, &road), (2, &road, &home)] {
            let name = format!("change {kind} {n}");
            let start = Instant::now();
            fs::create_dir(from.join(&name)).unwrap();
            while !to.join(&name).exists() {
                assert!(start.elapsed() < Duration::from_mins(10), "{name}: {}", world.status("road"));
                sleep(Duration::from_millis(5));
            }
            waited[kind].push(start.elapsed().as_secs_f64());
        }
    }
    let ended = transfer.is_some_and(|t| t.is_finished()) || home.join("new").exists();
    assert!(!ended, "the transfer has ended too early");
    stop.store(true, Ordering::Relaxed);
    waited
}

/// What is large must not hold up everything else.
#[test]
fn files_and_changes_go_before_large_transfers() {
    if !isolated("files_and_changes_go_before_large_transfers") {
        return;
    }
    let _bad = BadLine::new(u64::MAX);
    degrade_line("delay 0ms");
    for load in [Load::Movie, Load::Upload] {
        let waited = wait_beside(load, "delay 25ms rate 4mbit", 20 * MB, 5, Duration::from_millis(700));
        println!("{load:?}: {waited:.2?}");
        for (what, times) in ["opening a file", "a change from elsewhere", "a change from here"].iter().zip(waited) {
            assert!(times.iter().all(|t| *t < 3.0), "{load:?} delays {what}: {times:.2?}");
        }
    }
}

/// TCP takes every lost packet for a jam. One connection would only reach a
/// fifth of the speed here.
#[test]
fn lost_packets_do_not_slow_uploads_down() {
    if !isolated("lost_packets_do_not_slow_uploads_down") {
        return;
    }
    let _bad = BadLine::new(u64::MAX);
    degrade_line("delay 0ms");
    let mut world = World::new("lost-packets");
    let home = world.start("home");
    world.url = "http://127.0.0.1:7171".into();
    let road = world.start("road");
    change_line("delay 25ms loss 2% rate 8mbit");
    let start = Instant::now();
    fs::write(road.join("large"), noise(1, 8 * MB)).unwrap();
    wait("the file", || home.join("large").exists());
    let speed = 8.0 * 1000.0 / start.elapsed().as_secs_f64();
    println!("{speed:.0} KB/s");
    assert!(speed > 400.0, "only {speed:.0} KB/s");
}

/// A connection for measurements. `LINE=80kbit` is 10 KB/s, `LOSS=2` loses 2%
/// of the packets, and `DELAY=0.5` takes 1 ms there and back instead of 50.
fn line_to_measure() -> (String, String) {
    let rate = std::env::var("LINE").unwrap_or("8mbit".into());
    let loss = std::env::var("LOSS").unwrap_or("0".into());
    let delay = std::env::var("DELAY").unwrap_or("25".into());
    // Usually 1000 packets fit in, including those on their way. At 100 MB/s, more
    // than that are on their way, and a real line wouldn't lose them.
    let limit = if rate == "800mbit" { 5000 } else { 1000 };
    let line = format!("delay {delay}ms loss {loss}% rate {rate} limit {limit}");
    (rate, line)
}

/// Measures how long others wait for the connection while large files use it.
#[test]
#[ignore = "takes minutes and only measures"]
fn waiting_for_a_busy_line() {
    if !isolated("waiting_for_a_busy_line") {
        return;
    }
    let (rate, line) = line_to_measure();
    let (large, times, rest) = match rate.as_str() {
        "8mbit" => (60 * MB, 8, 700),
        "800mbit" => (1000 * MB, 8, 700),
        _ => (6 * MB, 4, 9000),
    };
    let _bad = BadLine::new(u64::MAX);
    degrade_line("delay 0ms");
    println!("{rate:<12} {:>20} {:>20} {:>20}", "opening a file", "change arrives", "change leaves");
    for load in [Load::Nothing, Load::Movie, Load::Editing, Load::Upload] {
        let waited = wait_beside(load, &line, large, times, Duration::from_millis(rest));
        let [opened, came, left] = waited.map(|mut times| {
            times.sort_by(f64::total_cmp);
            format!("{:.2} s, max {:.2} s", times[times.len() / 2], times[times.len() - 1])
        });
        println!("{:<12} {opened:>20} {came:>20} {left:>20}", format!("{load:?}"));
    }
}

/// Measures how fast a large file is sent and received.
#[test]
#[ignore = "takes minutes and only measures"]
fn speed_of_a_large_file() {
    if !isolated("speed_of_a_large_file") {
        return;
    }
    let (rate, line) = line_to_measure();
    let _bad = BadLine::new(u64::MAX);
    degrade_line("delay 0ms");
    let size = match rate.as_str() {
        "8mbit" => 20 * MB,
        "800mbit" => 400 * MB,
        _ => MB,
    };
    // A larger one shows the lasting speed, without the start and the checks.
    let size = std::env::var("SIZE").map_or(size, |megabytes| megabytes.parse::<usize>().unwrap() * MB);
    for up in [false, true] {
        change_line("delay 0ms rate 10gbit");
        let mut world = World::new("busy-line");
        let home = world.start("home");
        world.url = "http://127.0.0.1:7171".into();
        let road = world.start("road");
        change_line(&line);
        let (from, to) = if up { (&road, &home) } else { (&home, &road) };
        let start = Instant::now();
        fs::write(from.join("file"), noise(3, size)).unwrap();
        let written = start.elapsed();
        while !to.join("file").exists() {
            assert!(start.elapsed() < Duration::from_mins(15), "{}", world.status("road"));
            sleep(Duration::from_millis(5));
        }
        let arrived = start.elapsed();
        assert_eq!(fs::read(to.join("file")).unwrap().len(), size);
        let all = start.elapsed();
        // Only one of these steps uses the slow connection.
        let sending = if up { arrived.saturating_sub(written) } else { all.saturating_sub(arrived) };
        let speed = |time: Duration| size as f64 / time.as_secs_f64() / 1000.0;
        let name = if up { "uploading" } else { "downloading" };
        println!(
            "{name}: {:.0} KB/s, with everything {:.0} KB/s (written after {written:.1?}, there after {arrived:.1?}, \
             read after {all:.1?})",
            speed(sending),
            speed(all)
        );
    }
}

/// What was sent at once is lost, so it must not be too much.
#[test]
fn large_files_arrive_although_connections_break_early() {
    if !isolated("large_files_arrive_although_connections_break_early") {
        return;
    }
    let mut world = World::new("break-early");
    let home = world.start("home");
    let _bad = BadLine::new(600_000);
    world.url = "http://127.0.0.1:7171".into();
    let road = world.start("road");
    for (n, (from, to)) in [(&road, &home), (&home, &road)].into_iter().enumerate() {
        let (name, bytes) = (format!("file {n}"), noise(n as u64, 5_000_000));
        fs::write(from.join(&name), &bytes).unwrap();
        wait("the file", || to.join(&name).exists());
        assert!(fs::read(to.join(&name)).unwrap() == bytes);
    }
}

/// Ends the other threads of a test, also if it fails.
struct SetOnDrop<'a>(&'a AtomicBool);

impl Drop for SetOnDrop<'_> {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

/// Two devices work together: one at home, one on the road, where packets get
/// lost, connections end, and sometimes nothing arrives for a while.
#[test]
#[ignore = "takes two minutes per seed, see `just road`"]
fn everything_arrives_over_bad_connections() {
    if !isolated("everything_arrives_over_bad_connections") {
        return;
    }
    const LINE: &str = "delay 25ms 5ms loss 2% rate 8mbit";
    let number = |name, usual| std::env::var(name).map_or(usual, |n| n.parse::<u64>().unwrap());
    let seeds = match std::env::var("SEED") {
        Ok(seed) => vec![seed.parse().unwrap()],
        Err(_) => (number("FROM", 0)..).take(number("SEEDS", 1) as usize).collect(),
    };
    let bad = BadLine::new(u64::MAX);
    degrade_line(LINE);
    for seed in seeds {
        println!("seed {seed}");
        let mut world = World::new(&format!("bad-connections-{seed}"));
        let home = world.start("home");
        world.url = "http://127.0.0.1:7171".into();
        let road = world.start("road");
        let done = AtomicBool::new(false);
        std::thread::scope(|scope| {
            let _end = SetOnDrop(&done);
            scope.spawn(|| {
                let mut rng = Rng::new(seed);
                while !done.load(Ordering::Relaxed) {
                    sleep(Duration::from_millis(500 + rng.below(4000) as u64));
                    if rng.percent(50) {
                        bad.cut();
                    } else {
                        change_line("loss 100%");
                        sleep(Duration::from_millis(rng.below(9000) as u64));
                        change_line(LINE);
                    }
                }
            });
            let mut rng = Rng::new(seed);
            for step in 0..12 {
                let (from, to) = if rng.percent(50) { (&home, &road) } else { (&road, &home) };
                let (count, size) = [(1, 100), (100, 2_000), (1, 300_000), (1, 1_500_000)][rng.below(4)];
                let what = format!("seed {seed}, step {step}, {count} files with {size} bytes");
                let folder = format!("folder {}", rng.below(4));
                let mut files: Vec<_> = (0..count)
                    .map(|n| (format!("{folder}/{n}"), noise(seed * 1_000_000 + step * 1000 + n, size)))
                    .collect();
                // Often only a small change in what is there.
                if let [(name, bytes)] = files.as_mut_slice()
                    && let Ok(old) = fs::read(from.join(name))
                    && old.len() > 1000
                    && rng.percent(70)
                {
                    let at = rng.below(old.len() - 1000);
                    *bytes = old;
                    bytes[at..at + 100].copy_from_slice(&noise(seed + step, 104)[..100]);
                }
                let start = Instant::now();
                fs::create_dir_all(from.join(&folder)).unwrap();
                for (name, bytes) in &files {
                    fs::write(from.join(name), bytes).unwrap();
                }
                assert!(start.elapsed() < Duration::from_secs(5), "saving waits for the network: {what}");
                for (name, bytes) in &files {
                    loop {
                        let begin = Instant::now();
                        let read = fs::read(to.join(name));
                        assert!(begin.elapsed() < Duration::from_secs(60), "a program hangs: {what}");
                        match read {
                            Ok(read) if read == *bytes => break,
                            Err(e) if e.kind() != io::ErrorKind::NotFound => panic!("{e}: {what}"),
                            _ => {}
                        }
                        assert!(start.elapsed() < Duration::from_secs(120), "{what}: {}", world.status("road"));
                        sleep(Duration::from_millis(20));
                    }
                }
                println!("  {what}: arrived after {:.1} s", start.elapsed().as_secs_f64());
            }
        });
        world.wait_until_safe("home");
        world.wait_until_safe("road");
        assert_same(&home, &road, "at the end");
    }
}

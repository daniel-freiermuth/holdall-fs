//! Real processes, a real mount and real `kill -9`.
//!
//! Every test runs in its own namespace, so it needs no special rights and
//! leaves no mounts behind. `SEED=42` repeats one random run.

use fileserver_simulator::Rng;
use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::thread::sleep;
use std::time::{Duration, Instant, UNIX_EPOCH};

const INSIDE: &str = "FILESERVER_TEST_INSIDE";
const SERVE: &str = "FILESERVER_TEST_SERVE";

/// Runs the calling test again inside a namespace. Returns true there.
fn isolated(test: &str) -> bool {
    if std::env::var_os(INSIDE).is_some() {
        return true;
    }
    let status = Command::new("unshare")
        .args(["--user", "--map-root-user", "--mount", "--net", "--pid", "--fork", "--kill-child", "--mount-proc"])
        .args(["sh", "-c", "ip link set lo up && exec \"$0\" \"$@\""])
        .arg(std::env::current_exe().expect("a test has a path"))
        .args(["--exact", test, "--nocapture"])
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
        fileserver_server::serve(Path::new(&folder), listener).await.unwrap();
    });
}

struct World {
    root: PathBuf,
    server: Option<Child>,
    clients: BTreeMap<String, Child>,
}

impl World {
    fn new(test: &str) -> Self {
        let root = Path::new(env!("CARGO_TARGET_TMPDIR")).join(test);
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let mut world = Self { root, server: None, clients: BTreeMap::new() };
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
            fs::write(&token, fileserver_server::devices::add(&self.root.join("server"), client).unwrap()).unwrap();
        }
        let mut command = Command::new(env!("CARGO_BIN_EXE_fileserver-client"));
        command.args(["--server", "http://127.0.0.1:7070", "--token-file"]).arg(token);
        command.arg("--data").arg(self.data(client)).arg(self.mountpoint(client));
        command
    }

    fn start(&mut self, client: &str) -> PathBuf {
        let mountpoint = self.mountpoint(client);
        fs::create_dir_all(&mountpoint).unwrap();
        for _ in 0..50 {
            let mut child = self.command(client).spawn().unwrap();
            for _ in 0..200 {
                if is_mounted(&mountpoint) {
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
        wait("the unmount", || !is_mounted(&self.mountpoint(client)));
    }

    fn status(&self, client: &str) -> String {
        fs::read_to_string(self.data(client).join("status")).unwrap_or_default()
    }

    /// Waits until this client has nothing pending any more.
    fn wait_until_safe(&self, client: &str) {
        // A status from before the last change may still be there.
        sleep(Duration::from_millis(1500));
        wait_or("everything to be safe", || self.status(client) == "Connected\nAll safe\n", || self.status(client));
    }
}

impl Drop for World {
    fn drop(&mut self) {
        for child in self.clients.values_mut().chain(&mut self.server) {
            let _ = child.kill();
            let _ = child.wait();
        }
        if !std::thread::panicking() {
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

#[derive(Debug, PartialEq)]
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
            (0..1 + rng.below(3)).map(|_| names[rng.below(names.len())]).collect()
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
    let seeds = match std::env::var("SEED") {
        Ok(seed) => vec![seed.parse().unwrap()],
        Err(_) => (0..std::env::var("SEEDS").map_or(3, |n| n.parse().unwrap())).collect(),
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

    // A program that has the old version open keeps it.
    let mut open = File::open(two.join("report.txt")).unwrap();
    fs::write(one.join("report.txt"), "second").unwrap();
    wait("the new version", || fs::read(two.join("report.txt")).is_ok_and(|b| b == b"second"));
    let mut old = String::new();
    open.read_to_string(&mut old).unwrap();
    assert_eq!(old, "first");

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
    let new = File::open(one.join("temporary")).unwrap();
    fs::rename(one.join("temporary"), &path).unwrap();
    replaced.write_all(b" too late").unwrap();
    drop(replaced);
    assert_eq!(fs::read(&path).unwrap(), b"replacement");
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

/// Numbers of a new data folder start again. Without the check, the server
/// would take new files for old ones it already has.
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

#[test]
fn a_full_disk_is_reported_and_harms_nothing() {
    if !isolated("a_full_disk_is_reported_and_harms_nothing") {
        return;
    }
    let mut world = World::new("full");
    fs::create_dir(world.data("one")).unwrap();
    let mount = ["-t", "tmpfs", "-o", "size=30m", "small"];
    assert!(Command::new("mount").args(mount).arg(world.data("one")).status().unwrap().success());
    let one = world.start("one");
    fs::write(one.join("small"), "kept").unwrap();
    fs::write(one.join("large"), vec![1; 5_000_000]).unwrap();

    let error = fs::write(one.join("large"), vec![2; 60_000_000]).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::StorageFull);
    assert_eq!(fs::read(one.join("small")).unwrap(), b"kept");

    world.kill("one");
    let one = world.start("one");
    assert_eq!(fs::read(one.join("small")).unwrap(), b"kept");
    assert!(one.join("large").exists());
}

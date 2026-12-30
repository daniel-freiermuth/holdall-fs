//! A server and a laptop, each with its own disk.

use super::disk::{BLOCK, Disk, Refuse};
use super::model::{Item, Model, Op, Tree, contents, differences, read_tree};
use super::vm::CLIENT;
use fuser::BackgroundSession;
use holdall_simulator::Rng;
use holdall_storage::{Contents, has_one_name, hash_file};
use std::fs::File;
use std::io::Write;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
use std::thread::{self, sleep};
use std::time::{Duration, Instant};
use std::{fs, io};

/// Not our fault.
pub(crate) const BROKEN: &str = "the file system itself is broken, see number 61 in the backlog";
pub(crate) const SERVE: &str = "HOLDALL_TEST_SERVE";

fn run(program: &str, args: &[&str]) -> Result<String, String> {
    let out = Command::new(program).args(args).output().unwrap_or_else(|e| panic!("{program}: {e}"));
    let text = |bytes: Vec<u8>| String::from_utf8_lossy(&bytes).trim().to_owned();
    if out.status.success() { Ok(text(out.stdout)) } else { Err(format!("{program} {args:?}: {}", text(out.stderr))) }
}

fn is_mounted(path: &Path) -> bool {
    let path = path.to_str().unwrap();
    fs::read_to_string("/proc/self/mounts").unwrap().lines().any(|l| l.split(' ').nth(1) == Some(path))
}

fn wait(seconds: u64, done: impl Fn() -> bool) -> bool {
    let start = Instant::now();
    while !done() {
        if start.elapsed() > Duration::from_secs(seconds) {
            return false;
        }
        sleep(Duration::from_millis(10));
    }
    true
}

/// A computer with one disk, on which one program works.
pub(crate) struct Machine {
    pub(crate) disk: Disk,
    system: &'static str,
    file: PathBuf,
    pub(crate) folder: PathBuf,
    device: String,
    program: Option<Child>,
    _disk: BackgroundSession,
}

impl Machine {
    pub(crate) fn new(name: &str, system: &'static str) -> Self {
        let (raw, folder) = (format!("/tmp/{name}.raw"), PathBuf::from(format!("/tmp/{name}")));
        fs::create_dir_all(&raw).unwrap();
        fs::create_dir_all(&folder).unwrap();
        let disk = Disk::new();
        let (session, file) = disk.mount(Path::new(&raw));
        let mut machine = Self { disk, system, file, folder, device: String::new(), program: None, _disk: session };
        machine.connect();
        run(&format!("mkfs.{system}"), &["-q", &machine.device]).unwrap();
        machine.mount();
        machine
    }

    fn connect(&mut self) {
        let args = ["--find", "--show", "--direct-io=on", "--sector-size", "4096", self.file.to_str().unwrap()];
        self.device = run("losetup", &args).unwrap();
    }

    fn mount(&self) {
        run("mount", &["-t", self.system, &self.device, self.folder.to_str().unwrap()])
            .unwrap_or_else(|e| panic!("{BROKEN}: {e}"));
    }

    fn kill(&mut self) {
        if let Some(mut program) = self.program.take() {
            program.kill().unwrap();
            program.wait().unwrap();
        }
    }

    /// After a cut.
    pub(crate) fn power_on(&mut self) {
        assert!(self.disk.is_dead());
        self.kill();
        let folder = self.folder.clone();
        let unmounted = wait(20, || run("umount", &[folder.to_str().unwrap()]).is_ok() || !is_mounted(&folder));
        assert!(unmounted, "{} is still in use", self.folder.display());
        run("losetup", &["--detach", &self.device]).unwrap();
        let device = self.device.clone();
        assert!(wait(20, || run("losetup", &[&device]).is_err()), "{device} is still in use");
        self.disk.revive();
        self.connect();
        self.mount();
    }

    /// Like the system does on its own after some time. Afterwards nothing comes
    /// from its memory any more.
    pub(crate) fn write_back(&self) {
        let _ = fs::File::open(&self.folder).map(rustix::fs::syncfs);
        fs::write("/proc/sys/vm/drop_caches", "1").unwrap();
    }

    /// Some failures make a file system refuse everything until a restart.
    fn is_usable(&self) -> bool {
        let probe = self.folder.join("probe");
        fs::write(&probe, "x").and_then(|()| fs::File::open(&probe)?.sync_all()).is_ok()
            && fs::remove_file(probe).is_ok()
    }

    /// Where these files are on the disk.
    fn blocks(&self, names: &[&str]) -> Vec<Range<u64>> {
        assert_eq!(self.system, "ext4", "others have no fixed places");
        let mut found = Vec::new();
        for path in names.iter().map(|n| self.folder.join(n)).filter(|p| p.exists()) {
            // "   0:        0..      31:      33024..     33055:     32: .."
            for line in run("filefrag", &["-v", &format!("-b{BLOCK}"), path.to_str().unwrap()]).unwrap().lines() {
                let fields: Vec<&str> = line.split(':').collect();
                if let Some((first, last)) = fields.get(2).and_then(|f| f.split_once(".."))
                    && let (Ok(first), Ok(last)) = (first.trim().parse::<u64>(), last.trim().parse::<u64>())
                {
                    found.push(first..last + 1);
                }
            }
        }
        found
    }
}

impl Drop for Machine {
    fn drop(&mut self) {
        self.kill();
        let _ = run("umount", &[self.folder.to_str().unwrap()]);
        let _ = run("losetup", &["--detach", &self.device]);
    }
}

#[derive(Default)]
struct Counts {
    laptop_cuts: u64,
    server_cuts: u64,
    refused: u64,
    undone: u64,
    downloads: u64,
}

pub(crate) struct World {
    pub name: String,
    server: Machine,
    laptop: Machine,
    files: PathBuf,
    model: Model,
    log: Vec<String>,
    counts: Counts,
}

impl World {
    pub(crate) fn new(system: &'static str, name: String) -> Self {
        let server = Machine::new("server", system);
        let laptop = Machine::new("laptop", system);
        for device in ["laptop", "other"] {
            let token = holdall_server::devices::add(&server.folder.join("data"), device).unwrap();
            fs::write(format!("/tmp/{device}.token"), token).unwrap();
        }
        let files = PathBuf::from("/tmp/files");
        fs::create_dir_all(&files).unwrap();
        let (model, log, counts) = (Model::new(), Vec::new(), Counts::default());
        let mut world = Self { name, server, laptop, files, model, log, counts };
        world.start_server();
        world.start_client("laptop");
        world
    }

    fn fail(&self, what: &str) -> ! {
        println!("{}: {}", self.name, self.summary());
        let status = self.status();
        let log = self.log[self.log.len().saturating_sub(60)..].join("\n");
        println!("--- status\n{status}--- log\n{log}");
        for (name, machine) in [("client", &self.laptop), ("server", &self.server)] {
            println!("--- {name}, files\n{}", list(&machine.folder.join("data")));
        }
        if let Err(e) = self.print_records() {
            println!("--- the client's database can't be read: {e}");
        }
        panic!("{}: {what}", self.name);
    }

    fn status(&self) -> String {
        let mut command = Command::new(CLIENT);
        let output = command.arg("--data").arg(self.laptop.folder.join("data")).arg("status").output().unwrap();
        String::from_utf8_lossy(&output.stdout).into_owned()
    }

    fn print_records(&self) -> io::Result<()> {
        use holdall_core::disk::ClientLists;
        for name in ["client.db", "client.db-wal"] {
            fs::copy(self.laptop.folder.join("data").join(name), Path::new("/tmp").join(name))?;
        }
        let db = holdall_storage::Db::<holdall_core::client::ClientWrite>::open(Path::new("/tmp/client.db"))?;
        let state = db.load()?;
        println!("--- records, position {:?}, recovery {:?}", state.reached, state.recovery);
        for (id, record) in &state.records {
            println!("{record:?}\n    before: {:?}", db.synced(*id));
        }
        Ok(())
    }

    fn note(&mut self, what: impl Into<String>) {
        self.log.push(what.into());
    }

    fn start_server(&mut self) {
        if !self.try_start_server() {
            self.fail("the server does not start");
        }
    }

    fn try_start_server(&mut self) -> bool {
        let mut command = Command::new(std::env::current_exe().unwrap());
        command
            .args(["--exact", "server_process"])
            .env(SERVE, self.server.folder.join("data"))
            .arg("--nocapture")
            .stdout(Stdio::null());
        let child = command.spawn().unwrap();
        let answers = || std::net::TcpStream::connect("127.0.0.1:7070").is_ok();
        let started = wait(20, || answers() || child_ended(&child)) && answers();
        self.server.program = Some(child);
        started
    }

    fn start_client(&mut self, device: &str) {
        if !(0..20).any(|_| self.try_start_client(device)) {
            self.fail("the client does not start");
        }
    }

    fn try_start_client(&mut self, device: &str) -> bool {
        let _ = run("umount", &["-l", self.files.to_str().unwrap()]);
        let mut command = Command::new(CLIENT);
        command.arg("--data").arg(self.laptop.folder.join("data")).arg("mount");
        command.args(["--server", "http://127.0.0.1:7070", "--keep-free", "0", "--upload-open-after", "3"]);
        command.arg("--token-file").arg(format!("/tmp/{device}.token")).arg(&self.files);
        let mut child = command.spawn().unwrap();
        if wait(10, || is_mounted(&self.files) || child_ended(&child)) && is_mounted(&self.files) {
            self.laptop.program = Some(child);
            return true;
        }
        let _ = child.kill();
        let _ = child.wait();
        sleep(Duration::from_millis(100));
        false
    }

    fn step(&mut self, rng: &mut Rng) -> io::Result<()> {
        let op = self.model.random_op(rng);
        self.model.expect(&op);
        let result = op.run(&self.files);
        self.log.push(format!("{:.100} {:?}", format!("{op:?}"), result.as_ref().map_err(io::Error::raw_os_error)));
        // A sync that returns after a cut may have been too late.
        if result.is_ok() && matches!(op, Op::Sync(_)) && !self.laptop.disk.is_dead() {
            self.model.synced();
        }
        result
    }

    pub(crate) fn work(&mut self, rng: &mut Rng, steps: usize) {
        for _ in 0..rng.below(steps) {
            if let Err(e) = self.step(rng) {
                self.fail(&format!("something failed on a healthy disk: {e}"));
            }
            if rng.percent(10) {
                sleep(Duration::from_millis(rng.below(1500) as u64));
            }
        }
    }

    /// Works on until the power goes off.
    fn work_until_dead(&mut self, rng: &mut Rng, server: bool) {
        let disk = if server { &self.server.disk } else { &self.laptop.disk }.clone();
        disk.cut_after(rng.below(60), rng);
        for _ in 0..60 {
            let result = self.step(rng);
            if disk.is_dead() {
                break;
            }
            if let Err(e) = result {
                self.fail(&format!("something failed on a healthy disk: {e}"));
            }
            sleep(Duration::from_millis(rng.below(50) as u64));
        }
        disk.cut(rng);
        self.note(format!("== power cut, server: {server}"));
    }

    pub(crate) fn cut_laptop(&mut self, rng: &mut Rng) {
        self.work_until_dead(rng, false);
        self.restart_laptop();
    }

    fn restart_laptop(&mut self) {
        self.counts.laptop_cuts += 1;
        self.laptop.kill();
        self.laptop.power_on();
        self.start_client("laptop");
        self.accept();
    }

    pub(crate) fn cut_server(&mut self, rng: &mut Rng) {
        self.work_until_dead(rng, true);
        self.restart_server();
    }

    fn restart_server(&mut self) {
        self.counts.server_cuts += 1;
        self.server.power_on();
        self.start_server();
    }

    pub(crate) fn kill_both(&mut self) {
        self.note("== kill");
        self.laptop.kill();
        self.server.kill();
        self.start_server();
        self.start_client("laptop");
        self.accept();
    }

    /// The client shows cached files without checking them, so a cut must never
    /// leave a damaged one.
    fn check_cache(&self) {
        let cache = Contents::open(self.laptop.folder.join("data/cache")).unwrap();
        for content in cache.list().unwrap() {
            // The client may remove it at the same time.
            let path = cache.path(content);
            if !cache.is_intact(content).unwrap() && path.exists() {
                // This is a mistake of the file system, which the client notices.
                if fs::File::open(&path).and_then(|f| has_one_name(&f)).is_ok_and(|one| !one) {
                    println!("the file system has mixed up files: {}", path.display());
                    continue;
                }
                let found = fs::File::open(&path).and_then(|f| hash_file(&f));
                self.fail(&format!("a cached file is damaged: {} contains {found:?}", path.display()));
            }
        }
    }

    /// Compares the folder with everything that may be left.
    fn accept(&mut self) {
        // Nothing may come from the memory of the system.
        fs::write("/proc/sys/vm/drop_caches", "3").unwrap();
        self.check_cache();
        let mut found = read_tree(&self.files);
        for _ in 0..100 {
            if found.is_ok() {
                break;
            }
            sleep(Duration::from_millis(100)); // Something may have to be downloaded.
            found = read_tree(&self.files);
        }
        match found.map_err(|e| format!("can't be read: {e}")).and_then(|f| self.model.accept(&f)) {
            Ok(undone) => {
                self.counts.undone += undone as u64;
                self.note(format!("== fits, {undone} steps undone"));
            }
            Err(e) => self.fail(&e),
        }
    }

    pub(crate) fn something_to_refuse(&mut self, rng: &mut Rng, laptop: bool) -> Refuse {
        let (machine, name) = if laptop { (&self.laptop, "client") } else { (&self.server, "server") };
        match rng.below(4) {
            0 => Refuse::Everything,
            1 => Refuse::Databases,
            2 if machine.system == "ext4" => {
                let names = [format!("data/{name}.db"), format!("data/{name}.db-wal")];
                Refuse::Blocks(machine.blocks(&names.each_ref().map(String::as_str)))
            }
            _ => Refuse::Contents,
        }
    }

    pub(crate) fn laptop_refuses(&mut self, rng: &mut Rng, what: Refuse) {
        self.note(format!("== the laptop's disk refuses {what:?}"));
        let before = self.laptop.disk.refused();
        self.laptop.disk.refuse(what);
        self.model.failing = true;
        if rng.percent(50) {
            // The first sync after a start writes to the database itself.
            self.laptop.kill();
            if !self.try_start_client("laptop") {
                self.note("== the client does not start with this disk");
                self.laptop.disk.refuse(Refuse::Nothing);
                if self.laptop.is_usable() {
                    self.start_client("laptop");
                }
            }
        }
        // Without the client this would be a normal folder.
        let steps = if self.laptop.program.is_some() { rng.below(30) } else { 0 };
        for _ in 0..steps {
            if self.step(rng).is_err() {
                break;
            }
            sleep(Duration::from_millis(rng.below(100) as u64));
        }
        self.laptop.disk.refuse(Refuse::Nothing);
        self.counts.refused += self.laptop.disk.refused() - before;
        self.note("== it works again");
        if self.laptop.is_usable() {
            // Like a program that tries again. Success must mean something.
            let sync = Op::Sync(PathBuf::new());
            if !wait(20, || sync.run(&self.files).is_ok()) {
                self.fail("the client does not recover");
            }
            // What the program sees now is what was synced, up to the last step.
            match read_tree(&self.files).map_err(|e| e.to_string()).and_then(|f| self.model.accept(&f)) {
                Ok(undone) => self.note(format!("== synced, {undone} steps undone")),
                Err(e) => self.fail(&format!("after refused writes: {e}")),
            }
        } else {
            self.note("== the file system has given up");
        }
        self.laptop.disk.cut(rng);
        self.note("== power cut");
        self.restart_laptop();
    }

    /// A save fails in the background, and a program goes on with this file.
    pub(crate) fn append_after_failure(&mut self, rng: &mut Rng) {
        for round in 0..60 {
            let path = PathBuf::from(format!("report {round}"));
            let ops = [Op::Create(path.clone()), Op::Save(path.clone(), contents(rng, 5000)), Op::Sync(path.clone())];
            for op in ops {
                self.model.expect(&op);
                op.run(&self.files).unwrap();
            }
            self.model.synced();
            self.laptop.disk.refuse(Refuse::Contents);
            self.model.failing = true;
            let save = Op::Save(path.clone(), contents(rng, 5000));
            let append = Op::Append(path, contents(rng, 5000));
            self.model.expect(&save);
            if round % 3 == 0 {
                let _ = save.run(&self.files);
                self.laptop.write_back();
            } else {
                // It fails while the client is saving.
                let saved = AtomicBool::new(false);
                thread::scope(|scope| {
                    scope.spawn(|| {
                        while !saved.load(Relaxed) {
                            self.laptop.write_back();
                        }
                    });
                    let _ = save.run(&self.files);
                    saved.store(true, Relaxed);
                });
            }
            self.laptop.disk.refuse(Refuse::Nothing);
            self.model.expect(&append);
            let _ = append.run(&self.files);
            let sync = Op::Sync(PathBuf::new());
            if !wait(20, || sync.run(&self.files).is_ok()) {
                self.fail("the client does not recover");
            }
            self.accept();
        }
    }

    /// Saving fails, and the client saves the same content again in another
    /// file. The program still has the first one open and goes on with it.
    pub(crate) fn go_on_after_failure(&mut self, rng: &mut Rng) {
        for round in 0..5 {
            let path = self.files.join(format!("open {round}"));
            let (first, second) = (contents(rng, 50_000), contents(rng, 5000));
            let mut file = File::create(&path).unwrap();
            file.write_all(&first).unwrap();
            self.laptop.disk.refuse(Refuse::Contents);
            assert!(file.sync_all().is_err(), "the disk refuses");
            self.laptop.disk.refuse(Refuse::Nothing);
            if !wait(20, || File::open(&self.files).and_then(|f| f.sync_all()).is_ok()) {
                self.fail("the client does not recover");
            }
            self.laptop.write_back();
            let saved = file.write_all(&second).and_then(|()| file.sync_all()).is_ok();
            self.laptop.disk.cut_everything();
            self.laptop.power_on();
            self.start_client("laptop");
            drop(file);
            let found = fs::read(&path).unwrap();
            let both = [&first[..], &second[..]].concat();
            if found != both && (saved || !(found.is_empty() || found == first[..])) {
                self.fail(&format!("{} has {} wrong bytes, saved: {saved}", path.display(), found.len()));
            }
        }
    }

    /// The disk loses a part of a file that stays open. What is uploaded
    /// meanwhile must not contain the gap.
    pub(crate) fn copy_after_failure(&mut self, rng: &mut Rng) {
        for round in 0..5 {
            let path = self.files.join(format!("log {round}"));
            let (first, second) = (contents(rng, 5000), contents(rng, 50_000));
            let mut file = File::create(&path).unwrap();
            file.write_all(&first).unwrap();
            file.sync_all().unwrap();
            self.laptop.disk.refuse(Refuse::Contents);
            file.write_all(&second).unwrap();
            self.laptop.write_back();
            self.laptop.disk.refuse(Refuse::Nothing);
            sleep(Duration::from_secs(6));
            self.laptop.disk.cut_everything();
            self.laptop.power_on();
            self.start_client("laptop");
            drop(file);
            let found = fs::read(&path).unwrap();
            if found != first[..] && found != [&first[..], &second[..]].concat() {
                self.fail(&format!("{} has {} wrong bytes", path.display(), found.len()));
            }
        }
    }

    /// The disk refuses a version that is replaced right away, and the client
    /// is started again before it gets to it.
    pub(crate) fn replace_after_failure(&mut self, rng: &mut Rng) {
        let path = PathBuf::from("draft");
        let create = Op::Create(path.clone());
        self.model.expect(&create);
        create.run(&self.files).unwrap();
        for round in 0..12 {
            self.laptop.disk.refuse(Refuse::Contents);
            self.model.failing = true;
            for size in [10, 100_000, 5000] {
                let save = Op::Save(path.clone(), contents(rng, size));
                self.model.expect(&save);
                let _ = save.run(&self.files);
                sleep(Duration::from_millis(rng.below(500) as u64));
            }
            if round % 3 > 0 {
                let _ = Op::Sync(PathBuf::new()).run(&self.files);
                self.laptop.kill();
            }
            self.laptop.disk.refuse(Refuse::Nothing);
            if round % 3 > 0 {
                self.start_client("laptop");
            }
            let sync = Op::Sync(PathBuf::new());
            if !wait(20, || sync.run(&self.files).is_ok()) {
                self.fail("the client does not recover");
            }
            match read_tree(&self.files).map_err(|e| e.to_string()).and_then(|f| self.model.accept(&f)) {
                Ok(_) => {}
                Err(e) => self.fail(&e),
            }
            self.laptop.disk.cut_everything();
            self.restart_laptop();
        }
    }

    pub(crate) fn server_refuses(&mut self, rng: &mut Rng, what: Refuse) {
        self.note(format!("== the server's disk refuses {what:?}"));
        let before = self.server.disk.refused();
        self.server.disk.refuse(what);
        if rng.percent(50) {
            self.server.kill();
            if !self.try_start_server() {
                self.note("== the server does not start with this disk");
            }
        }
        self.work(rng, 25);
        sleep(Duration::from_millis(rng.below(2000) as u64));
        self.server.disk.refuse(Refuse::Nothing);
        self.counts.refused += self.server.disk.refused() - before;
        self.note("== it works again");
        if self.server.is_usable() && rng.percent(70) {
            self.wait_until_safe();
        }
        self.server.disk.cut(rng);
        self.note("== power cut");
        self.restart_server();
    }

    fn wait_until_safe(&mut self) {
        let safe = |status: String| {
            let unfinished = ["Still loading", "pending\n", "attention\n", "not uploaded\n"];
            status.starts_with("Connected\n") && !unfinished.iter().any(|w| status.contains(w))
        };
        let end = Instant::now() + Duration::from_secs(60);
        while !wait(1, || safe(self.status())) {
            // A failing server may end itself; something has to start it again.
            if child_ended(self.server.program.as_ref().unwrap()) {
                self.note("== the server has ended itself");
                self.server.kill();
                self.start_server();
            } else if Instant::now() > end {
                self.fail("not everything gets uploaded");
            }
        }
    }

    fn compare(&self, what: &str) {
        let expected = self.model.tree();
        let mut last = String::new();
        let same = || match read_tree(&self.files) {
            Ok(found) => differences(&found, &expected),
            Err(e) => e.to_string(),
        };
        for _ in 0..100 {
            last = same();
            if last.is_empty() {
                return;
            }
            sleep(Duration::from_millis(100));
        }
        self.fail(&format!("{what}: {last}"));
    }

    /// Everything must have reached the server, for another device to see.
    pub(crate) fn finish(&mut self) {
        self.wait_until_safe();
        self.compare("at the end");
        self.note("== another laptop");
        // A last cut shows whether the server has really stored it.
        self.server.disk.cut(&mut Rng::new(0));
        self.restart_server();
        self.laptop.kill();
        let _ = run("umount", &["-l", self.files.to_str().unwrap()]);
        self.laptop = Machine::new("laptop2", self.laptop.system);
        self.start_client("other");
        self.wait_until_safe();
    }

    /// Downloaded files may be missing after a cut, but never wrong.
    pub(crate) fn cut_while_downloading(&mut self, rng: &mut Rng, what: Refuse) {
        self.note(format!("== downloading, the disk refuses {what:?}"));
        let expected = Arc::new(self.model.tree());
        let before = self.laptop.disk.refused();
        self.laptop.disk.refuse(what);
        let read = Arc::new(AtomicU64::new(0));
        let reader = {
            let (files, expected, read, mut own) =
                (self.files.clone(), expected.clone(), read.clone(), Rng::new(rng.next_u64()));
            thread::spawn(move || read_some(&files, &expected, &read, &mut own))
        };
        sleep(Duration::from_millis(rng.below(1500) as u64));
        self.laptop.disk.refuse(Refuse::Nothing);
        self.counts.refused += self.laptop.disk.refused() - before;
        self.laptop.disk.cut_after(rng.below(100), rng);
        sleep(Duration::from_millis(rng.below(3000) as u64));
        self.laptop.disk.cut(rng);
        self.note("== power cut");
        self.laptop.kill();
        if let Err(e) = reader.join().unwrap() {
            self.fail(&e);
        }
        self.counts.downloads += read.load(Relaxed);
        self.counts.laptop_cuts += 1;
        self.laptop.power_on();
        self.start_client("other");
        fs::write("/proc/sys/vm/drop_caches", "3").unwrap();
        self.check_cache();
        self.compare("downloaded files");
        // The next round starts with an empty cache again.
        self.laptop.kill();
        let _ = run("umount", &["-l", self.files.to_str().unwrap()]);
        for folder in ["cache", "partial"] {
            fs::remove_dir_all(self.laptop.folder.join("data").join(folder)).unwrap();
        }
        self.start_client("other");
    }

    pub(crate) fn summary(&self) -> String {
        let c = &self.counts;
        let (kept, lost) = self.laptop.disk.kept_and_lost();
        let (server_kept, server_lost) = self.server.disk.kept_and_lost();
        format!(
            "{} cuts of the laptop, {} of the server, {} unflushed blocks kept, {} lost, {} writes refused, \
             {} steps undone, {} files downloaded",
            c.laptop_cuts,
            c.server_cuts,
            kept + server_kept,
            lost + server_lost,
            c.refused,
            c.undone,
            c.downloads
        )
    }
}

/// Everything in the folder except the many empty folders.
fn list(folder: &Path) -> String {
    let mut out = String::new();
    let mut folders = vec![folder.to_owned()];
    while let Some(folder) = folders.pop() {
        for entry in fs::read_dir(folder).into_iter().flatten().flatten() {
            match entry.metadata() {
                Ok(meta) if meta.is_dir() => folders.push(entry.path()),
                Ok(meta) => out.extend([format!("{} {}\n", entry.path().display(), meta.len())]),
                Err(e) => out.extend([format!("{}: {e}\n", entry.path().display())]),
            }
        }
    }
    out
}

/// Reads files until the client is gone. Errors are fine, wrong bytes are not.
fn read_some(root: &Path, expected: &Tree, read: &AtomicU64, rng: &mut Rng) -> Result<(), String> {
    use std::os::unix::fs::FileExt;
    let files: Vec<_> = expected
        .iter()
        .filter_map(|(p, i)| if let Item::File { bytes, .. } = i { Some((p, bytes)) } else { None })
        .collect();
    let end = Instant::now() + Duration::from_secs(5);
    while Instant::now() < end {
        let Some((path, bytes)) = rng.pick(&files) else { return Ok(()) };
        let Ok(file) = fs::File::open(root.join(path)) else {
            sleep(Duration::from_millis(5));
            continue;
        };
        let start = rng.below(bytes.len() + 1);
        let len = if rng.percent(50) { bytes.len() - start } else { rng.below(bytes.len() - start + 1) };
        let mut found = vec![0; len];
        if file.read_exact_at(&mut found, start as u64).is_ok() {
            if found != bytes[start..start + len] {
                return Err(format!("{} is wrong at {start}, {len} bytes", path.display()));
            }
            read.fetch_add(1, Relaxed);
        }
    }
    Ok(())
}

fn child_ended(child: &Child) -> bool {
    // Without waiting for it, which would need a mutable child.
    let stat = fs::read_to_string(format!("/proc/{}/stat", child.id())).unwrap_or_default();
    stat.rsplit(") ").next().is_none_or(|s| s.is_empty() || s.starts_with('Z'))
}

//! Starts this test program again as the only program of a virtual machine.

use std::collections::BTreeSet;
use std::fmt::Write;
use std::io::{BufRead, BufReader};
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::{env, fs};

const INSIDE: &str = "FILESERVER_POWER_INSIDE";
const PASSED: &str = "== the machine is done ==";
pub(crate) const CLIENT: &str = "/fileserver-client";
const DRIVERS: [&str; 4] = ["loop", "fuse", "ext4", "btrfs"];
const TOOLS: [&str; 12] = [
    "bash",
    "mount",
    "umount",
    "losetup",
    "ip",
    "insmod",
    "filefrag",
    "fusermount3",
    "mkfs.ext4",
    "mkfs.btrfs",
    "dmesg",
    "sleep",
];

fn output(command: &mut Command) -> String {
    let out = command.output().unwrap_or_else(|e| panic!("{command:?}: {e}"));
    assert!(out.status.success(), "{command:?}: {}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8(out.stdout).unwrap()
}

/// A kernel image and the modules for `DRIVERS` in the order to load them,
/// preferably what runs now.
fn kernel() -> (PathBuf, Vec<PathBuf>) {
    let running = output(Command::new("uname").arg("-r")).trim().to_owned();
    let others = fs::read_dir("/usr/lib/modules").unwrap();
    let others = others.map(|e| e.unwrap().file_name().into_string().unwrap());
    let fits = |version: String| {
        let places = [format!("/usr/lib/modules/{version}/vmlinuz"), format!("/boot/vmlinuz-{version}")];
        let kernel = places.into_iter().map(PathBuf::from).find(|p| p.exists())?;
        let mut modules = Vec::new();
        for driver in DRIVERS {
            // "insmod /lib/modules/../loop.ko.zst" or "builtin loop"
            let out = Command::new("modprobe").args(["-S", &version, "--show-depends", driver]).output().ok()?;
            if !out.status.success() {
                return None;
            }
            for line in String::from_utf8(out.stdout).ok()?.lines() {
                let module = line.strip_prefix("insmod ").and_then(|l| l.split_whitespace().next());
                modules.extend(module.map(PathBuf::from).filter(|m| !modules.contains(m)));
            }
        }
        Some((kernel, modules))
    };
    std::iter::once(running).chain(others).find_map(fits).expect("there is no usable kernel")
}

fn copy(from: &Path, root: &Path, to: &str) {
    let to = root.join(to.trim_start_matches('/'));
    fs::create_dir_all(to.parent().unwrap()).unwrap();
    fs::copy(from, &to).unwrap_or_else(|e| panic!("{}: {e}", from.display()));
    fs::set_permissions(to, fs::Permissions::from_mode(0o755)).unwrap();
}

fn build(folder: &Path, modules: &[PathBuf]) {
    let root = folder.join("root");
    for name in ["usr/bin", "usr/lib", "proc", "sys", "dev", "tmp", "etc"] {
        fs::create_dir_all(root.join(name)).unwrap();
    }
    for (name, target) in [("bin", "usr/bin"), ("sbin", "usr/bin"), ("lib", "usr/lib"), ("lib64", "usr/lib")] {
        symlink(target, root.join(name)).unwrap();
    }
    fs::write(root.join("etc/mtab"), "").unwrap();

    let mut programs: Vec<(PathBuf, String)> = vec![
        (env::current_exe().unwrap(), "/test".into()),
        (env!("CARGO_BIN_EXE_fileserver-client").into(), CLIENT.into()),
    ];
    for tool in TOOLS {
        let path = output(Command::new("sh").args(["-c", &format!("command -v {tool}")]));
        programs.push((path.trim().into(), format!("/usr/bin/{tool}")));
    }
    let mut libraries = BTreeSet::new();
    for (program, to) in &programs {
        copy(program, &root, to);
        // "libc.so.6 => /usr/lib/libc.so.6 (0x..)" or "/lib64/ld-linux.. (0x..)"
        for line in output(Command::new("ldd").arg(program)).lines() {
            libraries.extend(line.split_whitespace().find(|w| w.starts_with('/')).map(str::to_owned));
        }
    }
    for library in libraries {
        copy(Path::new(&library), &root, &library);
    }
    for module in modules {
        copy(module, &root, module.to_str().unwrap());
    }
}

/// Returns true inside of the machine. Outside it runs the test there.
pub(crate) fn inside(test: &str) -> bool {
    if env::var_os(INSIDE).is_some() {
        return true;
    }
    let folder = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("power-{}", std::process::id()));
    let _ = fs::remove_dir_all(&folder);
    fs::create_dir_all(&folder).unwrap();
    let (kernel, modules) = kernel();
    build(&folder, &modules);
    let mut set = String::new();
    for name in ["SEED", "SEEDS", "FROM", "ROUNDS", "SYSTEM"] {
        if let Ok(value) = env::var(name) {
            let _ = writeln!(set, "export {name}={value}");
        }
    }
    let mut load = String::new();
    for module in &modules {
        let _ = writeln!(load, "insmod {}", module.display());
    }
    let init = format!(
        "#!/usr/bin/bash
export PATH=/usr/bin RUST_BACKTRACE=1 {INSIDE}=1
{set}
mount -t proc proc /proc
mount -t sysfs sys /sys
mount -t devtmpfs dev /dev
dmesg -n 1
mount -t tmpfs -o size=100% tmp /tmp
{load}ip link set lo up
if /test --exact {test} --nocapture --include-ignored; then echo '{PASSED}'; else dmesg; fi
sleep 1
echo o > /proc/sysrq-trigger
sleep 60
"
    );
    fs::write(folder.join("root/init"), init).unwrap();
    fs::set_permissions(folder.join("root/init"), fs::Permissions::from_mode(0o755)).unwrap();
    let pack = "cd root && find . -print0 | cpio --quiet --null -o -H newc > ../root.cpio && rm -r ../root";
    output(Command::new("sh").args(["-c", pack]).current_dir(&folder));

    let program = env::var("QEMU").unwrap_or("qemu-system-x86_64".into());
    let mut machine = Command::new(&program);
    machine.args(["-enable-kvm", "-cpu", "host", "-smp", "4", "-m", "4G", "-nodefaults", "-display", "none"]);
    machine.args(["-serial", "stdio", "-no-reboot", "-append", "console=ttyS0 quiet loglevel=2 panic=-1"]);
    machine.arg("-kernel").arg(kernel).arg("-initrd").arg(folder.join("root.cpio"));
    let mut machine = machine.stdin(Stdio::null()).stdout(Stdio::piped()).spawn().unwrap_or_else(|e| {
        panic!("{program} can't be started ({e}); install the package `qemu-system-x86` or set QEMU to its path")
    });
    let mut passed = false;
    for line in BufReader::new(machine.stdout.take().unwrap()).split(b'\n') {
        let line = String::from_utf8_lossy(&line.unwrap()).trim_end().to_owned();
        passed |= line.contains(PASSED);
        println!("{line}");
    }
    machine.wait().unwrap();
    fs::remove_dir_all(folder).unwrap();
    assert!(passed, "failed inside of the machine");
    false
}

# holdall-fs

**All your files on your server, as if they were on your disk.** Like Hilbert's hotel: always full, always room for one more.

A central file server for a small group of people. On Linux, its files appear as a normal folder: everything is visible, content is downloaded when a program reads it, and changes are uploaded in the background.

**The most important goal is to never lose data silently.** Speed and features come after that. [goals.md](goals.md) says what else it wants to be, and what not.

> **Not ready for real files.** Every device can see and change everything. Use generated files only.

## What works today

- Listing, reading, saving, moving and deleting files with normal programs, also without a connection
- Pending changes survive crashes and power cuts
- Large files are read in parts, so a movie starts at once
- A cache with a size limit, and lists with millions of files

Still missing: users, sharing, public links, restoring old versions, access from a browser or phone. `backlog.md` has the complete list.

**Not supported:** symbolic links, hard links and extended attributes give an error. Of the file permissions, only "executable" is kept: `chmod 600` reports success but changes nothing.

## Build

Needs Linux with FUSE 3 (`fusermount3`), a current stable [Rust](https://rustup.rs) and a C compiler.

```sh
cargo build --release
```

## Try it

Start the server. It only listens on this machine unless told otherwise with `--listen`.

```sh
target/release/holdall-server --data /tmp/holdall/server add-device laptop > /tmp/holdall-token
target/release/holdall-server --data /tmp/holdall/server serve
```

Then the client, in another terminal:

```sh
mkdir -p /tmp/holdall/files
target/release/holdall-client --data /tmp/holdall/laptop mount --server http://127.0.0.1:7070 --token-file /tmp/holdall-token /tmp/holdall/files
```

`/tmp/holdall/files` is the folder to work with. In a third terminal:

```sh
echo hello > /tmp/holdall/files/hello.txt
target/release/holdall-client --data /tmp/holdall/laptop status
```

The status says whether everything is safely on the server. If so, its exit code is 0, for use in scripts. Ctrl+C ends client and server; pending changes are kept and continue with the next start.

- **For a second device**, add it with another name, and give the client its own token, `--data` and folder.
- **The folder given with `--data` is not a cache.** The client keeps pending changes there, so don't delete it before the status says that everything is safe.
- **After restoring the server** from a backup, just start it. The devices bring back what it lacks, as far as they still have it. The status names what is missing. Devices added after the backup have to be added again; they keep their data folder.
- **If the server doesn't accept a device any more**, for example because it was removed by mistake, add it again and start the client with the new token and the same `--data`. Its pending changes are then uploaded.
- **The cache** holds up to 100 GB and leaves 5 GB of the disk free. Change that with `--cache-size` and `--keep-free`.
- **Files that stay open,** such as logs, are uploaded every 10 minutes (`--upload-open-after`), less often above 100 MB. This needs a disk with instant copies, such as Btrfs or XFS. Otherwise they are uploaded when they are closed.

### From other machines

The server doesn't encrypt by itself. Leave its address as it is, so that only its own machine reaches it, and put [Caddy](https://caddyserver.com) in front:

```text
files.example.com {
    reverse_proxy 127.0.0.1:7070
}
```

Then use `--server https://files.example.com`. The client refuses `http://` except on the same machine, because others could read its token on the way.

**Optional on the server: BBR.** It only helps on very bad connections: if 5% of the packets get lost, downloads become about 45% faster, with 2% only 6%. It is a setting of Linux for the whole machine, and needs root:

```sh
echo tcp_bbr | sudo tee /etc/modules-load.d/bbr.conf
echo net.ipv4.tcp_congestion_control=bbr | sudo tee /etc/sysctl.d/bbr.conf
sudo modprobe tcp_bbr && sudo sysctl --system
```

### On a desktop, starting with the session

After building:

```sh
desktop/trial.sh install   # shows the folder ~/Fileserver-Test
desktop/trial.sh status
desktop/trial.sh remove    # deletes it with everything in it
```

Server and client then run as systemd user services on this machine. Their messages are in `journalctl --user -u 'fileserver-test-*'`.

## Test

Needs [`just`](https://just.systems) and some tools for Cargo:

```sh
cargo install --locked cargo-nextest cargo-deny cargo-mutants cargo-llvm-cov
```

| Command | What it does |
|---|---|
| `just check` | Everything needed before a commit: format, lints, dependencies, all tests |
| `just simulate` | Many random sequences with crashes and lost messages, after changes to `core` |
| `just shortest <test>` | Looks for the shortest failing run of a simulation, which is the easiest to understand |
| `just fuzz <target> <seconds>` | Looks for bytes that crash client or server, guided by the code they reach. Needs nightly Rust and `cargo-fuzz` |
| `just repeat <times> <filter>` | Repeats tests to find those that only fail sometimes |
| `just busy <test>` | The same with many copies at once, so that all processors are busy |
| `just proxy` | The client with a real Caddy, wrong certificates and broken connections, after changes to the connection. Needs Caddy |
| `just power` | Real power cuts and failing disks in a virtual machine, after changes to anything that writes to a disk. Needs KVM and QEMU (`qemu-system-x86`) |
| `just planted` | Puts in known bugs one by one and checks that the tests notice them. `just planted saving` only takes those with this name; all take almost two hours and need QEMU and Caddy |
| `just mutants <file>` | Changes the code in small ways and shows what no test notices |
| `just coverage` | Shows how much of the code the tests reach |
| `just changes` | What GitHub asks of a pull request: whether tests reach all changed lines, and notice small mistakes in them. About a minute per mistake. Needs Caddy |

No test needs special rights; those with a real folder use `unshare`. `SEEDS=1000` runs more random sequences, `FROM=5000` starts at another number, and `SEED=42` repeats one. GitHub runs all of them regularly, see `.github/workflows`. How the simulator works and how to read its log is explained in `design.md`, section 7.

The measurements with 3 million files need 2 GB of free space:

```sh
cargo test --release -p holdall-client --test folder millions -- --ignored --nocapture
```

Copying in, uploading and deleting a million files needs about 5 GB and an hour. `FILES=100000` in front takes a few minutes:

```sh
cargo test --release -p holdall-client --test folder a_million -- --ignored --nocapture
```

## Where things are

| Folder | Contents |
|---|---|
| `core` | All decisions about changes, conflicts and recovery, without access to disk or network |
| `storage` | SQLite and content files, for client and server |
| `server` | The server |
| `client` | The Linux folder, downloads and uploads |
| `simulator` | Runs `core` with a simulated disk, network and users |
| `desktop` | Installs client and server on a desktop to try them out |

| Document | Answers |
|---|---|
| [goals.md](goals.md) | What do we want, and what not? |
| [requirements.md](requirements.md) | What do we need, and why? |
| [comparison.md](comparison.md) | Why not use something that exists? |
| [design.md](design.md) | How does it work? |
| [backlog.md](backlog.md) | What is still to do? |

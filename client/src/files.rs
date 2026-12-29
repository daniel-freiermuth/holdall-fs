//! Open files and their working copies.
//!
//! A file opened for writing gets a working copy with the first write. Saving
//! moves that copy to the pending content; another write starts a new copy.

use crate::cache::{Cache, LEFT_BY_PROGRAMS, Policy};
use crate::disk::{Disk, Saved, Store, touch};
use crate::download::Download;
use crate::remote::Remote;
use fileserver_core::client::{Client, Error, Handle, Limits, Unknown, View};
use fileserver_core::protocol::{Attributes, Content, Id, Kind, NodeId, ROOT, Request, Seq};
use fileserver_storage::hash_file;
use fuser::{Errno, INodeNo, Notifier};
use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{self, Seek};
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock, PoisonError};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// The system may write a file to the disk on its own after some time. If that
/// fails, reading the file may return zeros without an error.
const MAY_BE_WRITTEN: Duration = Duration::from_secs(1);
/// Inode numbers from here on don't follow from a node ID.
const FREE_INODES: u64 = 1 << 63;
/// Programs should not have to wait longer while something else is handled.
pub(crate) const LONGEST_TURN: Duration = Duration::from_millis(20);
/// Without it, the lock would usually go to the same thread again.
pub(crate) const BREAK: Duration = Duration::from_micros(200);

pub struct OpenFile {
    pub node: NodeId,
    pub file: Arc<File>,
    /// Set while parts of the file may be missing. Nobody is writing then.
    pub download: Option<Arc<Download>>,
    /// Path of the working copy, until it is saved.
    copy: Option<PathBuf>,
    /// When the working copy was made.
    since: Instant,
    /// The disk has lost some of what was written. This must never be saved.
    damaged: bool,
    /// The disk had this very file safely when it was opened. Later, the content
    /// may have been written again to another file, because this one failed.
    proven: bool,
    /// Saving this content has failed. Whatever the file contains later must
    /// still be this, or the disk has lost it.
    failed: Option<Content>,
    handle: Handle,
    content: Option<Content>,
    dirty: bool,
    /// Counts writes, to notice one during a save.
    writes: u64,
    /// Set by a program after its last write.
    pub modified: Option<i64>,
    pub written: i64,
    users: usize,
    writers: usize,
    /// Deleted or replaced. Programs can go on, but nothing is saved.
    pub detached: bool,
}

#[derive(Clone, Copy)]
struct Use {
    inode: u64,
    writes: bool,
    /// Who opened it or wrote last, if known.
    writer: Option<Writer>,
}

#[derive(Clone, Copy)]
struct Writer {
    thread: u32,
    process: u32,
}

impl Writer {
    /// Only works while this thread waits for an answer.
    fn of(thread: u32) -> Option<Self> {
        let status = fs::read_to_string(format!("/proc/{thread}/status")).ok()?;
        let process = status.lines().find_map(|l| l.strip_prefix("Tgid:"))?.trim().parse().ok()?;
        Some(Self { thread, process })
    }
}

pub struct State {
    pub client: Client<Disk>,
    pub folder: PathBuf,
    /// Memory may differ from the disk after a failure.
    pub broken: bool,
    pub installation: Id,
    pub server: Option<Id>,
    /// The last operation failed only because this isn't known yet.
    not_loaded: Option<Unknown>,
    /// Why there is no connection.
    pub problem: Option<String>,
    /// The server's last change, as far as known. `None` without a connection,
    /// so that the server is asked.
    pub announced: Option<Seq>,
    /// The server or this data folder was reset or restored, so the server may
    /// have lost what it once confirmed.
    pub halted: bool,
    pub downloads: HashMap<Content, Arc<Download>>,
    files: HashMap<u64, OpenFile>,
    uses: HashMap<u64, Use>,
    next_use: u64,
    /// Exceptions from the rule in `State::inode`.
    inodes: HashMap<NodeId, u64>,
    nodes: HashMap<u64, NodeId>,
    next_inode: u64,
    /// Counts changes of open files and inodes.
    touched: u64,
}

pub struct Shared {
    kernel: OnceLock<Notifier>,
    state: Mutex<State>,
    /// Held during `Shared::save_all`, always taken before `state`.
    saving: Mutex<()>,
    pub changed: Condvar,
    pub remote: Remote,
    pub folder: PathBuf,
    pub store: Arc<Store>,
    pub cache: Arc<Cache>,
    pub ended: AtomicBool,
}

impl OpenFile {
    /// Written since the last save.
    pub fn is_dirty(&self) -> bool {
        self.dirty
    }

    /// Whoever has it open sees something else than the current content.
    pub fn differs_from(&self, current: Option<Content>) -> bool {
        self.detached || self.dirty || self.content != current
    }
}

pub(crate) fn now() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_nanos() as i64)
}

pub(crate) fn errno(e: io::Error) -> Errno {
    e.into()
}

impl State {
    fn stopped(&mut self) -> Errno {
        self.broken = true;
        let _ = self.repair();
        Errno::from_i32(self.client.disk.failure.take().unwrap_or(libc::EIO))
    }

    /// After a failure, only what is on the disk counts.
    pub fn repair(&mut self) -> Result<(), Errno> {
        if self.broken {
            let unused = self.client.restart().map_err(|_| Errno::EIO)?;
            self.client.disk.set_unused_aside(unused).map_err(errno)?;
            self.broken = false;
        }
        Ok(())
    }

    pub fn failed(&mut self, e: Error) -> Errno {
        match e {
            Error::Stopped => self.stopped(),
            Error::NotFound => Errno::ENOENT,
            Error::Exists => Errno::EEXIST,
            Error::NotEmpty => Errno::ENOTEMPTY,
            Error::Invalid => Errno::EINVAL,
            Error::NotLoaded(unknown) => {
                self.not_loaded = Some(unknown);
                Errno::EAGAIN
            }
        }
    }

    pub fn look_up(&mut self, parent: NodeId, name: &str) -> Result<Option<View>, Errno> {
        self.client.lookup(parent, name).map_err(|e| self.failed(e))
    }

    pub fn being_written(&self) -> Vec<NodeId> {
        let files = self.files.values().filter(|f| f.writers > 0 && !f.detached);
        files.map(|f| self.client.resolve(f.node)).collect()
    }

    /// Written, but not saved: programs have them open, or saving has failed.
    pub fn unsaved(&self) -> Vec<NodeId> {
        let files = self.files.values().filter(|f| (f.writers > 0 || f.dirty) && !f.detached);
        files.map(|f| self.client.resolve(f.node)).collect()
    }

    // ---- Inodes ----

    pub fn inode(&mut self, view: &View) -> u64 {
        let usual = ((u64::from(view.id.device) << 32) | u64::from(view.id.number)) + 1;
        let inode = self.inodes.get(&view.id).copied().unwrap_or(usual);
        match self.files.get_mut(&inode) {
            Some(f) if f.detached || (f.writers == 0 && !f.dirty && f.content != view.content) => {
                // Replaced elsewhere. Programs that have it open keep the old
                // version, others get the new one.
                f.detached = true;
                let free = self.free_inode();
                self.assign(view.id, free);
                free
            }
            _ => inode,
        }
    }

    fn free_inode(&mut self) -> u64 {
        self.next_inode += 1;
        self.next_inode
    }

    fn assign(&mut self, node: NodeId, inode: u64) {
        self.touched += 1;
        self.inodes.insert(node, inode);
        self.nodes.insert(inode, node);
    }

    pub fn node(&self, inode: u64) -> NodeId {
        let usual = NodeId { device: ((inode - 1) >> 32) as u32, number: (inode - 1) as u32 };
        self.client.resolve(self.nodes.get(&inode).copied().unwrap_or(usual))
    }

    pub fn view(&self, inode: u64) -> Result<View, Errno> {
        let id = self.node(inode);
        if id == ROOT {
            let attributes = Attributes::default();
            return Ok(View { id, parent: ROOT, name: String::new(), kind: Kind::Folder, content: None, attributes });
        }
        self.client.get(id).ok_or(Errno::ENOENT)
    }

    pub fn open_file(&self, inode: u64) -> Option<&OpenFile> {
        self.files.get(&inode)
    }

    /// Increases with everything that may change what programs see.
    pub fn changes(&self) -> u64 {
        self.touched + self.client.disk.changes
    }

    pub fn open_file_mut(&mut self, inode: u64) -> Option<&mut OpenFile> {
        self.touched += 1;
        self.files.get_mut(&inode)
    }

    pub fn used_file(&mut self, fh: u64) -> Result<&mut OpenFile, Errno> {
        let inode = self.uses.get(&fh).ok_or(Errno::EBADF)?.inode;
        self.files.get_mut(&inode).ok_or(Errno::EBADF)
    }

    /// The file is gone from the folder; whoever has it open may go on.
    fn detach(&mut self, inode: Option<u64>) {
        self.touched += 1;
        if let Some(f) = inode.and_then(|i| self.files.get_mut(&i)) {
            f.detached = true;
            // Who has it open can go on without the name. Otherwise a crash
            // would bring back what was deleted on purpose.
            if let Some(copy) = &f.copy {
                let _ = fs::remove_file(copy);
            }
        }
    }

    /// With the content its programs see, unless they have changed it since.
    pub fn open_files(&self) -> Vec<(u64, NodeId, Option<Content>)> {
        let files = self.files.iter().filter(|(_, f)| !f.detached);
        files.map(|(inode, f)| (*inode, self.client.resolve(f.node), f.content)).collect()
    }

    /// The node has a new ID now. A restored server may give the old one to
    /// another file, which then needs another inode.
    pub fn move_inode(&mut self, old: NodeId, new: NodeId, inode: u64) {
        let free = self.free_inode();
        self.assign(old, free);
        self.assign(new, inode);
    }

    pub fn follow(&mut self, inode: u64, node: NodeId, handle: Option<Handle>) {
        if let Some(f) = self.files.get_mut(&inode) {
            f.node = node;
            f.handle = handle.unwrap_or_else(|| f.handle.clone());
        }
    }

    fn known_inode(&self, id: NodeId) -> Option<u64> {
        let found =
            |(inode, f): (&u64, &OpenFile)| (!f.detached && self.client.resolve(f.node) == id).then_some(*inode);
        self.files.iter().find_map(found)
    }

    // ---- Opening and closing ----

    fn add_use(&mut self, inode: u64, writes: bool) -> u64 {
        let f = self.files.get_mut(&inode).expect("just opened");
        f.users += 1;
        f.writers += usize::from(writes);
        self.next_use += 1;
        self.uses.insert(self.next_use, Use { inode, writes, writer: None });
        self.next_use
    }

    /// `Ok(Err(..))` if something has to be downloaded first.
    fn try_open(&mut self, inode: u64, writes: bool, empty: bool) -> Result<Result<u64, Arc<Download>>, Errno> {
        self.repair()?;
        if !self.files.contains_key(&inode) {
            let view = self.view(inode)?;
            let content = view.content.ok_or(Errno::EISDIR)?;
            let handle = self.client.open(view.id).map_err(|e| self.failed(e))?;
            let proven = !self.client.state().records.get(&view.id).is_some_and(|r| r.unsynced);
            let (copy, file, download) = if empty {
                let (path, file) = self.client.disk.working_copy(&view.name).map_err(errno)?;
                (Some(path), Arc::new(file), None)
            } else if let Some(file) = self.client.disk.open_content(content) {
                (None, Arc::new(file), None)
            } else {
                let download = self.download(view.id, content).map_err(errno)?;
                if writes || !download.has(0) {
                    return Ok(Err(download));
                }
                (None, download.file.clone(), Some(download))
            };
            let f = OpenFile {
                node: view.id,
                file,
                download,
                copy,
                since: Instant::now(),
                damaged: false,
                proven,
                failed: None,
                handle,
                content: Some(content),
                dirty: empty,
                writes: 0,
                modified: None,
                written: now(),
                users: 0,
                writers: 0,
                detached: false,
            };
            self.files.insert(inode, f);
            self.touched += 1;
        } else if empty {
            self.truncate(inode, 0)?;
        } else if writes && let Some(download) = &self.files[&inode].download {
            return Ok(Err(download.clone()));
        }
        Ok(Ok(self.add_use(inode, writes)))
    }

    pub fn has_open(&self, content: Content) -> bool {
        self.files.values().any(|f| f.content == Some(content))
    }

    /// This content is complete now.
    pub fn downloaded(&mut self, content: Content) {
        for f in self.files.values_mut() {
            f.download.take_if(|d| d.content == content);
        }
    }

    /// Before a file is used whose saving has failed.
    fn check_failed(&mut self, inode: u64) -> Result<(), Errno> {
        let f = self.files.get_mut(&inode).ok_or(Errno::EBADF)?;
        if let Some(content) = f.failed {
            f.damaged |= hash_file(&f.file).map_or(true, |found| found != content);
        }
        if f.damaged { Err(Errno::EIO) } else { Ok(()) }
    }

    fn own_copy(&mut self, inode: u64, keep: bool) -> Result<&mut OpenFile, Errno> {
        self.touched += 1;
        if keep {
            self.check_failed(inode)?;
        }
        let f = self.files.get_mut(&inode).ok_or(Errno::EBADF)?;
        if f.copy.is_none() {
            let node = self.client.resolve(f.node);
            let view = self.client.get(node);
            let trusted = f.failed.is_none() && !f.dirty && f.proven;
            let expected = f.failed.or(f.content);
            let name = view.map_or(String::new(), |v| v.name);
            let (path, file) = self.client.disk.working_copy(&name).map_err(errno)?;
            if keep && expected.is_none_or(|c| c.size > 0) {
                assert!(f.download.is_none(), "files are complete before anyone writes");
                // Uses an instant copy if the file system supports it.
                let copied = (&*f.file).rewind().and_then(|()| io::copy(&mut &*f.file, &mut &file));
                let checked = copied.and_then(|_| match expected {
                    Some(content) if !trusted && hash_file(&file)? != content => {
                        Err(io::Error::from_raw_os_error(libc::EIO))
                    }
                    _ => Ok(()),
                });
                if let Err(e) = checked {
                    let _ = fs::remove_file(&path);
                    return Err(errno(e));
                }
            }
            f.copy = Some(path);
            f.since = Instant::now();
            f.damaged = false;
            f.file = Arc::new(file);
            f.download = None;
        }
        Ok(f)
    }

    /// This thread opened the file for writing, or writes to it.
    pub fn written_by(&mut self, fh: u64, thread: u32) {
        if let Some(used) = self.uses.get_mut(&fh)
            && used.writer.is_none_or(|w| w.thread != thread)
        {
            used.writer = Writer::of(thread);
        }
    }

    pub fn write(&mut self, fh: u64, offset: u64, data: &[u8]) -> Result<(), Errno> {
        let inode = self.uses.get(&fh).ok_or(Errno::EBADF)?.inode;
        let f = self.own_copy(inode, true)?;
        f.failed = None;
        f.dirty = true;
        f.writes += 1;
        f.written = now();
        f.modified = None;
        f.file.write_all_at(data, offset).map_err(errno)
    }

    pub fn truncate(&mut self, inode: u64, size: u64) -> Result<(), Errno> {
        let f = self.own_copy(inode, size > 0)?;
        f.failed = None;
        f.dirty = true;
        f.writes += 1;
        f.written = now();
        f.modified = None;
        f.file.set_len(size).map_err(errno)
    }

    pub fn inode_of(&self, fh: u64) -> Result<u64, Errno> {
        Ok(self.uses.get(&fh).ok_or(Errno::EBADF)?.inode)
    }

    fn store(&mut self, inode: u64, content: Content) -> Result<(), Errno> {
        self.repair()?;
        self.own_copy(inode, true)?;
        let f = &self.files[&inode];
        let node = self.client.resolve(f.node);
        let executable = self.client.get(node).is_some_and(|v| v.attributes.executable);
        let attributes = Attributes { modified: f.modified.unwrap_or(f.written), executable };
        let path = f.copy.clone().expect("just made");
        let handle = f.handle.clone();
        let result = self.client.close(handle, Saved::Copy(path.clone(), content), attributes);
        let node = match result {
            Ok(node) => node,
            Err(Error::NotFound) => {
                self.client.disk.set_aside(&path).map_err(errno)?;
                self.detach(Some(inode));
                self.files.get_mut(&inode).expect("still open").copy = None;
                return Err(Errno::EIO);
            }
            Err(e) => {
                let f = self.files.get_mut(&inode).expect("still open");
                f.failed = Some(content);
                // The next attempt makes a new copy if this one was moved.
                if !path.exists() {
                    f.copy = None;
                }
                return Err(self.failed(e));
            }
        };
        let handle = self.client.open(node).map_err(|e| self.failed(e))?;
        self.assign(node, inode);
        let f = self.files.get_mut(&inode).expect("still open");
        f.node = node;
        f.handle = handle;
        f.content = Some(content);
        f.copy = None;
        f.proven = false;
        f.failed = None;
        f.dirty = false;
        Ok(())
    }

    // ---- Names ----

    /// A new empty file, open for writing.
    pub fn create(&mut self, parent: NodeId, name: &str, executable: bool) -> Result<(View, u64, u64), Errno> {
        self.repair()?;
        if self.look_up(parent, name)?.is_some() {
            return Err(Errno::EEXIST);
        }
        let attributes = Attributes { modified: now(), executable };
        let created = self.client.create_file(parent, name, Saved::Empty, attributes);
        let id = created.map_err(|e| self.failed(e))?;
        let view = self.client.get(id).ok_or(Errno::EIO)?;
        let inode = self.inode(&view);
        let fh = self.try_open(inode, true, false)?.map_err(|_| Errno::EIO)?;
        Ok((view, inode, fh))
    }

    pub fn remove(&mut self, parent: NodeId, name: &str, kind: Kind) -> Result<(), Errno> {
        self.repair()?;
        let view = self.look_up(parent, name)?.ok_or(Errno::ENOENT)?;
        match (view.kind, kind) {
            (Kind::Folder, Kind::File) => return Err(Errno::EISDIR),
            (Kind::File, Kind::Folder) => return Err(Errno::ENOTDIR),
            _ => {}
        }
        let inode = self.known_inode(view.id);
        self.client.remove(view.id).map_err(|e| self.failed(e))?;
        self.detach(inode);
        Ok(())
    }

    pub fn rename(&mut self, id: NodeId, parent: NodeId, name: &str) -> Result<(), Errno> {
        self.repair()?;
        let view = self.client.get(id).ok_or(Errno::ENOENT)?;
        if view.parent == parent && view.name == name {
            return Ok(());
        }
        let target = self.look_up(parent, name)?;
        match target.as_ref().map(|t| (view.kind, t.kind)) {
            Some((Kind::File, Kind::Folder)) => return Err(Errno::EISDIR),
            Some((Kind::Folder, Kind::File)) => return Err(Errno::ENOTDIR),
            _ => {}
        }
        let inode = self.inode(&view);
        let replaced = target.as_ref().and_then(|t| self.known_inode(t.id));
        self.client.rename(id, parent, name).map_err(|e| self.failed(e))?;
        self.detach(replaced);
        if let Some(target) = target
            && self.client.get(id).is_none()
        {
            // Saved through a temporary file: it became a new version of the
            // target. For the kernel, the temporary file has moved there.
            self.assign(target.id, inode);
            if self.files.contains_key(&inode) {
                let handle = self.client.open(target.id).map_err(|e| self.failed(e))?;
                let f = self.files.get_mut(&inode).expect("checked");
                f.node = target.id;
                f.handle = handle;
            }
        }
        Ok(())
    }
}

impl Shared {
    pub fn open(folder: &Path, remote: Remote, policy: Policy) -> io::Result<Self> {
        let cache = Arc::new(Cache::new(policy));
        let started = Client::start(Disk::open(folder, cache.clone())?, remote.device(), Limits::default());
        let (mut client, unused) = started.map_err(|_| io::Error::other("the local database can't be read"))?;
        client.disk.set_unused_aside(unused)?;
        let store = client.disk.store.clone();
        let state = State {
            installation: client.disk.identity()?,
            server: client.disk.db().setting("server")?.and_then(|id| id.try_into().ok()),
            client,
            folder: folder.to_owned(),
            broken: false,
            not_loaded: None,
            problem: Some("the server hasn't answered yet".into()),
            announced: None,
            halted: false,
            downloads: HashMap::new(),
            files: HashMap::new(),
            uses: HashMap::new(),
            next_use: 0,
            inodes: HashMap::new(),
            nodes: HashMap::new(),
            next_inode: FREE_INODES,
            touched: 0,
        };
        Ok(Self {
            kernel: OnceLock::new(),
            state: Mutex::new(state),
            saving: Mutex::default(),
            changed: Condvar::new(),
            remote,
            folder: folder.to_owned(),
            store,
            cache,
            ended: AtomicBool::new(false),
        })
    }

    pub fn set_kernel(&self, kernel: Notifier) {
        let _ = self.kernel.set(kernel);
    }

    /// The kernel must ask again for everything it remembers. Older ones can't
    /// be told; they notice after a second.
    pub fn changed_elsewhere(&self) {
        if let Some(kernel) = self.kernel.get() {
            let _ = kernel.inc_epoch();
        }
    }

    /// The kernel must ask for the size again before anyone reads this file.
    pub fn forget_size(&self, inode: u64) {
        if let Some(kernel) = self.kernel.get() {
            // Fails if the kernel doesn't know the file, which is just as well.
            let _ = kernel.inval_inode(INodeNo(inode), -1, 0);
        }
    }

    pub fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|_| {
            // Going on with half-changed memory could damage files.
            eprintln!("a file operation has crashed");
            std::process::abort()
        })
    }

    /// Does something with folders. If one of them isn't known yet, it is
    /// fetched first; `work` must not have changed anything by then.
    pub fn with_folders<T>(&self, work: impl Fn(&mut State) -> Result<T, Errno>) -> Result<T, Errno> {
        loop {
            let missing = {
                let mut state = self.lock();
                state.not_loaded = None;
                let result = work(&mut state);
                match state.not_loaded.take() {
                    Some(unknown) if result.is_err() => unknown,
                    _ => return result,
                }
            };
            self.find_out(&missing).map_err(|e| {
                eprintln!("a folder can't be loaded yet: {e}");
                Errno::ENETUNREACH
            })?;
        }
    }

    /// Gives programs that are still writing some time to finish.
    pub fn wait_for_writers(&self, limit: Duration) {
        let start = Instant::now();
        while start.elapsed() < limit && self.lock().files.values().any(|f| f.dirty && !f.detached) {
            thread::sleep(Duration::from_millis(20));
        }
    }

    /// Makes everything durable and stops the background work.
    pub fn end(&self) -> io::Result<()> {
        self.ended.store(true, Ordering::Relaxed);
        self.changed.notify_all();
        self.save_downloads();
        self.flush().map_err(|e| io::Error::from_raw_os_error(e.into()))
    }

    /// Everything done so far survives a power cut from now on.
    pub fn flush(&self) -> Result<(), Errno> {
        self.save_all(false).map(|_| ())
    }

    /// Makes everything done so far durable and returns what to send, if asked
    /// for. Programs can go on while the disk is busy.
    pub fn save_all(&self, send: bool) -> Result<Vec<Request>, Errno> {
        let _one = self.saving.lock().unwrap_or_else(PoisonError::into_inner);
        let (pending, contents) = {
            let mut state = self.lock();
            state.repair()?;
            (state.client.disk.pending(), state.client.unsynced())
        };
        if !contents.is_empty() {
            // After a failure, the second attempt writes everything again.
            let synced = pending.sync(&contents).or_else(|_| pending.sync(&contents));
            if let Err(e) = synced {
                let mut state = self.lock();
                state.client.disk.stop(e);
                return Err(state.stopped());
            }
        }
        let (prepared, commits, journal) = {
            let mut state = self.lock();
            state.repair()?;
            state.client.contents_synced(&contents).map_err(|_| state.stopped())?;
            let mut prepared = None;
            if send {
                let held = state.being_written().into_iter().collect();
                state.client.set_held(held);
                prepared = Some(state.client.prepare().map_err(|_| state.stopped())?);
            }
            if state.client.is_durable() {
                let requests = prepared.and_then(|p| state.client.release(p)).unwrap_or_default();
                drop(state);
                self.clean_up()?;
                return Ok(requests);
            }
            (prepared, state.client.commits(), state.client.disk.db().journal())
        };
        if let Some(journal) = &journal {
            // `finish_sync` notices a failure and tries another way.
            let _ = journal.sync();
        }
        let mut state = self.lock();
        state.client.disk.finish_sync(journal.as_ref()).map_err(|_| state.stopped())?;
        state.client.db_synced(commits);
        let requests = prepared.and_then(|p| state.client.release(p)).unwrap_or_default();
        drop(state);
        self.clean_up()?;
        Ok(requests)
    }

    /// Moves content that isn't pending any more to the cache. Only during
    /// `save_all`.
    fn clean_up(&self) -> Result<(), Errno> {
        loop {
            let mut state = self.lock();
            state.repair()?;
            let since = Instant::now();
            while since.elapsed() < LONGEST_TURN {
                if !state.client.clean_up(20).map_err(|_| state.stopped())? {
                    return Ok(());
                }
            }
            drop(state);
            thread::sleep(BREAK);
        }
    }

    /// Opens a file. For reading, the first part must be here, so that a
    /// missing connection shows at once; for writing, everything.
    pub fn open_inode(&self, inode: u64, writes: bool, empty: bool) -> Result<u64, Errno> {
        loop {
            let opened = self.lock().try_open(inode, writes, empty)?;
            let fetched = match opened {
                Ok(fh) => return Ok(fh),
                Err(download) if writes => self.need_all(&download),
                Err(download) => self.need(&download, 0),
            };
            fetched.map_err(|e| {
                eprintln!("download failed: {e}");
                errno(e)
            })?;
        }
    }

    /// Whether opening this file would need the network.
    pub fn is_local(&self, inode: u64, writes: bool) -> bool {
        let state = self.lock();
        match state.files.get(&inode) {
            Some(f) => !writes || f.download.is_none(),
            None => state.view(inode).is_ok_and(|v| {
                let local = |c| {
                    state.client.disk.open_content(c).is_some()
                        || (!writes && state.downloads.get(&c).is_some_and(|d| d.has(0)))
                };
                v.content.is_none_or(local)
            }),
        }
    }

    pub fn write(&self, fh: u64, offset: u64, data: &[u8], thread: u32) -> Result<(), Errno> {
        let write = || {
            self.check_space(data.len() as u64, LEFT_BY_PROGRAMS).map_err(errno)?;
            let mut state = self.lock();
            state.written_by(fh, thread);
            state.write(fh, offset, data)
        };
        match write() {
            Err(e) if i32::from(e) == libc::ENOSPC && self.make_room(data.len() as u64) => write(),
            result => result,
        }
    }

    /// A program wants the file to be durable. Someone who only reads must not
    /// finish what others are still writing.
    pub fn save_written(&self, fh: u64) -> Result<(), Errno> {
        let Use { inode, writes, .. } = *self.lock().uses.get(&fh).ok_or(Errno::EBADF)?;
        if writes { self.save(inode) } else { Ok(()) }
    }

    /// A program closes the file. Every program that is started inherits all
    /// open files and closes them again, while the one that writes goes on. If
    /// it was really the last, `release` follows and saves the file.
    pub fn close(&self, fh: u64, thread: u32) -> Result<(), Errno> {
        let writer = self.lock().uses.get(&fh).ok_or(Errno::EBADF)?.writer;
        match writer {
            Some(w) if w.thread != thread && Writer::of(thread).is_some_and(|c| c.process != w.process) => Ok(()),
            _ => self.save_written(fh),
        }
    }

    /// Makes what was written so far the new content of the file.
    pub fn save(&self, inode: u64) -> Result<(), Errno> {
        for attempt in 0.. {
            let mut state = self.lock();
            let Some(f) = state.files.get(&inode).filter(|f| f.dirty && !f.detached) else {
                return Ok(());
            };
            if f.damaged {
                return Err(Errno::EIO);
            }
            let (file, writes, since) = (f.file.clone(), f.writes, f.since);
            state.check_failed(inode)?;
            if attempt == 2 {
                // Someone keeps writing. Hold them up this time.
                let content = hash_file(&file).map_err(errno)?;
                return state.store(inode, content);
            }
            drop(state);
            if since.elapsed() > MAY_BE_WRITTEN
                && let Err(e) = file.sync_all()
            {
                eprintln!("an open file can't be written: {e}");
                let mut state = self.lock();
                if let Some(f) = state.files.get_mut(&inode).filter(|f| Arc::ptr_eq(&f.file, &file)) {
                    f.damaged = true;
                }
                return Err(errno(e));
            }
            let content = hash_file(&file).map_err(errno)?;
            let mut state = self.lock();
            match state.files.get(&inode) {
                Some(f) if f.dirty && !f.detached && f.writes == writes => return state.store(inode, content),
                _ => {}
            }
        }
        unreachable!("the third attempt always returns")
    }

    pub fn release(&self, fh: u64) -> Result<(), Errno> {
        let (inode, last_writer) = {
            let state = self.lock();
            let Use { inode, writes, .. } = *state.uses.get(&fh).ok_or(Errno::EBADF)?;
            (inode, writes && state.files.get(&inode).is_some_and(|f| f.writers == 1))
        };
        // This comes some time after closing. By now, someone else may have
        // begun to write; then the file is theirs to finish.
        let saved = if last_writer { self.save(inode) } else { Ok(()) };
        let mut state = self.lock();
        let used = state.uses.remove(&fh).ok_or(Errno::EBADF)?;
        let f = state.files.get_mut(&inode).ok_or(Errno::EBADF)?;
        f.users -= 1;
        f.writers -= usize::from(used.writes);
        if f.users == 0 {
            let f = state.files.remove(&inode).expect("just used");
            if let Some(copy) = f.copy {
                if f.detached {
                    let _ = fs::remove_file(copy);
                } else {
                    // It could not be saved, so at least keep it.
                    state.client.disk.set_aside(&copy).map_err(errno)?;
                }
            } else {
                touch(&f.file);
            }
        }
        self.changed.notify_all();
        saved
    }
}

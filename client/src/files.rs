//! Open files and their working copies.
//!
//! A file opened for writing gets a working copy with the first write. Saving
//! moves that copy to the pending content; another write starts a new copy.

use crate::cache::{Cache, LEFT_BY_PROGRAMS, Policy};
use crate::disk::{Disk, INSTANT_COPY, Saved, Store, touch};
use crate::download::Download;
use crate::jobs::Jobs;
use crate::programs::{FileId, is_still_written, process_of};
use crate::remote::Remote;
use crate::upload::Uploads;
use fuser::{Errno, Notifier};
use holdall_core::client::{Client, Error, Handle, Limits, Unknown, View};
use holdall_core::disk::{ClientLists, Database};
use holdall_core::parts::Changing;
use holdall_core::protocol::{Attributes, Content, Id, Kind, NodeId, ROOT, Request, Seq};
use holdall_storage::{create_new, hash_file};
use rustix::fs::ioctl_ficlone;
use rustix::io::Errno as RustixErrno;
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
/// Open files that are larger than this are uploaded less often. The server
/// keeps every version, and the connection is needed for other things, too.
const OFTEN: u64 = 100 * 1024 * 1024;

/// A file or folder, as the kernel knows it.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct Inode(pub u64);

/// One use of an open file, from opening to `Shared::release`. Several can
/// share an inode.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct UseId(pub u64);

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
    /// Opened before anything was written to it, so it hears of every failure.
    complete: bool,
    /// The checksums of its parts, unless nothing is known about them.
    sums: Option<Changing>,
    /// Saving this content has failed. Whatever the file contains later must
    /// still be this, or the disk has lost it.
    failed: Option<Content>,
    handle: Handle,
    content: Option<Content>,
    dirty: bool,
    /// Counts writes, to notice one during a save.
    writes: u64,
    /// Since when there is something new that won't be uploaded before the file
    /// is closed.
    waiting: Option<Instant>,
    /// What is uploaded while the file stays open, and from when it is.
    early: Option<(Content, SystemTime)>,
    /// The server has what was in the file at this time.
    uploaded: Option<SystemTime>,
    /// Set by a program after its last write.
    pub modified: Option<i64>,
    pub written: i64,
    users: usize,
    writers: usize,
    /// Deleted or replaced. Programs can go on, but nothing is saved.
    pub detached: bool,
}

/// A new file that is open for writing.
pub struct Created {
    pub view: View,
    pub inode: Inode,
    pub fh: UseId,
}

#[derive(Clone, Copy)]
struct Use {
    inode: Inode,
    writes: bool,
    /// Who opened it, if known.
    opener: Option<Program>,
    /// Who wrote last, if known.
    writer: Option<Program>,
}

#[derive(Clone, Copy)]
struct Program {
    thread: u32,
    process: u32,
}

impl Use {
    /// Only works while this thread waits for an answer.
    fn program(&self, thread: u32) -> Option<Program> {
        let known = [self.opener, self.writer].into_iter().flatten().find(|p| p.thread == thread);
        known.or_else(|| process_of(thread).map(|process| Program { thread, process }))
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
    /// Content on its way to the server.
    pub(crate) uploads: Uploads,
    /// The server's last change, as far as known. `None` without a connection,
    /// so that the server is asked.
    pub announced: Option<Seq>,
    /// The server or this data folder was reset or restored, so the server may
    /// have lost what it once confirmed.
    pub halted: bool,
    pub downloads: HashMap<Content, Arc<Download>>,
    files: HashMap<Inode, OpenFile>,
    uses: HashMap<UseId, Use>,
    next_use: UseId,
    /// Exceptions from the rule in `State::inode`.
    inodes: HashMap<NodeId, Inode>,
    nodes: HashMap<Inode, NodeId>,
    next_inode: Inode,
    /// Counts changes of open files and inodes.
    touched: u64,
}

pub struct Shared {
    kernel: OnceLock<Notifier>,
    /// The device number of the folder.
    device: OnceLock<(u32, u32)>,
    state: Mutex<State>,
    /// Held during `Shared::save_all`, always taken before `state`.
    saving: Mutex<()>,
    pub changed: Condvar,
    pub remote: Remote,
    pub folder: PathBuf,
    pub store: Arc<Store>,
    pub cache: Arc<Cache>,
    /// How long files may stay open before they are uploaded anyway.
    pause: Duration,
    /// Content to send beside everything else.
    pub(crate) outbox: Jobs<Vec<Request>>,
    /// Parts to read ahead.
    pub(crate) ahead: Jobs<(Arc<Download>, u64)>,
    pub ended: AtomicBool,
}

impl OpenFile {
    /// Written since the last save.
    pub fn is_dirty(&self) -> bool {
        self.dirty
    }

    /// Has something new that belongs to the file with this name.
    fn needs_saving(&self) -> bool {
        self.dirty && !self.detached
    }

    /// Whoever has it open sees something else than the current content.
    pub fn differs_from(&self, current: Option<Content>) -> bool {
        self.detached || self.dirty || self.content != current
    }
}

pub(crate) fn now() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_nanos() as i64)
}

/// Reads only what isn't known yet. Fails if the file is cut meanwhile.
fn checksum(file: &File, sums: Option<Changing>) -> io::Result<(Content, Changing)> {
    let mut sums = sums.map_or_else(|| Ok(Changing::new(file.metadata()?.len())), Ok::<_, io::Error>)?;
    let content = sums.content(|at, len| {
        let mut bytes = vec![0; len as usize];
        file.read_exact_at(&mut bytes, at).map(|()| bytes)
    })?;
    Ok((content, sums))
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
    /// With the time up to which the server has everything, if any.
    pub fn unsaved(&self) -> Vec<(NodeId, Option<SystemTime>)> {
        let files = self.files.values().filter(|f| (f.writers > 0 || f.dirty) && !f.detached);
        files.map(|f| (self.client.resolve(f.node), f.uploaded)).collect()
    }

    /// Files that have been open for a while with something new in them. Also
    /// notices what became of those uploaded before.
    fn upload_early(&mut self, pause: Duration) -> Result<Vec<Inode>, Errno> {
        self.repair()?;
        let mut due = Vec::new();
        for (inode, f) in &mut self.files {
            let node = self.client.resolve(f.node);
            if let Some((content, from)) = f.early {
                if let Some(sending) = self.client.sending(node) {
                    // Perhaps something newer was saved just before.
                    f.early = Some((sending, from));
                    continue;
                }
                f.early = None;
                if self.client.disk.lists().synced(node).is_some_and(|n| n.content == Some(content)) {
                    f.uploaded = Some(from);
                } else {
                    // For example, the server was restored meanwhile.
                    f.waiting.get_or_insert_with(Instant::now);
                }
            }
            let size = f.file.metadata().map_err(errno)?.len();
            let pause = pause.saturating_mul(u32::try_from(size / OFTEN + 1).unwrap_or(u32::MAX));
            if f.waiting.is_some_and(|since| since.elapsed() >= pause) {
                due.push(*inode);
            }
        }
        Ok(due)
    }

    // ---- Inodes ----

    pub fn inode(&mut self, view: &View) -> Inode {
        let usual = Inode(((u64::from(view.id.device) << 32) | u64::from(view.id.number)) + 1);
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

    fn free_inode(&mut self) -> Inode {
        self.next_inode.0 += 1;
        self.next_inode
    }

    fn assign(&mut self, node: NodeId, inode: Inode) {
        self.touched += 1;
        self.inodes.insert(node, inode);
        self.nodes.insert(inode, node);
    }

    pub fn node(&self, inode: Inode) -> NodeId {
        let both = inode.0 - 1;
        let usual = NodeId { device: (both >> 32) as u32, number: both as u32 };
        self.client.resolve(self.nodes.get(&inode).copied().unwrap_or(usual))
    }

    pub fn view(&self, inode: Inode) -> Result<View, Errno> {
        let id = self.node(inode);
        if id == ROOT {
            let attributes = Attributes::default();
            return Ok(View { id, parent: ROOT, name: String::new(), kind: Kind::Folder, content: None, attributes });
        }
        self.client.get(id).ok_or(Errno::ENOENT)
    }

    pub fn open_file(&self, inode: Inode) -> Option<&OpenFile> {
        self.files.get(&inode)
    }

    /// Increases with everything that may change what programs see.
    pub fn changes(&self) -> u64 {
        self.touched + self.client.disk.changes
    }

    pub fn open_file_mut(&mut self, inode: Inode) -> Option<&mut OpenFile> {
        self.touched += 1;
        self.files.get_mut(&inode)
    }

    pub fn used_file(&mut self, fh: UseId) -> Result<&mut OpenFile, Errno> {
        let inode = self.uses.get(&fh).ok_or(Errno::EBADF)?.inode;
        self.files.get_mut(&inode).ok_or(Errno::EBADF)
    }

    /// The file is gone from the folder; whoever has it open may go on.
    fn detach(&mut self, inode: Option<Inode>) {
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
    pub fn open_files(&self) -> Vec<(Inode, NodeId, Option<Content>)> {
        let files = self.files.iter().filter(|(_, f)| !f.detached);
        files.map(|(inode, f)| (*inode, self.client.resolve(f.node), f.content)).collect()
    }

    /// The node has a new ID now. A restored server may give the old one to
    /// another file, which then needs another inode.
    pub fn move_inode(&mut self, old: NodeId, new: NodeId, inode: Inode) {
        let free = self.free_inode();
        self.assign(old, free);
        self.assign(new, inode);
    }

    pub fn follow(&mut self, inode: Inode, node: NodeId, handle: Option<Handle>) {
        if let Some(f) = self.files.get_mut(&inode) {
            f.node = node;
            f.handle = handle.unwrap_or_else(|| f.handle.clone());
        }
    }

    fn known_inode(&self, id: NodeId) -> Option<Inode> {
        let found =
            |(inode, f): (&Inode, &OpenFile)| (!f.detached && self.client.resolve(f.node) == id).then_some(*inode);
        self.files.iter().find_map(found)
    }

    // ---- Opening and closing ----

    fn add_use(&mut self, inode: Inode, writes: bool) -> UseId {
        let f = self.files.get_mut(&inode).expect("just opened");
        f.users += 1;
        f.writers += usize::from(writes);
        self.next_use.0 += 1;
        self.uses.insert(self.next_use, Use { inode, writes, opener: None, writer: None });
        self.next_use
    }

    /// `Ok(Err(..))` if something has to be downloaded first.
    fn try_open(&mut self, inode: Inode, writes: bool, empty: bool) -> Result<Result<UseId, Arc<Download>>, Errno> {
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
                complete: copy.is_some(),
                sums: None,
                copy,
                since: Instant::now(),
                damaged: false,
                proven,
                failed: None,
                handle,
                content: Some(content),
                dirty: empty,
                writes: 0,
                waiting: empty.then(Instant::now),
                early: None,
                uploaded: None,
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
    fn check_failed(&mut self, inode: Inode) -> Result<(), Errno> {
        let f = self.files.get_mut(&inode).ok_or(Errno::EBADF)?;
        if let Some(content) = f.failed {
            f.damaged |= hash_file(&f.file).map_or(true, |found| found != content);
        }
        if f.damaged { Err(Errno::EIO) } else { Ok(()) }
    }

    fn own_copy(&mut self, inode: Inode, keep: bool) -> Result<&mut OpenFile, Errno> {
        self.touched += 1;
        if keep {
            self.check_failed(inode)?;
        }
        let f = self.files.get_mut(&inode).ok_or(Errno::EBADF)?;
        if f.copy.is_none() {
            let node = self.client.resolve(f.node);
            let view = self.client.get(node);
            let unsynced = self.client.state().records.get(&node).is_some_and(|r| r.unsynced);
            if keep && f.failed.is_none() && !f.proven && f.complete && !unsynced {
                // There is nothing left to write, so this is much faster than
                // reading everything.
                match f.file.sync_all() {
                    Ok(()) => f.proven = true,
                    // Untested: only a disk that fails gets here, see `just power`.
                    // It says so only once.
                    Err(_) => f.failed = f.content,
                }
            }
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
            f.complete = true;
            f.file = Arc::new(file);
            f.download = None;
        }
        Ok(f)
    }

    /// This thread has opened the file for writing.
    pub fn opened_by(&mut self, fh: UseId, thread: u32) {
        if let Some(used) = self.uses.get_mut(&fh) {
            used.opener = used.program(thread);
        }
    }

    /// This thread writes to the file.
    fn written_by(&mut self, fh: UseId, thread: u32) {
        if let Some(used) = self.uses.get_mut(&fh) {
            used.writer = used.program(thread);
        }
    }

    pub fn write(&mut self, fh: UseId, offset: u64, data: &[u8]) -> Result<(), Errno> {
        let inode = self.uses.get(&fh).ok_or(Errno::EBADF)?.inode;
        let f = self.own_copy(inode, true)?;
        f.failed = None;
        f.dirty = true;
        f.writes += 1;
        f.written = now();
        f.modified = None;
        f.waiting.get_or_insert_with(Instant::now);
        // After a failure, nobody knows how much was written.
        let sums = f.sums.take();
        f.file.write_all_at(data, offset).map_err(errno)?;
        f.sums = sums.map(|mut sums| {
            sums.wrote(offset, data.len() as u64);
            sums
        });
        Ok(())
    }

    pub fn truncate(&mut self, inode: Inode, size: u64) -> Result<(), Errno> {
        let f = self.own_copy(inode, size > 0)?;
        f.failed = None;
        f.dirty = true;
        f.writes += 1;
        f.written = now();
        f.modified = None;
        f.waiting.get_or_insert_with(Instant::now);
        f.file.set_len(size).map_err(errno)?;
        if let Some(sums) = &mut f.sums {
            sums.resize(size);
        }
        Ok(())
    }

    pub fn inode_of(&self, fh: UseId) -> Result<Inode, Errno> {
        Ok(self.uses.get(&fh).ok_or(Errno::EBADF)?.inode)
    }

    fn store(&mut self, inode: Inode, summed: io::Result<(Content, Changing)>) -> Result<(), Errno> {
        let (content, sums) = summed.map_err(errno)?;
        self.repair()?;
        self.files.get_mut(&inode).ok_or(Errno::EBADF)?.sums = Some(sums);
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

    /// An open file, if this is still its working copy with unsaved changes.
    fn working_copy(&self, inode: Inode, file: &Arc<File>) -> Option<&OpenFile> {
        self.files.get(&inode).filter(|f| Arc::ptr_eq(&f.file, file) && f.dirty && !f.damaged && !f.detached)
    }

    /// Makes a copy of an open file its new content. `from` is when it was made,
    /// and `writes` belongs to that time.
    fn store_copy(
        &mut self,
        inode: Inode,
        file: &Arc<File>,
        copy: (PathBuf, Content, Attributes),
        sums: Changing,
        writes: u64,
        from: (Instant, SystemTime),
    ) -> Result<(), Errno> {
        self.repair()?;
        let (path, content, attributes) = copy;
        let Some(f) = self.working_copy(inode, file) else {
            // Saved or deleted meanwhile.
            return fs::remove_file(path).map_err(errno);
        };
        let closed = self.client.close(f.handle.clone(), Saved::Copy(path, content), attributes);
        let node = closed.map_err(|e| self.failed(e))?;
        let handle = self.client.open(node).map_err(|e| self.failed(e))?;
        self.client.send_early(node);
        self.assign(node, inode);
        let f = self.files.get_mut(&inode).expect("checked");
        f.node = node;
        f.handle = handle;
        f.content = Some(content);
        f.early = Some((content, from.1));
        f.waiting = Some(from.0);
        if f.writes == writes {
            // The working copy is the same and was synced, so it needs no name.
            f.waiting = None;
            f.dirty = false;
            f.proven = true;
            f.sums = Some(sums);
            let _ = f.copy.take().map(fs::remove_file);
        }
        Ok(())
    }

    // ---- Names ----

    /// A new empty file, open for writing.
    pub fn create(&mut self, parent: NodeId, name: &str, executable: bool) -> Result<Created, Errno> {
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
        Ok(Created { view, inode, fh })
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
    pub fn open(folder: &Path, remote: Remote, policy: Policy, pause: Duration) -> io::Result<Self> {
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
            uploads: Uploads::default(),
            announced: None,
            halted: false,
            downloads: HashMap::new(),
            files: HashMap::new(),
            uses: HashMap::new(),
            next_use: UseId(0),
            inodes: HashMap::new(),
            nodes: HashMap::new(),
            next_inode: Inode(FREE_INODES),
            touched: 0,
        };
        Ok(Self {
            kernel: OnceLock::new(),
            device: OnceLock::new(),
            state: Mutex::new(state),
            saving: Mutex::default(),
            changed: Condvar::new(),
            remote,
            folder: folder.to_owned(),
            store,
            cache,
            pause,
            outbox: Jobs::new(),
            ahead: Jobs::new(),
            ended: AtomicBool::new(false),
        })
    }

    pub fn set_kernel(&self, kernel: Notifier, device: (u32, u32)) {
        let _ = self.kernel.set(kernel);
        let _ = self.device.set(device);
    }

    /// The kernel must ask again for everything it remembers. Older ones can't
    /// be told; they notice after a second.
    pub fn changed_elsewhere(&self) {
        if let Some(kernel) = self.kernel.get() {
            let _ = kernel.inc_epoch();
        }
    }

    /// The kernel must ask for the size again before anyone reads this file.
    pub fn forget_size(&self, inode: Inode) {
        if let Some(kernel) = self.kernel.get() {
            // Fails if the kernel doesn't know the file, which is just as well.
            let _ = kernel.inval_inode(inode.into(), -1, 0);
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
        while start.elapsed() < limit && self.lock().files.values().any(OpenFile::needs_saving) {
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
                let space = state.uploads.space(self.remote.uploads.size());
                state.client.set_upload_limit(space);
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
    pub fn open_inode(&self, inode: Inode, writes: bool, empty: bool) -> Result<UseId, Errno> {
        loop {
            let opened = self.lock().try_open(inode, writes, empty)?;
            let fetched = match opened {
                Ok(fh) => return Ok(fh),
                Err(download) if writes => self.need_all(&download),
                Err(download) => self.need(&download, 0, true),
            };
            fetched.map_err(|e| {
                eprintln!("download failed: {e}");
                errno(e)
            })?;
        }
    }

    /// Whether opening this file would need the network.
    pub fn is_local(&self, inode: Inode, writes: bool) -> bool {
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

    pub fn write(&self, fh: UseId, offset: u64, data: &[u8], thread: u32) -> Result<(), Errno> {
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
    pub fn save_written(&self, fh: UseId) -> Result<(), Errno> {
        let Use { inode, writes, .. } = *self.lock().uses.get(&fh).ok_or(Errno::EBADF)?;
        if writes { self.save(inode) } else { Ok(()) }
    }

    /// A program closes the file. If others that share it go on, it isn't
    /// finished. The last one saves it, or `release` if that isn't noticed.
    pub fn close(&self, fh: UseId, thread: u32) -> Result<(), Errno> {
        let used = {
            let state = self.lock();
            let used = *state.uses.get(&fh).ok_or(Errno::EBADF)?;
            if !used.writes || !state.files.get(&used.inode).is_some_and(OpenFile::needs_saving) {
                return Ok(());
            }
            used
        };
        if let (Some(&device), Some(closing)) = (self.device.get(), used.program(thread))
            && is_still_written(
                FileId { device, inode: used.inode },
                closing.process,
                used.opener.map(|p| p.process),
                used.writer.map(|p| p.process),
            )
        {
            return Ok(());
        }
        self.save(used.inode)
    }

    /// Syncs an open file. A failure is reported only once, so it is noted.
    fn sync_open(&self, inode: Inode, file: &Arc<File>) -> Result<(), Errno> {
        file.sync_all().map_err(|e| {
            // Untested: only a disk that fails gets here. `just power` has one.
            eprintln!("an open file can't be written: {e}");
            if let Some(f) = self.lock().files.get_mut(&inode).filter(|f| Arc::ptr_eq(&f.file, file)) {
                f.damaged = true;
            }
            errno(e)
        })
    }

    /// Uploads files that stay open for a long time.
    pub fn upload_open_files(&self) {
        let due = self.lock().upload_early(self.pause);
        for inode in due.unwrap_or_default() {
            if let Err(e) = self.upload_open(inode) {
                eprintln!("an open file can't be uploaded yet: {}", io::Error::from_raw_os_error(e.into()));
                let _ = fs::remove_file(self.folder.join(INSTANT_COPY));
            }
            // Whatever is still waiting tries again after the same time.
            let mut state = self.lock();
            if let Some(f) = state.files.get_mut(&inode)
                && f.early.is_none()
            {
                f.waiting = f.waiting.map(|_| Instant::now());
            }
            drop(state);
            self.changed.notify_all();
        }
    }

    /// Makes what is in the file at this moment its new content, and sends it.
    /// Programs go on writing to the working copy. Does nothing if the file
    /// system can't make instant copies.
    fn upload_open(&self, inode: Inode) -> Result<(), Errno> {
        let file = {
            let mut state = self.lock();
            state.repair()?;
            let state = &mut *state;
            let Some(f) = state.files.get_mut(&inode).filter(|f| f.failed.is_none()) else { return Ok(()) };
            if !f.dirty {
                // The program has made it durable, so it is saved already.
                state.client.send_early(f.node);
                f.early = f.content.map(|c| (c, SystemTime::now()));
                f.waiting = None;
                return Ok(());
            }
            f.file.clone()
        };
        // Nobody has to wait while most of it is written.
        self.sync_open(inode, &file)?;
        let path = self.folder.join(INSTANT_COPY);
        let copy = create_new(&path).map_err(errno)?;
        let (writes, from, attributes, sums) = {
            let state = self.lock();
            let Some(f) = state.working_copy(inode, &file) else {
                // Untested: saved or deleted in the instant since the sync.
                return fs::remove_file(path).map_err(errno);
            };
            if let Err(e) = ioctl_ficlone(&copy, &*file) {
                fs::remove_file(path).map_err(errno)?;
                let unsupported = [RustixErrno::OPNOTSUPP, RustixErrno::NOTTY, RustixErrno::INVAL];
                return if unsupported.contains(&e) { Ok(()) } else { Err(errno(e.into())) };
            }
            let executable = state.client.get(state.client.resolve(f.node)).is_some_and(|v| v.attributes.executable);
            let attributes = Attributes { modified: f.modified.unwrap_or(f.written), executable };
            (f.writes, (Instant::now(), SystemTime::now()), attributes, f.sums.clone())
        };
        // What couldn't be written may be missing in the copy as well.
        self.sync_open(inode, &file)?;
        let (content, sums) = checksum(&copy, sums).map_err(errno)?;
        self.lock().store_copy(inode, &file, (path, content, attributes), sums, writes, from)
    }

    /// Makes what was written so far the new content of the file.
    pub fn save(&self, inode: Inode) -> Result<(), Errno> {
        self.save_if(inode, |_| true)
    }

    /// Others may open the file or write at any time in between, so `wanted` is
    /// asked again.
    fn save_if(&self, inode: Inode, wanted: impl Fn(&OpenFile) -> bool) -> Result<(), Errno> {
        for attempt in 0.. {
            let mut state = self.lock();
            let Some(f) = state.files.get(&inode).filter(|f| f.needs_saving() && wanted(f)) else {
                return Ok(());
            };
            if f.damaged {
                return Err(Errno::EIO);
            }
            let (file, writes, since, sums) = (f.file.clone(), f.writes, f.since, f.sums.clone());
            state.check_failed(inode)?;
            if attempt == 2 {
                // Someone keeps writing. Hold them up this time.
                return state.store(inode, checksum(&file, sums));
            }
            drop(state);
            if since.elapsed() > MAY_BE_WRITTEN {
                self.sync_open(inode, &file)?;
            }
            let summed = checksum(&file, sums);
            let mut state = self.lock();
            match state.files.get(&inode) {
                Some(f) if f.needs_saving() && f.writes == writes && wanted(f) => return state.store(inode, summed),
                _ => {}
            }
        }
        unreachable!("the third attempt always returns")
    }

    pub fn release(&self, fh: UseId) -> Result<(), Errno> {
        let Use { inode, writes, .. } = *self.lock().uses.get(&fh).ok_or(Errno::EBADF)?;
        // This comes some time after closing. By now, someone else may have
        // begun to write; then the file is theirs to finish.
        let saved = if writes { self.save_if(inode, |f| f.writers == 1) } else { Ok(()) };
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

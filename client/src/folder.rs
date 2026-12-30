//! Connects the kernel to `Shared`. The only place that uses `fuser`.

use crate::files::{Created, Inode, OpenFile, Shared, State, UseId, errno, now};
use crate::programs::FileId;
use fuser::{
    Errno, FileAttr, FileHandle, FileType, Filesystem, FopenFlags, Generation, INodeNo, InitFlags, KernelConfig,
    LockOwner, Mode, MountOption, OpenAccMode, OpenFlags, Owner, RenameFlags, ReplyAttr, ReplyCreate, ReplyData,
    ReplyDirectory, ReplyDirectoryPlus, ReplyEmpty, ReplyEntry, ReplyOpen, ReplyStatfs, ReplyWrite, Request,
    SecurityContext, Session, SetAttr, TimeOrNow, WriteFlags,
};
use holdall_core::client::View;
use holdall_core::protocol::{Attributes, Kind, ROOT};
use std::collections::{BTreeMap, HashMap};
use std::ffi::OsStr;
use std::io;
use std::os::unix::fs::{FileExt, MetadataExt};
use std::path::Path;
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// The kernel may answer on its own for this long. Changes from elsewhere show
/// up at once nevertheless, see `Shared::changed_elsewhere`. An old size could
/// cut off what programs read, so `open` makes the kernel forget it.
const TTL: Duration = Duration::from_secs(1);
const MAX_NAME: usize = 255;

impl From<INodeNo> for Inode {
    fn from(inode: INodeNo) -> Self {
        Self(inode.0)
    }
}

impl From<Inode> for INodeNo {
    fn from(inode: Inode) -> Self {
        Self(inode.0)
    }
}

impl From<FileHandle> for UseId {
    fn from(fh: FileHandle) -> Self {
        Self(fh.0)
    }
}

impl From<UseId> for FileHandle {
    fn from(fh: UseId) -> Self {
        Self(fh.0)
    }
}

struct Entry {
    inode: Inode,
    kind: FileType,
    name: String,
    /// Not for `.` and `..`.
    attr: Option<FileAttr>,
}

struct Listing {
    entries: Vec<Entry>,
    /// `State::changes` at that time.
    changes: u64,
}

#[derive(Default)]
struct Listings {
    last: u64,
    open: HashMap<FileHandle, Arc<Listing>>,
}

#[derive(Clone)]
struct Folder {
    shared: Arc<Shared>,
    uid: u32,
    gid: u32,
    /// Listings are fixed when a program starts reading them.
    listings: Arc<Mutex<Listings>>,
}

fn time(nanos: i64) -> SystemTime {
    let distance = Duration::from_nanos(nanos.unsigned_abs());
    if nanos < 0 { UNIX_EPOCH - distance } else { UNIX_EPOCH + distance }
}

fn nanos(time: TimeOrNow) -> i64 {
    match time {
        TimeOrNow::Now => now(),
        TimeOrNow::SpecificTime(t) => match t.duration_since(UNIX_EPOCH) {
            Ok(d) => d.as_nanos() as i64,
            Err(e) => -(e.duration().as_nanos() as i64),
        },
    }
}

fn text(name: &OsStr) -> Result<&str, Errno> {
    let name = name.to_str().ok_or(Errno::EINVAL)?;
    if name.len() > MAX_NAME { Err(Errno::ENAMETOOLONG) } else { Ok(name) }
}

fn file_type(kind: Kind) -> FileType {
    match kind {
        Kind::Folder => FileType::Directory,
        Kind::File => FileType::RegularFile,
    }
}

impl Folder {
    fn attr(&self, inode: Inode, kind: Kind, size: u64, attributes: Attributes) -> FileAttr {
        let modified = time(attributes.modified);
        let perm = if kind == Kind::Folder || attributes.executable { 0o755 } else { 0o644 };
        FileAttr {
            ino: inode.into(),
            size,
            blocks: size.div_ceil(512),
            atime: modified,
            mtime: modified,
            ctime: modified,
            crtime: modified,
            kind: file_type(kind),
            perm,
            nlink: 1,
            uid: self.uid,
            gid: self.gid,
            rdev: 0,
            blksize: 4096,
            flags: 0,
        }
    }

    fn attr_of_open(&self, inode: Inode, f: &OpenFile, executable: bool) -> Result<FileAttr, Errno> {
        let size = f.file.metadata().map_err(errno)?.size();
        let modified = f.modified.unwrap_or(f.written);
        Ok(self.attr(inode, Kind::File, size, Attributes { modified, executable }))
    }

    fn attr_of(&self, inode: Inode, view: &View) -> FileAttr {
        self.attr(inode, view.kind, view.content.map_or(0, |c| c.size), view.attributes)
    }

    fn attr_of_inode(&self, state: &State, inode: Inode) -> Result<FileAttr, Errno> {
        self.current_attr(state, inode, state.view(inode).as_ref().map_err(|e| *e))
    }

    fn current_attr(&self, state: &State, inode: Inode, view: Result<&View, Errno>) -> Result<FileAttr, Errno> {
        match state.open_file(inode) {
            Some(f) if f.differs_from(view.ok().and_then(|v| v.content)) => {
                let attr = self.attr_of_open(inode, f, view.is_ok_and(|v| v.attributes.executable))?;
                Ok(FileAttr { nlink: u32::from(!f.detached), ..attr })
            }
            _ => Ok(self.attr_of(inode, view?)),
        }
    }

    fn look_up(&self, parent: Inode, name: &OsStr) -> Result<FileAttr, Errno> {
        let name = text(name)?;
        self.shared.with_folders(|state| {
            let parent = state.node(parent);
            let view = state.look_up(parent, name)?.ok_or(Errno::ENOENT)?;
            let inode = state.inode(&view);
            self.attr_of_inode(state, inode)
        })
    }

    fn make_folder(&self, parent: Inode, name: &OsStr) -> Result<FileAttr, Errno> {
        let name = text(name)?;
        self.shared.with_folders(|state| {
            state.repair()?;
            let parent = state.node(parent);
            let attributes = Attributes { modified: now(), executable: false };
            let id = state.client.create_folder(parent, name, attributes).map_err(|e| state.failed(e))?;
            let view = state.client.get(id).ok_or(Errno::EIO)?;
            let inode = state.inode(&view);
            Ok(self.attr_of(inode, &view))
        })
    }

    fn remove(&self, parent: Inode, name: &OsStr, kind: Kind) -> Result<(), Errno> {
        let name = text(name)?;
        self.shared.with_folders(|state| {
            let parent = state.node(parent);
            state.remove(parent, name, kind)
        })
    }

    fn move_to(
        &self,
        parent: Inode,
        name: &OsStr,
        new_parent: Inode,
        new_name: &OsStr,
        flags: RenameFlags,
    ) -> Result<(), Errno> {
        if !RenameFlags::RENAME_NOREPLACE.contains(flags) {
            return Err(Errno::EINVAL);
        }
        let (name, new_name) = (text(name)?, text(new_name)?);
        loop {
            // Some programs rename before they close. What they wrote belongs
            // to the new name, so it must not replace a file half-finished.
            let unsaved = self.shared.with_folders(|state| {
                let (parent, new_parent) = (state.node(parent), state.node(new_parent));
                let view = state.look_up(parent, name)?.ok_or(Errno::ENOENT)?;
                if !flags.is_empty() && state.look_up(new_parent, new_name)?.is_some() {
                    return Err(Errno::EEXIST);
                }
                let inode = state.inode(&view);
                if state.open_file(inode).is_some_and(OpenFile::is_dirty) {
                    return Ok(Some(inode));
                }
                state.rename(view.id, new_parent, new_name).map(|()| None)
            })?;
            match unsaved {
                Some(inode) => self.shared.save(inode)?,
                None => return Ok(()),
            }
        }
    }

    fn set(&self, inode: Inode, changes: SetAttr, fh: Option<UseId>) -> Result<FileAttr, Errno> {
        if changes.uid.is_some_and(|u| u != self.uid) || changes.gid.is_some_and(|g| g != self.gid) {
            return Err(Errno::EPERM);
        }
        if let Some(size) = changes.size {
            if let Some(fh) = fh {
                let mut state = self.shared.lock();
                let inode = state.inode_of(fh)?;
                state.truncate(inode, size)?;
            } else {
                let fh = self.shared.open_inode(inode, true, size == 0)?;
                let changed = if size == 0 { Ok(()) } else { self.shared.lock().truncate(inode, size) };
                let saved = self.shared.release(fh);
                changed.and(saved)?;
            }
        }
        let mut state = self.shared.lock();
        if changes.mode.is_some() || changes.mtime.is_some() {
            let modified = changes.mtime.map(nanos);
            let executable = changes.mode.map(|m| m.contains(Mode::S_IXUSR));
            let node = state.node(inode);
            let open = state.open_file_mut(inode);
            let detached = open.as_ref().is_some_and(|f| f.detached);
            let mut later = false;
            if let Some(f) = open.filter(|f| f.is_dirty()) {
                // Goes along with the content when that is saved.
                f.modified = modified.or(f.modified);
                later = true;
            }
            if !detached && node != ROOT && (executable.is_some() || !later) {
                let old = state.view(inode)?.attributes;
                let attributes = Attributes {
                    modified: modified.filter(|_| !later).unwrap_or(old.modified),
                    executable: executable.unwrap_or(old.executable),
                };
                state.repair()?;
                state.client.set_attributes(node, attributes).map_err(|e| state.failed(e))?;
                self.shared.changed.notify_all();
            }
        }
        self.attr_of_inode(&state, inode)
    }

    fn list(&self, inode: Inode) -> Result<Listing, Errno> {
        self.shared.with_folders(|state| {
            let folder = state.view(inode)?;
            let parent = if folder.id == ROOT { None } else { state.client.get(folder.parent) };
            let above = parent.map_or(INodeNo::ROOT.into(), |p| state.inode(&p));
            // Two nodes can share a name for a moment; `lookup` decides.
            let mut views: BTreeMap<String, View> = BTreeMap::new();
            for view in state.client.children(folder.id).map_err(|e| state.failed(e))? {
                if views.contains_key(&view.name) {
                    views.extend(state.look_up(folder.id, &view.name)?.map(|v| (v.name.clone(), v)));
                } else {
                    views.insert(view.name.clone(), view);
                }
            }
            let dots = [(inode, "."), (above, "..")];
            let dots =
                dots.map(|(inode, name)| Entry { inode, kind: FileType::Directory, name: name.into(), attr: None });
            let mut entries = Vec::from(dots);
            for view in views.into_values() {
                let inode = state.inode(&view);
                let attr = self.current_attr(state, inode, Ok(&view))?;
                entries.push(Entry { inode, kind: file_type(view.kind), name: view.name, attr: Some(attr) });
            }
            Ok(Listing { entries, changes: state.changes() })
        })
    }

    fn listing(&self, fh: FileHandle) -> Result<Arc<Listing>, Errno> {
        let listings = self.listings.lock().expect("never held while failing");
        listings.open.get(&fh).cloned().ok_or(Errno::EBADF)
    }

    /// Until the complete list is known, looking into a folder may have to wait
    /// for the network.
    fn run(&self, work: impl FnOnce(&Folder) + Send + 'static) {
        if self.shared.lock().client.state().listed {
            work(self);
        } else {
            let this = self.clone();
            elsewhere(move || work(&this));
        }
    }
}

/// Answers from another thread, so that waiting for the network or a large
/// file doesn't hold up everything else.
fn elsewhere(work: impl FnOnce() + Send + 'static) {
    thread::spawn(work);
}

fn answer(reply: ReplyEmpty, result: Result<(), Errno>) {
    match result {
        Ok(()) => reply.ok(),
        Err(e) => reply.error(e),
    }
}

fn entry(reply: ReplyEntry, result: Result<FileAttr, Errno>) {
    match result {
        Ok(attr) => reply.entry(&TTL, &attr, Generation(0)),
        Err(e) => reply.error(e),
    }
}

impl Filesystem for Folder {
    fn init(&mut self, _: &Request, config: &mut KernelConfig) -> io::Result<()> {
        // Emptying a file while opening it saves downloading it first.
        config
            .add_capabilities(InitFlags::FUSE_ATOMIC_O_TRUNC)
            .map_err(|_| io::Error::other("the kernel is too old"))?;
        // Names and details in one answer. Without it, listing is only slower.
        let _ = config.add_capabilities(InitFlags::FUSE_DO_READDIRPLUS | InitFlags::FUSE_READDIRPLUS_AUTO);
        Ok(())
    }

    fn lookup(&self, _: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEntry) {
        let name = name.to_owned();
        self.run(move |this| entry(reply, this.look_up(parent.into(), &name)));
    }

    fn getattr(&self, _: &Request, inode: INodeNo, _: Option<FileHandle>, reply: ReplyAttr) {
        let result = self.attr_of_inode(&self.shared.lock(), inode.into());
        match result {
            Ok(attr) => reply.attr(&TTL, &attr),
            Err(e) => reply.error(e),
        }
    }

    fn setattr(
        &self,
        _: &Request,
        inode: INodeNo,
        changes: SetAttr,
        fh: Option<FileHandle>,
        _: bool,
        reply: ReplyAttr,
    ) {
        let this = self.clone();
        let work = move || match this.set(inode.into(), changes, fh.map(UseId::from)) {
            Ok(attr) => reply.attr(&TTL, &attr),
            Err(e) => reply.error(e),
        };
        if changes.size.is_some() && fh.is_none() { elsewhere(work) } else { work() }
    }

    fn mkdir(
        &self,
        _: &Request,
        parent: INodeNo,
        name: &OsStr,
        _: Mode,
        _: Mode,
        _: Owner,
        _: &[SecurityContext<'_>],
        reply: ReplyEntry,
    ) {
        let name = name.to_owned();
        self.run(move |this| {
            entry(reply, this.make_folder(parent.into(), &name));
            this.shared.changed.notify_all();
        });
    }

    fn unlink(&self, _: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEmpty) {
        let name = name.to_owned();
        self.run(move |this| {
            answer(reply, this.remove(parent.into(), &name, Kind::File));
            this.shared.changed.notify_all();
        });
    }

    fn rmdir(&self, _: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEmpty) {
        let name = name.to_owned();
        self.run(move |this| {
            answer(reply, this.remove(parent.into(), &name, Kind::Folder));
            this.shared.changed.notify_all();
        });
    }

    fn rename(
        &self,
        _: &Request,
        parent: INodeNo,
        name: &OsStr,
        new_parent: INodeNo,
        new_name: &OsStr,
        flags: RenameFlags,
        _: Option<Owner>,
        reply: ReplyEmpty,
    ) {
        let (name, new_name) = (name.to_owned(), new_name.to_owned());
        self.run(move |this| {
            answer(reply, this.move_to(parent.into(), &name, new_parent.into(), &new_name, flags));
            this.shared.changed.notify_all();
        });
    }

    fn open(&self, request: &Request, inode: INodeNo, flags: OpenFlags, _: bool, reply: ReplyOpen) {
        let writes = !matches!(flags.acc_mode(), OpenAccMode::O_RDONLY);
        let empty = flags.0 & libc::O_TRUNC != 0;
        let shared = self.shared.clone();
        let thread = request.pid();
        let work = move || match shared.open_inode(inode.into(), writes, empty) {
            Ok(fh) => {
                if writes {
                    shared.lock().opened_by(fh, thread);
                }
                shared.forget_size(inode.into());
                reply.opened(fh.into(), FopenFlags::empty());
            }
            Err(e) => reply.error(e),
        };
        if empty || self.shared.is_local(inode.into(), writes) { work() } else { elsewhere(work) }
    }

    fn create(
        &self,
        request: &Request,
        parent: INodeNo,
        name: &OsStr,
        mode: Mode,
        _: Mode,
        _: OpenFlags,
        _: bool,
        _: Owner,
        _: &[SecurityContext<'_>],
        reply: ReplyCreate,
    ) {
        let name = name.to_owned();
        let executable = mode.contains(Mode::S_IXUSR);
        let thread = request.pid();
        self.run(move |this| {
            let created = text(&name).and_then(|name| {
                this.shared.with_folders(|state| state.create(state.node(parent.into()), name, executable))
            });
            match created {
                Ok(Created { view, inode, fh }) => {
                    this.shared.lock().opened_by(fh, thread);
                    let attr = this.attr_of(inode, &view);
                    reply.created(&TTL, &attr, Generation(0), fh.into(), FopenFlags::empty());
                }
                Err(e) => reply.error(e),
            }
        });
    }

    fn read(
        &self,
        _: &Request,
        _: INodeNo,
        fh: FileHandle,
        offset: u64,
        size: u32,
        _: OpenFlags,
        _: Option<LockOwner>,
        reply: ReplyData,
    ) {
        let found = self.shared.lock().used_file(fh.into()).map(|f| (f.file.clone(), f.download.clone()));
        if let Ok((_, Some(download))) = found {
            let shared = self.shared.clone();
            return elsewhere(move || match shared.read(&download, offset, size as usize) {
                Ok(bytes) => reply.data(&bytes),
                Err(e) => reply.error(e),
            });
        }
        let read = found.and_then(|(file, _)| {
            let mut buffer = vec![0; size as usize];
            let mut filled = 0;
            while filled < buffer.len() {
                match file.read_at(&mut buffer[filled..], offset + filled as u64).map_err(errno)? {
                    0 => break,
                    n => filled += n,
                }
            }
            buffer.truncate(filled);
            Ok(buffer)
        });
        match read {
            Ok(bytes) => reply.data(&bytes),
            Err(e) => reply.error(e),
        }
    }

    fn write(
        &self,
        request: &Request,
        _: INodeNo,
        fh: FileHandle,
        offset: u64,
        data: &[u8],
        _: WriteFlags,
        _: OpenFlags,
        _: Option<LockOwner>,
        reply: ReplyWrite,
    ) {
        let result = self.shared.write(fh.into(), offset, data, request.pid());
        match result {
            Ok(()) => reply.written(data.len() as u32),
            Err(e) => reply.error(e),
        }
    }

    fn flush(&self, request: &Request, _: INodeNo, fh: FileHandle, _: LockOwner, reply: ReplyEmpty) {
        let shared = self.shared.clone();
        let thread = request.pid();
        elsewhere(move || {
            answer(reply, shared.close(fh.into(), thread));
        });
    }

    fn release(
        &self,
        _: &Request,
        _: INodeNo,
        fh: FileHandle,
        _: OpenFlags,
        _: Option<LockOwner>,
        _: bool,
        reply: ReplyEmpty,
    ) {
        answer(reply, self.shared.release(fh.into()));
    }

    fn fsync(&self, _: &Request, _: INodeNo, fh: FileHandle, _: bool, reply: ReplyEmpty) {
        let shared = self.shared.clone();
        elsewhere(move || {
            answer(reply, shared.save_written(fh.into()).and_then(|()| shared.flush()));
        });
    }

    fn fsyncdir(&self, _: &Request, _: INodeNo, _: FileHandle, _: bool, reply: ReplyEmpty) {
        answer(reply, self.shared.flush());
    }

    fn opendir(&self, _: &Request, inode: INodeNo, _: OpenFlags, reply: ReplyOpen) {
        self.run(move |this| match this.list(inode.into()) {
            Ok(listing) => {
                let mut listings = this.listings.lock().expect("never held while failing");
                listings.last += 1;
                let fh = FileHandle(listings.last);
                listings.open.insert(fh, Arc::new(listing));
                reply.opened(fh, FopenFlags::empty());
            }
            Err(e) => reply.error(e),
        });
    }

    fn readdir(&self, _: &Request, _: INodeNo, fh: FileHandle, offset: u64, mut reply: ReplyDirectory) {
        let listing = match self.listing(fh) {
            Ok(listing) => listing,
            Err(e) => return reply.error(e),
        };
        for (i, e) in listing.entries.iter().enumerate().skip(offset as usize) {
            if reply.add(e.inode.into(), i as u64 + 1, e.kind, &e.name) {
                break;
            }
        }
        reply.ok();
    }

    fn readdirplus(&self, _: &Request, _: INodeNo, fh: FileHandle, offset: u64, mut reply: ReplyDirectoryPlus) {
        let listing = match self.listing(fh) {
            Ok(listing) => listing,
            Err(e) => return reply.error(e),
        };
        // Old details must not replace what the kernel has learned since.
        let current = self.shared.lock().changes() == listing.changes;
        for (i, e) in listing.entries.iter().enumerate().skip(offset as usize) {
            let next = i as u64 + 1;
            let full = match e.attr.filter(|_| current) {
                Some(attr) => reply.add(next, &e.name, &TTL, &attr, Generation(0)),
                None => reply.add_without_attr(e.inode.into(), next, e.kind, &e.name),
            };
            if full {
                break;
            }
        }
        reply.ok();
    }

    fn releasedir(&self, _: &Request, _: INodeNo, fh: FileHandle, _: OpenFlags, reply: ReplyEmpty) {
        self.listings.lock().expect("never held while failing").open.remove(&fh);
        reply.ok();
    }

    fn statfs(&self, _: &Request, _: INodeNo, reply: ReplyStatfs) {
        // Space on this device, because that is what saving needs.
        let folder = self.shared.lock().folder.clone();
        match rustix::fs::statvfs(&folder) {
            Ok(s) => reply.statfs(
                s.f_blocks,
                s.f_bfree,
                s.f_bavail,
                s.f_files,
                s.f_ffree,
                s.f_bsize as u32,
                MAX_NAME as u32,
                s.f_frsize as u32,
            ),
            Err(e) => reply.error(errno(e.into())),
        }
    }
}

/// If this program was killed, `fusermount3` should have removed the folder.
/// Sometimes it doesn't, and then nobody could use the folder any more.
fn remove_leftover(mountpoint: &Path) -> io::Result<()> {
    let is_left = || rustix::fs::statvfs(mountpoint).is_err_and(|e| e == rustix::io::Errno::NOTCONN);
    let start = Instant::now();
    // It may be about to do so, and must not remove the new folder instead.
    while is_left() {
        if start.elapsed() > Duration::from_secs(1) {
            let result = Command::new("fusermount3").args(["-u", "-z", "--"]).arg(mountpoint).status()?;
            if !result.success() {
                return Err(io::Error::other(format!("{} is still there from a crash", mountpoint.display())));
            }
            break;
        }
        thread::sleep(Duration::from_millis(50));
    }
    Ok(())
}

/// Shows the folder until it is unmounted. `mounted` receives a function that
/// does this from another thread.
pub fn mount(shared: Arc<Shared>, mountpoint: &Path, mounted: impl FnOnce(Box<dyn FnMut() + Send>)) -> io::Result<()> {
    let mut config = fuser::Config::default();
    config.mount_options = vec![
        MountOption::FSName("holdall".into()),
        MountOption::Subtype("holdall".into()),
        MountOption::DefaultPermissions,
        MountOption::AutoUnmount,
        MountOption::NoDev,
        MountOption::NoSuid,
    ];
    config.n_threads = Some(4);
    let folder = Folder {
        shared: shared.clone(),
        uid: rustix::process::getuid().as_raw(),
        gid: rustix::process::getgid().as_raw(),
        listings: Arc::default(),
    };
    remove_leftover(mountpoint)?;
    let mut session = Session::new(folder, mountpoint, &config)?;
    shared.set_kernel(session.notifier(), FileId::of(mountpoint)?.device);
    let mut unmounter = session.unmount_callable();
    mounted(Box::new(move || {
        if let Err(e) = unmounter.unmount() {
            eprintln!("can't unmount: {e}");
        }
    }));
    session.run()
}

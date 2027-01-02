//! A disk that can lose power or refuse writes.
//!
//! Like a real one it may keep written blocks in its memory until it is told to
//! flush them. A power cut keeps any selection of those, in no order.

use fuser::{
    BackgroundSession, Config, Errno, FileAttr, FileHandle, FileType, Filesystem, FopenFlags, Generation, INodeNo,
    LockOwner, OpenFlags, ReplyAttr, ReplyData, ReplyEmpty, ReplyEntry, ReplyOpen, ReplyWrite, Request, WriteFlags,
};
use holdall_simulator::Rng;
use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, UNIX_EPOCH};

pub(crate) const BLOCK: usize = 4096;
const SIZE: usize = 400 * 1024 * 1024;
const FILE: INodeNo = INodeNo(2);

/// At the start of every block of the test's files, so that the disk can tell
/// them from everything else.
pub(crate) const MARK: &[u8] = b"content of a file";

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Refuse {
    Nothing,
    /// The blocks of the test's files.
    Contents,
    /// The pages of the databases, but not their journals.
    Databases,
    /// Their journals, if the pages contain the mark.
    Journals,
    Blocks(Vec<Range<u64>>),
    Everything,
}

struct State {
    durable: Vec<u8>,
    /// Written since the last flush, in this order.
    cached: Vec<(usize, Vec<u8>)>,
    newest: BTreeMap<usize, usize>,
    dead: bool,
    refuse: Refuse,
    refused: u64,
    fuse: Option<(usize, Rng)>,
    /// Unflushed blocks that cuts have kept and lost.
    kept: u64,
    lost: u64,
    slow: bool,
    /// Where the last write ended.
    head: u64,
}

/// About what a hard disk manages.
const FLUSH: Duration = Duration::from_millis(20);
const BYTES_PER_MICROSECOND: u64 = 100;
/// To write elsewhere. A single jump takes longer, but a disk sorts many of them.
const JUMP: Duration = Duration::from_millis(1);

/// Recognizes a page of a SQLite tree by its header.
fn is_page(block: &[u8]) -> bool {
    let number = |at: usize| usize::from(u16::from_be_bytes([block[at], block[at + 1]]));
    let header = match block[0] {
        2 | 5 => 12,
        10 | 13 => 8,
        _ => return block.starts_with(b"SQLite format 3"),
    };
    let (cells, start) = (number(3), number(5));
    let end = header + 2 * cells;
    (end..=BLOCK).contains(&start) && (header..end).step_by(2).all(|at| (start..BLOCK).contains(&number(at)))
}

/// The journal contains the pages, but they don't start with a block.
fn is_journal(block: &[u8]) -> bool {
    !is_page(block) && !block.starts_with(MARK) && block.windows(MARK.len()).any(|w| w == MARK)
}

impl State {
    fn read(&self, block: usize) -> &[u8] {
        match self.newest.get(&block) {
            Some(at) => &self.cached[*at].1,
            None => &self.durable[block * BLOCK..][..BLOCK],
        }
    }

    fn keep(&mut self, block: usize, bytes: &[u8]) {
        self.durable[block * BLOCK..][..BLOCK].copy_from_slice(bytes);
    }

    fn flush(&mut self) {
        self.newest.clear();
        for (block, bytes) in std::mem::take(&mut self.cached) {
            self.keep(block, &bytes);
        }
    }

    fn cut(&mut self, rng: &mut Rng) {
        if std::mem::replace(&mut self.dead, true) {
            return;
        }
        self.fuse = None;
        self.newest.clear();
        let share = [0, 50, 95, 100][rng.below(4)];
        for (block, bytes) in std::mem::take(&mut self.cached) {
            if rng.percent(share) {
                self.keep(block, &bytes);
                self.kept += 1;
            } else {
                self.lost += 1;
            }
        }
    }

    fn refuses(&self, block: usize, bytes: &[u8]) -> bool {
        match &self.refuse {
            Refuse::Nothing => false,
            Refuse::Contents => bytes.starts_with(MARK),
            Refuse::Databases => is_page(bytes),
            Refuse::Journals => is_journal(bytes),
            Refuse::Blocks(ranges) => ranges.iter().any(|r| r.contains(&(block as u64))),
            Refuse::Everything => true,
        }
    }
}

/// Appears as a single file, for a loop device to use.
#[derive(Clone)]
pub(crate) struct Disk(Arc<Mutex<State>>);

impl Disk {
    pub(crate) fn new() -> Self {
        Self(Arc::new(Mutex::new(State {
            durable: vec![0; SIZE],
            cached: Vec::new(),
            newest: BTreeMap::new(),
            dead: false,
            refuse: Refuse::Nothing,
            refused: 0,
            fuse: None,
            kept: 0,
            lost: 0,
            slow: false,
            head: 0,
        })))
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.0.lock().unwrap()
    }

    pub(crate) fn mount(&self, folder: &Path) -> (BackgroundSession, PathBuf) {
        (fuser::spawn_mount(self.clone(), folder, &Config::default()).unwrap(), folder.join("disk"))
    }

    /// Requests come one after the other, so all of them wait.
    pub(crate) fn slow_down(&self) {
        self.lock().slow = true;
    }

    fn take_time(&self, time: Duration) {
        if self.lock().slow {
            std::thread::sleep(time);
        }
    }

    /// From now on nothing works until `revive`.
    pub(crate) fn cut(&self, rng: &mut Rng) {
        self.lock().cut(&mut Rng::new(rng.next_u64()));
    }

    /// Loses everything that was not flushed.
    pub(crate) fn cut_everything(&self) {
        let mut state = self.lock();
        state.dead = true;
        state.fuse = None;
        state.newest.clear();
        state.lost += std::mem::take(&mut state.cached).len() as u64;
    }

    /// Cuts the power during a later write, which hits the busiest moments.
    pub(crate) fn cut_after(&self, writes: usize, rng: &mut Rng) {
        self.lock().fuse = Some((writes, Rng::new(rng.next_u64())));
    }

    pub(crate) fn is_dead(&self) -> bool {
        self.lock().dead
    }

    pub(crate) fn revive(&self) {
        let mut state = self.lock();
        state.dead = false;
        state.refuse = Refuse::Nothing;
    }

    pub(crate) fn refuse(&self, what: Refuse) {
        self.lock().refuse = what;
    }

    pub(crate) fn kept_and_lost(&self) -> (u64, u64) {
        let state = self.lock();
        (state.kept, state.lost)
    }

    /// How many writes were refused so far.
    pub(crate) fn refused(&self) -> u64 {
        self.lock().refused
    }
}

fn attr(inode: INodeNo) -> FileAttr {
    let folder = inode == INodeNo::ROOT;
    FileAttr {
        ino: inode,
        size: SIZE as u64,
        blocks: SIZE as u64 / 512,
        atime: UNIX_EPOCH,
        mtime: UNIX_EPOCH,
        ctime: UNIX_EPOCH,
        crtime: UNIX_EPOCH,
        kind: if folder { FileType::Directory } else { FileType::RegularFile },
        perm: 0o700,
        nlink: 1,
        uid: 0,
        gid: 0,
        rdev: 0,
        blksize: BLOCK as u32,
        flags: 0,
    }
}

impl Filesystem for Disk {
    fn lookup(&self, _: &Request, _: INodeNo, name: &OsStr, reply: ReplyEntry) {
        if name == "disk" {
            reply.entry(&Duration::MAX, &attr(FILE), Generation(0));
        } else {
            reply.error(Errno::ENOENT);
        }
    }

    fn getattr(&self, _: &Request, inode: INodeNo, _: Option<FileHandle>, reply: ReplyAttr) {
        reply.attr(&Duration::from_hours(1), &attr(inode));
    }

    fn open(&self, _: &Request, _: INodeNo, _: OpenFlags, _: bool, reply: ReplyOpen) {
        reply.opened(FileHandle(0), FopenFlags::FOPEN_DIRECT_IO);
    }

    fn read(
        &self,
        _: &Request,
        _: INodeNo,
        _: FileHandle,
        offset: u64,
        size: u32,
        _: OpenFlags,
        _: Option<LockOwner>,
        reply: ReplyData,
    ) {
        let state = self.lock();
        if state.dead {
            return reply.error(Errno::EIO);
        }
        let (start, end) = (offset as usize, (offset as usize + size as usize).min(SIZE));
        let mut bytes = Vec::with_capacity(size as usize + BLOCK);
        for block in start / BLOCK..end.div_ceil(BLOCK) {
            bytes.extend_from_slice(state.read(block));
        }
        reply.data(&bytes[start % BLOCK..][..end - start]);
    }

    fn write(
        &self,
        _: &Request,
        _: INodeNo,
        _: FileHandle,
        offset: u64,
        data: &[u8],
        _: WriteFlags,
        _: OpenFlags,
        _: Option<LockOwner>,
        reply: ReplyWrite,
    ) {
        let end = offset + data.len() as u64;
        let jumps = std::mem::replace(&mut self.lock().head, end) != offset;
        let writing = Duration::from_micros(data.len() as u64 / BYTES_PER_MICROSECOND);
        self.take_time(if jumps { JUMP + writing } else { writing });
        assert!((offset as usize | data.len()).is_multiple_of(BLOCK), "the loop device uses other blocks");
        let mut state = self.lock();
        match state.fuse.take() {
            Some((0, mut rng)) => state.cut(&mut rng),
            Some((left, rng)) => state.fuse = Some((left - 1, rng)),
            None => {}
        }
        let first = offset as usize / BLOCK;
        let refused = data.chunks(BLOCK).enumerate().any(|(n, bytes)| state.refuses(first + n, bytes));
        state.refused += u64::from(refused);
        if state.dead || refused {
            return reply.error(Errno::EIO);
        }
        for (n, bytes) in data.chunks(BLOCK).enumerate() {
            let at = state.cached.len();
            state.newest.insert(first + n, at);
            state.cached.push((first + n, bytes.to_vec()));
        }
        reply.written(data.len() as u32);
    }

    fn flush(&self, _: &Request, _: INodeNo, _: FileHandle, _: LockOwner, reply: ReplyEmpty) {
        reply.ok(); // Only a close.
    }

    fn fsync(&self, _: &Request, _: INodeNo, _: FileHandle, _: bool, reply: ReplyEmpty) {
        self.take_time(FLUSH);
        let mut state = self.lock();
        if state.dead {
            return reply.error(Errno::EIO);
        }
        state.flush();
        reply.ok();
    }
}

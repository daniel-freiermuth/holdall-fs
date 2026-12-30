//! Which programs have a file open for writing.
//!
//! Started programs inherit open files, and each of them closes them again. The
//! kernel doesn't say whether that was the last one, but `/proc` does. Programs
//! that can't be looked at count as if they didn't have the file.

use crate::files::Inode;
use rustix::fs::{AtFlags, CWD, StatxFlags, statx};
use std::fs;
use std::io;
use std::path::Path;

/// How many related programs to look for. Numbers of ended ones are used again,
/// and if that happens while we look, they could seem to form a loop.
const MOST_RELATED: usize = 100;

/// How often to look at a program that opens and closes files all the time.
const MOST_LOOKS: usize = 10;

/// A file, the same for every program: device and inode.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct FileId {
    pub(crate) device: (u32, u32),
    pub(crate) inode: Inode,
}

impl FileId {
    /// Never asks the file system, which may be ours and wait for us.
    pub(crate) fn of(path: &Path) -> io::Result<Self> {
        let found = statx(CWD, path, AtFlags::STATX_DONT_SYNC, StatxFlags::INO)?;
        Ok(Self { device: (found.stx_dev_major, found.stx_dev_minor), inode: Inode(found.stx_ino) })
    }
}

fn field(file: &str, name: &str) -> Option<String> {
    let text = fs::read_to_string(file).ok()?;
    Some(text.lines().find_map(|l| l.strip_prefix(name))?.trim().to_owned())
}

/// Only works while this thread waits for an answer.
pub(crate) fn process_of(thread: u32) -> Option<u32> {
    field(&format!("/proc/{thread}/status"), "Tgid:")?.parse().ok()
}

fn parent(process: u32) -> Option<u32> {
    field(&format!("/proc/{process}/status"), "PPid:")?.parse().ok()
}

fn children(process: u32) -> Vec<u32> {
    let threads = fs::read_dir(format!("/proc/{process}/task")).into_iter().flatten().flatten();
    let lists = threads.filter_map(|t| fs::read_to_string(t.path().join("children")).ok());
    lists.flat_map(|l| l.split_whitespace().filter_map(|c| c.parse().ok()).collect::<Vec<_>>()).collect()
}

/// If in doubt, yes: then the file is saved as soon as the kernel reports that
/// everyone has closed it.
fn can_write(process: u32, file: FileId) -> bool {
    let mut earlier = None;
    for _ in 0..MOST_LOOKS {
        let entries = fs::read_dir(format!("/proc/{process}/fd")).into_iter().flatten().flatten();
        let open: Vec<_> = entries.map(|f| (f.file_name(), FileId::of(&f.path()).ok())).collect();
        let mut found = open.iter().filter(|(_, id)| *id == Some(file));
        if found.any(|(number, _)| {
            let info = format!("/proc/{process}/fdinfo/{}", number.display());
            let flags = field(&info, "flags:").and_then(|f| i32::from_str_radix(&f, 8).ok());
            flags.is_none_or(|f| f & libc::O_ACCMODE != libc::O_RDONLY)
        }) {
            return true;
        }
        // For `echo >&2`, shells move the file to another number and back. That
        // can hide it from one look, but not from two that are the same.
        if earlier.as_ref() == Some(&open) {
            return false;
        }
        earlier = Some(open);
    }
    true
}

/// Whether someone goes on with this file after `closing` has closed it.
/// `opener` has opened it, and `writer` was the last to write.
pub(crate) fn is_still_written(file: FileId, closing: u32, opener: Option<u32>, writer: Option<u32>) -> bool {
    let mut programs = vec![closing];
    if writer != Some(closing) {
        // Maybe opened only for a program that was started with it.
        for next in 0..MOST_RELATED {
            let Some(program) = programs.get(next) else { break };
            programs.extend(children(*program));
        }
    }
    programs.extend(opener);
    programs.extend(writer);
    if opener != Some(closing) {
        // Inherited, maybe through several programs.
        programs.extend(std::iter::successors(parent(closing), |p| parent(*p)).take(MOST_RELATED));
    }
    programs.sort_unstable();
    programs.dedup();
    programs.into_iter().any(|p| can_write(p, file))
}

#[cfg(test)]
mod tests {
    use super::*;
    use rustix::io::{dup2, fcntl_dupfd_cloexec};
    use std::fs::File;
    use std::os::fd::OwnedFd;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Duration;

    /// Shells do this for every `echo >&2`.
    #[test]
    fn files_that_move_to_another_number_are_found() {
        let path = std::env::temp_dir().join(format!("holdall-moving-{}", std::process::id()));
        let mut open = OwnedFd::from(File::create(&path).unwrap());
        let id = FileId::of(&path).unwrap();
        let other = File::open("/dev/null").unwrap();
        let process = std::process::id();
        let stop = AtomicBool::new(false);
        std::thread::scope(|scope| {
            scope.spawn(|| {
                while !stop.load(Ordering::Relaxed) {
                    let away = fcntl_dupfd_cloexec(&open, 100).unwrap();
                    dup2(&other, &mut open).unwrap();
                    dup2(&away, &mut open).unwrap();
                    drop(away);
                    std::thread::sleep(Duration::from_millis(1));
                }
            });
            let missed = (0..10_000).filter(|_| !can_write(process, id)).count();
            stop.store(true, Ordering::Relaxed);
            assert_eq!(missed, 0);
        });
        assert!(can_write(process, id));
        drop(open);
        let _reader = File::open(&path).unwrap();
        assert!(!can_write(process, id));
        fs::remove_file(path).unwrap();
    }

    /// It never looks the same twice, so the file may be hidden each time.
    #[test]
    fn programs_that_change_all_the_time_may_have_the_file() {
        let nobody_has_it = FileId { device: (0, 0), inode: Inode(0) };
        let process = std::process::id();
        assert!(!can_write(process, nobody_has_it));
        let stop = AtomicBool::new(false);
        std::thread::scope(|scope| {
            scope.spawn(|| {
                while !stop.load(Ordering::Relaxed) {
                    let _open: Vec<_> = (0..20).map(|_| File::open("/dev/null").unwrap()).collect();
                }
            });
            let doubted = (0..100_000).any(|_| can_write(process, nobody_has_it));
            stop.store(true, Ordering::Relaxed);
            assert!(doubted);
        });
    }
}

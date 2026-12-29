//! Keeps the cache within its limits.
//!
//! Only looks at `cache/` and `partial/`, which hold nothing but copies of what
//! the server has. Pending changes are elsewhere and can't be reached from here.

use crate::files::{Shared, State};
use fileserver_core::protocol::Content;
use std::collections::VecDeque;
use std::io;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant, SystemTime};

/// Just used, so it may be about to be opened.
const GRACE: Duration = Duration::from_secs(5);
/// File systems may take this long to report space as free.
const DELAY: Duration = Duration::from_secs(40);
/// Counting files takes time, so not again soon if it didn't help. At most this.
const PAUSE: Duration = Duration::from_secs(10);
/// If a disk is full, make room for more than the current write.
const AT_LEAST: u64 = 64 * 1024 * 1024;

/// What programs leave free when they write. Without space for the database,
/// nothing could be confirmed any more, and a full disk would stay full.
pub(crate) const LEFT_BY_PROGRAMS: u64 = 8 * 1024 * 1024;
/// Downloads may use some of it, so small files can still be opened.
pub(crate) const LEFT_BY_DOWNLOADS: u64 = LEFT_BY_PROGRAMS / 2;

#[derive(Debug, Clone, Copy)]
pub struct Policy {
    pub max_size: u64,
    /// Leave this much of the disk to others.
    pub keep_free: u64,
}

/// Bytes, or a number with K, M, G or T.
pub fn parse_size(text: &str) -> Result<u64, String> {
    let digits = text.trim_end_matches(|c: char| !c.is_ascii_digit());
    let shift = match text[digits.len()..].to_ascii_uppercase().as_str() {
        "" => 0,
        "K" => 10,
        "M" => 20,
        "G" => 30,
        "T" => 40,
        _ => return Err("use a number with K, M, G or T, for example 100G".into()),
    };
    let number: u64 = digits.parse().map_err(|_| "this is not a number".to_owned())?;
    number.checked_mul(1 << shift).ok_or_else(|| "this is too large".into())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Place {
    Whole,
    Partial,
}

pub struct Item {
    pub content: Content,
    pub place: Place,
    pub used: SystemTime,
    pub bytes: u64,
}

pub struct Cache {
    policy: Policy,
    /// Estimated size. Corrected whenever the files are counted.
    size: AtomicI64,
    /// Space that was freed, but may not be reported yet.
    freed: Mutex<VecDeque<(Instant, u64)>>,
    cleaning: Mutex<()>,
    pause_until: Mutex<Option<Instant>>,
}

impl Cache {
    pub fn new(policy: Policy) -> Self {
        Self {
            policy,
            size: AtomicI64::new(0),
            freed: Mutex::default(),
            cleaning: Mutex::new(()),
            pause_until: Mutex::new(None),
        }
    }

    pub fn added(&self, bytes: u64) {
        self.size.fetch_add(bytes as i64, Ordering::Relaxed);
    }

    pub fn moved_away(&self, bytes: u64) {
        self.size.fetch_sub(bytes as i64, Ordering::Relaxed);
    }

    fn removed(&self, bytes: u64) {
        self.moved_away(bytes);
        let mut freed = self.freed.lock().unwrap_or_else(PoisonError::into_inner);
        freed.push_back((Instant::now(), bytes));
    }

    fn soon_free(&self) -> u64 {
        let mut freed = self.freed.lock().unwrap_or_else(PoisonError::into_inner);
        while freed.pop_front_if(|(when, _)| when.elapsed() > DELAY).is_some() {}
        freed.iter().map(|(_, bytes)| bytes).sum()
    }

    /// How much must go. A bit more than necessary, so it isn't needed again
    /// right away.
    fn excess(&self, size: u64, free: u64) -> u64 {
        let Policy { max_size, keep_free } = self.policy;
        let above = if size > max_size { size - (max_size - max_size / 10) } else { 0 };
        let below = if free < keep_free { keep_free + keep_free / 10 - free } else { 0 };
        above.max(below)
    }
}

/// How long not to try again. Only if something had to stay, not if more has
/// arrived meanwhile. Files may be opened or closed at any time, so it is just
/// long enough to not count a large cache all the time.
fn pause(needed: u64, removed: u64, took: Duration) -> Option<Duration> {
    (removed < needed).then(|| (took * 100).min(PAUSE))
}

impl State {
    fn is_open(&self, content: Content) -> bool {
        self.downloads.contains_key(&content) || self.has_open(content)
    }
}

impl Shared {
    fn free_space(&self) -> io::Result<u64> {
        let disk = rustix::fs::statvfs(&self.folder)?;
        Ok(disk.f_bavail * disk.f_frsize + self.cache.soon_free())
    }

    /// Fails like a full disk if there wouldn't be this much left.
    pub fn check_space(&self, bytes: u64, left: u64) -> io::Result<()> {
        let disk = rustix::fs::statvfs(&self.folder)?;
        let enough = disk.f_bavail * disk.f_frsize >= bytes + left;
        if enough { Ok(()) } else { Err(io::Error::from_raw_os_error(libc::ENOSPC)) }
    }

    /// Finds out how large the cache is. Takes a while if it is large.
    pub fn count_cache(&self) -> io::Result<Vec<Item>> {
        let before = self.cache.size.load(Ordering::Relaxed);
        let items = self.store.items()?;
        let size: u64 = items.iter().map(|i| i.bytes).sum();
        // Whatever arrived meanwhile may be counted twice, until next time.
        self.cache.size.fetch_add(size as i64 - before, Ordering::Relaxed);
        Ok(items)
    }

    /// Removes what is too much. Cheap if there is nothing to do.
    pub fn clean_cache(&self) -> io::Result<()> {
        let size = || self.cache.size.load(Ordering::Relaxed).max(0) as u64;
        let mut pause_until = self.cache.pause_until.lock().unwrap_or_else(PoisonError::into_inner);
        if pause_until.is_some_and(|t| Instant::now() < t) || self.cache.excess(size(), self.free_space()?) == 0 {
            return Ok(());
        }
        let (start, mut needed) = (Instant::now(), 0);
        let removed = self.remove_unused(GRACE, || {
            needed = self.cache.excess(size(), self.free_space()?);
            Ok(needed)
        })?;
        *pause_until = pause(needed, removed, start.elapsed()).map(|pause| Instant::now() + pause);
        Ok(())
    }

    /// The disk is full. Returns whether trying again makes sense.
    pub fn make_room(&self, bytes: u64) -> bool {
        let removed = self.remove_unused(Duration::ZERO, || Ok(bytes.max(AT_LEAST)));
        // Some file systems only free the space with this.
        let synced = std::fs::File::open(&self.folder).and_then(|f| Ok(rustix::fs::syncfs(f)?));
        removed.is_ok_and(|bytes| bytes > 0) && synced.is_ok()
    }

    /// Removes files unused for longest. `excess` is asked after counting.
    fn remove_unused(&self, grace: Duration, excess: impl FnOnce() -> io::Result<u64>) -> io::Result<u64> {
        let _one = self.cache.cleaning.lock().unwrap_or_else(PoisonError::into_inner);
        if self.lock().client.state().recovery.is_some() {
            return Ok(0); // The server may not have these files any more.
        }
        let mut items = self.count_cache()?;
        let excess = excess()?;
        let mut removed = 0;
        let now = SystemTime::now();
        items.retain(|i| now.duration_since(i.used).is_ok_and(|unused| unused >= grace));
        items.sort_by_key(|i| i.used);
        for item in items {
            if removed >= excess {
                break;
            }
            // Nobody can open it in between while the state is locked.
            let state = self.lock();
            if !state.is_open(item.content) {
                self.store.remove(item.content, item.place)?;
                self.cache.removed(item.bytes);
                removed += item.bytes;
            }
        }
        let downloads: Vec<_> = self.lock().downloads.values().cloned().collect();
        for download in downloads {
            if removed >= excess {
                break;
            }
            let bytes = download.drop_parts(excess - removed)?;
            self.cache.removed(bytes);
            removed += bytes;
        }
        Ok(removed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes_are_understood() {
        assert_eq!(parse_size("5000"), Ok(5000));
        assert_eq!(parse_size("2k"), Ok(2048));
        assert_eq!(parse_size("100G"), Ok(100 << 30));
        for wrong in ["", "G", "5X", "-1G", "1.5G", "99999999T"] {
            assert!(parse_size(wrong).is_err(), "{wrong}");
        }
    }

    #[test]
    fn cleaning_pauses_only_if_it_was_in_vain() {
        let [short, long] = [3, 3000].map(Duration::from_millis);
        assert_eq!(pause(19, 19, long), None);
        assert_eq!(pause(19, 20, long), None);
        assert_eq!(pause(19, 18, short), Some(Duration::from_millis(300)));
        assert_eq!(pause(19, 0, long), Some(PAUSE));
    }

    #[test]
    fn removed_files_count_as_free_space_at_once() {
        let cache = Cache::new(Policy { max_size: 1000, keep_free: 100 });
        cache.added(900);
        cache.removed(300);
        cache.moved_away(50);
        assert_eq!(cache.size.load(Ordering::Relaxed), 550);
        assert_eq!(cache.soon_free(), 300);
    }

    #[test]
    fn both_limits_count() {
        let cache = Cache::new(Policy { max_size: 1000, keep_free: 100 });
        assert_eq!(cache.excess(1000, 100), 0);
        assert_eq!(cache.excess(1001, 100), 101);
        assert_eq!(cache.excess(0, 99), 11);
        assert_eq!(cache.excess(1100, 0), 200);
    }
}

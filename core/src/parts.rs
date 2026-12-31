//! Content in parts that can be checked one by one.
//!
//! BLAKE3 is a tree: the hashes of all parts are joined in pairs until one is
//! left, which is the checksum of the content. A part is proven by the hashes
//! that it gets joined with on the way up.

use crate::protocol::Content;
use blake3::Hasher;
use blake3::hazmat::{HasherExt, Mode, merge_subtrees_non_root, merge_subtrees_root};
use std::collections::BTreeSet;

pub const PART: u64 = 256 * 1024;

pub type Hash = [u8; 32];

pub fn count(size: u64) -> u64 {
    size.div_ceil(PART).max(1)
}

pub fn part_len(size: u64, part: u64) -> u64 {
    size.saturating_sub(part * PART).min(PART)
}

/// Collects the parts of a content in order.
#[derive(Default)]
pub struct TreeBuilder {
    leaves: Vec<Hash>,
    /// Used if there is only one part, which has no tree.
    first: Option<Hash>,
    size: u64,
}

impl TreeBuilder {
    /// Every part except the last must have the full length.
    pub fn add(&mut self, part: &[u8]) {
        self.first.get_or_insert_with(|| *blake3::hash(part).as_bytes());
        self.leaves.push(leaf(self.leaves.len() as u64, part));
        self.size += part.len() as u64;
    }

    /// All hashes below the checksum, level by level from the parts upwards.
    /// A hash without a partner moves up unchanged.
    pub fn finish(self) -> (Content, Vec<Hash>) {
        if self.leaves.len() < 2 {
            let hash = self.first.unwrap_or_else(|| *blake3::hash(&[]).as_bytes());
            return (Content { hash, size: self.size }, Vec::new());
        }
        let mut tree = Vec::with_capacity(self.leaves.len() * 2);
        let mut level = self.leaves;
        loop {
            tree.extend_from_slice(&level);
            if let [left, right] = level.as_slice() {
                let hash = join_last(left, right);
                return (Content { hash, size: self.size }, tree);
            }
            level = level
                .chunks(2)
                .filter_map(|pair| match pair {
                    [left, right] => Some(join(left, right)),
                    alone => alone.first().copied(),
                })
                .collect();
        }
    }
}

/// The checksum of a file that keeps changing. Only parts that were written
/// since the last time are read again.
#[derive(Debug, Clone)]
pub struct Changing {
    size: u64,
    /// `None` if it has to be read.
    leaves: Vec<Option<Hash>>,
}

impl Changing {
    /// A file of which nothing is known yet.
    pub fn new(size: u64) -> Self {
        Self { size, leaves: vec![None; count(size) as usize] }
    }

    /// Something was written here, perhaps beyond the end.
    pub fn wrote(&mut self, offset: u64, len: u64) {
        if len == 0 {
            return;
        }
        let end = offset + len;
        if end > self.size {
            self.resize(end);
        }
        self.forget(offset, end);
    }

    /// The file was cut or got longer.
    pub fn resize(&mut self, size: u64) {
        let old = std::mem::replace(&mut self.size, size);
        self.leaves.resize(count(size) as usize, None);
        // The part in which the shorter one ends has another length now.
        self.forget(old.min(size), old.min(size) + 1);
    }

    fn forget(&mut self, from: u64, end: u64) {
        let (first, behind) = ((from / PART) as usize, end.div_ceil(PART) as usize);
        self.leaves.iter_mut().take(behind).skip(first).for_each(|leaf| *leaf = None);
    }

    /// `read` gets an offset and a length.
    pub fn content<E>(&mut self, mut read: impl FnMut(u64, u64) -> Result<Vec<u8>, E>) -> Result<Content, E> {
        if self.leaves.len() == 1 {
            return Ok(Content::of(&read(0, self.size)?)); // There is no tree.
        }
        let mut leaves = Vec::with_capacity(self.leaves.len());
        for (part, known) in (0..).zip(&mut self.leaves) {
            let hash = match known {
                Some(hash) => *hash,
                None => leaf(part, &read(part * PART, part_len(self.size, part))?),
            };
            *known = Some(hash);
            leaves.push(hash);
        }
        Ok(TreeBuilder { leaves, first: None, size: self.size }.finish().0)
    }
}

/// The hash of one part in the tree. Equal ones at the same place mean equal
/// bytes, also in different contents.
pub fn leaf(part: u64, bytes: &[u8]) -> Hash {
    if bytes.is_empty() {
        return Hash::default(); // Only empty content has an empty part.
    }
    Hasher::new().set_input_offset(part * PART).update(bytes).finalize_non_root()
}

fn join(left: &Hash, right: &Hash) -> Hash {
    merge_subtrees_non_root(left, right, Mode::Hash)
}

fn join_last(left: &Hash, right: &Hash) -> Hash {
    *merge_subtrees_root(left, right, Mode::Hash).as_bytes()
}

/// Positions in the tree of the hashes that prove a part.
pub fn proof(part: u64, size: u64) -> Vec<u64> {
    let (mut at, mut level, mut start) = (part, count(size), 0);
    let mut found = Vec::new();
    while level > 1 {
        if at ^ 1 < level {
            found.push(start + (at ^ 1));
        }
        start += level;
        level = level.div_ceil(2);
        at /= 2;
    }
    found
}

/// Whether these bytes are this part of the content.
pub fn is_part(content: Content, part: u64, bytes: &[u8], proof: &[Hash]) -> bool {
    let mut level = count(content.size);
    if part >= level || bytes.len() as u64 != part_len(content.size, part) {
        return false;
    }
    if level == 1 {
        return Content::of(bytes) == content;
    }
    let (mut at, mut hash, mut proof) = (part, leaf(part, bytes), proof.iter());
    loop {
        if at ^ 1 < level {
            let Some(other) = proof.next() else { return false };
            let (left, right) = if at & 1 == 0 { (&hash, other) } else { (other, &hash) };
            if level == 2 {
                return join_last(left, right) == content.hash;
            }
            hash = join(left, right);
        }
        level = level.div_ceil(2);
        at /= 2;
    }
}

fn has(bits: &[u8], part: u64) -> bool {
    bits.get((part / 8) as usize).is_some_and(|b| b & (1 << (part % 8)) != 0)
}

/// Which parts of a content have arrived.
#[derive(Debug, Clone)]
pub struct Parts {
    count: u64,
    missing: u64,
    bits: Vec<u8>,
    unsaved: bool,
    /// Added since the last sync.
    unsynced: BTreeSet<u64>,
    /// What a crash may bring back. More than one set after a failed save.
    remembered: Vec<Vec<u8>>,
}

impl Parts {
    /// `known` is what was saved before, if anything.
    pub fn new(size: u64, known: Option<Vec<u8>>) -> Self {
        let count = count(size);
        let len = count.div_ceil(8) as usize;
        let bits = known.filter(|k| k.len() == len).unwrap_or_else(|| vec![0; len]);
        let remembered = vec![bits.clone()];
        let mut parts = Self { count, missing: 0, bits, unsaved: false, unsynced: BTreeSet::new(), remembered };
        parts.missing = (0..count).filter(|p| !parts.has(*p)).count() as u64;
        parts
    }

    pub fn count(&self) -> u64 {
        self.count
    }

    pub fn has(&self, part: u64) -> bool {
        has(&self.bits, part)
    }

    fn flip(&mut self, part: u64) {
        let bits = self.bits.get_mut((part / 8) as usize).expect("checked by the callers");
        *bits ^= 1 << (part % 8);
        self.unsaved = true;
    }

    pub fn is_complete(&self) -> bool {
        self.missing == 0
    }

    /// The part will be removed. Until that is saved, its data must stay.
    pub fn remove(&mut self, part: u64) {
        if self.has(part) {
            self.flip(part);
            self.missing += 1;
            self.unsynced.remove(&part);
        }
    }

    /// The part was checked and written.
    pub fn add(&mut self, part: u64) {
        if part < self.count && !self.has(part) {
            self.flip(part);
            self.missing -= 1;
            self.unsynced.insert(part);
        }
    }

    pub fn is_unsaved(&self) -> bool {
        self.unsaved
    }

    /// What to pass to [`save`], if there is anything new.
    pub fn begin_save(&mut self) -> Option<Vec<u8>> {
        std::mem::take(&mut self.unsaved).then(|| {
            self.remembered.push(self.bits.clone());
            self.bits.clone()
        })
    }

    /// Nothing older can come back any more.
    pub fn saved(&mut self, known: Vec<u8>) {
        self.remembered = vec![known];
    }

    /// What to save before the space of a missing part may be freed, if a crash
    /// could bring back that it is there. Doesn't need a sync before.
    pub fn begin_forget(&mut self, part: u64) -> Option<Vec<u8>> {
        if !self.remembered.iter().any(|bits| has(bits, part)) {
            return None;
        }
        let mut synced = self.bits.clone();
        for part in &self.unsynced {
            let bits = synced.get_mut((part / 8) as usize).expect("only parts that exist are added");
            *bits &= !(1 << (part % 8));
        }
        self.remembered.push(synced.clone());
        Some(synced)
    }

    pub fn save_failed(&mut self) {
        self.unsaved = true;
    }

    /// What the next sync covers.
    pub fn unsynced(&self) -> Vec<u64> {
        self.unsynced.iter().copied().collect()
    }

    pub fn synced(&mut self, parts: &[u64]) {
        parts.iter().for_each(|p| {
            self.unsynced.remove(p);
        });
    }

    /// A failed write is reported only once and for the whole file. Since nobody
    /// knows which part it was, all that weren't synced count as missing.
    /// Returns them; their space must be freed before they are written again.
    pub fn sync_failed(&mut self) -> Vec<u64> {
        let lost = self.unsynced();
        lost.iter().for_each(|part| self.remove(*part));
        lost
    }
}

/// Where the parts of one content are collected.
pub trait PartsDisk {
    type Error;

    /// Everything written so far survives a power cut from now on.
    fn sync_parts(&self) -> Result<(), Self::Error>;
    /// Replaces what is known about the parts, completely or not at all.
    fn save_known(&self, known: &[u8]) -> Result<(), Self::Error>;
    /// Frees the space of these parts, which then contain anything.
    fn free(&self, parts: &[u64]) -> Result<(), Self::Error>;
}

/// Remembers parts for the next start. More parts may arrive meanwhile.
pub fn save<D: PartsDisk>(disk: &D, known: &[u8]) -> Result<(), D::Error> {
    // In this order: a part that is known but damaged would never be noticed.
    disk.sync_parts()?;
    disk.save_known(known)
}

/// Frees the space of parts that `known` doesn't contain any more.
pub fn save_and_free<D: PartsDisk>(disk: &D, known: &[u8], parts: &[u64]) -> Result<(), D::Error> {
    save(disk, known)?;
    disk.free(parts)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bytes(size: u64) -> Vec<u8> {
        (0..size).map(|i| ((i * i) >> 7) as u8).collect()
    }

    #[test]
    fn every_part_is_proven_and_nothing_else() {
        for size in [0, 1, PART - 1, PART, PART + 1, 2 * PART, 3 * PART, 5 * PART + 7, 8 * PART, 13 * PART - 1] {
            let all = bytes(size);
            let mut builder = TreeBuilder::default();
            all.chunks(PART as usize).for_each(|p| builder.add(p));
            let (content, tree) = builder.finish();
            assert_eq!(content, Content::of(&all), "size {size}");
            for part in 0..count(size) {
                let start = (part * PART) as usize;
                let mut own = all[start..start + part_len(size, part) as usize].to_vec();
                let hashes: Vec<Hash> = proof(part, size).iter().map(|p| tree[*p as usize]).collect();
                assert!(is_part(content, part, &own, &hashes), "size {size}, part {part}");
                assert!(!is_part(content, part + 1, &own, &hashes));
                for i in 0..hashes.len() {
                    let mut wrong = hashes.clone();
                    wrong[i][0] ^= 1;
                    assert!(!is_part(content, part, &own, &wrong));
                    assert!(!is_part(content, part, &own, &hashes[..i]));
                }
                if let Some(last) = own.last_mut() {
                    *last ^= 1;
                    assert!(!is_part(content, part, &own, &hashes));
                    own.pop();
                    assert!(!is_part(content, part, &own, &hashes));
                }
            }
        }
    }

    /// Compares with reading everything, and counts what is read.
    #[test]
    fn checksums_follow_changes() {
        let mut file = Vec::new();
        let mut sums = Changing::new(0);
        let check = |file: &[u8], sums: &mut Changing, most: usize, what: &str| {
            let mut parts = 0;
            let content = sums.content(|at, len| {
                parts += 1;
                Ok::<_, ()>(file[at as usize..(at + len) as usize].to_vec())
            });
            assert_eq!(content, Ok(Content::of(file)), "{what}");
            assert!(parts <= most, "{what}: read {parts} parts");
        };
        check(&file, &mut sums, 1, "empty");
        let mut random = 1_u64;
        let mut below = |limit: u64| {
            random = random.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
            (random >> 33) % limit
        };
        for round in 0..400 {
            let before = file.len() as u64;
            // Often exactly at the border of a part.
            let mut place = || (below(7) * PART + [0, 0, 1, PART - 1, below(PART)][below(5) as usize]) as usize;
            let (at, other) = (place(), place());
            let what = format!("round {round}: {before} bytes, {at}, {other}");
            let touched = if round % 3 == 0 {
                file.resize(at, 0);
                sums.resize(at as u64);
                (before.max(at as u64) - before.min(at as u64)) / PART + 2
            } else {
                let len = other % (2 * PART as usize);
                if len > 0 && file.len() < at + len {
                    file.resize(at + len, 0);
                }
                if len > 0 {
                    file[at..at + len].fill(round as u8 + 1);
                }
                sums.wrote(at as u64, len as u64);
                (at as u64).saturating_sub(before) / PART + len as u64 / PART + 3
            };
            check(&file, &mut sums, touched as usize, &what);
        }
        file = bytes(9 * PART + 5);
        sums = Changing::new(9 * PART + 5);
        check(&file, &mut sums, 10, "a new file");
        check(&file, &mut sums, 0, "nothing has changed");
        file[3 * PART as usize] ^= 1;
        sums.wrote(3 * PART, 1);
        check(&file, &mut sums, 1, "one byte");
    }

    #[test]
    fn only_news_are_saved() {
        let mut parts = Parts::new(3 * PART, None);
        assert_eq!(parts.begin_save(), None);
        parts.add(1);
        let known = parts.begin_save().unwrap();
        parts.saved(known);
        assert_eq!(parts.begin_save(), None, "nothing has changed");
        parts.save_failed();
        assert!(parts.begin_save().is_some(), "a failure was forgotten");
    }
}

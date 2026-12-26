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

fn leaf(part: u64, bytes: &[u8]) -> Hash {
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

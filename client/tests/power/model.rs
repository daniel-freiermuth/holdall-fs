//! What a folder must contain, also after a power cut.

use super::disk::{BLOCK, MARK};
use fileserver_simulator::Rng;
use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::fs::{self, File};
use std::io::{self, Write};
use std::ops::Deref;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

#[derive(Clone, Default, PartialEq)]
pub(crate) struct Bytes(Arc<Vec<u8>>);

impl Deref for Bytes {
    type Target = [u8];

    fn deref(&self) -> &[u8] {
        &self.0
    }
}

impl From<Vec<u8>> for Bytes {
    fn from(bytes: Vec<u8>) -> Self {
        Self(bytes.into())
    }
}

impl fmt::Debug for Bytes {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} bytes", self.len())
    }
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Item {
    Folder,
    File { bytes: Bytes, executable: bool },
}

pub(crate) type Tree = BTreeMap<PathBuf, Item>;

pub(crate) fn read_tree(root: &Path) -> io::Result<Tree> {
    fn walk(root: &Path, folder: &Path, tree: &mut Tree) -> io::Result<()> {
        for entry in fs::read_dir(folder)? {
            let path = entry?.path();
            let meta = fs::metadata(&path)?;
            let item = if meta.is_dir() {
                walk(root, &path, tree)?;
                Item::Folder
            } else {
                Item::File { bytes: fs::read(&path)?.into(), executable: meta.permissions().mode() & 0o100 != 0 }
            };
            tree.insert(path.strip_prefix(root).unwrap().into(), item);
        }
        Ok(())
    }
    let mut tree = Tree::new();
    walk(root, root, &mut tree)?;
    Ok(tree)
}

pub(crate) fn differences(found: &Tree, expected: &Tree) -> String {
    let mut out = Vec::new();
    for path in expected.keys().chain(found.keys()) {
        let what = match (found.get(path), expected.get(path)) {
            (a, b) if a == b => continue,
            (None, _) => "missing".to_owned(),
            (_, None) => "too much".to_owned(),
            (Some(Item::File { bytes: a, .. }), Some(Item::File { bytes: b, .. })) => {
                let first = a.iter().zip(b.iter()).position(|(a, b)| a != b);
                let zeros = first.is_some_and(|n| a[n] == 0);
                format!("{} instead of {} bytes, different at {first:?}, zeros: {zeros}", a.len(), b.len())
            }
            _ => "of another kind".to_owned(),
        };
        out.push(format!("{}: {what}", path.display()));
    }
    out.sort();
    out.dedup();
    out.join(", ")
}

/// One step after which a cut may happen. Each is atomic.
#[derive(Debug, Clone)]
pub(crate) enum Op {
    Create(PathBuf),
    Save(PathBuf, Bytes),
    Append(PathBuf, Bytes),
    Rename(PathBuf, PathBuf),
    Remove(PathBuf),
    MakeFolder(PathBuf),
    RemoveFolder(PathBuf),
    SetExecutable(PathBuf, bool),
    /// Everything so far must survive from now on.
    Sync(PathBuf),
}

/// Different every time, with the mark at the start of every block.
pub(crate) fn contents(rng: &mut Rng, size: usize) -> Bytes {
    if size == 10 && rng.percent(50) {
        // The others all have the same content, which is a case of its own.
        return rng.next_u64().to_le_bytes().repeat(2)[..size].to_vec().into();
    }
    let mut bytes = Vec::with_capacity(size + BLOCK);
    while bytes.len() < size {
        if bytes.len().is_multiple_of(BLOCK) {
            bytes.extend_from_slice(MARK);
            bytes.resize(bytes.len().next_multiple_of(8), b' ');
        }
        bytes.extend_from_slice(&(rng.next_u64() | 0x0101_0101_0101_0101).to_le_bytes());
    }
    bytes.truncate(size);
    bytes.into()
}

impl Op {
    pub(crate) fn run(&self, root: &Path) -> io::Result<()> {
        match self {
            Op::Create(p) => File::create_new(root.join(p)).map(drop),
            Op::Save(p, bytes) => {
                let mut file = File::options().write(true).truncate(true).open(root.join(p))?;
                file.write_all(bytes)
            }
            Op::Append(p, bytes) => {
                let mut file = File::options().append(true).open(root.join(p))?;
                file.write_all(bytes)
            }
            Op::Rename(a, b) => fs::rename(root.join(a), root.join(b)),
            Op::Remove(p) => fs::remove_file(root.join(p)),
            Op::MakeFolder(p) => fs::create_dir(root.join(p)),
            Op::RemoveFolder(p) => fs::remove_dir(root.join(p)),
            Op::SetExecutable(p, on) => {
                fs::set_permissions(root.join(p), fs::Permissions::from_mode(if *on { 0o755 } else { 0o644 }))
            }
            Op::Sync(p) => File::open(root.join(p))?.sync_all(),
        }
    }
}

#[derive(Clone)]
struct Known {
    /// Stays the same when the file moves.
    id: u64,
    item: Item,
}

/// Every state since the last sync that a cut may bring back.
pub(crate) struct Model {
    /// The first one is durable.
    states: Vec<BTreeMap<PathBuf, Known>>,
    /// All contents of each file, with the state they came with.
    versions: HashMap<u64, Vec<(usize, Bytes)>>,
    last_id: u64,
    /// The disk refuses writes. A save may be undone before a later step, which
    /// then builds on the older version.
    pub(crate) failing: bool,
}

impl Model {
    pub(crate) fn new() -> Self {
        Self { states: vec![BTreeMap::new()], versions: HashMap::new(), last_id: 0, failing: false }
    }

    fn now(&self) -> &BTreeMap<PathBuf, Known> {
        self.states.last().unwrap()
    }

    pub(crate) fn tree(&self) -> Tree {
        self.now().iter().map(|(p, k)| (p.clone(), k.item.clone())).collect()
    }

    fn pick(&self, rng: &mut Rng, folder: bool) -> Option<PathBuf> {
        let fits: Vec<_> = self.now().iter().filter(|(_, k)| (k.item == Item::Folder) == folder).collect();
        rng.pick(&fits).map(|(p, _)| (*p).clone())
    }

    fn free_name(&self, rng: &mut Rng) -> Option<PathBuf> {
        let folder = if rng.percent(40) { PathBuf::new() } else { self.pick(rng, true).unwrap_or_default() };
        let path = folder.join(["a", "b", "c.txt", "d.txt", "ü", "f", "g"][rng.below(7)]);
        (!self.now().contains_key(&path) && path.components().count() < 5).then_some(path)
    }

    /// Something that must work now.
    pub(crate) fn random_op(&self, rng: &mut Rng) -> Op {
        loop {
            let size = [0, 10, 5_000, 100_000, 700_000][rng.below(5)];
            let op = match rng.below(20) {
                0..4 => self.free_name(rng).map(Op::Create),
                4..9 => self.pick(rng, false).map(|p| Op::Save(p, contents(rng, size))),
                9 => self.pick(rng, false).map(|p| Op::Append(p, contents(rng, 5_000))),
                10 | 11 => self.pick(rng, false).zip(self.free_name(rng)).map(|(a, b)| Op::Rename(a, b)),
                12 => self.pick(rng, false).zip(self.pick(rng, false)).map(|(a, b)| Op::Rename(a, b)),
                13 => self.pick(rng, true).zip(self.free_name(rng)).map(|(a, b)| Op::Rename(a, b)),
                14 => self.pick(rng, false).map(Op::Remove),
                15 => self.free_name(rng).map(Op::MakeFolder),
                16 => self.pick(rng, true).map(Op::RemoveFolder),
                17 => self.pick(rng, false).map(|p| Op::SetExecutable(p, rng.percent(50))),
                _ => {
                    let folder = rng.percent(20);
                    Some(Op::Sync(self.pick(rng, folder).unwrap_or_default()))
                }
            };
            let inside = |folder: &PathBuf| self.now().keys().any(|p| p != folder && p.starts_with(folder));
            match op {
                Some(Op::Rename(a, b)) if b.starts_with(&a) => {}
                Some(Op::RemoveFolder(p)) if inside(&p) => {}
                Some(op) => return op,
                None => {}
            }
        }
    }

    /// Call before running it, since a cut may come at any time.
    pub(crate) fn expect(&mut self, op: &Op) {
        let at = self.states.len();
        let mut next = self.now().clone();
        let set = |versions: &mut HashMap<u64, Vec<(usize, Bytes)>>, known: &mut Known, new: Bytes| {
            versions.entry(known.id).or_default().push((at, new.clone()));
            if let Item::File { bytes, .. } = &mut known.item {
                *bytes = new;
            }
        };
        match op {
            Op::Create(p) | Op::MakeFolder(p) => {
                self.last_id += 1;
                let folder = matches!(op, Op::MakeFolder(_));
                let item =
                    if folder { Item::Folder } else { Item::File { bytes: Bytes::default(), executable: false } };
                let mut known = Known { id: self.last_id, item };
                if !folder {
                    set(&mut self.versions, &mut known, Bytes::default());
                }
                next.insert(p.clone(), known);
            }
            Op::Save(p, bytes) => set(&mut self.versions, next.get_mut(p).unwrap(), bytes.clone()),
            Op::Append(p, more) => {
                let known = next.get_mut(p).unwrap();
                let Item::File { bytes, .. } = &known.item else { unreachable!() };
                let older = if self.failing { self.versions[&known.id].clone() } else { Vec::new() };
                for (_, bytes) in older {
                    set(&mut self.versions, &mut known.clone(), [&*bytes, more].concat().into());
                }
                let bytes = [&**bytes, more].concat();
                set(&mut self.versions, known, bytes.into());
            }
            Op::Rename(a, b) => {
                let moved: Vec<_> = next.keys().filter(|p| p.starts_with(a)).cloned().collect();
                for from in moved {
                    let mut known = next.remove(&from).unwrap();
                    let to = if from == *a { b.clone() } else { b.join(from.strip_prefix(a).unwrap()) };
                    // The replaced file goes on with the content of the other.
                    if let (Some(old), Item::File { bytes, .. }) = (next.get(&to), &known.item) {
                        let bytes = bytes.clone();
                        let older = self.versions[&known.id].clone();
                        known.id = old.id;
                        self.versions.get_mut(&known.id).unwrap().extend(older);
                        set(&mut self.versions, &mut known, bytes);
                    }
                    next.insert(to, known);
                }
            }
            Op::Remove(p) | Op::RemoveFolder(p) => {
                next.remove(p);
            }
            Op::SetExecutable(p, on) => {
                if let Item::File { executable, .. } = &mut next.get_mut(p).unwrap().item {
                    *executable = *on;
                }
            }
            Op::Sync(_) => {}
        }
        self.states.push(next);
    }

    /// Whether a cut may have left this, if it happened in this state. The
    /// newest contents may be missing, but never damaged or older than synced.
    fn fits(&self, at: usize, found: &Tree) -> bool {
        let state = &self.states[at];
        // Lost together with a content that came at the same time.
        let was = |id: u64, on: bool| {
            let same = |k: &Known| k.id == id && matches!(k.item, Item::File { executable, .. } if executable == on);
            self.states[..=at].iter().any(|s| s.values().any(same))
        };
        let known = |path: &PathBuf, item: &Item| match (state.get(path).map(|k| (k.id, &k.item)), item) {
            (Some((_, Item::Folder)), Item::Folder) => true,
            (Some((id, Item::File { executable: a, .. })), Item::File { bytes, executable: b }) => {
                (a == b || was(id, *b)) && self.versions[&id].iter().any(|(n, v)| *n <= at && v == bytes)
            }
            _ => false,
        };
        let may_miss = |k: &Known| k.item != Item::Folder && self.versions[&k.id][0].0 > 0;
        found.iter().all(|(p, i)| known(p, i)) && state.iter().all(|(p, k)| found.contains_key(p) || may_miss(k))
    }

    /// Goes on from what a cut or a failure has left.
    pub(crate) fn accept(&mut self, found: &Tree) -> Result<usize, String> {
        let Some(at) = (0..self.states.len()).rev().find(|at| self.fits(*at, found)) else {
            let durable: Tree = self.states[0].iter().map(|(p, k)| (p.clone(), k.item.clone())).collect();
            return Err(format!(
                "none of {} states fits. Compared to the synced one: {}. Compared to the last one: {}",
                self.states.len(),
                differences(found, &durable),
                differences(found, &self.tree())
            ));
        };
        let lost = self.states.len() - 1 - at;
        let mut state = self.states.swap_remove(at);
        state.retain(|p, _| found.contains_key(p));
        for (path, known) in &mut state {
            known.item = found[path].clone();
        }
        self.states = vec![state];
        self.failing = false;
        self.synced();
        Ok(lost)
    }

    /// The last state can't be lost any more.
    pub(crate) fn synced(&mut self) {
        self.states.drain(..self.states.len() - 1);
        self.versions.clear();
        for known in self.states[0].values() {
            if let Item::File { bytes, .. } = &known.item {
                self.versions.insert(known.id, vec![(0, bytes.clone())]);
            }
        }
    }
}

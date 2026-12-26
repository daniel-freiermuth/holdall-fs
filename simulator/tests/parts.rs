//! Partly downloaded content through crashes and power cuts.

use fileserver_core::parts::{Parts, PartsDisk, save, save_and_free};
use fileserver_simulator::Rng;
use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet};

const COUNT: u64 = 20;
const SIZE: u64 = COUNT * fileserver_core::parts::PART;

#[derive(Clone, Copy, PartialEq)]
enum Error {
    Crash,
    /// Reported once; afterwards syncing succeeds without writing.
    Failed,
}

#[derive(Clone, Copy, PartialEq)]
enum Written {
    Waiting,
    Synced,
    /// Only in memory, and it stays that way.
    Lost,
}

#[derive(Default)]
struct Disk {
    written: RefCell<BTreeMap<u64, Written>>,
    fail_next_sync: Cell<bool>,
    known: RefCell<Option<Vec<u8>>>,
    /// Steps until the next crash.
    steps: Cell<Option<usize>>,
}

impl Disk {
    fn step(&self) -> Result<(), Error> {
        match self.steps.get() {
            Some(0) => Err(Error::Crash),
            steps => {
                self.steps.set(steps.map(|n| n - 1));
                Ok(())
            }
        }
    }

    fn write(&self, part: u64) -> Result<(), Error> {
        self.step()?;
        // Writing to the same place again doesn't help on every file system.
        let mut written = self.written.borrow_mut();
        written.entry(part).or_insert(Written::Waiting);
        Ok(())
    }
}

impl PartsDisk for Disk {
    type Error = Error;

    fn sync_parts(&self) -> Result<(), Error> {
        self.step()?;
        let failed = self.fail_next_sync.take();
        let to = if failed { Written::Lost } else { Written::Synced };
        self.written.borrow_mut().values_mut().filter(|w| **w == Written::Waiting).for_each(|w| *w = to);
        if failed { Err(Error::Failed) } else { Ok(()) }
    }

    fn save_known(&self, known: &[u8]) -> Result<(), Error> {
        self.step()?;
        *self.known.borrow_mut() = Some(known.to_vec());
        Ok(())
    }

    fn free(&self, parts: &[u64]) -> Result<(), Error> {
        for part in parts {
            self.step()?;
            self.written.borrow_mut().remove(part);
        }
        Ok(())
    }
}

fn random_part(rng: &mut Rng) -> u64 {
    rng.below(COUNT as usize) as u64
}

/// The parts that this start of the client works with.
struct Run<'a> {
    disk: &'a Disk,
    parts: Parts,
    spoiled: BTreeSet<u64>,
}

impl Run<'_> {
    fn fetch(&mut self, part: u64) -> Result<(), Error> {
        if self.parts.has(part) {
            return Ok(());
        }
        if self.spoiled.contains(&part) {
            if let Some(known) = self.parts.begin_forget(part) {
                self.disk.save_known(&known)?;
                self.parts.saved(known);
            }
            self.disk.free(&[part])?;
            self.spoiled.remove(&part);
        }
        self.disk.write(part)?;
        self.parts.add(part);
        Ok(())
    }

    /// Returns whether it has worked.
    fn finish(&mut self, known: Vec<u8>, covered: &[u64], result: Result<(), Error>) -> Result<bool, Error> {
        match result {
            Ok(()) => {
                self.parts.synced(covered);
                self.parts.saved(known);
            }
            Err(Error::Crash) => return Err(Error::Crash),
            Err(Error::Failed) => {
                self.parts.save_failed();
                self.spoiled.extend(self.parts.sync_failed());
            }
        }
        Ok(result.is_ok())
    }

    fn work(&mut self, durable: &mut BTreeSet<u64>, rng: &mut Rng) -> Result<(), Error> {
        for _ in 0..rng.below(30) {
            self.fetch(random_part(rng))?;
            self.disk.fail_next_sync.set(rng.percent(20));
            if rng.percent(10) {
                let unwanted: Vec<u64> = (0..COUNT).filter(|p| self.parts.has(*p) && rng.percent(40)).collect();
                for part in &unwanted {
                    self.parts.remove(*part);
                    durable.remove(part);
                }
                if let Some(known) = self.parts.begin_save() {
                    let covered = self.parts.unsynced();
                    let result = save_and_free(self.disk, &known, &unwanted);
                    if !self.finish(known, &covered, result)? {
                        self.spoiled.extend(&unwanted);
                    }
                }
            }
            if rng.percent(30)
                && let Some(known) = self.parts.begin_save()
            {
                let saved: Vec<u64> = (0..COUNT).filter(|p| self.parts.has(*p)).collect();
                let covered = self.parts.unsynced();
                // Arrives while the parts are being saved. Spoiled ones have to
                // wait until that is done.
                let late = random_part(rng);
                if rng.percent(50) && !self.spoiled.contains(&late) {
                    self.fetch(late)?;
                }
                let result = save(self.disk, &known);
                if self.finish(known, &covered, result)? {
                    durable.extend(saved);
                }
            }
        }
        Ok(())
    }
}

#[test]
fn known_parts_are_never_damaged() {
    for seed in 0..20_000 {
        let mut rng = Rng::new(seed);
        let disk = Disk::default();
        let mut durable = BTreeSet::new();
        for _ in 0..6 {
            let parts = Parts::new(SIZE, disk.known.borrow().clone());
            for part in 0..COUNT {
                let intact = disk.written.borrow().contains_key(&part);
                assert!(!parts.has(part) || intact, "seed {seed}: part {part} is damaged");
                assert!(parts.has(part) || !durable.contains(&part), "seed {seed}: part {part} was forgotten");
            }
            assert_eq!(parts.is_complete(), (0..COUNT).all(|p| parts.has(p)));
            disk.steps.set(Some(rng.below(30)));
            let spoiled = (0..COUNT).filter(|p| !parts.has(*p)).collect();
            let _ = Run { disk: &disk, parts, spoiled }.work(&mut durable, &mut rng);
            disk.steps.set(None);
            disk.fail_next_sync.set(false);
            if rng.percent(60) {
                disk.written.borrow_mut().retain(|_, w| match w {
                    Written::Synced => true,
                    Written::Waiting => rng.percent(50),
                    Written::Lost => false,
                });
            }
        }
    }
}

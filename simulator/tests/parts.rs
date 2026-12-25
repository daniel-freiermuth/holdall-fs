//! Partly downloaded content through crashes and power cuts.

use fileserver_core::parts::{Parts, PartsDisk, save, save_and_free};
use fileserver_simulator::Rng;
use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet};

const COUNT: u64 = 20;
const SIZE: u64 = COUNT * fileserver_core::parts::PART;

struct Crash;

#[derive(Default)]
struct Disk {
    /// Parts written correctly, and whether they are synced.
    written: RefCell<BTreeMap<u64, bool>>,
    known: RefCell<Option<Vec<u8>>>,
    /// Steps until the next crash.
    steps: Cell<Option<usize>>,
}

impl Disk {
    fn step(&self) -> Result<(), Crash> {
        match self.steps.get() {
            Some(0) => Err(Crash),
            steps => {
                self.steps.set(steps.map(|n| n - 1));
                Ok(())
            }
        }
    }

    fn write(&self, part: u64) -> Result<(), Crash> {
        self.step()?;
        self.written.borrow_mut().insert(part, false);
        Ok(())
    }
}

impl PartsDisk for Disk {
    type Error = Crash;

    fn sync_parts(&self) -> Result<(), Crash> {
        self.step()?;
        self.written.borrow_mut().values_mut().for_each(|synced| *synced = true);
        Ok(())
    }

    fn save_known(&self, known: &[u8]) -> Result<(), Crash> {
        self.step()?;
        *self.known.borrow_mut() = Some(known.to_vec());
        Ok(())
    }

    fn free(&self, parts: &[u64]) -> Result<(), Crash> {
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

fn work(disk: &Disk, parts: &mut Parts, durable: &mut BTreeSet<u64>, rng: &mut Rng) -> Result<(), Crash> {
    for _ in 0..rng.below(30) {
        let part = random_part(rng);
        if !parts.has(part) {
            disk.write(part)?;
            parts.add(part);
        }
        if rng.percent(10) {
            let unwanted: Vec<u64> = (0..COUNT).filter(|p| parts.has(*p) && rng.percent(40)).collect();
            for part in &unwanted {
                parts.remove(*part);
                durable.remove(part);
            }
            if let Some(known) = parts.begin_save() {
                save_and_free(disk, &known, &unwanted)?;
            }
        }
        if rng.percent(30)
            && let Some(known) = parts.begin_save()
        {
            let saved: Vec<u64> = (0..COUNT).filter(|p| parts.has(*p)).collect();
            if rng.percent(50) {
                // Arrives while the parts are being saved.
                let late = random_part(rng);
                if !parts.has(late) {
                    disk.write(late)?;
                    parts.add(late);
                }
            }
            save(disk, &known)?;
            durable.extend(saved);
        }
    }
    Ok(())
}

#[test]
fn known_parts_are_never_damaged() {
    for seed in 0..20_000 {
        let mut rng = Rng::new(seed);
        let disk = Disk::default();
        let mut durable = BTreeSet::new();
        for _ in 0..6 {
            let mut parts = Parts::new(SIZE, disk.known.borrow().clone());
            for part in 0..COUNT {
                let intact = disk.written.borrow().contains_key(&part);
                assert!(!parts.has(part) || intact, "seed {seed}: part {part} is damaged");
                assert!(parts.has(part) || !durable.contains(&part), "seed {seed}: part {part} was forgotten");
            }
            assert_eq!(parts.is_complete(), (0..COUNT).all(|p| parts.has(p)));
            disk.steps.set(Some(rng.below(30)));
            let _ = work(&disk, &mut parts, &mut durable, &mut rng);
            disk.steps.set(None);
            if rng.percent(60) {
                disk.written.borrow_mut().retain(|_, synced| *synced || rng.percent(50));
            }
        }
    }
}

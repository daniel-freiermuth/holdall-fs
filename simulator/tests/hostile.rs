//! Others may send anything. `SEEDS=100000` runs more sequences, `SEED=42` repeats one.
//! How a fuzzer looks for more: `just fuzz`.

use holdall_simulator::{FOREIGN, Rng, for_each_seed, hostile_client, hostile_server};
use std::fs;
use std::path::Path;

#[test]
fn a_hostile_client_breaks_nothing() {
    for_each_seed("hostile client", 2_000, |seed, _| hostile_client(Rng::new(seed)), |()| ());
}

#[test]
fn a_hostile_server_takes_nothing_away() {
    for_each_seed("hostile server", 2_000, |seed, _| hostile_server(Rng::new(seed)), |()| ());
}

/// Each file in `fuzz/found` has once shown a mistake. For the two simulations they
/// only help until their steps change, so what they show needs an exact test as well.
#[test]
fn what_the_fuzzer_has_found_stays_fixed() {
    let found = Path::new(env!("CARGO_MANIFEST_DIR")).join("../fuzz/found");
    for (name, run) in FOREIGN {
        run(&[]);
        let Ok(files) = fs::read_dir(found.join(name)) else { continue };
        for file in files {
            let path = file.unwrap().path();
            println!("{}", path.display());
            run(&fs::read(path).unwrap());
        }
    }
}

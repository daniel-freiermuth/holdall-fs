//! `SEEDS=100000 cargo test` runs more sequences, `SEED=42` repeats one and
//! prints every step. How this works: "The simulator" in design.md.

use fileserver_simulator::{Config, Stats, for_each_seed, run};

fn check(name: &str, config: Config) {
    let mut total = Stats::default();
    if let Some(seeds) = for_each_seed(name, 1_000, |seed, log| run(seed, config, log), |stats| total += stats) {
        println!("{name}: {seeds} runs, {total:?}");
    }
}

#[test]
fn one_client_gets_exactly_what_the_user_did() {
    check("one client", Config { clients: 1, steps: 200, power_cuts: false, edits_only: false });
}

#[test]
fn one_client_with_power_cuts_keeps_everything_durable() {
    check("one client, power cuts", Config { clients: 1, steps: 200, power_cuts: true, edits_only: false });
}

#[test]
fn three_clients_lose_nothing() {
    check("three clients", Config { clients: 3, steps: 400, power_cuts: true, edits_only: false });
}

#[test]
fn simultaneous_edits_keep_both_versions() {
    check("simultaneous edits", Config { clients: 3, steps: 600, power_cuts: true, edits_only: true });
}

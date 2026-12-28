//! `SEEDS=100000 cargo test` runs more sequences, `SEED=42` repeats one and
//! prints every step. How this works: "The simulator" in design.md.

use fileserver_simulator::{Config, Stats, run};
use std::panic::catch_unwind;

fn number(name: &str) -> Option<u64> {
    std::env::var(name).ok().map(|v| v.parse().expect("a number"))
}

fn check(name: &str, config: Config) {
    if let Some(seed) = number("SEED") {
        run(seed, config, true);
        return;
    }
    let seeds = number("SEEDS").unwrap_or(1_000);
    let mut total = Stats::default();
    let mut failed = Vec::new();
    let from = number("FROM").unwrap_or(0);
    for seed in from..from + seeds {
        match catch_unwind(|| run(seed, config, false)) {
            Ok(stats) => total += stats,
            Err(_) => failed.push(seed),
        }
        if failed.len() >= 5 {
            break;
        }
    }
    assert!(failed.is_empty(), "{name}: failing seeds {failed:?}");
    println!("{name}: {seeds} runs, {total:?}");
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

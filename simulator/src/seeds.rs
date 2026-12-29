//! Runs a random test with many seeds and names those that fail.

use crate::rng::decisions;
use std::panic::{AssertUnwindSafe, catch_unwind, set_hook, take_hook};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

fn number(name: &str) -> Option<u64> {
    std::env::var(name).ok().map(|v| v.parse().expect("a number"))
}

/// How many random decisions a run made until it failed.
fn failure<T>(run: impl FnOnce() -> T) -> Result<T, u64> {
    let before = decisions();
    catch_unwind(AssertUnwindSafe(run)).map_err(|_| decisions() - before)
}

/// The shortest failures are the easiest to understand, so they come first.
fn report(name: &str, mut failed: Vec<(u64, u64)>) {
    failed.sort_unstable();
    let shortest: Vec<String> =
        failed.iter().take(5).map(|(length, seed)| format!("SEED={seed} ({length} random decisions)")).collect();
    assert!(failed.is_empty(), "{name}: {} failing seeds, shortest first: {}", failed.len(), shortest.join(", "));
}

/// Runs a test with `SEEDS` numbers, or `usual` many, starting at `FROM`. The
/// first five failures end it. `SEED` only repeats one, and tells `run` to
/// print what happens. With `SEARCH=1`, all processors try all numbers without
/// printing anything, to find the shortest failure.
///
/// Passes all results to `add`. Says how many there were, or `None` if this
/// wasn't a normal test.
pub fn for_each_seed<T>(
    name: &str,
    usual: u64,
    run: impl Fn(u64, bool) -> T + Sync,
    mut add: impl FnMut(T),
) -> Option<u64> {
    if let Some(seed) = number("SEED") {
        run(seed, true);
        return None;
    }
    let from = number("FROM").unwrap_or(0);
    let seeds = number("SEEDS").unwrap_or(usual);
    if number("SEARCH").is_some_and(|n| n > 0) {
        report(name, search(from..from + seeds, |seed| run(seed, false)));
        println!("{name}: none of {seeds} runs fails");
        return None;
    }
    let mut failed = Vec::new();
    for seed in from..from + seeds {
        match failure(|| run(seed, false)) {
            Ok(result) => add(result),
            Err(length) => failed.push((length, seed)),
        }
        if failed.len() == 5 {
            break;
        }
    }
    report(name, failed);
    Some(seeds)
}

fn search<T>(seeds: std::ops::Range<u64>, run: impl Fn(u64) -> T + Sync) -> Vec<(u64, u64)> {
    let next = AtomicU64::new(seeds.start);
    let failed = Mutex::new(Vec::new());
    let hook = take_hook();
    set_hook(Box::new(|_| ()));
    std::thread::scope(|scope| {
        for _ in 0..std::thread::available_parallelism().map_or(1, usize::from) {
            scope.spawn(|| {
                loop {
                    let seed = next.fetch_add(1, Ordering::Relaxed);
                    if seed >= seeds.end {
                        break;
                    }
                    if let Err(length) = failure(|| run(seed)) {
                        failed.lock().expect("nothing fails while it is locked").push((length, seed));
                    }
                }
            });
        }
    });
    set_hook(hook);
    failed.into_inner().expect("nothing fails while it is locked")
}

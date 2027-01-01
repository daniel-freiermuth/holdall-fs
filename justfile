# What to run and when: see "Quality" in design.md.

export TMPDIR := justfile_directory() / "target"

# Before every commit. Takes a few minutes at most.
check: format lint dependencies planted-fit test

format:
    cargo fmt --check
    cargo fmt --check --manifest-path fuzz/Cargo.toml

lint:
    cargo clippy --workspace --all-targets --quiet -- -D warnings

# Known security problems, licenses and sources of all dependencies.
dependencies:
    cargo deny --log-level error check

test:
    cargo nextest run --workspace

# Before every milestone and after changes to `core`: many random sequences.
simulate seeds="100000" real="50":
    SEEDS={{ seeds }} cargo nextest run --profile long -p holdall-simulator
    SEEDS={{ real }} cargo nextest run --profile long -p holdall-client behaves

# Looks for the shortest failing runs, which are the easiest to understand, on all
# processors. After a failure in the simulator, e.g. `just shortest several`.
shortest test seeds="100000":
    SEARCH=1 SEEDS={{ seeds }} cargo test --release -p holdall-simulator --no-fail-fast {{ test }} -- --nocapture

# Only the fuzzer needs it, not our programs.
nightly := "nightly-2026-11-30"

# Tries bytes that reach new code, on all processors: `message_to_server`,
# `answer_to_client`, `hostile_client` or `hostile_server`. Needs `cargo-fuzz`. What
# it finds is in `fuzz/artifacts`; copy it to `fuzz/found/<target>`, then
# `what_the_fuzzer_has_found_stays_fixed` repeats it.
fuzz target seconds="60":
    mkdir -p fuzz/corpus/{{ target }} fuzz/found/{{ target }}
    # Long inputs from the start: guidance alone takes very long to get beyond the
    # first few steps. Mistakes that it then found in seconds took minutes or longer.
    [ -n "$(ls fuzz/corpus/{{ target }})" ] || for i in $(seq 300); do \
        head --bytes=1500 /dev/urandom > fuzz/corpus/{{ target }}/$i; done
    # The target has to be named: otherwise it is the one `cargo-fuzz` was built for.
    cargo +{{ nightly }} fuzz run --sanitizer none --target {{ arch() }}-unknown-linux-gnu --target-dir target/fuzz {{ target }} \
        fuzz/corpus/{{ target }} fuzz/found/{{ target }} -- \
        -max_total_time={{ seconds }} -max_len=4096 -len_control=0 -timeout=10 -rss_limit_mb=2048 -fork={{ num_cpus() }}

# Finds tests that only fail sometimes, and shows whether one is reliable now,
# e.g. `just repeat 50 cache`. On GitHub: the workflow "Repeat".
repeat times="10" *filter:
    cargo nextest run --workspace --profile changes --run-ignored all --stress-count {{ times }} {{ filter }}

# The same while all processors are busy, for one test of the real programs, e.g.
# `just busy closed_files_belong_to_the_next_program`. Needs `jq`.
busy test copies="24" times="4":
    bash client/tests/busy.sh {{ test }} {{ copies }} {{ times }}

# Before every milestone and after changes to storage: real power cuts and
# failing disks in a virtual machine. Needs QEMU (package `qemu-system-x86`) or
# its path in the variable QEMU.
power seeds="20":
    SEEDS={{ seeds }} cargo nextest run --profile long --run-ignored only -p holdall-client --test power --no-capture

# Before every milestone and after changes to the connection: lost packets,
# interruptions and 1 MB/s. Takes about two minutes per seed.
road seeds="10":
    SEEDS={{ seeds }} cargo nextest run --profile long --run-ignored only -p holdall-client -E 'test(over_bad_connections)' --no-capture

# Before every milestone and after changes to the connection: behind a real
# reverse proxy. Needs Caddy or its path in the variable CADDY.
proxy:
    cargo nextest run --run-ignored only -p holdall-client -E 'test(proxy)'

# Whether they can still be put in. Takes a second.
planted-fit:
    python3 planted/run.py --fit

# Puts in known bugs one by one and checks that the tests notice them. Names
# select some, e.g. `just planted saving`. All of them take almost two hours and
# need QEMU and Caddy.
planted *names:
    python3 planted/run.py {{ names }}

# Changes the code in many small ways and shows which changes no test notices.
# Try those again with more seeds before writing a test for them. With the tests
# of all parts, on many machines: the workflow "Mutants" on GitHub.
mutants file seeds="500":
    SEEDS={{ seeds }} cargo mutants --file {{ file }} --jobs 4 --output target/mutants

# Which lines no test reaches. The tests kill programs on purpose, so these
# count while they run, not only at their end. Without incremental compiling, small
# functions become part of the programs that use them. The report then takes the
# number of any program, often one that never calls them.
coverage *options="--summary-only":
    CARGO_INCREMENTAL=1 LLVM_PROFILE_FILE_NAME='holdall-%c%8m.profraw' RUSTFLAGS='-C llvm-args=-runtime-counter-relocation' \
        cargo llvm-cov nextest --workspace {{ options }}

# What GitHub asks of every pull request: tests that reach all changed lines and
# notice small mistakes in them. Needs Caddy.
changes base="origin/master":
    python3 changes.py coverage {{ base }}
    python3 changes.py mutants {{ base }}

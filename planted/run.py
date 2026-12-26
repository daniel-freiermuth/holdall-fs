#!/usr/bin/env python3
"""Checks that the tests still notice bugs that are put in on purpose.

Each patch here is one bug. Its first line names the test that has to fail:
"Test: simulator" or another key of TESTS. Works on a copy of the project.
"""

import os
import re
import shutil
import signal
import subprocess
import sys
from pathlib import Path

NEXTEST = "cargo nextest run --cargo-quiet"
TESTS = {
    "simulator": f"SEEDS=5000 {NEXTEST} -p fileserver-simulator",
    "storage": f"{NEXTEST} -p fileserver-storage",
    "power": f"SYSTEM=ext4 SEEDS=10 {NEXTEST} --profile long --run-ignored only -p fileserver-client --test power",
}
HANGS = {"power": 1800}

here = Path(__file__).resolve().parent
project = here.parent
tree = project / "target/planted/tree"


def run(command):
    test = next((t for t, c in TESTS.items() if c == command), None)
    env = dict(os.environ, CARGO_TARGET_DIR=str(tree.parent / "build"), TMPDIR=str(tree.parent))
    process = subprocess.Popen(command, shell=True, cwd=tree, env=env, text=True, errors="replace",
                               stdout=subprocess.PIPE, stderr=subprocess.STDOUT, start_new_session=True)
    try:
        output, _ = process.communicate(timeout=HANGS.get(test, 300))
        return process.returncode, output
    except subprocess.TimeoutExpired:
        # Each test has its own process group, which only nextest can end.
        os.killpg(process.pid, signal.SIGTERM)
        try:
            process.communicate(timeout=30)
        except subprocess.TimeoutExpired:
            os.killpg(process.pid, signal.SIGKILL)
            process.communicate()
        return "hangs", ""


def copy():
    shutil.rmtree(tree, ignore_errors=True)
    listed = subprocess.run(["git", "ls-files", "-co", "--exclude-standard"], cwd=project, check=True,
                            capture_output=True, text=True).stdout
    for name in listed.splitlines():
        if (project / name).is_file():
            # New times, or cargo would keep what it built from the last bug.
            (tree / name).parent.mkdir(parents=True, exist_ok=True)
            shutil.copy(project / name, tree / name)


def main():
    wanted = sys.argv[1:]
    bugs = sorted(p for p in here.glob("*.patch") if not wanted or any(w in p.name for w in wanted))
    tests = {p: re.match(r"Test: (\w+)\n", p.read_text())[1] for p in bugs}
    copy()
    for test in sorted(set(tests.values())):
        code, output = run(TESTS[test])
        if code != 0:
            sys.exit(f"{output}\nThe {test} tests fail even without a bug")
    problems = 0
    for bug in bugs:
        patch = ["patch", "-p1", "--no-backup-if-mismatch", "-s", "-i", str(bug)]
        if subprocess.run([*patch, "--dry-run"], cwd=tree, capture_output=True).returncode != 0:
            result = "DOESN'T FIT ANY MORE"
        else:
            subprocess.run(patch, cwd=tree, check=True)
            code, output = run("cargo build --quiet --workspace --tests")
            if code != 0:
                result = "DOESN'T COMPILE"
            else:
                code, _ = run(TESTS[tests[bug]])
                result = "NOBODY NOTICES" if code == 0 else "noticed"
            subprocess.run([*patch, "-R"], cwd=tree, check=True)
        problems += result != "noticed"
        print(f"{result:<21} {bug.stem}", flush=True)
    sys.exit(1 if problems else 0)


main()

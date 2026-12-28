#!/usr/bin/env python3
"""Checks that the tests still notice bugs that are put in on purpose.

Each patch here is one bug. Its first line says which tests have to notice it:
a key of TESTS and, if only some of these matter, part of their names.
For example "Test: folder movies". Works on a copy of the project. With --fit,
it only checks that all patches can still be applied. With --part=2/8, it does
the second of eight parts.
"""

import os
import re
import shutil
import signal
import subprocess
import sys
from pathlib import Path

NEXTEST = "cargo nextest run --cargo-quiet --fail-fast"
TESTS = {
    "core": f"{NEXTEST} -p fileserver-core",
    "folder": f"{NEXTEST} -p fileserver-client",
    "power": f"SYSTEM=ext4 SEEDS=10 {NEXTEST} --profile long --run-ignored only -p fileserver-client --test power",
    "proxy": f"{NEXTEST} --run-ignored only -p fileserver-client --test folder",
    "server": f"{NEXTEST} -p fileserver-server",
    "simulator": f"SEEDS=5000 {NEXTEST} -p fileserver-simulator",
    "storage": f"{NEXTEST} -p fileserver-storage",
}
HANGS = {"power": 1800}

here = Path(__file__).resolve().parent
project = here.parent
tree = project / "target/planted/tree"


def run(command, limit=300):
    env = dict(os.environ, CARGO_TARGET_DIR=str(tree.parent / "build"), TMPDIR=str(tree.parent))
    process = subprocess.Popen(command, shell=True, cwd=tree, env=env, text=True, errors="replace",
                               stdout=subprocess.PIPE, stderr=subprocess.STDOUT, start_new_session=True)
    try:
        output, _ = process.communicate(timeout=limit)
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


def run_test(test):
    kind, _, only = test.partition(" ")
    return run(f"{TESTS[kind]} {only}", HANGS.get(kind, 300))


def copy():
    shutil.rmtree(tree, ignore_errors=True)
    listed = subprocess.run(["git", "ls-files", "-co", "--exclude-standard"], cwd=project, check=True,
                            capture_output=True, text=True).stdout
    for name in listed.splitlines():
        if (project / name).is_file():
            # New times, or cargo would keep what it built from the last bug.
            (tree / name).parent.mkdir(parents=True, exist_ok=True)
            shutil.copy(project / name, tree / name)


def patch(bug, *how):
    command = ["patch", "-p1", "--no-backup-if-mismatch", "-s", "-i", str(bug), *how]
    return subprocess.run(command, cwd=tree, capture_output=True).returncode == 0


def check_fit(bugs):
    copy()
    lost = [bug.stem for bug in bugs if not patch(bug, "--dry-run")]
    sys.exit("Don't fit any more: " + ", ".join(lost) if lost else 0)


def main():
    wanted = [w for w in sys.argv[1:] if not w.startswith("--")]
    bugs = sorted(p for p in here.glob("*.patch") if not wanted or any(w in p.name for w in wanted))
    tests = {p: re.match(r"Test: (.+)\n", p.read_text())[1] for p in bugs}
    if "--fit" in sys.argv:
        check_fit(bugs)
    for part, parts in re.findall(r"--part=(\d+)/(\d+)", " ".join(sys.argv)):
        # Those with the same tests stay together.
        bugs.sort(key=lambda bug: tests[bug])
        bugs = bugs[len(bugs) * (int(part) - 1) // int(parts):len(bugs) * int(part) // int(parts)]
        tests = {bug: tests[bug] for bug in bugs}
    copy()
    for test in sorted(set(tests.values())):
        code, output = run_test(test)
        if code != 0:
            sys.exit(f"{output}\nThe {test} tests fail even without a bug")
    problems = 0
    for bug in bugs:
        if not patch(bug, "--dry-run"):
            result, by = "DOESN'T FIT ANY MORE", ""
        else:
            patch(bug)
            code, output = run("cargo build --quiet --workspace --tests")
            if code != 0:
                result, by = "DOESN'T COMPILE", ""
            else:
                code, output = run_test(tests[bug])
                result = "NOBODY NOTICES" if code == 0 else "noticed"
                failed = re.findall(r"^ +(?:FAIL|SIG\w+|TIMEOUT) \[.*?\] .*? (\S+)$", output, re.M)
                by = "a hang" if code == "hangs" else ", ".join(sorted(set(failed))) or "?"
            assert patch(bug, "-R"), "the copy is damaged"
        problems += result != "noticed"
        by = f" by {by}" if result == "noticed" else ""
        print(f"{result:<21} {bug.stem}{by}", flush=True)
    sys.exit(1 if problems else 0)


main()

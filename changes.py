"""Checks that the tests notice what a change does: see "Quality" in design.md.

    changes.py coverage <base>          fails if no test reaches a changed line
    changes.py mutants <base> [<k>/<n>] fails if no test notices a small mistake
                                        in a changed line; <k> starts at 0
    changes.py file <glob> [<k>/<n>]    the same for all lines of these files,
                                        however old

Exceptions need a reason. For lines: a comment `Untested: <reason>` directly
before them. For mistakes: a commented entry in `.cargo/mutants.toml`.
"""

import re
import resource
import shutil
import subprocess
import sys
import time
from collections import defaultdict
from pathlib import Path

ROOT = Path(__file__).resolve().parent
TARGET = ROOT / "target"
# The simulator is a test itself: the lines that report a failure never run.
MEASURED = re.compile(r"(client|core|server|storage)/src/.*\.rs")
# Its tests are the ones that notice mistakes elsewhere.
TRIED = ["client", "core", "server", "storage"]
# Includes the test with a reverse proxy. Needs Caddy.
ALL_TESTS = ["--profile=changes", "--run-ignored=all"]
MARK = "// Untested: "
# Of each program, in bytes. Compiling needs more than 1 GB. Four tests run at
# once on GitHub, with 16 GB.
MOST_MEMORY = 2 << 30


def diff(base, *options):
    command = ["git", "diff", "--no-ext-diff", "--no-color", "--src-prefix=a/", "--dst-prefix=b/", *options]
    return subprocess.run([*command, base, "--", "*.rs"], cwd=ROOT, check=True, capture_output=True, text=True).stdout


def changed_lines(text):
    """The new lines of a diff without context, by file."""
    lines, file = defaultdict(set), None
    for line in text.splitlines():
        if line.startswith("+++ "):
            file = line.removeprefix("+++ b/")
        elif match := re.match(r"@@ -\S+ \+(\d+)(?:,(\d+))? @@", line):
            start, count = int(match[1]), int(match[2] or 1)
            lines[file].update(range(start, start + count))
    return lines


def reached(text):
    """How often each line ran, by file. Lines without code are missing."""
    files, file = defaultdict(dict), None
    for line in text.splitlines():
        if line.startswith("SF:"):
            file = str(Path(line.removeprefix("SF:")).relative_to(ROOT))
        elif line.startswith("DA:"):
            number, count = line.removeprefix("DA:").split(",")[:2]
            files[file][int(number)] = int(count)
    return files


def unexplained(source, counts, changed):
    """The changed lines that never ran. A reason holds until the next line that did."""
    found, explained = [], False
    for number, line in enumerate(source, 1):
        if line.strip().startswith(MARK):
            explained = True
        elif counts.get(number, 0) > 0:
            explained = False
        elif number in counts and number in changed and not explained and re.search(r"\w", line):
            found.append(number)
    return found


def coverage(base):
    report = TARGET / "changes.lcov"
    report.unlink(missing_ok=True)
    subprocess.run(["just", "coverage", "--lcov", "--output-path", report, *ALL_TESTS], cwd=ROOT, check=True)
    files = reached(report.read_text())
    if not any(MEASURED.fullmatch(file) for file in files):
        sys.exit("nothing was measured")
    bad = total = 0
    for file, changed in sorted(changed_lines(diff(base, "--unified=0")).items()):
        if not MEASURED.fullmatch(file):
            continue
        source = (ROOT / file).read_text().splitlines()
        total += len(changed & files[file].keys())
        for number in unexplained(source, files[file], changed):
            bad += 1
            print(f"NO TEST REACHES  {file}:{number}: {source[number - 1].strip()}")
    print(f"{total} changed lines with code, {bad} without a test or a reason")
    return bad == 0


def copy():
    """The project as it is now, always in the same place, so little is built again."""
    folder = TARGET / "changes"
    folder.mkdir(parents=True, exist_ok=True)
    for old in folder.iterdir():
        if old.is_dir() and old.name != "target":
            shutil.rmtree(old)
        elif not old.is_dir():
            old.unlink()
    command = ["git", "ls-files", "-z", "--cached", "--others", "--exclude-standard"]
    listed = subprocess.run(command, cwd=ROOT, check=True, capture_output=True, text=True).stdout
    for name in filter(None, listed.split("\0")):
        if (ROOT / name).is_file():
            (folder / name).parent.mkdir(parents=True, exist_ok=True)
            # Keeps the time, which decides what is built again.
            shutil.copy2(ROOT / name, folder / name)
    return folder


def in_changes(base):
    changes = TARGET / "changes.diff"
    changes.write_text(diff(base))
    return ["--in-diff", changes]


def mutants(where, shard=None):
    # A mistake can make a program use all memory. That must fail its test and not
    # take the whole machine down.
    resource.setrlimit(resource.RLIMIT_DATA, (MOST_MEMORY, MOST_MEMORY))
    folder, output = copy(), TARGET / "mutants"
    # The last run may have left a build with a mistake in it.
    for package in TRIED:
        for file in (folder / package).rglob("*.rs"):
            file.touch()
    chosen = [*where, *(f"--package=holdall-{package}" for package in TRIED)]
    chosen += ["--shard", shard] if shard else []
    listed = subprocess.run(["cargo", "mutants", "--list", *chosen], cwd=folder, check=True, capture_output=True, text=True)
    if not listed.stdout.strip():
        print("no mistakes to try")
        return True
    # cargo-mutants only compares with the tests of the changed package. But if
    # any test fails anyway, or takes too long, every mistake seems noticed.
    tests = ["cargo", "nextest", "run", "--workspace", *ALL_TESTS]
    if subprocess.run([*tests, "--no-run"], cwd=folder).returncode != 0:
        sys.exit("it doesn't build")
    start = time.monotonic()
    if subprocess.run(tests, cwd=folder).returncode != 0:
        sys.exit("the tests fail even without a mistake")
    timeout = 60 + 5 * int(time.monotonic() - start)

    shutil.rmtree(output, ignore_errors=True)
    command = ["cargo", "mutants", "--in-place", "--baseline=skip", f"--timeout={timeout}"]
    command += ["--output", output, *chosen, "--", *ALL_TESTS]
    code = subprocess.run(command, cwd=folder).returncode
    # 2: some were missed. 3: some took too long, which tests notice as well,
    # but it hides missed ones. Anything else means that they weren't tried.
    if code == 0:
        return True
    if code not in (2, 3):
        sys.exit(f"the mistakes couldn't be tried ({code})")
    missed = (output / "mutants.out" / "missed.txt").read_text().splitlines()
    for mutant in missed:
        print(f"NO TEST NOTICES  {mutant}")
    return not missed


if __name__ == "__main__":
    match sys.argv[1:]:
        case ["coverage", base]:
            good = coverage(base)
        case ["mutants", base, *shard] if len(shard) < 2:
            good = mutants(in_changes(base), *shard)
        case ["file", glob, *shard] if len(shard) < 2:
            good = mutants(["--file", glob], *shard)
        case _:
            sys.exit(__doc__)
    sys.exit(not good)

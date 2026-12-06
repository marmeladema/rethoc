#!/usr/bin/env python3
"""Measure the working tree against a base revision.

Every command compares the working tree as it is (uncommitted changes
included) with a base revision checked out in a git worktree.  Both are
built without incremental compilation, each into its own directory under
``target/perf/``, so neither build can pick up the other's artifacts.

Usage::

    scripts/perf.py gate                    # the Callgrind gate of CI, locally
    scripts/perf.py gate --base HEAD --bench reengage_profile
    scripts/perf.py lines bench_short_streams tier2 --per 4096
    scripts/perf.py asm 'Tier2DfaMatcher>::live_run'
    scripts/perf.py wall reengage:'control_tier2_live_counter|tier2_overlap'
    scripts/perf.py clean

``gate``
    Instruction counts of the three Callgrind benches CI compares, with
    the limits set in the benches.  Prints the cases that moved and exits
    non-zero on a regression.  Needs ``valgrind`` and ``gungraun-runner``.
``lines``
    Where the instructions of one case went: the difference per function
    and per source line between the two Callgrind outputs of the last
    ``gate``.  The arguments are the function and the case that ``gate``
    prints.
``asm``
    What the compiler made of a function in both builds: instructions,
    registers saved on entry, stack frame, calls.  The listings are left
    in ``target/perf/asm-{base,head}.txt`` for ``diff``.
``wall``
    Wall-clock time of Criterion cases, both builds pinned to one core and
    run in alternating order.  Each argument is ``<bench>:<regex>``.  The
    instruction count does not replace this: code that counts the same
    can run several per cent slower.
``clean``
    Remove ``target/perf/`` and the base worktree.

The base is built with the working tree's bench sources, as in CI, so
both sides run the same cases; if those do not build on the base, the
base's own are used and a note says so.
"""

from __future__ import annotations

import argparse
import collections
import json
import os
import re
import shutil
import subprocess
import sys
from pathlib import Path

REPO = Path(__file__).resolve().parent.parent
PERF = REPO / "target" / "perf"
BASE_SRC = PERF / "base-src"
PACKAGE = "rethoc-engine"
BENCHES = Path(PACKAGE) / "benches"
GATE_BENCHES = ["reengage_profile", "tier1_assertions_profile", "tier2_profile"]
# Name of the gungraun baseline saved from the base revision.
BASELINE = "base"
SIDES = ("base", "head")

ANSI = re.compile(r"\x1b\[[0-9;]*m")


def note(message: str) -> None:
    print(f"perf: {message}", file=sys.stderr, flush=True)


# Variables that point git at a repository whatever the directory it runs
# in (`git rev-parse --local-env-vars`).  A hook sets some of them; left in
# place, a command meant for the base worktree would act on that repository.
GIT_LOCAL_ENV = (
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_COMMON_DIR",
    "GIT_CONFIG",
    "GIT_CONFIG_COUNT",
    "GIT_CONFIG_PARAMETERS",
    "GIT_DIR",
    "GIT_GRAFT_FILE",
    "GIT_IMPLICIT_WORK_TREE",
    "GIT_INDEX_FILE",
    "GIT_INTERNAL_SUPER_PREFIX",
    "GIT_NAMESPACE",
    "GIT_NO_REPLACE_OBJECTS",
    "GIT_OBJECT_DIRECTORY",
    "GIT_PREFIX",
    "GIT_REPLACE_REF_BASE",
    "GIT_SHALLOW_FILE",
    "GIT_WORK_TREE",
)


def git(*args: str, cwd: Path = REPO, check: bool = True) -> str:
    """Run git in `cwd`, which alone says which repository is meant."""
    env = {name: value for name, value in os.environ.items() if name not in GIT_LOCAL_ENV}
    done = subprocess.run(
        ["git", *args], cwd=cwd, env=env, capture_output=True, text=True
    )
    if check and done.returncode != 0:
        sys.exit(f"perf: git {' '.join(args)} failed in {cwd}:\n{done.stderr.strip()}")
    return done.stdout.strip()


# ---------------------------------------------------------------------------
# The two builds
# ---------------------------------------------------------------------------


def source(side: str) -> Path:
    return BASE_SRC if side == "base" else REPO


def cargo_env(side: str) -> dict[str, str]:
    env = dict(os.environ)
    env["CARGO_INCREMENTAL"] = "0"
    env["CARGO_TARGET_DIR"] = str(PERF / side)
    # Worktrees of one repository share a build directory by default.
    env["CARGO_BUILD_BUILD_DIR"] = str(PERF / side / "build")
    return env


def cargo_bench(
    side: str,
    benches: list[str],
    cargo_args: tuple[str, ...] = (),
    bench_args: tuple[str, ...] = (),
    log: Path | None = None,
) -> int:
    """Run ``cargo bench`` for one side; the output goes to `log` if given."""
    # One bench over a limit does not keep the others from running.
    cmd = ["cargo", "bench", "--locked", "--no-fail-fast", *cargo_args]
    for bench in benches:
        cmd += ["--bench", bench]
    if bench_args:
        cmd += ["--", *bench_args]
    if log is None:
        return subprocess.run(cmd, cwd=source(side), env=cargo_env(side)).returncode
    with open(log, "w") as out:
        return subprocess.run(
            cmd,
            cwd=source(side),
            env=cargo_env(side),
            stdout=out,
            stderr=subprocess.STDOUT,
        ).returncode


def executables(side: str, benches: list[str]) -> dict[str, Path]:
    """Build the benches of one side and return their executables."""
    cmd = ["cargo", "bench", "--locked", "--no-run", "--message-format=json"]
    for bench in benches:
        cmd += ["--bench", bench]
    done = subprocess.run(
        cmd, cwd=source(side), env=cargo_env(side), stdout=subprocess.PIPE, text=True
    )
    if done.returncode != 0:
        sys.exit(f"perf: the {side} build failed")
    found = {}
    for line in done.stdout.splitlines():
        try:
            message = json.loads(line)
        except ValueError:
            continue
        if message.get("reason") != "compiler-artifact":
            continue
        if message.get("executable") and "bench" in message["target"]["kind"]:
            found[message["target"]["name"]] = Path(message["executable"])
    missing = [bench for bench in benches if bench not in found]
    if missing:
        sys.exit(f"perf: no executable for {', '.join(missing)} in the {side} build")
    return found


def base_is_worktree() -> bool:
    """Whether `BASE_SRC` is the worktree this script made, and nothing else.

    Everything destructive done to the base (a forced checkout, a clean,
    removing the worktree) is done by git in that directory.  Git run in a
    plain directory under the repository answers for the repository, and
    through a symbolic link for whatever the link points at: without this
    test those commands could discard the changes of the working tree or
    of another worktree.  So the directory must be a real one where we put
    it, and a linked worktree whose top level is that directory.
    """
    if BASE_SRC.is_symlink() or not BASE_SRC.is_dir():
        return False
    here = BASE_SRC.resolve()
    if here != PERF.resolve() / BASE_SRC.name or here == REPO.resolve():
        return False
    if not (BASE_SRC / ".git").is_file():
        # A linked worktree has a `.git` file; a directory is a repository.
        return False
    answer = git(
        "rev-parse",
        "--path-format=absolute",
        "--show-toplevel",
        "--git-dir",
        "--git-common-dir",
        cwd=BASE_SRC,
        check=False,
    ).splitlines()
    if len(answer) != 3:
        return False
    top, git_dir, common_dir = (Path(line).resolve() for line in answer)
    return top == here and git_dir != common_dir


def require_base_worktree() -> None:
    if not base_is_worktree():
        sys.exit(f"perf: {BASE_SRC} is not the base worktree; not touching it")


def remove_base() -> None:
    """Remove whatever is at `BASE_SRC`, without following it anywhere."""
    if base_is_worktree():
        git("worktree", "remove", "--force", str(BASE_SRC))
    elif BASE_SRC.is_symlink():
        sys.exit(f"perf: {BASE_SRC} is a symbolic link; remove it yourself")
    elif BASE_SRC.exists():
        # A stale directory: `rmtree` does not follow links inside it.
        shutil.rmtree(BASE_SRC)
    git("worktree", "prune")


def restore_base() -> None:
    """Put the base worktree back to its commit, without our bench sources."""
    require_base_worktree()
    git("checkout", "--force", "--detach", "HEAD", cwd=BASE_SRC)
    git("clean", "-fdq", "--", str(BENCHES), cwd=BASE_SRC)


def copy_bench_sources(benches: list[str]) -> None:
    """Give the base the bench sources of the working tree.

    Only files that differ are written.  `restore_base` has put those
    back to the base's version first, so the benches that differ from the
    base are rebuilt on every run, and only those.
    """
    require_base_worktree()
    for path in sorted((REPO / BENCHES).rglob("*")):
        if not path.is_file():
            continue
        target = BASE_SRC / path.relative_to(REPO)
        if target.is_file() and target.read_bytes() == path.read_bytes():
            continue
        target.parent.mkdir(parents=True, exist_ok=True)
        shutil.copyfile(path, target)
    manifest = BASE_SRC / PACKAGE / "Cargo.toml"
    text = manifest.read_text()
    added = ""
    for bench in benches:
        if f'name = "{bench}"' not in text:
            added += f'\n[[bench]]\nname = "{bench}"\nharness = false\n'
    if added:
        manifest.write_text(text + added)


def prepare_base(rev: str, benches: list[str]) -> str:
    """Check out `rev` in the base worktree and build `benches` there."""
    commit = git("rev-parse", "--verify", f"{rev}^{{commit}}")
    if base_is_worktree() and git("rev-parse", "HEAD", cwd=BASE_SRC) == commit:
        restore_base()
    else:
        remove_base()
        PERF.mkdir(parents=True, exist_ok=True)
        git("worktree", "add", "--detach", str(BASE_SRC), commit)
        require_base_worktree()
    short = git("rev-parse", "--short", commit)
    log = PERF / "base-build.log"
    note(f"base {short} ({rev}): building {', '.join(benches)}")
    copy_bench_sources(benches)
    if cargo_bench("base", benches, cargo_args=("--no-run",), log=log) != 0:
        note("the working tree's bench sources do not build on the base;")
        note("using the base's own: cases that differ are not comparable")
        restore_base()
        if cargo_bench("base", benches, cargo_args=("--no-run",), log=log) != 0:
            sys.exit(f"perf: the base does not build, see {log}")
    return short


# ---------------------------------------------------------------------------
# gate
# ---------------------------------------------------------------------------

# `bench::group::function case:(arguments...` at the start of a line.
CASE_RE = re.compile(r"^(\w+)::(\w+)::(\w+)(?: ([^\s:]+))?:")
METRIC_RE = re.compile(r"^\s+(Instructions|Bcm):\s+(\d+)\|(\d+)")


def parse_gungraun(log: Path) -> list[dict]:
    """The cases of a gungraun log that were compared with a baseline."""
    rows: list[dict] = []
    row = None
    for raw in log.read_text(errors="replace").splitlines():
        line = ANSI.sub("", raw).rstrip()
        match = CASE_RE.match(line)
        if match:
            row = {
                "bench": match[1],
                "function": match[3],
                "case": match[4] or "",
                "regressed": False,
            }
            rows.append(row)
            continue
        if row is None:
            continue
        match = METRIC_RE.match(line)
        if match:
            row[match[1]] = (int(match[3]), int(match[2]))
        elif line.startswith("Performance has regressed"):
            row["regressed"] = True
    return rows


def percent(old: float, new: float) -> float:
    return (new - old) / old * 100 if old else 0.0


def cmd_gate(args: argparse.Namespace) -> int:
    benches = args.bench or GATE_BENCHES
    short = prepare_base(args.base, benches)

    # Outputs of an earlier base would be compared with this one, and a
    # difference between two bases reported as a regression.
    for side in SIDES:
        shutil.rmtree(PERF / side / "gungraun", ignore_errors=True)

    base_log = PERF / "gate-base.log"
    note(f"base {short}: measuring (log: {base_log.relative_to(REPO)})")
    save = (f"--save-baseline={BASELINE}",)
    if cargo_bench("base", benches, bench_args=save, log=base_log) != 0:
        sys.exit(f"perf: measuring the base failed, see {base_log}")

    # Measurements only: no compiled artifact crosses from one side to the other.
    shutil.copytree(PERF / "base" / "gungraun", PERF / "head" / "gungraun")

    head_log = PERF / "gate-head.log"
    note(f"working tree: building and measuring (log: {head_log.relative_to(REPO)})")
    compare = (f"--baseline={BASELINE}",)
    status = cargo_bench("head", benches, bench_args=compare, log=head_log)

    rows = parse_gungraun(head_log)
    compared = [row for row in rows if "Instructions" in row]
    for row in compared:
        row["change"] = percent(*row["Instructions"])
    compared.sort(key=lambda row: -row["change"])
    regressed = [row for row in compared if row["regressed"]]
    quiet = sum(abs(row["change"]) < args.min for row in compared)

    print(f"instructions, base {short} -> working tree")
    for row in compared:
        if not row["regressed"] and abs(row["change"]) < args.min:
            continue
        old, new = row["Instructions"]
        name = f"{row['bench']} {row['function']} {row['case']}"
        line = f"{row['change']:+8.2f}%  {name:<64} {old:>13,} -> {new:>13,}"
        if row["regressed"]:
            line += "  REGRESSED"
            if "Bcm" in row:
                line += f" (Bcm {row['Bcm'][0]} -> {row['Bcm'][1]})"
        print(line)
    print(
        f"{len(compared)} cases: {len(regressed)} regressed, "
        f"{quiet} within {args.min:g}%"
    )
    if len(rows) != len(compared):
        print(f"{len(rows) - len(compared)} cases have no baseline to compare with")
    if status != 0 and not regressed:
        print(f"the run failed, see {head_log}")
    return status


# ---------------------------------------------------------------------------
# lines
# ---------------------------------------------------------------------------


def callgrind_costs(
    path: Path, only: str | None
) -> tuple[collections.Counter, collections.Counter]:
    """Self instruction counts of a Callgrind output.

    Returns them per function and per (file, line); the lines are those
    of functions whose name contains `only`, when given.
    """
    by_function: collections.Counter = collections.Counter()
    by_line: collections.Counter = collections.Counter()
    file_names: dict[str, str] = {}
    function_names: dict[str, str] = {}
    file = function = "?"
    line_number = 0
    call_cost_follows = False

    def named(table: dict[str, str], ident: str | None, name: str | None) -> str:
        # `(7) name` defines the id, `(7)` alone refers to it.
        if ident is None:
            return name or "?"
        if name:
            table[ident] = name
        return table.get(ident, "?")

    for line in path.read_text(errors="replace").splitlines():
        if line.startswith("positions:") and line.split()[1:] != ["line"]:
            sys.exit(f"perf: {path} is not a per-line profile")
        match = re.match(r"^(fl|fi|fe|fn)=(?:\((\d+)\))? ?(.*)$", line)
        if match:
            if match[1] == "fn":
                function = named(function_names, match[2], match[3])
            else:
                file = named(file_names, match[2], match[3])
            continue
        if line.startswith("calls="):
            call_cost_follows = True
            continue
        match = re.match(r"^([+-]?\d+|\*) (\d+)", line)
        if not match:
            continue
        position = match[1]
        if position == "*":
            pass
        elif position[0] in "+-":
            line_number += int(position)
        else:
            line_number = int(position)
        if call_cost_follows:
            # The inclusive cost of the callee, counted there.
            call_cost_follows = False
            continue
        cost = int(match[2])
        by_function[function] += cost
        if only is None or only in function:
            by_line[(file, line_number)] += cost
    return by_function, by_line


class Sources:
    """Source lines by file and number, read on demand."""

    def __init__(self) -> None:
        self.files: dict[str, list[str]] = {}

    def label(self, file: str, number: int) -> str:
        """File name and text of a line, so that a moved line stays one row."""
        name = Path(file).name
        if file not in self.files:
            try:
                self.files[file] = Path(file).read_text(errors="replace").split("\n")
            except OSError:
                self.files[file] = []
        lines = self.files[file]
        if 0 < number <= len(lines):
            return f"{name} | {lines[number - 1].strip()[:80]}"
        return f"{name}:{number}"


def short_function(name: str) -> str:
    name = name.replace("rethoc_engine::", "")
    name = re.sub(r"::\{closure#\d+\}", "{closure}", name)
    return name[:90]


def print_differences(
    title: str, old: collections.Counter, new: collections.Counter, args
) -> None:
    rows = [
        ((new[key] - old[key]) / args.per, old[key] / args.per, new[key] / args.per, key)
        for key in set(old) | set(new)
        if new[key] != old[key]
    ]
    rows.sort(key=lambda row: -abs(row[0]))
    print(f"--- {title}")
    for delta, before, after, key in sorted(rows[: args.top], key=lambda row: row[0]):
        print(f"{delta:+12.1f}  ({before:12.1f} -> {after:12.1f})  {key}")


def cmd_lines(args: argparse.Namespace) -> int:
    name = f"callgrind.{args.function}.{args.case}.out"
    found = [
        path
        for path in (PERF / "head" / "gungraun").rglob(name)
        if args.bench is None or args.bench in path.parts
    ]
    if len(found) != 1:
        what = "no" if not found else "more than one"
        sys.exit(f"perf: {what} {name} under target/perf/head; run `gate` or give --bench")
    head = found[0]
    base = head.with_name(f"{name}.base@{BASELINE}")
    if not base.exists():
        sys.exit(f"perf: {base} is missing; run `gate`")

    old_functions, old_lines = callgrind_costs(base, args.only)
    new_functions, new_lines = callgrind_costs(head, args.only)
    before = sum(old_functions.values()) / args.per
    after = sum(new_functions.values()) / args.per
    print(f"instructions: {before:.1f} -> {after:.1f} ({percent(before, after):+.2f}%)")

    old_short: collections.Counter = collections.Counter()
    new_short: collections.Counter = collections.Counter()
    for costs, short in ((old_functions, old_short), (new_functions, new_short)):
        for function, cost in costs.items():
            short[short_function(function)] += cost
    print_differences("by function, own instructions", old_short, new_short, args)

    sources = Sources()
    old_text: collections.Counter = collections.Counter()
    new_text: collections.Counter = collections.Counter()
    for costs, text in ((old_lines, old_text), (new_lines, new_text)):
        for (file, number), cost in costs.items():
            text[sources.label(file, number)] += cost
    print_differences("by source line", old_text, new_text, args)
    return 0


# ---------------------------------------------------------------------------
# asm
# ---------------------------------------------------------------------------


def disassembly(executable: Path, symbol: str) -> dict[str, list[str]]:
    """Instructions of every function whose name contains `symbol`."""
    done = subprocess.run(
        ["objdump", "-d", "--no-show-raw-insn", "-C", str(executable)],
        check=True,
        capture_output=True,
        text=True,
    )
    functions: dict[str, list[str]] = {}
    current = None
    for line in done.stdout.splitlines():
        match = re.match(r"^[0-9a-f]+ <(.+)>:$", line)
        if match:
            current = functions.setdefault(match[1], []) if symbol in match[1] else None
        elif current is not None and "\t" in line:
            current.append(line.split("\t", 1)[1].strip())
    return functions


def cmd_asm(args: argparse.Namespace) -> int:
    if not base_is_worktree():
        sys.exit("perf: no base build yet; run `gate` or `wall` first")
    print(f"{'':5} {'instr.':>7} {'saved':>5} {'frame':>7} {'calls':>5}  function")
    for side in SIDES:
        executable = executables(side, [args.bench])[args.bench]
        functions = disassembly(executable, args.symbol)
        listing = PERF / f"asm-{side}.txt"
        with open(listing, "w") as out:
            for name, body in sorted(functions.items()):
                out.write(f"<{name}>:\n")
                out.writelines(f"\t{instruction}\n" for instruction in body)
                # The registers saved and the frame set up on entry.
                entry = body[:16]
                saved = sum(instruction.startswith("push") for instruction in entry)
                frame = "-"
                for instruction in entry:
                    match = re.match(r"sub\s+\$(0x[0-9a-f]+),%rsp", instruction)
                    if match:
                        frame = str(int(match[1], 16))
                        break
                calls = sum(instruction.startswith("call") for instruction in body)
                print(
                    f"{side:5} {len(body):>7} {saved:>5} {frame:>7} {calls:>5}  "
                    f"{name[:100]}"
                )
        if not functions:
            print(f"{side:5} no function named *{args.symbol}* (inlined everywhere?)")
    print(f"listings: {PERF.relative_to(REPO)}/asm-base.txt, asm-head.txt")
    return 0


# ---------------------------------------------------------------------------
# wall
# ---------------------------------------------------------------------------

MICROSECONDS = {"ps": 1e-6, "ns": 1e-3, "µs": 1.0, "us": 1.0, "ms": 1e3, "s": 1e6}
# Criterion's `time: [low estimate high]`; the estimate is what we keep.
TIME_RE = re.compile(r"time:\s+\[\S+ \S+ ([\d.]+) (\S+) \S+ \S+\]")


def criterion_times(side: str, executable: Path, pattern: str, args) -> dict[str, float]:
    """Run one Criterion bench binary; microseconds per case."""
    home = PERF / "criterion" / side
    if home.exists():
        # No earlier run to compare with: one `time:` line per case.
        shutil.rmtree(home)
    cmd = [str(executable), "--bench", "--noplot"]
    cmd += ["--warm-up-time", str(args.warm_up), "--measurement-time", str(args.measure)]
    if pattern:
        cmd.append(pattern)
    if shutil.which("taskset"):
        cmd = ["taskset", "-c", str(args.core), *cmd]
    # Under the caps, as when cargo runs it.  Only the bench is pinned:
    # the cap's own processes stay off its core.
    cmd = [str(REPO / "scripts" / "capped"), "--", *cmd]
    env = dict(os.environ, CRITERION_HOME=str(home))
    done = subprocess.run(
        cmd,
        cwd=source(side) / PACKAGE,
        env=env,
        stdout=subprocess.PIPE,
        stderr=subprocess.STDOUT,
        text=True,
    )
    if done.returncode != 0:
        sys.exit(f"perf: {executable} failed:\n{done.stdout[-2000:]}")
    times = {}
    name = None
    for line in done.stdout.splitlines():
        match = TIME_RE.search(line)
        if match:
            # The name is on this line, or alone on the one before.
            label = line[: match.start()].strip() or name
            if label and match[2] in MICROSECONDS:
                times[label] = float(match[1]) * MICROSECONDS[match[2]]
            name = None
        elif line and not line[0].isspace() and not line.startswith("Benchmarking"):
            name = line.strip()
    return times


def format_time(microseconds: float) -> str:
    if microseconds >= 1e3:
        return f"{microseconds / 1e3:.2f} ms"
    if microseconds >= 1:
        return f"{microseconds:.2f} µs"
    return f"{microseconds * 1e3:.1f} ns"


def cmd_wall(args: argparse.Namespace) -> int:
    specs = [spec.partition(":")[::2] for spec in args.cases]
    benches = sorted({bench for bench, _ in specs})
    short = prepare_base(args.base, benches)
    note("working tree: building")
    binaries = {side: executables(side, benches) for side in SIDES}
    if not shutil.which("taskset"):
        note("taskset not found: the runs are not pinned to a core")

    times: dict[str, dict[str, list[float]]] = {side: {} for side in SIDES}
    for round_number in range(args.rounds):
        # Alternate, so that a drift of the machine does not favour a side.
        order = SIDES if round_number % 2 == 0 else SIDES[::-1]
        for side in order:
            note(f"round {round_number + 1} of {args.rounds}: {side}")
            for bench, pattern in specs:
                found = criterion_times(side, binaries[side][bench], pattern, args)
                for name, time in found.items():
                    times[side].setdefault(name, []).append(time)

    def spread(values: list[float]) -> float:
        return (max(values) - min(values)) / min(values) * 100

    print(f"time, base {short} -> working tree; mean of {args.rounds} rounds")
    print(f"{'change':>8}  {'spread':>6}  {'base':>11}    {'head':>11}  case")
    for name, base_times in times["base"].items():
        head_times = times["head"].get(name)
        if not head_times:
            continue
        base_mean = sum(base_times) / len(base_times)
        head_mean = sum(head_times) / len(head_times)
        noise = max(spread(base_times), spread(head_times))
        print(
            f"{percent(base_mean, head_mean):+7.1f}%  {noise:5.1f}%  "
            f"{format_time(base_mean):>11} -> {format_time(head_mean):>11}  {name}"
        )
    print("spread: largest difference between two rounds of the same build")
    return 0


# ---------------------------------------------------------------------------
# clean
# ---------------------------------------------------------------------------


def cmd_clean(_args: argparse.Namespace) -> int:
    remove_base()
    if PERF.is_symlink():
        sys.exit(f"perf: {PERF} is a symbolic link; remove it yourself")
    if PERF.exists():
        shutil.rmtree(PERF)
    return 0


def main() -> int:
    parser = argparse.ArgumentParser(
        description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter
    )
    commands = parser.add_subparsers(dest="command", required=True)

    gate = commands.add_parser("gate", help="Callgrind instruction counts, as in CI")
    gate.add_argument("--base", default="origin/main", help="base revision")
    gate.add_argument("--bench", action="append", help="bench to run (repeatable)")
    gate.add_argument(
        "--min", type=float, default=1.0, help="hide changes below this, in per cent"
    )
    gate.set_defaults(run=cmd_gate)

    lines = commands.add_parser("lines", help="instruction difference of one case")
    lines.add_argument("function", help="bench function, e.g. bench_short_streams")
    lines.add_argument("case", help="case id, e.g. tier2")
    lines.add_argument("--bench", help="bench, when several have this case")
    lines.add_argument(
        "--per", type=float, default=1.0, help="divide the counts (bytes, streams)"
    )
    lines.add_argument("--top", type=int, default=25, help="rows per table")
    lines.add_argument("--only", help="source lines of functions containing this")
    lines.set_defaults(run=cmd_lines)

    asm = commands.add_parser("asm", help="size and entry of a compiled function")
    asm.add_argument("symbol", help="part of the demangled function name")
    asm.add_argument("--bench", default="reengage_profile", help="bench binary to read")
    asm.set_defaults(run=cmd_asm)

    wall = commands.add_parser("wall", help="wall-clock time of Criterion cases")
    wall.add_argument("cases", nargs="+", metavar="BENCH:REGEX")
    wall.add_argument("--base", default="origin/main", help="base revision")
    wall.add_argument("--rounds", type=int, default=2)
    wall.add_argument(
        "--core", type=int, default=max(os.sched_getaffinity(0)), help="core to pin to"
    )
    wall.add_argument("--warm-up", type=float, default=1.0, help="seconds per case")
    wall.add_argument("--measure", type=float, default=3.0, help="seconds per case")
    wall.set_defaults(run=cmd_wall)

    clean = commands.add_parser("clean", help="remove target/perf and the base worktree")
    clean.set_defaults(run=cmd_clean)

    args = parser.parse_args()
    return args.run(args)


if __name__ == "__main__":
    sys.exit(main())

#!/usr/bin/env python3
"""Weekly mutation lane (ADR-1014): cargo-mutants over the small, high-stakes
modules, judged against a shrink-only list of known-missed mutants.

Line coverage says a line ran, not that a test would notice if it were wrong.
cargo-mutants changes the code (a `>` to `>=`, a body to `Ok(vec![])`) and asks
whether any test fails; a mutant no test kills is a test gap or an equivalent
mutant. This script runs one target (optionally one shard of it) and judges
the result against `scripts/mutation-known-missed.txt`:

  * RED when a mutant is missed that is not on the list (a new test gap);
  * RED when a listed mutant is now caught: delete its line, so the list only
    shrinks and cannot go stale;
  * RED when a listed mutant no longer exists (its function was renamed or
    deleted): such a line can never be decided, so the list would go stale
    unseen; `check-list` compares the list with `cargo mutants --list`, a
    seconds-long step every shard runs first;
  * RED when the budget runs out before the last mutant (a hang or a
    wrong-sized target; never waited out, never raised);
  * timeouts and unviable mutants are counted and never gate.

List entries are `<path> :: <mutation>`, with the line and column stripped so
edits above a mutant do not churn the list; a repeated line is a count. Only
entries under the target's files are judged: an entry of a target that is not
in the lane yet is carried and only shrinks.

Usage:
  mutation_lane.py run TARGET [--shard K/N] [--out DIR] [--budget SECS] [--jobs N]
  mutation_lane.py judge TARGET --out DIR
  mutation_lane.py judge-all TARGET --dir DIR
  mutation_lane.py check-list TARGET
  mutation_lane.py targets

A sharded run is judged once, over the merged outcomes of every shard
(`judge-all`, the workflow's last job): one list key can stand for the same
mutation at several sites, and a single shard cannot tell a caught site from a
stale entry. `run --shard` only runs and reports budget or tool failure.

`run` needs cargo-mutants (the version in the dev-tools table) and cargo-nextest on PATH. Exit 0 green,
1 red, 2 usage or I/O error.
"""
import argparse
import collections
import dataclasses
import fnmatch
import os
import re
import subprocess
import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))

import remediation  # noqa: E402 — the one remediation block

ROOT = Path(__file__).resolve().parent.parent
SHARD_FILE = "shard.txt"
LIST = Path("scripts/mutation-known-missed.txt")
CARGO_MUTANTS = "27.1.0"
# The weekly budget per matrix job (ADR-1014 section 1).
BUDGET_SECS = 90 * 60
MIN_TEST_TIMEOUT_SECS = 120
LOCATION = re.compile(r"^(.*?):\d+:\d+: (.*)$")


@dataclasses.dataclass(frozen=True)
class Target:
    package: str
    files: tuple[str, ...]
    # What the pilot ran per mutant: the crate's own lib tests of the module.
    test_filter: str


TARGETS = {
    "safe-mode": Target(
        "relate-front",
        ("relate/relate-front/src/validate/safe_mode.rs",),
        "test(validate::)",
    ),
    "wal": Target(
        "relate-storage",
        ("relate/relate-storage/src/wal.rs", "relate/relate-storage/src/wal/*.rs"),
        "test(wal::)",
    ),
}


# CARGO_TERM_COLOR=always (every CI job sets it) colours cargo-mutants' mutation
# text even when piped: an escape in the middle of a name matches no list line.
ANSI = re.compile(r"\x1b\[[0-9;]*m")


def normalize(line: str) -> str | None:
    """`path:L:C: mutation` -> `path :: mutation`; None for a blank or comment."""
    line = ANSI.sub("", line).strip()
    if not line or line.startswith("#"):
        return None
    if " :: " in line:
        return line
    m = LOCATION.match(line)
    if m is None:
        raise ValueError(f"not a mutant line: {line!r}")
    return f"{m.group(1)} :: {m.group(2)}"


def read_lines(lines: list[str]) -> collections.Counter:
    return collections.Counter(k for k in (normalize(l) for l in lines) if k)


def read_mutants(path: Path) -> collections.Counter:
    """A cargo-mutants outcome file (missed.txt, caught.txt, ...) as a count per mutant."""
    if not path.exists():
        return collections.Counter()
    return read_lines(path.read_text().splitlines())


def read_list(path: Path) -> collections.Counter:
    return read_mutants(path)


def in_target(key: str, target: Target) -> bool:
    mutant_path = key.split(" :: ", 1)[0]
    return any(fnmatch.fnmatchcase(mutant_path, glob) for glob in target.files)


@dataclasses.dataclass
class Verdict:
    new_misses: list[str]
    stale: list[str]
    untouched: int
    timeouts: int
    unviable: int

    @property
    def red(self) -> bool:
        return bool(self.new_misses or self.stale)


def judge(listed: collections.Counter, outs: list[Path], target: Target) -> Verdict:
    """Compare a run's outcomes with the list, per mutant key (a multiset). The
    outcomes of every shard are merged first: one key can name several sites
    (the same mutation at two places), and shards may split those sites, so a
    shard alone cannot tell a caught site from a stale entry."""
    missed = sum((read_mutants(o / "missed.txt") for o in outs), collections.Counter())
    caught = sum((read_mutants(o / "caught.txt") for o in outs), collections.Counter())
    mine = {k: n for k, n in listed.items() if in_target(k, target)}
    new_misses, stale = [], []
    for key in sorted(set(missed) | set(mine) | set(caught)):
        if not in_target(key, target):
            continue
        listed_n, missed_n, caught_n = mine.get(key, 0), missed.get(key, 0), caught.get(key, 0)
        new_misses += [key] * max(0, missed_n - listed_n)
        # A listed entry beyond the ones still missed, seen caught this run.
        stale += [key] * max(0, min(caught_n, listed_n - missed_n))
    seen = sum(min(missed.get(k, 0) + caught.get(k, 0), n) for k, n in mine.items())
    return Verdict(
        new_misses,
        stale,
        sum(mine.values()) - seen,
        sum(len(read_mutants(o / "timeout.txt")) for o in outs),
        sum(len(read_mutants(o / "unviable.txt")) for o in outs),
    )


def report(target: str, v: Verdict) -> str:
    lines = [
        f"mutation lane [{target}]: {len(v.new_misses)} new missed, {len(v.stale)} listed now caught, "
        f"{v.untouched} listed not decided this run (timeout, unviable or another shard), "
        f"{v.timeouts} timeouts and {v.unviable} unviable (never gating)"
    ]
    if v.new_misses:
        lines.append("NEW missed mutants (not on scripts/mutation-known-missed.txt):")
        lines += [f"  {k}" for k in v.new_misses]
        lines.append(
            remediation.block(
                "Mutation lane (new missed mutant)",
                "a mutant no test kills is a behaviour change nothing would notice",
                "write the test that kills it (the module's own tests, or the facade test that pins it)",
                "the mutant is equivalent (the changed code cannot change behaviour): ask the owner; never add the line yourself",
            )
        )
    if v.stale:
        lines.append("Listed mutants that are now CAUGHT (delete these lines from scripts/mutation-known-missed.txt):")
        lines += [f"  {k}" for k in v.stale]
        lines.append(
            remediation.block(
                "Mutation lane (listed mutant now caught)",
                "the list only shrinks and may not go stale",
                f"delete the lines from {LIST}",
                "a deleted entry comes back as missed on the next run (a flaky verdict): report it",
            )
        )
    return "\n".join(lines)


def vanished(listed: collections.Counter, universe: collections.Counter, target: Target) -> list[str]:
    """Listed entries (of this target) the mutant universe no longer holds, one per missing count."""
    gone = []
    for key, n in sorted(listed.items()):
        if in_target(key, target):
            gone += [key] * max(0, n - universe.get(key, 0))
    return gone


def list_command(name: str) -> list[str]:
    t = TARGETS[name]
    cmd = ["cargo", "mutants", "--colors", "never", "-p", t.package, "--list"]
    for glob in t.files:
        cmd += ["-f", glob]
    return cmd


def check_list(name: str) -> int:
    done = subprocess.run(list_command(name), cwd=ROOT, capture_output=True, text=True, check=False)
    if done.returncode != 0:
        print(f"mutation_lane: RED: cargo mutants --list failed on [{name}]:\n{done.stderr}", file=sys.stderr)
        return 1
    universe = read_lines(done.stdout.splitlines())
    gone = vanished(read_list(ROOT / LIST), universe, TARGETS[name])
    if gone:
        print(f"mutation_lane [{name}]: RED: {len(gone)} listed mutant(s) no longer exist (delete these lines from {LIST}):")
        print("\n".join(f"  {k}" for k in gone))
        print(
            remediation.block(
                "Mutation lane (listed mutant gone)",
                "a line that names no mutant can never be decided, so the list would go stale unseen",
                f"delete the lines from {LIST}",
                "the mutant moved into another file of the target: report it",
            )
        )
        return 1
    print(f"mutation_lane [{name}]: every listed mutant still exists")
    return 0


def mutants_command(name: str, out: Path, shard: str | None, jobs: int) -> list[str]:
    t = TARGETS[name]
    cmd = [
        "cargo", "mutants", "--no-shuffle", "--colors", "never", "-p", t.package, "--test-tool", "nextest",
        "-j", str(jobs), "--output", str(out),
        # The auto timeout (a multiple of the baseline's 0 s) is 20 s: under
        # load a caught mutant read as a timeout, which never gates but also
        # never decides. A floor keeps the verdicts reproducible.
        "--minimum-test-timeout", str(MIN_TEST_TIMEOUT_SECS),
    ]
    for glob in t.files:
        cmd += ["-f", glob]
    if shard:
        cmd += ["--shard", shard]
    return [*cmd, "--", "--lib", "-E", t.test_filter]


def shared_target_refusal(jobs: int, env: "os._Environ[str] | dict[str, str]") -> str | None:
    """Why a run must not start, or None. With `CARGO_TARGET_DIR` set, every
    cargo-mutants job builds into the one directory, not into its own copy of
    the tree: with more than one job a mutant's tests can run against another
    job's binary, which mis-attributes kills (a missed mutant reads as caught)."""
    target = env.get("CARGO_TARGET_DIR", "")
    if jobs > 1 and target:
        return (
            f"mutation_lane: --jobs {jobs} with CARGO_TARGET_DIR={target} is refused: the jobs would "
            "share one build directory and mis-attribute kills, so a missed mutant can read as caught "
            "and its list entry be deleted wrongly. Unset CARGO_TARGET_DIR (each job then builds in its "
            "own copy of the tree, as CI does), or run with --jobs 1."
        )
    return None


def run(name: str, out: Path, shard: str | None, budget: int, jobs: int) -> int:
    refusal = shared_target_refusal(jobs, os.environ)
    if refusal:
        print(refusal, file=sys.stderr)
        return 2
    if shard and not re.fullmatch(r"\d+/\d+", shard):
        print(f"mutation_lane: --shard must be K/N, got {shard!r}", file=sys.stderr)
        return 2
    if check_list(name) != 0:
        return 1
    cmd = mutants_command(name, out, shard, jobs)
    print("mutation_lane: " + " ".join(cmd), flush=True)
    try:
        # cargo-mutants exits 2 when mutants are missed and 3 on timeouts: the
        # outcome files are the verdict, the exit code only says it ran.
        done = subprocess.run(cmd, cwd=ROOT, timeout=budget, check=False)
    except subprocess.TimeoutExpired:
        print(
            f"mutation_lane: RED: the {budget} s budget ran out before the last mutant of [{name}]. "
            "A hang or a wrong-sized target: investigate (more shards, a smaller module); never raise the budget.",
            file=sys.stderr,
        )
        return 1
    if shard:
        # What judge-all needs to know every shard of the run reported.
        (outcome_dir(out) / SHARD_FILE).write_text(shard + "\n")
    if done.returncode not in (0, 2, 3):
        print(f"mutation_lane: RED: cargo-mutants itself failed (exit {done.returncode}) on [{name}]", file=sys.stderr)
        return 1
    if shard:
        # One key can name several sites that shards split: only the merged
        # outcomes of every shard can be judged (`judge-all`).
        print(f"mutation_lane: [{name}] shard {shard} ran; the verdict comes from judge-all over every shard")
        return 0
    return judge_cmd(name, [out])


def judge_all(name: str, root: Path) -> int:
    """Judge the merged outcomes of every shard artifact `mutation-<target>-*` under root."""
    outs = sorted(root.glob(f"mutation-{name}-*/mutation-out"))
    if not outs:
        print(f"mutation_lane: no shard outcomes for [{name}] under {root}", file=sys.stderr)
        return 2
    missing = missing_shards(outs)
    if missing:
        print(f"mutation_lane: RED: [{name}] shard outcomes incomplete: {missing}", file=sys.stderr)
        return 1
    print(f"mutation_lane: [{name}] judging {len(outs)} shard outcome set(s)")
    return judge_cmd(name, outs)


def missing_shards(outs: list[Path]) -> str | None:
    """None when the outcome sets are exactly shards 0..N-1 of one run, else what is off. A
    shard whose artifact never arrived must not read as 'its listed mutants were not decided'."""
    seen: dict[int, int] = {}
    for o in outs:
        marker = outcome_dir(o) / SHARD_FILE
        if not marker.exists():
            return f"{o} carries no {SHARD_FILE} (not written by a sharded `run`)"
        k, n = (int(x) for x in marker.read_text().strip().split("/"))
        seen[k] = n
    totals = set(seen.values())
    if len(totals) != 1:
        return f"shards disagree on the shard count: {sorted(totals)}"
    (total,) = totals
    absent = sorted(set(range(total)) - set(seen))
    if absent or len(outs) != total:
        return f"expected shards 0..{total - 1}, missing {absent}, got {len(outs)} outcome sets"
    return None


def outcome_dir(out: Path) -> Path:
    return out / "mutants.out" if (out / "mutants.out").is_dir() else out


def judge_cmd(name: str, outs: list[Path]) -> int:
    outcomes = [outcome_dir(o) for o in outs]
    for o in outcomes:
        if not (o / "missed.txt").exists() and not (o / "caught.txt").exists():
            print(f"mutation_lane: no cargo-mutants outcome files under {o}", file=sys.stderr)
            return 2
    verdict = judge(read_list(ROOT / LIST), outcomes, TARGETS[name])
    print(report(name, verdict))
    return 1 if verdict.red else 0


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    sub = ap.add_subparsers(dest="cmd", required=True)
    r = sub.add_parser("run")
    r.add_argument("target", choices=sorted(TARGETS))
    r.add_argument("--shard")
    r.add_argument("--out", default="mutation-out")
    r.add_argument("--budget", type=int, default=BUDGET_SECS)
    r.add_argument("--jobs", type=int, default=2)
    j = sub.add_parser("judge")
    j.add_argument("target", choices=sorted(TARGETS))
    j.add_argument("--out", required=True)
    ja = sub.add_parser("judge-all")
    ja.add_argument("target", choices=sorted(TARGETS))
    ja.add_argument("--dir", required=True)
    c = sub.add_parser("check-list")
    c.add_argument("target", choices=sorted(TARGETS))
    sub.add_parser("targets")
    args = ap.parse_args()
    if args.cmd == "targets":
        print("\n".join(sorted(TARGETS)))
        return 0
    if args.cmd == "check-list":
        return check_list(args.target)
    if args.cmd == "judge":
        return judge_cmd(args.target, [Path(args.out)])
    if args.cmd == "judge-all":
        return judge_all(args.target, Path(args.dir))
    if args.cmd == "run":
        return run(args.target, Path(args.out), args.shard, args.budget, args.jobs)
    raise AssertionError(f"unhandled command {args.cmd!r}: add its branch above")


if __name__ == "__main__":
    sys.exit(main())

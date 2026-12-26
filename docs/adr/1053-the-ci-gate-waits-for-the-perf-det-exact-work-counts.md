---
type: adr
claim: b4170c9fc5de11cf319a74805d993761e169e6d6
area: infra
date: 2026-12-26
deciders: Relate maintainers
name: 1053-the-ci-gate-waits-for-the-perf-det-exact-work-counts
status: accepted
tags:
  - ci
  - testing
  - merge-bar
title: The CI gate waits for the perf-det exact work counts
REFERENCES:
  - "[[adr/0976-one-aggregate-ci-gate-check]]"
  - "[[adr/0992-deterministic-hash-measurement-feature]]"
  - "[[adr/1006-the-perf-det-re-freeze-reads-the-pull-requests-own-counts-and-runs-none-of-its-code]]"
  - "[[adr/1029-push-to-main-rechecks-only-what-a-merge-can-break-and-the-full-matrix-runs-hourly]]"
---

# 1053: The CI gate waits for the perf-det exact work counts

## Context

The `CI gate` check ([ADR-0976](./0976-one-aggregate-ci-gate-check.md)) is a
`needs:` list of the jobs of `ci.yml`. It is the one required context, so a
merge needs exactly what the list covers. The perf-det check
([ADR-0992](./0992-deterministic-hash-measurement-feature.md)) is its own
workflow, `perf-det.yml`: one job, "Exact work counts", on every ready pull
request whose diff touches the paths that can move a count, and on every push
to `main`. It compares the head's allocations, bytes and `db_hits` with the
committed baseline at threshold zero. It takes 7 to 17 minutes (28 measuring
runs, median about 11).

ADR-0976 says jobs of other workflows stay separate contexts. So a red
perf-det does not close `CI gate`: only a reviewer reading every check holds the
merge, and the gates table records that "whether the gate waits for perf-det
is the owner's call". The owner has decided it does.

## Decision

This ADR changes the merge bar, and says so: **a ready pull request that
touches a perf-det path cannot merge while perf-det is red.**

1. **`ci.yml` calls `perf-det.yml` as a reusable workflow** (`workflow_call`)
   from a job `perf-det`, and `ci-gate` lists that job in `needs:`. The
   called job runs as `perf-det / Exact work counts` inside the `CI gate`
   run. Its steps, including the label approval read of
   `perf-det-regression-approved` (`scripts/label_approval.py`: a maintainer
   other than the author, after the last push), are unchanged and read the
   same `github.event` (the pull request, its draft flag, its number).
2. **One path list, one matcher.** The paths that arm perf-det live in
   `.github/perf-det-paths.txt` and nowhere else. One script,
   `scripts/perf_det_scope.py`, reads that file and the diff of the event and
   prints `perf_det=true|false`; `ci.yml`'s `changes` job runs it, and
   `perf-det.yml`'s own `main`-push job runs it. The `paths:` filter on the
   `pull_request` and `push` triggers of `perf-det.yml` is deleted, since
   a second copy of the list in YAML could drift from the first.
3. **Drafts skip, ready runs measure.** The caller job runs only when the
   run is a full run (`full_ci`, which is false on a draft) and `perf_det` is
   not `false`. A draft's `CI gate (draft)` is unchanged.
4. **The `main` push trigger stays in `perf-det.yml`.** A freeze commit starts
   no pull-request checks, so `main` is where a wrong baseline is first seen
   ([ADR-1006](./1006-the-perf-det-re-freeze-reads-the-pull-requests-own-counts-and-runs-none-of-its-code.md)).
   The fast lane of ADR-1029 is not touched: `ci.yml` still runs nothing of
   perf-det on a push to `main` or on an hourly run with nothing new.
5. **Skip means pass, so the skip is fail-closed.** The caller's `if:` skips
   only on an explicit `perf_det == 'false'`. An empty or missing output runs
   the check. A failure of the scope script fails `changes`, which closes the
   gate. `scripts/tests/test_ci_gate.py` pins the `needs:` entry and that
   `if:` shape; a script test requires every pattern in
   `.github/perf-det-paths.txt` and every path the old filter listed to give
   `true`, and a diff that cannot be read to give a non-zero exit.
6. **The freeze finds the run by job, not by workflow.** `perf_det_freeze.py`
   today lists `actions/workflows/perf-det.yml/runs?head_sha=...&event=pull_request`
   and selects the newest run with `conclusion == success` (`plan`,
   `select_run`). Once the check is a job in the `CI gate` run, no
   `pull_request` run of `perf-det.yml` exists. The lookup becomes: list
   `ci.yml` runs for the head SHA with `event=pull_request`, newest first,
   read each run's jobs, and take the first whose job `perf-det / Exact work
   counts` has conclusion `success`; the artifact `perf-det-counts` is then
   downloaded from that run. The success test stays per job, so a run red
   elsewhere still freezes a green perf-det.

## Consequences

- The context name changes. Nothing requires `perf-det` by name: of the two
  rulesets, "main" (active) carries only deletion and non-fast-forward rules,
  and "main: CI gate required" requires only `CI gate`. That second ruleset
  is in evaluate mode, not active, so today the gate is enforced by the merge
  bar and not by GitHub; this ADR does not change that. The readers of the old name are
  `scripts/perf_det_freeze.py` (`WORKFLOW`, `select_run`) and its tests
  `scripts/tests/test_perf_det_freeze.py`, the message texts of
  `perf_det_compare.py` ("once its perf-det check is green"), the gates row
  "Exact work counts", the claims lines naming it (it stops being "report
  only"), and the AGENTS.md hard-gate entry. The cadence red-streak script
  names no perf-det workflow and `perf-det.yml` has no `schedule:`, so it is
  unaffected. The implementation change updates each reader in the same pull
  request.
- A perf-det red now holds a pull request at the gate, not at review. The
  label path is unchanged: a maintainer's `perf-det-regression-approved`,
  plus the `perf-det-regression` environment, still turns a worse baseline
  green. A re-run of the failed job re-reads the approval.
- A ready pull request that touches a perf-det path takes up to 17 minutes
  longer to see `CI gate` open when perf-det is the longest job; the `Test`
  shards run in parallel, median 14 minutes, so the gate rarely waits longer
  than today.
- `perf-det.yml` has two triggers (`workflow_call`, `push` to `main`). A
  `pull_request` event no longer starts a run of it.

## Later references

Three accepted ADRs are touched, each by a **Later references** note naming
this one, written in the pull request that implements it (a note before
acceptance would record a decision not yet taken):

- [ADR-0976](./0976-one-aggregate-ci-gate-check.md): its line that jobs of
  other workflows stay separate contexts no longer holds for perf-det.
- [ADR-1006](./1006-the-perf-det-re-freeze-reads-the-pull-requests-own-counts-and-runs-none-of-its-code.md):
  the freeze finds the run by job (decision 6).
- [ADR-1029](./1029-push-to-main-rechecks-only-what-a-merge-can-break-and-the-full-matrix-runs-hourly.md):
  "the perf-det gates keep their triggers" holds for the `main` push; the
  pull-request trigger moves into `ci.yml`.

## Alternatives rejected

- **Make the separate `perf-det` check a second required context.** Its
  workflow is path-filtered, so on a pull request that touches no perf-det
  path it never reports and the required context waits forever; ADR-0976
  rejected that shape.
- **Copy the job into `ci.yml`.** Two copies of the measuring job and its
  gate steps, and a second copy of the path list.
- **A `ci.yml` job that polls for the `perf-det` check.** The gate would
  depend on timing and on a context name, with a sleep loop in the one file a
  ruleset protects.

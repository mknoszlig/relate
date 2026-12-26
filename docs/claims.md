# What Relate claims, and what backs each claim

One page per claim set: what a user may rely on, which check proves it, and
what is deliberately not claimed. It is hand-written and guarded: `cargo
xtask check-claims` (a row of `check-guards`) fails when a cited gate is not
a row of [`verification-gates.md`](testing/verification-gates.md), when a
cited ADR does not exist or has another status than the one printed, when a
live gate is cited nowhere, when a block lacks one of its three headings, or
when a row of the not-backed table has no explicit disposition. The guard
checks that the citations exist, never that they still prove the claim; a
gate that stopped checking its claim surfaces through the gate-change report.

Citation syntax (what the guard reads): a gate is cited by its row name in
square brackets after `gate:`, an ADR as `ADR-NNNN` and its status, a test by
its path after `test:`; the guard resolves each against the repository. A
claim whose only backing is a test is listed in section 1 as tests only.

## 1. Claims not backed by a gate

Ranked by how much a user would be hurt by believing the claim. Every row
carries a disposition: **open** (a gate is wanted, owner decision pending),
**tests only** (stated, no gate planned), or **partly backed** (the gate that
exists is cited, the rest is open).

| # | Claim as a user would read it | What exists | Not backed because | Disposition |
| --- | --- | --- | --- | --- |
| U1 | Safe mode refuses label-less creates, unbounded reads and unfiltered whole-store writes ([ADR-0477 accepted], [ADR-0849 accepted], [ADR-1009 accepted]). | [gate: Safe mode matrix] runs a 291-statement matrix and a TCK invariance sample; [test: relate/relate-front/src/validate/safe_mode_tests.rs]; [test: relate/relate/tests/integration/privilege_write_path_matrix.rs] pins what every read-only mode refuses per write path. | The matrix is a checked-in list, not a bypass corpus: shapes nobody listed are unchecked, and the privilege matrix is a test, not a gate row. | partly backed |
| U2 | Constraints (unique, existence, key, type) hold at commit; an unacceptable write never becomes durable ([ADR-0439 accepted], [ADR-0450 proposed]). | [gate: Constraint write paths] (every kind against every write path and every breaking statement); [test: relate/relate/tests/integration/unique_constraint_write_time.rs]. | The matrix is single-writer; constraint behaviour under concurrent writers rests on first-committer-wins at the entity level, with no constraint-specific proof. | partly backed |
| U3 | A committed write survives `kill -9` and power loss in every durability mode ([ADR-0077 accepted]). | [gate: Crash model]; the follower and writer lanes run on demand ([gate: Jepsen follower lane]). | Per-mode loss bounds and power-off run only on demand; the nightly lane covers `full` and the other modes are dispatch-only; acknowledge-after-barrier in `full` is unmodelled (INV-DUR-3); a zero-filled WAL tail still refuses the open. | open |
| U4 | Snapshot isolation, write skew allowed ([ADR-0994 proposed]). | [test: relate/relate/src/tests/txn.rs]; Elle on demand and a nightly write-skew probe. | The ADR is proposed, strong-session SI is asserted nowhere per PR, and there is no spec. | open |
| U5 | Every surface returns the same rows, metadata and errors as the Rust API (INV-SURF-1). | Per-surface spec docs and tests. Two gates cover a part only: [gate: Identifier round trip] (hostile names through the places that write a name into Cypher, including the MCP schema queries, not result parity) and [gate: Limits documents] (every spec's limits block equals the limits table, not what each surface returns). | No gate runs one scenario set on every surface and compares rows, metadata and errors; the install smoke never opens an older store. Not backed: deferred beyond 2027-01-03; ticketed. | open |
| U6 | Every limit refuses with a typed error at its documented value on every surface. | [gate: Cap boundary tables] pin each declared cap at N and N+1 per layer. | Value depth differs by surface; wasm, the nested-evaluation budget and the `LOAD CSV` byte cap are untabled; the limits registry does not exist ([ADR-0462 proposed], [ADR-0466 proposed], [ADR-0452 proposed]). | open |
| U7 | The planner never changes a query's answer (INV-PLAN-1). | [gate: Metamorphic lane], [gate: Cypher harness], [gate: Query latency]. | Evidence is sampled: no IR verifier or translation validation, and the mutation operators run in no CI lane. | partly backed |
| U8 | Memory per statement is bounded (INV-MEM-1, [ADR-0969 proposed]). | [gate: Memory meter oracle], [gate: Memory flatness], [gate: Memory meter coverage]. | The ADR and the default cap are proposed; nothing checks that every allocation path charges. | partly backed |
| U9 | Open is idempotent; a crash inside open leaves a recoverable store (INV-DUR-2). | [test: relate/relate/tests/integration/recovery_fails_closed.rs], proptests, and [gate: Database crash model] (a kill inside the recovery open of a disk a kill or cut left, in every durability mode). | A kill inside the open is covered over a memory disk only, with two known open defects pinned in the gate; a power cut inside the open, native directories and `.rl` bundles are not covered. | open |
| U10 | Typed errors are never silently swallowed (INV-ERR-1). | Per-site regression tests. | Enforced by review only: no lint, no xtask rule. | tests only |
| U11 | Index seeks never miss a row the predicate accepts (INV-ORD-1). | Example tests of order keys. | No generated property pairs index key order with the evaluator's. | open |
| U12 | Markdown vault stores round-trip without loss. | Codec tests, among them [test: relate/relate-storage/src/codec/markdown/tests/label_keys.rs] (a key value the filename sanitizer changes reads back as written, for the whole sanitizer class drawn from the sanitizer itself). | The recovery properties cover the JSON and Parquet codecs only. | open |

Rows that exist but carry caveats the page repeats: [gate: Query latency] is advisory; [gate: Exact work counts] is report only; [gate: Differential corpus (engine side)] is pending, its ADR accepted and its corpus not built.

## 2. Claim blocks

### Parser and front end
**Claims.** The dialect accepted is the openCypher TCK floor with `CYPHER 25` as the semantic target ([ADR-0002 accepted], [ADR-0056 accepted]). Statement text up to 4 MiB and 500 nesting levels parses without a stack overflow; one level past is refused with a typed syntax error ([ADR-0257 accepted]). A temporal literal is accepted or refused as the manual's and ISO 8601's grammar says, and an accepted one reads the fields the grammar names (the year width, the month and day ranges, the offset bound).
**Backed by.** [gate: Cypher harness] (failing-id ratchet, [ADR-0661 accepted]); [gate: Fuzz smoke (planning work)] ([ADR-0978 accepted], [ADR-0984 accepted]); [gate: wasm host-stack budget] ([ADR-0982 accepted]); [gate: Identifier round trip] (hostile names through every surface); [gate: Temporal grammar recognizer]; [test: relate/relate/src/tests/stack_caps.rs].
**Not claimed.** Error message text (only the TCK error kind is the contract, [ADR-0003 accepted]); GQLSTATUS alignment; that the planning-work bound is wall time rather than allocations per statement byte.

### Planner and rewrites
**Claims.** A rewrite or specialised path returns the general path's result and error outcome (INV-PLAN-1; [ADR-0666 accepted]).
**Backed by.** [gate: Metamorphic lane] ([ADR-0962 accepted]); [gate: Cypher harness]; [gate: Query latency] (answer-checked, advisory); [gate: Loadtest answer audit] and [gate: Bulk loadtest answer audit] for the loadtest and bulk shapes; [gate: Graph-examples reference health] (nightly differential; fails when the reference itself is unhealthy, [ADR-1023 accepted]).
**Not claimed.** Plan quality: latency is advisory. No translation validation; the planner may pick a slow plan that returns the right rows.

### Executor and memory
**Claims.** Non-breaker operators keep peak memory flat as input grows 8x; every allocation that grows with input is charged to the statement meter; a statement past its limit fails with a typed capacity error without partial effect (INV-MEM-1; [ADR-0463 accepted]). A shortest-path read of a hub observes a cancellation within one sampling window plus one batch of relationships ([ADR-0757 accepted]). A write statement's reported counters (nodes, relationships, labels, properties) equal what the store diff shows, including for writes aimed at ids the store does not hold. The engine's equalities agree: wherever `=` decides a pair (no NaN, no `null`, no named-zone datetime), `=`, the `ORDER BY` order and the `DISTINCT`/`GROUP BY` key all call the same two values equal.
**Backed by.** [gate: Memory flatness]; [gate: Memory meter coverage] ([ADR-1051 accepted]); [gate: Memory meter oracle] ([ADR-0969 proposed]); [gate: Exact work counts] ([ADR-0992 accepted]); [gate: Invariant checks] ([ADR-0983 accepted]); [gate: Unchecked invariants lane]; [gate: Value equality laws]; [gate: Write stats against the store diff]; [gate: Hub read cancellation window]; [gate: Open churn peak RSS] (nightly, not a merge gate).
**Not claimed.** A default per-statement cap; that every allocation path charges ([ADR-0555 proposed]).

### Storage, WAL and checkpoints
**Claims.** In `full` mode an acknowledged commit survives a crash; `everysecond` may lose about the last second; `snapshot` keeps only completed checkpoints; `memory` keeps nothing ([ADR-0077 accepted]). Recovery is a function of the durable WAL prefix and fails closed on an undecodable frame ([ADR-0114 accepted], [ADR-0127 accepted]). Stores written by released binaries still open ([ADR-0974 accepted]).
**Backed by.** [gate: Crash model] ([ADR-0966 accepted], [ADR-0985 accepted]); [gate: Database crash model]; [gate: WAL follower state machine] (a follower's batches are bounded, contiguous and monotonic beside the writer); [gate: Golden stores]; [gate: NativeVfs OS faults] (every native-filesystem probe and open against six OS faults: only a real absence reads as absent); [gate: Jepsen follower lane] (dispatch-only; follower reads and convergence); [gate: Jepsen nightly (kill -9, relaxed durability modes, HTTP, write skew)]; [gate: Follower/writer handoff model]; [test: relate/relate/tests/integration/recovery_fails_closed.rs]; [gate: Data-schema perturbation] (seeded schemas through write, checkpoint and reopen).
**Not claimed.** Durability beyond what the OS and disk honour a barrier for. Relaxed-mode loss bounds under power loss are demonstrated, not gated. A zero-filled WAL tail on the active segment refuses the open today.

### Transactions and isolation
**Claims.** Strong-session snapshot isolation; first committer wins; write skew is allowed ([ADR-0994 proposed]). A conflicting commit fails with a write-write conflict and the engine does not retry.
**Backed by.** [test: relate/relate/src/tests/txn.rs]; [test: relate/relate/src/commit/tests/concurrency.rs]; [ADR-0793 accepted] eager-boundary tests.
**Not claimed.** Serializability. No claim on which committer wins. No per-PR history checker.

### Constraints and indexes
**Claims.** Unique, existence, key and type constraints are checked at commit; a violating write is refused whatever shape brought it in (U2).
**Backed by.** [gate: Constraint write paths]; [test: relate/relate/tests/integration/existence_constraint_commit_deferred.rs]; [test: relate/relate/tests/integration/index_constraint_coexistence.rs].
**Not claimed.** Behaviour under concurrent writers beyond first-committer-wins; index seeks as a property (U11).

### Surfaces
**Claims.** Each `docs/api/<surface>/spec.md` is the contract; the public Rust and C ABI surface changes only through a reviewed semver or ABI diff ([ADR-0960 accepted]); releases install and run ([ADR-0967 accepted], [ADR-0970 accepted], [ADR-0971 accepted]); the wasm module refuses at its stack budget and a poisoned module refuses every later call ([ADR-0982 accepted]).
**Backed by.** [gate: Public API semver and C ABI diff]; [gate: Release dry-run, per PR]; [gate: Release dry-run, heavy tier]; [gate: wasm host-stack budget]; [gate: wasm dead-module latch]; [gate: Lint (wasm32 target)]; [gate: C ABI fuzz (cargo-fuzz)] ([ADR-0502 accepted], report only).
**Not claimed.** Cross-surface parity (U5). Bolt is a transport, not Neo4j feature parity ([ADR-0057 accepted]).

### Safe mode
**Claims.** With safe mode on, label-less new nodes, unbounded final projections after a `MATCH` and unfiltered whole-store matches feeding a write are refused with a typed `SafeModeViolation` ([ADR-0477 accepted], [ADR-0849 accepted], [ADR-1009 accepted]). It is opt-in and off by default for Python, the C ABI and wasm.
**Backed by.** [gate: Safe mode matrix]; [gate: Safe mode invariance (full)] (on demand); [test: relate/relate/tests/integration/labs680_safe_mode.rs].
**Not claimed.** That it stops a hostile statement: it is a policy for agent-typical shapes with exemption lists. No corpus enumerates the bypass classes (U1).

### Limits
**Claims.** Every cap (query size, nesting, value depth, traversal depth, WAL payload, graph size, per-surface body and message caps) is accepted at N and refused at N+1 with a typed error ([ADR-0257 accepted]).
**Backed by.** [gate: Cap boundary tables]; [gate: wasm host-stack budget] for the wasm construct caps; [gate: Limits documents] (the published limits reference and every spec's limits block equal the limits table, [ADR-0996 accepted]).
**Not claimed.** One limits registry; value-depth parity across surfaces (U6).

### Repository process
**Claims.** The repository's own rules are enforced, not remembered: file length and public-path shape ([gate: Code shape]), unsafe policy ([gate: Unsafe policy]), crate boundaries ([gate: Crate boundaries]), ADR numbering and status ([gate: ADR numbers]), benchmark vocabulary kept out of engine code ([gate: Benchmark vocabulary]), waivers and clones ([gate: Waiver count], [gate: Duplicate code report], [gate: Workspace lints], [gate: Lint (all features)]), workflow and secret hygiene ([gate: zizmor ratchet], [gate: Gitleaks], [gate: Cache saves from the default branch only]), dependency sources and advisories ([gate: Dependency sources], [gate: Advisories introduced by a PR], and every night, for every ecosystem the repository ships, [gate: Dependency advisories, nightly]), the merged tree before a merge ([gate: Pre-merge check]), every push to main ([gate: Main guards], [gate: Main push lane and hourly full run]: the merged tree re-checked in about three minutes, the full matrix hourly), and one aggregate check ([gate: CI gate]), and this page itself ([gate: Claims page]).
**Backed by.** This page and its guard ([ADR-1015 accepted]); the gates cited in the claim; [gate: Gate changes] reports weakening lines; [gate: Invariant registry] and [gate: Process metrics] are records, not checks; [gate: Shard coverage] (every workspace member runs in a test shard); [gate: Cadence red-streak alert] (a scheduled job red for consecutive runs opens an alert); [gate: Mutation lane] (weekly mutation testing of the safe-mode validator and the WAL against a shrink-only list of missed mutants, [ADR-1014 accepted]); [gate: Docs link check] (a README or docs link that 404s or fails DNS fails the PR); [gate: 64-bit atomics from the relate-core seam] (engine code takes 64-bit atomics from the seam, [ADR-1026 accepted]); the nightly advisory scan and its triage rules ([ADR-1041 accepted]).
**Not claimed.** That review catches what no gate checks (U10).

## 3. How the page stays true

The guard checks existence and status. A gate the table lists as pending is
cited with its status printed in the table, never as live. When a gate is
added or removed, the same PR edits this page (the guard fails otherwise for
a live gate nobody cites).

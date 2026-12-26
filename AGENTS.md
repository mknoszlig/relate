# Relate agent contract

> **Not a Relate maintainer?** Read [CONTRIBUTING.md](CONTRIBUTING.md) first.
> Outside contributors can't push or open pull requests here; changes come in
> through GitHub issues. The rest of this file is the maintainer workflow.
> **If a push or pull request is rejected for permissions,** you're helping an
> outside contributor: follow "Have a fix? Put it in an issue" in CONTRIBUTING.md.

**Workspace rename:** the Linear workspace `LABS` is now `REL8` — any old
reference to `LABS-NNNN` means `REL8-NNNN`.

Relate: embedded, in-memory property graph engine. Durable form: fsync'd
local WAL + local Parquet (or JSON) checkpoints. Query contract: openCypher
TCK. Remote access: Bolt. Clients wrap C ABI. Public Rust crate: `relate`
(`relate::Database`).

Rules apply to every change. History never weakens them.

## Non-negotiables

### 1. Decision log

Architecture, storage, protocol, dialect, public-API, or dependency decision
→ ADR in [`docs/adr/`](docs/adr/) **before** implementation. Not ADR-worthy:
stylistic or trivially reversible edits. The authoring reference — vault
form, areas and tags, the CLI workflow, minting and claim proof,
public-record rules, writing guidance — lives in
[`docs/adr-vault.md`](docs/adr-vault.md).

The corpus is a markdown vault
([ADR-0621](docs/adr/0621-adr-markdown-vault.md)): every ADR carries its
metadata as canonical YAML frontmatter and loads as an `:adr` node, and
the vault is the interface to the decision log — ask it as queries (by
area, tag, status, edge, or fulltext over titles and bodies; the recipes
are in [`docs/adr-vault.md`](docs/adr-vault.md)), never mine prose or
list directories for metadata. The vault carries its own committed
schema (`docs/ontology.yaml`, ADR-0649): a copy of `docs/` opens with
the declared keys, vocabulary, indexes and graph type installed. Plain
text tools are the fallback only when the relate CLI is not on PATH,
and for reading one file's full prose once a query has named it.

- **ADRs are public records**: no internal ticket or tracker references,
  no person names, no credentials or unreleased plans
- **No CIP references in PR titles, PR bodies, or code comments**: CIPs
  are internal proposal records, not public references — a PR title,
  PR description, commit message, or code comment never carries a
  `CIP-NNN` number or a CIP-document link. Cite `ADR-NNNN` or describe
  the behavior instead. The `adr-numbers` CI check already enforces the
  added-`docs/adr/` share of this rule
- Status lives in the frontmatter `status:` key; accepted ADRs are
  immutable — a later change is a new ADR plus a **Later references**
  note on the old one
- **An implementation change merges only with its governing ADR
  `accepted`** — the flip to `accepted` (or `superseded`) rides the
  implementation PR or an earlier one. A PR that co-lands code beside an
  ADR it adds lands that ADR already `accepted`, and every `ADR-NNNN`
  an implementation PR's title cites must name an accepted or
  superseded ADR — the `adr-numbers` CI check enforces both forms
  (`--pr-title` in CI); a `proposed` ADR lands alone, ahead of its
  implementation
- Mint a number via `python3 scripts/adr_mint.py` only once the ADR text
  is written and the file lands in the same change; every added ADR
  carries the frontmatter `claim:` mint proof the `adr-numbers` CI check
  requires

### 2. Client-facing documentation

Every public surface ships docs under `docs/api/<surface>/`: `spec.md`
(precise contract: types, errors, lifecycle), `description.md` (purpose,
product fit), `examples/` (runnable).

Surfaces: `rust`, `c`, `cli`, `python`, `javascript`, `java`, `go`, `swift`,
`dotnet`, `bolt`, `http`, `mcp`, `wasm`, `extensions`.

- **Breaking changes to a public interface require human escalation.** Any
  breaking change to a public surface — including return types, signatures,
  error or wire shapes, CLI flags/output, or behavioral contracts — must be
  escalated to the human driver for explicit approval, and explicitly
  pointed out in both the PR description and the governing ADR
- No public function, type, or protocol message ships without spec +
  description + ≥ 1 example. Examples are tests (Rust doctests /
  `examples/` crates, client integration tests, compiled C samples in CI)
- No new client language until the C ABI for that feature is documented.
  Clients wrap C ABI only — no parallel protocol
- Client API change → update
  `surfaces/relate-cli/src/skill/bundle/references/client-<surface>.md`
  same change; new surface → add reference (shared skeleton: install,
  minimal usage, gotchas, spec pointer) + one row in SKILL.md's
  selection-guidance table — BUNDLE_FILES drift-guard test in
  `skill_cmd.rs` enforces listing
- The Python wheel bundles a library skill
  (`surfaces/relate-python/python/relate/.agents/skills/relate/SKILL.md`,
  library-skills.io / Agent Skills format); Python API change → update it
  same change. Same rule for any other surface bundling a library skill
- Result metadata (resolved namespace, query type) stays aligned across
  surfaces: one surface gains a piece → every surface that can expose it
  gets it same change

### 3. CLI usage and flags

Every binary (`[[bin]]`, product or tooling) ships documented **usage** and
a **complete flag table** — same flags, positionals, defaults, env vars as
`--help`, same change as code. Include ≥ 1 copy-paste invocation + env vars
the binary or tests honor (e.g. `RELATE_FULL_DATA`).

| Binary kind | Where |
| --- | --- |
| Product (`relate` — the one product binary, ADR-0368; container `entrypoint`) | `docs/api/<surface>/spec.md` |
| Dataset / load-test | [`docs/datasets.md`](docs/datasets.md) |

Clap binaries: `--help` is generated from clap; `///` comments on args are
`--help` and must match docs. The `relate` CLI parses flags by hand — its
hand-written `--help` is the source of truth and must match docs.

**Commands vs flags, `relate` CLI** (ADR-0069, ADR-0200):

- Exit-after lifecycle verbs = **positional commands**, first argument
  only: `skill install|remove`, `upgrade` (alias `update`), `telemetry
  on|off|status`, `pull`, `push` (ADR-0401), `info`, `lab fs-to-graph`,
  `lab git-to-graph`, `serve` (ADR-0232, ADR-0248; runs until
  SIGINT/SIGTERM; `--mcp stdio` until host closes stdin, ADR-0368). The
  statement-session verb `query [STATEMENT] [--database PATH]` (every
  bundle) runs the engine instead of exiting. Shape: `<verb> [action]
  [--flags]`; full flag tables in `docs/api/cli/spec.md`
- Flags **configure the query-engine run** (output mode, params, storage
  knobs); never encode a lifecycle action. Removed `--skill`/`--agent`
  spellings get no migration hints — generic unknown-flag error
- New flags: double-dash kebab-case only; single-dash (`-json`, `-mode`, …)
  = legacy aliases, not pattern. `-d` = short `--database` (ADR-0200)
- Database path colliding with a command word: reach it via `--database`
  (`relate --database skill`); after `--` the word is a statement
- New commands: singular nouns, `<resource> <action>`, ≤ 1 positional
  (extras → flags). Otherwise follow <https://clig.dev/>

Extension verbs (ADR-0429/0431); `run` and `extension` are reserved words
in every build (ADR-0104):

- `relate run <name> [flags]` dispatches an installed command-kind
  extension — the host parses argv from the manifest flag table, owns the
  store (`-d`/`--database` shared), drives the child's wire
- `relate extension init <name> [--lang sh|py|ts|rust] | install <name>
  [--github REPO@TAG|@SHA] [--url URL] [--from DIR] | list | remove |
  check <dir>` scaffolds and manages packages. Install tiers: signed
  first-party channel; `--github` commit-pinned releases with a per-user
  trust store; `--url`/`--from` trust acts. The scaffold generates the
  language's MCP client glue inline — no published client dependency.
  `check` runs a package directory through the mount's six stages without
  a store

Optional commands = Cargo features in `full` (default), `agent`, `minimal`
bundles (ADR-0104). New CLI capability not in every query run → own
feature, feature-gated tests, matching `--help` + bundle-table updates.

### 4. Test coverage

No behavior without tests.

| Layer | Where |
| --- | --- |
| Unit | next to code (`#[cfg(test)]` / crate `tests/`) |
| Integration | crate `tests/`, `relate/relate/tests/` |
| Cypher contract | openCypher TCK via the spec harness (ADR-0482, ADR-0520, ADR-0661) |
| Client contract | each client's tests against C ABI |
| Persistence | WAL + snapshot roundtrip, Native + Memory VFS |

- `relate/relate` and `surfaces/relate-cli` build their shareable test files
  as one `tests/integration/` binary per crate (one link of the engine, not
  one per file); the rules for when a file must stay its own binary, and for
  adding one, are in
  [`docs/testing/test-binaries.md`](docs/testing/test-binaries.md)

- Language contract lives in the spec harness (ADR-0482, ADR-0661): it
  runs Neo4j's Cypher spec suites against the PR's Python wheel, reports
  coverage per ready PR, and the ADR-0661 gate — a required status check —
  fails a PR on a scenario that main does not already carry as failing: a
  failing-id ratchet against the machine-written baseline in the harness
  repository, the PR run pinned to the baseline's recorded harness revision
  (a fix-N-break-N swap is red; corpus churn never reds an engine PR).
  [`docs/tck/compliance.md`](docs/tck/compliance.md) is the retired pin's
  history and a pointer
- The engine's TCK extension corpus and the CIP-derived eval suite live in
  the harness (ADR-0520); no in-repo allowlist, skip list, or pass claim
- **Plan-shape assertions in `PROFILE` tests.** Every query-engine
  optimization or operator capability ships `PROFILE` plan-shape assertions
  (alongside differential correctness tests) proving that both the base
  query and syntactic perturbations (inline `WHERE` vs clause `WHERE`,
  `OR`/`NOT`/mirrored/2-property predicates, `$param` vs literal, reversed
  direction, 1-hop QPP interior filter) land on the same operator /
  `NodeBytecode` / `ExpandInto` plan and do not silently `Decline` to the
  walker
- Every public API example runs in CI

### Final gates (CI, `.github/workflows/ci.yml`)

- `cargo test -p relate-cli`
- `cargo test -p relate-cli --no-default-features --features agent`
- `cargo test -p relate-cli --no-default-features --features minimal`
- `cargo test -p relate-cli --no-default-features --features serve` (the
  bare-`serve` bundle lane, LABS-628)
- `cargo test -p relate-load`
- `cargo fmt --all --check`
- `cargo clippy --workspace --all-targets --exclude relate-python -- -D warnings`
- `cargo clippy -p relate-cli --all-targets --no-default-features --features agent -- -D warnings`
- `cargo clippy -p relate-cli --all-targets --no-default-features --features minimal -- -D warnings`
- `cargo clippy -p relate-cli --all-targets --no-default-features --features serve -- -D warnings`
  (serve-only items are dead code without a surface feature — a combination
  the other gates never lint; the serve nextest leg stays in the
  cli-bundles lane, LABS-638)

**Verification gates beyond these** (shape ratchet, unsafe policy, API/ABI
diff, crash model, release dry-run, …) are tabled in
[`docs/testing/verification-gates.md`](docs/testing/verification-gates.md):
status, local command, and how to react when red. Run the local ones
before opening a PR (`make verify-local`). A ratchet or allowlist only
shrinks — never add an entry to make a PR pass; a gate you cannot fix is
escalated, never bypassed. A PR that adds or changes a gate updates its row.

### Hard gates you can hit

A failing gate prints its own remediation (rule, fix, escalation); the full
table is [`docs/testing/verification-gates.md`](docs/testing/verification-gates.md).
Never add an allowlist or baseline entry, never apply `api-break-approved`
yourself, never merge over a red gate: escalate to the human driver.

- **Public API semver / C ABI diff** (ADR-0960): keep the API, or add the
  new form beside it. An intended break is escalated; a maintainer applies
  `api-break-approved` after your last push and the PR body and ADR name the
  break.
- **`cargo xtask check-guards`** (shape, unsafe, invariants, vocabulary,
  lint-baseline, boundaries): fix the code; ratchets only shrink, an entry
  that cannot be avoided goes to the human driver.
- **Claims** (`check-claims`): a gate row flipped to `live on main` is cited
  on `docs/claims.md` in the same change; the failure prints the exact line.
- **ADR number check** (ADR-0621): mint with `scripts/adr_mint.py` once the
  text is written; an implementation PR cites only accepted ADRs.
- **Merged-tree check** (`scripts/premerge-check.sh`): rebase onto main, fix
  the code or the test on the branch; no bypass.
- **Cache saves main-only, zizmor, gitleaks, golden stores**: fix the
  workflow, secret or compatibility break; exemptions go through their own
  reviewed change.
- **Release dry-run** (ADR-0967, 0968, 0970, 0971): a manifest, include list or
  sdist that cannot be packaged or installed fails the PR that introduced
  it; fix the packaging, never skip the leg.
- **Shard coverage exemptions** (`.github/scripts/tests/shard-exemptions.txt`,
  checked by `scripts/check_shard_exemptions.py` from the base copy): the
  table only shrinks. Put the crate in a shard list in `.sonic/ci.yml` and
  delete its line; a new line passes only with `shard-exemption-approved`
  from a maintainer other than the author after your last push, never
  yours to apply. The old in-code `EXEMPTED` table never comes back.
- **Job timeouts** (`timeout-minutes` on every CI job): a job past its
  limit shows `cancelled` and "exceeded the maximum execution time"; treat
  it as a hang to investigate and ticket, never raise the limit to pass.
- **Answer audits and matrices** (loadtest/perf-det audits, safe-mode and
  constraint matrices, crash model): a wrong answer is an engine bug, file
  it with the reproduction; a shrink-only list entry is never added to pass.
- **perf-det exact work counts** (`scripts/perf_det_compare.py`, baseline
  `baselines/perf-det-linux-x86_64.json`): a rise in allocations, bytes or
  db_hits of the 30-query suite is fixed in code, a drop is committed by
  dispatching `perf-det-freeze` for the PR and then pushing a new commit so
  the check re-measures; a change to the measuring harness
  (`testing/relate-query-latency/`, `testing/relate-test-support/`,
  `testing/relate-datasets/`, `rust-toolchain.toml`, the setup-rust-ci action,
  `scripts/perf_det_*`, the perf-det workflows) or a worse count passes only
  with `perf-det-regression-approved` from a maintainer other than the author
  after your last push, never yours to apply; never edit the baseline to a
  worse count, and escalate an unexplained base drift instead of loosening.
- **Red scheduled lanes** (`scripts/cadence_red_streak.py`, nightly in
  `background-cadences.yml`): one issue per scheduled job after 3 consecutive
  reds, naming the failing step and the gate rows skipped behind it, closed on
  the next green; a cadence lane's gate steps carry `if: ${{ !cancelled() }}`
  so one red step never silently skips the next, and a timeout is a hang to
  find, never a limit to raise.
- **Graph-examples nightly buffer bound** (ADR-1023,
  `RELATE_GRAPH_EXAMPLES_REFERENCE_MAX_MB`, default 256): bound the statement
  in the corpus when a reference answer exceeds the budget or inconclusive
  statements pass 10% of those that reached the reference; never raise the
  budget or the percentage to pass.
- **Fuzz lock** (`relate/relate/fuzz/Cargo.lock`, checked by
  `scripts/check_fuzz_lock.py`): the open-fuzz lane fuzzes the dependency build
  the product ships, so the lock is a subset of the workspace `Cargo.lock` plus
  the three harness crates; repair it with `--reseed`, never
  `cargo generate-lockfile`, and escalate a reseed that adds any other crate.
- **Main push CI is the fast lane** (ADR-1029): a push to main runs change
  detection, `Main compiles`, `Main guards` and fmt, never cancelled, one run
  per commit; the full matrix runs hourly and a red hourly run files an issue on
  its first red. A change to what main re-checks needs an ADR; a red fast lane
  means the merge broke the tree or a guard (fix forward or revert), a red
  hourly run is bisected from the last green hourly run.

A PR that adds a hard gate, or a limit that can fail another agent's PR,
lands in the same change a line here and a failure message that names the
rule, the fix and the escalation, with a test that the message appears —
never a silent new limit.

## Crate layout

One Cargo workspace, one `Cargo.lock`. Every member directly under exactly
one of four top-level groups (ADR-0103 + the `extensions/` group, ADR-0431 §11):

```
relate/                          the engine
  relate                         public Rust API (`relate::Database`)
  relate-model                   data model types (`CypherValue`)
  relate-parser                  Cypher lexer, parser, AST
  relate-error                   typed engine errors (`EngineError`)
  relate-core                    values, errors, IDs, config
  relate-catalog                 labels, rel types, property keys
  relate-ir                      Planner IR (not the query front-end)
  relate-front                   lowers parser AST → planner IR (ADR-0046)
  relate-planner                 bind + logical plan
  relate-engine-api              traits shared by query and write engines
  relate-executor                in-memory query engine (execution + graph layout)
  relate-write-local             local write engine (log, checkpoint, follow)
  relate-ontology                ontology document model, validation,
                                 serialization (ADR-0227); ontology→graph-type
                                 converter (ADR-0226; document→system_ontologies
                                 mapping not shipped, ADR-0229)
  relate-storage                 VFS, log format, and snapshot codecs the write engines use
  relate-markdown                markdown vault grammar (ADR-0406): frontmatter
                                 parse/emit, wikilinks, sanitization, the YAML
                                 core-schema scalar toolkit; an R7 leaf
                                 (core/model only)
  relate-codec-markdown          the markdown vault folder codec (ADR-0406, ADR-0877),
                                 the built-in relate-storage links; core/model/markdown only (R9)
  relate-splitter                shared statement splitting / input completeness

surfaces/                        adapters of `relate::Database` to users, hosts, integrations
  relate-cli                     Cypher shell (binary `relate`)
  relate-bolt                    Bolt server
  relate-http                    HTTP Query API v2 server (ADR-0232)
  relate-mcp                     MCP (Model Context Protocol) server (ADR-0232)
  relate-auth                    shared generated-token basic auth for network surfaces (ADR-0232)
  relate-serve                   shared accept loop (cap, resilient accept, stacked threads) for network surfaces (ADR-0238)
  relate-python                  Python bindings (pyo3, DB-API)
  relate-ffi                     product C ABI (`relate_*`, JS/Java/Go)
  relate-wasm                    browser bindings (wasm-bindgen)
  relate-formatter               result output formats (table, CSV, JSON, JSONL, recordings, …)
  relate-load                    Neo4j/Aura Query API v2 → CREATE into Database (ADR-0080)
  relate-arrow                   CypherValue ↔ Arrow RecordBatch conversion
  relate-eggs                    hidden REPL dot-command seam + sprite kit for the CLI's `eggs` feature (ADR-0543)
  relate-codec-host              the native hosts' folder codec provider: installed codec
                                 extensions (bridge, child, codec-only registry walk, pins),
                                 the config-dir rule (ADR-0834)
  relate-feedback                the Mixpanel `/track` client, layered telemetry opt-out and
                                 consent record shared by the CLI's usage metrics and
                                 person-consented agent feedback (ADR-0588)

testing/                         conformance, evaluation, datasets, tooling
  relate-datasets                synthetic graphs + loadtest binaries
  relate-test-support            shared test-only helpers (big-stack runner)
  relate-query-latency           graph-benchmark-ldbc query latency suite (ADR-0243)
  xtask                          boundary check (`cargo xtask check-boundaries`) + package check (`cargo xtask check-package`)

extensions/                      first-party extension crates — the child processes of
                                 the extension program (ADR-0431 §11), spawned by the host,
                                 never linked into a product binary
  relate-wire                    the extension mount's shared kit: the bounded reads, the
                                 caps, and the one MCP tool table both surfaces serve
                                 (ADR-0447) — the one extensions-group package a surface links
  relate-fs-to-graph             the fs-to-graph importer child, MCP stdio (ADR-0431 §11)
  relate-git-to-graph            the git-to-graph importer child, MCP stdio (ADR-0431 §11)
  relate-codec-yaml              YAML/JSON span kit for folder codec children: spans,
                                 styled rendering, byte-range edits (ADR-0837)
  relate-storage-codec-structured  the `structured` folder codec child: CSV, line, JSON
                                 and YAML folders via data source mappings (ADR-0863)
```

Crates sit at depth two (`<group>/<crate>/`); package names don't encode
group. Language clients (JS/Java/Go/Swift) under `clients/`; Swift manifest
= repository-root `Package.swift` (ADR-0433).

Dependency rules (ADR-0103), on resolved workspace graph by dep kind:

- **R1** — normal/build deps of `relate/*` → `relate/*` only
- **R2** — dev deps of `relate/*` → `relate/*` or
  `testing/relate-test-support`
- **R3** — normal/build deps of `surfaces/*` → `relate/*`, `surfaces/*`, or
  `extensions/relate-wire` (the one linkable extensions member; importer
  children are spawn-only); dev deps may also target
  `testing/relate-test-support` or any `extensions/*` member (test ties,
  never shipped)
- **R4** — `testing/*` → any workspace package
- **R5** — every member directly under `relate/`, `surfaces/`, `testing/`,
  or `extensions/`
- **R6** — new heavy external dep (large transitive tree, native/C++
  build, networking or async runtime, …) in any `relate/*` crate → own ADR
- **R7** — normal and build deps of `extensions/*` target `relate/*` (the
  engine's leaf crates only — `relate-core`, `relate-model`,
  `relate-markdown`, `relate-error`, `relate-parser`, `relate-splitter`,
  `relate-catalog`; a first-party child carries no `Database`,
  ADR-0430 §6) or `extensions/*`; their dev deps may also target
  `testing/relate-test-support`. A first-party child never links a surface:
  the host is not linkable into a child

- **R9** — normal and build deps of a built-in folder codec crate
  (`relate/relate-codec-markdown`) target `relate/relate-core`,
  `relate/relate-model` and `relate/relate-markdown` only: the codec
  runs in the host's process or behind `relate-codec/1` unchanged

R1–R5, R7 and R9 enforced by `cargo xtask check-boundaries` (CI); R6 = review
rule. Engine never depends on surfaces, extensions, or testing; engine code
needing formatter, loader, binding, or harness moves to a surface or
`relate-test-support`.

## Code-shape rules (stellar prevention, LABS-311)

Recurring stellar findings (135 from the #263/#278/#288/#295 rounds) are
prevented here, not re-caught in review;
`.agents/skills/stellar-review/tools/recurrence.py` tracks the recurrence
rate.

- **No silent fallbacks.** No `unwrap_or(Value::Null)`, `filter_map`
  dropping malformed entries, fabricated defaults over invariant-bound
  values — return a typed error or `expect` with an invariant. No
  `panic!`/`unreachable!` beside a handled form of the same failure
- **No shape-sniffing, no stringly-typed discrimination.** Match the typed
  variant (`Error::Capacity`, an enum) — never `eq_ignore_ascii_case("count")`,
  string prefixes, `str | True` sentinels. Add a variant if one is missing
- **One canonical helper per policy.** Before writing a report writer,
  scalar extractor, temp-dir helper, read guard, or frontmatter scan: find
  the existing one and call it. A second copy needs a stated reason
- **Parallel state = bug.** No two tables, literal subsets, or second
  `match` over the same vocabulary — derive one from the other. Never
  split one exhaustive `match` into two glued by `_ =>`
- **No implicit state machines — states and transitions are explicit.**
  Never encode lifecycles, phases, modes, or protocol/iterator/parser states
  as constellations of booleans (`started`, `closed`, `failed`, `exhausted`,
  `in_quote`), paired or phase-gated `Option<T>` fields, or numeric/sentinel
  stage counters. Model them as an explicit `enum` whose variants own the
  state-specific data, with transitions driven by exhaustive `match` so
  illegal or half-applied states are unrepresentable at compile time and
  transitions are directly testable
- **One public path.** Never `pub mod x` + re-export its items; new items
  are `pub(crate)` until a second crate needs them
- **Layering.** Sibling-shared helpers go in the lowest shared module;
  lower-level modules never import up into harnesses
- **Stream rows; never accumulate an unbounded result** (ADR-0555). The
  boundary between executor operators is a pull stream of rows or of
  bounded batches (≤ 1024 rows, default low hundreds) — or a push into the
  consumer's fold — never a `Vec<Row>` that grows with intermediate
  results. A new operator, clause arm or rung returning an unbounded
  `Vec<Row>` is rejected in review. Only declared breakers (unlimited sort,
  `collect`, percentiles, a distinct set, a join build side) may retain
  state proportional to input, and each charges it (ADR-0463) and prefers a
  bounded form (top-k heap, seen-set of keys). Small closed results
  (catalog listings, procedure output, the final page) are exempt. A
  feature that makes memory scale with path or row count instead of
  distinct answers or groups ships a test showing peak memory independent
  of that count
- **`UNWIND` never materializes into a consumer that can fold.** The
  dispatcher parks the generator for every `WITH`/`RETURN` follower
  (`projection_follows`, the one predicate `UNWIND`, `LOAD CSV` and
  `CALL { … }` park by) and the projection decides fold against collect
  from its own once-resolved bounds (`ProjectionClass::folds_feed`); a
  follower with no projection consumes the generated stream directly. A
  path that collects a generated `UNWIND` feed for a folding consumer is a
  regression:
  `relate/relate/tests/integration/order_by_top_k_bounds.rs::
  an_unwind_feed_streams_into_the_window_whatever_the_input_count` fails on
  it (a 2M-row windowed answer refuses under a 16 MiB pool the moment the
  input is held)
- **64-bit atomics come from `relate_core::atomic64`** (ADR-1026). Engine
  code (`relate/*`) never imports `AtomicU64`/`AtomicI64` from
  `std::sync::atomic`: ESP-IDF and other 32-bit-atomics targets have none
  (surfaces and tools are host code and keep std's).
  The seam is std's types on native and wasm32, so it costs nothing there;
  use `try_update`, not the deprecated `fetch_update`
- **No 1k-line creep.** Split before a file crosses 1000 lines (`wc -l`
  every file you grow). Exempt: pinned vendored artifacts byte-identical
  to upstream (e.g.
  `relate/relate-ontology/schema/ontology-graph-spec.schema.json`,
  ADR-0227 §6), and declared frozen reference records — a file whose
  header marks it a verbatim iteration/provenance artifact, not built or
  executed (e.g. `extensions/relate-dungeon/reference/`, LABS-884)
- **Don't re-split a fact.** A centralized fact (alias table, constant) is
  consulted at every use site, never re-derived at one
- **Generalize before specializing (no new executor fast-path rungs).**
  Never add a new bespoke executor fast-path rung unless its ADR explicitly
  answers: (a) why existing composable physical operators (`Scan`,
  `Filter`/`NodeBytecode`, `Expand`, `ExpandInto`, `HashJoin`,
  `SemiMasker`, `Aggregate`) cannot express the query class, and (b) which
  existing bespoke rung(s) it subsumes or deletes. Never add a new
  predicate/expression compiler — every operator consumes `NodeBytecode`
  (ADR-0720) or the general evaluator, never a new `PropCmp`/`BatchPred`
  subset. Adding a specialized kernel requires either retiring an existing
  rung or demonstrating ≥10× speedup on a *class* of queries that
  composable operators cannot express; as each general operator lands,
  schedule a follow-up deletion PR for the bespoke rungs it supersedes
  (driving pattern dispatch rungs down toward 3–4: general morsel pipeline,
  frontier NFA for regular/QPP, shortest-path engine)
- **Specialisations are declared, switchable and differentially tested**
  (ADR-1010). Any path, storage form, rung, constant or threshold that
  fires only for one data shape, schema, name, benchmark query or dataset
  size — in storage, planner or executor — needs an accepted ADR naming
  the general path it shortcuts, an off switch (diagnostic switch read at
  open, cfg or test hook) that runs the general path, and a test that
  requires identical answers on and off over generated data whose schema
  varies (unique names, counts across representation boundaries, types,
  node vs relationship), after WAL and checkpoint reopen for storage
- **Benchmark vocabulary never appears in engine code; benchmarks check
  their answers** (ADR-1010). No property key, label or relationship type
  from a dataset, loadtest or benchmark query as a string literal in
  `relate/*/src` non-test code — the allowlist cites an ADR per term and
  file, and only shrinks. Every loadtest and benchmark checks its results
  (non-empty, non-null, expected aggregates) outside the timed loop
- **Dedup refactors preserve semantics** (kill/reap on deadline, error
  text); doc comments stay attached to their item; `use` blocks ordered

### Prevention distillation loop (LABS-311)

The rules above are loop output, not a fixed list. The nightly recurrence
job (07:00-09:00 Europe/Berlin) histograms every open PR's carried ledger
by checklist id and posts to the distillation tracking issue (#347). A
pattern crossing the **promotion threshold — ≥ 5 findings across ≥ 3 PRs
with a generalizable remedy** → candidate: distill it into one named
imperative rule (like the nine above), get human approval, land it as a
one-line PR here. One-off findings stay checklist items.

### Agent-process anti-patterns

Process, not code shape:

- **Never work around a permission-classifier block — report it.** A tool
  call denied by a classifier or permission guard (auto mode, hook,
  worktree git-guard) ends that line of work: surface the block to the
  human for a decision — never reroute the same action through another
  mechanism (synthetic commits, wrapper tools, subagents) to get past the
  guard. The denial is a human-in-the-loop signal, not an obstacle
- **Keep progressing while any work is unfinished.** A turn never ends on
  a stated next step ("merging next") that was not taken, and a PR never
  waits between turns. Take the next step now: run the merge sequence,
  dispatch the rebase or fix worker, flip when the bar is met. When
  blocked on CI or a background worker, arm a wake-up (a scheduled check
  or a watcher on `gh pr checks`) before ending the turn, so the work
  resumes without a human prompt. Check conflicts early with
  `scripts/premerge-check.sh --pr <PR>`, not after the matrix finishes
- **A CI lane that compiles Rust joins the shared build caches.** Any
  workflow job that builds the engine, directly or through a script
  (`cargo build`, `maturin`, a benchmark harness's `run.sh env`), runs
  `./.github/actions/setup-rust-ci` first (pinned toolchain, mold; sccache is off by default and on only
  where it measurably works;
  [`docs/testing/build-caches.md`](docs/testing/build-caches.md)). A
  cold from-source build in a lane that runs per PR is a finding, not a
  cost of doing business: the SQLite gate spent 12-19 minutes building
  for a 30 s measurement. Before adding a per-PR lane, state in the PR
  what it measures, why per-PR, and its wall-clock budget — and time the
  first run against that budget

- **Every long-running command runs in a timebox.** A gate, test suite,
  bench run, or watcher loop gets an explicit abort budget sized before
  launch — `timeout <N>` around the command, or a deadline check inside
  the loop. A budget that fires (exit 124, a `CUTOFF` stamp) is a red
  result to investigate — a deadlock, a hang, or a wrong-sized run —
  never something to wait out: a suite that can block forever holds a
  runner and a shared box hostage instead of failing, and the budget is
  how a deadlock surfaces as a finding
- **Re-squash via `scripts/re-squash.sh <old-commit> -F <message-file>
  <file>...` only.** Bare `git reset --soft origin/main` is BANNED: it
  keeps the stale *index* (fix rounds silently drop), and when main moved
  the fresh commit's *tree* predates new merges → silently reverts them.
  The script builds the commit in object space off `origin/main` and
  aborts on staged paths outside the intended list or on main-moved
  intended paths — revert-proof by construction. `git commit --amend`
  only for an unpushed single commit
- **After every re-squash, the gate is set equality, not presence:**
  `git diff origin/main HEAD --name-only` must list EXACTLY the intended
  files — nothing more (foreign file = revert of main's work: abort
  BEFORE pushing), nothing less (missing file = dropped fix round)
- **`git add -A` in worktrees traps `.claude/worktrees` gitlinks** —
  stage explicit paths
- **Never anchor file insertion on a `doc-comment + item` pair.**
  Inserting between a `///` block and its fn glues the old doc onto the
  new item and leaves the old fn undocumented. Insert after the anchor's
  full body, or above the doc block as a complete doc+item unit
- **Every Linear ticket: `relate` project + exactly one Area label + one
  Theme label.** Filing via the CLI: `linear issue create` needs BOTH
  `--team <uuid>` (from `linear team list`) and project; comments via
  `linear issue comment create <id> --body "..."`. Area: `engine`,
  `cypher`, `surface`, `cli`, `infra`, `ecosystem`; Theme: `perf`,
  `correctness`, `observability`, `code-health`, `enhancement`,
  `agent-dx`. Bug = its Area + `correctness`; speed = + `perf`. Missing
  label or project = invisible to night-shift queries and dashboards.
  `issue update --labels` REPLACES the label set (no add-label form)
- **Create Linear tickets one at a time, with a read-back — never in a
  loop.** A bulk `linear issue create` loop drifts by one the moment a
  single create returns no parseable id: the retry makes a duplicate and
  every later title, body, label and priority lands on the wrong ticket
  (REL8-3821..3827 shipped with shifted bodies while implementers were
  already dispatched). Take the new identifier from the `url:` line only
  (the output echoes the description, which may quote other `REL8-NNNN`
  ids), never retry blind (search by title for a ticket the failed call
  may have made first), and after each create read the ticket back and
  assert its title and first body line before using the id. After a
  batch, audit every child with one GraphQL query before announcing the
  ids or dispatching work from them
- **A card created in response to a public GitHub issue starts in
  `Triage`** — never Backlog, Todo or Agent Backlog. Triage is the
  owner's intake: the owner decides what leaves it for Todo. The card
  still carries the `relate` project, one Area and one Theme label, and
  the GitHub issue URL attached
- **Compat-automation cards in `Triage` are work to pick up.** The cypher
  compat repo's weekly CIP ledger refresh files `CIP Preview` cards on the
  REL8 team in `Triage` (no project, assignee or parent). An agent working
  in that area takes them up per the compat repo's
  `docs/cip-preview-implementation-process.md`, and before merging any
  change that follows a compat test change confirms the engine is green on
  it: the spec-harness ADR-0661 gate plus the touched crates' suites
- **Frame performance tickets by capability/operator, never by benchmark
  query ID.** Do not file tickets as "Optimize LDBC Q7" or "Make Pokec Q4
  < 50ms" — frame them around the missing operator or planner capability
  (e.g., "Support CSR adjacency intersection (`ExpandInto`) for
  bound-both-ends hops (unblocks Pokec c07, LDBC Q7, cyclic joins)") with
  acceptance criteria requiring both the target query and 3–4 syntactic
  perturbations to stay on the same operator
- **review-tasks issues: always file with status `Agent Backlog`** — the
  work-picking queries and backlog sweeps read that state; anything else
  is invisible to pickers until manually re-stated. `In Progress`/`Done`
  = the worker's lifecycle to drive, never the filer's default
- **Deferred review findings are filed per PR and consolidated per
  hotspot, never one ticket per finding.** A PR's deferred design /
  architecture / code-rot / cleanup-only findings go into ONE
  `review-tasks` ticket (`deferred findings #<PR>`, a `Files:` section,
  one line per finding with its id and `file:line`). Actual defects are
  fixed in the PR, never deferred. A re-reported or already-ticketed finding files nothing.
  **Every deferral ticket has a hotspot umbrella as its Linear parent**
  (`parentId`), never a stand-alone filing. The **umbrella** ticket
  (Agent Backlog, `relate` project, one Area and the `code-health` Theme
  label, a `Files:` section and the merged fix brief) covers one crate
  or sub-crate area, never a span of crates; a structural change that
  crosses crates is owned by the umbrella of the crate that homes the
  new thing, and the consuming crates' umbrellas carry a note and a
  later slice, not a copy of the plan. Filing a deferral: find the open umbrella whose
  `Files:` cover the finding's files and file the ticket as its
  sub-issue; none open → create the umbrella first, then the sub-issue.
  Sub-issues wait for the umbrella's planning pass (next rule), which
  closes them. A new deferral never opens a second umbrella over files an open one
  covers. A Linear issue has one parent: a ticket that already has one is
  flagged, never re-parented silently
- **The umbrella consolidates its inputs; planning drains the review
  backlog, waiting never does.** Deferral tickets, review findings and
  ranking data are *inputs*, not a work queue: they are never worked one
  by one and never pile up as open tickets. Rank umbrellas by change
  frequency × complexity (indentation depth, with its trend), weighted by
  fix-commit count and open deferral count per file or crate; skip an
  area whose files open PRs touch. Planning an umbrella is one pass by a
  strong-tier (Opus-class) planner, read-only against `main`: it
  re-evaluates every input against the tree (HOLDS / STALE / NIT /
  DEFECT, each with `file:line` evidence), clusters the HOLDS findings
  into 2–4 structural problems (a concept modelled twice, parallel state,
  a layering inversion, an oversized module mixing policies), and writes
  the plan into the umbrella's description: per problem the one design
  change that removes it, the findings it subsumes, the PR slices in
  order, and what is skipped and why. Then every input ticket is closed
  as consolidated into the umbrella (a comment naming it); STALE and NIT
  inputs are skipped without comment or follow-up. A DEFECT is never
  buried in the plan: it keeps its own ticket and its own fix. Executors
  work only from the plan, one slice per PR carrying the umbrella's id; a
  slice's own deferred findings are NOT ticketed (they fold into the next
  ranking). The umbrella closes when its last slice has merged and each
  slice's structural premise is verified gone from `main`. Only
  conceptual, architecture, design and code-rot work is planned this way;
  a style nit is never worth a slice
- **Clean up after yourself at merge time.** Every workspace a PR used —
  worktree (`git worktree remove` + branch delete, local + remote),
  scratch clones and experiment dirs, gbuild trees/nodes and the
  feature's gbuild store, build caches (`target/`, shared-target
  caches) — removed at merge, not residue for a later round. A
  workspace with uncommitted changes is never deleted by another
  session — it stays until its owner confirms. `git worktree prune` +
  `git fetch --prune` after, so admin state matches disk

## Toolchain

- MSRV: Rust 1.99, pinned 1.99.1 (ADR-0671). With a local toolchain
  newer than the CI pin, run clippy as `rustup run 1.99.1 cargo clippy …`
  — different versions fire different lints. Sanctioned `-A` allowance
  (`-A deprecated`) covers pre-existing lints in untouched files only,
  never findings in the push's own files
- Edition: 2021
- License: Apache-2.0 (ADR-0055)
- External tools: new external tools for local gates or CI are declared in
  `[workspace.metadata.dev-tools]` in the root `Cargo.toml` (ADR-1052), never
  pinned in a script or workflow alone; `scripts/dev_tools.py get NAME`
  reads the pin, and `make verify-local` has a `tools` gate that checks the
  declared tools are present at their pinned versions

## Branching and pull requests

- **Always work from a worktree on a fresh branch.** No change is made in
  the main checkout: every task — feature, fix, docs, config — starts with
  `git worktree add <dir> -b <branch> origin/main` (or the appropriate
  stacked base), works and commits there, and PRs from there. The main
  checkout stays on `main` and clean, for reading and coordination only;
  it never carries a working diff or a task branch
- **Every PR carries a title and body from the repo template** —
  [`docs/pr-descriptions.md`](docs/pr-descriptions.md): conventional-commit
  title matching the squashed commit's subject, classification-first
  summary, per-change bullets, user-facing impact + example only when
  user-facing, and verification evidence naming what actually ran. The
  body describes the final squashed diff — re-check it after every
  re-squash
- **A user-facing change lands its changelog fragment in the same PR —
  a new `.changes/<PR-number>-<slug>.md` file, never a CHANGELOG.md
  edit** (ADR-0627): every PR editing the same `[Unreleased]` lines
  conflicted with every other, so entries queue as one fragment per PR
  and the release cut collects them into the version section and clears
  the directory (format: `.changes/README.md`). CI refuses any
  CHANGELOG.md diff in a PR (`scripts/check_changelog_placement.py`, in
  the Changelog placement job; `changelog-repair` is the one labeled
  escape, for correcting the published record), validates the fragment
  pool (`scripts/changes_collect.py --check`), and warns when a kept
  *User-facing impact* section adds no fragment
  (`scripts/check_changelog_presence.py` — advisory, reviewer judgment
  stays in charge). An empty *User-facing impact* means no entry — the
  changelog is curated, not an audit log. Notable but not user-facing
  (tooling migrations, consolidation campaigns, baseline policy) files a
  `### Notes` block in its fragment instead — it rides the collection
  into the released section as maintainer record, and the release-notes
  generator treats it as Internal-rollup source only, never as
  release-notes material
- **Credit the reporter** (ADR-1016) — there are no outside pull requests,
  so a report is the contribution, and two things recognise it:
  - **Release notes, automatic.** The release-notes run ends with a
    `## Thank you to our reporters` block (how many issues, how many
    people, `@handle: #N` per person), built by
    `.github/scripts/release-notes-thanks.sh` from issues **closed as
    completed** between the previous tag and this one. So close a fixed
    issue as *completed* and a declined or duplicate one as *not planned*
    — the close reason is the whole input. `.github/release-notes-thanks-exclude.txt`
    lists who is never credited: add a new maintainer there, and a reporter
    who asks (in their issue) not to be named
  - **`Co-authored-by`, by judgment.** When the reporter supplied the
    diff, the failing test or the root cause the fix is built on, the
    fixing PR's squashed commit carries
    `Co-authored-by: <name> <<id>+<login>@users.noreply.github.com>`
    (`gh api users/<login> -q .id` for the id). A report that only
    described the symptom is credited in the notes, not in a trailer.
    Never invent an email address
- **Read the `changelog:` label before merging** — the pr-classify Action
  labels every PR (drafts included) `changelog:none|internal|user-facing`
  from the diff itself, the same three-way split as the fragment kinds
  above. Before a merge, read it and reconcile: `changelog:user-facing`
  with no `.changes/` fragment (or an empty *User-facing impact*) means
  file the fragment first; `changelog:internal` on a notable change means
  the `### Notes` fragment; `changelog:none` needs none. The label is a
  recommendation, not a gate — a disagreement is resolved before the flip:
  re-read the diff, then either match the fragment to the label or say on
  the PR why the label is wrong. The pre-merge pass and the CI changelog
  jobs stay in charge of enforcement. The labels are model reads of
  untrusted PR text — advisory by construction; the merging agent
  verifies against the diff, never the label alone

## Merge bar and review-loop bounds

- **Fix before merge: blocker / critical / high findings, and medium
  findings that are bugs** (wrong result, crash, leak, data loss, security
  hole, broken contract or gate) from any review bot. **Defer the rest** —
  nits, lows, and medium findings that are pure cleanup the change does not
  require (naming, duplication, structure, comment or doc polish) — batch
  them into the PR's one `review-tasks` Linear issue (Agent Backlog, with a
  `Files:` section; see the deferral and hotspot-umbrella rules above) and
  merge without them; never block a security or feature PR on polish
- **Bound the loop.** A round that only re-reports stale entries or
  repeats an already-ticketed class ends the loop: land the PR — target
  hours, not days
- **Small PRs by default.** One concern per PR; slice follow-ups into
  their own tickets — `main` moves fast
- **When history becomes un-rebasable, squash onto fresh `main`:** `git
  diff <merge-base> <head>` + `git apply --3way` on current `main`, then
  hand-port the restructured files — one commit, one pass
- **Rebase only when it pays.** Rebase when what landed on `main` since
  the fork conflicts or would balloon the review diff, otherwise stay —
  a green head over a moved base merges cleanly (trial: `git merge-tree
  <base-of-head> origin/main <head>`). Skip docs-only /
  `AGENTS.md`-only advances
- **The merge bar is the merged tree, not the head.** CI on a pull
  request builds the head commit; the commit that lands is the head
  applied to `main` as it is at merge time, and the two differ whenever
  the branch and `main` have both touched a file. A rename is the sharp
  case: the branch's hunks rename every occurrence it forked with,
  `main`'s newer copy of the file keeps mentions in regions the hunks
  never reach, the merge is textually clean, and the definition the
  branch deleted is gone — nothing conflicts, nothing compiles, and the
  head's green checks say nothing. Before merging, run
  `scripts/premerge-check.sh --pr <PR>`: it decides the merge with
  `merge-tree`, exports that exact tree, and type-checks it. A conflict
  is reported as a conflict; a tree that merges and does not compile is
  the case it exists for. Rebase onto current `main` first when it pays
  (above), so the checked tree is the merged one
- **Safety capabilities are declarative.** Statement-shape guardrails and
  read-only scope are selected through one registry (LABS-703; the
  `PreviewFeatures` seam, relate-core/src/preview/mod.rs) so
  levels/profiles need no new machinery. Implementation limits (nesting
  depths, size caps, literal ranges) are not in that registry: each is a
  row of the one limits table, `relate-model/src/limits.rs` (ADR-0996), and
  a new limit constant is a new row there, never a constant elsewhere
- **Rebase, never merge.** Branches stay linear: `git rebase <base>`,
  never `git merge <base>` — merge commits break GitHub's stacked-PR
  tooling and create conflicts the stack UI cannot resolve
- **Local reviews run on the cheapest model tier that follows a checklist
  against a pre-digested brief** (stellar-review SKILL.md model-tier
  rule); reserve strong models for judgment-heavy work. Per-pass
  override: `STELLAR_MODEL_*` env vars (ADR-0302)
- **Run local gates in parallel — 8-16 cores.** fmt + clippy + per-crate
  suites as concurrent background shells; per-invocation `--target-dir`
  or sequential retry resolves cargo lock contention. Hint for long,
  large one-shot runs (the full gate matrix, workspace clippy plus
  every bundle lane, a fresh `--target-dir`): `CARGO_INCREMENTAL=0`
  keeps `target/debug/incremental` from growing by tens of GiB, and
  those runs reuse nothing from it anyway. It does not suit an
  edit-compile loop, where incremental is what keeps rebuilds of a big
  crate fast. Toggling it rebuilds the workspace crates once, and
  `target/debug/incremental` is always safe to delete when disk runs
  low
- **Squash to one commit before opening a PR; re-squash fix rounds into
  it** — one squashed commit rebases once, multi-commit PRs re-conflict
  commit-by-commit. Fix on an unpushed single commit = `git commit
  --amend`; everything else = the re-squash recipe above. Stack large
  work streams from the first branch (`main → b1 → b2 → …`, each PR
  `--base` its predecessor); `gh stack` maintains the cascade
- **Use gbuild for larger features** — a feature decomposing into
  multiple nodes or spanning multiple PRs goes through the gbuild plugin,
  not one hand-rolled branch; small changes go on a single branch
  straight. Loop: `plan` → `run` → `review` → `pr`. gbuild is an external
  Claude Code plugin, not shipped in this repository; install it with
  `claude plugin marketplace add oskarhane/oskars.ai` then
  `claude plugin install gbuild@oskars.ai`. Without it, plan the same way by
  hand: list the pieces and their order in the first PR's description, and
  stack one small PR per piece (`gh stack`, above)
  - `/gbuild:plan <feature>` — chart the plan as a dependency graph in
    the Relate store: nodes with typed `INPUT`/`OUTPUT` fields +
    **mandatory concrete acceptance** (checkable by a fresh context),
    edges passing the cut test (`DEPENDS_ON` exactly when a node reads
    another's output). Feature branch in its own worktree; plan, don't
    do — even `research` nodes are charted, not run. `--add
    "<requirement>"` reopens with a delta
  - `/gbuild:run <feature>` — execute wave by wave: ready nodes
    dispatched concurrently, file-touching nodes in own worktrees, each
    reviewed by `gbuild-reviewer` against its acceptance before merging.
    Main context only; the store is the only writer and the memory —
    re-invoke `run` to resume
  - `/gbuild:review <feature>` — end-of-feature audit (`gbuild-auditor`)
    of the **accumulated diff**: abstraction quality, file size,
    spaghetti growth, cross-node duplication. Issues → `plan --add
    "<fix>"` + `run`; clean → `pr`
  - `/gbuild:pr` — push, open the PR, watch CI, auto-reopen + re-run on
    failed checks
  - `/gbuild:status <feature>` — frontier, blocked, in-flight, verdicts,
    cluster shapes
- **The PR cycle is one loop, in this order: draft → review → fix →
  defer → flip → watch → review → fix → defer → merge.** Draft runs the
  fast gate and the three bot reviews; every blocker / critical / high
  finding, and every medium that is a bug, is fixed in the same squashed
  commit; nits, lows and cleanup-only mediums are deferred to a
  `review-tasks` ticket (Agent Backlog); the clean fast gate is the flip
  signal; the full matrix is watched round by round, newest findings
  first, repeating fix/defer until it is clean; a clean matrix is the
  merge signal. **The flip and the merge are separate authorizations** —
  the flip carries no merge permission, and the merge needs the explicit
  per-PR instruction below
- **Open every PR as draft.** Drafts run the fast gate only — clippy,
  lint, the draft smoke lane (8 light crates' unit suites on a warm
  shared cache), three opencode reviews (code/stellar, security, rust).
  The full matrix (OS sweeps, Bolt
  driver smokes, corpus, feature bundles, loadtest gates,
  clients, WASM/site) runs only when ready. **A clean fast gate is the
  agent's own flip signal: mark the PR ready then** — the flip starts the
  full matrix and authorizes nothing beyond it (which workflows
  trigger on a PR and how each treats drafts:
  [`docs/testing/pr-checks.md`](docs/testing/pr-checks.md))
- **Catch findings locally first** — local gates are cheaper and faster
  than any CI round. Run the stellar round through its one entry point,
  `.github/scripts/stellar-prep.sh local [--quick] [PR_NUMBER]` (no PR →
  round-1 against unpushed commits), plus the touched crates' test
  suites, **before the push that opens the PR**. **The full round
  (carried ledger + dependency expansion + sharded briefs) is
  the mandatory pre-PR gate, not optional** — it reviews approximately
  what CI's round will judge; fix what the passes find so CI's stellar
  round confirms instead of discovering. `--quick` (delta-only scope,
  one shard per pass) is a mid-work pre-filter, never a substitute: a
  clean quick round does NOT predict a clean CI round; a clean full
  round is the best local predictor of CI's verdict (still not
  identical — CI pins pass models via `STELLAR_MODEL_*` secrets; full
  option table: stellar-review SKILL.md Step 0). **Once the PR is
  open, skip local stellar rounds**: CI's round reviews every push, so
  a fix round runs the touched crates' tests and the lint gates, pushes,
  and answers CI's findings
- **After pushing a draft, watch checks in ~10-minute loops**: read new
  review findings, fix in the same squashed commit, re-push, repeat
  until the fast gate is clean
- **Read review comments incrementally, newest first** — only the latest
  round is current. `python3 scripts/pr_review_digest.py <PR>
  [--since-id ID]` prints comments newest first with `superseded`
  markers; the `last-comment-id` footer feeds the next `--since-id`. A
  finding covered by a newer round's "still open" list is done
- **The stellar ledger re-reports resolved findings verbatim on later
  heads.** Before churning code on a re-reported finding, verify the
  premise against the tree (grep the symbol, count claimed call sites);
  stale → state the evidence on the PR, don't change code. rust-review
  and security-review re-reports are real. Deliberately deferred
  findings (reason stated on the PR) → `review-tasks` Linear issue
  (status `Agent Backlog`) with a `Files:` section naming the scope —
  the nightly worker fetches explicit-scope tickets first and skips
  tickets naming no workspace path (LABS-684)
- **Review unit = changed area, not whole file.** A touched file pulls
  only its *changed* functions into review scope; surrounding untouched
  code = context. `ledger.py scope` anchors units to the diff's changed
  line ranges and pass briefs carry the changed-unit list
- **`agent-backlog-autopilot` is the one sanctioned self-merging agent.**
  The skill at `.agents/skills/agent-backlog-autopilot/SKILL.md` carries
  standing, invocation-gated authorization to drive one LABS
  agent-backlog card end to end and squash-merge its own PR. Bounds:
  unlike the general cycle, this agent leaves the ready flip to the
  human — it is the one agent whose flip is not its own; steering inputs
  bounded to CI
  results, the three bot reviews, and invoking the human; a diff
  touching anything CI executes or gates on, auth, dependency
  manifests, or agent-instruction surfaces is never self-merged. The
  skill file is the full contract — no other surface grants merge
  authority
- **Before any push**: build, run tests, `cargo fmt --all --check`, and
  the FULL workspace lint — `cargo clippy --workspace --all-targets
  --exclude relate-python -- -D warnings` — never a `-p <crate>` subset
  as gate (crate-scoped runs build deps without linting them). Warm,
  the workspace run is cheap and is the exact CI command. The
  publish-closure check — `scripts/check-package.sh` — packages the
  property-store seam crates so an unversioned dependency (the Vortex fork)
  cannot leak into a published manifest

## Agent tooling notes

- **gh GraphQL variables**: each `-f name=value` maps to a variable
  literally named `name` — flag name must equal the declared variable
  (`mutation($t:ID!)` needs `-f t=<id>`; mismatch fails per-call in
  stderr only)
- **Cross-session messaging**: a `SendMessage` invoke loaded via
  ToolSearch fails to fire → dispatch through `tool_use_tool` (same tool,
  same arguments) or fall back to an external channel (PR comment via
  `gh`). Direct invokes of ToolSearch-deferred tools can silently drop
  in routed sessions (claude-code#103057)
- **Shared `CARGO_TARGET_DIR` & `xtask`**: `testing/xtask/src/main.rs`
  bakes `CARGO_MANIFEST_DIR` at compile time — after removing a worktree
  that shared `CARGO_TARGET_DIR`, run `cargo clean -p xtask` before
  `cargo xtask check-boundaries`. Never build a foreign checkout against
  a feature worktree's shared `CARGO_TARGET_DIR` (artifact mtimes poison
  incremental rebuilds)

## Surface and client gotchas

- **Go vendored header**: `clients/go/include/relate.h` is a byte-equal
  vendored copy of `surfaces/relate-ffi/include/relate.h`, enforced by
  `clients/go/header_test.go`; update both in the same change
- **Swift XCFramework**: `clients/swift` links a prebuilt XCFramework
  (`Package.swift`, built by `scripts/build-xcframework.sh`); new C ABI
  `relate_*` symbols need an XCFramework rebuild before Swift can wrap
  them
- **.NET `[LibraryImport]` byte buffers**: `[LibraryImport]`
  (`clients/dotnet/src/Relate.Net/Interop/NativeMethods.cs`) marshals
  `ReadOnlySpan<byte>` as a bare pointer and drops a paired length
  parameter, segfaulting at call time — declare C ABI `(ptr, len)` pairs
  as `byte*` + `nuint` with manual `fixed` pinning and
  `len == 0 ? null : p`
- **.NET xUnit `[InlineData]` + lone surrogates**: ECMA-335 attribute
  blobs serialize string arguments as UTF-8, silently replacing lone
  surrogates with U+FFFD and deduping rows — pass lone-surrogate test
  data via method-body literals or `[MemberData]`/`TheoryData`
- **WASM `JsString` boundary**: `wasm-bindgen` encodes `&str`/`String`
  arguments via `TextEncoder` (replacing lone surrogates with U+FFFD)
  before Rust runs; validate raw JS strings in
  `surfaces/relate-wasm/src/bindings.rs` with `js_sys::JsString` +
  `is_valid_utf16()` (and thread new engine `OpenOptions` fields through
  `surfaces/relate-wasm/src/open_options.rs`)

## The cookbook

The cookbook's recipes, their tests, and the `/cookbook/` pages live in
the relate-web repository (ADR-0528), which runs every recipe against the
WASM bundle it ships. Nothing here builds or tests them. Keep the WASM
`renderResult` export and `relate_formatter::recording` stable: a change to
the recording format changes every recipe's recorded results there.

## How to investigate a slow query

Target = query-latency suite (ADR-0243, ADR-0244): 30 graph-benchmark-ldbc
queries at SF0.1, timed and answer-checked, with an in-process sampling
profiler. Loop: [`docs/testing/query-latency.md`](docs/testing/query-latency.md)
— `cargo run --release -p relate-query-latency -- run --qids N
--min-time 5` for p50, `make query-latency-profile QID=N` for the
profile, one hypothesis per change, and the full SF0.1 suite (+ SF1 when
the effect grows with size) before the PR. Always check syntactic
perturbations and cliff ratios (inline `WHERE` vs clause `WHERE`,
`OR`/`NOT`/mirrored/2-property predicates, `$param` vs literal, reversed
direction) alongside headline p50 latency so an optimization never trades
a 2× headline win for a 500× syntactic cliff.

## Cypher dialect

Preview Cypher features (accepted into CIP, not yet in the pinned dialect
floor) gate behind the preview opt-in, resolved once at `Database::open`
as the union of three additive sources (ADR-0371, ADR-0719):
`RELATE_PREVIEW` (comma-separated kebab-case names; the machine's local
extra), the store-committed `relate.yaml` `preview:` list (the store's
client contract — any directory store, or in-band inside a `.rl` bundle:
every publish/clone carries the file's exact bytes into the destination
it creates, and a writable open imports a `relate.yaml` beside the
bundle in-band and renames it `relate.loaded.yaml` (an empty one
clears); the engine never edits the file; an unknown key or format
version refuses the open naming the file, while an unknown preview
feature name warns and is ignored (ADR-0931)), and the typed
`OpenOptions.preview` field, carried as the CLI `--preview NAME[,NAME]`
flag, the Python `preview=` kwarg and the wasm open parameter (the only
source a wasm host has). Unset, empty, or
absent disables all; an unknown preview feature name warns and is
ignored across all sources (ADR-0931; valid names in the same list still
take effect); no
runtime surface reads or writes the set afterwards (`SHOW SETTINGS`
reports the resolved rows, each preview row's description naming the
sources that enabled it); a gated feature invoked while disabled
fails with the authored `preview feature '<name>' is not enabled: set
RELATE_PREVIEW=<name>` error. The registry (`relate-core/src/preview.rs`)
is the single feature-name table — a feature PR adds its row there and
gates at the parse/dispatch point. Only syntax-extending features gate
(additive function names don't); ADR-0497's name-admission gates are the
recorded exception, and its taxonomy records the three gate-location
exceptions. The `db.ontology.*` procedure family (feature name
`ontology`) is one of them: it gates at procedure dispatch (ADR-0378),
tracking a non-final external spec — while off, every call fails with the
authored `semantic error: SemanticError: preview feature 'ontology' is not
enabled: set RELATE_PREVIEW=ontology` error and `SHOW PROCEDURES` omits
the four rows; on, the rows are listed and callable. The opt-in does not
touch namespace visibility (ADR-0830).

Name gates hide a name, not a syntax: while off, a call fails with the
registry's ordinary `UnknownFunction` rejection (42N48) and `SHOW
FUNCTIONS` lists no row — never the authored preview error, which would
advertise a name the catalogue must not list. A gated syntax or procedure
family fails closed with the authored preview error unless the opt-in is
set.

Query front-end = **Relate's parser** via `relate-front` (ADR-0046); the
historical planner-IR parser is diagnostic-only
(`RELATE_PARSER=planner-ir`). The pattern engines carry the same
diagnostic-switch shape: `RELATE_PATTERN_ENGINE=auto|nfa|walk`
(ADR-0519), read once at `Database::open` — unset/empty/`auto` routes as
today, `nfa` forces the frontier NFA rung (ADR-0478) onto every
frontier-compilable clause, `walk` stands the traversal kernels down to
the per-row walker; an unknown value fails the open naming the three.
Diagnostic-only, never Cypher syntax; it dies with the old engines.
The openCypher TCK = language **floor**
(ADR-0056), measured by the spec harness: its `tck` suite is the upstream
TCK synced from Neo4j's compatibility-spec-suite, reported on every ready
PR with the ADR-0482 bands and gated on failing-id regressions by the
ADR-0661 ratchet (a scenario main does not already carry as failing is
red). The in-repo pinned 2024.3 corpus, its allowlist and its
3892-of-3892 claim are retired (ADR-0520).
The CIP-derived eval suite = **stretch** (the harness's `cip-eval` suite;
its failing backlog never blocks a PR, while a currently-passing scenario
newly failing is a red regression like any other, ADR-0661).

Database administration (ADR-0116): every store has three fixed namespaces
— `neo4j`, `system` and the hidden `system_ontologies`; `USE` routes the statement,
unknown name fails (42N00). Supported commands = `SHOW DATABASE[S]`, `SHOW
DEFAULT/HOME DATABASE`, `SHOW SETTINGS`, `ALTER DATABASE … SET DEFAULT
LANGUAGE` only —
everything else (`CREATE`/`DROP`/`ALTER DATABASE` otherwise,
`START`/`STOP`, aliases, composite forms) fails 51N27. A fixed namespace
is listed or hidden — one table in relate-core/src/namespace.rs
(ADR-0830). `system_ontologies` is hidden always, whatever the preview
set: `SHOW DATABASES` lists the two CE rows, and `USE`, session connect,
`set_namespace`, `ALTER DATABASE` and every surface's namespace input
treat the name as unknown (42N00); it has no element-id segment. The store
keeps its durable catalog entry; the stored ontology document is reachable
only via `db.ontology.*` procedures on `neo4j`, and no graph is derived
from it. `SHOW ROLES/SERVERS/USERS` stays out of the merge gate
unless a later ADR brings it back. Bolt = transport (ADR-0057), not Neo4j
feature parity.

## Baseline loadtests

Loadtests frozen under `baselines/` = merge gate (ADR-0046). All baseline
fraud, identity, checkpoint and memory-shape runs use the predefined
baseline environment (ADR-0070): `make fraud-loadtest`, `make
identity-loadtest`, `make fraud-checkpoint`, `make memory-shape-loadtest`,
or `make baseline-loadtests` — compiled in `rust:1.99-bookworm`, run in
`debian:bookworm-slim`, 2 vCPUs, 2 GB RAM (`memory-shape` same caps,
`MEMORY_SHAPE_MEMORY` default `2g`, ADR-0289). Every image-built lane
builds from the one `Dockerfile.baseline`, parameterised by its bin list,
cargo-cache id and entrypoint (ADR-0495). Env knobs: `LOGICAL_MB` (default
32) sizes each shape; `ATTRIBUTES` (default 1) integer properties per node;
`TEXT_INDEXES`, `POINT_INDEXES`, `RANGE_INDEXES` (each default 0) indexed
attributes per node. Never freeze or gate-compare host-native `cargo run`
reports; `BASELINE_ENV=host` = debug escape only — `make
baseline-loadtests` refuses it.

Committed envelopes are CI-owned (ADR-0071): dispatch
`.github/workflows/create-loadtest-baselines.yml` on `ubuntu-24.04`; it
opens a PR with the envelopes (no push to `main`). The dispatch `runner`
input = the BARE runner label (`linux-4-core-x86`), never the class string
— the workflow composes the class itself; a full class string requests a
nonexistent label and queues silently for hours. Local `make
baseline-loadtests` writes `target/` envelopes only unless
`BASELINE_FREEZE_SOURCE=ci`. Every report carries its `environment` class;
CI `loadtest-baselines` hard-fails on class mismatch (`INCOMPATIBLE`).
Local `make gate` / `make compare-loadtests` skip ops/s and p99 on mismatch
but still require `errors == 0` and logical bytes. `memory-shape-loadtest`
(ADR-0289) is not in the CI compare set — the CI job runs and reports
fraud + identity only; the local target + freeze workflow remain,
re-entry = future decision.

The baseline images are **digest-pinned in one home**,
`scripts/baseline-env.sh` (REL8-2081; read a pin by name with
`baseline-env.sh --print-image build|run`): every lane path takes the pair
from there, no other file spells an image reference, and the run image
carries its dated tag beside the digest so a stale pin is visible on
read. Pinning the *pair* matters — the class compares `build_image` and
`run_image`, so a floating spelling on either side drifts it. Debian
republishes `bookworm-slim` every 1–3 weeks, security-driven, so a drift
is a re-pin candidate, not a failure: the nightly `baseline-image-drift`
job compares the pins with Docker Hub and files, or comments on, one issue
per image, and a re-pin is deliberate — edit the home (keep the dated-tag
form), dispatch `create-loadtest-baselines`, and land the re-pin and the
re-frozen envelopes together — a pin without its re-freeze leaves every
compare lane `INCOMPATIBLE`, and a re-freeze without the pin freezes the
drifted class.

`make query-latency` runs the timed 30-query SF0.1 suite in the same
recipe with its own memory cap (`QUERY_LATENCY_MEMORY`, default `6g`,
ADR-0245). The per-PR `query-latency` CI job runs it on
`linux-4-core-x86` (compile-bound host; the timed recipe inside stays
2-vCPU-capped); `make baseline-loadtests` freezes
`baselines/query-latency-sf0.1.json` with it (worst-of-N per-query p50);
the CI job compares per PR with the ADR-0245 bands (p50 <= max(1.5x,
+0.5 ms), peak RSS <= 1.15x). `make gate` runs the compare once an
envelope exists — until the first CI freeze lands, the latency compare is
skipped (memory-shape precedent, ADR-0289).

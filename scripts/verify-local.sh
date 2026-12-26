#!/bin/sh
# Run the verification gates that are live on main and runnable on one
# machine, cheapest first, each under `timeout`. One PASS/FAIL line per
# gate; exit non-zero if any gate fails. The table of every gate, live or
# pending, is docs/testing/verification-gates.md - update it with this
# script when a gate lands.
#
#   scripts/verify-local.sh [--with-clippy]
#
# --with-clippy adds the workspace lint (minutes on a cold target dir).
# Env: BASE (default origin/main) is the ref the ratchets compare against;
# GATE_TIMEOUT (default 900) is the per-gate budget in seconds. A budget
# that fires (exit 124) is a red result, never something to wait out.
set -u

cd "$(dirname "$0")/.." || exit 2
BASE=${BASE:-origin/main}
GATE_TIMEOUT=${GATE_TIMEOUT:-900}
with_clippy=0
case "${1:-}" in
	'') ;;
	--with-clippy) with_clippy=1 ;;
	*) echo "usage: scripts/verify-local.sh [--with-clippy]" >&2; exit 2 ;;
esac
if ! command -v timeout >/dev/null 2>&1; then
	echo "verify-local: 'timeout' not found (macOS: brew install coreutils)" >&2
	exit 2
fi
git rev-parse --verify --quiet "$BASE" >/dev/null || {
	echo "verify-local: base ref $BASE does not resolve; run 'git fetch origin'" >&2
	exit 2
}

fails=0
log=$(mktemp)
trap 'rm -f "$log"' EXIT

gate() { # $1 = name, rest = command
	name=$1
	shift
	start=$(date +%s)
	if timeout "$GATE_TIMEOUT" "$@" >"$log" 2>&1; then
		printf 'PASS  %-24s %ss\n' "$name" "$(($(date +%s) - start))"
	else
		rc=$?
		printf 'FAIL  %-24s exit %s%s\n' "$name" "$rc" "$([ "$rc" = 124 ] && echo ' (timeout)')"
		sed 's/^/      /' "$log" | tail -n 30
		fails=$((fails + 1))
	fi
}

skip() { # $1 = name, $2 = reason
	printf 'SKIP  %-24s %s\n' "$1" "$2"
}

# Every external tool a local gate needs, present at the version the
# dev-tools table pins (ADR-1052); a gate that skips on its own keeps its
# skip, and the tool's SKIP line is shown here with its install line.
gate tools python3 scripts/dev_tools.py check
grep '^SKIP' "$log" | sed 's/^/      /'
gate adr-numbers python3 scripts/check_adr_numbers.py --base "$BASE"
gate cache-save-main-only python3 scripts/check_cache_save_main_only.py
gate atomic64-seam python3 scripts/check_atomic64_seam.py
gate fmt cargo fmt --all --check
# Every repository guard (boundaries, shape, unsafe, invariants, gate-change,
# dup, lint-baseline) from the one table CI's Lint job runs.
gate guards cargo xtask check-guards --base "$BASE"
# The cheap ratchets that exist only once their PR is on main, or that need a
# tool on PATH, run when they can and say so when they cannot.
if [ -f scripts/zizmor_ratchet.py ]; then
	if [ -n "${ZIZMOR:-}" ]; then
		gate zizmor-ratchet python3 scripts/zizmor_ratchet.py check
	elif command -v pipx >/dev/null 2>&1; then
		gate zizmor-ratchet env ZIZMOR="pipx run zizmor==$(python3 scripts/dev_tools.py get zizmor)" python3 scripts/zizmor_ratchet.py check
	else
		skip zizmor-ratchet "needs pipx or ZIZMOR=<zizmor command> (pinned $(python3 scripts/dev_tools.py get zizmor))"
	fi
fi
if [ -f scripts/gitleaks-scan.sh ]; then
	if command -v gitleaks >/dev/null 2>&1; then
		gate gitleaks bash scripts/gitleaks-scan.sh "$BASE" HEAD
	else
		skip gitleaks "run scripts/install-gitleaks.sh first"
	fi
fi
gate check-c-abi python3 scripts/check_c_abi.py --base "$BASE"
if command -v cargo-semver-checks >/dev/null 2>&1; then
	gate semver bash scripts/check-api-stability.sh "$BASE"
else
	skip semver "run scripts/install-cargo-semver-checks.sh first"
fi
# CI's scripts job (review-scripts-test.yml), the cheap part: the direct
# python suites, the skeleton contract and the wasm judges, then the
# full `make test-scripts` aggregate (about 285 s measured, inside the
# per-gate budget).
# docs/testing/verification-gates.md ("What verify-local leaves out") names them.
yaml_ok=0
python3 -c 'import yaml' >/dev/null 2>&1 && yaml_ok=1
for t in test_pr_review_digest test_non_vortex_features test_check_shard_exemptions \
	test_ci_sample_resources test_cadence_red_streak test_check_links \
	test_check_fuzz_lock test_spec_harness_coverage test_spec_harness_gate \
	test_spec_harness_ids test_spec_harness_baseline; do
	gate "$t" python3 "scripts/tests/$t.py"
done
for t in test_ci_gate test_ci_main_lane test_cadence_gates test_workflow_timeouts test_workflow_remediation; do
	if [ "$yaml_ok" = 1 ]; then
		gate "$t" python3 "scripts/tests/$t.py"
	else
		skip "$t" "needs PyYAML: python3 -m pip install --user pyyaml (review-scripts-test.yml has no install step: the runner image carries it)"
	fi
done
gate releases-skeleton python3 scripts/compare-releases-json-skeletons.py
if command -v node >/dev/null 2>&1; then
	gate wasm-judges node --test surfaces/relate-wasm/tests/judges.test.mjs
else
	skip wasm-judges "needs node (CI runs it on the runner image's node)"
fi
gate test-scripts make -s test-scripts
# The cheap parts of the lint and stellar-tools lanes (each about 25 s warm or less).
gate keyword-probe python3 scripts/keyword_symbolic_name_probe.py --summary
if [ "$yaml_ok" = 1 ]; then
	gate os-matrix python3 scripts/check-os-matrix.py
else
	skip os-matrix "needs PyYAML: python3 -m pip install --user pyyaml (CI's runner image carries it)"
fi
gate xtask-tests cargo test -q -p xtask
gate stellar-tools python3 -m unittest discover -s .agents/skills/stellar-review/tools/tests
[ "$with_clippy" = 1 ] && gate clippy cargo clippy --workspace --all-targets --exclude relate-python -- -D warnings
[ "$with_clippy" = 1 ] && gate clippy-python cargo clippy -p relate-python --all-targets -- -D warnings

if [ "$fails" -ne 0 ]; then
	echo "verify-local: $fails gate(s) red; see docs/testing/verification-gates.md (When a gate is red)"
	exit 1
fi
echo "verify-local: all gates green"

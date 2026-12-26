#!/usr/bin/env bash
# Install the pinned cargo-semver-checks release into the cargo bin directory.
#
# The api-stability lane (.github/workflows/ci.yml, ADR-0960) runs
# `cargo semver-checks` over the published crates. The tarball comes from
# the release assets through scripts/github-download.sh and each target's
# digest is pinned below, the install-cargo-deny.sh shape.
#
# Bump procedure: set VERSION, download each target's tarball, compute its
# SHA-256 and update the value beside it. Local use on another platform:
# `cargo install cargo-semver-checks --locked --version <VERSION>`.
set -euo pipefail

VERSION="$(python3 "$(dirname "${BASH_SOURCE[0]}")/dev_tools.py" get cargo-semver-checks)"
here="$(cd "$(dirname "$0")" && pwd)"
# shellcheck source=lib/common.sh
source "$here/lib/common.sh"

case "$(uname -s)-$(uname -m)" in
  Linux-x86_64|Linux-amd64)
    triple=x86_64-unknown-linux-musl
    SHA256=4fc67b86b97db25d0bb8b0b0b90210cdf59289c19af5b2ab75e1f6b6c2afc771
    ;;
  Linux-aarch64|Linux-arm64)
    triple=aarch64-unknown-linux-musl
    SHA256=f340ac692d9f58cfafd4e272546fd08f48b87c2080ec575a695bfc7c494c4471
    ;;
  *) echo "install-cargo-semver-checks: unsupported platform $(uname -s)-$(uname -m); use cargo install --locked --version ${VERSION}" >&2; exit 1 ;;
esac

asset="cargo-semver-checks-${triple}.tar.gz"
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT
sh "$here/github-download.sh" \
  --repo obi1kenobi/cargo-semver-checks \
  --tag "v${VERSION}" \
  --asset "$asset" \
  -o "$work/$asset"

actual="$(sha256_of "$work/$asset")"
if [[ -z "$actual" || "$actual" != "$SHA256" ]]; then
  echo "install-cargo-semver-checks: sha256 mismatch for $asset (want $SHA256, got ${actual:-none})" >&2
  exit 1
fi

tar --no-same-owner -xzf "$work/$asset" -C "$work"
bin="$(find "$work" -type f -name cargo-semver-checks | head -n 1)"
if [[ -z "$bin" ]]; then
  echo "install-cargo-semver-checks: archive did not contain cargo-semver-checks" >&2
  exit 1
fi
bindir="${CARGO_HOME:-$HOME/.cargo}/bin"
mkdir -p "$bindir"
install -m 0755 "$bin" "$bindir/cargo-semver-checks"
echo "cargo-semver-checks ${VERSION}"

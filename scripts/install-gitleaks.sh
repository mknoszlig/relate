#!/usr/bin/env bash
# Install the pinned gitleaks release into the cargo bin directory.
#
# The per-PR secret scan (.github/workflows/gitleaks.yml, scripts/gitleaks-scan.sh)
# runs this release. The tarball comes from the gitleaks release assets
# through scripts/github-download.sh, and each target's digest is pinned
# below: an unsigned release tarball is verified, never trusted.
#
# Bump procedure: set VERSION below, download each target's tarball, compute
# its SHA-256, compare it with the release's checksums.txt, and update the
# values beside it. Release tags carry a `v` prefix; the assets do not.
set -euo pipefail

VERSION="$(python3 "$(dirname "${BASH_SOURCE[0]}")/dev_tools.py" get gitleaks)"
here="$(cd "$(dirname "$0")" && pwd)"
# shellcheck source=lib/common.sh
source "$here/lib/common.sh"

case "$(uname -s)-$(uname -m)" in
  Linux-x86_64|Linux-amd64)
    target=linux_x64
    SHA256=551f6fc83ea457d62a0d98237cbad105af8d557003051f41f3e7ca7b3f2470eb
    ;;
  Linux-aarch64|Linux-arm64)
    target=linux_arm64
    SHA256=e4a487ee7ccd7d3a7f7ec08657610aa3606637dab924210b3aee62570fb4b080
    ;;
  Darwin-x86_64)
    target=darwin_x64
    SHA256=dfe101a4db2255fc85120ac7f3d25e4342c3c20cf749f2c20a18081af1952709
    ;;
  Darwin-arm64|Darwin-aarch64)
    target=darwin_arm64
    SHA256=b40ab0ae55c505963e365f271a8d3846efbc170aa17f2607f13df610a9aeb6a5
    ;;
  *) echo "install-gitleaks: unsupported platform $(uname -s)-$(uname -m)" >&2; exit 1 ;;
esac

asset="gitleaks_${VERSION}_${target}.tar.gz"
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT
sh "$here/github-download.sh" \
  --repo gitleaks/gitleaks \
  --tag "v${VERSION}" \
  --asset "$asset" \
  -o "$work/$asset"

actual="$(sha256_of "$work/$asset")"
if [[ -z "$actual" || "$actual" != "$SHA256" ]]; then
  echo "install-gitleaks: sha256 mismatch for $asset (want $SHA256, got ${actual:-none})" >&2
  exit 1
fi

tar --no-same-owner -xzf "$work/$asset" -C "$work"
bin="$(find "$work" -type f -name gitleaks | head -n 1)"
if [[ -z "$bin" ]]; then
  echo "install-gitleaks: archive did not contain gitleaks" >&2
  exit 1
fi
bindir="${CARGO_HOME:-$HOME/.cargo}/bin"
mkdir -p "$bindir"
install -m 0755 "$bin" "$bindir/gitleaks"
echo "gitleaks ${VERSION}"

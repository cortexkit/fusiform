#!/usr/bin/env bash
# Build fusiform's binaries with their provenance stamped in.
#
# WHY THIS EXISTS RATHER THAN `cargo build --release`
#
# A binary must be able to say which commit it was built from. Nothing else
# can: CARGO_PKG_VERSION has not moved in this project's lifetime, and LC_UUID
# is path-dependent, so it proves two FILES match without naming a commit.
#
# That gap was not hypothetical here. Fusiform ran for hours on a binary nine
# code commits behind the tree, and what exposed it was noticing that health
# metrics lacked counters added since — no identity probe could have answered
# it.
#
# An ordinary `cargo build` leaves CK_BUILD_REV unset and the binary reports
# "unknown", which is the honest answer for a dev build. Stamping a
# possibly-dirty tree's HEAD would assert a provenance the bytes do not have.
#
# Convention adopted from CKCRED via SUBC.
set -euo pipefail

cd "$(dirname "$0")/.."

REV="$(git rev-parse HEAD)"

# A dirty tree cannot be identified by a commit, so it is not stamped with one.
# This is the same rule as the unset case: an unstamped binary is honest about
# being unidentifiable, and a wrongly-stamped one sends an incident responder to
# read code that was never built.
dirty=$(git status --porcelain)
if [ -n "$dirty" ]; then
  echo "refusing to stamp a dirty tree: the built bytes would not match $REV" >&2
  echo "commit or stash first, or use a plain cargo build for a dev binary" >&2
  exit 1
fi

echo "building at $REV"
release_dir=target/release
build=(build --locked --release)
case "${1:-}" in
  '') ;;
  x86_64-unknown-linux-gnu|aarch64-unknown-linux-gnu)
    # aws-lc-sys compiles C code. Target glibc 2.28 rather than the runner's
    # newer glibc so the release still runs on older Linux distributions.
    build=(zigbuild --locked --release --target "$1.2.28")
    release_dir="target/$1/release"
    ;;
  *) echo "unsupported Linux release target: $1" >&2; exit 1 ;;
esac
CK_BUILD_REV="$REV" cargo "${build[@]}" \
  -p fusiform-module -p fusiform-cli

after_rev=$(git rev-parse HEAD)
dirty=$(git status --porcelain)
if [[ "$after_rev" != "$REV" || -n "$dirty" ]]; then
  echo "refusing to report provenance: the checkout changed during the build (expected clean $REV; HEAD is $after_rev)" >&2
  exit 1
fi

echo
# Probed through a `ckdev-` hard link: on the fleet's Mac a running `ck-`
# process means a placed production binary, and a build probe must not show up
# as a second `ck-fusiform` beside the live one. The link shares the inode, so
# it runs exactly the bytes just built.
probe_dir="$(mktemp -d)"
# macOS /bin/bash 3.2 exits 0 when `set -eu` stops the script on an unbound
# variable while an EXIT trap is set, so an aborted build would look like a
# finished one. The trap keeps any failure status, and turns a 0 into 1 unless
# the script reached its last line and set `finished=1`.
finished=0
on_exit() {
  local rc=$?
  rm -rf "$probe_dir" || true
  if [ "$rc" -eq 0 ] && [ "$finished" -ne 1 ]; then
    echo "release-build.sh: stopped before its last step; treating this run as failed" >&2
    rc=1
  fi
  exit "$rc"
}
trap on_exit EXIT
revision_pattern='\(([0-9a-f]{40})\)'
suffix=""
case "$(uname -s)" in
  MINGW*|MSYS*|CYGWIN*) suffix=.exe ;;
esac
paths=()
for bin in ck-fusiform ck-models; do
  built="$release_dir/$bin$suffix"
  paths+=("$built")
  link="$probe_dir/ckdev-${bin#ck-}$suffix"
  ln "$built" "$link" 2>/dev/null || cp "$built" "$link"
  if ! version=$("$link" --version); then
    echo "release-build.sh: $bin version probe failed" >&2
    exit 1
  fi
  if [[ ! "$version" =~ $revision_pattern || "${BASH_REMATCH[1]}" != "$REV" ]]; then
    echo "release-build.sh: $bin does not report revision $REV: ${version:-<no version output>}" >&2
    exit 1
  fi
  printf '%-12s %s\n' "$bin" "$version"
done

echo
echo "sha256:"
# `shasum` is macOS; `sha256sum` is coreutils. This script is otherwise
# portable — it only builds and stamps, with no signing — so an external
# report (issue #1) correctly noted that this one call was all that stopped it
# running on Linux. `stage.sh` is a different case and refuses outright: it
# signs, and `codesign` has no counterpart to fall back to.
if command -v shasum >/dev/null 2>&1; then
  shasum -a 256 "${paths[@]}" \
    | sed "s|$release_dir/||"
elif command -v sha256sum >/dev/null 2>&1; then
  sha256sum "${paths[@]}" \
    | sed "s|$release_dir/||"
else
  # Refuse rather than print nothing: a provenance block that silently omits
  # the hashes is worse than a failure, because the omission is invisible in
  # the output someone copies.
  echo "no sha256 tool found (looked for shasum, sha256sum)" >&2
  exit 1
fi
finished=1

#!/usr/bin/env bash
# Build the two programs of the trial kit for Linux x64: a ck-fusiform that trusts a
# public test key, and the trial-relay it reads. They are for test computers only, and
# the release scripts refuse this ck-fusiform.
#
# Run it on Linux x64. It needs the network when Zig is not installed. The result is in
# dist/trial-key-list/.
set -euo pipefail

cd "$(dirname "$0")/../.."

if [ -n "$(git status --porcelain)" ]; then
  echo "the checkout has changes, so its commit would not describe the programs" >&2
  exit 1
fi
CK_BUILD_REV="$(git rev-parse HEAD)"
export CK_BUILD_REV

# The programs have to run on distributions with an older glibc than this computer's.
# These are the versions and checksums of .github/workflows/release.yml.
target=x86_64-unknown-linux-gnu
if ! command -v zig >/dev/null || ! command -v cargo-zigbuild >/dev/null; then
  tools="$PWD/target/trial-tools"
  zig=zig-x86_64-linux-0.15.2
  zigbuild="cargo-zigbuild-$target"
  mkdir -p "$tools"
  if [ ! -x "$tools/$zig/zig" ] || [ ! -x "$tools/$zigbuild/cargo-zigbuild" ]; then
    (
      cd "$tools"
      curl -fsSL --retry 3 -o zig.tar.xz "https://ziglang.org/download/0.15.2/$zig.tar.xz"
      curl -fsSL --retry 3 -o zigbuild.tar.xz \
        "https://github.com/rust-cross/cargo-zigbuild/releases/download/v0.23.0/$zigbuild.tar.xz"
      sha256sum --check <<EOF
02aa270f183da276e5b5920b1dac44a63f1a49e55050ebde3aecc9eb82f93239  zig.tar.xz
c636e4f72b6f40a40ddf0414c8c6056f78b87eea3be0edf01f08d65fa028a373  zigbuild.tar.xz
EOF
      tar -xJf zig.tar.xz
      tar -xJf zigbuild.tar.xz
    )
  fi
  export PATH="$tools/$zig:$tools/$zigbuild:$PATH"
fi

cargo zigbuild --locked --release --target "$target.2.28" -p fusiform-module \
  --features trial-key-list --bin ck-fusiform --bin trial-relay

out=dist/trial-key-list
mkdir -p "$out"
# Moved, so that no trial program stays where a release build is looked for.
mv "target/$target/release/ck-fusiform" "$out/ck-fusiform-trial"
mv "target/$target/release/trial-relay" "$out/trial-relay"
version="$("$out/ck-fusiform-trial" --version)"
if [[ " $version " != *" trial "* || "$version" != *"($CK_BUILD_REV)"* ]]; then
  echo "this is not the trial build of $CK_BUILD_REV: $version" >&2
  exit 1
fi
echo "$version"
(cd "$out" && sha256sum ck-fusiform-trial trial-relay | tee SHA256SUMS)

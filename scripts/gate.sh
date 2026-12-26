#!/usr/bin/env bash
#
# Run what CI's Linux test job runs (.github/workflows/ci.yml), plus the extra
# lock and protocol no-default-features checks below, so CI confirms a push
# instead of discovering what is wrong with it. CI's Windows and arm64 jobs run
# on their own runners. Run this before every push and quote its final GATE_OK
# or GATE_FAILED line when reporting the result.
#
# Phase 1 runs on this machine in seconds and compiles nothing: lock parity,
# formatting, lock resolution, the path-dependency check, the shell-script
# exit guard, packaged binary check tests and the wire-crate version check.
# Phase 2 runs the CI builds, publisher checks, clippy and the full test suite. On
# a Mac it sends them as one job to the remote Linux build server (`ck motor
# run`), never compiling here. Anywhere else it runs them in place, which is
# how a worker gates: it runs this whole script as one remote Linux job.
#
# Every step's exit code is captured on its own and printed, so one step's
# failure can never hide behind another's success.
#
# Usage: scripts/gate.sh [--fast] [--base REF]
#   --fast      phase 1 only
#   --base REF  the ref the wire-crate version check compares against
#               (default origin/master, as CI uses). A checkout without that
#               ref, such as a remote job's snapshot, passes the commit its
#               work started from.
set -uo pipefail

repo_root="$(git rev-parse --show-toplevel)"
cd "$repo_root"

fast_only=0
base=origin/master
while [ $# -gt 0 ]; do
    case "$1" in
        --fast) fast_only=1 ;;
        --base)
            [ $# -ge 2 ] || { echo "usage: scripts/gate.sh [--fast] [--base REF]" >&2; exit 2; }
            base="$2"
            shift
            ;;
        *)
            echo "usage: scripts/gate.sh [--fast] [--base REF]" >&2
            exit 2
            ;;
    esac
    shift
done

log_dir="$(mktemp -d "${TMPDIR:-/tmp}/fusiform-gate.XXXXXX")"
failed=()

# Runs one named step, saving its output, and records it as failed when its
# exit code is non-zero.
step() {
    local name="$1"
    shift
    local log="$log_dir/$name.log"
    local started=$SECONDS
    "$@" > "$log" 2>&1
    local rc=$?
    printf '  %-26s exit=%d  %3ds\n' "$name" "$rc" "$((SECONDS - started))"
    if [ "$rc" -ne 0 ]; then
        failed+=("$name")
        sed 's/^/      /' "$log" | tail -n 25
    fi
}

lock_parity() {
    # CI resolves the commit, not this working tree.
    git show HEAD:Cargo.lock | cmp -s - Cargo.lock
}

wire_version() {
    # The CI step compares against origin/master, so that is the default.
    # Refresh it first when the network allows.
    if [ "$base" = origin/master ]; then
        git fetch -q origin master 2> /dev/null || true
    fi
    # A missing base is a failure, never a skip: skipping would let a wire
    # change through without its version bump.
    if ! git rev-parse --verify --quiet "$base^{commit}" > /dev/null; then
        echo "base ref '$base' is not in this checkout; pass --base <commit>"
        return 1
    fi
    ./scripts/check-wire-crate-version.sh "$base"
}

if ! git diff --quiet HEAD -- || [ -n "$(git ls-files --others --exclude-standard)" ]; then
    echo "note: the tree differs from HEAD, so this gate checks the tree, not the commit." >&2
fi

echo "phase 1 (local, no compile)"
step lock-parity lock_parity
step fmt cargo --locked fmt --all -- --check
step lock-resolves cargo metadata --locked --offline --format-version 1
step path-deps-self-test scripts/no-outside-path-deps.sh --self-test
step path-deps scripts/no-outside-path-deps.sh
step cortexkit-layout-self-test scripts/check-cortexkit-layout.sh --self-test
step cortexkit-layout scripts/check-cortexkit-layout.sh
step shell-guard-self-test python3 scripts/check-shell-exit-guard.py --self-test
step shell-guard python3 scripts/check-shell-exit-guard.py
step release-checks python3 -B -m unittest discover -s scripts/release -p 'test_check_*.py'
# macOS's own Python is too old for this one: it would skip every test and say OK.
newer_python=python3
for candidate in python3.14 python3.13 python3.12 python3.11; do
    if command -v "$candidate" >/dev/null; then newer_python=$candidate; break; fi
done
step release-provenance "$newer_python" -B scripts/tests/release-provenance.py
step wire-crate-version wire_version

if [ "$fast_only" -eq 0 ]; then
    # Print each exit code so a later success cannot mask a failed check.
    compile_steps='
        (rustup target add wasm32-unknown-unknown && cargo build --locked -p fusiform-curate -p fusiform-release -p fusiform-publish --target wasm32-unknown-unknown); w=$?
        (tools=$(mktemp -d) || exit; trap "rm -rf -- \"\$tools\"" EXIT
         bash scripts/install-publish-wasm-tools.sh "$tools" &&
            PATH="$tools:$PATH" RUSTUP_TOOLCHAIN=1.100.0 bash scripts/check-publish-wasm.sh); p=$?
        cargo clippy --locked --workspace --all-targets -- -D warnings; c=$?
        cargo test --locked --workspace --all-targets; t=$?
        cargo test --locked -p fusiform-protocol --no-default-features; n=$?
        (tools=$(mktemp -d) || exit; trap "rm -rf -- \"\$tools\"" EXIT
         cargo install cortexkit-log-manifest --version 0.3.4 --locked --root "$tools" &&
            "$tools/bin/cortexkit-log-manifest" --crate crates/fusiform-module --crate crates/fusiform-store --out crates/fusiform-module/doctor-manifest.json --check); m=$?
        echo "wasm=$w publisher=$p clippy=$c test=$t protocol_no_defaults=$n log_manifest=$m"
        [ "$w" -eq 0 ] && [ "$p" -eq 0 ] && [ "$c" -eq 0 ] && [ "$t" -eq 0 ] && [ "$n" -eq 0 ] && [ "$m" -eq 0 ]'
    if [ "$(uname -s)" = Darwin ]; then
        echo "phase 2 (remote Linux build server)"
        # One job, so the steps share a snapshot and a warm build folder.
        # 8 CPUs: a full workspace build and test keeps that many busy, and a
        # job holds every CPU it requests for its whole run.
        step clippy-and-tests ck motor run --net --vcpus 8 --timeout 3600 -- "$compile_steps"
    else
        echo "phase 2 (in place)"
        step clippy-and-tests bash -c "$compile_steps"
    fi
    grep -E '^test result:|^wasm=' "$log_dir/clippy-and-tests.log" |
        awk '/^test result/{p+=$4; f+=$6; next} {print "      " $0} END{printf "      tests passed=%d failed=%d\n", p, f}'
fi

rev="$(git rev-parse --short=12 HEAD)"
if [ ${#failed[@]} -eq 0 ]; then
    if [ "$fast_only" -eq 1 ]; then
        echo "GATE_FAST_OK $rev"
    else
        echo "GATE_OK $rev"
    fi
    rm -rf "$log_dir"
    exit 0
fi
echo "GATE_FAILED $rev: ${failed[*]} (logs in $log_dir)"
exit 1

# Contributing

## The gate

A change must pass all of these, run from the repository root. CI
(`.github/workflows/ci.yml`) runs all of them except the last.

```sh
cargo fmt --all -- --check
scripts/no-outside-path-deps.sh
scripts/check-cortexkit-layout.sh
python3 scripts/check-shell-exit-guard.py
python3 -B -m unittest discover -s scripts/release -p 'test_check_*.py'
cargo clippy --locked --workspace --all-targets -- -D warnings
cargo test --locked --workspace --all-targets
cargo build --locked -p fusiform-curate -p fusiform-release -p fusiform-publish \
  --target wasm32-unknown-unknown
scripts/check-wire-crate-version.sh origin/master
cargo test --locked -p fusiform-protocol --no-default-features
```

CI also builds and tests the publisher's WebAssembly package with
`scripts/check-publish-wasm.sh`, including a linear-memory check for a growth
poll. It needs Node.js, a pinned Rust toolchain and the tools that
`scripts/install-publish-wasm-tools.sh` installs.

`scripts/gate.sh` runs these checks and prints `GATE_OK <rev>` or names each
failed step. The checks that compile nothing take seconds, and
`scripts/gate.sh --fast` runs only those. The rest runs in place on Linux and
Windows. On macOS the script sends it to the CortexKit remote build server
through `ck motor run`; without that server, run the commands above directly.

- `cargo fmt --check` prints nothing on success.
- `scripts/no-outside-path-deps.sh` refuses a path dependency that points
  outside the repository; the repository must build from its own checkout.
- `--locked` makes cargo refuse rather than silently rewrite `Cargo.lock`. A
  dependency change is its own commit with its own `cargo update`.
- `scripts/check-wire-crate-version.sh` fails when `fusiform-protocol`'s source
  changed in anything other than comments and blank lines since the base ref
  and its version did not move. It compares commits, so commit before running
  it; it warns when the crate has uncommitted changes.

`cargo c` and `cargo t` are shorter aliases for the clippy and test commands.
`.githooks/pre-push` checks each commit that you push. It refuses one whose
formatting fails, whose lock does not resolve, or that has a path dependency
outside the repository.

Some tests fail on a date rather than on a change: review dates on curated data
and the age of the models.dev copy used by tests. A failure that begins "NOT A
BUILD FAILURE" is one of these; see
[`docs/curated-data.md`](docs/curated-data.md) §7.

## Releasing the module

See [`docs/releasing.md`](docs/releasing.md) for rehearsing and publishing a
module release, the `FUSIFORM_REQUIRES_CORE` floor, and the per-version change
file in `.cortexkit/release-notes/` that every version after `0.1.0` needs.

## Commits

- One logical change per commit, with a message that says what changed and
  why. A dependency or lock update goes in its own commit.
- If a change makes an existing test fail, do not rewrite the test to match
  without saying why in the commit message: the test is a claim that a
  property matters.
- A bug fix comes with a test that fails without the fix; show that once,
  then keep the test. A check that can only pass proves nothing.
- A change to `fusiform-protocol` that alters what it compiles to bumps its
  version in `crates/fusiform-protocol/Cargo.toml`.

## Where code goes

| Change | Crate or file |
| --- | --- |
| a new upstream field, a parsing rule, money arithmetic | `fusiform-core` |
| a rule that merges curated facts into served facts | `fusiform-curate` |
| the release format, its hashes and signatures | `fusiform-release` |
| how a release or snapshot is computed from models.dev | `fusiform-publish`, exposed in `fusiform-publish-wasm` |
| a table, a migration, a write path, a read query | `fusiform-store` (migrations in `src/schema.rs`, append-only) |
| a request or response field, a fact key, a refusal code | `fusiform-protocol` |
| a tool, request handling, the poll loop, health | `fusiform-module` |
| curated creators, aliases, model rows, billing planes, plan prices | `crates/fusiform-module/data/*.json` |
| an operator command | `fusiform-cli` |
| a helper shared by tests | `fusiform-testkit` (dev-dependency only) |

A change to a file in `crates/fusiform-module/data/` reaches users only when the
publisher includes it in a signed release;
[`docs/architecture.md`](docs/architecture.md) §1 names the exceptions.

Unit tests live beside the code. Integration tests live in each crate's `tests/`
directory. In `fusiform-core`, `fusiform-module`, `fusiform-protocol` and
`fusiform-store`, most of them are in `tests/it/` and build into one binary
(`--test it`).

When a change moves a fact a document states, update the document in the same
commit. Two documents are held against the code by tests: the table list in
`docs/data-model.md` and the tool list in `docs/module-surface.md`.

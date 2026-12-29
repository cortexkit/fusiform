# fusiform

> [!WARNING]
> **Alpha.** Model Catalog is part of the CortexKit alpha, which is open to everybody.
> It works, but expect rough edges and changes between versions.

Fusiform is the CortexKit catalog of AI models: what models exist, what each
can do, and what it costs, across providers and modalities, with the full
history of every fact. It runs as `ck-fusiform`, a module supervised by the
CortexKit daemon (subc). It verifies releases from the signed catalog store at
`https://models.cortexkit.io/`, keeps their history in SQLite, and serves current
and point-in-time reads. The cloud publisher ingests [models.dev](https://models.dev);
the module does not fetch models.dev directly. Run `ck models --help` to list
the commands or `ck models get --help` for the options to read the catalog.
For example, `ck models get --model openai/gpt-6.2-sol --json` reads one model as JSON.

A fresh install needs to download and verify its first catalog. Until then,
usually for less than ten seconds, catalog reads and writes return `unavailable`;
`ck models status` shows that no release is applied, and `ck health` says that the
first catalog is loading. The current models and prices are served first. The price history follows a minute or more
later, and dated reads, histories and writes return `unavailable` until it is
there. Once a release is installed, the module can serve it offline. When it is
fully up to date and online, new published models and prices arrive within about
ten minutes.

The module enrolls its own store with the CortexKit backup module, engram: at
every start it writes its backup descriptor, `engram-catalog.json`, beside
`store.db`. See [`docs/backup-and-restore.md`](docs/backup-and-restore.md).

| Crate | Role |
| --- | --- |
| `fusiform-core` | domain types, money, and the models.dev normalizer; no I/O |
| `fusiform-curate` | the in-memory merge of upstream facts and curated facts; no I/O |
| `fusiform-release` | the release format shared by the publisher and the module: hashes, signatures, snapshots, history files |
| `fusiform-publish` | the publisher's logic: release changes and snapshots computed from models.dev |
| `fusiform-publish-wasm` | the publisher's logic as a WebAssembly package for the cloud service |
| `fusiform-store` | the append-only SQLite store: schema, release replay, point-in-time reads, corrections |
| `fusiform-protocol` | the wire types consumers compile against; published to crates.io |
| `fusiform-module` | the `ck-fusiform` module: signed-store polling, tool routing, health |
| `fusiform-cli` | the `ck-models` operator CLI, run as `ck models <verb>` |
| `fusiform-testkit` | shared test helpers; never linked into a binary |

## Install

Install the module and the `ck models` CLI with:

```sh
ck setup fusiform
```

Setup uses the public CortexKit release index, so the first release must be
published and indexed before this command can install Fusiform. The release
workflow is configured to package Apple silicon (`darwin-arm64`) and Intel
(`darwin-x64`) Mac builds, Linux (`linux-x64`, `linux-arm64`), and Windows
(`windows-x64`, `windows-arm64`). A package target does not by itself mean Setup
can install it: that target must be available in the public index. Push CI tests
all six targets natively. For a release, Linux x64 relies on push CI for the
exact commit; the other five targets run the suite again before assembly.
On macOS, each `ck-fusiform` ZIP contains `Model Catalog.app`, with
`THIRD-PARTY-NOTICES.md` in `Contents/Resources/` inside the app. All other ZIPs,
including `ck-models` for macOS, contain a standalone executable and
`THIRD-PARTY-NOTICES.md` at the root. Module releases are built and published by
`.github/workflows/release.yml`; the rehearsal, tag guards and release notes
procedure are in
[`docs/releasing.md`](docs/releasing.md).

## Build and test from source

Everything below needs only a Rust toolchain. Every dependency, including the
CortexKit crates, comes from crates.io at the versions in `Cargo.lock`, so the
repository builds from its own checkout.

```sh
cargo build --release --locked
cargo test --locked --workspace --all-targets
```

`cargo t` (`test --locked`) and `cargo c` (clippy with `-D warnings`) are
aliases in `.cargo/config.toml`. The full gate a change must pass is in
`CONTRIBUTING.md`.

Tests that read a full captured models.dev document do nothing unless
`FUSIFORM_FULL_PAYLOAD` names that file. When it is unset they print a skip
notice and pass. CI does not set it.

The source build works on macOS, Linux and Windows and puts `ck-fusiform`
and `ck-models` (with `.exe` on Windows) in `target/release/`. The scripts
below are maintainer tools.

- `scripts/release-build.sh` builds release binaries with the commit stamped
  in and refuses a dirty tree. It runs on every platform. The Linux release
  jobs pass their GNU Rust target to use `cargo zigbuild` instead of native
  linking, and verify that neither binary requires glibc newer than 2.28.
- `scripts/stage.sh` prepares a signed build for a maintainer's own macOS
  placement, using the signing identity named in `FUSIFORM_SIGNING_IDENTITY`.
  It refuses on other platforms; use `scripts/release-build.sh` there.
- `scripts/refresh-seed.sh` refreshes the copy of the models.dev catalog that
  tests and benchmarks use. The module never serves it.

## Prepare signed-store curation requests

`curation-write` is a maintainer example, separate from `ck models` and its
local overrides. It reads the public HTTPS feed, verifies the signed head,
snapshot, and subsequent releases, then writes request bodies to disk. Pin
the release key ID and unpadded base64url Ed25519 public key from a trusted
source. The example has no write token and never sends a request to the
curation API.

```sh
curation_write() {
  cargo run --locked -p fusiform-publish --example curation-write -- \
    --url "$STORE_URL" --key-id "$STORE_KID" --public-key "$STORE_PUBLIC_KEY" "$@"
}

curation_write vendor model-aliases --file crates/fusiform-module/data/model-aliases.json \
  --note "$NOTE" --source "$SOURCE" --review-by "$REVIEW_DATE" --out requests/aliases
curation_write draft grades "$MODEL_KEY" --value "$GRADE_JSON" \
  --note "$NOTE" --out requests/grade
curation_write from-local --model "$MODEL_KEY" --local-json local-judgments.json \
  --out requests/local
```

- `vendor` validates the whole replacement with the other signed documents
  and the verified upstream catalog. It reports row additions, removals, and
  changes, and copies the file's JSON verbatim into `request.json`. The
  comparison is against the last published copy, not any unpublished edit.
  A model that the catalog no longer has is refused in the file. In another
  signed document it's a printed warning, so that one document can be repaired
  at a time. An id that is both an alias and a curated model that isn't held is
  refused in a new `model-aliases` or `curated-models` file, and a warning for
  any other document.
- `draft` accepts `grades`, `effort_grades`, `kind_grades`, `workload_efforts`,
  and `decommissioned`. Pass the whole value for one model key as `--value`,
  or use `--remove`. The example shows the signed value beside the proposal
  and checks the key and any named efforts against the verified catalog. The
  key must be the canonical id of a served row, or its provider/model id if it
  has none. A row with that key must offer the effort of a grade or of a
  workload's default. A workload's minimum is a threshold, so any model of the
  catalog can offer it. An entry that no longer reaches a row can only be removed.
- `from-local` accepts a hand-prepared JSON object with a `note` and zero or
  more of the five draft-family keys, each containing the value for the
  selected model. Use `null` for an explicit removal; omit a family to leave
  it alone. For example:
  `{"note":"Record a reviewed grade","grades":{"elo":2050,"eq":1980,"graded_effort":"high"}}`.
  `ck models grades --model KEY --json` and `ck models marks --json` can help
  gather values, but there is no single JSON export of local judgments with
  workload efforts. Changed proposals go to `<out>/<family>/request.json`.

Review the body and the printed `PUT` path, then send each body yourself to
that path on the store, with the store's curation token as
`Authorization: Bearer <token>` and `Content-Type: application/json`. The
token is issued by the store's operator and is never stored in this
repository. A vendor replacement takes effect
immediately; judgment drafts wait for approval. Existing request files are
never overwritten.

## Documentation

Start with [`docs/architecture.md`](docs/architecture.md). Contracts, the data
model and operator guides are linked from there.

## License

MIT; see `LICENSE`. The repository also holds data from the models.dev catalog,
which is MIT-licensed by its authors; see `THIRD-PARTY-NOTICES.md`.

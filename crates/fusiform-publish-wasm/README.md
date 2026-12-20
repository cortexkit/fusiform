## Verify and vendor

In this directory, run `sha256sum -c SHA256SUMS` (macOS:
`shasum -a 256 -c SHA256SUMS`). Vendor `fusiform_publish_wasm_bg.wasm` and
`fusiform_publish_wasm.js` from the same verified artifact, without modifying
their bytes. The manifest checks integrity; get it from a trusted CI run.

To reproduce the distributable build, run `scripts/build-publish-wasm.sh` from
the checkout with Rust 1.100.0 (including `wasm32-unknown-unknown`), wasm-bindgen
0.2.127, and `wasm-opt` from Binaryen 120. The script refuses to build with a
missing or mismatched optimizer.

In a Cloudflare Worker, configure `.wasm` imports as compiled WebAssembly
modules and initialize the glue once per isolate:

```js
import module from './fusiform_publish_wasm_bg.wasm';
import { initSync, publish_step } from './fusiform_publish_wasm.js';

initSync({ module });
```

## Byte API

All byte arguments and byte results are `Uint8Array`. JSON is UTF-8.
Release numbers and millisecond timestamps passed as arguments are `bigint`.

| Export | Inputs | Result |
| --- | --- | --- |
| `publish_step` | Complete models.dev v2 response, persisted index, audio evidence, `upstream_observed_at_ms` (`bigint`) | `[summaryBytes, newIndexBytes]` on success; `[summaryBytes, null]` on a refusal |
| `build_release` | `summary`, raw curation set, parent envelope (zero bytes for release 1), release number, publication time in ms, upstream observation time in ms | Canonical unsigned `{envelope, change}` or an in-band refusal |
| `snapshot_bytes` | models.dev, audio evidence, envelope, raw curation set, release signatures, history file list, history signatures, `release_public_key` | Canonical signed snapshot or an in-band refusal |
| `snapshot_bytes_from_state` | Full `state.json`, envelope, release signatures, history file list, history signatures, `release_public_key` | Canonical signed snapshot from an imported state or an in-band refusal |
| `snapshot_bytes_from_previous` | Previous signed snapshot, signed releases as JSON Lines, history file list, history signatures, `release_public_key` | Canonical signed snapshot at the last supplied release, or an in-band refusal |
| `history_day_bytes` | UTC day as UTF-8 `YYYY-MM-DD`, then signed release objects as JSON Lines | Canonical `{day, releases}` with signatures retained, or an in-band refusal |
| `canonical_json` | Any JSON value | Canonical bytes with curation number spellings preserved |
| `index_from_snapshot` | Complete `snapshot.json` | Opaque index. Reads `state.upstream` one value at a time and checks the envelope's upstream hash; does not verify signatures or curation. |
| `index_from_genesis_change` | Release 1's bare `change` object | Opaque index built from genesis upstream facts. Does not verify signatures or curation. |
| `index_apply_change` | Index and the release's bare `change` object | New index after strict, atomic upstream replay. Curation does not affect index contents. |
| `upstream_hash` | Index | Validated upstream hash as a lowercase hex string |
| `envelope_signing_bytes` | Bare release `envelope` object | Exact Ed25519 message bytes checked by Rust `verify_envelope` |
| `head_signing_bytes` | Bare `head` body | Exact Ed25519 message bytes checked by Rust `verify_head` |
| `history_attestation_signing_bytes` | Bare history attestation body | Exact Ed25519 message bytes checked by Rust `verify_history_attestation` |

The publish summary is canonical JSON. Success has `ops`, `base_upstream_hash`,
`upstream_hash`, `model_count`, `conflicts`, `findings`, `held_fact_count` and
`next_date_boundary_ms`.

An unreadable claim is reported in `findings` and is not a withdrawal.
`held_fact_count` counts facts whose new upstream value could not be read
(for example a malformed number or an unsupported price condition): the
previous fact hash is kept in the index, and no op is emitted for it.
Build daily snapshots with `snapshot_bytes_from_previous`. A held value is in
the previous snapshot or a signed release, not in the new upstream document;
the incremental index retains only its hash. `snapshot_bytes` checks the
reconstructed state against the signed envelope and refuses on mismatch.
Use `snapshot_bytes_from_state` for the release 1 import.
`base_upstream_hash` identifies the index the diff used; `upstream_hash`
identifies the resulting index.
`build_release` refuses a summary whose base does not match the parent
(or the empty upstream for release 1). If the index is stale, recover it
against the current head and compute a new diff before retrying.
Each conflict identifies `provider`, `model`,
`fact` and `values` (distinct storage JSON strings for the omitted fact).
A refusal has just `ops: []`, `conflicts: []` and `refusal: {class, detail}`;
its classes are `empty_index`, `parse`, and `implausible`. Keep the previous
index on refusal. A zero-length index is not a bootstrap operation.

Switch the source to `https://models.dev/experimental/v2.0/api.json` at the
same time as deploying the v2 WASM. A v1 catalog is refused without publishing:
the publisher returns a parse refusal and no replacement index.

`publish_step` selects date-conditioned prices at `upstream_observed_at_ms`.
Pass the same timestamp to `build_release` so it is recorded in the release
envelope; use the envelope's timestamp when replaying that release.
`next_date_boundary_ms` is the next UTC price boundary in Unix milliseconds,
or `null` if there is none. Once the boundary is reached, the Worker must
fetch the catalog without `If-None-Match`, even if it already has an ETag.
A `304 Not Modified` would skip recomputing prices and leave the old price
in place even though the catalog bytes are unchanged.

The evidence is canonical JSON `{"input-audio-per-token": <doc>,
"output-audio-per-token": <doc>}`. Use the two full documents from the selected
curation set's `vendor_facts`, not just the provider IDs. See the publisher
WASM crate's `fixtures/evidence.json` for an example from the embedded data.

The artifact builders return `{"refusal": {"class": ..., "detail": ...}}`
on failure, never a partial artifact. Other API errors (including malformed
indexes or evidence passed to `publish_step`) throw `Error` with a JSON
message `{ "class": ..., "detail": ... }`. Branch on `class`, not `detail`.

`index_from_genesis_change` expects the release 1 curation set and strictly
ordered upstream additions. It throws `invalid_genesis_change` on invalid input,
including removals or repeated fact keys. The host verifies the release and
compares `upstream_hash` of the returned index against the envelope before use.

Pass the curation set as stored, without parsing and reserializing it in
JavaScript. Sign `envelope_signing_bytes` and attach `signatures` to the unsigned
release without reserializing the `change` through JavaScript numbers. An
unchanged curation version must have the parent's curation hash; if it matches
and there are also no upstream operations, there is nothing to publish.
The signed head's `latest_snapshot` must be between `1` and `release`
(inclusive); it locates `snapshots/<latest_snapshot>.json` without probing.

## Release 1 import

Use a fresh `backup.db` and output directory. Set `LIVE_DB` to the live SQLite
store path and `PUBLISHED_AT_MS` to the release's publication time in Unix
milliseconds, no earlier than the latest observation or curation approval.
SQLite's `.backup` uses the online backup API; do not copy the live file with
`cp` or point the importer at it.

```sh
sqlite3 -readonly "$LIVE_DB" '.backup backup.db'
cargo run --locked -p fusiform-publish --example import-release -- \
    backup.db new-output-dir "$PUBLISHED_AT_MS"
```

The importer writes canonical unsigned `release-1.json`, `state.json` and
`history/base.json`. Imported legacy grades omit `graded_effort`, which was not
recorded in the SQLite store.

Set `IMPORT_BASE_URL` to the store's HTTPS base and provide the store's trusted
release key ID and unpadded base64url public key. Have your secret proxy inject
`MODELS_IMPORT_TOKEN` into the upload process's environment. Do not pass the
token as an argument or type it into a shell.

```sh
cargo run --locked -p fusiform-publish --example import-upload -- \
    new-output-dir "$IMPORT_BASE_URL" --key-id "$RELEASE_KEY_ID" \
    --public-key "$RELEASE_PUBLIC_KEY"
```

The uploader checks the store's receipt for each raw file before committing.
The store signs the release envelope and the history attestation over the hash
of the exact `history/base.json` bytes, and passes the unmodified `state.json`
to `snapshot_bytes_from_state` to build snapshot 1. Neither example takes a
signing key. The uploader requires a commit receipt of `{"release":1}` and then
fetches `/v1/head` without the import token. It verifies the head against the
pinned public key and checks that the release and latest snapshot are both `1`
and the state hash matches `release-1.json`. Only then does it print the commit
receipt and exit successfully. Store refusals report the HTTP status and error
code, when the store supplies one.

## History attestation

A day file requires a nonempty run of consecutive releases published on the
given UTC day. Release 1 belongs in the separately generated `history/base.json`.
The day builder preserves signatures; it does not verify them.

Pass history files as an ordered JSON array of `{"file": "base.json", "sha256": "…"}`
entries and hash their exact bytes. Starting from `base.json`, the listed
files must replay to exactly the snapshot's release. The consumer replays the
entire last day file; it does not ignore releases after the snapshot. A day
file at the same path can change as releases are added. Replacing it makes
any attestation over the old bytes fail verification, so a snapshot that
attests a final day file must end at the last release of that day.

Sign `history_attestation_signing_bytes` for
`{"release": n, "state_hash": "…", "history": [...]}` with the release key
and pass the resulting `{kid, sig}` as `history_signatures`. The snapshot
builder verifies both signatures, verifies upstream and curation against the
envelope, and places the ordered list only in `history_attestation.body.history`.

All three snapshot exports accept the existing `release_public_key` JSON
object `{"kid":"…","public_key":"…"}`. This key is valid at every release.
In both input forms, `public_key` is the raw 32-byte Ed25519 key encoded in
unpadded base64url, not hex.

**The key-list form is test-only until multiple signing keys are approved for
production use.**
Pass `{"keys":[{"kid":"…","public_key":"…","until":null}, …]}` with at
least one entry. Omit `until` or use `null` for a key valid at every release.
Use `{"release":N,"state_hash":"…"}` for `until` to allow that key through
release `N` inclusive. `N` must be a positive JSON integer representable as a
`u64`; `state_hash` is exactly 64 hexadecimal digits. Unknown members, duplicate
key IDs or public keys, and malformed key documents return
`invalid_release_public_key`.

Each signature selects its own key by `kid`. A signed release or history
attestation after that key's bound returns `signer_closed`. At a release `N`
that a snapshot build or replay reaches, the reconstructed state must match
the checkpoint hash of every key with `until.release == N`, regardless of
which key signed `N`. A mismatch returns `checkpoint_mismatch` and names the
key. Replay checks the starting snapshot's release too, but cannot check an
earlier cutoff because it has no state for that release. A cutoff after the
target release is not checked. The host checks the checkpoint snapshot's
`snapshot_sha256` and `history_sha256` and the previous snapshot's history
attestation; WASM does not check them.

For a subsequent checkpoint, pass consecutive signed release bodies from
`previous.envelope.release + 1` through `head.release`, inclusive, as JSON
Lines (one body per line, not a JSON array or a history day wrapper). The
range can span multiple UTC days. Compute and sign the history attestation
for the final release with `history_attestation_signing_bytes`, then call:

```js
const snapshot = snapshot_bytes_from_previous(previousSnapshotBytes, releasesJsonlBytes,
  historyFilesBytes, historySignaturesBytes, pinnedReleasePublicKeyBytes);
```

The final JSONL release carries its release signature; the caller supplies
the history signature separately. The export signs nothing. It verifies the
base snapshot's signed state, then reads one release at a time, verifying
the signature, change hash and parent. It
applies set and remove operations; a held fact has no operation and keeps
its prior value. It checks the resulting state and the supplied history
attestation against the final envelope. If the head is already checkpointed,
there is nothing to build. On refusal, leave the previous checkpoint in place.

For recovery, the host owns checking the snapshot signatures and curation,
replaying verified changes up to the current head, and comparing the recovered
`upstream_hash` with that release's upstream hash before polling. A history
consumer also compares each downloaded file's exact bytes with the attested
hash. Treat index bytes as opaque and only persist a replacement for a
successfully published head.

## Snapshot memory

`snapshot_bytes` is the heaviest call. On Linux with Node 24, the full v2 seed
(12,667,100 input bytes) produced a 10,789,541-byte snapshot. Peak WASM linear
memory was 60.4 MiB; the host catalog and snapshot buffers add about 22.4 MiB.
Node's whole-process peak RSS was 155.3 MiB, up from 47.2 MiB before the call.
Node RSS includes the runtime and does not measure a Worker isolate's limit.

To reproduce, build the WASM, run `cargo run --locked -p fusiform-publish
--example measure_seed -- prepare <work-dir>`, then run `node
crates/fusiform-publish-wasm/examples/measure.mjs <work-dir> snapshot` in a
fresh Node process.

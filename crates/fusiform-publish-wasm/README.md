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
import { __wbg_reset_state, initSync, publish_begin } from './fusiform_publish_wasm.js';

initSync({ module });
```

After initialization, call `__wbg_reset_state()` between operations to create
a fresh instance of the same compiled module. `initSync` alone reuses the
current instance. Let go of old instance exports and any views of its memory
so the runtime can reclaim it. Finish or free every live upload before resetting;
its Wasm handle cannot be used on the new instance. Byte results returned by
the API are independent of Wasm memory and remain usable after a reset.

## Byte API

All byte arguments and byte results are `Uint8Array`. JSON is UTF-8.
Release numbers and millisecond timestamps passed as arguments are `bigint`.

| Export | Inputs | Result |
| --- | --- | --- |
| `publish_step` | Complete models.dev v2 response, persisted index, audio evidence, `upstream_observed_at_ms` (`bigint`) | `[summaryBytes, newIndexBytes]` on success; `[summaryBytes, null]` on a refusal |
| `publish_begin` | None | Upload with `push(chunk)`, `finish(index, evidence, upstream_observed_at_ms)` and `free()` |
| `build_release` | `summary`, raw curation set, parent envelope (zero bytes for release 1), release number, publication time in ms, upstream observation time in ms, optional key list | Canonical unsigned `{envelope, change}` or an in-band refusal |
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

To publish from an HTTP response stream, push each chunk in order without
collecting a complete copy on the JavaScript side:

```js
const upload = publish_begin();
try {
  for await (const chunk of response.body) upload.push(chunk);
} catch (error) {
  upload.free();
  throw error;
}
const [summary, nextIndex] = upload.finish(index, evidence, observedAt);
```

`push` copies the chunk into Wasm; it does not parse the body. `finish` consumes
the upload even on refusal or error. It parses and releases chunks as they are
read, without assembling another complete body, and returns the same bytes
and refusals as `publish_step`. To abandon an unfinished upload, use `free()`.

The publish summary is canonical JSON. Success has `ops`, `base_upstream_hash`,
`upstream_hash`, `model_count`, `conflicts`, `findings`, `held_fact_count`, `held_facts` and
`next_date_boundary_ms`.

An unreadable claim is reported in `findings` and is not a withdrawal. A provider whose
id has a slash is left out, because replies name a model `provider/model`. It is reported
there as `{"kind": "refused_provider", "provider_id": …}`, and everything else is published.
`held_fact_count` counts facts whose new upstream value could not be read
(for example a malformed number or an unsupported price condition): the
previous fact hash is kept in the index, and no op is emitted for it.
`held_facts` lists the first 50 of these facts in `(provider, model, fact)` order,
with all three fields as strings. It is `[]` when no facts were held, and
`held_fact_count` is the exact total even when the list is capped. Refusal
details remain in `findings`.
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

The release number must be the parent's plus one, or `build_release` refuses
with `invalid_parent`. The one exception needs the optional last argument, the
same key list as for the snapshot exports; see
[Recovery from a stolen signing key](#recovery-from-a-stolen-signing-key).
Leave the argument out, or pass `undefined` or `null`, to permit no gap.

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

A day file requires a nonempty run of releases published on the given UTC day,
each with the one before it as its `parent`. Release 1 belongs in the separately
generated `history/base.json`. The day builder preserves signatures; it does not
verify them. After a recovery, a day file may contain or start with a release
whose number skips the dropped ones. The day builder has no key list to judge
that gap by; `snapshot_bytes_from_previous` does.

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

An entry can also have a `state`:

| `state` | `until` | Meaning |
| --- | --- | --- |
| omitted or `null` | omitted or `null` | Valid at every release |
| omitted or `null` | given | Closed after that release |
| `"active"` | omitted or `null` | Valid at every release |
| `"active"` | given | Refused: an active key has no end |
| `"retired"` | given | Closed after that release |
| `"compromised"` | given | Closed after that release, and the next release may skip the dropped ones |
| `"retired"` or `"compromised"` | omitted or `null` | No signature by this key is accepted |

Any other `state` returns `invalid_release_public_key`. Only a compromised key
with `until` permits a gap in the release numbers.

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

For a subsequent checkpoint, pass the signed bodies of every release after
`previous.envelope.release` through `head.release`, inclusive, as JSON
Lines (one body per line, not a JSON array or a history day wrapper). The
range can span multiple UTC days, and it leaves out releases that a recovery
dropped. Compute and sign the history attestation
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

## Recovery from a stolen signing key

The releases form a chain: `parent` is always `release - 1`. If a signing key is
stolen, pick a cutoff, which is the last daily snapshot you still trust. Every
release after the cutoff is dropped for good, and its number is never used again.
The replacement key continues from the cutoff: its first release has the cutoff
as its `parent`, and a number above every number you have ever served, including
those the thief may have published. Later releases follow without a gap.

In this example, the snapshot of release 1052 is the cutoff and 1060 is the
highest number ever served.

1. Mark the old key compromised in the key list, with the cutoff's release and
   state hash, and add the new key:

   ```js
   const keys = json({ keys: [
     { kid: 'models-1', public_key: oldKey, state: 'compromised',
       until: { release: 1052, state_hash: cutoffEnvelope.state_hash } },
     { kid: 'models-2', public_key: newKey, state: 'active' },
   ] });
   ```

   Here `json` turns a value into UTF-8 bytes, and `cutoffEnvelope` is the
   `envelope` in snapshot 1052.

2. Go back to the index at the cutoff. The current one describes dropped
   releases, and `build_release` refuses a diff made against it:

   ```js
   const index = index_from_snapshot(cutoffSnapshotBytes);
   const [summary, nextIndex] = publish_step(modelsDev, index, evidence, observedAt);
   ```

3. Build the first new release on the cutoff's envelope. Pass the key list, or
   the gap is refused. Then sign it with the new key as usual:

   ```js
   const unsigned = build_release(summary, curation, json(cutoffEnvelope), 1061n,
     publishedAt, observedAt, keys);
   ```

   Use the curation set from the cutoff snapshot, or one with a higher version.
   If neither the catalog nor the curation changed since the cutoff, the result is
   `nothing_to_publish`; publish a new curation version to get a first release.

4. Build release 1062 on 1061 like any other release. It needs no key list.

5. Build the day file with `history_day_bytes` from the new releases of that day,
   without the dropped ones. If the cutoff was published on the same day, the file
   also starts with that day's releases up to 1052.

6. Build the next daily snapshot from the cutoff snapshot and the releases after
   it, here 1061 and 1062:

   ```js
   const snapshot = snapshot_bytes_from_previous(cutoffSnapshotBytes, releasesJsonl,
     historyFiles, historySignatures, keys);
   ```

   `historyFiles` lists the files of the cutoff snapshot and then the new day
   files. Leave out every day that only had dropped releases. The new key signs the
   list.

Keep the old key in the list from then on. Every later replay that crosses the
gap needs it, and so does a build that starts or ends at release 1061 itself. If
the new key is stolen too, mark it compromised with its own cutoff and add a third
key. Both gaps then stay permitted.

A gap returns `invalid_parent`, with the reason in `detail`, unless all of this
holds:

- `parent` is the `until.release` of a key marked `compromised`, not `retired`.
- The state hash of the parent's envelope is the one in that `until`.
- No other compromised key has its `until.release` between `parent` and `release`.
- `parent` is the release right before this one in the input.

Some exports can't check all of it:

- `snapshot_bytes`, `snapshot_bytes_from_state` and the previous snapshot given to
  `snapshot_bytes_from_previous` have only one envelope. They check the first and
  third points. Replaying the chain checks the others.
- `history_day_bytes` has no key list. It checks only the last point.
- `index_from_snapshot`, `envelope_signing_bytes` and Rust's `verify_envelope`
  accept any `parent` from 1 up to `release - 1`. The caller must have verified
  the envelope against the chain. Only sign an envelope that `build_release`
  returned.
- `build_release` trusts the parent envelope you pass. It must be your published
  head or, for the first release after a theft, the cutoff.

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

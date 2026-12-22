# Model store signing-key recovery rehearsal

Each stage directory is a static copy of the successful, public model catalog responses in the
Workers test pool. The files are the exact uncompressed bodies, with their URL paths used as file
names. Serve one stage at a time, including its `.well-known/` directory, and return 404 for absent
files. Everything uses invented model data and public test keys; do not use them against a live store.

| Stage | Key list | Head | State |
| --- | --- | --- | --- |
| `1-before` | 1: A active | 6 | Release 1 is the small import. Releases 2–4 record a price change, a dated override, a new model, an alias and a curation approval. Midnight snapshots at 2 and 4 close two days. The two honest releases after cutoff 4 have not been snapshotted. |
| `2-thief` | 1: A active | 10 | Releases 7–10 add a changed price, another model and alias, a huge curation version and a far-future price that takes effect in 2098. The last release claims a publication time in 2099. The thief's days and snapshots are served. |
| `3-after` | 2: A compromised, B active | 12 | The operator restores the database at cutoff 4 and records the jump to 11. B first re-signs the unchanged head at 4. Releases 11 and 12 replay the two honest changes; the next midnight closes their day and makes snapshot 12. Releases 5–10 are gone for good. |

`expected.json` gives the stage clock (`now_ms`, Unix milliseconds), the fleet root pin (hex public
key), the head's state hash and release number, and the key list sequence and SHA-256 of the signed
**document** inside its envelope. In the last stage it also gives the exact list cutoff and dropped
release numbers. The thief stage advances the test clock to record the fraudulent future releases
and snapshots. Recovery uses the honest 2036 clock again; release numbers still move forward.

Both key routes are recorded, including the legacy `/.well-known/models-keys.json` pin. The separate
`/v1/harness-versions` product has no document in this fixture and returns 404. Staff curation,
admin, import and alert paths require credentials and are not reader inputs. A backdated
subscription price is not included: the publisher input can select date-conditioned inference rates
at observation time, but the live fixture and curation schema have no dated subscription-price
event. The imported base history is deliberately small and is not modified to manufacture such an
event.

## Reader replay

Replay a reader that is behind cutoff 4, one at the cutoff, one that already took release 10, a
fresh reader, and one that learns about the theft while the store is unavailable. After reaching
the recovered store, all five should agree with a fresh install at release 12: the same current
models, rates, aliases, curation, and history. Retain the approved history through 4, replace the
dropped history with releases 11 and 12, and do not retain the thief's rows or price history.

## Re-recording

On the Linux build server, after installing dependencies, run from `workers/models`:

```sh
node ../../scripts/ensure-types.mjs
VITE_RECORD_MODELS_RECOVERY=1 bun run vitest run --max-workers=1 --no-isolate test/publisher.test.ts -t 'records the public model recovery rehearsal'
```

Set `return_paths` to `["test-vectors/models-recovery-v1/recovery.json.recorded"]`. From the local
repository root install the returned file (this replaces the three stage directories):

```sh
node workers/models/scripts/install-recovery-recording.mjs
(cd test-vectors/models-recovery-v1 && shasum -a 256 -c SHA256SUMS)
```

Without the recording flag, the same test compares the checked-in files and manifest against
fresh route bodies. It verifies the fleet list and current head, checks all release signatures and
change hashes, replays all snapshots and their history with the store's checkpoint code, and checks
that the dropped URLs and the thief's values are absent after recovery.

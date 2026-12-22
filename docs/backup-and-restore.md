# Backup and restore

Fusiform's store is one SQLite file. It describes the world rather than the
machine, so it can be backed up as a whole and restored anywhere. This document
covers enrolling the store with the CortexKit backup module, `engram`, and what
a restore does to each kind of state.

## 1. The enrollment descriptor

The descriptor is `crates/fusiform-module/data/engram-catalog.json`:

```json
{
  "schema_version": 1,
  "module_id": "fusiform",
  "entries": [
    {
      "entry_id": "fusiform/store",
      "class": "portable",
      "mechanism": "whole-db",
      "path": "store.db",
      "writer_interaction": "backup-api-live"
    }
  ]
}
```

| Value | Why |
| --- | --- |
| `class: portable` | every row is derived from the upstream and fusiform's own observations; nothing in it is specific to the device |
| `mechanism: whole-db` | one SQLite file, captured whole |
| `writer_interaction: backup-api-live` | SQLite's online backup API reads a consistent snapshot while the poll loop keeps writing, so polling never pauses for a backup |

Not declared, deliberately:

- The `-wal` and `-shm` files. The backup API resolves committed WAL frames
  into the snapshot; copying the files separately could capture a torn pair.
- The lease file. It names a writer on this machine; a restored store takes a
  fresh lease when the module opens it.
- `store.before-rebuild.db` and `catalog-rebuilds.json` (§5): a damaged
  database kept for diagnosis, and a count.
- With a signing-key list configured, the files that prove the store:
  `applied-catalog.jsonl`, `signing-key-list.json`, `catalog-store-id`, the
  `signed-archive` folder, and `catalog-trust.json` with its record. A restored
  store must be proven again, so none of them may come back with it. `signed-archive` holds
  compressed copies of the signed files (about 13 MB in December 2026), and the
  module downloads what is missing.

Engram reads the descriptor from the module's data directory, not from the
repository. A data directory without one is not captured.

## 2. How it gets there

The module writes it. Every time `ck-fusiform` opens its store, it writes the
descriptor (compiled into the binary from the repository file, byte for byte)
as `engram-catalog.json` in the directory holding `store.db`. The directory is
taken from the store path the daemon handed over, never from environment
variables, so the descriptor's relative `store.db` names the database in use.
There is nothing to install by hand.

On each start:

1. If an identical descriptor is already there, only its mode is set to `0600`.
2. Otherwise the bytes are written to a temporary file in the same directory,
   flushed to disk, set to `0600`, renamed over `engram-catalog.json`, and read
   back and compared. A failed write never leaves a partial descriptor, because
   the entry is `portable` and an unreadable one fails engram's whole capture
   run, not just fusiform's entry.
3. A live descriptor that differs from the binary's is overwritten: the
   repository's bytes are authoritative. The module logs one line with the old
   and new sizes. To change the descriptor, change the repository file and
   release.

If the write fails, the module keeps serving. It logs the path and the error on
stderr, and health reports `Degraded` with a detail naming
`engram-catalog.json` (and the metric `process_backup_catalog_write_failed` is
`true`) until a restart writes the file.

The module does not run engram's own parser. A descriptor engram rejects shows
up in engram's own capture report, not here.

Verify: the file beside `store.db` is identical to the repository's, and
engram's next published capture includes the `fusiform/store` entry. A
descriptor on disk is not evidence of a backup; a published capture that
includes the entry is.

Reverse: there is no per-machine opt-out. Removing `engram-catalog.json` from
the data directory stops capture only until the module next starts and writes
it again.

Moving or renaming `store.db` without updating the descriptor makes a
`portable` entry point at a missing file, which fails the capture. The module
refuses to write the descriptor beside a store not named `store.db`, and
reports that as the same `Degraded` state.

## 3. What a restore does

A restore replaces the database file with an older copy. Each piece of state
behaves differently:

| State | After a restore | Recovers |
| --- | --- | --- |
| `era` rows | recent facts revert to older values | at the next poll, which writes ordinary observed eras for whatever moved; up to one poll interval (30 minutes) |
| `observation` rows | recent polls are missing | the next poll's window opens against an older prior observation, so it is wider than the truth: a weaker claim, never a false one |
| `plan_price_era` rows | revert | at start: the curated file is re-applied on every boot, before the first read is served |
| `curated_model_era` rows | revert | at start: the curated model file is re-applied on every boot, before the first read is served. A curated change first recorded after the backup was taken is recorded again dated at this start, so a point-in-time read between its first recording and the restore serves the claim before it |
| `catalog_version` | the stored counter rewinds | immediately: the next value is `max(now_ms, current + 1)`, so it still moves forward (`store_durability::a_restore_rewinds_the_row_counts_but_not_the_catalog_version`) |
| writer fence epoch | rewinds | the next fenced write claims a new epoch (`store_durability::a_restore_rewinds_the_fence_and_the_catalog_version_recovers`) |
| stored ETag | an older validator is sent | models.dev has been observed to answer an unrecognised validator with a full `200`, so the next poll reads the current document. This depends on the upstream's behaviour, not on fusiform's code |
| health signals | not stored | adopted from the restored store at start |

So after a restore, subscription prices are current as soon as the module
answers, while the model catalog serves the restored copy's values until the
first poll after start completes and records what has changed since.

A consumer can tell a restored store from a historical read: after a restore,
`resolved_at_ms` is close to now while the identity set has shrunk, and
`catalog_version` has still gone up. See
[`wire-contract.md`](wire-contract.md) §3.

Backup coverage is not what keeps the catalog version monotonic; the
derivation from the wall clock is (see [`data-model.md`](data-model.md) §4).

## 4. After an unclean stop

After a power loss or other unclean stop, a recorded poll shows that SQLite
recovered the WAL and committed a write; it does not check every stored page.
Read `store_quick_check` in the supervisor's health metrics instead of opening
the module's private data folder. On every startup, after migrations and before
seeding, curated writes or polling, fusiform runs `PRAGMA quick_check` using a
read-only pooled connection on a blocking thread. Health requests only read
the cached result; they never run a check themselves.

For example:

```json
"store_quick_check": {
  "result": "ok",
  "checked_at_ms": 1750000000000,
  "duration_ms": 190
}
```

`result` is `ok` or SQLite's first result row. If the check cannot run, it is
the error text, not a pass. `checked_at_ms` is the check's start time in Unix
milliseconds; `duration_ms` is its elapsed time. The metric is `null` before a
check runs, including when the store never opens. A successful check describes
the pages observed at startup, not the integrity of later writes or the
accuracy of catalog facts.

A non-`ok` result makes otherwise healthy serving `Degraded`, with the result
and recovery guidance in the detail. An existing serving problem stays first
in the detail. Serving and polling continue, and the check result remains until
restart. Investigate the reported SQLite result and the module's stderr; an
I/O error running the check is not itself proof of damaged pages. If damage is
confirmed, stop the module and restore a known-good whole-database backup via
engram rather than replacing a live database file. Restart and read the new
check result and timestamp. Section 3 describes the history and catalog changes
to expect after restoring an older copy.

## 5. When the stored rows do not match the signed releases

This applies only with a signing-key list configured. After a restart whose
quick check does not pass, the module verifies the whole signed history and
compares every stored row with it. If a row was changed, added or removed, or
pages are damaged, it replaces the database content with the rows of the
verified releases. Data reads answer `unavailable` until that is done: about 40
seconds with the catalog of December 2026, which is the time of the check itself.
The data folder needs up to 830 MB more while it runs.

- Rows made on this computer are carried over: operator grades and marks,
  corrections, artifact marks and failed polls. A correction that does not repeat
  the value in force is dropped. If a damaged table cannot be read, health names
  the rows that were lost.
- Health is `Degraded` until the next restart and says what differed and how
  often this has happened (`rebuilt 3 times, last ...`). A growing number means
  that some program keeps changing the database.
- The replaced content stays beside the store as `store.before-rebuild.db`, one
  file at most. It is skipped when the disk has no room for it. It is for
  diagnosis only and can be deleted.
- Rows are also replaced when the key list does not approve the releases they came
  from. The catalog is withdrawn meanwhile. That is no fault either and is not
  counted, but the old database is kept.
- A build that stores releases differently rebuilds the rows the same way on its
  first start. That is no fault, so there is no copy and no count.
- The same holds when the vault answers that this computer never recorded a
  verified catalog, except that the old database is kept once. An older build
  most likely stored the rows differently.
- If the check or the replacement fails, for example on a full disk, reads stay
  `unavailable` and health names the reason. The module tries again after ten minutes and then
  once an hour. If only disk space was missing, a due try waits until there is
  enough, and starts within a minute of that.
- No check passes with a key list older than one this computer had accepted. Reads
  answer `unavailable` until that list or a newer one arrives, and health names it.
- No check passes below the release that was last reported verified. The vault and
  the trust record keep its number, a digest of all its documents and the last
  release of each signing key. If only `store.db` was restored, the local signed
  files are enough to go forward again. Otherwise the module downloads the rest.
  Releases that the current key list refuses do not count, and neither does
  anything built on them.

One case waits for the publisher instead: `release N has two signed versions`. The
release applied here and the published one hold different signed documents, and
both signatures are valid. The same document signed twice is no conflict. Only a
signed history that covers release N names the approved document, so data reads
answer `unavailable` until a snapshot with that history is published. The module
looks for it at each poll. If it names the applied version, nothing else changes.
If it names the other one, the data used here was never approved: the catalog is
withdrawn, its rows are rebuilt, and it is verified again with a new trust id.
Stored rows that are the same in both versions are kept, without a withdrawal.

The module remembers the last signed history it checked, in `applied-catalog.jsonl`
beside the store. If a later one names another version of the same release, neither
decides, and only the signing key list can. Until a conflict ends, both signed
versions stay in the same file, also across a restart. The history starts with
release 2, so a conflict over release 1 ends only when the key list refuses one of
the two versions.

`applied-catalog.jsonl` holds every applied release with its signature, one line for
each update and about 700 bytes for each release. It is written before the database.
If the module stops in between, the next start compares the rows and goes on.

If the catalog is withdrawn and `catalog-trust.json` cannot be written, the module
deletes that file, so that programs ask the module instead of reading the old state. It
tries again every minute. If the file is missing at a start and its record is there,
everything answers `unavailable` until a key list was fetched.

After a compromised key, the release numbers of the dropped releases stay missing.
The module follows `parent` from the published head back to the release it has
applied, for at most 2,000 releases, and otherwise uses the newest snapshot. If the
applied release is permitted but is not in that chain, the poll fails, and the
catalog stays as it is.

Known limit: a `store.db` that SQLite cannot open, or that has lost its release
cursor, still stops the module at start. Restore it from a backup, or move it
aside and start again.

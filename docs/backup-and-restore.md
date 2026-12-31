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
      "mechanism": "page-db",
      "path": "store.db",
      "writer_interaction": "read-transaction-live"
    }
  ]
}
```

| Value | Why |
| --- | --- |
| `class: portable` | every row is derived from the upstream and fusiform's own observations; nothing in it is specific to the device |
| `mechanism: page-db` | one SQLite file; after the first backup, only the database pages that changed are uploaded |
| `writer_interaction: read-transaction-live` | the pages are read inside one read transaction, which gives a consistent snapshot while the poll loop keeps writing, so polling never pauses for a backup |

Not declared, deliberately:

- The `-wal` and `-shm` files. A read transaction sees committed write-ahead log (WAL) frames,
  so they are in the snapshot; copying the files separately could capture a torn pair.
- The lease file. It names a writer on this machine; a restored store takes a
  fresh lease when the module opens it.
- `store.before-rebuild.db` (§5): a database that was replaced. A backup doesn't include
  it, although it can hold the only copy of grades or marks made on this computer.
- With a signing-key list configured, `catalog-state.json` and `catalog-trust.json`.
  A restored store must be checked again, so neither may come back with it.
- `rates-version.json`. This computer's restart checkpoint is valid only for
  the same build over unchanged data. A restore makes readers fetch rates again.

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

If the write fails, the module keeps serving. It logs the path and the error in
its module log (see [`operations.md`](operations.md)), and health reports `Degraded` with a detail naming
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

A backup from the first minutes of a new computer can hold only the current catalog,
without its history. After a restore of that copy, the module loads the history again.

## 3. What a restore does

### Putting a backup back by hand

When you restore into a folder of your choice, Engram writes `fusiform_store/store.db`
without changing the live database. Put the copy in place as follows on macOS, Linux
and Windows. A manual copy does not merge your recent judgments into the backup.

1. In Backup and Restore, restore `fusiform/store` into an empty folder.
2. Run `ck module stop fusiform`. `ck module list` then shows the module as `stopped`.
3. In the module's data folder, move `store.db`, `store.db-wal`, `store.db-shm`,
   `store.db-journal`, `store.db.archive-pending` and `.store.db.archive-pending.tmp`
   aside together, all that are there. The folder is
   `~/.local/share/cortexkit/fusiform` on macOS and Linux and
   `%LOCALAPPDATA%\cortexkit\fusiform` on Windows. If `XDG_DATA_HOME` is set, it is
   `cortexkit/fusiform` in that folder.
4. Copy the restored `store.db` there.
5. Run `ck module start fusiform`.

SQLite's three side files belong to the old database and must not stay. SQLite doesn't
notice that they belong to another file. It reads the pages of a leftover `-wal` into the restored
database, which leaves a mix of both, and `PRAGMA quick_check` can still say `ok`. It rolls
a leftover `-journal` back into the restored database, which can empty the file. They can
be there after a clean stop too. A leftover archive intent can cause Model Catalog to
move the restored database aside on the next start.

A new computer needs this only for the grades, marks and corrections that a person made on
the old one. Everything else comes with the published catalog.

### Restore with CortexKit

Model Catalog's release manifest tells CortexKit that it can put this backup
back by copying the database. CortexKit stops Model Catalog, puts the previous
data folder aside, installs the backup's `store.db` in a new folder, and starts
the module. It does not carry over the old SQLite side files, lease, or trust
files. Model Catalog writes a fresh backup description when it opens the store.

Before answering reads, Model Catalog reads the `restored.json` notice using
the shared CortexKit restore format and ignores unknown members. It then opens
the restored database and brings
over your own grades, decommission marks, withdrawals, and corrections from the
previous folder. For each grade or mark, the latest judgment wins, including a
withdrawal. The module does not change the previous folder. The published
catalog comes back from the backup and catches up with newer releases. With a
signing-key list, reads wait until the catalog has been checked or reinstalled.

If the previous store cannot be read, Model Catalog keeps what is in the backup
and logs a warning. A correction cannot be carried if the fact it corrects does
not yet exist in the backup; the module logs how many rows it could not keep.

If Model Catalog cannot read the restored data, needs a newer version to open
it, or runs out of disk space during startup, it records a refusal in
`restored-refused.json` instead of starting with an empty store. If the restored
database is still held, Model Catalog waits and tries again instead of refusing.
CortexKit puts the previous folder back on refusal. Until then a refusal
stays: Model Catalog doesn't try the same data again, also after a restart. Update
Model Catalog or make room on the disk if prompted, then try the restore again.

Model Catalog confirms that it has finished taking over your data by removing
`restored.json`. If the file cannot be deleted, the module uses the restored
data and tries again by itself. Health reports the problem so you can check
your account's rights to change files in the data folder.

### What the module does with the older copy

Each piece of state behaves differently:

| State | After a restore | Recovers |
| --- | --- | --- |
| `era` rows | recent facts revert to older values | as missing signed releases apply, replay writes observed eras for the changes they carry. The first head check runs at start and then on the 1-minute poll interval, with download and replay time on top. Releases already in the restored cursor are not re-applied |
| `observation` rows | release observations applied after the backup are missing | applying the missing signed releases writes `changed` observation rows for those with upstream changes, stamped with each release's `upstream_observed_at_ms`. Local head checks never wrote `observation` rows |
| `plan_price_era` rows | revert | as the missing signed releases apply, replay writes their plan-price changes into `plan_price_era`. Never re-applied from a curated file at start |
| `curated_model_era` rows | revert | as the missing signed releases apply, replay writes their curated-model claims and tombstones into `curated_model_era` at each release's publication time. Never re-applied from a curated file at start |
| `catalog_version` | the stored counter rewinds | immediately at start, before tool calls are served: start advances it to `max(now_ms, current + 1)`, so it still moves forward unless the clock was set back too or this write fails, see below (`store_durability::a_restore_rewinds_the_row_counts_but_not_the_catalog_version`) |
| writer fence epoch | rewinds | the next fenced write claims a new epoch (`store_durability::a_restore_rewinds_the_fence_and_the_catalog_version_recovers`) |
| `etag` on `observation` rows | an older validator where imported rows carry one | never sent: the module does not poll models.dev and its signed-store checks do not use stored `observation` ETags |
| health signals | process counters and failure streaks reset; catalog cursors and ages are read from the restored store | cursors, model counts, observation and write ages and skip reports are adopted from the restored store at start and after applying a new release; failure counts and the last failure's age count this process only, and `last_failure_class` stays `null` for signed-store poll errors |

So after a restore, the module serves what the restored store holds once start
checks pass (or `unavailable` while it reinstalls, see §5), and catches up by
applying the signed releases after the restored cursor. Model facts, plan
prices and curated model claims published after the backup become current as
those releases apply, not from re-applying local files.

A consumer can tell a restored store from a historical read: after a restore,
`resolved_at_ms` is close to now while the identity set has shrunk, and
`catalog_version` has still gone up. See
[`wire-contract.md`](wire-contract.md) §3.

Backup coverage is not what keeps the catalog version monotonic; the
derivation from the wall clock is (see [`data-model.md`](data-model.md) §4). The
version can fall after a restore in two cases, because the restored copy no longer
has the newest version:

- the clock was set back too and reads earlier than that version;
- the write that raises the version at start fails. The module logs a warning and
  opens reads all the same, because the store is already open. They carry the restored
  version until a later write advances it.

Consumers then ignore new versions until one exceeds the highest they have seen.

## 4. After an unclean stop

After a power loss or other unclean stop, a recorded poll shows that SQLite
recovered the WAL and committed a write; it does not check every stored page.
Read `store_quick_check` in the supervisor's health metrics instead of opening
the module's private data folder. Fusiform starts serving and polling without
waiting for the page check. One minute after opening the store for reads, it
runs `PRAGMA quick_check` on a read-only pooled connection on a blocking
thread. Health requests only read the cached result; they never run a check
themselves.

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
milliseconds; `duration_ms` is its elapsed time. The metric is `null` until a
check finishes, including when the store never opens. A successful check
describes the pages in the checked snapshot, not the integrity of later
writes or the accuracy of catalog facts.

A non-`ok` result makes otherwise healthy serving `Degraded`, with the result
and recovery guidance in the detail. An existing serving problem stays first
in the detail. Serving and polling continue, and the result remains until
restart or a rebuild records a check of the replacement database. Investigate
the reported SQLite result and the module log (see
[`operations.md`](operations.md)); an
I/O error running the check is not itself proof of damaged pages. If damage is
confirmed, put a known-good backup in place as section 3 describes, with the module
stopped. Then start it and read the new check result and timestamp. Section 3 also
describes the history and catalog changes to expect after restoring an older copy.

## 5. When the stored rows are not the proven ones

This applies only with a signing-key list configured. The module keeps a record of
the catalog it last proved in the vault (`module_secret`, name `applied-catalog`): a
fingerprint of the stored rows, a digest of the signed releases they came from, the
last release of each signing key, the newest key list it has used, and the id of the
trust state. Beside the store, `catalog-state.json` holds the key list itself, the trust
state and an open conflict. Both also hold which release versions were refuted.

At a start the module compares the rows with that record, and the releases with the
newest key list it knows. If all of it fits, the catalog is served, without a network
and in under a second. Otherwise, the module installs the published catalog again, like
a new computer. Reads usually answer `unavailable` until then; the two exceptions are
below. Installing takes about a minute with the
catalog of December 2026. The data folder needs up to 790 MB more meanwhile, about five
times the size of `store.db`. The module first deletes what an interrupted installation
left behind (`catalog-install-*`). Then it looks for six times the size of `store.db`, or
for 900 MB when no catalog is stored, before it downloads anything.

| What the module finds at a start | Data reads until the installation ends |
| --- | --- |
| a record of another storage version (an update of the module) | `unavailable` |
| no record | `unavailable`, except on a new computer or a qualifying first start with a key list (see below). If the list names a compromised model key, or one closed without a cutoff, the module may report `catalog_withdrawn` |
| rows that do not match the record, with a higher reader revision in `catalog-reader-revision` | `unavailable`; the mismatch is not reported as a fault |
| rows that are not the recorded ones (changed, damaged, from a backup) | `unavailable`, and health reports it until the next restart |
| the vault does not answer | `unavailable` until it does; nothing is installed for that |
| a key list older than the recorded one | `unavailable` until that list or a newer one arrives |
| the key list refuses the stored releases | `catalog_withdrawn` |
| the store has a newer daily snapshot | served as before, and the installation runs beside it |

Undoing a module update can restore the old vault record but leave `store.db` as the
newer build wrote it. The reader revision beside the store helps distinguish that case
from an unexpected change to the rows. It never lets unproven rows be served or skips
the installation. As with other installations, the module carries over personal rows
and reports any it cannot carry over.

**A new computer** doesn't wait for the whole installation. It serves the newest snapshot
and the releases after it within seconds, and the history is installed behind that
([`operations.md`](operations.md), "The first start"). This needs all of the following.
If one is missing, nothing is served until the installation is complete:

1. The store holds no release, the vault says that it has no record (a record that can't
   be read, or no answer, is not enough), and neither trust file names a withdrawal or is
   unreadable.
2. A key list was accepted.
3. Every key that signed the head, the snapshot, its list of history files or a release
   after it is active in that list.
4. The model store sent or confirmed that list in the same poll, before the head. A list
   from the program, from `catalog-state.json` or only from the daemon is not enough.
5. The list is saved in `catalog-state.json`.
6. The snapshot is past every cutoff in the list, and each release after it names the one
   before it as `parent`.
7. The history has not contradicted what is served. While it can't be loaded, the catalog
   goes on, with new releases.

So a computer that is set up after a theft waits for the whole installation, until the key
that replaced the stolen one has signed a snapshot.

The record in the vault is written with the complete installation and not before. If the
module stops earlier, the next start finds no record and begins again as a new computer,
with another trust id. It never takes an older key list than the saved one. The rows that
the first try left are replaced, not served.

What is served early ends in two ways:

- A newer key list closes one of those keys, or has a cutoff at the snapshot or later.
  Reads end before anything else happens: with `catalog_withdrawn` if the key is
  compromised or has no cutoff, and with `unavailable` for a planned change, in which the
  installation then proves the served releases under the same id.
- The history contradicts it: it leads to another state at the snapshot, has another
  document for a later release, or holds a release with a wrong signature, signer, parent
  or hash. The catalog is withdrawn and health names the release, because the signing key
  was misused or the publisher is broken. A complete installation ends that. If only a
  later release differs, it waits for a signed history that covers that release. A history
  file that doesn't have its signed hash, or holds something that this version of the
  module can't read, only counts as not loaded.

**The first start with a key list** can keep serving a catalog installed by the older
module under its fixed signing key. The vault must say it has no record, and the public
trust file must agree with `catalog-trust-record.json`: `verified`, with `key_list_seq: 0`
and no withdrawal. A restored database without those files does not qualify.

The module asks for the latest list first, and checks that the fixed public key is
still active and that the stored release is past every model release cutoff. It hashes
the stored upstream facts again and checks the signed release against the stored state
hash. The older module stored only a digest of the original curation document, so the
module checks the curation rows when it rebuilds the catalog from signed history. If the
publisher doesn't send a usable list or a signed document for the stored release, reads
open after a few seconds with the newest verified list available, and the module tries again
at the next poll. A document with a bad signature counts as no answer, because anybody on the way could have
sent it. Only a document for that release that the fixed key signed, with a different state
hash, withdraws the catalog if it was already serving.

The public file and its id stay the same during replay. Reads that the older module
could answer, including dated reads and histories, still work. New releases need a
fresh list, active signers and a parent that follows the catalog in use. If replay
cannot load the history, it tries again without closing reads. A list that closes a
signer or a signed history that contradicts the stored release withdraws the catalog.

Replay compares the old answers with the verified ones, including older prices and
the dates of changes. Filling in answers that were missing, such as history on a
computer that was still loading it, does not change the id. If an answer differs, the
module logs the affected tables and changes the id, without a withdrawal. The module
writes the vault record for the replacement, swaps the rows in one step, then updates
the public file. A stop before the vault write can repeat the fast start. A stop after
that write checks the stored rows against the vault record as usual.

To rehearse the upgrade, run `store-rehearsal --pinned-start <copy-directory>` with a
disposable copy of `store.db` and its two trust files. It uses the production store and
key list but writes the vault record to the copy directory, not to the real vault.

- After an installation without a record to compare with, the catalog gets a new trust
  id, because nobody can say whether the copies of other programs are good. What a new
  computer served early is compared and keeps its id, as does a fixed-key catalog whose
  answers agree with the replay.
- If the signed history or the key list approves other releases than the ones used here,
  the version used here is refuted. Both places have to hold that before anything is
  replaced, and one of them is enough later. A refuted version is never served or
  installed again, also not from a replica of the store that lags behind. Only a cutoff in
  the key list that names that version or a later one overrules this. A new root ends it.
- The catalog gets a new trust id too if the trust files do not name the id in the vault,
  for example because both were restored from one backup.
- A read of the database that fails is repeated at the next poll. If it fails again, the
  catalog is installed anew.
- Rows made on this computer are carried over: operator grades and marks,
  corrections, artifact marks and failed polls. A correction that does not repeat
  the value in force is dropped, and so is an artifact mark on a poll that the new
  catalog doesn't have, such as the poll of a refuted version; health says so. If a
  damaged table cannot be read at two tries, health names what was lost. Any other error
  while these rows are read ends the installation, and the old database stays in use
  until the next try.
- If the new database lacks a row made on this computer, the old one stays beside the
  store as `store.before-rebuild.db`, and nothing is replaced while there is no room for
  it. **Don't delete that file before you have looked for your grades, marks and
  corrections in it.** Both health messages above name it, but only until the module
  restarts.
- A database with rows that somebody changed is kept there too, for diagnosis, if the disk
  has room and the file doesn't exist yet. There is one such file at most, and only an
  installation that loses rows itself replaces it.
- An installation that fails is tried again after 1, 2, 5, 10 and then every 30
  minutes, and at once when a newer release or key list appears or the store answers
  again. If the disk was full although the estimate said otherwise, the next try waits
  until a quarter more is free than before, but never for more than twice the estimate.
  Health names the reason.
- The published releases have to contain the ones used here before, unless the key
  list refuses those. A store that ends earlier is an old copy: the module waits for
  its newer releases.
- The record is written before the database. If the module stops in between, the rows
  are still the ones of the entry before, which the record keeps until the new rows are
  there. An update that the vault does not take is postponed, and the catalog goes on
  being served.

One case waits for the publisher instead: `release N has two signed versions`. The
release applied here and the published one hold different signed documents, and both
signers are permitted. The same document signed twice is no conflict. Only a signed
history that covers release N names the approved document, so data reads answer
`unavailable` until a snapshot with that history is published. If it names the applied
version, nothing else changes. A cutoff in the key list decides too, whatever another
signed history says. If it names another version of the release applied here, the catalog
is withdrawn at once. If the other version is the approved one, the data used here was never
approved: the catalog is withdrawn, installed again and verified with a new trust id.
If two signed histories name different documents, neither decides. A newer history that
contains the applied releases ends that, or a key list that refuses one version. The
history starts with release 2, so a conflict over release 1 waits for a key list that
closes a key.

If the catalog is withdrawn and `catalog-trust.json` cannot be written, the module
deletes that file, so that programs ask the module instead of reading the old state. The
module tries again every minute.

After a compromised key, the release numbers of the dropped releases stay missing.
The module follows `parent` from the published head back to the release it has
applied, for at most 500 releases, and otherwise installs the catalog again. An applied
release that the approved history skips is replaced too, also if its signer is
permitted.

Limits:

- Changed rows, or an update of the module that stores releases differently, on a
  computer without a network: there is no catalog until there is one.
- A computer that is restored completely, together with its vault, does not notice.
- A withdrawal that this computer could save nowhere, or only in a trust file that it then
  lost, is learned again from the next key list. Until a replica of the store that lags
  behind has that list, the withdrawn catalog can be served again. The same holds if only
  the public file names that list, and `catalog-state.json` is missing or the number can
  also be one of an earlier root.
- A second version below the applied release is found only when the history is replayed.
- A key list that arrives during an installation counts when the installation has
  replayed all releases, about a minute later. Until then a catalog that was in use
  before is still served.
- Two versions of one release are noticed when the published head, a snapshot or an
  installation shows the second one. Until then the applied one is served.

A `store.db` that SQLite cannot open still stops the module at start, with or without
a key list. Put a backup back (§3), or move it aside together with the files that §3
names and start again. The same helps if a block of the disk stays unreadable, which no
installation can repair
([`operations.md`](operations.md), "Is fusiform healthy and current?").

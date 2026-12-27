# Architecture

Fusiform is a catalog of AI models: what exists, what each model can do, and
what it costs, with the history of each fact. A cloud publisher normalizes the
public [models.dev](https://models.dev) catalog, adds curated facts, and signs
each release. The module `ck-fusiform` reads those releases from
`https://models.cortexkit.io`, verifies them, records their history locally, and
serves it to other CortexKit modules over the supervisor's route. The module
never reads models.dev, has no built-in catalog to fall back on, and has no user
settings.

For HTTPS, the catalog reader tries the built-in certificate roots first. Only
an unknown issuer triggers a second check against the computer's roots, which
are loaded on a background thread with a bounded wait. Release signatures and
the signing key list are verified separately against the catalog's own trust
roots, not against the computer's certificates.

Catalog and signing-key downloads use `cortexkit-tls` to choose their proxy:
environment settings take priority over the macOS or Windows network settings.
Proxy selection respects `NO_PROXY` and does not run Proxy Auto-Config (PAC)
scripts or automatic proxy detection. The reader warms the settings cache off
the async runtime before each request and checks it again on new connections.

## 1. Parts

| Crate | Role |
| --- | --- |
| `fusiform-core` | the domain: identity, observations, eras, rates, money, and the normalizer that turns a models.dev document into typed facts. No I/O. Only the publisher side and tests run the normalizer. |
| `fusiform-curate` | the in-memory merge that produces served facts and disclosures; also builds for WebAssembly. |
| `fusiform-release` | the release format: envelopes, hashes, signatures, snapshots and history files. The publisher and the module share it. |
| `fusiform-publish` | the publisher's logic: the difference between the last published facts and a new models.dev document, and snapshots. Its examples are maintainer tools. |
| `fusiform-publish-wasm` | the publisher's logic as a WebAssembly package. The cloud service that runs it is not in this repository. |
| `fusiform-store` | the SQLite store: schema and migrations, release replay, point-in-time reads, corrections, artifact marks, plan-price history, quality judgments. |
| `fusiform-protocol` | the wire types consumers compile against. Depends on `serde` and `serde_json` only. Published to crates.io. |
| `fusiform-module` | the `ck-fusiform` binary: registration with the CortexKit daemon, signed-store polling and verification, tool routing, and health. |
| `fusiform-cli` | the `ck-models` binary, run as `ck models <verb>`: an operator client that uses the protocol's route and tool names without pulling the daemon or store crates into its production build. |
| `fusiform-testkit` | test helpers; never linked into a binary. |

The files in `crates/fusiform-module/data/` are the source of the curated facts,
and test data. Changing one changes no served fact by itself: the publisher has
to include the new content in a release. At run time the module uses only the
backup descriptor `engram-catalog.json` and two explanatory texts from
`plan-prices.json` (`unit_policy` and `tier_vocabulary`), which are compiled in.
[`curated-data.md`](curated-data.md) describes each file.

## 2. Terms

| Term | Meaning |
| --- | --- |
| fact | one statement about a model at a provider, such as `rate.input` |
| era | a fact's value from one instant until the fact's next era |
| observation | one recorded look at the upstream catalog, whether or not anything changed |
| curation | hand-kept facts and judgments, such as aliases, plan prices and quality grades |
| release | one numbered, signed change to the catalog; it names its parent release and the hash of the resulting state |
| head | the small signed file that names the newest release and snapshot |
| snapshot | the complete signed state at one release |
| history files | earlier releases by day, and the base they start from; a signed list in the snapshot holds their hashes |
| cursor | the last release that this computer has applied |
| local judgment | a grade, workload setting or decommission mark set on this computer |
| catalog version | a number that only grows, and tells a reader that something changed |
| dated read | a read with `at_ms`, answered as of that instant |

## 3. From the publisher to an answer

```text
models.dev + curation → cloud publisher → signed catalog store
        │  the module checks the signed head about every ten minutes when current
        │  and every minute while something needs to be put right
        ▼
  verify and replay (fusiform-module, fusiform-release)
        │  one transaction
        ▼
  SQLite store (observation, era, catalog_version, …)
        │
        ▼
  route (fusiform-module) ── current or point-in-time store reads
        │
        ▼
  fusiform-curate ─────────── serve-time layers:
        │                    overrides, wire corrections, open-weight
        │                    inheritance, aliases, curated rows, cache
        │                    lifetimes, lineage, quality scores, billing planes
        ▼
  route (fusiform-module) ── request filters, paging and serialization
        │
        ▼
  tools: catalog.*, plan.prices, quality.*
```

[`module-surface.md`](module-surface.md) §1 lists every tool.

### 3.1 An update

1. The module downloads the head and checks its signature against the key built
   into the module. If the head names the release already applied, the check
   normally ends here.
2. It downloads the missing releases. For each it checks the signature, the
   hashes and the parent. If it no longer has the state it needs to continue, it
   starts from the signed snapshot or the signed history files.
3. When everything is verified, it writes the eras, the curation and the new
   cursor in one SQLite transaction, which also advances the catalog version.
4. It announces the new catalog version on the CortexKit message bus.

If any step fails, the last applied release stays in force and the next check
tries again. After a download the module therefore works offline.

The code also has a reader for a signed list of signing keys, which would let
the catalog's key be replaced or revoked without a new build. It is switched
off: the module trusts the one key built into it.

### 3.2 The first start

A new computer gets its catalog in two steps, so that it doesn't wait for the
history (`store_poll/first_start.rs`):

1. The empty store gets the newest signed snapshot and the releases after it. This
   takes a few seconds, and then it serves current reads.
2. The whole history is built in a second database beside the store, in a folder
   named `catalog-install-*`. It then replaces the content of the store in one SQLite
   transaction, in which `catalog_version` and `rates_version` rise. A read in progress
   finishes on the content it began with, and a page token from before answers `catalog_changed`.

A complete history contains release 1, and a store that began with a snapshot
doesn't. `CatalogStore::has_complete_history` is the only test for it. So the store
always holds one of two valid contents, and a stop at any point needs no repair: the
next start serves what is there and loads the history if it's missing. The steps never
run at once, because the first needs about 100 MB of memory and the second about 230 MB,
mostly to check release 1, which brings the whole catalog. While the history can't be
loaded, new releases are still applied before each new attempt.

The first step is skipped with less than 1 GB of free disk space, and if the snapshot
can't be used. In a build that gets its release keys from a signed key list, it also needs
the conditions in `store_poll/early.rs`: only active keys signed what is served, and the
list is fresh and saved. Nothing is served otherwise until the whole installation is done.
A stop makes such a build begin again, because only a complete installation is recorded.

### 3.3 A read

A read uses one consistent view of the database and one instant. It takes the upstream facts in
force, applies the curation from the applied releases, and then the local
judgments, which win over the published ones. The reply names each replaced
value. Local judgments never leave the computer.

## 4. The rules that shape everything else

1. **Fusiform describes; it never dispatches.** It says what a model is and
   what the upstream publishes about its endpoint (`wire.npm`, `wire.api`,
   `wire.shape`, and the verified protocol `wire.family`), never how to encode
   a request. Request header and body overrides are parsed and never served
   ([`wire-contract.md`](wire-contract.md) §4.5).
2. **The upstream is data, not authority.** A field whose meaning cannot be
   established becomes an explicit unknown or stops the parse; it never gets a
   plausible default.
3. **Absent, null, zero and retired are different states**, and the wire keeps
   them apart. An absent rate is a statement about what was published, never
   about price ([`wire-contract.md`](wire-contract.md) §4.2).
4. **Only an observed change opens an era.** Replay records upstream changes
   from verified releases. Checking an unchanged head or failing to reach it
   does not add an observation to the catalog history.
5. **History is append-only.** Nothing is updated or deleted, with two narrow
   exceptions: a reader upgrade can rebuild curation rows from verified
   releases, and a local correction follows a signed change that arrives late:
   its copy of the value in force, and its instant if the change has the same one.
   Withdrawals are tombstone eras, corrections are eras that mark a window, and
   artifact marks and retractions are events
   ([`data-model.md`](data-model.md) §3, §5, §6).
6. **Historical curation is recorded separately from upstream.** Inheritance,
   aliases, lineage and billing planes remain current-only. Dated reads use
   the curated model, fact override and cache-lifetime eras in force at the
   requested instant, together with the upstream facts and judgments at that
   instant ([`wire-contract.md`](wire-contract.md) §5.1).
7. **Refuse rather than answer wrongly.** An unknown provider, an instant
   before the record begins, an undeclared billing plane, and a store that
   cannot be read are refusals with distinct codes, never an empty catalog
   ([`wire-contract.md`](wire-contract.md) §2).
8. **The catalog version doesn't go backwards.** It is at least the wall clock, which
   covers a restore, and more than the stored version, which covers a clock that is
   set back. After a restore it can still fall in two cases: the clock was set back
   too, or the write that raises it at start fails. Reads open even then, because the
   store is already open. If the store itself can't be opened because the disk is full,
   no read is answered, and the module tries again until it opens
   ([`data-model.md`](data-model.md) §4).
9. **Curated facts carry provenance and expire.** Claims about a vendor name
   their source, and most carry a review date; the test suite fails when a date
   passes ([`curated-data.md`](curated-data.md) §1 and §7).

## 5. Process model

- The module connects to the supervisor first, and opens the store from the
  descriptor the supervisor sends. It never derives the store path itself. It
  then checks the database, writes the backup descriptor beside it, starts to
  answer calls, and starts the poll loop
  ([`module-surface.md`](module-surface.md) §3).
- One poll loop applies releases. Tools that record a correction, an artifact
  mark or a local judgment also write. All writes go through the same
  single-writer fence, so only one process can write.
- Tool calls read on four separate read-only connections and run off the thread
  that reads the supervisor connection, so health and other calls stay
  responsive. Reads of the whole catalog or of a whole provider run one at a
  time, so overlapping readers never hold several catalog copies in memory at
  once.
- These large reads always run on the same thread, and updates on another one
  (`job_thread.rs`). glibc keeps freed memory for the thread that used it, so on a
  pool of threads each of them would keep the memory of a page.
- On Linux with glibc, the module gives free memory back to the system
  (`allocator.rs`). Buffers from 256 KiB go back as soon as they are freed. The rest
  goes back after large reads, updates and installations that failed: a thread of its own
  does it, at most once in 5 seconds, and a request in between is postponed. No read or
  health answer waits for it.
- Health is computed from in-memory signals with no I/O
  ([`module-surface.md`](module-surface.md) §6).
- One best-effort task announces changes on the CortexKit message bus. It starts
  with the module, or on an empty database once the first catalog is served. With a
  signing-key list, `catalog_changed` waits while reads are refused until the catalog
  is proven, unless the catalog is withdrawn. Store
  writes wake it only after their transaction commits, and never wait for the
  bus. It sends `catalog_changed` with the newest catalog version, so several
  quick changes can become one notice, and `catalog_trust` when the catalog's
  trust state changes. Failed attempts retry after 1 s, doubling to a 60 s cap,
  or after 30 s up to a 15-minute cap if the supervisor says the bus is not
  coming back. It also looks for a missed change every 60 s.
- The task opens a second supervisor connection for the bus. It is an outbound
  client and adds no served route.
- Readers treat `catalog_changed` as a wake to pull the catalog, not as catalog
  data, and keep a slow polling backstop. A missing bus delays refreshes but
  does not block startup or reads. Health reports `bus_unreachable` after
  60 seconds without a connection.

To measure the memory of a first start with the production store, build the release
binary and run

```sh
cargo run --release -p fusiform-module --example store-rehearsal -- \
  --memory target/release/ck-fusiform <empty folder> 605 12
```

on Linux. It stands in for the daemon and for 12 readers for 605 seconds, and prints the
highest memory of each phase and the memory after 1, 3 and 10 minutes.

## 6. What fusiform does not do

- It does not convert currencies. models.dev states no currency; its rates are
  served as USD under the policy `models-dev-usd-v1`, and every rate names that
  policy in its `unit_provenance`.
- It does not choose a request renderer, request parameters, or which request
  selects a mode. `wire.family` states a verified protocol; the consumer
  decides how to send it.
- It does not say whether a published list price applies to a particular
  route, subscription or contract. That is the consumer's knowledge.
- It does not infer identity from similar names: aliases and creators are
  curated with a cited source.
- It does not hold upstream credentials. Its only connection to the internet is
  the signed store. The client for the local message bus keeps a credential
  issued by the daemon in memory.

## 7. Where to read next

- [`data-model.md`](data-model.md): tables, eras, observations, boundary kinds,
  corrections, artifact marks, plan-price storage.
- [`module-surface.md`](module-surface.md): tools, manifest, lifecycle, poll,
  health.
- [`wire-contract.md`](wire-contract.md): every request and response field.
- [`billing-planes.md`](billing-planes.md), [`plan-prices.md`](plan-prices.md),
  [`curated-data.md`](curated-data.md): the curated planes.
- [`operations.md`](operations.md): operator tasks with `ck models`.
- [`backup-and-restore.md`](backup-and-restore.md): backup enrollment and what
  a restore does.

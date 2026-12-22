# Architecture

Fusiform is a catalog of AI models: what exists, what each model can do, and
what it costs, with the history of each fact. A cloud publisher normalizes the
public [models.dev](https://models.dev) catalog and signs its releases. The
module verifies the signed store, records its history locally, and serves that
history to other CortexKit modules over the supervisor's route.

## 1. Parts

| Crate | Role |
| --- | --- |
| `fusiform-core` | the domain: identity, observations, eras, rates, money, and the normalizer that turns a models.dev document into typed facts. No I/O. |
| `fusiform-curate` | the in-memory merge that produces served facts and disclosures; also builds for WebAssembly. |
| `fusiform-store` | the SQLite store: schema and migrations, ingest (diffing a normalized document against the facts in force), point-in-time reads, corrections, artifact marks, plan-price history. |
| `fusiform-protocol` | the wire types consumers compile against. Depends on `serde` and `serde_json` only. Published to crates.io. |
| `fusiform-module` | the `ck-fusiform` binary: registration with the CortexKit daemon, signed-store polling and replay, tool routing, and health. |
| `fusiform-cli` | the `ck-models` binary, run as `ck models <verb>`: an operator client that calls the module's tools. |
| `fusiform-testkit` | test helpers; never linked into a binary. |

## 2. Data flow

```text
models.dev → cloud publisher → signed catalog store
        │  module checks the signed head every minute
        ▼
  verify and replay (fusiform-module)
        │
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
  tools: catalog.get / history / status / correct / mark_artifact /
         retract_artifact, plan.prices
```

The module serves current and dated claims from SQLite. The publisher curates
subscription prices, curated models, fact overrides and cache-lifetime rules;
the resulting store rows carry their own history. Only verified catalog data
is eligible for serving, including on first startup.

**The first start** has two steps, so that a new computer doesn't wait for the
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
run at once, because each needs about 250 MB of memory. While the history can't be
loaded, new releases are still applied before each new attempt.

The first step is skipped with less than 1 GB of free disk space, if the snapshot
can't be used, and in a build that gets its release keys from a signed key list instead
of its own code. Nothing is served then until the whole installation is done.

## 3. The rules that shape everything else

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
   releases, and a local correction's copy of the value in force follows a
   signed change that arrives late. Withdrawals are tombstone eras, corrections are eras that mark a window, and artifact marks
   and retractions are events ([`data-model.md`](data-model.md) §3, §5, §6).
6. **Historical curation is recorded separately from upstream.** Inheritance,
   aliases, lineage and billing planes remain current-only. Dated reads use
   the curated model, fact override and cache-lifetime eras in force at the
   requested instant, together with the upstream facts and judgments at that
   instant ([`wire-contract.md`](wire-contract.md) §5.9).
7. **Refuse rather than answer wrongly.** An unknown provider, an instant
   before the record begins, an undeclared billing plane, and a store that
   cannot be read are refusals with distinct codes, never an empty catalog
   ([`wire-contract.md`](wire-contract.md) §2).
8. **The catalog version never goes backwards**, even across a restore,
   because it is derived from the wall clock ([`data-model.md`](data-model.md) §4).
9. **Curated facts carry provenance and expire.** Every hand-curated claim
   names its source and a review date, and the test suite fails when a date
   passes ([`curated-data.md`](curated-data.md) §6).

## 4. Process model

- The module connects to the supervisor first, and opens the store from the
  descriptor the supervisor sends. It never derives the store path itself.
- Before the first verified release, catalog reads and writes return
  `unavailable`. Status and health report startup progress.
- One poll loop writes; tool calls read on four separate read-only connections
  and run off the thread that reads the supervisor connection, so health and
  other calls stay
  responsive. Whole-catalog reads run one at a time, so overlapping readers
  never hold several catalog copies in memory at once.
- Health is computed from in-memory signals with no I/O
  ([`module-surface.md`](module-surface.md) §6).
- One best-effort catalog publisher starts after the store's startup advance.
  On a fresh store, it waits until the first verified catalog is served, which is
  before its history is there.
  Store writes signal it only after the version transaction commits; they never
  await the bus. The task reads the single `catalog_version` row, publishes only
  a version newer than its last acknowledged version, and coalesces queued wakes.
  Failed attempts retry after 1 s, doubling to a 60 s cap, or after 30 s up to
  a 15-minute cap if the supervisor says ck-bus is not coming back. A separate
  60 s wake checks for advances even if a write site missed its signal.
- The publisher lazily opens a second supervisor connection using
  `SubcConsumer::connect_default(ConsumerOptions::default())`. The SDK binds
  fusiform's identity from the launch environment. `cortexkit-bus-client`
  obtains the server address and credential from ck-bus through that connection;
  fusiform reads no credential file. A failed connection or publish drops the
  bus client and reconnects on the next attempt. The task watches the bus
  client's connection state even when no publish is due, and keeps the outage
  start across reconnections until it sees a connected state. This is an
  outbound client, not another tool provider; it adds no served route.
- Readers treat `catalog_changed` as a wake to pull the catalog, not as catalog
  data, and retain a slow polling backstop. Bus absence affects refresh latency
  but does not block startup or reads. Health reports `bus_unreachable` after
  60 seconds of disconnection after the publisher starts; the publication
  counters in `catalog.status` are separate from that live state.

## 5. What fusiform does not do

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
- It does not hold upstream credentials. Outbound connections are the signed store
  and the local catalog-event bus; the bus SDK maintains its own
  daemon-issued credential in memory.

## 6. Where to read next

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

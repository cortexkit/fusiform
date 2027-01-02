# Module surface

Fusiform ships two binaries:

- `ck-fusiform` (crate `fusiform-module`): the module. It runs under the
  CortexKit supervisor (subc), checks signed releases from
  `https://models.cortexkit.io`, keeps their history in the store,
  and answers tool calls and the `plan.prices` management query. It never polls
  models.dev.
- `ck-models` (crate `fusiform-cli`): the operator CLI, run as `ck models
  <verb>`. It is a subc consumer that calls the module's tools; it never opens
  the database. Commands are in [`operations.md`](operations.md).

Integration test names below are libtest paths in the module crate's
`--test it` target; unit tests name their source file under
`crates/fusiform-module/src/`.

## 1. Tools

Tools, as served: `catalog.get`, `catalog.history`, `catalog.status`,
`catalog.correct`, `catalog.mark_artifact`, `catalog.retract_artifact`,
`plan.prices`, `quality.grade`, `quality.withdraw`, `quality.grades`,
`quality.decommission`, `quality.restore`, `quality.marks`, `catalog.own_save`,
`catalog.own_remove`, `catalog.recognize`, `quality.workload`.

| Tool | Execution mode | What it does |
| --- | --- | --- |
| `catalog.get` | pure | read the catalog, optionally at a past instant, in whole-provider pages, or on a billing plane |
| `catalog.history` | pure | every era for one fact |
| `catalog.status` | pure | recent polls, versions and counts |
| `catalog.correct` | mutating | record that fusiform's record was wrong over a window |
| `catalog.mark_artifact` | mutating | mark one poll as a representation change of fusiform's own |
| `catalog.retract_artifact` | mutating | take a mark back |
| `catalog.own_save` | mutating | preview or replace the full model set at a private provider; mint a provider id on first save |
| `catalog.own_remove` | mutating | preview or retire a private provider and all of its models |
| `catalog.recognize` | pure | match server model ids against models listed by their original makers, without saving anything |
| `plan.prices` | pure | curated subscription list prices |
| `quality.grade` | mutating | preview or commit operator ELO/EQ, its measured effort, derived grades at another effort, or per-kind media, search and decision grades |
| `quality.withdraw` | mutating | preview or commit a grade withdrawal, retaining history |
| `quality.grades` | pure | current grades optionally filtered by prefix, or one key's full history newest first, with its effort-specific grades and workload settings |
| `quality.decommission` | mutating | preview or commit an operator routing veto |
| `quality.restore` | mutating | preview or commit removal of a routing veto, retaining history |
| `quality.marks` | pure | current decommissioned keys, or one key's mark history newest first, without withdrawals of local marks |
| `quality.workload` | mutating | preview or commit a workload's default and optional minimum effort, exclude the model from the workload, or withdraw the judgment |

### Catalog source and local judgments

Model Catalog reads the signed production store at `https://models.cortexkit.io/`
using the built-in `models-1` release verification key. There are no user
settings. The daemon's settings declaration accepts the old `source` key in
`fusiform.jsonc` as a hidden compatibility entry. The module ignores its value;
no other keys are accepted.

Own models are stored on this computer and read through `catalog.get` and
`catalog.history`. The vault holds the connection information; the catalog
only holds model facts. The own-model tools are served separately from
`tool.catalog`, which advertises only `catalog.get`. Flow-scoped routes still
refuse calls other than that read.

If startup recognizes history from direct models.dev polling, it records the
archive name and catalog version in `store.db.archive-pending` before renaming
the database and any SQLite sidecars to `store.models-dev-<UTC timestamp>.db`
and matching sidecar names in the same folder. That file is written beside its
final name and renamed when it is on the disk. On restart the module finishes
the same archive, without checkpointing the old store. If an older version left
an unreadable file and nothing was renamed yet, it is written again; otherwise
startup stops and says what to do. The module starts with a fresh `store.db`;
neither catalog history nor local judgments are copied. The intent is removed
once the new catalog version is committed above the archived one.
The archive stays on disk and `catalog.status` and `ck models status` name it
for that process. A failed rename prevents startup rather than discarding data.

It checks `{base}/v1/head` about every ten minutes when the last check succeeded
and the complete catalog and its history are served. It checks every minute
after a failure or while proof, installation, or a trust or vault update is
pending. The intervals vary slightly so computers do not all ask at once. The
online store's cache serves the head for up to 30 seconds. Immutable objects are at
`{base}/v1/releases/{n}`, `{base}/v1/snapshots/{n}` and
`{base}/v1/history/base.json`. A file at `{base}/v1/history/days/{YYYY-MM-DD}.json`
can change as releases are added to its day. The history files a snapshot's attestation lists must
replay to exactly the snapshot's release, and their bytes must match its
attestation. Replacing a day file invalidates attestations over the old bytes.
Release and snapshot numbers are canonical positive decimals. The daemon does
not fetch `{base}/.well-known/models-keys.json`; that endpoint is for operators.

The poller requests gzip and accepts uncompressed responses as well. It allows
30 seconds to connect and 60 seconds without receiving data. The head request
has a 30-second total limit; each release, snapshot, or history file has a
30-minute total limit. The poller counts bytes after decompression: at most
64 KiB for the head, 128 MiB each for releases and snapshots, 512 MiB for the
history base, and 256 MiB per history day. A configured signing key list has the
head's time limit and its own small size limit, and is requested without
compression, because its ETag must be the digest of the signed bytes. Incoming data counts as loop
activity, but does not refresh the time of the last verified head.

Before the first verified release, catalog calls return `unavailable` except
for status, and health reports Degraded once the database opens. A new computer
serves the current catalog before its history is there
([`wire-contract.md`](wire-contract.md) §7). A later fetch
failure, including a 404 for an object named by a verified head, leaves the last
verified release in force and is retried on the next poll. A consumer whose retained state matches its local
cursor fetches only the missing releases. If a missing release is absent from
its individual URL but covered by the latest snapshot, the consumer verifies
it through the attested history instead. With no matching retained state, the
consumer reconstructs and verifies the local cursor from the latest snapshot
and its suffix, or from the attested history if the cursor predates the snapshot.
It loads the snapshot's upstream facts one provider at a time. Replay commits as
one transaction; after an interrupted replay, the next poll starts from the
last committed cursor and can fetch files again.

`grade`, `workload`, `decommission`, and `restore` record local
judgments. They preview by default; add `--commit` to write and `--withdraw`
to return to the published judgment. The `catalog.get` reply lists overridden
facts with the published and local values, recording time and reason. Local
judgments are never sent to the store. Store-mode `plan.prices` accepts `at_ms`
and reads plan metadata from the era in force.

Use `ck models workload <model> <workload> --exclude --reason TEXT` to preview
an exclusion. Add `--commit` to record it, or use `--withdraw` instead of
`--exclude` to clear the current judgment. `--exclude` cannot be combined with
`--default`, `--minimum`, or `--withdraw`.

Tests check that the list above names exactly the tools in the protocol
crate's `TOOLS` constant
(`wire_fact_table::the_module_surface_doc_lists_exactly_the_served_tools`),
and that the manifest and the dispatch table list the same tools
(`route::the_manifest_and_the_dispatch_agree_on_which_tools_exist`). Both are
in `crates/fusiform-module/tests/it/`. Request
and response fields are in [`wire-contract.md`](wire-contract.md).

For whole-catalog reads, `paged: true` enables greedy 3 MiB whole-provider
pages, ordered by provider id. Forward `next_page_token` as `page_token` with
the same filters until absent. Tokens preserve page one's version and resolved
instant; a changed version is refused with code `catalog_changed` and requires
restarting from page one.
Paging cannot be combined with provider/model selectors or a billing plane.
An unpaged whole-catalog read over the 4 MiB reply limit is refused with
`bad_request` naming `paged: true`, never truncated
(`route::paging_tests::pages_cover_whole_providers_in_order_and_scope_disclosures`,
`route::paging_tests::continuation_after_era_write_is_refused`,
`route::paging_tests::an_unpaged_whole_catalog_over_the_frame_limit_is_refused_never_truncated`).

Every tool name contains a dot (`catalog.*` for the observed plane, `plan.*`
for the curated one). An MCP gateway that accepts only `[A-Za-z0-9_-]+` tool
names will not expose them; fusiform's consumers call them through the
supervisor (subc), which routes each tool call to the module.

Automations discovers `catalog.get` through `tool-provider/v1` and calls it on
the same tool surface as classic callers. On routes the supervisor stamps
with a flow ID, Fusiform refuses every other operation, including other reads,
write previews and discovery itself. The `head`, `worker` and `reader` presets
advertise no tools. See [tool discovery and flow calls](wire-contract.md#tool-discovery-and-flow-calls).

## 2. Manifest

`ck-fusiform` registers with this manifest (`fusiform_module::manifest()` in
`crates/fusiform-module/src/lib.rs`):

| Field | Value | Why |
| --- | --- | --- |
| module id | `fusiform` | |
| trust tier | first-party | |
| provides | one tool provider with the tools above, and one management surface with the `plan.prices` query | phones can call only the management form; `catalog.get` has no duplicate management operation, because Automations refuses a name declared on both surfaces |
| `identity_scope` | empty | the answer does not depend on the caller's project or session |
| concurrency | module-managed | |
| `emits_push` | `false` | fusiform is pull-only |
| `sub_supervises` | `true` | |
| self signal | `catalog_poll`: a poller with effect `observe`, anchored to a fixed interval, literal ordinary cadence of ten minutes, domain `published-store` | the poller checks about every ten minutes in steady state and every minute while recovering |
| provenance | the build's git commit when stamped, otherwise "never derived" | see §5 |
| capabilities | provides `subc_protocol::scope::BIND_NO_PROJECT_CAPABILITY`, `flow-scopes/v1` and `tool-provider/v1` | no project field is read from `route.bind`; flow-stamped binds can read the catalog, and the tool provider serves discovery |
| `hosts_third_party_code` | `false` | no third-party code runs inside the module |
| provider declarations | `callosum`: version 1, one phone operation, the `plan.prices` query on the management surface, audience `phone` | the phone's plan picker for sign-ins reads it; it is a query, so the phone gets a read and nothing else |
| storage bindings | none declared | the module makes no storage claim; the supervisor assigns the store and sends its descriptor in the handshake |

`route::the_manifest_declares_what_is_true_and_omits_what_is_not` pins the
trust tier, the absent storage bindings, the project-free bind capability and
the empty `identity_scope`.
Connected Devices offers `plan.prices` to the phone because the manifest
declares it for `callosum`, and
`route::the_manifest_declares_plan_prices_to_the_phone` pins that declaration,
`hosts_third_party_code: false`, and that the named operation is a query.
The call is described in
[`wire-contract.md`](wire-contract.md#the-management-operation-for-phones).
Each tool's input schema in the manifest names exactly the fields its
request type decodes, so a caller that validates its arguments against the
schema can use every argument the route accepts
(`route::every_tool_schema_names_exactly_its_request_fields`).

`ck-fusiform --manifest` prints the manifest as JSON with an empty top-level
`runtime_computed` array, without connecting to a daemon
(`manifest_probe::the_daemon_binary_answers_manifest_and_version_with_no_daemon`).
`ck-fusiform --version` (or `-V`) prints the binary version, the build
revision and the protocol crate version, also without a daemon.

## 3. Lifecycle

1. The module connects to the supervisor and opens the database named by the
   `HELLO_ACK` storage descriptor without waiting for a settings view. It checks
   for legacy catalog history before opening it for writing (see §1).
2. After migrations, the module reads which signed release is already stored,
   advances the catalog version, and initializes trust. With a signing-key list
   configured, reads still wait for proof against the vault.
3. The module opens the store for reads without waiting for the durable
   history metrics. It loads those metrics in the background before starting
   the poller, which checks the signed head at once, and checks when the computer
   wakes if a check was due. Local restore acknowledgments and reads of the
   daemon's cached signing key list still run every minute without asking the
   online store for those checks. If a changed key list makes work due, the
   poller checks online at once.
   With a signing-key list configured, the poller also proves the stored
   catalog, so it starts before the model counts and the last write are known.
4. One minute after opening the store for reads, a read-only pooled
   connection runs `PRAGMA quick_check` on the blocking pool. The result, time
   and duration are retained for health; neither the scan nor a failure stops
   reads or polling.

If the store doesn't open because the disk is full or a read or write failed for the
moment, the module tries again by itself: after a second, then after pauses that
double up to a minute. Once it opens, the start goes on from step 2 as usual
(`main.rs`: `a_store_that_could_not_be_written_opens_later_without_a_restart`). A
damaged store, one that a newer version has written, and a missing permission are
final until the module is restarted (`open_failures.rs` in `fusiform-store`).

Tool calls before the store is open are refused with `unavailable`. On a fresh
store, status reports a null release and zero counts until a release applies;
other calls still return `unavailable`, never an empty catalog. Requests run
off the connection's reader thread, so one slow read does not block health
replies or other calls
(`request_serving::blocked_request_keeps_reader_runtime_responsive`).

## 4. Signed release polling

The poller verifies the signed head and release chain before applying any
changes. An unchanged head adds no observation. A failed check leaves the
current catalog in force; health and `catalog.status` report the error until
another check succeeds. The poller verifies a release and its curation before
changing the database, and applies replay batches atomically.

## 5. Build identity

`scripts/release-build.sh` builds release binaries with `CK_BUILD_REV` set to
the full commit hash and refuses a dirty tree. An ordinary `cargo build`
leaves it unset, and the binaries report the revision as `unknown` and the
manifest provenance as never derived
(`route::an_unstamped_build_names_why_its_commit_is_absent`).
`fusiform_protocol::BUILD_REV` names whoever compiled the protocol crate, so a
consumer that compiles it in sees its own build, not fusiform's.

## 6. Health

The health report is computed from in-memory signals only: no lock, no disk.

`status` is for programs. `summary` is one or two plain sentences for a person: what the
state means and what to do. It is what `ck health` and the desktop app show. `detail` is
for engineers; `ck health fusiform --verbose` shows it. Each report that isn't `ok` has a
summary, and so has a clock that is behind. If several things are wrong, the summary is
about the one to act on first, and the detail names them all (`health.rs`:
`each_reason_tells_a_person_what_to_do`).

| Status | When |
| --- | --- |
| `failing` | no store is open, so no read can be answered (`health.rs`: `no_store_is_failing_regardless_of_everything_else`). The detail names the reason, and says so if the module is trying again (§3) |
| `degraded` | no head has been verified yet, the last verified head is more than 4 minutes old while retrying or 13 minutes old at the ordinary pace, or 4 or more consecutive polls failed. A poll that verified the head, and then failed only to download the missing history of a new computer, doesn't count (`health.rs`: `store_health_degrades_for_bootstrap_staleness_and_failure_streaks`) |
| `degraded` | more than 12 minutes during a check or while retrying, or 21 minutes between checks at the ordinary pace, since the latest attempt, release verified during replay, or verified head (`health.rs`: `a_store_catchup_verifying_releases_is_not_a_silent_loop`). The time counts from now if health wasn't asked for 2 minutes or the clock jumped, because the loop sleeps together with the computer (`health.rs`: `a_computer_that_slept_does_not_make_the_loop_look_stuck`) |
| `degraded` | the startup page check returned anything other than `ok`, including an error running the check (`health.rs`: `store_quick_check_failure_is_degraded_with_the_sqlite_result`) |
| `degraded` | `bus_unreachable`: the catalog publisher has had no usable ck-bus connection for at least 60 seconds, counted from publisher startup if it has never connected |
| `ok` | a recently verified head with no sustained fetch, storage or bus problem. While the history of a new computer is loading, the detail says so, and a release verified in the last 4 minutes counts like a head (`health.rs`: `a_history_that_takes_longer_than_a_head_stays_fresh_is_ok`) |
| `ok` | the current catalog of a new computer is served, and the network or the server kept its history from arriving. `summary` and the cause `price_history_delayed` say so until the history is installed (`health.rs`: `a_history_that_cannot_be_downloaded_is_a_note_until_it_is_there`) |
| `ok` | after an update of the program that reads more of the signed curation, while the stored curation is derived again. The detail says that the catalog is being brought up to date; reads answer from the stored catalog until the result takes its place. `degraded` once this fails, until a poll succeeds, or if no release was verified for 4 minutes (`health.rs`: `a_curation_replay_is_ok_until_it_fails_or_stops`) |
| `ok` | the newest signed change in the store lies more than an hour ahead of this computer's clock, and nothing else is wrong. The detail says by about how much the clock is behind (`health.rs`: `a_clock_that_is_behind_is_named_from_one_hour_on`) |

A missing store is checked first. A stale catalog is `degraded`, not `failing`:
fusiform can still read the last verified release.

The startup page check is considered after serving checks. A non-`ok` result
lowers `ok` to `degraded`, never raises health to `failing`, and is appended to
the detail when serving is already unhealthy. Serving and polling continue;
see [`backup-and-restore.md`](backup-and-restore.md) §4 for investigation and
restore guidance.

A clock that is behind never stops reads: they are answered as of the newest
signed change ([`data-model.md`](data-model.md) §3.5). Prices that start later then
start late, and only a person can set the clock, so the detail names it. The status
stays what it is without it: `ck upgrade` waits until a module that was `ok` says so
again and takes the update back otherwise, so such a computer could never be updated.
The sentence is appended to any other problem. `ck doctor` has a warning of its own
for it.

The bus reason clears on reconnect, including when the catalog has not changed.
It does not prevent startup or catalog reads and does not override a serving
failure. Readers can still poll the catalog while change notifications are
unavailable.

Every report carries the metrics it was derived from
(`health.rs`: `the_report_always_carries_the_numbers_it_was_derived_from`).
Names starting `process_` count what the current process has done since it
started; catalog-history metrics survive a restart, while `store_open` and
`store_quick_check` describe the current handle and the pages checked at startup
(`restart_adoption::every_metric_is_process_scoped_by_name_or_survives_a_restart`,
`restart_adoption::the_metric_names_are_pinned`):

| Metric | Scope |
| --- | --- |
| `process_poll_attempts`, `process_polls_recorded`, `process_polls_unrecorded` | process |
| `process_consecutive_failures` | process |
| `process_store_poll_failures`, `process_store_poll_error` | current consecutive failure count and most recent error text; a successful poll resets both |
| `process_attempt_age_ms` | process |
| `process_bus_unreachable_age_ms` | elapsed milliseconds since the outage began (or publisher startup if never connected); `null` before the publisher starts or while connected |
| `failures_ever`, `last_failure_age_ms`, `last_failure_class` | local process; signed-store poll errors have no class, so `last_failure_class` is `null` |
| `observation_age_ms`, `last_write_age_ms`, `model_count`, `models_priced` | catalog |
| `store_open` | process state |
| `store_quick_check` | observation of store pages: `{ result, checked_at_ms, duration_ms }`, or `null` until a check finishes |

Model counts are cached from the same store aggregates used by `catalog.status`,
at startup and after applying a new signed release; checks that find an
unchanged head leave them unchanged.
Before the first successful count, `model_count` and `models_priced` are `null`.
With a signing-key list configured, or on a new computer, the catalog can already be
served then.
An age that has never been set is `null`, not zero.

Health checks that the poll loop is active and the published
head was verified. A check that finds the same head counts as an attempt but
does not write an `observation` row in SQLite or refresh the catalog's observation age.
A single failed head check does not change a healthy status; the error remains in
the detail and metrics. Signed-store poll errors count even after they recover
but do not have a `last_failure_class`. `catalog.status` shows stored
`observation` rows: publisher history imported from the signed base, plus
`changed` rows written by release replay. It does not list local head checks.

`store_quick_check.result` is `ok` or the first row returned by SQLite; if the
check itself errors, it holds the error text instead. `checked_at_ms` is the
Unix-epoch time when the check started and `duration_ms` is its elapsed time.
The startup check runs once in the background. It does not certify later
writes, and a rebuild's check of the replacement database takes precedence.
Health reads the retained observation without I/O or a blocking lock.

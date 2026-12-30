# Operations

Task-first guide for an operator. Every command here is `ck models <verb>`,
which runs the `ck-models` binary. It talks to the running module through the
supervisor; it never opens the database. Add `--json` to any command to print
the raw tool response instead of the summary, and `--subc <path>` to name a
connection file other than the per-user default (the `SUBC_CONNECTION_FILE`
environment variable also works).

The fields each command prints are defined in
[`wire-contract.md`](wire-contract.md).

## Is fusiform healthy and current?

New published models and prices usually arrive within about ten minutes. Model
Catalog checks at startup, checks again when it wakes if a check was due, and
checks every minute after a failed check or while the catalog still needs
work.

```sh
ck models status
ck models status --polls 50
```

Read, in order:

1. `recent_polls`: the newest rows in the store's `observation` table. On a
   module these are publisher observations imported with the signed history
   base (which can include 304s, `not_modified` and `failed`) plus `changed`
   observations recorded when applied releases carry upstream changes. Local
   head checks and their failures are not rows here. A row with `changes`
   shows how many facts changed and how many models arrived or were withdrawn.
2. `failures`: present only if a `failed` observation is stored (from imported
   history). It shows the total, the
   last failure's class (`network`, `http_status`, `parse`, `implausible`,
   `transient`) and
   how many stored observations back it is; pass that number to `--polls` to see it.
3. `history_begins_at_ms`: the earliest instant a point-in-time read accepts.
4. `history_loading`: present only on a new computer whose price history is still
   loading. See "The first start" below.

The supervisor's health report for the module (see
[`module-surface.md`](module-surface.md) §6) answers whether it is running and
fresh. `ck health fusiform` shows a sentence for people (`summary`), and the technical
reason (`detail`) and the metrics only with `--verbose`. Health reports this process's
signed-store poll failures, while `status` shows stored `observation` rows (publisher history imported with the base plus
release-derived `changed` rows), not local head-check failures.
`ck-fusiform --causes` prints the codes and facts apps can use for translation,
without starting the module. Catalog refusals put these facts in `detail.causes`.
The health answer carries them beside `summary`; its English sentence is
unchanged. A database error can add the store library's exact reason after
Model Catalog's reason.

The `ck models status` bus line shows publication progress and past errors, not
live connectivity. For a continuous outage of at least 60 seconds after the
publisher starts, look for `bus_unreachable` in the supervisor's module health
report. Catalog reads still work; reconnect clears the bus reason even if no
new version has been published.

An `implausible` failure in imported history means the publisher's safety check
refused a models.dev document.
If the signed store is unreachable, the module keeps serving its last verified
release. Before the first release has applied, catalog reads and writes return
`unavailable`; use status or health to check progress. Store status names the
latest error; a successful check clears it.

With a signing-key list, the module replaces a damaged database by itself
([`backup-and-restore.md`](backup-and-restore.md) §5). It can't do that if the disk
has a block that stays unreadable, because SQLite reads an old page before it
overwrites it. If `ck health fusiform --verbose` keeps saying
`could not install the published catalog` with a disk error, stop Model Catalog, move `store.db` with its `-wal` and `-shm` files
aside, and start it again. The new database has the whole catalog, but none of the
grades, marks and corrections made on this computer. Keep the moved files, and
`store.before-rebuild.db` if there is one, until you have entered those again.

### The first start

A new computer serves the current models and prices after a few seconds. The price
history needs a minute or more, and longer on a slow computer. Until it is there:

- `ck models status` says that the history is still loading, and so does
  `ck health fusiform --verbose`. Health stays `ok`. If the network or the
  server keeps the history from arriving, health also says that only the history is
  missing and that Model Catalog keeps trying. For every other reason, such as a full
  disk or a history that fails its checks, it is `degraded` after four failed attempts
  and says what to do, with a signing-key list after the first one. The same goes for
  failed checks of the published head.
- Reads with `--at`, histories, the past grades and marks of one model, and all writes
  answer `unavailable`. So does a model or provider that the current catalog doesn't
  have, because only the history knows whether it was withdrawn. After four failed
  attempts in a row the message says that `ck models status` has the reason.
- `--include-retired` doesn't show withdrawn models yet. A withdrawn price is left out
  instead of being `unpriced`. Subscription plans that were withdrawn are missing.
- Aliases, and prices that a model takes over from its creator, are left out.
- Grades and marks have the date of the newest snapshot.

Then the catalog version rises, so other programs read everything again. If the history
can't be loaded, the module tries again every minute and keeps the current catalog up
to date. You can stop it at any time: it continues at the next start.

In a build with a signing-key list this is the same if nothing about the current catalog
has to be proven by its history. For example, every key that signed it must still be
active. Otherwise nothing is served until the whole history is installed. After a stop the
quick start begins again and needs the network, and attempts that failed are repeated
after 1, 2, 5, 10 and then every 30 minutes
([`backup-and-restore.md`](backup-and-restore.md) §5). While a catalog is withdrawn,
health is `degraded`. `ck health` says so, and the reason stands in the detail
(`--verbose`).

With less than 1 GB of free disk space, nothing is served until the whole history is
installed.

An upgrade from direct models.dev polling archives a recognized old database
and its SQLite sidecars together, then starts fresh. If an upgrade stops with
`store.db.archive-pending` beside the database, leave the intent file and all
database files in place. The next start finishes the same archive and removes
the intent after the new store has advanced beyond the archived catalog version.
A version before the one that writes the intent in one step could leave a part of it
there. The next start then writes it again if nothing was renamed yet. Otherwise it
stops, and `ck health fusiform --verbose` names the file and what to do.
`ck models status` names the archive for the life of that process.
Re-enter any local grades, efforts or marks you still want using the judgment
tools; the archive remains available for reference.

## Read the catalog

```sh
ck models get --provider anthropic
ck models get --provider anthropic --model claude-sonnet-4-5
ck models get --provider anthropic --model claude-sonnet-4-5 --rates
ck models get --capabilities
ck models get --provider openai --model gpt-5 --at 1786500000000
ck models get --provider P --model M --include-retired
ck models get --provider openai --auth-method chatgpt
```

- `--provider` takes a models.dev provider slug. An unknown slug is refused
  rather than answered with zero models.
- `--model` requires `--provider`, or names both as `<provider>/<model>`. With
  `--provider`, it is that provider's own id, which can contain slashes and even
  start with the provider's name (`--provider openrouter --model
  openrouter/pareto-code`). If no such id exists, `ck models` tries it without
  the leading `<provider>/`.
- `--rates` keeps only `rate.*` facts; `--capabilities` keeps `capability.*`
  and `limit.*`.
- `--at` takes epoch milliseconds and replays the catalog as it stood then.
  It is refused for an instant before `history_begins_at_ms`.
- `--auth-method` selects a billing plane and requires `--provider`; it cannot
  be combined with `--at`. See [`billing-planes.md`](billing-planes.md).

Without `--provider`, `get` automatically reads whole-provider pages and merges
them before rendering or `--json` output. A catalog change during the read
discards partial pages and restarts from page one; after three restarts the CLI
fails clearly rather than displaying a mixed catalog. Provider reads stay
unpaged (`paging_tests::whole_catalog_requests_page_but_provider_reads_do_not`,
`paging_tests::paging_loop_restarts_snapshot_refusals_and_bounds_restarts`).
Direct tool consumers should use `paged: true` and forward `next_page_token`
as `page_token`, retaining all filters, until it is absent. See the
[wire paging contract](wire-contract.md#whole-catalog-paging) for snapshot
consistency and 3 MiB page sizing. An unpaged read whose reply
is larger than 4 MiB is refused with a sentence that names the paged form.

## See how one fact changed

```sh
ck models history --provider anthropic --model claude-sonnet-4-5 --fact rate.input
ck models history --provider anthropic --model claude-sonnet-4-5 --fact existence
```

Each era shows its value, its boundary instant, its boundary kind, and for an
observed change the window the change happened in. A `corrected` era shows the
correction's window and reason. An empty history says which cause applies: an
unknown model is refused, a rate served by inheritance or an alias names the
row whose history to ask for, and a curated row names its source.

## See subscription prices

```sh
ck models plan-prices
ck models plan-prices --provider openai
ck models plan-prices --provider openai --at 1786500000000
```

Each row shows its price or the reason it has none, its source, and its review
date; overdue rows are flagged. A provider with no curated rows is refused as
uncurated. See [`plan-prices.md`](plan-prices.md).

## Correct a fact fusiform recorded wrongly

Use this when a parser defect made fusiform record a wrong value for a past
window, the defect is fixed, and a poll since the fix has recorded the right
value. A correction makes reads inside the window withhold the fact; it never
changes a value.

1. Find the window. `affected_from` is the earliest plausible instant the bad
   value could have been recorded; when unsure, go earlier. `affected_until`
   is when the fix landed.
2. Preview:

   ```sh
   ck models correct --provider P --model M \
     --field rate.input --field rate.output \
     --from 1786000000000 --until 1786400000000 \
     --reason <finding>
   ```

   `--field` takes the fact key as `get` and `history` print it, also for media
   prices, modes and context tiers, and may be repeated. `--reason` names the
   finding document: the written defect report that explains what was wrong and
   when, for example its path or URL.
   The preview lists each fact and the value that stays in force.
3. If it is refused, read the message. "Poll first" means the value in force
   was itself recorded inside the window: wait for the next poll (or for the
   fixed parser to run), then retry.
4. Commit by adding `--commit` to the same command.

Verify:

```sh
ck models get --provider P --model M --at <an instant inside the window> --json
```

The fact is absent from `models` and named under `withheld` with the
correction. `ck models history` shows a `corrected` era.

Reverse: there is no delete. A correction recorded in error stays on the
record; tell consumers which correction it was. Corrections cannot reach past
the instant they were recorded, so a read of the present is never withheld.

## Mark a poll as a representation change

Use this when a poll's eras record fusiform changing its own representation of
values (for example a serialization change) rather than the upstream changing
its data. The mark stops `last_changed_at_ms` in `catalog.history` from
reporting that poll as a change. It changes no stored value.

1. Find the observation id with `ck models status --polls N --json`. While a new
   computer loads its price history, there are no ids: the history brings others.
2. Preview:

   ```sh
   ck models mark-artifact --observation 1234 --reason <evidence>
   ```

   The preview shows the poll's instant, how many eras it wrote, and how many
   restate the claim already in force. Only the restating eras are excluded;
   a genuine change in the same poll still counts.
3. Commit by adding `--commit`.

Verify: `ck models history` for an affected fact shows a `last_changed_at_ms`
earlier than the marked poll.

Reverse:

```sh
ck models retract-artifact --observation 1234 --reason <why> --commit
```

The retraction is appended after the mark; both stay on the record. The
preview reports whether there was a live mark to take back.

## A review gate failed in CI

A test failing with "NOT A BUILD FAILURE" or "past its review date" means a
curated claim's review date passed or the embedded seed aged past its limit.
Nothing in the code changed. Follow [`curated-data.md`](curated-data.md) §6.

## Check which build is running

```sh
ck-fusiform --version
ck-fusiform --manifest
```

`--version` prints the binary version, the build revision (`unknown` for an
unstamped development build) and the wire schema version. `--manifest` prints
the registration manifest, including the build provenance. Neither needs a
running daemon.

## Read the module log and file a problem report

Model Catalog writes its own log lines in the shared `cortexkit-log/v1` format to
date-stamped files in `logs/` inside its data directory:

- Directory: `<data home>/cortexkit/fusiform/logs/`, where `<data home>` is
  `$XDG_DATA_HOME` when set, otherwise `%LOCALAPPDATA%` on Windows and
  `~/.local/share` on Linux and macOS.
- File name: `fusiform.<YYYY-MM-DD>.log` by UTC day (`fusiform.2026-12-23.log`,
  for example). Segments older than 14 days are removed at start and at day
  rollover; a day's segment is never truncated. Files and the `logs/` directory
  are owner-only (`0700`/`0600` on Unix, owner-only ACLs on Windows).

Read them with:

```sh
ck module logs fusiform
```

When checks of the online catalog begin to fail, one line says
`checks of the model store fail` with the error and its `kind`: `disk_full`,
`certificate`, `certificate_date`, `proxy`, `http_status`, `timeout`, `connection`,
`unreadable`, `signature`, `key_list` or `other`. There is another line only for a kind
that hasn't occurred since the last success. `checks of the model store work again`
ends it, with the number of failed checks as `count`.

The lines do not also go to stderr, because the daemon captures stderr
separately. If `logs/` cannot be opened at start, logging falls back to stderr
(so the daemon's capture has the lines) and keeps serving; a later write failure
(such as a full disk) is counted and swallowed, never failing a request. Logging
creates no background threads or file locks, so stopping the module works as
before.

`CK_LOG` sets the level filter (default `info`), for example
`CK_LOG=debug` or `CK_LOG=warn` in the module's environment.
Dependencies log under `fusiform.dep.<crate>` and default to `warn`.

Lines emitted before the logger starts (unknown-option and top-level startup
errors), `--version`, `--manifest`, `--help` and `ck-fusiform doctor ...` keep
their plain stderr/stdout behaviour, and `ck models` output is unchanged.

`ck doctor --issue` reads `logs/*.log` and includes only lines whose message
text is listed in `doctor-manifest.json` (embedded in `ck-fusiform` and printed
by `ck-fusiform doctor manifest`). Only the allow-listed fields on those
templates are published (`count`, durations in ms, the `kind` of a normalization or
of a failed check, and the slow-request `tool_code`, `shape_code` and `phase_code` codes, with `shape_code`
omitted when there is none); paths, errors, row details and everything else stay
on this computer. Keep the
manifest in sync with logging calls by installing and running the generator
from the repository root:

```sh
cargo install cortexkit-log-manifest --version 0.3.4 --locked
cortexkit-log-manifest --crate crates/fusiform-module --crate crates/fusiform-store \
  --out crates/fusiform-module/doctor-manifest.json
cortexkit-log-manifest --crate crates/fusiform-module --crate crates/fusiform-store \
  --out crates/fusiform-module/doctor-manifest.json --check
```

CI and `scripts/gate.sh` run the `--check` command.

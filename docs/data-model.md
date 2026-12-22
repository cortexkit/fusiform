# Data model

Fusiform keeps one SQLite database per host, opened through `cortexkit-store`
from the storage descriptor the supervisor sends in its connection handshake
(see [`module-surface.md`](module-surface.md)). This document describes what
that database holds and the rules every write follows. The served shape of
the same data is in [`wire-contract.md`](wire-contract.md).

Test names below are libtest paths inside each crate's integration target
(`--test it`), for example `history::a_restore_cannot_rewind_the_catalog_version`
in `crates/fusiform-store/tests/it/history.rs`.

## 1. Tables

Tables, as shipped: `observation`, `era`, `catalog_version`,
`observation_artifact_event`, `plan_price_era`, `curated_model_era`,
`quality_grade_era`, `model_mark_era`, `fact_override_era`, `cache_lifetime_era`,
`effort_grade_era`, `workload_effort_era`, `override_grade_era`,
`override_effort_grade_era`, `override_workload_effort_era`, `override_mark_era`,
`store_release`, `store_document_era`,
`cortexkit_schema_version`, `cortexkit_fence`, `cortexkit_owner`.

- `observation`, `era`, `catalog_version`, `observation_artifact_event`,
  `plan_price_era`, `curated_model_era`, `quality_grade_era`, `model_mark_era`,
  `fact_override_era` and `cache_lifetime_era` are fusiform's own, created by the migration chain in
  `crates/fusiform-store/src/schema.rs` under the namespace `catalog`.
- `cortexkit_schema_version` belongs to the store crate and records which
  migrations have been applied.
- `cortexkit_fence` belongs to the store crate and is created on the first
  fenced write, not at open. A store that has been opened and never written to
  does not have it, and that is not a fault.
- `cortexkit_owner` belongs to the store crate and records the module ID and
  storage namespace. A writer open with a different owner is refused.

The list above is held against a real store in both directions by
`schema_doc::the_design_note_names_the_tables_that_exist`: a table the store
creates and this list omits fails it, and so does a name here that the store
does not create.

### 1.1 Migrations

| Version | Adds |
| --- | --- |
| 1 | `observation`, `era`, `catalog_version`, and the point-in-time and uniqueness indexes on `era` |
| 2 | a partial index over corrected eras, so a read can ask cheaply whether a correction covers its instant |
| 3 | an index on `era.observation_id`, which `catalog.status` uses to count what each poll wrote |
| 4 | a first artifact table, replaced by version 5 |
| 5 | `observation_artifact_event`, an event log of artifact marks and retractions |
| 6 | `plan_price_era` |
| 7 | `curated_model_era` |
| 8 | `quality_grade_era`, with a one-time import of the frozen grade snapshot |
| 9 | `fact_override_era`, dated history of guarded fact overrides |
| 10 | `quality_grade_era.grade`, with an exclusive chat-pair or non-chat-number CHECK |
| 11 | `model_mark_era`, with a one-time import of 107 operator decommissioned keys |
| 12 | `cache_lifetime_era`, with a frozen first-served history of prompt-cache rules |
| 13 | `quality_grade_era.kind`, separating media judgments and withdrawals by task |
| 14 | `quality_grade_era.graded_effort`, effort grade and workload judgment eras (including exclusion), local override eras, consumer cursors and document eras, and nullable plan metadata |
| 15 | `decision` kind in `quality_grade_era` and `override_grade_era`, with all existing grade rows and ids preserved |
| 16 | nullable `store_release.curation_skips_json` for replaying curation after a reader upgrade |
| 17 | nullable `plan_price_era.name` for dated display names; existing rows keep no name |

A store whose recorded schema version is newer than the running binary's chain
is refused at open, and the error names the store's version. To roll back to a
reader that does not know the new schema, restore the pre-migration database copy
(`schema_doc::a_store_written_by_a_newer_binary_is_refused`). Migrations 4, 6,
7, 8, 9, 10, 11, 12, 13 and 15 are tested against stores that already hold rows
(`schema_doc::the_artifact_table_arrives_on_a_populated_store`,
`schema_doc::the_plan_price_table_arrives_on_a_populated_store`,
`schema_doc::the_curated_model_table_arrives_on_a_populated_store`,
`schema_doc::quality_grade_v8_import_preserves_exact_rows_on_populated_v7`,
`schema_doc::fact_override_v9_migrates_populated_v8_and_older_binaries_refuse_it`,
`schema_doc::quality_grade_v10_preserves_populated_v8_and_checks_exclusive_dimensions`,
`schema_doc::cache_lifetime_v12_backfills_populated_v11_and_reopen_preserves_history`,
`quality_kind_migration::v13_preserves_every_old_column_and_checks_kinds`,
`quality_kind_migration::v15_preserves_v14_grade_rows_and_accepts_decision`).

## 2. Observations

One `observation` row is written per poll, whatever happened. Columns:

| Column | Meaning |
| --- | --- |
| `source` | the upstream; `models.dev` is the only source |
| `observed_at_ms` | when the poll happened |
| `outcome` | `changed`, `unchanged`, `not_modified`, `failed` or `seeded` |
| `failure_class` | set only for `failed`: `network`, `http_status`, `parse`, `implausible` or `transient` |
| `detail` | producer detail for diagnostics; consumers do not branch on it |
| `normalized_hash` | hash of normalized upstream claims, plus the facts and price schedules the parser had to refuse as unreadable |
| `raw_hash` | hash of the fetched bytes; moves when the upstream reformats |
| `etag` | the upstream's validator, sent as `If-None-Match` on the next poll |
| `duration_ms` | how long the fetch took |

The rules:

1. A `failed` poll observed nothing. It never confirms current values and is
   never the near edge of an observation window
   (`history::a_failed_poll_does_not_narrow_the_window`). A `not_modified`
   poll does confirm them (`history::a_not_modified_response_does_narrow_the_window`).
2. `seeded` is not a poll. The legacy snapshot ingest and test fixtures use it
   to record when the snapshot was fetched, so a later disagreement has a left
   edge for its observation window
   (`bootstrap::the_seeded_observation_is_stamped_when_the_snapshot_was_fetched`).
3. The confirming outcomes are listed once in the domain and once in a partial
   index; `seed_boundary::the_schema_index_matches_the_domain_list` holds the
   two together.
4. The failure class round-trips through its stored word, and an unknown word
   reads back as no class rather than a guess
   (`failure_class_roundtrip::an_unknown_word_reports_no_class_rather_than_guessing`).
5. Reformatted bytes with the same normalized content are not a change
   (`tick::reformatted_bytes_do_not_produce_a_change`).

## 3. Eras

An `era` row states that one fact held one value from an instant onward. The
fact is identified by `(source, provider_id, model_id, fact_key)`; the value is
`value_json`, in the served vocabulary (see
[`wire-contract.md`](wire-contract.md) §4).

### 3.1 Append-only

The store never updates or deletes a row in `era`, `observation`,
`observation_artifact_event`, `plan_price_era`, `curated_model_era`,
`quality_grade_era`, `fact_override_era` or `cache_lifetime_era`, with two
exceptions. A reader upgrade can rebuild curation-derived rows (see
[Published store](#published-store)). And when a release carries a
change that was observed before a correction made on this computer, but arrives
after it, the `value_json` of that correction is set to the changed value. That
column of a correction is a copy of the claim in force and not a claim of its own
(§5). An outdated copy would hide the signed change, because reads take the
newest row. Corrections in the signed history base are never touched
(`fingerprint::a_late_change_updates_only_corrections_made_on_this_computer`).

- There is no `valid_to` column. An era ends where the next era for the same
  fact begins.
- There is no `is_current` flag. The value in force at instant T is the era
  with the greatest `boundary_at_ms` not exceeding T.
- A model that disappears gets only an `existence` era with value `"absent"`.
  If the model is still present, a rate that disappears gets an era whose
  value is unpriced with reason `missing_rate`; a limit or capability that
  disappears gets `null`. The old value stays readable
  (`ingest::a_disappeared_model_is_tombstoned_and_stays_readable`,
  `ingest::a_withdrawn_rate_is_tombstoned_rather_than_left_current`,
  `ingest::a_withdrawn_limit_becomes_null`).
- A correction is a new era with boundary kind `corrected` (§5), never an
  edit.
- Two eras for one fact at the same instant are refused by a unique index
  (`history::one_fact_cannot_have_two_eras_at_the_same_instant`), and a batch
  of eras is written all or nothing
  (`history::a_batch_of_eras_is_all_or_nothing`).
- Every write goes through the store crate's single-writer fence, which
  checks that this process still holds the writer lease before committing, so
  a superseded writer cannot write
  (`every_write_is_fenced::no_write_escapes_the_fence`).

### 3.2 Boundary kinds

`boundary_kind` is a closed vocabulary enforced by a `CHECK` constraint:

| Kind | Meaning | `prior_observation_at_ms` |
| --- | --- | --- |
| `observed` | a poll saw the value change | required: the previous confirming observation |
| `asserted` | the source stated the effective instant | absent |
| `seed` | the start of known history, not an observed change | absent; `observation_id` must also be absent |
| `corrected` | fusiform's own record was wrong over a window | absent; the four correction columns of §5 are required |

For an `observed` era the change happened somewhere in
`(prior_observation_at_ms, boundary_at_ms]`, and that window has positive
width (`history::an_observation_window_is_never_zero_width`). A seed era claims
no window (`seed_boundary::a_seed_boundary_claims_no_window`). The schema and
the encoder agree on the vocabulary in both directions
(`boundary_vocabulary::every_kind_the_encoder_produces_is_accepted_by_the_schema`,
`boundary_vocabulary::the_schema_accepts_no_kind_the_encoder_cannot_produce`).

### 3.3 What opens an era

Ingest diffs the normalized document against the values in force and writes
only facts whose value changed
(`ingest::re_ingesting_the_same_document_writes_nothing`,
`ingest::one_rate_change_opens_exactly_one_era`). Values are compared as
parsed JSON, not as text, and with every field fusiform adds removed first.
The diff calls `upstream_claim_of` in `crates/fusiform-store/src/ingest.rs` to
ignore producer annotations on historical values. The catalog digest hashes
the incoming projected JSON strings directly. Keep producer annotations out
of that projection, and strip any that exist in historical values when
comparing claims
(`ingest::a_producer_annotation_moves_neither_the_digest_nor_the_diff`,
`ingest::the_digest_moves_exactly_when_the_diff_does`).

An unreadable model member is not evidence that the upstream withdrew it.
Ingest writes no era for an affected fact or an unreadable price schedule; held
values keep their original boundaries while readable siblings still land. A new
model has no previous value to keep. If a later poll actually omits the claim,
the usual withdrawal rules apply. When it becomes readable again, ingest writes
an era only if the claim differs from the one in force. Refused scopes are part
of the poll digest so a genuine omission cannot compare equal to an unreadable
claim. The poll logs the refusal and exposes counts in `catalog.status`.

Store mode, where fusiform reads signed releases from the curated store instead
of polling models.dev, decides eras with the same planner a poll uses (it
compares each fact with the era in force, through `upstream_claim_of`). It runs
that planner over the verified state the release produces, for the models the
release touches. The release's individual operations rebuild that state; they
are not era boundaries. The comparison sees earlier stored eras, including those
written by previous releases in the same transaction, so a model that returns
with unchanged facts gets no new eras for them, and a withdrawn model gets one
`existence: absent` era, as a poll would write. A release covers the net change
since the previous release, so polls in between can record intermediate values
that the release does not.

Order matters only where the upstream's order is meaningful: reordering a
modality list is not a change, reordering reasoning option values is
(`ingest::reordering_a_modality_array_is_not_a_change`,
`ingest::reordering_reasoning_option_values_is_a_change`).

### 3.4 Point-in-time reads

A read at instant T serves, per fact, the era with the greatest
`boundary_at_ms <= T`. The boundary is inclusive: a read at the boundary
instant gets the new value
(`serve::a_read_at_a_boundary_instant_returns_the_new_value`). Facts resolve
independently (`serve::facts_that_moved_at_different_times_resolve_independently`).

When T falls strictly inside a later era's observation window, the served
value may already have changed. The read still serves it and reports the
bracket as `uncertain` on the wire. Both bracket endpoints are themselves
certain instants
(`uncertain_reads::the_bracket_comes_from_the_next_era_and_excludes_both_endpoints`),
and the current value is never uncertain
(`uncertain_reads::the_current_value_is_never_stale`).

## 4. The catalog version

`catalog_version` is a single row. Each poll that writes eras advances it to
`max(now_ms, current + 1)` in the transaction that writes the eras. Committed
corrections, quality grades and withdrawals use the same advancement function
in the transaction that appends their rows. Previews, and the one-time import
of compiled-in grades when schema v8 first moved grades into the store, do not
advance it. The version row's `observation_id` is null for corrections and
grade writes, which have no poll.
Because the next value
is at least the wall clock, restoring an older copy of the database cannot make
the version go backwards (`history::a_restore_cannot_rewind_the_catalog_version`,
`store_durability::a_restore_rewinds_the_row_counts_but_not_the_catalog_version`),
and a clock that steps backwards still yields a larger value
(`history::the_catalog_version_survives_a_backwards_clock`). A failed poll does
not advance it (`tick::a_failure_does_not_advance_the_version`).

The version answers "has anything changed since I last looked". It does not
identify a snapshot; see [`wire-contract.md`](wire-contract.md) §3.

## 5. Corrections

A correction records that fusiform's own record of one fact was wrong over a
window. It is an era with `boundary_kind = 'corrected'` carrying four columns
that are required together and forbidden otherwise:

| Column | Meaning |
| --- | --- |
| `corrected_fields_json` | the field ids the correction names |
| `affected_from_ms` | start of the bad window; a lower bound, set to the earliest plausible instant when the true start is unknown |
| `affected_until_ms` | when the fix landed and fusiform stopped recording the bad value |
| `correction_reason` | a reference to the finding document (a defect report) that explains why the record was wrong |

The rules:

1. A correction carries no value of its own. Its `value_json` repeats the value
   in force (§3.1). The value in force after the window was
   written by an ordinary poll once the fix landed
   (`correct::a_correction_does_not_move_the_current_value`).
2. A read at an instant inside `[affected_from_ms, affected_until_ms]`, both
   ends included, refuses that fact instead of serving the recorded value
   (`corrections::a_read_inside_a_corrected_interval_refuses`,
   `corrections::both_endpoints_are_inside_the_corrected_interval`). The
   catalog read omits it and names it as withheld
   (`corrections::the_bulk_read_omits_a_corrected_fact`).
3. A correction is scoped to the fact it names
   (`corrections::a_correction_is_scoped_to_its_fact`), and the recorded value
   is still reachable through history (`corrections::the_recorded_value_is_still_reachable_deliberately`).
4. A correction cannot reach past the instant it is recorded, so it can never
   refuse a read of the present
   (`correction_never_denies_now::a_correction_cannot_refuse_a_read_at_now`).
5. The planner refuses, collecting every reason at once
   (`correct::all_refusals_are_collected`): a fact with no history
   (`correct::correcting_a_fact_with_no_history_is_refused`), a window that
   contains the value currently in force
   (`correct::a_window_containing_the_current_value_is_refused`), a value that
   did not change across the window
   (`correct::a_correction_with_nothing_to_repair_is_refused`), an identical
   correction recorded twice
   (`correct::an_identical_correction_is_refused_the_second_time`), and a store
   that changed between planning and applying
   (`correct::a_poll_between_plan_and_apply_is_refused`).

How an operator writes one is in [`operations.md`](operations.md).

## 6. Artifact marks

Some polls write eras that record fusiform changing its own representation
rather than the upstream changing its data. An operator can mark such a poll;
the mark is a row in `observation_artifact_event`:

| Column | Meaning |
| --- | --- |
| `observation_id` | the marked poll |
| `action` | `marked` or `retracted` (closed by a `CHECK`) |
| `reason` | a reference to the evidence that the poll was, or was not, a representation change |
| `recorded_at_ms` | when the event was recorded |

The current state of a poll is its newest event. A mark excludes the poll's
restating eras (eras whose value states the same upstream claim as the one
already in force) from the `last_changed_at_ms` derivation; a genuine change
written by the same poll still counts
(`ingest::a_real_change_inside_a_marked_poll_is_kept`). A retraction appends
an event rather than removing the mark, so the history of the claim survives
(`ingest::a_retracted_mark_stops_excluding_and_stays_on_the_record`). A mark
changes no era and no served value.

## 7. Plan prices

`plan_price_era` holds the curated subscription prices served by
`plan.prices`. It is a separate table from `era`, keyed `(provider_id, tier)`.
The full contract is in [`plan-prices.md`](plan-prices.md); the storage rules
are:

1. `boundary_kind` is always `asserted`: every row carries a date the vendor
   stated, with no fetch behind it. Any other kind is refused by a `CHECK`.
2. `boundary_at_ms` is the vendor's effective date. There is no column for
   when the row was committed, so a price recorded late is indistinguishable
   from one recorded on time.
3. A row is either priced (`minor_units`, `exponent`, `currency` and `period`
   all present, `refusal_reason` absent) or a refusal (all four absent,
   `refusal_reason` present). Every other combination is refused by `CHECK`
   constraints (`schema_doc::the_plan_price_table_arrives_on_a_populated_store`).
4. There is no unique key on `(provider_id, tier, boundary_at_ms)`. A
   correction of a mistyped price is a new row at the same boundary, and the
   row in force at T is the one with the greatest `boundary_at_ms <= T`.
   If several rows share that boundary, the newest `id` wins.
5. The curated file is applied on every start. Re-applying an unchanged file
   writes nothing, and a change of provenance alone is not a change
   (`schema_doc::re_applying_the_curated_file_is_a_no_op`).
6. A key that disappears from the file is tombstoned with a refusal row whose
   reason says the key is no longer carried, rather than left serving its old
   price (`schema_doc::a_key_dropped_from_the_file_is_tombstoned`).

Published plan-price documents can add backfilled boundaries. If a document
removes its latest boundary but retains an earlier one for the same tier, the
retained claim takes effect again at publication; statements about earlier
instants are unchanged. Removing only a non-latest boundary does not change the
current claim. A metadata-only edit of the current claim takes effect at
publication without restating the vendor's effective price date. `name` is
such metadata: the plan label follows the selected era without becoming part
of the price claim's identity.

## 7a. Curated model rows

`curated_model_era` holds the history of the hand-curated model rows in
`crates/fusiform-module/data/curated-models.json` (rows for models models.dev
does not list), so a point-in-time `catalog.get` can serve the curated claim
that was in force at its instant. Current reads do not read this table: they
serve the compiled file. The rules:

1. A row is keyed `(provider_id, model_id, boundary_at_ms)` and holds the
   whole claim: `facts_json` (the row's facts as one JSON object, in the served
   vocabulary) and `auth_methods_json` (the login allowlist), with its
   provenance (`source_ref`, `established_by`, `established_at_ms`,
   `review_by_ms`). A tombstone has no facts, no allowlist and no review date,
   and carries a `tombstone_reason` instead. `CHECK` constraints refuse every
   other combination (`schema_doc::the_curated_model_table_arrives_on_a_populated_store`).
2. The file is applied on every start (`CatalogStore::append_curated_models`).
   Each served row is compared with the newest stored row for its key on the
   facts and the allowlist (as a set) only, never on provenance, so re-reading
   a page and re-dating the row writes nothing.
3. Dating: a key's first row is dated at the file row's `established_at_ms`,
   its curation date. Every later row, a changed claim or a tombstone, is
   dated at the start of the build that carries it, the instant fusiform began
   serving the new value. `established_at_ms` cannot date a later change: it
   records when the row was curated or last re-read, not when a fact on it
   changed. A start whose clock is behind the key's newest boundary writes at
   that boundary instead, so a key's history never runs backwards.
   A signed release dates every changed claim, first ones included, at its
   publication. The exception is the first claim of an announced model
   (`model.status: "announced"`): it is written at `established_at_ms`, the day
   of the maker's announcement, and again at publication, so that a withdrawal
   in between can't outlast it.
4. A key stored but no longer served by the file, because the row was removed
   or is held, is tombstoned, once. A held row with no stored history is
   tombstoned too, so releasing it later dates its first claim at the release.
5. There is no unique key, as in `plan_price_era`: rows can share a boundary
   (rule 3), and the row in force at T is the one with the greatest
   `boundary_at_ms` not exceeding T, the newest `id` breaking a tie.
6. The shipped file (five rows, none held) writes five rows on a store's
   first start, and an unchanged file writes nothing after that. These rules
   are tested in `crates/fusiform-module/src/route/curated_history_tests.rs`.

## 7b. Operator quality grades

`quality_grade_era` is an append-only table separate from upstream fact eras.
The newest insertion id for a (model key, kind) is its current judgment, regardless
of clock order. Columns:

| Column | Meaning |
| --- | --- |
| `id` | integer primary key, insertion order |
| `model` | served canonical id, a provider/model row id with no canonical id, or an independent `local:provider/model` engine key |
| `elo`, `eq` | exact JSON number tokens stored as TEXT, both present for a chat judgment, otherwise both null |
| `grade` | exact JSON number token stored as TEXT for a task judgment, otherwise null |
| `graded_effort` | effort at which the chat row's ELO and EQ were measured, or null when unknown |
| `kind` | `transcription`, `speech`, `image`, `video`, `search` or `decision` for a task judgment or its withdrawal; null for ELO/EQ or its withdrawal |
| `withdrawn` | 1 for a withdrawal with all numbers null, 0 for a complete judgment |
| `graded_by` | operator attribution |
| `reason` | why the grade was assigned or withdrawn |
| `recorded_at_ms` | when the judgment was recorded, in epoch milliseconds |

CHECK constraints require an active era to carry either `elo` and `eq` or
`grade`, never both and never neither. ELO/EQ requires null `kind`; a task
grade requires a closed-set `kind`. Withdrawals carry no numbers and target
only their own kind (null for ELO/EQ); unknown withdrawal states are prohibited.
Migration v10 rebuilds this same table to
replace the CHECK, copying every legacy column (including ids and exact TEXT
tokens) unchanged and leaving `grade` null. One table retains a single insertion
order for grades and withdrawals without merging histories across tables.
Migration v13 rebuilds it again, copying every old column unchanged and adding
null `kind`. Opening a pre-v13 store with any non-null legacy `grade` refuses
with the row count rather than guessing a task; no legacy media grades were
written to the live store. The ignored
`quality_kind_migration::rehearse_v13_on_store_copy` test opens the copy named by
`FUSIFORM_REHEARSAL_DB`, prints grade, mark and era table counts before and
after migration, and runs `quick_check`.
Migration v8 imports the frozen former grade file exactly
once, retaining its original grading time; it never imports again on reopen.
Live writes append through the writer fence and advance the catalog version
in that same transaction. The only exception for published grades is the
reader-upgrade replay described below. The store write
fence names the one grade/withdrawal INSERT and verifies every caller of the
shared version-advance helper holds the fence.

Current reads and full grade histories use the read pool. Withdrawals hide
grades from current catalog reads but remain in `quality.grades` history.
Catalog `at_ms` reads resolve quality scores, marks, graded effort,
effort-specific scores and workload facts as of their recording time. Grade
history is not upstream `catalog.history`.
See [`curated-data.md`](curated-data.md) §11.

`effort_grade_era` keeps decimal ELO/EQ tokens per `(model, effort)`.
`workload_effort_era` keeps a default and optional minimum, or a routing
exclusion, per `(model, workload)`. Both it and `override_workload_effort_era`
store `excluded` as `0` by default. An excluded row sets it to `1` and has
neither effort; a withdrawal has neither effort and is not excluded. The
tables are append-only: the latest insertion wins, and a dated read only
considers rows recorded at or before the requested time. An effort-grade
withdrawal carries no scores. Writes advance the catalog version in the same
fenced transaction. The four `override_*_era` tables keep local judgments
separate from published history.

### Published store

`store_release` records each applied release's number, signed state and
curation hashes, and local application time. The cursor advances in the same
writer transaction as the release's era rows and the local catalog version.
The first transaction checks that every catalog data table
is empty and preserves row IDs and foreign keys from `/v1/history/base.json`.
The snapshot's signed history attestation covers the hash of that file.
Release numbers follow each other without a gap, with one exception: after a
compromised signing key was cut off, the next release has the cutoff as its parent
and a number above all dropped ones. The poller checks that against the signing key
list. The store has no keys, so it accepts a gap only if the poller names the verified
parent and that parent is the cursor.
The managed store creates these tables without importing embedded history.
It obtains published history from verified releases. Until it applies the first
release, which can take a minute or more on a fresh install, catalog reads and
writes return `unavailable`. Status and health report no applied release.

`store_release.curation_skips_json` is null when a release does not update the
skip report. A marker holds the reader revision, a count and bounded sample of
skips, and the highest row ID in each curation-derived table before applying
that release. A zero-count marker clears a report when clean curation replaces
curation that had skips. Startup restores the latest report for `catalog.status`
and health only if it has skips and its curation hash still matches the cursor.
On a reader revision change, the consumer verifies the signed archive even
if the applied release is still the head. It uses the earliest positive skip
marker, not a clear marker, as the replay watermark. This is one of the two
exceptions to append-only era history (§3.1):
upgrade replay removes only curation-derived rows with IDs above the recorded
high-water marks and rebuilds those tails from the verified releases. IDs,
not effective dates, distinguish those rows because plan prices can be
backdated. The rebuild and skip-marker refresh commit together. Upstream
observations and eras, local judgments, and earlier curation rows are untouched.

`store_document_era` stores revisions of vendor documents without their own
era table. The consumer writes plan prices, curated models, fact overrides
and cache lifetimes into their dedicated era tables instead. Published plan
rows store quota value, service tiers and concurrency as nullable JSON; the
Older databases may have nulls in these columns.

ELO/EQ remains a chat judgment. Media writes require the kind's capability on
at least one current row reached by the key: audio input for transcription,
audio output for speech, image output for image, and video output for video.
Search grades instead require `model.type=search` on at least one reached row.
Decision grades require `model.kind=decision` on at least one reached row.
Each task grade is served only on reached rows that meet its rule at the read
instant, and task writes and withdrawals count only currently eligible rows.
Media eligibility does not depend on the row's primary `model.type`, so a chat
row can carry ELO/EQ and transcription quality together.
Local keys bypass catalog lookup, accept task grades and withdrawals only,
and never attach to catalog rows. All numbers must be finite and positive;
task grades compare only within a kind, with higher values better.

### Operator decommission marks

`model_mark_era` is a STRICT, append-only table with `id` (integer primary key),
`model`, `decommissioned` (INTEGER constrained to 0 or 1), `marked_by`, `reason`,
and `recorded_at_ms`. The `(model, id)` index supports newest-insertion-wins
current reads and full per-key history, independently of clock order.
Migration v11 imports the 107 keys in the frozen `decommissioned-v11.json` once,
at 1794564000000 (2026-11-13 19:20 UTC), the operator's read time for the grades
sheet's DECOMISSIONED column. The snapshot records the source sheet's filename.
Reopening never reapplies the import.
`schema_doc::decommission_v11_import_on_populated_v10_and_reopen` verifies the
populated-store migration, retained history, constraints, and older-binary refusal.

Live decommission and restore operations append through the writer fence and
advance `catalog_version` in the same transaction using `advance_catalog_version_in`,
the shared helper also used by grades.
Previews do neither. The newest row with `decommissioned = 1` serves
`quality.decommissioned: true` on all rows sharing the key; a newest 0 removes
the fact without deleting history. The key is the served canonical id, falling
back to the row id exactly as grades do. Point-in-time catalog reads use the
mark, if any, in force at the requested instant.
Current facts share the `quality_scores` attribution, whose time includes marks.
The latest mark id also participates in the page-plan cache key.
`quality.marks` lists current decommissioned keys, or one key's full history.

## 7c. Fact override history

`fact_override_era` records the compiled `fact-overrides.json` on every boot
through `CatalogStore::append_fact_overrides`. It is separate from upstream
`era` rows, so `catalog.history` still reports only upstream observations.
Current reads still use the compiled file; `at_ms` reads use the stored claim
in force, guarded against the upstream value at that same instant.

- Identity is `(provider_id, model_id, fact_key)`. `value_json` holds the
  served claim as JSON text; `replaces_json` holds the exact upstream JSON
  value expected by a replacement, or SQL NULL for `replaces: null` (an
  addition for added fact keys, a null replacement for `model.status`).
- Provenance is `reason`, `source_ref`, `quote`, optional `notes`,
  `established_by`, `established_at_ms` and `review_by_ms`. The boot diff
  compares only value and replaces for each identity. Provenance-only changes
  write nothing and retain the original stored provenance, as curated models do.
- Dating follows §7a: the first era starts at `established_at_ms`; a changed
  claim, reappearance or removal starts at boot, clamped to the newest stored
  boundary when the clock is behind. The greatest boundary not exceeding the
  requested instant wins, with newest `id` breaking ties. Before the first
  era there is no override, and the upstream row remains readable.
- A removed key gets one tombstone with a `tombstone_reason`, no claim,
  replacement, quote, notes or review date. CHECK constraints reject partial
  claims and malformed tombstones. Claims and tombstones share one fenced
  INSERT; no existing row is edited or deleted.
- A failed boot write is logged and non-fatal. Historical reads retain the
  last stored claims; current reads are unaffected.

## 7d. Cache-lifetime rule history

`cache_lifetime_era` records the expanded per-model rules from
`crates/fusiform-module/data/cache-lifetimes.json`, separately from upstream
facts. Current reads use the compiled file; dated reads apply the stored rule
in force to the upstream facts in force at the requested instant, through the
same guarded price calculation. Derived TTL rates are never stored as upstream
`era` rows or reported as upstream changes by `catalog.history`.

- The STRICT table holds `id`, `provider_id`, `model_id`, `boundary_at_ms`,
  `rule_json` and `recorded_at_ms`. `rule_json` holds the rule for that model,
  including provenance and multipliers; SQL NULL is a removal tombstone. New
  rows list only their own model in `model_ids`. Older rows may list the whole
  group.
- Migration v12 imports the frozen `cache-lifetimes-v12.json` once. Initial
  rules begin at 1794089713000 (2026-11-07T22:15:13Z), except Claude Fable 5.2
  at 1794341726000 (2026-11-10T20:15:26Z). These are first-serving instants,
  not source-review dates. `recorded_at_ms` records when the import ran.
- Every boot calls `CatalogStore::append_cache_lifetimes`. The diff compares
  the lifetimes and multipliers for each model. Group membership and provenance
  edits keep the existing era and its original provenance. Additions, claim
  changes, reappearances and tombstones begin at boot, clamped to the key's
  newest boundary if the clock moved backwards. A key's first rule with an
  `effective_at_ms` begins there instead; a signed release writes such a rule at
  that date and again at its publication. An unchanged restart writes
  nothing, and a removed rule is tombstoned only once.
- The rule in force is the greatest boundary not exceeding `at_ms`, with
  newest `id` breaking ties. Before a key's first era, or after a tombstone,
  no lifetime facts or TTL rates are added. The provider/model/boundary/id
  index supports this lookup. One fenced INSERT writes rules and tombstones;
  only reader-upgrade replay can replace a published curation tail.
- A failed boot recording is logged and non-fatal: historical reads retain the
  last stored rules, while current reads are unaffected. Billing-plane reads
  remain current-only.

## 8. What is not stored

On upstream rows, `model.name` and `provider.name` are stored per model as ordinary
eras, not derived at serve time. A rename opens a new era; a missing or empty name
is absent from the catalog, with a null withdrawal era if previously published.
The `provider.` namespace describes the offering's provider, not the creator
of the weights. Curated model names and alias labels are not written to era
history. Alias labels are served only on current reads; curated model rows are
recorded in their own table (§7a). Provider labels for both are joined from
upstream model eras (on a point-in-time read of a curated row, the label in
force at that instant), or sourced in curation for a provider absent upstream.

- Billing-plane rules, curated model rows, aliases and open-weight rate
  inheritance are applied when a read is served and are never written as eras
  (`ingest::ingested_eras_never_carry_serve_only_billing_states`,
  `route::billing_plane_tests::plane_views_never_change_stored_rows_or_catalog_version`
  in `crates/fusiform-module/src/route.rs`). A point-in-time read therefore
  replays what the upstream published, not a rule fusiform holds today. The
  curated additions to a point-in-time read are curated model rows (§7a),
  guarded fact overrides (§7c), and cache-lifetime rules (§7d), each served
  from its stored history.
- The currency provenance of a rate is attached when it is served, not stored
  (`served_vocabulary::a_stored_rate_carries_no_annotation_fusiform_invented`).
- Request header/body overrides and experimental mode selectors are never
  stored as facts. Published client packages, endpoints and request shapes are
  stored verbatim as `wire.*` claims; renderer mapping remains the consumer's
  (`served_vocabulary::unreliable_and_renderer_selecting_fields_are_not_facts`).

## 9. Concurrency

The database runs in WAL mode so reads proceed while the poll loop writes
(`journal_mode::the_store_runs_in_wal_so_reads_survive_writes`). One process
holds the single-writer lease; a second instance cannot take it
(`store_durability::a_second_instance_cannot_steal_the_writer_lease`). Reads
use separate read-only connections that refuse writes and do not wait for each
other (unit tests in `crates/fusiform-store/src/tests/read_connections.rs`).

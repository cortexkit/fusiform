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
`store_release`, `store_document_era`, `own_model_era`,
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
| 18 | `own_model_era`, private provider and model eras; no change to existing tables |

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

Migrations finish before the module opens the store for reads. The startup
`PRAGMA quick_check` is separate: it runs on a read-pool connection one minute
after the store opens for reads and records its result for health.

## 2. Observations

An `observation` row records one upstream observation. The module never polls
models.dev and writes no observation for its own checks of the signed store.
Its `observation` rows come from two places:

- the signed history base (`/v1/history/base.json`), imported on first install:
  these are the publisher's recorded observations of models.dev, which can
  carry `not_modified` and `failed` outcomes and their validators and timings;
- release replay (`crates/fusiform-module/src/store_poll/translate.rs`): a
  release that carries upstream changes writes one row with `outcome`
  `changed`, `observed_at_ms` set to the release's `upstream_observed_at_ms`
  and `normalized_hash` set to `upstream_hash`, with no `raw_hash`, `etag`,
  `failure_class` or `duration_ms`. A release with no upstream changes, an
  unchanged signed head and a failed head check write no row.

Columns:

| Column | Meaning |
| --- | --- |
| `source` | the upstream; `models.dev` is the only source |
| `observed_at_ms` | when the upstream observation happened (the release's `upstream_observed_at_ms` on release-derived rows) |
| `outcome` | `changed`, `unchanged`, `not_modified`, `failed` or `seeded`; release-derived rows are always `changed` |
| `failure_class` | set only for `failed` on imported publisher observations: `network`, `http_status`, `parse`, `implausible` or `transient` |
| `detail` | producer detail for diagnostics; consumers do not branch on it |
| `normalized_hash` | hash of normalized upstream claims, plus the facts and price schedules the parser had to refuse as unreadable |
| `raw_hash` | hash of the publisher's fetched bytes where imported; moves when the upstream reformats. Null on release-derived rows |
| `etag` | the publisher's upstream validator on imported observations where recorded; null on release-derived rows. The module never sends it: it does not poll models.dev |
| `duration_ms` | how long the publisher's fetch took; null on release-derived rows |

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
newest row. If the change was observed in the very millisecond of the correction, the
correction also moves on to the next free one, with its window unchanged, because a fact
has one row for each instant. A rebuild of the store does the same
(`fingerprint::a_correction_makes_room_for_a_change_in_its_millisecond`,
`rebuild::a_correction_makes_room_for_a_change_that_a_rebuild_brings`).
Corrections in the signed history base are never touched
(`fingerprint::a_late_change_updates_only_corrections_made_on_this_computer`).

- There is no `valid_to` column. An era ends where the next era for the same
  fact begins.
- There is no `is_current` flag. The value in force at instant T is the era
  with the greatest `boundary_at_ms` not exceeding T.
- A model that disappears gets only an `existence` era with value `"absent"`.
  If the model is still present, a rate that disappears gets an era whose
  value is unpriced with reason `missing_rate`; a limit or capability that
  disappears gets `null`, which a read serves as an absent key if the fact is a
  sparse one ([`wire-contract.md`](wire-contract.md) §4.2). The old value stays readable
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
| `observed` | an upstream observation or an applied release recorded the value changed | required: the previous confirming observation (release replay writes the previous release's `upstream_observed_at_ms`) |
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
of the catalog digest so a genuine omission cannot compare equal to an unreadable
claim. Only the publisher's normalizer produces these refusals, and it logs
them as findings; the module replays the release's resulting state and never
parses models.dev itself.

Applying a signed release from the curated store decides eras with the same
planner as the full-document test ingest (it compares each fact with the era
in force, through `upstream_claim_of`). It runs that planner over the verified
state the release produces, for the models the release touches, at the release's
`upstream_observed_at_ms`, and stamps each written era's
`prior_observation_at_ms` with the previous release's `upstream_observed_at_ms`
(`crates/fusiform-store/src/store_consumer.rs`, `write_upstream_eras`). The
release's individual operations rebuild that state; each changed fact gets one
era at the release's observation instant, not one per operation. The comparison
sees earlier stored eras, including those written by previous releases in the
same transaction, so a model that returns with unchanged facts gets no new eras
for them, and a withdrawn model gets one `existence: absent` era. A release
carries the net upstream change it publishes, so intermediate upstream values
that no release recorded are not stored as separate eras.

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

### 3.5 What "now" is

A read without an instant is resolved at the later of this computer's clock and
the newest signed change in the store. With a clock that is behind, a new
computer would otherwise serve no models, because all its facts begin with the
signed snapshot, and an older one would serve earlier prices
(`now::a_clock_that_is_behind_reads_as_of_the_newest_signed_change`,
`first_start_reads_as_of_the_newest_release_when_the_clock_is_behind`). A read
with an instant is never moved.

The newest signed change is the last date that signed releases gave to what they
put in force: `observed_at_ms` of an observation, or the publication time of
curation. What a person recorded on this computer doesn't count, because a clock
that once ran ahead would hold "now" in the future
(`now::rows_of_this_computer_do_not_move_now`). Vendor dates of plan prices don't
count either, because a price can be published before it starts
(`now::a_release_of_curation_alone_moves_now`). So a release that changes nothing
but plan prices, dated at its publication, is only served by a computer whose
clock is behind once its clock reaches that time or a later release changes
something else.

`plan.prices`, the counts of `catalog.status` and the check and boundary of a
correction use the same "now". Records of when something happened on this
computer keep its clock: `applied_at_ms`, artifact marks, and local grades, marks
and workload settings, which replace the published ones whatever their time.

## 4. The catalog version

`catalog_version` is a single row. Each advance sets it to
`max(now_ms, current + 1)` in the transaction that commits the write, using
that write's timestamp for `now_ms`. It advances when signed releases apply
(including a release that changes only curation, and the first install's base
and releases), when a local judgment commits (grade, withdrawal, workload
effort, decommission mark or restoration), when a correction commits, at every
process start, on a catalog trust transition, and on a store rebuild. Previews,
artifact marks and their retractions, and the one-time import of frozen grades
when schema v8 first moved grades into the store do not advance it. The version
row's `observation_id` is null for all of these except legacy poll-ingest
writes.
Because the next value
is at least the wall clock, restoring an older copy of the database does not make
the version go backwards (`history::a_restore_cannot_rewind_the_catalog_version`,
`store_durability::a_restore_rewinds_the_row_counts_but_not_the_catalog_version`),
and a clock that steps backwards still yields a larger value
(`history::the_catalog_version_survives_a_backwards_clock`). After a
restore it can still fall in two cases: the clock was set back too, or this write
at start fails. The store is open by then, so reads open all the same and serve the
restored version until a later write advances it. Opening the store takes a write of
its own. On a full disk that one fails first: no read is answered then, and the
module tries again until it goes through ([`module-surface.md`](module-surface.md)
§3). A failed poll does not advance
it (`tick::a_failure_does_not_advance_the_version`).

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
   That instant is "now" (§3.5), or the first one after it at which nothing is
   recorded for the fact
   (`now::a_correction_by_a_clock_that_is_behind_follows_the_value_in_force`).
5. The planner refuses, collecting every reason at once
   (`correct::all_refusals_are_collected`): a fact with no history
   (`correct::correcting_a_fact_with_no_history_is_refused`), a window that
   contains the value currently in force
   (`correct::a_window_containing_the_current_value_is_refused`), a value that
   did not change across the window
   (`correct::a_correction_with_nothing_to_repair_is_refused`), also when the
   window starts before the first record
   (`correct::a_window_starting_before_the_first_era_must_reach_a_different_value`),
   an identical
   correction recorded twice
   (`correct::an_identical_correction_is_refused_the_second_time`), and a store
   that changed between planning and applying
   (`correct::a_poll_between_plan_and_apply_is_refused`), also if the change was
   observed before the newest correction
   (`fingerprint::a_change_arriving_behind_a_correction_makes_an_older_plan_stale`).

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
5. Signed releases write these rows. First install imports the base's
   `plan_price_era` rows, and each later release applies its `plan-prices`
   document changes as described below. `CatalogStore::append_plan_prices`,
   which diffs a whole file against stored rows and writes nothing for an
   unchanged claim or a provenance-only change
   (`schema_doc::re_applying_the_curated_file_is_a_no_op`), is called by tests
   only, never at module start.
6. A key present in the previous release's document and absent in the new one
   gets a tombstone row at publication time with `refusal_reason` set to
   `UNCURATED` (no longer carried by fusiform's curated plan-price file),
   rather than left serving its old price. `append_plan_prices` tombstones a
   dropped key the same way
   (`schema_doc::a_key_dropped_from_the_file_is_tombstoned`).

Published plan-price documents can add backfilled boundaries. If a document
removes its latest boundary but retains an earlier one for the same tier, the
retained claim takes effect again at publication; statements about earlier
instants are unchanged. Removing only a non-latest boundary does not change the
current claim. A metadata-only edit of the current claim takes effect at
publication without restating the vendor's effective price date. `name` is
such metadata: the plan label follows the selected era without becoming part
of the price claim's identity.

## 7a. Curated model rows

`curated_model_era` holds the history of hand-curated model rows authored in
`crates/fusiform-module/data/curated-models.json` and published in signed
releases (rows for models models.dev does not list), so both current and
point-in-time `catalog.get` serve the curated claim in force from this table.
Neither kind of read serves a compiled file: both read claims from this table
through `PublishedCuration` (`curation/published.rs`). The rules:

1. A row is keyed `(provider_id, model_id, boundary_at_ms)` and holds the
   whole claim: `facts_json` (the row's facts as one JSON object, in the served
   vocabulary) and `auth_methods_json` (the login allowlist), with its
   provenance (`source_ref`, `established_by`, `established_at_ms`,
   `review_by_ms`). A tombstone has no facts, no allowlist and no review date,
   and carries a `tombstone_reason` instead. `CHECK` constraints refuse every
   other combination (`schema_doc::the_curated_model_table_arrives_on_a_populated_store`).
2. Signed releases write this table. First install imports the base's rows
   from `/v1/history/base.json`, which already holds their recorded boundaries.
   Each later release that changes curation compares the `curated-models`
   document with the previous release's (`document_rows` in
   `crates/fusiform-module/src/curation/published.rs`) and writes each added or
   changed unheld claim and each tombstone for a removed or newly held row at
   the release's publication instant (`published_at_ms`). Only unheld rows
   are compared, so a row held in both releases, or removed in both, writes
   nothing. Reader-upgrade replay is the one exception that can rebuild a
   curation tail (see [Published store](#published-store)).
3. A changed claim in a release is dated at publication, never backdated to
   `established_at_ms`. The exception is a newly added row with
   `model.status: "announced"` whose `established_at_ms` precedes publication:
   it is written at `established_at_ms`, the day of the maker's announcement,
   and again at publication, so a withdrawal in between cannot outlast it
   (`curation/published.rs`: `a_published_announced_row_answers_from_its_announcement`).
4. Current reads take the row in force (greatest `boundary_at_ms` at or before
   the read, newest `id` breaking a tie) and serve it when upstream does not
   have the model present and the row is not held. A point-in-time read applies
   the same rule at `at_ms` ([`curated-data.md`](curated-data.md) §4).
5. There is no unique key on `(provider_id, model_id, boundary_at_ms)`: rows
   can share a boundary, and newest `id` breaks a tie.
6. `CatalogStore::append_curated_models` is a whole-file diff for a caller that
   supplies a boot instant (`boot_at_ms`). It compares facts and allowlist (as
   a set) only, ignoring provenance; a first row starts at `established_at_ms`,
   later changes and tombstones at `boot_at_ms` clamped to the key's newest
   boundary, and removed or held keys are tombstoned once (a held row with no
   stored history included). The daemon never calls it at start: only the test
   fixture loader (`curation::load_snapshot_curation`) and tests do. Its rules
   are tested in `crates/fusiform-module/src/route/curated_history_tests.rs`
   (`re_applying_an_unchanged_or_only_redated_file_writes_nothing`,
   `a_changed_curated_price_opens_an_era_dated_at_the_boot_that_carries_it`,
   `a_row_held_from_its_first_boot_is_first_served_at_its_release`).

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
marker, not a clear marker, as the replay watermark. The rows in
`crates/fusiform-curate/fixtures/reader-acceptance.json` show what the reader
accepts and since which revision, and a digest beside the revision records the rows
that each one was the first to read. A test fails when the reader accepts more
without a new revision
(`reading_more_curation_needs_a_new_reader_revision`). This is one of the two
exceptions to append-only era history (§3.1):
upgrade replay removes only curation-derived rows with IDs above the recorded
high-water marks and rebuilds those tails from the verified releases. IDs,
not effective dates, distinguish those rows because plan prices can be
backdated. The rebuild and skip-marker refresh commit together. Upstream
observations and eras, local judgments, and earlier curation rows are untouched.

`store_document_era` stores revisions of vendor documents without their own
era table. The consumer writes plan prices, curated models, fact overrides
and cache lifetimes into their dedicated era tables instead. Two parts of those
documents that the tables can't express are kept here under their own names:
`plane-fact-overrides` (§7c) and `curated-holds`, the list of curated rows on
hold with its own dates. Published plan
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
`quality.marks` lists current decommissioned keys, or one key's decommissions and
restorations, without the withdrawals of local marks.

## 7c. Fact override history

`fact_override_era` holds the dated history of unscoped guarded fact overrides
authored in `crates/fusiform-module/data/fact-overrides.json` and published in
signed releases. It is separate from upstream `era` rows, so `catalog.history`
still reports only upstream observations. Current reads apply the claims in
force now from this table, and `at_ms` reads apply the claim in force at `at_ms`,
in both cases guarded against the upstream value at that instant. Neither reads
the compiled file. Plane-scoped overrides (`auth_method` set) never enter
`fact_override_era`: they are stored in `store_document_era` under
`plane-fact-overrides` and apply on current plane reads only
(`curation/published.rs`:
`published_scoped_fact_overrides_are_current_documents_until_withdrawn`).

- Identity is `(provider_id, model_id, fact_key)`. `value_json` holds the
  served claim as JSON text; `replaces_json` holds the exact upstream JSON
  value expected by a replacement, or SQL NULL for `replaces: null` (an
  addition for added fact keys, a null replacement for `model.status`).
- Provenance is `reason`, `source_ref`, `quote`, optional `notes`,
  `established_by`, `established_at_ms` and `review_by_ms`. Claims and
  tombstones share one INSERT under the single-writer lease fence (§3.1). No
  existing row is edited or deleted, and only reader-upgrade replay can
  replace a published curation tail.
- Signed releases write the rows. First install imports the base's
  `fact_override_era` rows with their recorded boundaries. Each later release
  that changes curation compares the unscoped override rows (including
  provenance fields) with the previous release's and writes each added or
  changed row at the release's `published_at_ms`, never backdated to
  `established_at_ms`. A key present in the previous release and absent in the
  new one gets a tombstone at that instant with a `tombstone_reason` and no
  value, replacement, quote, notes or review date; a key absent in both writes
  nothing. CHECK constraints reject partial claims and malformed tombstones.
- The greatest `boundary_at_ms` not exceeding the read instant wins, with
  newest `id` breaking ties. Before the first era, or after a tombstone, no
  override is applied and the upstream row remains readable.
- `CatalogStore::append_fact_overrides` is a whole-file boot diff called only
  by the test fixture loader (`load_snapshot_curation`) and tests, never at
  daemon start. It starts a first era at `established_at_ms` and later changes,
  reappearances and removals at a supplied `boot_at_ms` (clamped to the newest
  stored boundary when the clock is behind), and writes nothing for
  provenance-only edits, which retain original stored provenance.

## 7d. Cache-lifetime rule history

`cache_lifetime_era` records the expanded per-model rules published in signed
releases from `cache-lifetimes.json` (authored at
`crates/fusiform-module/data/cache-lifetimes.json`), separately from upstream
facts. Current reads apply the stored rule in force from this table (selected at
`i64::MAX` through `PublishedCuration`), and dated reads apply the stored rule
in force at `at_ms` to the upstream facts in force at that same instant, through
the same guarded price calculation. Neither reads the compiled file. Derived
TTL rates are never stored as upstream `era` rows or reported as upstream
changes by `catalog.history`.

- The STRICT table holds `id`, `provider_id`, `model_id`, `boundary_at_ms`,
  `rule_json` and `recorded_at_ms`. `rule_json` holds the expanded per-model
  rule, including provenance and multipliers; SQL NULL is a removal tombstone.
  New rows list only their own model in `model_ids`. Older rows may list the
  whole group.
- Migration v12 imports the frozen `cache-lifetimes-v12.json` once. Initial
  rules begin at 1794089713000 (2026-11-07T22:15:13Z), except Claude Fable 5.2
  at 1794341726000 (2026-11-10T20:15:26Z). These are first-serving instants,
  not source-review dates. `recorded_at_ms` records when the import ran.
- Signed releases write new rows. First install imports the base's
  `cache_lifetime_era` rows. In each later release that changes curation,
  `document_rows` compares the expanded per-model `rule_json` with the
  previous release's and writes each added or changed rule and each removal
  tombstone at the release's `published_at_ms` (also stored as `recorded_at_ms`).
  A rule unchanged between releases writes nothing, and a rule absent in both
  releases writes no second tombstone. A first-appearing rule with an
  `effective_at_ms` earlier than publication is written at `effective_at_ms`
  and again at publication (`curation/published.rs`:
  `a_published_cache_rule_answers_from_its_documented_start`). One INSERT
  under the single-writer lease fence (§3.1) writes rules and tombstones; only
  reader-upgrade replay can replace a published curation tail.
- The rule in force is the greatest `boundary_at_ms` not exceeding `at_ms`,
  with newest `id` breaking ties. Before a key's first era, or after a tombstone,
  no lifetime facts or TTL rates are added. The provider/model/boundary/id
  index supports this lookup.
- `CatalogStore::append_cache_lifetimes` is a whole-file boot diff called only
  by the test fixture loader and tests, never at daemon start. It compares
  lifetimes and multipliers, ignoring group membership and provenance edits,
  and starts additions, changes, reappearances and tombstones at a supplied
  `boot_at_ms` clamped to the key's newest boundary (a key's first stored rule
  with an `effective_at_ms` starts at `min(effective_at_ms, boot_at_ms)`).
  Billing-plane views remain current-only.

## 7e. Own model history

`own_model_era` is a local append-only table. It holds `id`, `provider_id`,
`model_id`, `row_json`, `removed`, and `recorded_at_ms`. The newest row by
`(recorded_at_ms, id)` at or before the read instant is in force. A provider
marker has no model id or model claims. Its removal marker permanently retires
the provider id; saving an empty model set retires the models but not the
provider id. Model removals carry forward the last claims in storage but serve
only absence.

Model claims store the supplied name, limits, tool and input capabilities,
wire family, whether it costs nothing, any confirmed canonical id, and price
choice. Typed prices are exact USD nanodollars per million tokens. A maker
price is a link, not a copy: the catalog uses the maker's published price at
the requested instant. Addresses, credentials, and the way the person pays
are vault data, not catalog rows.

Own eras are never published. A restore carries them with the other local
rows, including the provider markers and retired models. A save advances the
catalog version in the same transaction as the rows; a change to prices or a
maker link also advances the rate cursor.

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
  inheritance are applied when a read is served and are never written as
  upstream `era` rows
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

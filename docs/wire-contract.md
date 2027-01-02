# Wire contract

What fusiform serves, field by field. The types live in the
`fusiform-protocol` crate (`crates/fusiform-protocol/src/lib.rs`, `money.rs`,
`refusal.rs`); a consumer compiles against that crate rather than copying the
shapes. This document says what each field means, what is guaranteed, what is
not, and which test proves each rule.

Test names are libtest paths inside each crate's integration target
(`--test it`) unless a source file is named, in which case they are unit tests
in that file. Billing planes, plan prices and curated rows have their own
documents: [`billing-planes.md`](billing-planes.md),
[`plan-prices.md`](plan-prices.md), [`curated-data.md`](curated-data.md).

## 1. Calling a tool

A call is a JSON object `{"name": "<tool>", "arguments": {...}}`
(`route::the_tool_call_envelope_is_unwrapped`).

1. `arguments` absent or `null` means no arguments. An empty request body is a
   `catalog.get` with no arguments, which returns the current catalog
   (`route::an_empty_request_returns_the_current_catalog`).
2. On a direct route that has not declared `tool-provider/v1`, an unknown tool
   name is refused with `bad_request` naming the served tools
   (`route::an_unknown_tool_is_refused`).
3. On those same direct routes, a call that names any tool preset is refused
   with `bad_request`
   (`scope_and_preset::a_named_preset_is_refused_and_an_absent_one_is_served`).
4. The requests for `catalog.get`, `catalog.history`, `catalog.status` and
   `catalog.correct`, `quality.grade`, `quality.withdraw`, `quality.grades`,
   `quality.decommission`, `quality.restore` and `quality.marks`
   are declared to reject unknown fields, so a misspelled
   field is an error rather than a silently different answer. The test covers
   `catalog.get` (`route::a_malformed_request_is_refused_rather_than_defaulted`).
   The requests for `catalog.mark_artifact`, `catalog.retract_artifact` and
   `plan.prices` do not reject unknown fields; they are ignored there.
5. `source` is optional on `catalog.get`, `catalog.history`, `catalog.status`
   and `catalog.correct`, and defaults to `models.dev`, the only accepted
   value. Any other value, including `seed`, is `bad_request`
   (`route::every_accepted_source_can_match_a_row`).

The tools are listed in [`module-surface.md`](module-surface.md).

### The management operation for phones

Phones call `plan.prices` as a management operation, because the wire between
devices allows no dot in a tool's name. It is the only operation on the
management surface; modules on the same computer keep calling the tool.

On a management route, send `{"method": "plan.prices", "params": {...}}`.
`params` takes the same fields as the tool's `arguments`; absent or `null`
means the same as `{}`. The reply is `{"result": <reply>}`, where `<reply>` is
exactly what the tool answers (§9)
(`crates/fusiform-module/src/flow_tests.rs`:
`a_phone_reads_plan_prices_exactly_as_the_tool_answers`).

1. A refusal is an error frame with the same `code`, `message` and `detail` as
   on the tool route, without a `result` envelope
   (`flow_tests.rs`: `a_phone_gets_the_same_plan_prices_refusals_as_the_tool`).
2. Any other `method` is `bad_request` with a message starting "unknown
   management operation", even if a tool has that name. So is a body with a
   field other than `method` and `params`
   (`flow_tests.rs`: `a_phone_reaches_no_other_tool_through_the_management_surface`).

### Tool discovery and flow calls

`role.describe` and `tool.catalog` are `tool-provider/v1` operations on the
tool route, using the same `name` and `arguments` envelope. Discover on a
route without a flow ID. With no preset, a `tool.catalog` request with
`arguments: {"params": {}}` lists only `catalog.get`, using the manifest's
input schema, modes `["classic", "flow"]` and tag `fusiform:catalog.read/v1`.
It lists three presets: `head`, `worker` and `reader`. Each named preset
returns an empty tool list. The request accepts no `params` keys; an unknown
preset is `invalid_request` with `detail.field: "preset"`.

On routes declaring `tool-provider/v1`, unknown tools are `unknown_tool`,
calls under a known preset are `tool_disabled`, and unknown presets or
malformed call metadata are `invalid_request` with the field in `detail`.
Unscoped direct callers continue to use all existing tools without declaring
the role.

To read from a flow-stamped route, call `catalog.get` with the same tool
envelope and arguments as a direct caller. The reply is the bare catalog
response with no management envelope. Before checking call metadata or
executing any tool, Fusiform refuses every other operation with `refused`,
regardless of `dry_run`. On a management route with a flow ID it refuses every
call. The flow ID comes from the supervisor's route bind,
not the request body.

## 2. Refusals

A refused call returns an error with a `code` and a human-readable `message`.
Consumers branch on the code, never on the message. `RefusalKind::of(code)`
maps a code to what the consumer should do
(`refusal_kinds::every_code_maps_to_its_own_kind`):

| Code | Kind | Meaning | Retry? |
| --- | --- | --- | --- |
| `bad_request` | `malformed` | the request could not be read: bad JSON, a missing field, an incomplete identity, an unknown tool, management operation, source or `auth_method` | no; fix the request |
| `no_coverage` | `outside_coverage` | the request was well formed and fusiform has no catalog to answer it: unknown provider or model, an instant before the record begins, an undeclared billing plane, an unknown observation id | no; accept the answer |
| `unavailable` | `retryable` | fusiform cannot answer now: no store is open, the price history is still loading (§7), or a store read failed | yes |
| `refused` | `declined` | fusiform declines the operation, such as a correction the planner rejects or an operation other than `catalog.get` on a flow-scoped route | no; reconsider the request |
| `catalog_changed` | `restart_from_first_page` | a paged read's continuation arrived after the catalog changed since its first page | no; restart the paged read from page one |
| `catalog_withdrawn` | `retry_when_trusted` | no catalog data was served because trust was withdrawn; not an outage | yes, with caller-owned backoff and no retry time; watch the trust file, `catalog.status`, or `catalog_trust` |
| `provider_removed` | `provider_removed` | an own-model write names a private provider that was removed | no; start a new save if the server should be added again |
| any other code | `unrecognized` | a code this build of the protocol crate does not know | no |

When a tool refuses because the store is closed or the catalog is being
checked, installed, loaded for the first time, or withdrawn, `detail.causes`
contains up to eight entries, most important first. Each has a `code` and a
`group`; some also carry named `values`, such as `clock_behind`'s `behind` in
milliseconds. Readers still branch on the tool refusal's outer `code`, not on
the codes in `detail.causes`. The existing English
`message` is unchanged. The list from `ck-fusiform --causes` defines the
module's entries. The `health.check` answer puts its causes beside `summary`.
When a typed database error is available, the module's reason comes first and
the exact database reason follows with `module: "cortexkit-store"`. The health
list still carries at most eight entries.

Guarantees:

1. `no_coverage` and `bad_request` are distinct, so a correct question about
   something fusiform does not cover is never reported as a caller defect
   (`crates/fusiform-protocol/src/refusal.rs`: `coverage_and_malformed_are_distinguishable`).
2. An unrecognised code is not retryable
   (`crates/fusiform-protocol/src/refusal.rs`: `an_unknown_code_is_not_retryable`).
3. The module host can also return the code `internal` when a request panics
   or a response fails to serialize
   (`request_serving::panicking_request_returns_internal_error`). It classifies
   as `unrecognized`.

## 3. Time and versions

Every `catalog.get` response carries two numbers that look alike and answer
different questions (`catalog.status` carries only the second).

| Field | Answers | Use it for |
| --- | --- | --- |
| `resolved_at_ms` | which instant this response describes | telling a past read from a current one, and repeating a dated read |
| `catalog_version` | whether the store has changed since you last looked | a high-water mark that only moves forward |

1. `resolved_at_ms` is always concrete. A read without `at_ms` takes "now"
   once, and uses it for everything in the reply and for every page
   (`paging_tests::every_page_of_a_current_read_describes_the_instant_of_page_one`).
   "Now" is this computer's clock, or the newest signed change if the clock is
   behind it, so such a computer still serves the newest models and prices
   ([`data-model.md`](data-model.md) §3.5).
   Only a dated read can be repeated exactly: while the stored history is
   unchanged, the same `at_ms` returns the same values
   (`served_corrections::a_read_can_be_replayed_by_the_instant_it_resolved`).
   Sending the instant of a current read back as `at_ms` asks for a dated read
   instead. It serves the recorded facts and curation in force then, without
   what only current reads have, such as aliases, inherited rates and billing
   planes, and it can name `uncertain` values.
2. `catalog_version` is `max(now_ms, previous + 1)` at each process start
   (`history::a_process_start_advances_the_catalog_version_without_a_poll`),
   each applied signed release (including one that changes only curation, and
   the first install's base and releases), each committed local judgment
   (grade, withdrawal, workload effort, decommission mark or restoration),
   each committed correction, each catalog trust transition and each store
   rebuild. Advancing at start makes readers refetch after a restart even if
   no new release applies.
   Previews, the one-time grade import, and artifact marks or their retractions do not
   advance it. (An artifact mark is an operator record, `catalog.mark_artifact`,
   that one poll's eras were fusiform rewriting its own representation rather
   than the upstream changing data.) Corrections invalidate outstanding page
   tokens even when only a past window changes. Artifact marks can change
   `last_changed_at_ms` in history and `retired_at_ms` on named reads, but not
   paged catalog replies or fact values.
   It never goes backwards, even across a restore of the
   database ([`data-model.md`](data-model.md) §4). It describes the store at
   read time: a point-in-time read of old values carries today's version. It
   is not a snapshot identifier.
3. Row counts such as `era_count` and `model_count` are not monotonic across a
   restore and must not be used as high-water marks.
4. A point-in-time read serves, per fact, the era in force at `at_ms`, with
   the boundary instant inclusive
   (`route::a_point_in_time_request_is_honoured`,
   `serve::a_read_at_a_boundary_instant_returns_the_new_value`).
5. A read at an instant before the store's earliest observation is refused
   with `no_coverage` rather than answered with an empty catalog
   (`served_corrections::a_read_before_the_record_is_refused_rather_than_answered_empty`).
   `catalog.status` reports that bound as `history_begins_at_ms`, the same
   value the refusal uses
   (`served_corrections::status_reports_the_bound_the_pre_history_refusal_enforces`).
   The bound can move later after a restore and never moves earlier.
6. A historical read and a current one can be told apart by
   `resolved_at_ms`, which matters when a historical read returns fewer models
   than a current one (`served_corrections::a_historical_read_is_distinguishable_from_a_current_one`).
7. A curated model row (one models.dev does not list; see
   [`curated-data.md`](curated-data.md) §4) is served on a point-in-time read
   from the store's `curated_model_era` history (written by signed releases),
   just as current reads serve the claim in force now from that table: the
   claim in force at `at_ms`, in the same shape as a current read, with a
   `curated` disclosure from that claim's provenance. In a release after the
   first install's base, a changed claim or tombstone begins at the release's
   publication instant (`published_at_ms`); only a newly added announced row
   (`model.status: "announced"`) also starts at its `established_at_ms`. Where
   models.dev had the model present at `at_ms`, its upstream row is served
   instead, as on a current read. For a row with stored eras, a named read
   before the row's first era, or after fusiform stopped serving the row, is
   refused `no_coverage` with a message saying which. A disclosure on a
   replayed read carries the source and review date stored on the era in force
   at `at_ms`, which can differ from today's.

## 4. Facts

`catalog.get` returns `models`: a map from `provider_id/model_id` to a map of
fact key to value. The identity is the pair, because one model id appears under
many providers (`crates/fusiform-core/src/lib.rs`:
`model_identity_is_the_pair_not_the_id`).
The first slash of a key ends the provider id, and a model id can hold more of
them. The publisher leaves out a provider whose id has a slash and names it in its
summary, and the curation tools refuse such an id in a new document.

### 4.1 The served fact keys

The protocol crate's `SERVED_FACTS` table classifies the served vocabulary.
`catalog.status` lists the vocabulary under `served_facts`, omitting context
tier and mode rates (including their combination): their selector values come
from the upstream, so consumers find them on models under the base rate keys.
Each key has a class saying what a wrong value would do to a consumer:

| Key | Class | Value |
| --- | --- | --- |
| `existence` | advisory | `"present"` or `"absent"` |
| `model.name` | advisory | human display name as a JSON string; otherwise no fact |
| `model.lineage` | advisory | curated routing diversity and cost-fallback group; current reads only; otherwise no fact (§5.10) |
| `provider.name` | advisory | the row's provider display name as a JSON string; otherwise no fact |
| `quality.graded_effort` | advisory | effort at which the chat scores were measured, if the row lists it; current and dated |
| `quality.elo.effort.<effort>` | advisory | derived ELO at a listed effort, excluding the graded effort; current and dated |
| `quality.eq.effort.<effort>` | advisory | derived EQ at a listed effort, excluding the graded effort; current and dated |
| `workload.reason.effort_default` | advisory | curated default effort for reason, if the row lists it; current and dated |
| `workload.reason.effort_minimum` | advisory | routing threshold for reason, on every row reached by the judgment; current and dated (§5.9) |
| `workload.code.effort_default` | advisory | curated default effort for code, if the row lists it; current and dated |
| `workload.code.effort_minimum` | advisory | routing threshold for code, on every row reached by the judgment; current and dated (§5.9) |
| `workload.synthesize.effort_default` | advisory | curated default effort for synthesize, if the row lists it; current and dated |
| `workload.synthesize.effort_minimum` | advisory | routing threshold for synthesize, on every row reached by the judgment; current and dated (§5.9) |
| `workload.lookup.effort_default` | advisory | curated default effort for lookup, if the row lists it; current and dated |
| `workload.lookup.effort_minimum` | advisory | routing threshold for lookup, on every row reached by the judgment; current and dated (§5.9) |
| `workload.quick.effort_default` | advisory | curated default effort for quick, if the row lists it; current and dated |
| `workload.quick.effort_minimum` | advisory | routing threshold for quick, on every row reached by the judgment; current and dated (§5.9) |
| `workload.<name>.excluded` | advisory | `true` means never select the model for this workload; otherwise absent; current and dated |
| `quality.elo` | advisory | operator-assigned general quality score as an exact JSON number; routing selection, not request bytes; current and dated reads (§5.9) |
| `quality.eq` | advisory | operator-assigned writing and judgment score as an exact JSON number; routing selection, not request bytes; current and dated reads (§5.9) |
| `quality.grade.transcription` | advisory | operator-assigned transcription score, comparable only among transcription engines; current and dated reads (§5.9) |
| `quality.grade.speech` | advisory | operator-assigned speech score, comparable only among speech engines; current and dated reads (§5.9) |
| `quality.grade.image` | advisory | operator-assigned image score, comparable only among image engines; current and dated reads (§5.9) |
| `quality.grade.video` | advisory | operator-assigned video score, comparable only among video engines; current and dated reads (§5.9) |
| `quality.grade.search` | advisory | operator-assigned search score, comparable only among search engines; current and dated reads (§5.9) |
| `quality.grade.decision` | advisory | operator-assigned decision score, comparable only among decision models; current and dated reads (§5.9) |
| `limit.context` | byte-affecting | integer token count, or `null` |
| `limit.output` | byte-affecting | integer token count, or `null`; a sourced current-read override is disclosed in `fact_overrides` (§5.8) |
| `limit.audio_tokens_per_second` | advisory | integer audio tokens per second of input audio, curated from the provider's documentation; provider defaults join only current rows serving `rate.input_audio`; a curated model or a model-specific fact addition may supply its own sourced figure, also available in its recorded history; otherwise no fact |
| `limit.images_per_request` | advisory | documented integer image count per request, only on documented image-input rows; current reads only; absent means unknown, never unlimited |
| `limit.images_per_request.counted_kinds` | advisory | sorted list drawn from `document` and `image`, only where the provider says what counts toward the served `limit.images_per_request`; a listed kind can contribute more than one count unit (for example, PDF page-images at Meta); current reads only; absent means the provider does not state what counts |
| `limit.image_bytes` | advisory | integer raw-file bytes per image, only on documented image-input rows; current reads only; absent means unknown, never unlimited |
| `limit.image_long_edge_px` | advisory | integer image long edge in pixels with no count condition; check the conditional family for stricter bounds; only on documented image-input rows, never aliases; current reads only; absent means unknown, never unlimited |
| `limit.image_long_edge_px.above_images.<n>` | advisory | stricter integer image long edge in pixels when more than n image and document blocks occur across the whole request, history included; n is a positive decimal integer without leading zeros. This conservative counting can apply the stricter bound early: Claude's own API and DeepSeek count only images; on Claude through Bedrock and Google-managed Claude Models on Vertex AI, documents also count. This is separate from `limit.images_per_request.counted_kinds`. Only on documented image-input rows, never aliases; current reads only; absent means no stated condition; a reader unable to count must take the smaller of the base and conditional values |
| `limit.document_pages` | advisory | integer pages per document, only on documented PDF-input rows; current reads only; absent means unknown, never unlimited |
| `limit.document_bytes` | advisory | integer raw-file bytes per document, only on documented PDF-input rows; current reads only; absent means unknown, never unlimited |
| `limit.document_bytes_per_request` | advisory | integer raw-file bytes across all document inputs in one request, only on documented PDF-input rows; not the per-document or whole-body limit; current reads only; absent means unknown, never unlimited |
| `limit.request_bytes` | advisory | documented integer bytes of the whole request body for this model at its serving endpoint; not a per-file or combined-file budget; current reads only; absent means unknown, never unlimited |
| `capability.image_formats` | advisory | sorted list of documented MIME types for input images, only where `capability.input_modalities` includes `image`; current reads only; absent means unknown, not an empty list |
| `capability.document_formats` | advisory | sorted list of documented MIME types for input documents, only where `capability.input_modalities` includes `pdf`; a format does not imply support on every input carrier; current reads only; absent means unknown, not an empty list |
| `limit.output_duration_ms` | advisory | documented integer maximum duration in milliseconds of one generated video clip; a frame-derived maximum applies at the frame rate in the curated source; absent means unknown, never unlimited; excludes the combined length obtained by appending more generated segments to a video |
| `limit.output_duration_min_ms` | advisory | documented integer minimum duration in milliseconds of one generated video clip; a frame-derived minimum applies at the frame rate in the curated source; absent means unknown |
| `limit.input_characters` | advisory | documented integer maximum length of text input in characters, not tokens or bytes; absent means unknown, never unlimited |
| `capability.reasoning` | byte-affecting | `true`, `false` or `null` |
| `capability.reasoning_options` | byte-affecting | the upstream's `reasoning_options` array verbatim, or `null` |
| `capability.structured_output` | advisory | `true` or `false` only when published by models.dev; otherwise no fact |
| `capability.tool_call` | advisory | `true`, `false` or `null` |
| `capability.adaptive_thinking` | byte-affecting | `true` if the model accepts `thinking: {type: "adaptive"}` on Anthropic's Messages format, `false` if it does not, and no fact if unknown. Sourced additions disclosed in `fact_overrides` (§5.8) cover documented Anthropic rows and specific older reseller rows without a canonical Anthropic row. Fusiform does not copy the fact onto alias or reseller rows. If a gateway or reseller row has no fact of its own, readers can follow `model.canonical_id` and look up `capability.adaptive_thinking` on the canonical row rather than infer support from the model name. An explicit `false` on the serving row is not missing. |
| `capability.server_side_fallback` | advisory | `true` or `false` on the `anthropic` rows Anthropic's documentation covers, from sourced additions disclosed in `fact_overrides` (§5.8), on current reads and on dated reads from the addition's recorded establishment; otherwise no fact, which means not stated, never `false` |
| `capability.allowed_fallback_models` | advisory | array of the vendor's model ids a classifier-refused request may be retried on, in the vendor's order (Anthropic's Models API `allowed_fallback_models`); `[]` means the vendor permits no target; sourced additions on the vendor's own `anthropic` rows, disclosed in `fact_overrides` (§5.8), on current reads and on dated reads from the addition's recorded establishment, never on reseller or alias rows; otherwise no fact, which means not stated, never `[]` |
| `capability.effort_change_cache` | byte-affecting | `true` when the vendor documents a mid-conversation reasoning-effort change that keeps the cached prompt prefix (OpenAI's `configuration_update` item on GPT-6 and later; Anthropic's per-message `output_config` on the models its effort-per-message page lists): a runner must change effort that way, keep the request-level effort at the session's baseline, and does not report a cache loss to the context manager. `false` or no fact: an effort change busts the cache, so the runner reports it as an `effort_change` cache loss (a compaction ride); `false` only records why. A thinking-mode change busts the cache whatever this says. Sourced additions on the vendor's own rows, disclosed in `fact_overrides` (§5.8), never on reseller or alias rows |
| `capability.preserved_reasoning` | byte-affecting | `true` when the serving provider documents that the model binds earlier reasoning to the conversation before it: if anything earlier changes (`system`, tools or an earlier message), the reasoning after that change is dropped or the request is refused (Anthropic's prefix check, OpenAI's reasoning-item removal on GPT-6.2 and later, and Amazon Bedrock's prefix check on covered Claude rows). For such a model a context manager delays dropping context while the model has produced much reasoning and is about to act, and after any earlier change it treats all reasoning after the last change as dropped. `false` when the serving provider documents that the model does not do this. No fact means unknown: a reader treats it as unknown, never as `false`. A model that merely keeps earlier-turn reasoning in context (Anthropic's "keep all prior turns" models, OpenAI's `reasoning.context: all_turns`) is a different property, not this fact. Sourced additions disclosed in `fact_overrides` (§5.8) cover only the serving provider's documented rows, including a reseller's rows if the reseller itself documents the behavior. OpenRouter documents replaying reasoning unchanged, not a prefix check; Google does not document the behavior for Claude on Antigravity. Those rows remain absent, and the fact is never projected onto aliases. |
| `capability.persistent_reasoning` | byte-affecting | `true` when the first-party API supports persistent reasoning, where a request sets a deadline instead of a fixed reasoning effort. A sourced addition disclosed in `fact_overrides` (§5.8) on `openai/gpt-6.3-astra` only, never on reseller or alias rows. On the ChatGPT sign-in billing plane the client runs the persistent loop itself: the backend takes `reasoning.effort: "disabled"`, and the client supplies the instructions, deadline and clock, which the catalog does not carry. Absence means unknown, never `false`. |
| `route.refusal_fallback.bio`, `route.refusal_fallback.cyber` | advisory | the model id the vendor has announced as the retry target for a refusal whose `stop_details.category` names that category; served only where the vendor published the route (today `anthropic/claude-fable-5` `bio` → `claude-opus-5` and `anthropic/claude-opus-5` `cyber` → `claude-opus-4-8`), as sourced additions disclosed in `fact_overrides` (§5.8); otherwise no fact, which means no published route, and a consumer falls back to `capability.allowed_fallback_models` |
| `capability.mid_conversation_system` | advisory | `true` or `false` for persistent `role: "system"` messages inside `messages`, without a beta header, not the beta turn-scoped `clear_at` variant; sourced additions on documented `anthropic` rows, disclosed in `fact_overrides` (§5.8), served on current reads and on dated reads from the addition's recorded establishment, never inherited by resellers, Bedrock, Vertex or Code Assist aliases; any upstream value wins; otherwise no fact, which means not stated, never `false` |
| `capability.reasoning_default` | byte-affecting | `{"type":"effort","value":<effort>}`: the reasoning effort the vendor documents its own API applying when a request names none, so a runner can send it explicitly; sourced additions on the vendor's first-party rows, disclosed in `fact_overrides` (§5.8), served on current reads and on dated reads from the addition's recorded establishment, and only while the row's `capability.reasoning_options` lists the effort in an entry of type `effort`; never projected onto other rows sharing `model.canonical_id` or onto alias routes, which state `route.reasoning_default`; any upstream value wins; otherwise no fact, which means the vendor documents no default |
| `capability.cache_lifetimes` | advisory | prompt-cache lifetimes the model offers, shortest first: durations (`"5m"`, `"30m"`, `"1h"`, `"12h"`, `"24h"`) or OpenAI's `"in_memory"`; curated, first-party `openai`, `anthropic` and `moonshotai` rows only; dated reads use the rule in force from first serving or from the vendor's documented start, otherwise no fact ([`curated-data.md`](curated-data.md)) |
| `capability.attachment` | advisory | `true`, `false` or `null` |
| `capability.input_modalities` | advisory | list of modality strings, or `null` |
| `capability.output_modalities` | advisory | list of modality strings, or `null` |
| `capability.aspect_ratios` | advisory | documented list of supported image or video aspect-ratio strings, curated from the provider's documentation; strings match exactly as the vendor writes them; absent means unknown, not an empty list |
| `capability.output_audio` | advisory | documented boolean indicating whether generated video can carry a native audio track; absent means unknown, not `false`; does not promise an audio on/off switch or silent output |
| `capability.output_formats` | advisory | documented list of output file formats such as `jpeg`, `png`, or `mp4`, not input MIME types; absent means unknown, not an empty list |
| `model.family` | advisory | upstream family string, or `null` |
| `model.open_weights` | advisory | `true`, `false` or `null` |
| `model.canonical_id` | advisory | upstream canonical model id, or `null` |
| `model.status` | advisory | upstream lifecycle label verbatim, or `null`; on current reads, `"deprecated"` may come from a sourced override of the stored `null`, disclosed in `fact_overrides` (§5.8) when the vendor deprecates a model models.dev has not yet marked. A curated row may state `"announced"`: the maker has priced the model but not opened its API. Such a row has no `wire.*` fact; treat the model as not existing yet and read only its prices |
| `model.release_date` | advisory | models.dev's release date verbatim, a valid `YYYY-MM-DD` or `YYYY-MM` string; absent means unknown. Dates retain their published precision and do not say when a provider began offering the model |
| `model.type` | advisory | models.dev's own sparse type label, verbatim from its open-ended vocabulary; absent or null upstream means no fact: unlabelled, never chat or text; `decision` and `extraction` also set `model.kind` |
| `model.kind` | advisory | `"decision"` or `"extraction"`, stated by a curated row or read from upstream's `model.type`; otherwise no fact (§4.6) |
| `wire.npm` | advisory | `{"value": "<published client package>", "from": "model" or "provider"}`; otherwise no fact |
| `wire.api` | advisory | `{"value": "<base URL>", "from": "model", "provider" or "curated"}`; otherwise no fact; corrections/withholding disclosed in `wire_corrections` |
| `wire.shape` | advisory | `{"value": "<published request shape>", "from": "model"}`; otherwise no fact |
| `wire.family` | byte-affecting | verified request protocol token; absent when the request protocol is not verified |
| `route.reasoning_wire_ids` | byte-affecting | curated effort → backend model id object on live aliases only; otherwise no fact |
| `route.mode_wire_ids` | byte-affecting | curated service level → separately served model id; the runner sends that id |
| `route.mode_labels` | advisory | vendor display labels for those service levels, such as `{"fast":"Highspeed","spot":"Spot"}` |
| `model.mode_of` | advisory | `{"model_id":"<base id>","mode":"spot"}` on a twin; both fields are required. Omit the row from routing pickers, but keep its facts for twin-id pricing |
| `model.variant_of` | advisory | `{"model_id":"<base id>","levels":["flex","spot"],"region":null}` on an unpaired Fireworks router. The row is pin-only; never choose it automatically. If `levels` includes `spot`, requests may be refused or interrupted. A non-null `region` identifies where data is processed |
| `route.reasoning_default` | byte-affecting | default effort selected when the alias is requested without a tier suffix; a key in `route.reasoning_wire_ids`; otherwise no fact |
| `successor` | advisory | sourced replacement `provider/model` identity on retired aliases; otherwise no fact |
| `rate.input` | money | rate value (§4.3), per million input tokens |
| `rate.output` | money | per million output tokens |
| `rate.cache_read` | money | per million cached text input tokens |
| `rate.cache_write` | money | per million cache-write tokens |
| `rate.reasoning` | money | per million reasoning tokens |
| `rate.<role>.window.<name>` | money | per million tokens for the role inside the named price window that `time_windows` defines (§4.3, §5.2); listed by `catalog.status` as this family |
| `rate.input_audio` | money | per million audio input tokens, only for providers whose docs establish per-token audio billing |
| `rate.cached_input_audio` | money | per million cached audio input tokens, distinct from cached text (`rate.cache_read`); absent means not established, never free |
| `rate.input_video` | money | per million video input tokens, not seconds |
| `rate.cached_input_image` | money | per million cached image input tokens |
| `rate.cached_input_video` | money | per million cached video input tokens |
| `rate.input.per_character`, `rate.input.per_utf8_byte`, `rate.input.per_utf16_unit` | money | per character, UTF-8 byte or UTF-16 code unit of the submitted text (§4.3) |
| `rate.input_audio.per_second` | money | per second of input audio |
| `rate.output_audio.per_second` | money | per second of generated audio |
| `rate.output_image.per_image`, `rate.output_video.per_second` | money | per generated image or second of video, where the settings don't change the price |
| `rate.request.per_request` | money | per request, such as one search |
| `rate.input_video.per_second` | money | time-billed video add-on: the extra charge per second while video is shared, billed on top of `rate.input_audio.per_second` |
| `rate.standby.per_second` | money | price per second of a live session while inference is paused (standby); billed instead of the active rate for paused seconds, never on top of it. Served only from a sourced fact-override addition (§5.8) |

Names are for consumer display only, never identifiers. Names on upstream rows are
stored as ordinary eras, so renames are preserved and `at_ms` reads return the
name recorded then. Missing or empty names create no fact; casing and whitespace
are otherwise unchanged, including whitespace-only labels. A withdrawn name opens a null era in history but is
absent from catalog reads. `provider.` is its own fact namespace, selectable with
`fact_prefixes: ["provider."]`, and billing planes preserve it like other
non-rate facts. It identifies the row's provider, not the model's creator.
Curated models carry vendor-sourced `model.name`; their provider name comes from
the stored upstream provider claims, or is sourced in the curated row when the
provider is absent upstream. Aliases never inherit the target's `model.name` or
`provider.name`: they use their own `model_name` in `model-aliases.json` when
stated, with the row's source citation, and their own provider's upstream name.
Curated and alias rows, including these provider-label joins, are current-only,
with one exception: a curated model row is served on `at_ms` reads from its
recorded history, with the provider label in force at that instant (§3 item
7). Retired aliases carry only their retirement
facts, not live labels. Name eras can be corrected independently through
`{"field":"model","attribute":"name"}` and `{"field":"provider_name"}`.

Except for explicitly disclosed corrections and a curated row's own sourced
endpoint, `wire.npm`, `wire.api` and `wire.shape` are models.dev's claims,
not fusiform's transport policy.
For each field independently, a model's `provider.npm` or `provider.api` wins
over its provider's `npm` or `api` default; `from` names the level that supplied
the value. `provider.shape` exists only on models. Missing fields create **no
fact**: absence means unknown, never an inferred default. Strings pass through
verbatim, including empty strings, URL spelling and trailing slashes. `wire.api`
is a base URL, not a request protocol token. Consumers own runner support and
transport quirks. Alias rows do not
inherit these backend-specific claims (§5.5), and they are not projected onto
curated rows (which may state their own sourced endpoint).

`wire.family` is a fact about the wire: this route's request protocol is
verified, from its client package or the provider's own docs. It is not a
statement that any client or runner can send it. Routing matches a runner pair's
`wire_api` member against this `wire.family` fact; runners declare their own
protocol and auth-method support elsewhere. When the fact is absent, **the
request protocol is not verified**, never unsupported and never a fallback to
another grammar.

The only tokens are `anthropic.messages`, `openai.responses`,
`openai.chat_completions`, `openai.chatgpt_responses`,
`google.generate_content`, `google.code_assist`, `aws.bedrock_converse` and
`elevenlabs.text_to_speech`, `openai.images` and `google.interactions`.
`openai.images` names the OpenAI request format, as documented by the Flare model's
[supported image endpoints](https://platform.openai.com/docs/models/gpt-image-2.6-flare)
(`/v1/images/generations` and `/v1/images/edits`, not Responses).
On an upstream row, the `images` shape says only that the API generates images.
It derives `openai.images` only when the recorded `wire.npm` is `@ai-sdk/openai`,
`@ai-sdk/azure`, `@ai-sdk/openai-compatible` or `@ai-sdk/xai`: their OpenAI-style
image models POST to `/images/generations` relative to the API base. An `images`
row with any other package or no package has no derived family and does not
fall back to the package rule table.
`google.interactions` is verified from the
[Omni guide](https://ai.google.dev/gemini-api/docs/omni)
(`POST /v1beta/interactions`). The ElevenLabs token is verified from its
[text-to-speech endpoint](https://elevenlabs.io/docs/api-reference/text-to-speech/convert),
`POST /v1/text-to-speech/{voice_id}` with `xi-api-key` authentication.
Where the package rule table applies, the published `wire-families` document
(from signed releases, stored in `store_document_era`)
matches the exact `wire.npm` package and `wire.shape` (including absence).
Today's verification is broca's pinned `wire_family` table at
[`d75a77db7249d4eb094ba667d1fa0d649e2e1682`](https://github.com/cortexkit/broca/blob/d75a77db7249d4eb094ba667d1fa0d649e2e1682/crates/broca-catalog/src/family.rs#L19-L40).
A new rule is added when someone verifies a package's protocol, citing the
package source or the provider's docs. Unknown packages or shapes produce no
fact. A row whose endpoint is withheld by a wire correction also gets no
`wire.family`, so protocol matching cannot admit that unaddressable route.

A route that only takes live calls has no `wire.family`, because no token names such a
protocol and the SDK package doesn't show that the route is one:

- At a `ws://` or `wss://` address the fact is absent, whatever the model's type.
- For `model.type` `realtime`, neither the package rules nor the token of a billing plane
  apply unless the row has a `wire.shape`. A shape names a protocol of plain requests, so
  its token stays: `google/genie-4` is `realtime` and has the shape `interactions`, which
  is `POST /v1beta/interactions`. Google's live protocols are separate entries upstream.

A package or a billing plane names the protocol of its chat models. The same package also
sends embedding, speech and transcription requests, which are other protocols. So without
a `wire.shape` the fact is absent for `model.type` `embedding`, `reranking`, `transcription`,
`speech`, `video`, `audio` and `realtime`. The one exception is `google.generate_content`,
which Gemini also uses for sound, speech and transcription, but not for embeddings
(`wire_families::a_package_names_no_protocol_for_a_model_that_takes_other_requests`).

Present Code Assist aliases use their own curated `wire_family` in
`model-aliases.json`, verified from the pinned plugin source, never the target's
protocol. Retired aliases get none. A billing-plane read may replace the row's
value with the optional `wire_family` in `billing-planes.json`: `openai/chatgpt`
uses `openai.chatgpt_responses`, and `meta/oauth` uses `openai.responses`.
Other planes inherit the row's value. Curated plane-only and System One rows
have no package-derived protocol; a plane's verified value can still apply.
Derived families are never stored. The package rule table applies only to
current upstream reads; the image rule also applies to `at_ms` reads using the
recorded claims. `fact_prefixes: ["wire.family"]` and `["wire."]` select the fact.

Curated rows may state their own sourced `wire.api` (`from: curated`)
and verified `wire.family`, without inheriting a provider default or a
package-derived rule. The endpoint must be HTTPS and the family must be an
admitted verified token. These declarations belong to the recorded curated
claim and may therefore also appear on its historical reads. A curated row
without declarations still carries neither fact; `wire.npm` and `wire.shape`
are never inferred or copied onto it. Gemini Flash TTS uses
`google.generate_content`, verified from the model page's supported
[GenerateContent method](https://ai.google.dev/gemini-api/docs/models/gemini-3.8-flash-tts).

`rate.output_audio` is USD per million output-audio tokens, not seconds or text
tokens. Upstream audio output passes a separate sourced unit gate from input
audio. `limit.output_audio_tokens_per_second` is a model's documented output
conversion, distinct from the input-only `limit.audio_tokens_per_second`.
ElevenLabs Flash uses `rate.input.per_character`: $0.04 per 1,000 characters,
with unknown `increment` and `minimum_quantity`, in the same unit-billed shape
as transcription's `rate.input_audio.per_second`.

Image and video token prices use `rate.input_image`, `rate.input_video`,
`rate.cached_input_image`, `rate.cached_input_video`, `rate.output_image` and
`rate.output_video` (USD per million tokens of the named modality, never per
image or second). An unstated modality price remains absent, not zero or the
text price. Gemini Live 1 serves token prices, not the per-minute equivalents.
Time-billed realtime rows use `rate.input_audio.per_second` for every connected
second and `rate.input_video.per_second` as an add-on for each second with
video shared: a second with video bills the audio rate plus the video rate, and
a second without video bills the audio rate alone. Upstream publishes both as
per-minute prices (`per: 60`); for Gemini Live Duplex 1 Google states "$0.09
audio + $0.015 video". Google reports separate whole-second totals for audio-only
and audio-plus-video seconds; no further rounding increment applies to these
quantities. These rates do not encode the 15-second WebRTC minimum that applies
when a session ends with no conversation. Thinking is billed separately as text
tokens. A row may also carry `rate.standby.per_second`, the price per second
while inference is paused. It is billed for paused seconds instead of the
active rates above, never on top of them. models.dev publishes no standby
price, so the fact comes only from a sourced addition: GPT-Live-1.2 serves
OpenAI's $0.02 per minute (`per: 60`), which OpenAI states for WebRTC
sessions while inference is paused.

Gemini Omni's output conversion keys are
`limit.output_video_tokens_per_second.resolution.<resolution>` for `360p`,
`720p`, `1080p` and `4k`. The last two include upsampling. The explicit
resolution selector follows the same dotted selector convention as rate
context and TTL selectors; it does not select a different video price.

OpenCode Go uses its observed models.dev v2 per-model endpoint and API
family, including on `apikey` reads. A model without an explicit correction
keeps its upstream endpoint.
Current upstream and curated rows may receive a sourced provider default when
they have no `wire.api`, or a sourced provider correction that replaces an
exact matching base. Explicit per-model corrections take precedence on
upstream rows. Aliases receive no provider default. A provider default does
not establish a request family for a curated model.
Each applied or withheld endpoint is disclosed in response-level
`wire_corrections`: `provider`, `model` (separate identity components), `field`
(`wire.api`), `withheld`, `source_ref` (`repo`, `commit`, `file`),
`established_by`, `established_at_ms`, and `review_by_ms` (60 days later).
A provider-wide correction may also carry `notes` explaining the correction,
for example why ElevenLabs' base includes the documented `/v1` path. Older
serialized replies can also contain notes explaining a withholding.
The array is omitted when empty and follows provider paging and fact-prefix
filters, including disclosure-only pages when an endpoint is withheld.
`wire.npm` and `wire.shape` are not corrected. Neither corrections nor
withholding change stored facts or `catalog.history`; `at_ms` reads retain the
uncorrected upstream claims.

The `rate.input_audio` rule: even a models.dev v2 `cost.audio.input` price
with a token unit does not establish that the provider bills audio per token.
A token audio amount is served only for a provider listed in
`crates/fusiform-module/data/input-audio-per-token.json`, whose own pricing
page, quoted in that file, prices audio input per million tokens (see
[`curated-data.md`](curated-data.md) §8); evidence may cover only listed models
or exclude models the source does not support. Without evidence, an otherwise
readable base audio token rate is `unpriced` with reason `unknown_charge_basis`,
never free. The evidence gate also applies to conditional token prices
(`models_dev_v2_normalization::v2_token_audio_and_cached_audio_need_evidence`,
`models_dev_v2_normalization::v2_mode_audio_needs_directional_evidence_and_does_not_reprice_unit_audio`).
When the same provider row documents audio tokens per second, current reads
also serve `limit.audio_tokens_per_second` on rows carrying `rate.input_audio`,
including aliases borrowing that rate. Google's documented default is `32`.
This provider-derived conversion is never stored or included in `at_ms` reads.
Selecting only the limit key still evaluates the rate gate and does not expose
the internally fetched rate. Separately, a fact addition can supply a conversion
for one named model, such as `20` for `openai/gpt-6.3-astra` (§5.8).

The rate is stored as eras like every other models.dev rate, so `at_ms` reads
before it was first stored lack it, and a curated alias carries it marked
`inherited_from` with basis `alias`, like its other rates
(`input_audio_rates::a_point_in_time_read_before_the_fact_existed_lacks_it`,
`input_audio_rates::the_alias_carries_its_targets_input_audio_marked`). Added
in `fusiform-protocol` 0.40.0.

- **byte-affecting**: a consumer renders the value into a provider request,
  directly or indirectly, so a wrong value changes request bytes with nothing
  failing. This class records what consumers have reported about their own
  renderers; fusiform cannot verify it.
- **money**: a rate. Absent, stated zero and unpriced are distinct (§4.3).
- **advisory**: descriptive. A wrong value is visible rather than silent.

Structured output is a model-level claim only: it is omitted when models.dev
has no key, and it does not establish that any particular route enforces JSON
schema. Route behavior may differ, so alias projection does not carry this fact.

`model.type` follows the upstream's vocabulary rather than the closed set of
`model.kind` (`decision`/`extraction`, §4.6). Unknown and empty strings are preserved,
not mapped to a closed set or inferred from modalities. Like `model.status`,
the label is included on an alias when the target publishes it. Curated rows are
served whole from `curated-models.json`, so they do not inherit either label
from an upstream row; no `model.type` labels are added to that table.

The table matches what the producer emits, in both directions
(`wire_fact_table::the_wire_fact_table_matches_what_the_producer_emits`,
`served_vocabulary::the_served_fact_set_is_exactly_this`), and every key
reaches the golden fixture
(`golden_payload::every_served_fact_key_reaches_the_fixture`).

Rate keys can carry selectors whose values come from the upstream:

- **Context tiers**: `rate.<class>.above_context.<threshold>`, the rate that
  applies when the request's context exceeds the threshold
  (`ingest::a_tiered_rate_has_its_own_fact_key`). The catalog does not say
  whether crossing the threshold reprices the whole request or only the
  excess; that is the provider's billing rule. A text context band can
  override just the cache price. The band still carries the upstream text
  input and output prices, at their base amounts unless overridden.
  Take the highest crossed threshold **of each class**. A threshold counts for a
  class if any key of that class names it, also one with a level or a lifetime. If
  the exact key is then missing, the tokens are unpriced: neither the price below
  the threshold nor another lifetime's price applies. A class without any threshold
  keeps its price at every length. If only the row's other classes have thresholds,
  the source doesn't say so itself, so treat that amount as an estimate.
- **Modes**: `rate.<class>.mode.<name>`, the full rate for a named service
  level, from an upstream request option or a separately served twin
  (`mode_rates::a_rate_read_returns_mode_rates_shaped_like_base_rates`). A
  class the mode does not price has no key, which means unpriced in that mode,
  never the base rate (`mode_rates::a_dimension_the_mode_omits_stays_absent`).
  The catalog does not serve the request parameters that select a mode
  (`mode_rates::a_modes_request_bytes_are_never_served`). For a twin it serves
  the model ID in `route.mode_wire_ids`. An upstream request-level price wins
  a conflict with a twin; the catalog does not advertise the conflicting twin
  as the base's level.
- **Context tier in a mode**: `rate.<role>.above_context.<n>.mode.<mode>`
  applies only when both selectors match. Fusiform always writes `above_context`
  first. When a models.dev v2 row states a price for a context band and a
  service level together, this key gives that price, whether or not the row
  prices the band or the level alone. Otherwise, when the row publishes a
  context-band rate for a role and a mode rate derived from a multiplier for the
  same role, this key gives the band price times the same multiplier. A
  date-conditioned multiplier is evaluated at the upstream observation time.
  Without a stated price, an absent band or mode rate has no combined key.
  Neither the base mode rate nor the band rate changes.
  Added in `fusiform-protocol` 0.103.0.
- **Cache lifetime in a mode**: `rate.cache_write.mode.<level>.ttl.<lifetime>`
  or `rate.cache_write.above_context.<n>.mode.<level>.ttl.<lifetime>` applies
  only when the level, lifetime and any context band match. See §4.3.

Standard has no mode suffix. The service level names and meanings are fixed,
not decided per model. The level `spot` was added in `fusiform-protocol` 0.108.0.

| Level | Meaning |
|---|---|
| Standard | The usual speed and price. Always the default. |
| `fast` | Faster replies at a higher price. |
| `ultrafast` | The fastest replies at a higher price. |
| `priority` | Pay more to go ahead of standard requests when the service is busy. |
| `flex` | Pay less. Replies may take longer to start or finish. |
| `spot` | Pay less. The service may refuse the request or stop it mid-reply. |

The base rate is the upstream price when no price condition applies. An
override or multiplier with an unsupported condition (including a combined
condition that no rate key represents in full) is not served and produces a
normalization finding. It does not suppress the base or other supported
variants. Each multiplier for a service level prices the roles it names, in
whatever order the upstream lists them. Two multipliers that apply to the same
role and level at the same time are refused: that level's prices are withheld
and ingest keeps the previously recorded ones.
Every served price is for an ordinary request, never a batch request:
a condition that excludes batch requests holds, so the rest of it decides, and
a rule only for batch requests is not served. A dated rule with a supported
start boundary still takes effect at that boundary. A `date` names a whole UTC
day: `gt` starts when that day ends. A multiplier can also combine `date` and
`utc_hours` with `all`, `any` and `not`, as long as each hour is tied to one
day by `date equals`; it then takes effect at that UTC minute. An hour without
such a day recurs daily and stays unsupported. When a multiplier that depends
only on time and names a date is unsupported, the prices it could change are
withheld and ingest keeps the recorded ones. An unreadable price in a supported
schedule is different: ingest can keep a previously recorded value rather than
treat it as withdrawn.

### 4.2 Absent, null and zero

These are different states and fusiform never converts one into another.

1. **An absent key** means the upstream published nothing for that fact, or
   the read's filters excluded it, or the fact was withheld (§5.3). For a rate
   it is a statement about publication, never about price: an absent rate
   does not mean free (`served_corrections::an_ordinary_read_preserves_unsourced_rate_absence`).
2. **`null`** means unknown. Some upstream facts are sparse instead: `model.name`,
   `provider.name`, `model.type`, `model.release_date`, `capability.structured_output`,
   `capability.temperature` and `wire.*` are omitted while the upstream does not state
   them, also if it did before
   (`temperature::facts_that_upstream_withdrew_are_served_like_those_it_never_stated`).
   Consumers must not coerce either form to `false` or a number.
3. **Limits**: an upstream limit of `0` is served as `null`, the same as an
   absent limit, because no model accepts zero tokens
   (`served_vocabulary::every_limit_field_reaches_a_fact`).
   A consumer cannot recover whether the upstream wrote `0`.
4. **Modality lists**: `null` (unpublished) and `[]` (published as empty) are
   different claims (`served_vocabulary::an_unknown_modality_list_is_stored_as_null`).
5. **Reasoning options**: `null` (unpublished), `[]` (the upstream states no
   options) and a populated list are served distinctly, and the list is
   verbatim, order included
   (`reasoning_options::absent_empty_and_populated_are_served_distinctly`,
   `reasoning_options::a_populated_list_round_trips_verbatim`).
6. **Rates**: a published `0` is `stated_zero`, never a priced zero and never
   absent (`ingest::a_withdrawn_rate_is_tombstoned_rather_than_left_current`).
7. A stored value that fails to parse is served as its raw string, never as
   `null` (`crates/fusiform-module/src/route.rs`: `wire_value_tests::an_unparseable_row_never_becomes_null`).

### 4.3 Rate values

A rate is a JSON object tagged by `state` (`RateValue` in
`crates/fusiform-protocol/src/money.rs`):

| `state` | Fields | Meaning |
| --- | --- | --- |
| `priced` | `units`, `exponent`, `currency`, `unit_provenance`, `floor`, optional `per`, `increment`, `minimum_quantity`, `inherited_from` | an exact amount: `units × 10^-exponent` of `currency`; per million tokens unless the key names a billing unit |
| `stated_zero` | optional `inherited_from`; `per` when the key names a billing unit | the source stated exactly zero; whether that is a real price is the consumer's policy |
| `unpriced` | `reason`, optional `inherited_from` | no rate can be stated, for the reason given |
| `billed_as` | `key` | this class is billed at another rate on the row; may be served on ordinary reads for reasoning or on billing-plane reads (see [`billing-planes.md`](billing-planes.md)) |

- Amounts are integers. Upstream decimals are converted exactly at the parse
  boundary and never become floats (`crates/fusiform-core/src/money.rs`:
  `a_nonzero_rate_never_becomes_free`, `plain_decimals_scale_exactly`).
- When `rate.reasoning` is `billed_as` with `key: "rate.output"`, price the
  reasoning tokens at the `rate.output` key that applies to the request,
  including its `.above_context.<n>` and `.mode.<m>` variants. On ordinary
  current and dated reads, a sourced addition supplies this value only when
  the row has `capability.reasoning: true` and no `rate.reasoning` key. For a
  curated row, only the provider-wide reasoning addition applies, and only if
  that row has a priced `rate.output` target.
  A false or unknown capability gets no addition. Any published price, stated
  zero, or unpriced value wins. On a billing-plane read, a plane rule for that
  key takes precedence over the addition.
  The `billed_as` object is only `{state, key}`: it names another rate on the
  same row and does not borrow an amount. The selected `rate.output` variant
  carries `inherited_from` when borrowed, so a reader that refuses borrowed
  prices also refuses the reasoning cost that depends on that output price.
- `unpriced.reason` is one of `missing_rate` (the source describes the model
  and publishes no rate for this class), `no_catalog_coverage`,
  `unknown_charge_basis` (a rate exists and what it charges for cannot be
  established), `not_established` (a token-class billing rule is not established),
  or `no_api_card` (a cross-provider quota plane has no present API row at the
  model's exact canonical id in its declared price provider). The last two are
  billing-plane reads only; stored history never carries them. `no_api_card`
  is introduced in `fusiform-protocol` 0.37.0.
- `unit_provenance.kind` is `stated`, `assumed_by_policy` (with `policy`) or
  `unknown`. models.dev publishes no currency, so its rates are USD under the
  policy `models-dev-usd-v1`, and every priced rate says so, including rates
  stored before the field existed
  (`served_corrections::a_rate_stored_before_the_field_existed_still_names_its_policy`,
  `served_corrections::only_one_currency_policy_has_ever_existed`).
- `floor.kind` is `unknown`, `none` or `minimum` (with `units`). Every rate
  fusiform serves today has `floor` `unknown`: nobody has established whether
  a minimum charge applies.
- Unit-billed keys use `rate.<role>.per_<unit>`, with units `second`,
  `character`, `image`, `request`, `result`, `video`, `utf8_byte`, or
  `utf16_unit`. UTF-8 bytes and UTF-16 code units count the submitted text in
  the named encoding, not Unicode code points. Selector families registered in
  `SERVED_FACTS` append one or more `.<dimension>.<value>` pairs, always in the
  order `resolution`, `audio`, `multilingual`, `keyterms`, `quality`. Each
  registered variant is a separate rate, with no unsuffixed or fallback price.
  Values are single lowercase ASCII key segments; a value such as `1.5k` is
  spelled `1_5k`. Curated admission requires each concrete key to be explicitly
  allowed.
- `rate.output_image.per_image.resolution.<value>` charges per generated
  image; `rate.output_video.per_video.resolution.<value>` charges per generated
  video. `rate.output_video.per_second.audio.<value>` charges per generated
  second, with `off` (no audio), `on` (audio without voice control), and
  `voice_control` (audio with voice control) as separate variants.
- `rate.input_audio.per_second.multilingual.<value>` distinguishes a single
  language (`off`) from multilingual transcription (`on`). The analogous
  `.keyterms.<value>` family incorporates the add-on price when `on`.
  `rate.output_video.per_second.resolution.<value>` charges per generated second
  for the given resolution, such as `1920x1080`.
- `rate.output_image.per_image.resolution.<value>.quality.<value>` charges per
  image for the selected quality and **billing band**. For Ideogram 4.6,
  resolved output area at or below 1024×1024 pixels is `1k`, above that through
  2048×2048 is `2k`, and larger is `4k`. The caller maps its `size` request to
  that band and uses the API's `quality` value. For FLUX 3.1 Image the nearest
  output megapixel tier (`1MP`, `2MP`, `4MP`, `8MP`, `12MP`, `16MP`) maps to
  `1k`, `1_5k`, `2k`, `2_5k`, `3_5k`, `4k`, respectively. The caller maps the
  tier and uses the API's `mode` (`quality` or `fast`) as the quality value.
  Neither engine accepts every billing-band label as a literal request value.
- A cache-write price per cache lifetime is served as
  `rate.cache_write.ttl.<lifetime>`, and on a context tier as
  `rate.cache_write.above_context.<tokens>.ttl.<lifetime>`. For a named service
  level, the lifetime still comes last: `rate.cache_write.mode.<level>.ttl.<lifetime>`
  or `rate.cache_write.above_context.<n>.mode.<level>.ttl.<lifetime>`.
  The rule multiplies the model's own input price for the same level and
  context band. The published write price must match the default lifetime
  exactly, and the result must be a whole number of price units. When a
  separately named model serves a level, it supplies the same lifetime prices
  as on its own row. These are token rates (per million tokens) on rows that list
  `capability.cache_lifetimes`. Dated reads apply the stored rule in force at
  `at_ms` to that instant's upstream prices. Rules begin when fusiform first
  served them: 2026-11-07T22:15:13Z for every model listed in
  `crates/fusiform-module/data/cache-lifetimes.json` except these:
  2026-11-10T20:15:26Z for Claude Fable 5.2, and 2026-12-22T00:00:00Z for
  Moonshot's models. A Kimi plan row borrows the prices without listing
  `capability.cache_lifetimes`. Earlier dated reads carry
  neither lifetimes nor TTL prices. Service-level lifetime prices also appear
  in served history from the start of the applicable lifetime rule. Calls
  made before protocol 0.114.0 can now get a price they previously lacked. Each
  lifetime the model offers has its own key, its default included, so a write
  measured at a level and lifetime prices only at that exact key.
  Plain `rate.cache_write` keeps its meaning,
  the vendor's default lifetime. They are absent on the `(openai, chatgpt)`
  billing plane, the ChatGPT subscription login, which takes no cache
  lifetime ([`billing-planes.md`](billing-planes.md)). Quota-proxy planes
  omit the service-level lifetime keys along with the other API mode rates.
- A price inside a provider's named time window (weekday peak hours) is
  served as `rate.<role>.window.<name>` beside each priced token rate of a
  row the window covers, for `input`, `output`, `cache_read`, `cache_write`
  and `reasoning`. The suffix comes last: `rate.input.above_context.<n>.mode.<m>.window.peak`
  is derived from the combined key when that key is served. `peak` is the only
  name today (protocol 0.107.0). The value is the base value with `units`
  multiplied exactly by the definition's `multiplier`; a product that is not a
  whole number of units is not served. A base that is `stated_zero`,
  `billed_as`, `unpriced` or borrowed (`inherited_from`) gets no window key.
  Outside the window the base rate applies. The top-level `time_windows` list
  (§5.2) gives the spans, exceptions and dates; a row without a window key is
  priced at its base rate at every hour. `quota_proxy` plane reads strip window
  keys as they strip mode keys; other planes follow the base keys. Dated reads
  carry window keys from the definition's `established_at_ms` on, never before.
- A unit-billed price states `per`, the positive quantity of the key's unit
  bought by the amount. `openai/gpt-transcribe` serves 4,500,000 × 10^-9 USD
  per 60 seconds, with no token rates. No `per_` key segment means the
  existing per-million-token meaning; token-rate bytes are unchanged. A
  `stated_zero` on a unit-billed key states `per` too, but only in the raw
  JSON: `RateValue::StatedZero` has no field for it and drops it when it
  decodes. The price is zero for any quantity, so no cost depends on it.
- Since protocol 0.52.0, `increment.kind` is `unknown`, `none` or `quantum`
  (with `quantity`); it describes rounding billed usage up to a multiple.
  `minimum_quantity.kind` is `unknown`, `none` or `minimum` (with `quantity`);
  it is a minimum usage quantity, not the monetary `floor`. Unknown means
  unestablished, not no rounding or no minimum. Missing fields decode as
  unknown. Unknown terms are omitted on serialization only when `per` is
  absent, preserving existing token-rate bytes; unit rates state both terms
  even when unknown. Curated unit rates must explicitly carry all three fields.
- Every state the producer writes decodes with the protocol crate's type
  (`wire_types_decode_the_wire::every_served_rate_decodes_with_the_protocol_type`,
  `wire_types_decode_the_wire::the_fixture_carries_every_rate_state`).

### 4.4 `inherited_from`

A rate carrying `inherited_from` is not the serving provider's own statement.
The object names `provider_id`, `family`, `basis`, and, under `alias` or a
cross-provider `quota_proxy`, the target `model_id`. A consumer must not read
it as the cost of the route.

`family` is a required string. Exact-row aliases and cross-provider quota cards
use the existing `""` sentinel when the target family is absent or null; this
does not state a family name. Their target identity is established independently
of family. Open-weight inheritance instead requires the serving row's family
to find its curated creator, and skips inheritance if that family is missing.

| `basis` | When | Rule |
| --- | --- | --- |
| `open_weights` | an open-weight row whose provider published no rate at all, for a family whose creator is curated | the creator's published rate is served, marked (`crates/fusiform-module/src/route.rs`: `inheritance_tests::an_unpriced_open_weight_row_inherits_and_says_whose_price_it_is`) |
| `alias` | a curated alias id (§5.5) | the target row's rates are served, marked with the target's `model_id` |
| `quota_proxy` | a subscription billing plane | an API list price is served as a relative weight, not an amount billed; cross-provider planes name the canonical target provider and `model_id` (see [`billing-planes.md`](billing-planes.md)) |

The Kimi coding plane (`kimi-code-plan-global`, `apikey`) replaces its own zeros
with every published non-mode rate on the exact `moonshotai/<id>` canonical
row, base and tiered alike, or on the hand-kept row for that id while models.dev
has none. Mode rates are stripped on every quota-proxy plane.
It marks each rate with that API row's provider, model and
family under `quota_proxy`. No canonical id, another prefix, or an id with
neither row produces `unpriced` / `no_api_card`, never the plan's zero or a similar-name
price. A read without `auth_method`, other planes, and stored upstream claims
are unchanged; `at_ms` plane reads remain refused
(`billing_plane_tests::kimi_plan_borrows_only_exact_canonical_api_cards_without_changing_storage`
in `crates/fusiform-module/src/route.rs`,
`golden_payload::kimi_plane_cases_pin_borrowed_cards_and_missing_api_coverage`).

Open-weight inheritance rules, each with its test in `crates/fusiform-module/src/route.rs`:

1. A closed-weight row never inherits
   (`inheritance_tests::a_closed_weight_row_does_not_inherit`).
2. A provider that published any rate keeps its own card; a partial card is
   not topped up (`inheritance_tests::a_provider_that_published_any_rate_keeps_its_own_card`,
   `inheritance_tests::a_partial_card_is_not_topped_up_from_the_creator`).
   A sourced `rate.reasoning` billing rule is not a published price: it does
   not block inheritance, and an inheriting row does not copy the creator's
   rule.
3. A published rate is left exactly as published
   (`inheritance_tests::a_published_rate_is_left_exactly_as_published`).
4. Inheritance never supplies a mode rate
   (`inheritance_tests::inheritance_never_supplies_a_mode_rate`).
5. A point-in-time read does not inherit
   (`inheritance_tests::a_point_in_time_read_does_not_inherit`).
6. A family with no curated creator inherits nothing
   (`inheritance_tests::an_uncurated_family_inherits_nothing`).
7. A model that its creator has withdrawn lends no price
   (`inheritance_tests::a_withdrawn_creator_model_lends_no_price`).

The marker survives decoding in every rate state that carries it
(`wire_types_decode_the_wire::a_borrowed_marker_survives_the_published_type_in_every_state`).

### 4.5 Never served

Request header and body overrides are never served: the per-model `provider`
override block and the request-selecting parts of `experimental` (the
parameters and headers that switch a mode on)
(`served_vocabulary::unreliable_and_renderer_selecting_fields_are_not_facts`,
`served_vocabulary::mode_request_bytes_never_reach_a_fact`). The upstream's
endpoint claims are served instead as `wire.npm`, `wire.api` and `wire.shape`
(§4.1), never under their upstream names, and `wire.family` states a verified
request protocol. None of them supplies header or body overrides; how to encode
a request stays with the consumer.

### 4.6 `model.kind`

`model.kind` says what kind of work a model does. The values are the closed
set `MODEL_KINDS` in the protocol crate:

| Value | Meaning |
| --- | --- |
| `decision` | the model returns a typed choice, with probabilities, among options the request defines |
| `extraction` | the model returns typed values it reads, computes, estimates or forecasts from its input |

Neither kind writes conversational replies.

1. A curated row states it ([`curated-data.md`](curated-data.md) §4). On an
   upstream row it repeats models.dev's `model.type` when that is `decision` or
   `extraction`, on current and dated reads. It is derived on each read and
   never stored. Every other label, and a missing one, leaves the key absent;
   nothing else is inferred from the row.
2. **Absent means not stated.** It never means `chat`, and a consumer must not
   default it to `chat`.
3. **A consumer must refuse chat work on any row whose `model.kind` is present
   and is not `chat`.** A decision or extraction model given a chat prompt does
   not answer it.
4. A value outside `MODEL_KINDS` is rejected when the curated file loads, so it
   is never served
   (`curated_models::planted_model_kind_outside_the_vocabulary_is_rejected`).
   A new value arrives only with a new `fusiform-protocol` version; `model.kind`
   is introduced in 0.39.0.
5. It is advisory: it decides which work a model receives, not the bytes of a
   request.

## 5. `catalog.get`

### 5.1 Request

Every field is optional; `{}` reads the current catalog.

| Field | Type | Default | Meaning |
| --- | --- | --- | --- |
| `source` | string | `models.dev` | the upstream |
| `at_ms` | integer | now (§3) | resolve at this instant (epoch milliseconds) |
| `fact_prefixes` | array of strings | every fact | return only facts whose key starts with one of these |
| `include_retired` | boolean | `false` | include models whose `existence` is `absent` |
| `provider_id` | string | none | only this provider |
| `model_id` | string | none | only this model; requires `provider_id` |
| `auth_method` | string | none | select a billing plane: `apikey`, `chatgpt`, `oauth`, `antigravity`, or `gateway` (Anthropic only); requires `provider_id`, current-only; see [`billing-planes.md`](billing-planes.md) |
| `paged` | boolean | `false` | read whole providers in bounded pages; no provider/model/plane selector |
| `page_token` | string | none | opaque continuation from `next_page_token`; requires `paged: true` |

`model_id` without `provider_id` is `bad_request`
(`route::a_model_id_without_a_provider_is_refused`).

An explicit `at_ms` is a dated read. Neither
mode applies current layers such as aliases, inherited rates, canonical links,
wire corrections, or derived lineage and protocol facts to dated reads.
Curated rows, fact overrides, cache-lifetime rules and judgments still resolve
from the records in force at the requested instant.

### 5.2 Response

| Field | Present | Meaning |
| --- | --- | --- |
| `source` | always | the upstream read |
| `resolved_at_ms` | always | §3 |
| `catalog_version` | always | §3 (`route::the_response_carries_the_catalog_version`) |
| `models` | always | §4 |
| `next_page_token` | on a non-final paged response | opaque continuation for the next page; absent on all unpaged reads |
| `withheld` | when non-empty | §5.3 |
| `retired` | when non-empty | §5.4 |
| `uncertain` | when non-empty | §5.4 |
| `aliased` | when non-empty | §5.5 |
| `curated` | when non-empty | §5.6 |
| `login_methods` | on current reads, when non-empty | upstream and alias login allowlists, same member shape as `curated` (§5.6) |
| `wire_corrections` | when non-empty | sourced current-read corrections/withholding of `wire.api` (§4.1) |
| `fact_overrides` | when non-empty | sourced additions or replacements applied on this read (§5.8) |
| `plane` | on a billing-plane read | [`billing-planes.md`](billing-planes.md) |
| `billing_rules` | on a billing-plane read, when non-empty | [`billing-planes.md`](billing-planes.md) |
| `time_windows` | when a served row carries a `rate.<role>.window.<name>` key | the dated price-window definitions behind those keys (below) |

Each `time_windows` entry is one dated definition of a provider's named price
window: `provider`, `window` (`peak`), optional `models` (model ids under
`provider` it covers; absent means every row of the provider), `multiplier`
`{numerator, denominator}`, `timezone` (`UTC`), `spans`, `exceptions`,
`established_at_ms`, optional `until_ms`, `review_by_ms`, `source_ref` and
`quote`. A span is `{weekdays, start_minute, end_minute}`: ISO weekdays
(Monday 1, Sunday 7) and minutes of the day, start inclusive and end exclusive,
never crossing midnight. An exception `{from_ms, until_ms, note}` is a
half-open interval of exact instants in which the window does not apply; a
Chinese public holiday is the China-time day, 16:00 UTC the day before to 16:00
UTC that day. A request is inside the window when its instant falls in a span
and in no exception. The list holds every definition of that provider and
window established at or before the read instant, oldest first: a superseded
one carries `until_ms`, the next definition's start, so a dated read finds the
one that applied then and never sees a later one. A row with window keys and
no entry in force cannot occur. Since protocol 0.107.0.

Every response field reaches the golden fixture
(`golden_payload::every_read_response_field_reaches_the_fixture`), and the
served bytes match it (`golden_payload::the_served_payloads_match_the_golden_fixture`).
A read without `auth_method` carries no plane fields
(`golden_payload::every_non_plane_golden_case_has_no_plane_bytes`).

#### Whole-catalog paging

Send `{"paged":true}` for page one. Repeat the same filters with `page_token`
set to the previous `next_page_token` until that field is absent. Repeat page
one's exact `at_ms` for a dated read and leave it absent for a current read.
Changing its presence or value is `bad_request`. Providers are ordered by ascending provider id (the model map
is a `BTreeMap` keyed by `provider/model`); a provider is never split. Pages
greedily include whole providers while the **actual compact serialized response**,
including disclosures, the token and `trust_id`, fits 3 MiB (3 × 1024 × 1024 bytes). This
leaves envelope/framing headroom below the supervisor's 4 MiB per-module-reply
frame limit. A single provider exceeding 3 MiB is returned alone, never dropped;
a provider exceeding 4 MiB would require model-level paging.

All model-scoped disclosures (`withheld`, `uncertain`, `curated`, `login_methods`, `aliased`,
`retired`, `billing_rules`, `wire_corrections`, `fact_overrides`, `time_windows`) are scoped to that page's providers. Providers with
only withheld facts or only local `overrides` entries still have a page. Bulk reads do not populate `retired`,
and paging cannot select a billing plane, so `plane`/`billing_rules` are absent.
`source`, `catalog_version`, and **page one's `resolved_at_ms`** repeat on every
page. Merge the model maps and concatenate disclosures to reconstruct the read.

The opaque token's versioned encoding is
`v1:<catalog_version>:<resolved_at_ms>:<last_provider_id>` for a current read
and `v1-at:<catalog_version>:<resolved_at_ms>:<last_provider_id>` for a dated read. The two numbers are
canonical decimal i64 values; only the first three colons are separators.
Consumers must forward the token unchanged, not construct it. A malformed token,
a token without `paged: true`, or paging combined with `provider_id`, `model_id`,
or `auth_method` is `bad_request`.

If the store's current version differs from the token's, the continuation is
refused with its own code, `catalog_changed`, so a reader can recognise it
without matching message text. Retrying the same token cannot repair it.
Discard partial pages and begin a new read from page one. An unchanged version means unchanged stored content,
and every page is evaluated at the first page's instant, so a price window that
starts between two pages changes neither. Current reads remain current reads
internally: converting them into `at_ms` reads would skip
serve-time inheritance and aliases, and use recorded eras for curated rows.
Historical paging is supported by repeating the explicit `at_ms` on every page.

**Unpaged whole-catalog reads:** an unpaged read with no `provider_id` whose
compact reply would exceed 4 MiB, the supervisor's limit for one reply frame,
is refused with `bad_request` naming `"paged": true`. It is never truncated,
because a partial catalog would make the missing models look retired. A reply
exactly at the limit is served whole, and provider-scoped reads are never
checked
(`route::paging_tests::an_unpaged_whole_catalog_over_the_frame_limit_is_refused_never_truncated`).
`ck models get` without `--provider` pages automatically, restarting at most
three times on snapshot refusals or version changes, and merges before JSON
output or rendering. Provider-scoped CLI reads remain unpaged.

Tests: `route::paging_tests::pages_cover_whole_providers_in_order_and_scope_disclosures`,
`route::paging_tests::disclosure_only_providers_survive_and_oversized_providers_are_not_split`,
`route::paging_tests::continuation_after_era_write_is_refused`,
`route::paging_tests::invalid_paging_requests_are_bad_requests`,
`route::paging_tests::embedded_seed_paging_measurement_and_unpaged_compatibility`,
`paging_tests::paging_loop_merges_and_restarts_on_version_change`, and
`paging_tests::paging_loop_restarts_snapshot_refusals_and_bounds_restarts`.
The golden case `catalog.get — first provider page` carries a real continuation.

### 5.3 Refusals and withheld facts

1. An unknown provider is `no_coverage`, on both the bulk and the named path,
   rather than an empty catalog
   (`route::an_unknown_provider_is_refused_rather_than_answered_with_zero`,
   `route::an_unknown_provider_is_refused_on_the_single_model_path_too`).
   Provider ids are models.dev's own slugs.
2. An unknown model under a known provider is `no_coverage`, and the message
   says Model Catalog doesn't know the model and names up to three close model
   ids that exist (or `ck models get --provider <provider>` when nothing is close)
   (`route::an_unknown_model_under_a_known_provider_is_no_coverage_with_lookup`).
   `catalog.history` and `catalog.get` share this text.
3. A known model that is retired, or did not yet exist at `at_ms`, is an
   answer, not a refusal
   (`route::a_known_but_retired_model_answers_rather_than_refusing`,
   `route::a_known_model_before_it_existed_answers_rather_than_refusing`).
4. A fact covered by a correction at the read instant is left out of `models`
   and named in `withheld`, with every covering correction's window, reason and
   fields (`route::a_corrected_fact_is_named_as_withheld_on_the_wire`,
   `route::the_single_model_read_also_names_a_withheld_fact`). A model whose
   facts are all withheld is still listed
   (`route::a_model_whose_facts_are_all_withheld_is_still_discoverable`).

### 5.4 Retired and uncertain

- **`retired`**: on a named read (`provider_id` and `model_id`) of a retired
  model without `include_retired`, the model is named here with
  `retired_at_ms`, the instant fusiform first observed it gone
  (`route::a_named_read_of_a_retired_model_says_so`). A bulk read omits retired
  models without listing them (`route::retired_models_are_excluded_by_default`).
  A retired alias id and a curated row the file holds are reported the same
  way on current reads, with the instant fusiform stopped serving them, and a
  retired-inclusive read lists them marked `existence: absent` (see
  [`curated-data.md`](curated-data.md) §4, "Held rows").
  A retired alias with a sourced replacement also carries `successor`, a full
  `provider/model` identity: on the absent row for `include_retired` reads, or
  on its named `retired` entry otherwise. The row fact respects fact-prefix
  filters. No successor is inferred when none is curated.
- **`uncertain`**: on a historical read, a fact whose value is served but sits
  inside a later era's observation window is listed with
  `superseded_after_ms` (the last instant the value was confirmed) and
  `superseded_by_ms` (the instant it was seen changed). The change happened in
  `(superseded_after_ms, superseded_by_ms]`. Always empty on a current read
  (`route::a_historical_read_reports_uncertainty_on_the_wire`).

### 5.5 Aliases

Some routes expose a model under an id models.dev does not carry. A curated
alias (see [`curated-data.md`](curated-data.md)) serves the target row's facts
under the alias id and names it in `aliased` with `target_provider_id`,
`target_model_id` and `source_ref`. The target's `capability.structured_output`
claim is not projected: whether JSON Schema is enforced depends on the route,
which a model-level fact cannot establish. The target's `wire.*` claims are
also omitted because an alias reaches a different backend. Rules, tested in
`crates/fusiform-module/src/route.rs`:

1. Current reads only; a point-in-time read never aliases
   (`alias_tests::a_point_in_time_read_never_aliases`).
2. A real upstream row for the alias id always wins
   (`alias_tests::a_real_row_for_the_alias_id_wins`).
3. Prices through an alias carry `inherited_from` with basis `alias`
   (`alias_tests::a_named_alias_read_serves_the_target_under_the_alias_key`),
   including mode rates (`mode_rates::an_alias_carries_its_targets_mode_rates_marked`).
   An alias can carry a `billed_as` rule without a marker; the target price
   on the alias row still carries its own marker.
4. Structured-output claims are omitted from aliases while remaining on the
   target row (`alias_tests::structured_output_is_not_projected_onto_an_alias`).
   The same holds for `wire.npm`, `wire.api` and `wire.shape`
   (`alias_tests::wire_facts_are_not_projected_onto_an_alias`).
   Route facts never project from the target either. When the alias table
   establishes tier routes, only that alias receives
   `route.reasoning_wire_ids` and `route.reasoning_default`. Every effort must
   appear in the target's served `capability.reasoning_options`. Uncurated
   aliases carry neither fact; fact-prefix filters apply normally.
5. A retired or absent target serves nothing
   (`alias_tests::a_retired_target_serves_nothing`,
   `alias_tests::an_absent_target_serves_nothing_and_names_it`).
6. A provider with only aliases, live or retired, is known on current reads: a
   read of that provider answers with them, and a wrong model id under it is
   refused as an unknown model
   (`alias_tests::a_provider_read_serves_a_provider_that_has_only_aliases`).

### 5.6 Curated rows

`curated` lists rows served from `data/curated-models.json` rather than from
stored upstream observations. Each entry has `model`, `auth_methods`,
`source_ref` and `review_by_ms`. `auth_methods` is an allowlist: a consumer
must refuse a credential whose login method is not listed. Upstream and alias
rows can instead carry the parallel `login_methods` disclosure described below.
A curated row may be the only thing fusiform serves under its provider
(`typesafe`, which models.dev
does not list): such a provider is known to every read, so a named read of a
model it does not carry is refused as an unknown model, not an unknown
provider (`route::system_one_tests::an_unknown_typesafe_model_is_refused_as_an_unknown_model`).
On an `at_ms` read, each entry comes from the curated claim in force at that
instant (§3 item 7).
Rules are in [`curated-data.md`](curated-data.md) §4.

`login_methods` has the same member shape (`model`, `auth_methods`, `source_ref`,
`review_by_ms`), but describes sourced login restrictions on upstream and
alias rows, not curated model facts. It applies only to current reads and does
not enter model fact history. An alias can carry its own allowlist but never
inherits its target's. A plane read omits a row whose allowlist excludes the
method. A fact-prefix filter does not remove the disclosure of a served row.
The `google/antigravity-*` aliases list only `antigravity`; plain
`google/gemini-*` rows are unlisted. An unlisted row carries no established
login claim, and its treatment is up to the reader.

### 5.7 Canonical links

`canonical_links` discloses sourced lab identities supplied where the upstream
row's `model.canonical_id` is null or absent. It is an array, omitted when empty,
whose entries have `model`, `canonical_id`, `source_ref`, `quote`,
`lab_source_ref`, `lab_quote` and `review_by_ms`. For example, a current
`ollama-cloud/kimi-k2.6` read serves `model.canonical_id: "moonshotai/kimi-k2.6"`
and names that route, value, the Ollama library sentence and the models.dev lab
entry in the disclosure. It is a curated identity claim, not an observation.

Any non-null upstream identity wins without a disclosure, even if it disagrees.
`at_ms` reads never apply links. Named, bulk and paged current reads all fill
only null or absent identities and disclose each applied link. An alias that
serves its target's linked identity has its own entry, with the alias id in
`model`. Fact-prefix
filters still apply: `model.` and `model.canonical_id`
include the value and disclosure; `rate.` alone includes neither. Neither the
stored fact nor its history changes. Sources and review rules are in
[`curated-data.md`](curated-data.md) §5.

#### Separately named speed tiers

`speed_twins` discloses current-read speed pairings as an array of
`{model, twin, mode, label, source_ref, review_by_ms}`, with fully qualified
`provider/model` identities for `model` and `twin`. It is omitted when no
speed-twin fact survives filtering. It never appears on `at_ms` reads.

`route.mode_wire_ids.fast` is `k3.1-pro-highspeed` for
`kimi-code-plan-global/k3.1-pro` and `kimi-k3.1-pro-highspeed` for
`moonshotai/kimi-k3.1-pro`. Both serve `route.mode_labels.fast: "Highspeed"`.
Each twin retains its own rates and gains `model.mode_of`. Routing selects `fast` from
the base's `rate.<dimension>.mode.fast` and the plan's `service_tiers`, omits
the twin from pickers, and sends the mapped wire id. Calls already made with
the twin id are priced from the twin row, not from the base.

On current reads, each derived mode rate copies the twin's served value in the same read context,
including `inherited_from`. Plain reads copy the twin's own rates; apikey
billing-plane reads copy its Moonshot Highspeed proxy card. A twin's
context-tier price keeps the context selector first, as in every combined key
(`rate.input.above_context.<n>.mode.fast`, §4.1). Other API
mode rates remain stripped from quota proxies. Fact filters widen internally
to obtain the twin rates, then narrow back to exactly the requested keys.
On dated reads, the current pairing selects the twin, but the rate comes
from the twin's stored era in force at `at_ms`. There is no projected key for
a dimension before its first rate or while the rate or twin is withdrawn;
the base rate is never substituted. While the base's own upstream row prices
the level, that price is served, the twin fills in no other dimension, and
current reads advertise no pairing: no `route.mode_wire_ids`, `model.mode_of`
or `speed_twins` entry for it. The pairing returns when upstream withdraws the
price, or the whole row and a curated one takes its place. A quota proxy serves
no API mode price, so there the pairing stays even while the base's own row prices
the level (`billing_plane_tests::an_upstream_level_that_a_plan_drops_leaves_the_twin_in_place`).
Routing facts and `speed_twins` stay
current-only. The projection creates no upstream eras on the base.

`model.variant_of` (added in `fusiform-protocol` 0.109.0) marks Fireworks
routers that the rule recognizes but does not pair as a single level. The row
keeps its own facts and prices and never carries `model.mode_of`. The object
always has `model_id`, `levels` and `region`: `model_id` is the underlying
`accounts/fireworks/models/<name>` id, or null if that row is missing or a
single-level candidate's canonical identity does not match that base.
`levels` lists the closed service levels in suffix order (empty for a region
alone); `region` is the two-letter region in the suffix, or null. Current and
`at_ms` catalog reads use the rule and rows in force at the read instant. The
marker is not an upstream fact and does not project into served history.

### 5.8 Fact overrides

`fact_overrides` discloses each fact whose served value is a sourced curated
value rather than the upstream's. It is an array, omitted when empty, whose
entries have `model` (the `provider/model` entry in `models` carrying the
value), `provider_id` and `model_id` (the row the override is declared for),
`fact_key`, `value` (what `models` serves), `replaces` (the upstream value it
replaces, or `null` for an addition), `reason`, `source_ref`, `quote`,
optional `notes`, `established_by`, `established_at_ms` and `review_by_ms`.

An entry is either a REPLACEMENT, whose `replaces` is the upstream value it
corrects, or an ADDITION, whose `replaces` is always present and `null`: a
fact models.dev publishes no value for, sourced from the vendor's own
documentation. The added facts are `limit.audio_tokens_per_second`,
`capability.server_side_fallback`, `capability.mid_conversation_system`,
`capability.allowed_fallback_models`, `route.refusal_fallback.bio`,
`route.refusal_fallback.cyber`, `capability.effort_change_cache`,
`capability.adaptive_thinking`,
`capability.preserved_reasoning`, `capability.persistent_reasoning`,
`capability.reasoning_default`, `rate.input_image`, `rate.output_image`,
`rate.cached_input_audio`, `rate.standby.per_second`, `rate.reasoning`,
`capability.aspect_ratios`, `capability.output_audio`,
`limit.output_duration_ms`, `limit.output_audio_tokens_per_second`,
`limit.output_video_tokens_per_second.resolution.360p`,
`limit.output_video_tokens_per_second.resolution.720p`,
`limit.output_video_tokens_per_second.resolution.1080p` and
`limit.output_video_tokens_per_second.resolution.4k`.

For example, a current `google/gemini-4-argon` read serves
`limit.output: 65536` where models.dev publishes 32,768, Google's cap for a
non-streaming request; Google's streaming cap is 65,536. The disclosure names
both values and quotes Google's model page and latest-model guide
(`golden_payload`: `catalog.get — sourced output override`). A current
`google/antigravity-gemini-4-neon` read serves `limit.context: 524288` instead
of the inherited 1,048,576; the disclosure names the alias and quotes the
context window Google documents for Antigravity. The target row is unchanged.
A current `anthropic/claude-opus-5-5` read serves `capability.server_side_fallback:
true`, meaning the Claude API accepts `fallbacks: "default"` with the
`server-side-fallback-2026-07-01` beta header for it, and discloses an
addition quoting Anthropic's refusals-and-fallback page
(`golden_payload`: `catalog.get — sourced server-side fallback addition`).
`anthropic/claude-haiku-5-5` serves `false`, which Anthropic states.
`capability.mid_conversation_system` describes only persistent `role: "system"`
messages inside `messages`, without a beta header, not the beta turn-scoped
`clear_at` variant. Supported `anthropic` rows serve `true`, Sonnet 5 and
Opus 4.7 serve `false`, and absence on any other row means not stated. Its
additions use the same dated-history and upstream-wins rules.
`capability.reasoning_default` serves the effort a vendor documents its API
applying when a request names none, for example `{"type":"effort","value":"medium"}`
on `openai/gpt-5.5`. A row applies only while that row's served
`capability.reasoning_options` lists the effort in an entry of type `effort`,
so a runner sending the default never sends an effort the row says the model
refuses; a read filtered to the default fetches the options to check it
against and drops them again
(`fact_overrides::a_current_read_serves_the_documented_reasoning_default`).
Absence means the vendor documents no default, as for `openai/gpt-6.2-sol`.

1. **Current claims and stored historical reads.** Both current and `at_ms`
    reads apply unscoped claims from `fact_override_era` (the claim in force
    now, or in force at `at_ms`), never from the compiled file. Signed releases
    write `fact_override_era`: first install imports the base's rows, and each
    later release appends added or changed unscoped claims and removal
    tombstones at its publication instant (`published_at_ms`), comparing the
    full stored claim row including provenance.
    `at_ms` reads apply and disclose the claim in force, or leave upstream
    untouched before the first era and after a tombstone. `catalog.history`
    still lists upstream eras only. For example, the golden case
    `catalog.get — dated Flash Image split rates` serves $3/M text output and
    $60/M image output at 2026-11-11 23:36:33Z: the seed fixture supplies the
    text rate in that fixture store and the dated override history supplies the
    image addition.
    Historical claims from before the text replacement was retired are tested
    by `fact_overrides::retired_flash_text_override_stays_historical_after_upstream_correction`.
2. **Only while upstream publishes `replaces`.** When the stored upstream
   value is anything else, including the override's own value, or the fact is
   absent or withheld by a correction, that replacement is not applied or
   disclosed. An override can never hide a later upstream change
   (`fact_overrides::an_upstream_value_other_than_replaces_is_served_as_published`).
   An addition applies only while the stored upstream row has no such fact:
   once upstream records the key, with any value including `null`, or a
    correction withholds it, the addition stops applying
    (`fact_overrides::an_upstream_value_for_the_key_suppresses_the_addition`).
    On an `at_ms` read both guards use the stored upstream at that instant,
    never today's upstream (`fact_overrides::dated_override_guards_use_upstream_at_the_requested_instant`).
3. **Named, bulk and paged reads alike**, and billing-plane (`auth_method`)
   reads, which are current-only and retain disclosures only for facts the
   selected plane serves
   (`fact_overrides::a_current_read_serves_the_override_and_discloses_it`,
    `fact_overrides::a_current_read_serves_the_documented_server_side_fallback`).
    Paging keeps each entry with the provider of its `model`.
    Plane-scoped rows apply on current plane reads only: the curation row's
    optional `auth_method` must match a declared billing plane for its
    provider and the selected plane of the read. A scoped row takes precedence
    over an unscoped row for the same model and fact only if its upstream guard
    matches; otherwise the unscoped row can still apply. Scoped rows do not
    enter `fact_override_era`, and plane reads still refuse `at_ms`. The
    response's `plane` identifies the scope; the disclosure shape is unchanged.
4. **Current aliases inherit unscoped target overrides.** An alias entry is
   built from its target's served facts, including `limit.output` after any
   override applied to the target. An inherited disclosure has the alias id in
   `model` and the target in `provider_id`/`model_id`
   (`fact_overrides::the_antigravity_alias_serves_the_overridden_value`).
   `capability.server_side_fallback`, `capability.mid_conversation_system`,
   `capability.allowed_fallback_models`, the `route.refusal_fallback.*` keys,
   `capability.effort_change_cache`, `capability.adaptive_thinking`, `capability.preserved_reasoning`,
   `capability.persistent_reasoning` and `capability.reasoning_default` are
   exceptions: they describe what the vendor's own API accepts or applies, so
   an alias route reaching the model another way never carries them
   (`fact_overrides::the_antigravity_route_to_opus_does_not_carry_server_side_fallback`).
   A curated row (§5.6) is fusiform's own data and replaces no upstream value,
   so no override for its model applies to it. The provider-wide
   `rate.reasoning` addition does, and is disclosed, if the row has a priced
   `rate.output` and no `rate.reasoning` of its own.
5. **Filters apply.** A fact-prefix filter that excludes the fact excludes the
   disclosure too
   (`fact_overrides::a_filter_excluding_the_fact_serves_and_discloses_nothing`).
   A filter naming an added fact still reaches the rows it is added to, even
   though the store holds no fact under that key.

Rules for the data are in [`curated-data.md`](curated-data.md) §10.

### 5.9 Operator quality scores

Current `catalog.get` reads join the operator's current store grades to each
row's served `model.canonical_id`. A row without a canonical id uses its own
`provider/model` key. Several providers serving the same canonical model share
one grade. Alias rows receive grades only through a matching served canonical
id, never through a target's provider/model key. Billing-plane reads keep the
plain read's grades for the same row.

Chat rows (absent `model.type` or `chat`) receive `quality.elo` (general quality)
and `quality.eq` (writing and judgment). Their effort-specific forms and
`quality.graded_effort` follow the same rule; workload facts do not. A task grade is served from the row's
grade key only if the row meets the kind's rule at the read instant, even when
other rows share the same key. Transcription requires audio input; speech,
image, and video require the corresponding output modality (audio for speech).
Search requires `model.type=search`; decision requires `model.kind=decision`.
An ineligible row has no grade fact for that kind. The bare `quality.grade`
fact is retired.
Higher task grades are better and compare only among engines doing the same task. All dimensions are
advisory judgments for routing selection, not upstream measurements or
instructions changing request bytes. Withdrawn grades are absent facts. Numbers
retain their decimal representation without a binary-float conversion.
`fact_prefixes` applies normally (`["quality."]` selects all quality dimensions).

Workload judgments use the same canonical key as grades and resolve on both
current and dated reads, from their recorded time. Local overrides follow the
same rule. A default is served only where the row lists that effort. A minimum
is a routing threshold, not a request effort: it is served on every row reached
by the judgment, even if the row does not list that effort or has no reasoning
options. For the named workload, run the lowest effort the row offers at or
above the minimum, or drop the row if it offers none.

When writing a workload judgment through `quality.workload` or
`ck models workload`, a minimum must be a nonblank exact value listed by an
`effort` option in `capability.reasoning_options` on at least one current
catalog row. The default must still be offered on a current row reached by the
judgment.

`workload.<name>.excluded` applies to every row sharing the key, even if the
row has no reasoning options.
The supported workload names are `reason`, `code`, `synthesize`, `lookup` and
`quick`. An exclusion has no default or minimum for that workload. An absent
exclusion fact means no exclusion is recorded, not that the model is recommended.

When at least one quality fact survives in the response, `quality_scores`
appears once at response level. Workload facts, including exclusions, count
towards this disclosure; use the `workload.` prefix to select them.

```json
{
  "source": "models.dev",
  "resolved_at_ms": 1000,
  "catalog_version": 1,
  "models": {
    "synthetic-reseller/model": {"quality.elo": 1284, "quality.eq": 1599.8}
  },
  "quality_scores": {"graded_by": "operator", "graded_at_ms": 123}
}
```

The example uses synthetic grades. `graded_at_ms` is the newest `recorded_at_ms`
among judgments actually served in this response, in epoch milliseconds. On a
paged read each page is its own response: its `quality_scores` describes only
that page's judgments, so pages of one snapshot can differ (or one can omit it).
A reader merging pages takes the newest `graded_at_ms` across them. An
unrelated grade write does not redate another model's grade. There is no
per-model attribution duplication. The object
is omitted for an empty grade table, unmatched rows, filters excluding quality,
and pages with no quality facts. Grades have their own append-only history;
point-in-time (`at_ms`) catalog reads serve the judgments in force at the
requested instant. Current reads are unchanged, and `catalog.history` remains
upstream fact history. See
[`curated-data.md`](curated-data.md) §11 for storage and operator commands.

#### Operator grade tools

`quality.grade {model, elo, eq, reason, dry_run?: true}` (chat) or
`quality.grade {model, kind, grade, reason, dry_run?: true}` (media), and
`quality.withdraw {model, kind?: task, reason, dry_run?: true}` are Mutating tools that preview
by default. Only explicit `dry_run: false` appends a row. Each committed row
advances `catalog_version` in the same transaction, using the poll-write rule
`max(now_ms, current + 1)`; previews and the migration import do not advance it.
This version is also returned by `catalog.status`, so polling consumers and
cached catalog page plans notice live grade changes.

`model` names a canonical id carried by a current served row, or the row's own
`provider/model` id when it has no canonical id. A judgment write on a key that
reaches no current row refuses `bad_request`: when the key is a served row key
whose row has a canonical id, or an alias row without one, the message names
the key judgments belong to (the model's own canonical name, or for an alias
the model it stands for) rather than calling it unknown. When the key names no
current row or alias, the message says Model Catalog doesn't know the model and
gives up to three close model keys that exist, or `ck models get --provider
<provider>` when nothing is close. `quality.workload`, `quality.decommission`,
`quality.restore` and effort-grade writes use the same write refusals
(`bad_request`). On reads, `quality.grades` and `quality.marks` with a `model`
that isn't in the catalog say Model Catalog doesn't know it (`no_coverage`),
with close-id suggestions; a known model with no history keeps its plain
no-history message. ELO/EQ, with or without `effort_grade`, requires at least one reached chat row;
an effort named with it must be offered by one of these. An `effort_grade` for the
`graded_effort` of the ELO/EQ in force refuses `bad_request`: that effort's score is `quality.elo`
itself, so send `graded_effort` to replace it. Withdrawing such a grade stays possible. Task grades require a
`kind` from `transcription`, `speech`, `image`, `video`, `search`, or `decision`, and at least one reached
row that meets that kind's rule. For media, `capability.input_modalities` contains
`audio` for transcription; `capability.output_modalities` contains `audio`
for speech, `image` for image, or `video` for video. Search instead requires
`model.type=search`; decision requires `model.kind=decision`. Missing capabilities,
mixed dimensions and incomplete grades refuse `bad_request`. All numbers must be finite and
positive; invalid numbers and empty reasons refuse `bad_request`. Withdrawals
without a current grade refuse `no_coverage`. Withdrawing a previously graded
key remains possible after its last served row disappears. Omitted withdrawal
`kind` targets ELO/EQ; a kind targets only that task's grade.

`local:<provider>/<model>` identifies an independent local engine. Both parts
are nonempty, without whitespace or control characters; nested model paths
are allowed. Local keys are validated syntactically, never looked up in the
catalog, and never attach to catalog rows. They permit task grades with kind
and withdrawals of those grades only; ELO/EQ and decommission marks refuse
`bad_request`. Local writes advance the catalog version and notify the bus
publisher just like catalog-key writes.

Both write responses have `dry_run`, `model`, `current` (the current grade, or
null), `new` (the proposed or committed record), `affected_count`, and
`affected_ids` (up to ten served row ids in lexical order). For task grade
writes and withdrawals, the count and ids include only reached rows that
currently meet the kind's rule. For ELO/EQ writes they include only chat rows.
A grade record has
`model`, `elo`, `eq`, `withdrawn`, `graded_by`, `reason`, and `recorded_at_ms`.
Chat records carry numeric `elo` and `eq` and omit `grade`, retaining their
existing wire shape. Task records add `kind` and numeric `grade`, and set `elo` and `eq`
null. Withdrawal records set `withdrawn: true`, both chat numbers null, and omit
`grade`, retaining `kind` for a task withdrawal.

CLI equivalents are `ck models grade <model> --elo N --eq N --reason TEXT`
and `ck models grade <key> --kind K --grade N --reason TEXT`; both preview unless
`--commit` is supplied. `ck models grades` and `withdraw-grade` handle either
kind of judgment; `withdraw-grade <key> [--kind K]` selects the judgment to withdraw.

`quality.grades {model?: key, prefix?: string}` is Pure. `model` and `prefix`
are exclusive. With neither it returns `{grades: [...]}` containing every
current, non-withdrawn grade ordered by (key, kind). With `prefix`, it returns
that current state only for keys starting with the literal prefix; `local:`
is the local-engine refresh query. Empty results are `{grades: []}`. These two
forms have at most one row for each (key, kind) and never contain an
effort-specific grade or a workload setting.
With a key it returns that key's full history newest first, withdrawals
included; no history refuses `no_coverage`. Besides `grades`, such a reply can
have `effort_grades`, grade records with `effort_grade` set, and `workloads`,
records with `model`, `workload`, `effort_default`, `effort_minimum`,
`excluded`, `withdrawn`, `set_by`, `reason` and `recorded_at_ms`. Each list is
newest first and is omitted when empty; `grades` is always there. They contain
published rows (`graded_by` or `set_by` is `operator`) and rows written on this
computer (`user`). Request and response types live in
`fusiform-protocol`.

Producer-generated samples and their SHA-256 manifest live in
`crates/fusiform-module/fixtures/quality-grades-prefix-v1/`. Its older-release
refusal sample is static; the current serializer regenerates the other three.

#### Operator routing veto

`quality.decommissioned: true` is an operator judgment: **routing must never
select a row carrying it**. The fact is absent, never false, when the newest
mark for the key is a restoration or no mark exists. Like grades, it joins on
the row's served `model.canonical_id`, falling back to its own row key; reseller
rows sharing that canonical id receive the same veto. Alias rows without a
served canonical identity are excluded exactly as for grades.
Both current and dated reads serve marks in force at the read instant. The `quality_scores`
disclosure attributes grades and marks to the operator, with `graded_at_ms` the
newest recording time among the quality records actually served. Filtering and
paging omit the disclosure when no quality facts survive.

`quality.decommission {model, reason, dry_run?: true}` and
`quality.restore {model, reason, dry_run?: true}` are Mutating, preview-by-default
tools. Unknown served keys and empty reasons refuse `bad_request`. With
`withdraw: true`, either tool takes back this computer's own mark, also after its
last served row disappears; without such a mark it refuses `no_coverage`.
Only `dry_run: false` appends an era and advances `catalog_version` atomically;
previews write nothing. Both responses have `dry_run`, `model`, `current` (last
mark or null), `new`, `affected_count`, and `affected_ids` (at most ten row ids
in lexical order). Mark records contain `model`, `decommissioned` (boolean),
`marked_by`, `reason`, and `recorded_at_ms`. Repeated marks and restorations
remain in the append-only history.

`quality.marks {model?: key}` is Pure. Without a key, `{marks: [...]}` lists
current decommissioned keys ordered by key. With a key it returns that key's
decommissions and restorations, published and local, newest first; no history refuses
`no_coverage`. It leaves out withdrawals of a local mark (`withdraw: true`), because a
withdrawal is neither of the two. So the newest row can be a local restoration while
the published mark is in force again; the list without a key shows what is.
`quality.grades` remains unchanged.

CLI equivalents are `ck models decommission <model> --reason TEXT [--commit]`,
`ck models restore <model> --reason TEXT [--commit]`, and
`ck models marks [--model <key>]`. Writes preview unless `--commit` is supplied.

### 5.10 Model lineage

`model.lineage` is a curated per-row classification for routing panel diversity
(one seat per lineage) and same-lineage cost fallback. Its closed string set is
`claude`, `gpt`, `gemini`, `grok`, `qwen`, `kimi`, `glm`, `deepseek`, `minimax`,
`mistral`, `llama`. An unclassified row has no fact. The string `other` is never
served; consumers may treat absence as their own other group.

The published `model-lineage` document (from signed releases, stored in
`store_document_era`) applies exact model overrides first, then
an exact models.dev `model.family` mapping. Only a row without a family may
fall back to the lab prefix of its served `model.canonical_id`. If both fields
are absent, a final map of first-party providers may establish lineage; a
reseller id or model name never does. A present but unmapped family blocks both
fallbacks. Gemma belongs to `gemini`; Muse belongs to `llama` under routing's
current grouping. These are routing policy groups, not claims of identical
weights or request formats.

Aliases use their own exact override or their own served canonical identity,
never a target's exact-model override or copied family. The fact is computed
on current `catalog.get` reads, including billing-plane reads, before the final
`fact_prefixes` filter (`model.lineage` and `model.` both select it). Published
rows do not carry lineage on `at_ms` reads. Linked own rows resolve it at the
requested instant. It is not stored as a model claim.
See [curated data §12](curated-data.md#12-model-lineage-model-lineagejson).

### Own models

The module advertises `own-models/v1` in the manifest's `capabilities.provides`.
`catalog.own_save` takes `name`, `wire_family`, `models`, and optional
`provider_id`, `request_id`, `costs_nothing`, and `dry_run`. Each model has the
server's verbatim `id`, `context`, `tool_call`, optional `name`, `output` and
`input` modalities, and optional `canonical_id` and `price`. The catalog serves
`name` as `model.name`, or uses the model id if no name is supplied. The list
replaces the provider's full model set: any omitted model retires. Use
`dry_run: false` to save. With no `provider_id`, a new committed save returns
a fresh `own-` id (eight lowercase letters or digits after the prefix). Supply
the returned id on updates. Published data cannot use the `own-` namespace.

A caller can send a `request_id` of 1–128 characters when creating a provider
to retry a save whose reply was lost. This id is remembered across restarts. A
save without `provider_id` that reuses it returns the first provider id without
changing the provider, even if the request contains different claims or the
provider has since been removed. Updates that specify `provider_id` do not use
or reserve the request id. A preview never reserves either id: if the request
id is already known it returns that provider id; otherwise it returns an
unreserved example, not an id to use in a later save.

`catalog.own_remove` takes `provider_id` and optional `dry_run`. It retires the
provider id and all its models only when `dry_run: false`. Both write tools
return `{provider_id, dry_run}` and refuse an unknown provider id with
`no_coverage` or an already removed provider id with `provider_removed`. To add
the server again, save without a provider id and use a new request id or none;
the removed provider id is never minted again.

`catalog.recognize` takes `ids` and `own_server`. It returns `matches` in input
order with `id`, `kind` (`exact`, `similar`, or `none`), and a `candidate` when
matched. A candidate carries `canonical_id`, `name`, available limits, tool and
input capabilities, and current list prices when known. A maker's qualified
id or a bare id used by exactly one maker matches exactly. A unique match
after stripping a provider prefix and punctuation and lowercasing matches
similarly. `own_server: true` always returns `none`.

`catalog.get` serves private models in bulk, in provider-id order on pages,
by provider, by provider and model, and at `at_ms`. Naming an `auth_method`
does not change an own row. An omitted output limit serves
`min(context/4, 8192)` with `limit.output_is_default: true`. Only a confirmed
`model.canonical_id` joins the maker grade, lineage, reasoning capabilities,
and temperature support and range for that instant. An image-input row also
carries the maker's image formats and image limits. Claims the server or
operator supplied take precedence. Maker endpoint features (wire settings,
cache lifetimes, server fallback, and service modes) do not carry over. The row has no
`wire.api` or login methods because the address and credential are in the
vault, and it receives no published fact overrides, aliases, wire corrections,
or automatic rate inheritance.

A maker's decommission mark is not copied. To decommission an own model,
mark that model's own `own-…/model` key with `quality.decommission`.

- `costs_nothing: true` serves `billing.costs_nothing: true` and ordinary
  `priced` rates of zero USD nanounits for input, output, cached input, cache
  write, and reasoning. These are not `stated_zero` upstream claims.
- `price: {"mode":"typed","input":2.25,"output":8,"cached_input":0.125}`
  supplies exact USD per million tokens. `cached_input`, `cache_write`, and
  `reasoning` are optional. Rates must
  be nonnegative and exactly representable at exponent 9. They take effect
  when saved and use the published `priced` shape with stated units.
- `price: {"mode":"maker"}` requires `canonical_id`. It serves the maker's
  priced rates at the requested instant and `billing.price_from` with
  `{provider, model, confirmed: true}`. There is no `inherited_from` rate
  marker, because the person chose this price to apply to their server.
- With neither a price choice nor `costs_nothing`, there are no rate keys.
  Unknown is not free.

When input and output are priced and no more specific price is available,
`rate.cache_read` is priced at the input amount, `rate.cache_write` is
`{"state":"billed_as","key":"rate.input"}`, and `rate.reasoning` is
`{"state":"billed_as","key":"rate.output"}`. For maker prices, the maker's
published prices for these token roles take precedence over the fallbacks.

A retired model is reported under `retired` on a named read, or as
`existence: "absent"` with `include_retired`. It does not exist before its
first save. See the [served examples](../test-vectors/own-models-v1/).

## 6. `catalog.history`

Every upstream era for one fact, oldest first, with an optional dated-read
timeline or a listing of historical fact keys.

Request: required `provider_id` and `model_id`, exactly one of `fact_key` and
`fact_prefix`, and optional `source` and `served` (boolean). Supplying both key
selectors or neither is `bad_request`.

For `fact_key`, the response is `source`, `provider_id`, `model_id`, `fact_key`,
`eras`, and the optional `last_changed_at_ms`, `inherited_from` and `curated`.
Without `served: true`, this response is unchanged.

For `own-` providers, `eras` reports changes to values from local saves and,
for maker prices, the maker's published price history. Each value carries the
instant it became effective; there is no value before the first save. With
`served: true`, absent spans (including after retirement) carry no price.
These local intervals do not claim an upstream source or observation window.

With `served: true`, `served` is an ordered, contiguous, gap-free timeline from
the same `history_begins_at_ms` reported by `catalog.status`. Each segment has
`from_ms`, `until_ms` (`null` means still in force), and `state`: `value`,
`absent`, or `refused`. A value segment also has `value` and `source`:
`upstream`, `override`, `curated`, `cache_lifetime`, `speed_twin`, or
`time_window`. An upstream row's `model.kind` and `wire.family` have no eras of
their own; they carry `upstream`, the source of the `model.type` and `wire.*`
facts they are read from. A
`speed_twin` segment derives from the paired twin's stored rate in force at
that instant. A `time_window` segment is a `rate.<role>.window.<name>` key: the
base rate in force times the price-window definition in force, starting no
earlier than that definition's `established_at_ms`. A reply that serves such a
key also carries a top-level `time_windows` list of the definitions behind it,
as read at the latest sampled instant (see §5). Override segments carry
`override: {source_ref, replaces}`. Refused segments with `reason: "correction"`
list every applicable correction in `corrections`, in the same recording order
as a dated read. The singular `correction` still carries the first entry for
older readers. Segments with `reason: "no_coverage"` carry neither field: the
model has no record at that instant. `absent` means the dated read succeeds but
does not include the fact. Adjacent results merge only if all fields, including
the full correction list, match apart from the segment times.
The timeline uses the dated `catalog.get` resolver. It does not apply aliases,
rate inheritance, billing planes (the per-login pricing views a read selects with `auth_method`), or wire protocol corrections
from the current catalog.
Judgments (quality grades, marks, effort grades, workload efforts, and local
judgment overrides) may appear in dated `catalog.get`, but `catalog.history`
omits their keys and timelines. An exact key or prefix naming only judgment
facts returns `bad_request`; read grades and workload settings from
`quality.grades` with a `model`, and marks from `quality.marks`.
For an alias, `served` is empty and `inherited_from.mapping: "current"`
identifies the target as today's mapping.

For `fact_prefix`, `fact_keys` lists, in sorted order, all matching keys ever
recorded in upstream eras, overrides or curated rows for the model, or derived
from cache-lifetime rules or speed-twin rate eras. This includes historical
keys no longer present on current reads.
With `served: true`, `served_by_key` maps each listed key to its timeline. The
resolver snapshots are shared across keys, so listing timelines does not repeat
the dated catalog reads for every key. Alias ids list no historical keys.

Each era carries `value`, `boundary_at_ms`, `boundary_kind` (`observed`,
`asserted`, `seed` or `corrected`), `window_from_ms` on observed boundaries
only, and `correction` (`affected_from_ms`, `affected_until_ms`, `reason`,
`fields`) on corrected boundaries only
(`route::history_returns_eras_with_their_windows`,
`route::history_carries_the_correction_extent`).

1. `last_changed_at_ms` is when the value last genuinely changed. It ignores
   correction eras and unchanged claims from polls marked as artifacts, so it
   can be older than the newest boundary
   (`route::the_served_last_change_ignores_an_artifact_poll`). It is absent when
   the fact has no non-correction era.
2. An empty `eras` list says which of its causes applies: an unknown provider
   or model is `no_coverage`, also where a rule covers every model of the
   provider; a known model with nothing recorded for the key returns an empty list (`route::an_empty_history_names_which_cause_applies`).
3. A rate served by open-weight inheritance has no eras on the serving row;
   the response names the origin in `inherited_from`
   (`crates/fusiform-module/src/route.rs`: `inheritance_tests::the_history_route_serves_the_origin`).
4. An alias id has no eras; `inherited_from` names the target row with basis
   `alias` (`crates/fusiform-module/src/route.rs`: `alias_tests::history_of_an_alias_names_the_target`).
5. A curated row has no eras; `curated` names its source
   (`crates/fusiform-module/src/route.rs`: `curated_tests::curated_history_names_the_source_without_storing_eras_or_changing_status`).
   The curated row's own history is recorded separately and appears in the
   optional served timeline as well as `catalog.get` with `at_ms` (§3 item 7).

## 7. `catalog.status`

What fusiform has been doing. Request: optional `source`, optional `polls`
(how many recent polls; default 10).

| Field | Meaning |
| --- | --- |
| `store` | signed store delivery status; older producers may omit it |
| `curation_skipped` | omitted when the applied curation has no skips or the stored report can't be read, which the log names; otherwise `count`, the `release` of the report, and up to ten `entries` with `document`, `entry` and `reason` |
| `legacy_store_moved_to` | optional archive filename; present only in the process that moved aside a legacy database |
| `catalog_version` | §3; a cursor to compare, not a snapshot identity |
| `rates_version` | rate change cursor in milliseconds; compare with a previous reply, not a snapshot identity |
| `bus_published_version` | last catalog version acknowledged by the bus in this process; null before the first acknowledgement |
| `bus_publish_failures` | failed publication attempts during this process lifetime; starts at 0 |
| `bus_last_error` | text from the last observed publication error, null before any error; retained after recovery |
| `model_count` | stored upstream models present now (§3); curated rows, aliases, and own models are not counted |
| `models_priced` | how many of those carry at least one rate (`route::status_reports_how_many_models_can_be_priced`) |
| `served_facts` | the served vocabulary, whether or not any model carries a key; context-tier and mode rates are discovered on models under the listed base keys (§4.1) (`route::status_names_served_keys_no_model_in_this_store_carries`) |
| `history_begins_at_ms` | the earliest instant a point-in-time read accepts; absent on an empty store and while `history_loading` is true |
| `history_loading` | `true` while a new computer serves the current catalog before its price history is there; otherwise left out. See below |
| `era_count` | total stored upstream eras; own-model eras do not contribute |
| `failures` | absent when no `failed` observation is stored; otherwise `ever`, `last_at_ms`, `polls_back` and `last_class` from stored `failed` observations (imported publisher history, not local signed-store poll failures) (`served_corrections::a_failure_older_than_the_poll_window_is_still_reported`) |
| `recent_polls` | newest stored `observation` rows, newest first: publisher observations imported with the base (which can include 304s and failures) plus `changed` observations written by release replay. Local head checks never write rows here (`route::status_reports_quiet_polls_and_failures`) |

Status counts and health describe the published release, not this computer's
own model set. Own saves still advance `catalog_version` and, on price or
price-link changes, `rates_version`.

**While `history_loading` is true**, these calls answer `unavailable` with the message
`Model Catalog is still loading its price history; try again shortly` (after four failed
attempts in a row, a message that names `ck models status` for the reason): any call with
`at_ms`, `catalog.history`, `quality.grades` and `quality.marks` with a `model`, every
write including its preview, and a `catalog.get` that names a model or provider the
current catalog doesn't have. `recent_polls` has no `observation_id`, because the
history brings other ids. Other current replies are complete, with these
differences: `include_retired` shows no withdrawn models; a withdrawn rate is left out
instead of `unpriced`, and any other withdrawn fact instead of `null`; `plan.prices` leaves out withdrawn plans; aliases and inherited
rates are left out; and the `recorded_at_ms` and `reason` of grades and marks are the
snapshot's. When the history arrives, `catalog_version` and `rates_version` both rise,
one `catalog_changed` event is sent, and the trust `id` stays.

`store.release` with its hashes, `curation_skipped`, `catalog_version` and every
count come from one read snapshot, so one reply describes one release
(`serving_regression_tests::status_describes_one_release_when_the_next_commits_meanwhile`).
`rates_version`, `store.last_error` and the bus fields are this process's own
state and can be from a moment before or after it.

`store.url` is the signed catalog store base URL (always
`https://models.cortexkit.io/` in the daemon; a custom URL in tests). The
`source` field still
names the data source, not how it was delivered. `store.release` is the latest
applied release number, or null before the first verified release. Its
`state_hash`, `curation_hash` and `applied_at_ms` are present once a release has
been applied. `applied_at_ms` is this consumer's application time in Unix
milliseconds. It stays when the same release is installed again; another version
under the same number gets its own. The release's publication time is not stored and
is not reported. `last_error`, when present, is the same store poll error text health
reports. A successful store poll clears it. A module serving the complete
catalog and history normally checks the signed head about every ten minutes;
failed checks and pending catalog work are checked again every minute. Health also reports
`store_applied_release`, null until the release is known and
restored from the local store on startup.

On a fresh install, while the first signed catalog is downloaded and verified
(which can take a minute or more), catalog reads and writes return the retryable
`unavailable` code. There is no unsigned fallback. Once the store opens, `catalog.status`
replies with a null `store.release` and zero model and era counts until the first
release applies. Health remains available while starting up.

An older reader can apply a verified release without applying a curation row
it cannot interpret. Unknown documents are ignored; an unreadable envelope of
a document the reader knows still prevents application. Skips do not change
health status. A release replacing the curation replaces the report, clearing
it if no entries were skipped. Releases that leave curation unchanged keep the
report. The `curation_skipped_count` health metric is the same count reported by
`catalog.status`, or zero when there is no skip report.

Each entry in `recent_polls` carries `observed_at_ms`, `outcome`, and when set
`observation_id` (the one that the artifact tools take), `failure_class`, `detail`,
`duration_ms`, and `changes` (`eras`, `models_arrived`, `models_withdrawn`, `facts_changed`). `not_modified` and
`failed` rows, with failure classes `network`, `http_status`, `parse`,
`implausible` and `transient`, come from observations imported with the signed
history base. Release-derived rows have `outcome` `changed` and no failure
class. `changes` is absent for a stored row with no eras
(`route::status_reports_what_each_poll_changed`,
`route::a_poll_that_wrote_nothing_reports_no_changes`). Optional fields absent
from an older module's response still decode
(`deps::a_status_response_without_the_newest_fields_still_parses`).

`rates_version` takes the newly issued `catalog_version` (`max(now_ms, current + 1)`)
at process start unless the same build can reuse a local checkpoint whose
catalog version matches the database before startup advances it. A different
or unstamped build, a restore, and a missing, unreadable, or stale checkpoint
all make readers refetch. `catalog_version` advances at every start regardless.
During operation, `rates_version` advances when a signed release writes or
withdraws an era for `rate.*`, `existence`,
`model.canonical_id`, `model.family`, `model.open_weights`, or
`capability.reasoning` (which decides whether `rate.reasoning` is served as a
billing rule). A signed release also advances it when it changes the published
curation hash or replaces releases in an upgrade replay. A batch leaves it at the version of the last
such release. The cursor is kept in memory per store handle, with a private
restart checkpoint outside the database. It never exceeds `catalog_version`.
A status reply read while a release commits can still
carry the value from before it; the next reply has the new one.
Local writes of grades, effort grades, workload, decommission, overrides,
corrections, and artifact marks or retractions do not advance it. Use
`catalog_version` when an older producer does not report
`rates_version` (decoded as zero).

The three bus fields also appear as process-scoped health metrics. They do not
report current connectivity; see [`module-surface.md`](module-surface.md) §6
for the `bus_unreachable` health reason. Older responses decode with null
versions/errors and a zero failure count.

### Catalog-change event

Fusiform publishes `catalog_changed`, version 1, through the bus client with no
per-reader subject suffix: every catalog reader receives the same wake. The client builds subject
`ck.{acct}.event.fusiform.catalog_changed.v1` using the daemon-issued account.
The body is exactly `{"catalog_version": <i64>}` and `Nats-Msg-Id` is the decimal
catalog version, so duplicate retries collapse. The event contains no catalog
facts: readers wake and re-read `catalog.status` or `catalog.get`.

One task publishes after startup and after committed version advances listed in
§3. With a signing-key list, `catalog_changed` waits while reads are refused until the
catalog is proven, so a woken reader is not refused. A
withdrawal and `catalog_trust` events do not wait. Multiple advances awaiting publication coalesce into the newest version read
from the store; the task never publishes an older or equal version after an
acknowledged one. Publication is outside every write transaction and never
delays a tool reply. Failures retry with capped exponential backoff (1–60 s),
and a 60 s store check catches an unsignalled advance. Readers must keep a slow
polling backstop: the bus is a latency optimisation, not a replacement for the
catalog read contract.

### Catalog trust file and read envelopes

Fusiform is the only writer of `fusiform/catalog-trust.json`, relative to the
CortexKit data directory (`fusiform_protocol::catalog_trust_path`). The directory
comes from `cortexkit_paths::cortexkit_data_dir()`: on Linux and macOS it is
`$XDG_DATA_HOME/cortexkit` when the override is absolute, otherwise
`$HOME/.local/share/cortexkit`. On Windows an absolute `XDG_DATA_HOME` also wins;
otherwise it uses `%LOCALAPPDATA%\cortexkit` (defaulting to
`%USERPROFILE%\AppData\Local\cortexkit`). Without an XDG override, an existing
roaming `%APPDATA%\cortexkit` wins when the local directory does not exist.
The file is owner-only and is atomically replaced and flushed. The
[backup descriptor](../crates/fusiform-module/data/engram-catalog.json) enrolls
only `store.db`, not the trust file or its internal record.

The object has `format: "cortexkit-catalog-trust/v1"`, `state` (`verified`,
`withdrawn`, or `first_release_pending`), `id` (32 lowercase hex digits),
`since_ms`, `key_list_seq` (the last accepted signing-key list's sequence, or
zero before any list is accepted), and `reason`. An unknown format or state must
not be treated as verified. `catalog.status` carries that same object under
`trust`, with a `proof_pending` boolean added. A retired signing key can remain
`verified` while waiting to check the snapshot named at its last authorized
release. A compromised key waiting on that proof is `withdrawn` with
`proof_pending: true`; recovery after the proof holds issues a new verified id.
A closed key with no authorized cutoff is withdrawn with no proof pending.
Changing only the proof flag does not change the id or the file. A newer key list
that changes nothing for the catalog updates `key_list_seq` in the file and keeps
the id and `since_ms`. Sequences belong to one root: a build with a new root starts
again at a lower number, judged from the list it carries, and the id stays if the
catalog still verifies. A status response without `trust` is from an older producer.

Keys of other purposes in the list never affect the catalog.

The key list has two sources: the model store at each poll, and the daemon's
`trust.keys_get`. The module verifies both itself and uses the higher sequence
under its root, never an older one than it has accepted. The daemon's list is
judged first, so a withdrawal stops reads even when the model store does not
answer. New releases still need the model store's list, which may be older than
the daemon's. If the two lists contradict each other, the one known first stays in
force, new releases wait, and health reports it. An error from the daemon only
means that it is no source at that moment. The module asks it for a refresh only
when a release has a signer that no known list names.

An applied release past the cutoff of its key, or another document than the
approved history holds, withdraws the catalog too. `proof_pending` is true until the
module has installed the approved history. It then reports `verified` with a new id,
without a person. This can move the applied release back to the cutoff. The same
withdrawal and new id follow when a signed history shows that another version of an
applied release was approved ([`backup-and-restore.md`](backup-and-restore.md) §5).

After such a withdrawal the replacement key continues from the cutoff with a higher
release number, so the number of the applied release can go from 1060 to 1052 and
then to 1061. Numbers between the two are never used again.

After any key is closed with a cutoff, planned or not, the store can name the cutoff
itself as its head, signed by the next key, until that key publishes a release. The
catalog is served normally meanwhile.

A withdrawal is written to the file before the key list that caused it is saved,
and the event follows both. A recovery is written only after the verified catalog
is saved. An interruption between two steps therefore leaves requests blocked, and
a retry completes the same withdrawal under the same id. Data tools return
`unavailable`, not `catalog_withdrawn`, while nobody can say yet whether the stored
rows are the proven ones, or when they are not. Neither changes the trust file.

`catalog.get` (each page included), `catalog.history`, `plan.prices`,
`quality.grades`, and `quality.marks` put `trust_id` in the reply envelope. Compare
it to the current file id for equality, not order. An ordinary release or poll
preserves the id; a trust transition issues a new one. On an upgrade from a
producer without trust ids, `verified` with `since_ms: 0` permits existing
id-less copies. A later transition ends that initial rollout period. A fresh
install with no catalog reports `first_release_pending`; it cannot serve catalog
data yet, but readers can still use their built-in tables. During `withdrawn`,
the data tools refuse with `catalog_withdrawn` and `detail` containing `trust`
and `causes`, with no proof field or retry time. `catalog.status` still answers. Readers must
not fall back to built-in tables during withdrawal.

After a restart with a signing-key list, data reads answer `unavailable` until the
stored rows match the record that this module keeps in the vault, which takes under a
second and needs no network. If they do not match, or there is no record, the module
installs the published catalog again, raises `catalog_version`, and reports changed rows
in health ([`backup-and-restore.md`](backup-and-restore.md) §5). The trust id stays,
because no trust was withdrawn. Without a record, nobody knows whether the copies of
other programs are good, so the installed catalog gets a new id.

A new computer is one exception: with a key list too it can be `verified` and serve the
current catalog before the history has proven it, while `history_loading` is set in
`catalog.status`. Dated reads, histories and writes then answer `unavailable`. The
complete installation keeps the id. If it contradicts what was served, or a newer key list
closes one of the signers, the catalog is `withdrawn` at once
([`backup-and-restore.md`](backup-and-restore.md) §5 has the conditions).

On the first start under a key list, a catalog from the fixed-key reader can also
keep serving while its history is checked. The public file stays `verified` with its
old id and `key_list_seq: 0`. `catalog.status` can show `proof_pending: true` even
though reads remain open, including the dated reads and histories the old reader
answered. After replay, the file names the list's sequence. The id stays if all old
answers agree; it changes without `withdrawn` if an answer had to be corrected. If
the signed history contradicts the release or a newer list closes a signer, the
file says `withdrawn` right away.

`catalog-trust.json` says the following while data reads answer `unavailable`:

| Reason | File |
| --- | --- |
| the rows do not match, the store sent an old copy, a new storage version, or the vault has not answered yet | unchanged |
| a new computer serves its first catalog, and a newer key list retires a signer before the history has proven it | unchanged |
| there is no record in the vault, and the key list names a compromised model key or one closed without a cutoff | `withdrawn` with `proof_pending: true`, until the published catalog is installed |
| a newer key list was used here and is missing now, a write was interrupted, or the file is `verified` under another id than the module's own state | deleted, and `catalog.status` answers `unavailable` |

With a key list, only a proof writes `verified`, or a new computer whose first catalog is
signed by active keys alone. A start leaves the file as it is, or
writes that the catalog is withdrawn, and `catalog.status` says the same as the file.
A withdrawn file wins over any older record. If the file is missing or names another
period, or the module's own state has another id than the vault record, `verified`
returns with a new id. When a build brings another root, the module first sets
`key_list_seq` in the file to 0, with the same id and state, because the old number
says nothing under the new root. With pinned keys only, the file is checked against
the durable record at a start, and a missing or mismatched file is repaired with a new
id. A withdrawn file ahead of a not-yet-withdrawn record wins there too, with its id
and reason. An undecodable or non-private record is repaired from a readable public
file. A write failure degrades health without suppressing a trust state the producer
could determine. If an I/O error prevents determining trust, status itself is
unavailable rather than omitting the trust object. A local check retries unfinished
file writes every minute with the same id without asking the online store.

Rust readers can call `fusiform_protocol::read_catalog_trust` to read the file.
It retries Windows sharing errors for about 100 ms and distinguishes `NotFound`,
`InvalidData` (invalid JSON, format, state, or id), and other I/O errors. If the
file is missing, ask `catalog.status`: a reply without `trust` means an older
producer. If status cannot answer, refuse because the check could not be made,
not because trust was withdrawn.

`CatalogTrust::permits(held_id)` returns `CatalogUse::Withdrawn` whenever the
state is withdrawn, even if the id matches. Data is `Current` only in `verified`
with a matching id, or in `verified` with no held id and `since_ms: 0`. In every
other case, `Refresh` means reread the catalog before using it. In
`first_release_pending` there is no catalog data to use, even if the id matches.
A program using only its built-in tables checks only whether the state is
`withdrawn`.

On a trust transition the producer advances `catalog_version` (not
`rates_version`) and publishes `ck.{acct}.event.fusiform.catalog_trust.v1` through
the same bus publisher. The body is exactly `{"state": "...", "id": "..."}`;
the id is also the message deduplication key. As with `catalog_changed`, this is
a wake to reread the authoritative file, not a replacement for checking it.
See [catalog trust samples](../test-vectors/catalog-trust-v1/README.md).

## 8. Writes

Every tool that writes previews by default, the `quality.*` ones (§5.9) included: `dry_run` defaults to `true`,
so an omitted flag cannot write (`deps::an_omitted_dry_run_previews_rather_than_writes`).

### 8.1 `catalog.correct`

Request: `provider_id`, `model_id`, `fields`, `affected_from_ms`,
`affected_until_ms`, `reason` (all required), optional `source`, optional
`dry_run`. `fields` are field ids as the served vocabulary spells them, for
example `{"field":"rate","class":"input"}`, `{"field":"limit","limit":"context"}`,
`{"field":"existence"}`.

A price is named in one way only. `rate` names the text and audio token prices, and
`mode_rate` the same prices in a mode
(`{"field":"mode_rate","class":"input","mode":"fast"}`). Every other upstream price is
named by its exact key, for example
`{"field":"rate_key","key":"rate.input_video.per_second"}`: image and video prices, the
cached audio price, prices per character or per second, and all prices above a context
tier. A `rate_key` that one of the other two can name, or that the upstream can't have, is
`refused`
(`correction_extent::a_rate_key_field_names_only_prices_without_an_older_field`,
`correct_route::a_media_price_is_corrected_by_its_key_alone`). Prices that fusiform
derives, such as inherited ones, have no record of their own to correct.

Response: `written`, `facts` (each `fact_key`, the `value` that stays in force,
`current_since_ms`), `affected_from_ms`, `affected_until_ms`, `reason`.

1. A correction names exactly one model; there is no wildcard
   (`correct_route::a_correction_cannot_name_all_models`).
2. A blank reason, a window that ends before it starts, an empty field list or
   an unrecognised field is
   `bad_request` (`correct_route::a_correction_without_a_reason_is_refused`,
   `correct_route::a_reversed_window_is_a_bad_request_with_and_without_commit`,
   `correct_route::an_empty_field_list_is_refused`,
   `correct_route::an_unrecognised_field_is_refused_rather_than_dropped`).
3. A correction the store's planner rejects (the cases in
   [`data-model.md`](data-model.md) §5, rule 5) is `refused`, with every reason
   joined in the message
   (`correct_route::a_window_containing_the_present_is_refused_with_instructions`).
4. The preview and the commit agree
   (`correct_route::the_dry_run_and_the_commit_agree`), and a committed
   correction makes reads inside the window withhold the fact
   (`correct_route::a_committed_correction_makes_the_window_refuse`).

The storage rules are in [`data-model.md`](data-model.md) §5.

### 8.2 `catalog.mark_artifact` and `catalog.retract_artifact`

Request: `observation_id`, `reason` (non-blank), optional `dry_run`.

- Mark response: `observation_id`, `committed`, `restating_eras` (eras of that
  poll that restate the claim already in force), `total_eras`,
  `observed_at_ms` (`route::marking_previews_before_it_writes`).
- Retract response: `observation_id`, `committed`, `had_live_mark`. Nothing is
  written when there is no live mark.
- An observation id the store does not hold is `no_coverage`
  (`route::marking_an_unknown_observation_is_not_a_bad_request`).

The storage rules are in [`data-model.md`](data-model.md) §6.

### 8.3 A saved write whose reply may not show the catalog

Reads can close after a write was saved and before its reply goes out, for example
because a newer key list withdrew the catalog. The write is then not `unavailable`, which
would invite its caller to repeat it. The reply says as usual that the write is saved
(`dry_run: false`, or `written: true` from `catalog.correct`) and adds
`catalog_withheld: true`, which is left out otherwise. Every other field that comes from
the catalog is empty then and proves nothing: `current` is null, `affected_count` is 0,
`affected_ids` and `facts` are empty, and `new.decommissioned` is false after a mark was
withdrawn. This holds for `catalog.correct`, `quality.grade`, `quality.withdraw`,
`quality.workload`, `quality.decommission` and `quality.restore`. The replies of the
artifact tools describe one poll and stay as they are. Previews answer `unavailable`.
Reads answer as they do otherwise: `catalog_withdrawn` after a withdrawal
(`serving_regression_tests::a_saved_write_says_so_when_the_catalog_closes_before_the_reply`).

## 9. `plan.prices`

Curated subscription list prices, served as a tool and, for phones, as a
[management operation](#the-management-operation-for-phones) with the same reply
inside `result`. Reads accept `at_ms`. `boundary_at_ms` is the
start of the current price claim, not
the publication time of a metadata-only revision. A dated read uses
only metadata revisions in force at the requested instant. See
[`plan-prices.md`](plan-prices.md) for the complete row contract.

Starting with `fusiform-protocol` 0.94, a row may include `provider_name` and
`name`. `provider_name` is the catalog's `provider.name` label at the read
instant; it is omitted if the catalog has no label. `name` is the plan label
curated for the selected era. An older era can have a different name or no name.
Name-only changes take effect at publication.
When a label is absent, use `provider_id` or `tier` respectively for display.
Neither label is part of the row key.

Each priced row may carry plan-wide `service_tiers`, independent of `quota_value`:

- Absent means unknown (never curated), **not** that the plan has no tiers.
- `state: "established"` carries `tiers`, `source_ref`, `established_by`,
  `established_at_ms` and `review_by_ms`.
- Each tier has `tier` (`fast` or `ultrafast`, a closed vocabulary),
  `included_usage_rate` and optional `credit_rate`. Present rates are exact decimals
  `{units, exponent}`, meaning `units / 10^exponent` relative to Standard.
  For example, Fast consumes included usage at `{units: 25, exponent: 1}`
  (2.5x), and purchased credits after the allowance at `{units: 2, exponent: 0}`
  (2x). Absent `credit_rate` means the vendor states no purchased-credit rate,
  never zero. No floats are used. When the vendor's rate differs by model, the
  entry carries the highest rate among the plan's models, and a mode that only
  some of them get is not listed.
- `state: "not_established"` instead carries `refusal_reason` and `review_by_ms`.

Standard is implicit and never listed. Tier names match model rows'
`rate.<dim>.mode.<name>` suffixes. Plan entitlements come from the plan eras in
force at the requested instant and have independent review dates. Starting with
`fusiform-protocol` 0.90, `ServiceTierWire` and both known `ServiceTiersWire`
states ignore unknown members; the state and mode vocabularies remain closed.

The optional top-level `service_tier_models` array carries exceptions without
changing any plan row. Each entry has `provider_id`, the plan key `tier`,
`mode` (`fast` or `ultrafast`), nonempty `models` (provider-qualified catalog ids),
`included_usage_rate`, optional `credit_rate`, `source_ref`, a first-party
`quote`, `established_at_ms` and `review_by_ms`. For a named model the entry
both grants the mode and replaces the plan-wide rates; unnamed models keep
any plan-wide rates. Absence means unknown, never zero or unavailable. The
`provider_id` filter applies, and the list is omitted if no entries apply at
`resolved_at_ms`. Older readers that ignore unknown top-level members still
receive the unchanged `service_tiers` structure.

Each priced row may also carry `concurrency`, a simultaneous-request cap for
the subscription account, not a requests-per-time rate. **Absent means unknown,
never unlimited and never zero.** The object carries a positive integer `limit`,
`scope` (`account` for all models together, or `account_model` for each model
separately), optional `per_model` model-key-to-positive-integer overrides,
`source_ref`, a verbatim first-party `quote`, `established_at_ms` and `review_by_ms`.
`per_model` is valid only with `account_model`; omitted overrides use `limit`.
Like service tiers, concurrency is joined by `(provider_id, tier)` and omitted
for plan rows that no longer carry a price. Its independent review is due
after 60 days. Consumers choose their own settings
overrides; the catalog does not infer a cap from usage or rate limits.

The response may also carry a top-level `quota_pools` array. Each entry has
`provider_id`, the exact case-sensitive `pool_id` from the quota reader, `models`
(a nonempty list of provider-qualified catalog ids), `source_ref`, a first-party
`quote`, `established_at_ms` and `review_by_ms` (60 days after establishment).
`provider_id` filters the array when supplied. The field is omitted if there are
no matching entries. A missing entry means **membership is not established**,
not that its model list is empty. Reads use the signed `quota-pools` document in
force at `resolved_at_ms` (`store_document_era`), whether or not `at_ms` is set.

Starting with `fusiform-protocol` 0.100, every `plan.prices` reply also carries
`charge_basis`, an array sorted by `(provider_id, auth_method, established_at_ms)`.
A `provider_id` request filter still filters plan prices, not `charge_basis`;
existing refusals for providers without curated plan prices are unchanged. The
array is `[]` if nothing is established at the read instant. An unlisted pair is
unknown, not metered or subscription-included by default. Most `apikey` entries
follow from list prices instead of a hand-kept document; see below.

Each entry carries `provider_id`, `auth_method`, `basis`, `established_at_ms`,
optional `until_ms`, optional `review_by_ms`, and `source: {ref, quote, note?}`.
`ref` is the URL of the evidence, `quote` is verbatim text from it, and `note` can
explain the scope. Known methods are `apikey`, `chatgpt`, `oauth`, `antigravity`,
and `gateway`; known bases are `metered_api` (usage paid per use) and
`subscription_included` (usage covered by an included allowance). The publisher
accepts only known values, but the reply uses open strings: readers must accept
unknown methods and treat unknown bases as unknown, without rejecting the reply
or falling back to an older value for that pair.

The array carries the timeline through `resolved_at_ms`, not just the value in
force. A superseded entry has `until_ms` equal to the next start for the same
pair; that end is exclusive. No entry established after the read instant is
included, and an entry whose successor starts later than the read instant has
no `until_ms` in that reply. A dated read clips the **current published**
timeline at `at_ms`; a later correction can therefore change the answer for
a past instant. A store release that changes the document also advances
`catalog.status.rates_version`, which consumers can use to invalidate a cached
timeline.

**Entries that follow from list prices.** Every provider that sells by list price
gets an `apikey` entry with the basis `metered_api`, without anyone entering it.
It is computed on the read from the recorded upstream catalog
(`crates/fusiform-module/src/charge_basis/list_prices.rs`). A provider gets one if

1. at least one of its own present models has a `rate.*` with state `priced` and an
   amount above zero. An inherited rate, a curated model row and a fact override
   don't count;
2. the `charge-basis` document has no entry for the provider and `apikey`, whatever
   its date. A hand-kept entry always wins;
3. it has no row in `prices`, of any tier or date, refusals included. A key of such a
   provider can belong to a plan, so the pair stays unlisted;
4. it is not one of the listed providers where a flat plan or its allowance pays for
   the calls of the same key first. Those stay unlisted too. The list in the code
   gives a reason and a page for each.

The rule never yields `subscription_included`. The entry has the same form as any
other, with these values:

- `established_at_ms` is when the provider's first price above zero appeared, but not
  before 2026-12-23T00:00:00Z, when the rule began.
- `until_ms` is set once no present model has such a price any more. This entry ends
  without a successor: from then on the basis is unknown. If prices return, a new
  entry starts.
- `review_by_ms` is absent. The entry ends with the prices, so there is no page that
  someone has to read again.
- `source.quote` is models.dev's definition of its price field, and `source.ref` is
  where it says so. `source.note` links the provider's prices and says that a person
  can set another basis for their key.

Computers with the same signed history give the same dates. A correction made on one
computer doesn't change them. While `catalog.status` reports `history_loading`, the
entries come from the current list alone: `established_at_ms` can then be the
snapshot's date, and a provider whose only plans were withdrawn can have an entry.
Both correct themselves when the history arrives, and `rates_version` rises. A release
that changes a price or a model's presence raises `rates_version` as well.

**Bought credit or extra usage.** Starting with `fusiform-protocol` 0.114,
`plan.prices` can carry `credit_billing`, sorted by `(provider_id, auth_method,
established_at_ms)`. The array is omitted when empty, including for stores
without the signed document. A request's `provider_id` filters plan prices,
not this array; the existing provider refusals are unchanged.

Unlike `charge_basis`, every reply, including a dated reply, carries the whole
published timeline. Future starts are included, and `until_ms`, when present,
is the next start for the same pair, exclusive. Publishing a change raises
`catalog.status.rates_version`; a scheduled start does not. A reader that
reuses the reply until that version changes must already have the future
entries. Select the entry in force when the call was made, not when the reply
was fetched. No matching entry means unpriced, never free or at the list price
by default.

An entry carries `provider_id`, `auth_method`, `basis`, `established_at_ms`,
optional `until_ms` and `review_by_ms`, and `source: {ref, quote, note?}`. The
known basis `list_price` means the model's ordinary `rate.*` values in force
at the call instant, from `catalog.get` without `auth_method`. It can have
these optional rules:

| Member | Meaning |
| --- | --- |
| `billed_as` | Map of ordinary `rate.<class>` keys to replacements, before context or mode selection. A replaced cache write ignores its lifetime. |
| `above_context` | `base` uses the ordinary rate instead of long-prompt surcharges. Absent uses the context bands from the list price. |
| `unstated` | Rules the vendor didn't state. `above_context` means an amount that relies on the long-prompt rule is an estimate. |

After any replacement, select the context band, append `.mode.<level>` for a
nonstandard speed, then append `.ttl.<lifetime>` to a cache write that wasn't
replaced. Time windows still apply. If the matching price is missing, the call
is unpriced; don't fall back to a different speed or cache lifetime. Unknown
`basis` or `above_context` words make an entry unknown. An unknown `unstated`
word makes the amount an estimate. None of these rules says whether a call
actually consumed credit or what the account paid for that credit. See the
[worked examples](../test-vectors/credit-billing-v1/README.md).

In Rust, `CreditBillingWire::in_force` picks the entry and `rate_key` gives the key of
the price, so a reader doesn't write these steps again
(`crates/fusiform-protocol/src/credit_billing.rs`).

Starting with `fusiform-protocol` 0.102, `plan_charge_basis` carries the same
timeline for exact `(provider_id, tier)` keys, sorted by
`(provider_id, tier, established_at_ms)`. Entries have the same fields as the
sign-in timeline except that the open string `tier` replaces `auth_method`.
The list is always present (`[]` when nothing is established), including the
full timeline through `resolved_at_ms` on provider-filtered replies. The same
`until_ms`, dated-read and `rates_version` rules apply to plan claims.

Each row in `prices` may also carry `charge_basis`, an open string with the
same values as `basis` in the top-level array. This is the latest plan claim
for the exact `(provider_id, tier)` established at or before `resolved_at_ms`.
It is the value in force, not the plan's timeline. It is absent when no claim
has been established by that instant. This applies to both current and dated
reads, including provider-filtered replies.

To classify a call in the Spending Tracker, first use the local account row
for the computer making the call. If it does not supply a known basis, use
the login's exact `(provider_id, tier)` entry in `plan_charge_basis` in force
at the call time. For late-arriving calls, use that timeline rather than the
value on the current price row. Next, try the `(provider_id, auth_method)`
entry in `charge_basis` in force at the same call time. If none supplies a
known basis, leave it unknown. Don't infer a basis from the plan's price or
use a plan name in place of its tier key.

## 10. Versioning

1. The wire types are the `fusiform-protocol` crate, whose version moves with
   any change that is not comments or blank lines. CI enforces this with
   `scripts/check-wire-crate-version.sh origin/master`.
2. The crate depends on `serde` and `serde_json` only
   (`deps::the_wire_crate_stays_free_of_the_modules_internals`).
3. Every response type round-trips through serde
   (`deps::every_response_type_round_trips`), and a response from before the
   billing-plane fields existed still decodes
   (`billing_planes::a_pre_plane_response_decodes_and_omits_the_new_fields_on_encode`).
4. Catalog facts are pulled; the catalog-change event in §7 only tells readers
   to re-read.

# Curated data

Most of what fusiform serves comes from models.dev, normalized and curated by
the cloud publisher and delivered to the module in signed releases from
`https://models.cortexkit.io`. A smaller set of facts is curated by hand in
files under `crates/fusiform-module/data/` and generally reviewed on a schedule.
The publisher includes those files in signed releases; changing a repository
file changes nothing served until a release carries it. At run time the module
reads curated facts from the store (the replayed releases and their era tables),
not from these files. Only two things come from files compiled into the binary:
the backup descriptor `engram-catalog.json`, which the module writes beside
`store.db` at start, and the `unit_policy` and `tier_vocabulary` texts served by
`plan-prices`. Routing lineage is an undated classification, not a dated price
or vendor claim. This document lists those files, what each may claim, and the
gates that keep them honest.

In the `Applied` column below, "at read time" means joined from the stored
signed document or era rows when a read is served.

| File | Holds | Applied |
| --- | --- | --- |
| `model-creators.json` | which provider published an open-weight family | at read time |
| `model-aliases.json` | route-specific ids and the published row each one is | at read time, current reads only |
| `speed-twins.json` | separately named servings of the same model, and exact API proxy cards for quota twins | dated mode rates use the twin's stored eras; the Fireworks rule starts at publication |
| `curated-models.json` | provider rows models.dev does not carry | from `curated_model_era`, written by signed releases, on both current and point-in-time reads (§4) |
| `canonical-links.json` | sourced lab identities missing from upstream provider rows | at read time, current reads only |
| store quality grades | operator-assigned ELO/EQ and per-kind task judgments for routing selection | at read time from `quality_grade_era`, on current and point-in-time reads (§11) |
| `model-lineage.json` | curated routing diversity and cost-fallback groups | from the signed document in `store_document_era`, computed per row at read time on current reads only (§12) |
| `wire-corrections.json` | sourced per-model endpoint corrections or withholding, and provider defaults | from the signed document at read time, current reads only (§9) |
| `wire-families.json` | verified package-and-shape request protocols | from the signed document at read time (§13) |
| `fact-overrides.json` | guarded sourced replacements or additions to upstream facts | unscoped claims from `fact_override_era` on current and point-in-time reads; plane-scoped claims from signed documents on current plane reads only (§10) |
| `billing-planes.json` | how a provider bills a login method | from the signed document at read time, current reads only |
| `cache-lifetimes.json` | first-party OpenAI, Anthropic and Moonshot prompt-cache lifetimes and exact write-price multipliers | stored `cache_lifetime_era` rules written by signed releases, on current and point-in-time reads |
| `temperature-ranges.json` | documented provider-level sampling temperature bounds | current reads of the provider's own rows only, never aliases or rows with `capability.temperature: false` |
| `input-audio-per-token.json` | providers with sourced per-token audio pricing, less excluded models, and optional documented audio tokens per second | at publisher ingest: lets an eligible upstream `cost.input_audio` with no conditional audio price be stored as `rate.input_audio`; at read time: from the signed document, joins `limit.audio_tokens_per_second` onto current rows serving that rate (§8) |
| `output-audio-per-token.json` | providers with separately sourced output-audio token units and optional included or excluded models | at publisher ingest: lets eligible unconditional `cost.output_audio` become `rate.output_audio`; conditional audio remains unpriced. The signed rate facts are served directly; the publisher reads the unit document. |
| `plan-prices.json` | subscription list prices, quota values and plan-wide and model-specific speed tiers | stored in `plan_price_era` by signed releases; model groups served at the top level of `plan.prices`; `unit_policy` and `tier_vocabulary` come from the compiled copy |
| `quota-pools.json` | sourced model membership of subscription quota windows | signed document history in `store_document_era`; `plan.prices` serves the document in force at the read instant |
| `charge-basis.json` | dated per-use or subscription-included claims keyed by provider and sign-in method | signed document history; `plan.prices` cuts the latest document's timeline at the read instant |
| `credit-billing.json` | dated rules for usage paid with bought credit or extra usage, keyed by provider and sign-in method | signed document history; `plan.prices` serves the latest document's whole timeline |
| `time-windows.json` | dated weekday price windows (peak hours), their exact multiplier and holiday exceptions, per provider or listed models | signed document history; `catalog.get` and `catalog.history` cut the latest document's timeline at the read instant and derive `rate.<role>.window.<name>` (§15) |
| `models-dev-seed.json` | a copy of the upstream catalog for tests and benchmarks | never read or served by the daemon |
| `curated-providers.json` | sourced provider identities models.dev does not list | test-side provider vector generation only; published and retained for completeness of the signed curation set, but never joined into served model rows |
| `engram-catalog.json` | the backup enrollment descriptor | compiled in and written beside `store.db` at start; read from disk by engram, not by fusiform |

Billing planes and plan prices have their own documents,
[`billing-planes.md`](billing-planes.md) and [`plan-prices.md`](plan-prices.md).

`cache-lifetimes.json` explicitly lists first-party OpenAI, Anthropic and Moonshot models,
their shortest-first lifetimes, quoted sources and a 60-day review deadline.
Write multipliers are exact numerator/denominator pairs relative to input;
retention-only OpenAI rows have no multipliers. At read time the table adds
`capability.cache_lifetimes` and `rate.cache_write[.above_context.<tokens>].ttl.<lifetime>`.
No TTL prices are served for a row unless its base and every context tier's own
published short write price exactly equals input times the shortest multiplier.
The lifetime list remains available when that guard fails. When the row prices
a service level itself, the rule also adds
`rate.cache_write[.above_context.<tokens>].mode.<level>.ttl.<lifetime>` if the
level and context band's own published short write price matches its own input
price times the shortest multiplier. Borrowed, zero and `billed_as` rates do
not establish a price. If a level is served by a separately named faster model,
that model supplies its own lifetime prices instead. The prices retain
the row's own write-rate provenance and never change stored facts or plain rates.
API-key planes carry these prices; Anthropic OAuth marks them as quota weights.
In curation's `finish::apply_billing_plane`, OpenAI ChatGPT strips TTL selectors
and the lifetime list before its cache-write-as-input rule. Quota-proxy planes
also omit API service-mode rates rather than imply those modes are available on
the subscription. Historical reads apply the stored rule in force at
their instant to the upstream prices in force at that same instant, including
for service-level lifetime prices. This can price calls from before the
version that added the combined keys. Rules are
dated from first serving, not source review: 2026-11-07T22:15:13Z for the initial
models and 2026-11-10T20:15:26Z for Claude Fable 5.2. A rule may instead name
an `effective_at_ms`, a date on which the vendor's documents show both prices in
force; it can't be later than `established_at_ms`. The rule then starts there,
also when a later release brings it. Moonshot's rule starts on 2026-12-22, the
day its pages were read: they give no earlier date. Earlier reads carry neither
lifetimes nor TTL prices. Signed releases record changed rules and tombstones
for removed rules, dated at publication (with `effective_at_ms` for a first
rule's earlier start); start never writes rules from a local file. Billing
planes remain current-only.

Moonshot's rule covers `kimi-k3`, `kimi-k3.1-pro`, `kimi-k3.1-pro-highspeed` and
`kimi-k3.2-flash`: 5 minutes at the input price and 1 hour at twice the input
price. Its K2 models publish no write price and have no rule. The Kimi plan
borrows these prices as quota weights without `capability.cache_lifetimes`,
because the plan's documents don't say that its endpoint lets a caller choose a
lifetime. A speed twin's lifetime prices are served on the twin's own row only,
never as a mode of its base row.

The optional `service_tiers` field on a plan-price cell curates plan-wide `fast`
and `ultrafast` entitlements and their exact included-usage and purchased-credit
rates relative to implicit Standard. Where the vendor's rate differs by model,
the entry carries the highest rate among the plan's models. Absent means
unknown, never "no tiers".
An established field carries quoted first-party `source_ref`, establisher,
establishment date and its own review date; `not_established` carries a refusal
reason and review date. Unknown tier names, floats and missing provenance are
counted rejects without losing the independently sourced price in the parser.
OpenAI Plus, Pro 100, Pro 200 and Pro 500 have 30-day service-tier reviews
because Pro 500 and the consumption rates are recent. Kimi Code Allegretto,
Allegro, Vivace, Pro, Max and Ultra include `fast` for K3.1 Pro Highspeed at 2×
included quota usage, reviewed after 60 days: Kimi's membership guide gives
HighSpeed to “Allegretto and above” and, for new plans, “Pro and above”.
Allegro's source also quotes the recorded legacy price row and the Help
Center's legacy names. The original live pricing page now shows only new plan names;
the recorded price row establishes Allegro above Allegretto. No Kimi
purchased-credit rate is stated, so `credit_rate` is omitted, never zero.
The vendor display label lives on `route.mode_labels`, not on the plan.
All other plans remain unknown.

The optional `model_service_tiers` array records model-specific exceptions on
a priced cell. Groups inherit `provider_id` and `tier` from that cell. Each has
`mode`, a nonempty list of provider-qualified `models`, exact positive
`included_usage_rate` and optional `credit_rate`, `source_ref`, a verbatim
first-party `quote`, `established_at_ms` and `review_by_ms`. Model ids must be
known to the plan provider's catalog, where a curated row on hold (§4) doesn't
count for a new plan document, and a model may occur only once per mode
on the same plan era. An invalid group rejects the document, rather than
silently falling back to the plan-wide rate. Older documents can omit the
array. The groups share the plan era's private service-tier JSON and are
flattened into top-level `service_tier_models` when served. Both forms of
speed tier have independent review dates.

The optional `concurrency` field on a plan-price cell records a sourced cap on
simultaneous requests. Absent means unknown, **never unlimited and never zero**.
It carries a positive integer `limit`, `scope` (`account` for all models together
or `account_model` for each model separately), optional `per_model` positive
integer overrides keyed by model, `source_ref`, a verbatim first-party `quote`,
`established_at_ms` and `review_by_ms`. Overrides are valid only with
`account_model`; other models use `limit`. Empty source or quote, nonpositive or
noninteger limits, unknown scopes, missing provenance and `per_model` with
`account` are counted rejects without losing the price. A release stores the cap
in the plan's `plan_price_era` row, so current and dated reads serve the cap that
was in force; tombstones carry none. A release that changes only the cap adds a
row at its publication and leaves the price's start date as it was. Review each
cap after 60 days; the review-date gate checks it
independently of the price. Usage allowances and requests-per-time limits do
not establish concurrency.

`quota-pools.json` has schema `quota-pools/v1` and an `entries` array, initially
empty. A claim names a `provider_id` and exact, case-sensitive `pool_id` and
lists the catalog ids in `models`. Lists must be nonempty and contain no
duplicates; each provider/pool pair may appear only once. Each model must be a
current upstream model or current (not retired) alias when the claim is checked
for publication. Each entry needs `source_ref`, a verbatim first-party `quote`,
`established_at_ms`, and `review_by_ms` exactly 60 days later. The loader reports
and drops refused entries; the store's draft validator refuses documents with
rejects. Withdrawal of a model or retirement of an alias does not invalidate
earlier signed curation. Membership changes open a new document era, not a
price era. See [Plan prices §5.3](plan-prices.md#53-quota-pools).

`charge-basis.json` uses schema `charge-basis/v1` and an `entries` array. Use the
exact catalog provider id, a known billing-plane sign-in method, and a first-party
quote that establishes how usage is billed. Leave an ambiguous pair absent; an
account-specific difference belongs in the consumer's local override. Keep prior
entries and append a new dated entry when the basis changes. The same pair cannot
have two entries with the same `established_at_ms`; `until_ms` is computed by the
serve route, not authored. Curated current values need review after 60 days.
A provider that sells by list price doesn't need an `apikey` entry: `plan.prices`
derives `metered_api` for it. An authored entry replaces the derived one for all
dates. A provider where a flat plan pays for the same key first belongs in the list in
`crates/fusiform-module/src/charge_basis/list_prices.rs`; the test
`bootstrap::seeded_providers_without_a_charge_basis_are_known_by_name` names every
priced provider that is left without a basis.

Its `plans` array makes the same claims for exact `(provider_id, tier)` keys of
`plan-prices.json`. A plan is `subscription_included` only if the vendor's page
says that use through the sign-in is included. Paid use that a person must first
buy or turn on is named in the claim's `note`. OpenCode Go and
Ollama plans have no claim, because calls beyond the included usage can be paid
from the account's balance. Enterprise and Edu plans have none, because their
billing depends on the contract.
See [Wire contract §9](wire-contract.md#9-planprices).

`credit-billing.json` uses schema `credit-billing/v1` and an `entries` array.
Use the exact catalog provider id, a known sign-in method and a first-party
quote. Keep previous entries and append a new dated entry when the rule
changes; two entries for a pair cannot start at the same instant, and
`until_ms` is computed at read time. A rule can start in the future; schedule
review 60 days after the source was read, not 60 days after it takes effect.
Only `list_price`, `above_context: "base"`, and `above_context` in `unstated`
are established vocabulary. A `billed_as` replacement names ordinary
`rate.<class>` token keys, not a mode or lifetime key; replacements cannot
point to themselves or another replacement. A reader keeps unknown words,
skips unreadable rows and omits the reply member if there are no entries. Stores
whose signed set has no document still work.

Plan API keys carry `subscription_included` only where the vendor's own page
states that calls with the plan key (or at the plan's endpoint) draw on the plan
and are not billed by use unless the person opts in. The `apikey` pairs recorded
as `subscription_included` for subscription plans are `alibaba-coding-plan`,
`alibaba-coding-plan-cn`, `alibaba-token-plan`, `alibaba-token-plan-cn`,
`cline-pass`, `kimi-code-plan-cn`, `kimi-code-plan-global`, `kimi-for-coding`,
`kuae-cloud-coding-plan`, `minimax-cn-coding-plan`, `minimax-coding-plan`,
`scnet-token-plan`, `stepfun-step-plan`, `stepfun-ai-step-plan`,
`tencent-coding-plan`, `tencent-token-plan`, `tencent-token-plan-intl`,
`volcengine-coding-plan`, `xiaomi-token-plan-ams`, `xiaomi-token-plan-cn`,
`xiaomi-token-plan-sgp`, `zai-coding-plan` and `zhipuai-coding-plan`. Prepaid
usage packs or credits that a vendor lets a plan draw from after its included
allowance (for example MiniMax Credits) are not metered account billing; their
entries note that behaviour. These stay unknown on purpose:
`umans-ai-coding-plan` bills a prepaid wallet per token (its flat monthly plans
were sunset), `github-copilot` enables additional usage beyond included AI credits
by default on Copilot Business and Enterprise, and `opencode-go` starts Go Teams
with `Use balance` on, so limits fall back to the workspace's pay-as-you-go
balance. A `gitlab` key can also pay per use from usage credits.

Hand-kept curated providers and search engines without an `apikey` entry are
compared against `curated-models.json` as well. They carry `metered_api` where
the vendor's own pricing page bills by use and no flat plan's included
allowance pays first: `fish-audio`, `inworld`, `moonshotai`, `netra`, `rime`,
`speechmatics` and `tinyfish`. Where those providers offer an optional subscription,
it at most converts its fee into dollar credits (or discounted credits) on an
ordinary pay-per-use balance, so metered billing is recorded even when a free
tier or promotional pass also exists: counting too much is the safe side for a
spending limit. A provider is left without an `apikey` entry when a flat plan
or its included allowance pays for calls of the same key before per-use
billing: `tavily` and `ideogram` among priced curated providers (kept in
`COVERAGE_EXCEPTIONS`), and `ollama-cloud`, `firecrawl` and `synthetic` (whose
curated search rows carry no per-use rate). `searxng` likewise has no `apikey`
entry: its curated search row states a zero price per request because it is
self-hosted free software, not because a plan covers metered calls, and a zero
price does not make a provider pay per use. `synthetic` also has a usage-based
price for non-plan requests, but its page on when subscription users are billed
beyond weekly credits requires signing in, so it stays unknown.

The seed and the enrollment descriptor are covered in
[`architecture.md`](architecture.md) and
[`backup-and-restore.md`](backup-and-restore.md). Unit tests named below are in
the source file of the same name under `crates/fusiform-module/src/`.

## 1. Rules every curated file follows

1. **Curated facts are never stored as observations.** Creators, aliases,
   curated rows, canonical links, quality scores, model lineage, fact overrides
   and billing planes are applied when a read is served from stored curation, so
   a point-in-time read never applies today's curation to upstream facts from
   an earlier instant (see [`data-model.md`](data-model.md) §8). Curated model rows,
   fact overrides and cache-lifetime rules differ on point-in-time reads: their
   histories are recorded in `curated_model_era`, `fact_override_era` and
   `cache_lifetime_era`, never as upstream eras, and a point-in-time read serves
   the curated claims and rules in force at its instant
   (§4, "Point-in-time reads", §10 and [`data-model.md`](data-model.md) §7d).
   Among stored model facts the exception is `input-audio-per-token.json`
   (§8), whose pricing evidence adds no value of its own: it supplies evidence
   for interpreting an upstream `cost.input_audio` during normalization, and an
   eligible upstream price is then stored as an observed rate like any other.
   The file's optional audio-token conversion is a current-read join, never stored.
2. **An upstream row wins while upstream publishes it.** When models.dev
   currently publishes the same identity, the observed row is served and the
   curated claim is not. A curated model row also returns when upstream
   withdraws the identity (§4).
3. **Every claim carries provenance**: a source reference, and for most files
   who established it, when, and when it must be reviewed.
4. **Malformed rows are counted, not fatal.** Each loader returns the rows it
   accepted and a reason for each row it rejected. A test asserts the shipped
   file has no rejects, so a curation mistake fails the build instead of
   taking down the unrelated catalog at runtime.
5. **Absence is not a gap to fill.** A family with no creator row inherits
   nothing; a provider with no plan price is refused as uncurated. Rows exist
   because someone sourced them.

## 2. Creators (`model-creators.json`)

Schema `model-creators/v1`. Each row in `creators` names a `family`, the
`creator_provider_id` that published those weights, a `basis` sentence, and the
date it was `recorded`. The file has a single file-level `review_by` date.

The table is used for one thing: when an open-weight row's provider publishes
no rate at all, the creator's published rates are served on that row, marked
`inherited_from` with basis `open_weights` (rules in
[`wire-contract.md`](wire-contract.md) §4.4). It is never used to fill in a
partial card or a closed-weight model.

Gates: the shipped table loads without rejects
(`creators.rs`: `the_shipped_table_loads_without_rejects`); a family listed
twice is reported (`a_duplicate_family_is_reported_rather_than_resolved`); and
every curated creator publishes a price in the family it claims
(`creator_table::every_curated_creator_publishes_a_price_in_the_family_it_claims`,
in the module crate's `--test it` target).

## 3. Aliases (`model-aliases.json`)

Schema `model-aliases/v1`. A row says that an id a route exposes is a specific
published row:

| Field | Meaning |
| --- | --- |
| `provider_id`, `model_id` | the alias id |
| `target.provider_id`, `target.model_id` | the published row it is |
| `basis` | why the id is that model, in a sentence |
| `source_ref` | the file and pinned revision of the routing code that was read |
| `established_at_ms`, `review_by_ms` | when it was read; when it must be read again |
| `reasoning_wire_ids`, `reasoning_default` | optional effort → backend model id map and default effort used when no tier is specified, read from the pinned plugin |
| `wire_family` | optional verified route protocol, from the alias's pinned plugin source, never its target's package |
| `limit_context` | optional route-specific `limit.context` replacement, with a positive token `value`, `source_ref`, and `quote` |

How to add a row: read the routing code at a pinned revision. Include the
alias only if every tier of the id resolves to the target's own backend model
id and the target exists in the embedded seed. Record the revision in
`source_ref` and a review date 60 days after `established_at_ms`. A
look-alike id that does not qualify belongs in the declared-exclusions list in
`src/aliases.rs` with its reason, not in the file.

Gates (`aliases.rs`):

- the shipped table loads without rejects
  (`the_shipped_table_loads_without_rejects`);
- every target exists in the embedded seed, and no alias id does
  (`every_alias_target_exists_in_the_embedded_seed`,
  `no_alias_id_exists_in_the_embedded_seed`);
- no declared exclusion appears in the table
  (`no_declared_exclusion_is_in_the_table`);
- an id listed twice, an alias whose target is its own id, or an alias whose
  target is another
  alias is rejected (`a_duplicate_alias_id_is_reported_rather_than_resolved`,
  `a_chained_alias_is_refused`);
- alias rows with unknown fields are rejected, including the former output
  limit field (`a_removed_alias_output_limit_is_rejected_and_counted`);
- a new document can't make one id both an alias and a curated model (§4) that
  isn't held, because a named read would serve the alias and a read of the
  provider the curated model. A signed release with both stays readable
  (`one_id_cannot_be_an_alias_and_a_curated_model_in_a_new_document`);
- no alias is past its review date (`no_alias_is_past_its_review_date`).

The live 3.8 Flash and Argon aliases carry tier maps for `low`, `medium` and
`high`, defaulting to `medium`. The source is each alias's own plugin pin
(Flash `df5124ab`, Argon `48919aa7`), not a consumer's routing table.
`reasoning_option_drift` checks every effort against the target's
`capability.reasoning_options`; `planted_tier_effort_drift_is_reported` calls
that same check with an unsupported effort. The loader rejects a missing or
unknown default and empty wire ids.

When an alias carries `reasoning_wire_ids`, its served
`capability.reasoning_options` effort values are restricted to the map's keys,
preserving the option type and the target's value order. A target can offer
more efforts than the route accepts; those extra efforts must not be offered
to a consumer of the alias. This is a current-read projection only: the target's
own reads and stored history remain unchanged. Other option types are preserved;
an effort-to-wire-id map makes no claim about budget or toggle controls.
The Gemini 4 Carbon target already lists exactly `low`, `medium` and `high`,
so its alias's reasoning options do not change.
The Sonnet 5.5 and Opus 5.5 aliases expose only `low`, `medium` and `high`,
defaulting to `low`, rather than the Anthropic targets' additional `xhigh` and
`max`. Both cite plugin revision `d17ca2e8`: each model's three native routes
share one `vertexModelId`, and the resolver selects `-low` for a bare id.

Aliases serve the target's `limit.output` after any sourced correction on the
target row. Antigravity Carbon, Hydrogen and Neon each serve 65,536. Carbon's
disclosure identifies the public target as the source of the correction to the
upstream value of 32,768. Hydrogen and Neon have no `limit.output` disclosure
because their targets already publish 65,536.

For Carbon, [Google's Gemini API guide](https://ai.google.dev/gemini-api/docs/whats-new-gemini-4-carbon#long-decode)
distinguishes the 65,536-token synchronous maximum for a streaming foreground
hop from the 32,768-token maximum for a non-streaming foreground hop. The
alias inherits the target fact; neither limit is an independent measurement of
the Antigravity route.

Antigravity Neon replaces the target's 1,048,576-token context window with
524,288 tokens, the 512K window in [Google's Antigravity documentation](https://antigravity.google/docs/models#gemini-4-neon).
The disclosure names the alias, not the public Gemini API row. The alias's
default effort remains `high`, which the Antigravity CLI (`agy`) and the plugin
send when no effort is chosen, even though the docs name `Medium` as the app
default.

Retiring an alias moves its identity to `retired`; never delete a served id.
An optional `successor` is a full `provider/model` identity, accompanied by
`successor_source_ref`. It must name a row fusiform currently serves
(`invalid_successors`, also exercised by a planted missing/unsourced successor).
The 3.6 and 3.7 Flash aliases formerly named Antigravity 3.8 Flash as their
successor. That route and Antigravity Gemini 4 Argon were removed on 2026-12-01:
their tiers disappeared from the Antigravity 1.5.9 server list at 10:01Z, and
both probes were refused at 10:05Z while Neon answered. No current successor
is established for these routes. The separate Google API rows are unchanged.
The image alias was retired when antigravity-auth 3.2.0 removed image-generation
models; the public Google API model is not affected. On current
`include_retired` reads the absent row carries `successor` when established;
a named read excluding the row carries it in the `retired` disclosure instead.
Point-in-time reads do not apply this list.

Serving rules are in [`wire-contract.md`](wire-contract.md) §5.5.

Every present Antigravity alias states `wire_family: "google.code_assist"`.
Retired aliases serve no protocol. This describes the request wire, not whether
a runner supports it.

## 4. Curated model rows (`curated-models.json`)

Schema `curated-models/v1`. A row supplies a provider row that models.dev's
provider catalog does not carry, for example a model a provider serves under a
versioned id while models.dev lists the model only under its creating lab,
not under that provider, or a model under a provider models.dev does not list
at all.

The file is the list of these rows, and each row's `source_ref` says why it is there.

| Field | Meaning |
| --- | --- |
| `provider_id`, `model_id` | the served identity |
| `auth_methods` | a non-empty allowlist of distinct login methods from `apikey`, `chatgpt`, `oauth`, `antigravity`, `gateway` |
| `facts` | fact key to value; keys must be in `SERVED_FACTS`, and a price for something other than tokens also in `UNIT_BILLED_RATE_KEYS` |
| `source_ref` | the evidence for the row: each page read, with the sentences it states quoted verbatim |
| `established_by` | optional; who read the sources. Not served |
| `established_at_ms`, `review_by_ms` | the review date must be exactly 60 days after establishment |

A price for something other than tokens, such as `rate.input_audio.per_second` or
`rate.request.per_request`, needs its exact key in `UNIT_BILLED_RATE_KEYS`. A key is
added there only after the consumer that prices spending recognises it. Such a rate needs
a positive `per` and an explicit `increment` and `minimum_quantity`; token keys refuse
`per`. What the source doesn't say about rounding or a minimum is `unknown`, not `none`.
The full rate, including its denominator, belongs to the row's stored claim in
`curated_model_era`; it never enters models.dev's upstream fact eras.

What a row states and what it leaves out:

- A price is the one that the source publishes for this model. Another model's rounding
  rule, an estimated equivalent or a free tier is not evidence for it.
- Only the price in force is served. A change that the vendor announced for later comes
  with the release after it.
- Where the price depends on a mode, the row has the price of the mode that a request gets
  when it names none, so that a cheaper mode is priced too high rather than too low.
- There is no rate where a subscription or credits include the use, or where the unit has
  no rate key.
- Free software that a person hosts, such as SearXNG, states a zero: `stated_zero` with
  `per` on a unit-billed key. Its row has no `wire.api`, because the address is the
  person's own.
- A documented cap in characters is not a token limit.
- A model's own audio conversion takes precedence over a provider-wide default.

Search engines are rows for an API key with `model.type: "search"`.

A curated row may declare a sourced HTTPS `wire.api` as exactly
`{value, from: "curated"}` and a verified `wire.family` token. These are the
row's own claims, disclosed through `curated`, not provider-default wire
corrections. Rows without declarations still carry no wire facts, and the
loader rejects unknown protocol tokens, non-curated endpoint origins and
`wire.npm`/`wire.shape` declarations. A recorded curated claim keeps its own
declarations on historical reads; current-read-only derivation describes the
upstream package rules, not these recorded facts.

The output-audio source gate is independent of the input gate: Google and
OpenAI pricing pages explicitly establish per-million-token output billing.
Other providers, excluded models and conditional audio prices remain
unattributed. Both source documents use the same 60-day review validation;
output tokenization is model-specific rather than a provider-wide conversion.

### Announced rows

A row with `model.status: "announced"` describes a model that its maker has
priced and introduced but not opened on its API. It carries the announced
prices and no `wire.*` fact, so there is no address to call it at. No read gives
it one: a provider's default address and a billing plane's protocol skip the row
(`billing_plane_tests::an_announced_model_never_gets_an_address_or_a_protocol`),
and a new document that states a `wire.*` fact on it is refused. Consumers
must treat it as a model that doesn't exist yet and may only read its prices.
This is for a model that a plan already includes, because usage of the plan is valued
at the maker's API prices ([`billing-planes.md`](billing-planes.md)). Like every curated
row, it gives way as soon as models.dev lists the model, and must then leave the file.

The row's `established_at_ms` is the day on the maker's announcement, and its
prices answer dated reads from that day, also when a later release brings the
row ("Point-in-time reads" below).

### Held rows

The file's top-level `held` array names rows fusiform keeps in `models` but
does not serve for now. Each entry has `provider_id` and `model_id` (which must
name a row in `models`), `held_since_ms`, and a `reason` saying why the row is
held and what lets it be served again. The held row's data stays in `models`
unchanged, so serving it again is the removal of one `held` entry, not a revert.

One reason to hold a row is a consumer that can't read it yet. A row leaves out what its
vendor doesn't state, and a consumer that needs such a fact on every present row would
refuse its whole refresh. The entry is removed once that consumer accepts the row.

On current reads (no `at_ms`, no `auth_method`) a held id is reported exactly
the way a retired alias is, through the same code path in `route.rs`:

- if the store knows the id because models.dev listed it once, the store's own
  row is served as for any other upstream row: absent on a retired-inclusive read, and in `retired` with the store's
  retirement instant on a named read. No second row is added;
- otherwise a retired-inclusive read (bulk, provider-filtered or paged) lists
  the id with the single fact `existence: absent`, and a named read lists it
  in `retired` with `held_since_ms` as `retired_at_ms`;
- a read without `include_retired` does not list it, and nothing discloses
  it in `curated`. A plane read never lists it, as for a retired alias.

`catalog.history` names no curated source for a held row. A provider whose
only rows are held stays a known provider: a
plain provider read answers with zero models, and a named read of a model it
never carried is still refused as an unknown model.

Why held and not deleted: a consumer that tracks identities across reads, and
asks for retired rows, reads an identity that disappears without a retired
row as a truncated catalog and refuses every refresh. Deleting alias rows did
exactly that on 2026-10-17. So an id fusiform has served is never deleted
from what it reports: a curated row is held, and an alias is moved to the
alias file's `retired` list.

The store keeps the signed `held` list in `store_document_era` under
`curated-holds`, because a held row's era ends like that of a deleted one. Builds
before that list didn't record it, so a computer that applied a hold with one of
them reports the id again from the first release it applies after the upgrade. Such a
build can also have ended a hold that a newer one had recorded. A row in force
therefore wins over the list
(`store_poll_reports_a_held_model_as_retired_until_the_hold_ends`).

Load rules: a held entry naming no row in `models`, an id held twice, and an
entry without a reason or a positive `held_since_ms` are rejects
(`planted_held_entry_naming_no_row_is_rejected`,
`planted_duplicate_or_malformed_held_entry_is_rejected`), and held entries
load (`held_entries_load_and_keep_their_rows`). These tests plant a copy of the file
that holds decision and extraction rows, so they test the mechanism whatever the
shipped file holds. The serving tests follow signed releases:
`store_poll_reports_a_held_model_as_retired_until_the_hold_ends` in
`store_poll/tests.rs` also removes the hold again, and
`first_start_reports_a_model_that_the_snapshot_holds` in
`store_poll/tests/first_start.rs` starts from a snapshot. A held id that the store
has as a withdrawn upstream row is covered in
`curated_withdrawn_tests::a_held_row_leaves_the_withdrawn_upstream_row_to_report_itself`.
The serving tests in `system_one_tests` and `curated_withdrawn_tests` that
cover these rows as served plant the shipped file with its `held` array
removed.

Load rules:

- a fact key outside `SERVED_FACTS` is rejected
  (`curated_models.rs`: `planted_unknown_fact_is_rejected`);
- a new document can't state a judgment, that is a `quality.*` or `workload.*`
  fact. Those have their own drafts (§11), and `quality.restore` couldn't take
  back a mark that a curated row states. A signed document with one stays
  readable (`a_new_curated_row_cannot_state_a_judgment`);
- only a row whose `auth_methods` is exactly `["apikey"]` may carry `rate.*`
  facts, because a row a subscription login can read must not claim an API
  list price (`planted_subscription_price_is_rejected`);
- a curated rate is served exactly as written, so it must already be in the
  served shape: a `priced` amount with `unit_provenance` `stated` (the source
  printed the currency), or a `stated_zero`. On the unit-billed keys from
  `UNIT_BILLED_RATE_KEYS` a zero must name its quantity in `per`, as a price
  there does (`a_unit_billed_zero_must_name_its_quantity`); elsewhere it must be
  bare. A borrowed, unpriced or policy-assumed rate is rejected
  (`planted_rate_outside_the_served_shape_is_rejected`);
- `model.kind` must be a value in `MODEL_KINDS` (`decision` or `extraction`);
  anything else is rejected
  (`planted_model_kind_outside_the_vocabulary_is_rejected`);
- duplicates and malformed rows are rejects
  (`duplicate_and_malformed_rows_are_counted_as_rejects`).

`model.kind` says what work the model does: `decision` (a typed choice among
options the request defines) or `extraction` (typed values read, computed or
estimated from the input). Neither writes replies. A curated row states it. A
models.dev row serves it only where upstream's `model.type` is `decision` or
`extraction`: the value is that label, derived on each read and not stored.
Absent means "not stated", never `chat`. A consumer must refuse chat work on a
row whose `model.kind` is present and is not `chat`
([`wire-contract.md`](wire-contract.md) §4.6).

A value the source does not state exactly is left out rather than rounded, for example a
context that the vendor gives as "64k". Where sources conflict, the fact is left out.
`model.name` is the vendor's exact human display label as in its prose, not a prettified
model id, with its page cited in `source_ref`. The provider's name comes from the stored
upstream claims; a row under a provider that models.dev doesn't list sources its own
`provider.name`. Release dates and other provenance remain in `source_ref` rather than
being invented as new fact keys.

Serving rules, tested in `crates/fusiform-module/src/route.rs`
(`curated_tests::…`):

1. A plain read (no `auth_method`) and a read with a listed method serve the
   row and disclose it in `curated`
   (`plain_and_oauth_reads_serve_published_curated_facts`,
   `every_served_curated_row_discloses_its_allowlist_and_source`).
2. A read with an unlisted method never serves it
   (`unlisted_login_method_never_serves_a_curated_row`).
3. Upstream wins only while models.dev currently publishes the identity: when
   the store's current row for it says `existence: present`, that row is
   served and the curated row and its disclosure are not
   (`a_present_upstream_row_supersedes_curated_facts_and_a_withdrawn_one_gives_way`).
   A row models.dev listed and later withdrew does not suppress the curated
   row. On current reads (bulk, provider-filtered, paged, plane and named,
   with or without `include_retired`) the curated row replaces the withdrawn
   upstream row whole: its facts are the stored curated claim's (from
   `curated_model_era`), none of the stored row's facts or disclosures are
   mixed in, a named read does not list the id
   in `retired`, and a retired-inclusive read shows the one curated row. If
   models.dev lists the identity again, the upstream row is served again with
   no edit to the file. A point-in-time read asks the same rule at its own
   instant: where the store's history says upstream had the model present
   then, its upstream row is served, and otherwise the curated claim in force
   then, if any ("Point-in-time reads" below). `catalog.history` serves the stored eras for any fact the upstream row
   recorded; a fact with no eras that the curated row carries, such as
   `model.kind`, names the curated source. One predicate in `route.rs`
   (`curated_in_effect`) decides this for every route
   (`curated_withdrawn_tests::a_withdrawn_upstream_row_gives_way_to_the_curated_row`,
   `curated_withdrawn_tests::an_upstream_relisting_wins_over_the_curated_row_again`).
4. Provider and fact filters apply; a named read keeps the row and its
   disclosure even when the fact filter matches nothing, and a bulk read drops
   it (`curated_rows_respect_fact_and_provider_filters`).
5. Both current and point-in-time reads serve curated rows only from the
   store's recorded `curated_model_era` history, never from the compiled file:
   a store with no history recorded serves none
   (`point_in_time_reads_serve_no_unrecorded_curated_row` in `route/curated_tests.rs`).
   See "Point-in-time reads" below.
6. `catalog.history` returns no eras and a `curated` object naming the source;
   `catalog.status` counts are unaffected
   (`curated_history_names_the_source_without_storing_eras_or_changing_status`).
7. A provider with curated rows is a known provider on every read, even when
   models.dev does not list it. A named read of a model it does not carry is
   refused `no_coverage` as an unknown model, and a point-in-time provider read
   answers rather than refusing the provider
   (`system_one_tests::an_unknown_typesafe_model_is_refused_as_an_unknown_model`,
   `system_one_tests::point_in_time_reads_serve_no_unrecorded_system_one_row`).

### Point-in-time reads

A consumer pricing a call at the call's instant reads with `at_ms`, so a
curated row needs a history: the price in force when the call was made, not
today's. Signed releases record that history in the store's `curated_model_era`
table (rules and schema in [`data-model.md`](data-model.md) §7a), and both
current and point-in-time reads serve from it:

- first install imports the `curated_model_era` rows already recorded in the
  signed history base (`/v1/history/base.json`);
- each later release that changes curation compares the `curated-models`
  document with the previous release's and writes each added or changed unheld
  claim and each tombstone for a removed or newly held row at the release's
  publication instant (`published_at_ms`);
- a newly added row with `model.status: "announced"` whose `established_at_ms`
  precedes publication is also written at `established_at_ms`: plan usage
  before the release still needs the announced price, so that claim starts at
  `established_at_ms` and is repeated at publication;
- a row held in both releases, or removed in both, writes nothing.

A `catalog.get` with `at_ms` serves, for each curated row, the stored claim in
force at that instant (the newest boundary at or before it, newest `id`
breaking a tie), in the same shape as a current read: the row's facts, its
provider's upstream label in force then when the row states none, and a
`curated` disclosure from that stored claim's provenance. Upstream wins at that
instant, as on current reads. For a row with stored eras, a named read before
the row's first recorded claim, or after its tombstone, is refused
`no_coverage` with a message saying which and when a read would answer; a bulk
or provider read at such an instant does not list the row. Current reads serve
the stored claim in force now from `curated_model_era`, not the compiled file.
Plane reads (`auth_method`) refuse `at_ms` as before, and alias rows stay
current-only.

Tested by signed-release tests and fixture tests. Release dating, including the
announced-row exception and its withdrawal behaviour, is tested in
`curation/published.rs`
(`a_published_announced_row_answers_from_its_announcement`), and reads with no
recorded history in `route/curated_tests.rs`
(`point_in_time_reads_serve_no_unrecorded_curated_row`). The golden case
`catalog.get — a curated row at an instant` pins the served bytes.
`route/curated_history_tests.rs` also tests the whole-file boot-diff helper
`CatalogStore::append_curated_models`, which the fixture loader and tests call
at chosen boot instants (the daemon never calls it at start): a read after the
first era
(`a_read_after_the_first_era_serves_jevs_recorded_rates_and_disclosure`), the
refusal before it (`a_read_before_the_first_era_is_refused_with_the_reason`),
a changed price dated at the boot instant passed to the helper
(`a_changed_curated_price_opens_an_era_dated_at_the_boot_that_carries_it`), an
unchanged or re-dated file writing nothing in that helper
(`re_applying_an_unchanged_or_only_redated_file_writes_nothing`), removal and
holding as tombstones there
(`a_removed_row_is_tombstoned_and_a_read_after_it_is_refused`,
`a_row_held_from_its_first_boot_is_first_served_at_its_release`), and upstream
winning at the instant
(`a_historical_read_where_upstream_had_the_model_serves_the_upstream_row`).

The decision and extraction rows (the vendors call them "System One"
models: they return typed decisions or values, never replies) are covered on
bulk, named, provider-filtered, paged and `apikey` plane reads, with
fact-prefix filters and the decoded rate states, by `route.rs`'s
`system_one_tests`, against the shipped file with nothing held.

The consuming router must refuse a credential whose login method is not in
`auth_methods`. Upstream and alias rows can instead carry a `login_methods`
disclosure (see below); absence from `curated` alone is not a login claim.

When models.dev starts publishing the same identity, the suite fails with
"upstream now publishes this row; remove the curated row"
(`upstream_now_publishes_this_row_remove_the_curated_row`), checked against the
embedded seed for every row. A seed planted with each shipped identity in turn
trips it (`planted_upstream_row_triggers_the_removal_fence`).

### Upstream and alias login allowlists (`login-methods.json`)

`crates/fusiform-module/data/login-methods.json` names existing upstream rows or
current aliases, not replacement model facts. Each `models` entry has
`provider_id`, `model_id`, `auth_methods`, `source_ref`, a source excerpt in
`quote`, `established_at_ms` and `review_by_ms`. The file records the access
date. Methods are a nonempty,
distinct subset of the billing planes' closed vocabulary. The loader counts
rejects for malformed rows, duplicates, identities absent from both upstream and
the active alias table, and identities already owned by `curated-models.json`.
Each review deadline must be exactly 60 days after establishment; the
shipped-file review test fails after that deadline, and a planted overdue row
tests the gate itself.

On current reads, each applied entry is disclosed in the parallel
`login_methods` array with the same four fields as a `curated` member:
`model`, `auth_methods`, `source_ref`, `review_by_ms`. A plane read omits a row
whose allowlist excludes its method, exactly as it does for a curated row.
Fact-prefix filtering does not hide the disclosure for a served row; paging
keeps it beside the provider. Login evidence belongs to the named identity, so
an alias never inherits its target's allowlist. No model observations are stored
for these claims, and historical reads apply none of these restrictions or
disclosures.

OpenAI publishes no exhaustive allowlist: Codex's models endpoint returns the
live list per account. The file establishes only the documented availability
or retirement of the named models; unlisted OpenAI rows are not established
either way. Availability also depends on plan, client, workspace and rollout.
The `google/antigravity-*` aliases list only `antigravity`, as established by
the plugin routes. Plain `google/gemini-*` rows are unlisted. Fusiform serves
the evidence; how to handle an unlisted row is the reader's decision.

Tests in `login_methods` cover the shipped data, counted rejects, identity
checks and review gates. Integration tests in `tests/it/login_methods.rs` cover
alias disclosure, refused API-key alias reads, allowed and refused ChatGPT plane
reads, unlisted rows, fact filters, paging, historical reads and an unchanged
catalog version. The golden fixture pins both upstream and alias disclosures,
unlisted rows, and allowed and refused plane responses.

## 5. Canonical links (`canonical-links.json`)

Each row in `links` names an existing `provider_id` / `model_id` and a
`canonical_id` in `<lab>/<id>` form. This is the models.dev lab identity, not
another provider's route id. The file fills only a null or absent
`model.canonical_id`; any non-null upstream value wins, including a different
identity. No fact is written to the store, and `at_ms` reads never apply links.

The shipped list is empty after the 2026-10-28 seed refresh. Upstream now
publishes canonical identities for `ollama-cloud/deepseek-v4-pro`,
`ollama-cloud/kimi-k2.6` and `ollama-cloud/minimax-m2.7`, so their links are no
longer needed. The seed no longer contains `ollama-cloud/deepseek-v4-flash`,
`ollama-cloud/glm-5.1`, `ollama-cloud/kimi-k2.5` or
`ollama-cloud/minimax-m2.5`, so their links were removed too. The mechanism and
its fixture-based tests remain available for future sourced claims.

Two sources establish the claim: `source_ref` is the provider's library URL,
and `quote` is its sentence identifying the exact model and variant.
`lab_source_ref` points to `https://models.dev/models.json`; `lab_quote` quotes
that entry's `id` and `name` fields, with the lab encoded in `id`. Do not derive
either identity from a route's spelling. A different size or unverified variant
must stay unlinked. `established_by` is `fusiform`, `established_at_ms` records
verification, and `review_by_ms` must be exactly 60 days later.

The response's `canonical_links` list names each applied value and both sources
(see [`wire-contract.md`](wire-contract.md) §5.7). It appears only when the
identity survives the fact-prefix filter, on named, bulk and paged reads.

Gates in `canonical_links.rs` check rejects, review dates, existence of the
linked route in the embedded seed, and absence of an upstream
`canonical_model_id`. When upstream fills the id, the failure names the link
to remove. Each scan has a planted-violation test. Route tests in
`route/canonical_link_tests.rs` cover null and absent facts, upstream wins,
historical reads, filters, disclosure and unchanged stored facts/era counts.

## Provider vectors

[`test-vectors/providers-v1.json`](../test-vectors/providers-v1.json) is the
credential vault's reviewed provider-id contract for login rows. The vault pins
the file by repository commit SHA and SHA-256; it does not call a live catalog.
Provider changes reach it only when a reviewed vault commit updates that pin.

The test-side generator reads the embedded `models-dev-seed.json` using the
existing raw models.dev types, then adds `curated-providers.json` for vendors
models.dev does not list. The hand-kept table covers model providers and web
search services so consumers can read both from one provider list. Each row has
`id`, `name`, `doc`, the first-party page actually read in `source_ref`, and
`established_at_ms` / `review_by_ms` exactly 60 days apart. A real-clock test fails
after review expires and asks for re-verification or removal. A separate test
rejects any hand-kept id already in the seed: the upstream entry wins, so remove
the hand-kept row rather than overriding it.

Curated rows may also have `kind`, whose closed set of values is currently
`["web_search"]`. `kind: "web_search"` identifies a web search service; absent
`kind` means a model provider. An unknown kind is a counted loader reject, and
the vector's byte-comparison test fails if the loader reports any rejects instead
of silently dropping a provider.
Search services do not infer or add model rows or output modalities.

The generated file has stable key order, providers sorted by `id`, pretty JSON
and a trailing newline. There is no generation timestamp.

| Field | Meaning |
| --- | --- |
| `format` | `providers-v1` |
| `snapshot_fetched_at` | the seed metadata's `fetched_at` UTC string, verbatim |
| `providers` | one entry per provider id, including providers with no model rows |
| `id`, `name`, `doc` | the provider id, published display name and documentation URL |
| `source` | `models.dev` or `hand_kept` |
| `kind` | `web_search` for curated web search services; omitted for model providers, including all seed providers |
| `env` | models.dev's provider environment-variable list verbatim, preserving order and duplicates; `[]` for hand-kept rows |
| `output_modalities` | for seed providers, the sorted, deduplicated union of their model `modalities.output` values, plus `embedding` if any model has `type: embedding`; for hand-kept model providers, the sorted, deduplicated union of `capability.output_modalities` from their served model rows; `[]` when none are recorded, and always `[]` for web search services |

The generator seeds a fresh store and pages the real `catalog.get` serving path
to collect hand-kept providers' output modalities, including curated models and
aliases. It does not guess capabilities from provider names or documentation.
A coverage fence requires every provider id in those served pages to appear in
the committed vector. The read includes retired rows so held curated models
and retired aliases cannot lose their provider identity; a row that serves only
`existence: absent` contributes no output modalities. New row-producing tables
therefore pass through the same fence without a separate list of data files.

`env: []` does not mean no credentials or no API key: hand-kept rows have no
credential-variable claim. `output_modalities: []` means no output modality is
recorded in these inputs, not that the provider has no capabilities. The vector
has no `brand` field: it makes no creator-versus-reseller grouping claim. It has
no API-key boolean: environment-variable names are not an authentication-method
classification. Absence of either field is unknown, not false. Review dates and
source evidence remain in the curated input, not in the generated contract.

Refresh the vector with the seed, **at least every 14 days**.
`scripts/refresh-seed.sh` prints the regeneration command alongside the served
golden fixture and lineage-audit commands. Run on the Linux runner:

```sh
UPDATE_GOLDEN=1 cargo test --locked -p fusiform-module --test it providers_vector::providers_match_the_committed_vector
```

For a remote runner call, set `return_paths: ["test-vectors/providers-v1.json"]`:
this copies the regenerated file from the build server back into the local
checkout; otherwise the rewrite stays remote. Review the diff before committing.
Without `UPDATE_GOLDEN`, that same test compares the
generated bytes with the committed file and fails with the regeneration command
if they differ.

## 6. The seed fixture (`models-dev-seed.json`)

A verbatim copy of `https://models.dev/experimental/v2.0/api.json`, with
`models-dev-seed.meta.json` recording the fetch instant, URL, SHA-256 and
counts. Tests and benchmarks use the fixture to exercise normalization and
curation against real upstream data. The daemon neither embeds nor serves it.
The snapshot and its metadata must agree
(`bootstrap::the_snapshot_and_its_metadata_agree`), and the suite fails when
the snapshot is older than 14 days (`seed.rs`: `the_embedded_seed_is_not_stale`).
Refresh it with `scripts/refresh-seed.sh`. The seed is models.dev's data under
its MIT license; see `THIRD-PARTY-NOTICES.md`.

After each seed refresh, regenerate the golden fixture and lineage parity audit
on the remote Linux runner (`runon: "linux,2c"`):

```sh
UPDATE_GOLDEN=1 cargo test --locked -p fusiform-module --test it golden_payload::
UPDATE_LINEAGE_AUDIT=1 cargo test --locked -p fusiform-module --lib lineage_seed_parity_with_dated_routing_globs_has_only_explicit_differences
```

Set `return_paths: ["crates/fusiform-module/fixtures/served-payloads.json"]`
on the golden runner call and
`return_paths: ["crates/fusiform-module/src/route/model_lineage_routing_differences.json"]`
on the lineage runner call. The runner must return these regenerated files to
the local worktree; otherwise their writes are not retained. Review both diffs
alongside the seed and metadata before committing.

The lineage audit updates coverage counts, removes allowed rows no longer in
the seed, and adds newly classified rows where the retired routing globs said
`other`. A new disagreement with a non-`other` routing lineage still fails in
update mode, naming every unreviewed row. Each needs a hand-written reason group
in `model_lineage_routing_differences.json`; update mode never invents a reason.
Rows still in the seed whose reviewed transition changes also need review.

## 7. When a review gate fires

Plan prices, quota values, service tiers, billing planes and rules, aliases, canonical links, wire corrections, fact overrides,
input-audio sources and curated model rows each carry a review date, and a test fails once any date has
passed. These are time-triggered: they fail on a day nobody changed anything,
and CI's scheduled run exists so they fire then. The plan-price, billing-plane
and seed gates' failure messages begin "NOT A BUILD FAILURE" and name what
to re-read.

To clear one:

1. Open the row's `source_ref` and read it again (and `lab_source_ref` for a canonical link).
2. If the claim changed, update it (or remove the row).
3. Whether or not it changed, record who looked (`established_by` where the
   file has it), when (`established_at_ms`), and a new `review_by_ms`: 60 days
   later for billing planes, aliases, canonical links, wire corrections, fact overrides, input-audio sources and curated model rows; the file's stated
   interval for plan prices, and 30 days for service-tier entitlements.
4. Commit the file. Confirming a claim unchanged is a real result; the diff is
   the provenance change alone.

To refresh the seed, follow §6, including regeneration and diff review, and
commit both seed files with any regenerated fixture and audit changes.

Extending a date without reading the source is possible, as with any gate; the
commit then records who made that decision.

## 8. Input audio per token (`input-audio-per-token.json`)

Schema `input-audio-per-token/v1`. models.dev publishes `cost.input_audio`
beside the token rates, in the same "$ per million" convention, but nothing in
the payload says whether a provider bills audio per token, per second or per
minute. So the normalizer leaves the key unattributed (`unknown_charge_basis`,
counted as `UnattributableChargeUnit`, no fact served) unless the provider is
listed, the model is not excluded, and the cost block has no audio price in a
context tier or the legacy `context_over_200k` block. Eligible values are
stored and served as
`rate.input_audio`, per million audio input tokens (rules in
[`wire-contract.md`](wire-contract.md) §4.1).

Each row in `providers`:

| Field | Meaning |
| --- | --- |
| `provider_id` | the models.dev provider |
| `source_ref` | the provider's OWN pricing page, as an `https` URL |
| `quote` | verbatim text from that page stating audio input is priced per million tokens; it must name the per-million-token unit |
| `established_at_ms`, `review_by_ms` | when the page was read; exactly 60 days later |
| `excluded_models` | models of this provider whose published `input_audio` the page does not support, each with `model_id` and `reason` |
| `included_models` | optional nonempty list of unique model ids; evidence admits exactly these models, never their siblings or future rows; cannot be set together with `excluded_models` |
| `audio_tokens_per_second` | optional object with a positive integer default `value`, an `https` `source_ref` and a verbatim `quote` from the provider's documentation stating the conversion; optional `model_overrides` are described below; covered by the provider row's review date |

Each entry in `audio_tokens_per_second.model_overrides` has a unique `model_id`
under that provider, a positive integer `value`, `basis: "measured"`, an `https`
`source_ref` identifying the provider's billed usage counts, and a non-empty
`quote` describing the measurement. Overrides replace only the named model's
conversion; all other models retain the provider default. The embedded-seed
fence requires each override's model to exist under that provider, not merely
under another provider with the same model id.

`declined` records providers whose page was read and did not establish the
unit (`provider_id`, `source_ref`, `quote`, `reason`). It changes nothing that
is served; it keeps the decision from being remade without its source. A
provider cannot be both listed and declined.

How to add a provider: read its own pricing page, not another provider's
(the bill belongs to whoever charges it). List it only if the page prices
audio input per million tokens and nowhere contradicts that. For each of its
models whose `input_audio` differs from its `input`, check that the page's
explicit audio row gives that number; exclude any model the page does not
support, with the reason.

The pricing evidence is applied by the publisher at ingest rather than by the
module at read time (§1, rule 1): it adds no price of its own and only decides
whether the upstream's number has a known unit. After a release publishes a new
or removed provider entry, releases carry the resulting `rate.input_audio`
additions or withdrawals, which the module replays into upstream eras.
Point-in-time reads replay what was stored then. The table is passed to
`fusiform_core::normalize_models_dev_with` as data, so the core crate does no
file IO.

OpenAI's `gpt-realtime-2.1` no longer appears in the upstream v1 catalog, so it
is served as a curated row rather than through ingest evidence. Its card carries
three distinct audio rates: $32 input, $0.40 cached input, and $64 output per
million tokens. Cached audio uses `rate.cached_input_audio`, not `rate.cache_read`
(which prices cached text). The curated card replaces the current cached-audio
override; dated reads still use the recorded override until its withdrawal.

For `openai/gpt-6.3-astra`, [OpenAI's audio understanding pricing](https://developers.openai.com/api/docs/pricing#audio-understanding)
establishes $8 input and $0.40 cached input per million billed audio tokens at
the Standard short-context rate. Both amounts also appear in the models.dev v2
snapshot fixture (`models-dev-seed.json`) used by tests.
A `rate.cached_input_audio` addition covers stores where ingest has not yet
recorded that key. The model also has a `limit.audio_tokens_per_second` addition
of 20 billed input tokens per second. It is not an OpenAI provider default:
the pricing section does not give a conversion for `gpt-realtime-2.1`.

The optional `audio_tokens_per_second` is applied only on current reads as
`limit.audio_tokens_per_second`, a JSON integer. It is joined onto a provider's
served rows only when their facts contain `rate.input_audio`, including aliases
borrowing that rate. An alias uses its target provider and model to choose an
override, so Google's `antigravity-gemini-4-hydrogen` receives the same 31 as
`gemini-4-hydrogen`. Today only Google's row supplies the conversion: its audio
documentation states "Tokens: 32 tokens per second of audio (1 minute = 1,920
tokens)", which remains the default. The measured override for
`gemini-3.8-flash` is 25: 62 billed requests on 2026-11-10 with 3.5–7 s audio
clips each reported exactly `ceil(25 × duration in seconds)` audio input tokens
in the Gemini API's `usageMetadata.promptTokensDetails`. The billed count is the
authority for the charged conversion even though Google's audio page states
32; its pricing page uses 25 per second for newer speech models.
The provider-derived conversion is never stored or replayed on `at_ms` reads.
An explicit conversion in a curated model row is preserved instead of replaced
by the provider default, and belongs to that row's dated history. Selecting only
`limit.audio_tokens_per_second` still evaluates the audio-rate gate internally;
the response contains only the facts the caller selected. An absent conversion
is not a default or a zero.

Gates (`input_audio.rs`): the shipped table loads without rejects
(`shipped_sources_load_without_rejects`); malformed rows, duplicates, bad
exclusions and bad declined rows are rejected
(`malformed_and_duplicate_rows_are_counted_as_rejects`,
`malformed_fields_are_rejected`,
`audio_tokens_per_second_is_optional_and_malformed_values_are_counted_rejects`,
`audio_token_overrides_are_optional_and_malformed_values_are_rejected`,
`malformed_exclusions_and_declined_rows_are_rejected`); every listed provider
and every exclusion matches rows in the embedded seed, as does each audio token
override under its provider
(`every_source_has_input_audio_rows_in_the_embedded_seed`,
`planted_provider_without_audio_rows_is_named`,
`planted_stale_exclusion_is_named`,
`audio_token_override_naming_unknown_model_fails_seed_fence`,
`planted_audio_token_override_without_seed_model_is_named`); and no row is past its review date
(`input_audio_sources_are_within_their_review_dates`,
`planted_overdue_source_requires_rereading_or_removal`).

## Attachment limits (`attachment-limits.json`)

The provider document supplies current-read integers: `limit.images_per_request`,
`limit.image_bytes`, `limit.image_long_edge_px`, `limit.document_pages`,
`limit.document_bytes`, `limit.document_bytes_per_request`, and
`limit.request_bytes`. It also supplies the
conditional family `limit.image_long_edge_px.above_images.<n>` and sorted lists:
`capability.image_formats`, `capability.document_formats`, and
`limit.images_per_request.counted_kinds`. Absent base facts mean unknown,
never unlimited; an absent conditional key means no stated condition. A
vendor's "no limit" statement produces no numeric fact. These facts are not
stored as model claims or replayed on `at_ms` reads.

`limit.documents_per_request` is reserved for a standalone document count and
is not registered or served. `limit.images_per_request.counted_kinds` describes
only what contributes to the accompanying image count. It does not say how
many units each object contributes: Meta counts PDF page-images, for example.

An optional nonempty `models` list narrows a limit to exact model IDs of that
provider; without it the entry covers every eligible row. Entries for the same
fact must have disjoint scopes. Unknown model IDs fail fixture loading and
draft validation. A published document remains readable after a model is
withdrawn; it can no longer join that row. Image facts require `image` in
`capability.input_modalities`; document facts require `pdf`. A byte cap for the
whole endpoint request does not require either modality. A `list` rule carries
sorted, unique strings: MIME types for formats or the `image`/`document` kinds
for a documented image-count rule.

Resellers get only evidence for their own endpoints, never their upstream
vendor's first-party value. AWS defers to the model provider for third-party
requirements, so the Claude-only request cap on Bedrock cites Anthropic's
Bedrock-specific guide. Other Bedrock facts and the Vertex AI groups cite
their serving provider. No attachment facts are projected onto aliases. Each
published entry has a `source_ref`, a verbatim `quote`, and a review interval
of exactly 60 days. Tests require every published entry to reach an eligible
model in the embedded seed, so dormant evidence cannot accumulate review obligations.

Byte limits describe raw files. Decimal MB means 1,000,000 bytes; MiB means
1,048,576. Anthropic's 10 MB base64-encoded image limit becomes 7,500,000 raw
bytes (10,000,000 × 3/4). Image dimensions serve the base bound without a
count condition, plus any stricter bound in
`limit.image_long_edge_px.above_images.<n>`. The condition applies when the
request contains **more than n image and document blocks across the whole
request, history included**. A reader unable to count must take the smaller
of the base and conditional values. The conservative count includes documents
even where only images count: Anthropic says “All `image` blocks in the
request count toward this threshold” and “On Claude Models on Google Cloud
(Google managed) and Amazon Bedrock, document blocks such as PDFs also count
toward this threshold.” DeepSeek says its lower edge applies “when a request
contains 15 or more images”. Anthropic serves base 8000 and
`above_images.20` = 3000; DeepSeek serves base 8192 and `above_images.14` = 4096
(15 or more means more than 14).

An `image_count` rule contains the base `value` and a nonempty `conditions`
array. Each condition has a positive `above_images` threshold, a smaller
positive `value`, and its own verbatim `quote` from the limit's `source_ref`.
The limit's top-level quote supports the base value. Duplicate thresholds,
missing quotes, and count conditions on facts other than image dimensions
are rejected. Thresholds are provider data, not enumerated wire vocabulary:
the registered family matches positive decimal suffixes without leading zeros.

Anthropic's image count depends on the row's `limit.context`: exactly 200,000
tokens gives 100 images, any other known context gives 600. Its PDF page cap
is 100 below 1,000,000 context tokens and 600 at or above that. Missing or null
context gives neither context-dependent fact. The Claude pages cap is across
the whole request and therefore also bounds each individual PDF. Whole-request
byte caps are separate from file limits. Recommended dimensions and
page-extraction truncation are deliberately omitted.

`limit.document_bytes` describes one file; `limit.document_bytes_per_request`
describes the sum of document input sizes in one request. OpenAI's [file inputs
guide](https://developers.openai.com/api/docs/guides/file-inputs#usage-considerations)
says: “The combined limit across all files in the request is 50 MB.” The catalog
serves 50,000,000 bytes for the named first-party PDF-input models on Responses
and Chat Completions, where supported. Chat Completions takes only PDFs as file
inputs. The guide does not say whether separate image inputs count against this
limit. The combined document budget is distinct from the vision guide's
512,000,000-byte whole-body limit.

## Temperature ranges (`temperature-ranges.json`)

models.dev's optional `temperature` boolean is stored and served as
`capability.temperature`. Absence means unknown, never false. A consumer omits
temperature for false without refusing the send; for true it clamps the caller's
value to the served `limit.temperature_min`..`limit.temperature_max`, or 0..1
when no bounds are served. An unknown acceptance flag uses the 0..1 clamp.

The `temperature-ranges/v1` file has provider-level `ranges` rows: `provider_id`,
`minimum` and `maximum` JSON numbers, `source_ref` with accessed date, a verbatim
`quote`, explanatory `notes`, `established_at_ms` and `review_by_ms` exactly 60
days later. Zero is a real minimum. OpenAI, Google, DeepSeek and xAI document
0..2; Anthropic documents 0.0..1.0. xAI's sampling cap above 1 is noted but does
not narrow the accepted request range. Malformed and duplicate rows are counted
as rejects; the review gate requires re-reading overdue sources.

Ranges are applied after fact replacements, before prefix filtering, only on
current reads of that provider's own rows. No range is served on an alias or
when the served capability is false. Aliases inherit a target's false acceptance
flag because omitting temperature is safe on any route; true and absent target
flags establish no acceptance on the alias API and produce no alias fact.

Google's GenerateContent reference and text-generation guide state that Gemini
3.6 Flash and newer ignore custom temperature. Five guarded replacements in
`fact-overrides.json` correct the seed's true claims: `gemini-3.6-flash`,
`gemini-3.7-flash`, `gemini-3.8-flash`, `gemini-4-argon`, `gemini-4-carbon`, all
under `google`. The three Flash versions are at least 3.6; the other two are
Gemini 4, explicitly covered by the guide. No other Google Gemini 3.6+ row is
in the embedded seed. The correction has dated history and stops when the
stored upstream boolean moves away from true.

## 9. Wire corrections (`wire-corrections.json`)

Each `corrections` row names `provider`, `model`, `field` (currently only
`wire.api`), and either a nonempty `value` with `withheld: false`, or no value
with `withheld: true`. `source_ref` is an object containing `repo`, `commit`
and `file`; `established_by` is `fusiform`, with `established_at_ms` and a
`review_by_ms` exactly 60 days later. The loader counts malformed rows and
duplicate identities as rejects, never silently resolving them by ordering;
at run time reads load the published document from `store_document_era`, and
fixture tests load the bundled file. `overdue_at` enforces review dates, with a
planted overdue row driving the same check as the shipped-data gate.

OpenCode Go serves the endpoint and SDK from each model's models.dev v2 API
entry, rather than the pi coding agent's route list. For example, Hy4 Flash uses
`https://opencode.ai/inference/go/openai/v1` for Chat Completions, and Qwen4 Max
uses `https://opencode.ai/inference/go/anthropic/v1` for Messages. Wire families
stay the same when `catalog.get` requests the OpenCode Go subscription's
API-key pricing (`auth_method: "apikey"`). The retired
`complete_providers` field is ignored when reading signed releases and rejected
in newly authored documents. A missing per-model correction no longer
withholds an endpoint; explicit per-model withholding is still supported.

The current-read overlay replaces only that field with `{value, from: curated}`
or removes it when withheld, and discloses each change in `wire_corrections`
([wire contract](wire-contract.md) §4.1). It does not touch `wire.npm`,
`wire.shape`, stored eras or historical `at_ms` reads, and never applies to
aliases. Only provider-level defaults and exact base replacements apply to
curated rows. Filters and paging keep
disclosures with their provider, including a withheld-only provider. Tests
drive named, bulk, filtered, and paged reads plus uncorrected history.
Provider-wide corrections may disclose a sourced `notes` explanation;
historical per-model curation notes are not served.

Provider defaults use `model: "*"`, a nonempty `quote` from the provider's
official documentation, and a non-withheld value. The source reference records
the documentation URL and access date rather than a repository revision.
Defaults without `replaces` only fill missing endpoints. With `replaces`, the
default only substitutes for that exact base. A model-specific correction or
withholding takes precedence for an upstream row.
Disclosures still name each affected model, preserving the existing protocol
and provider paging. The loader rejects defaults without a value or quote;
planted violations exercise that guard and the OpenCode Anthropic version-path
check against the normalized embedded seed's observed `wire.npm`.

## 10. Fact overrides (`fact-overrides.json`)

A row serves a sourced value for one upstream fact in place of the value
models.dev publishes, for the case where models.dev records a number that is
true for one way of calling a model and wrong for the way consumers call it.
It is not `catalog.correct`, which withholds a past window of recorded values;
an override changes what a current read serves and leaves the record alone.

Each row in `overrides` has `provider_id`, `model_id`, `fact_key`, `value`,
`replaces` (the exact upstream value it corrects, or `null` for an addition),
`reason`, `source_ref`, `quote` (the source sentences establishing the value),
optional `notes`, `established_by` (`fusiform`), `established_at_ms` and a
`review_by_ms` exactly 60 days later. `replaces` is required in both kinds, so
an addition is always written as one. Each fact key has its own rule:

| Fact key | Kind | `value` | `replaces` |
| --- | --- | --- | --- |
| `limit.context`, `limit.output` | replacement only | positive integer | a different positive integer |
| `limit.audio_tokens_per_second` | addition only | positive integer, sourced billed audio input tokens per second for the named model | `null` |
| `capability.server_side_fallback` | addition only | `true` or `false` | `null` |
| `capability.mid_conversation_system` | addition only | `true` or `false` | `null` |
| `capability.allowed_fallback_models` | addition only | array of distinct nonempty model ids, possibly empty | `null` |
| `route.refusal_fallback.bio`, `route.refusal_fallback.cyber` | addition only | one nonempty model id other than the row's own | `null` |
| `capability.effort_change_cache` | addition only | `true` or `false` | `null` |
| `capability.adaptive_thinking` | addition only | `true` or `false` | `null` |
| `capability.preserved_reasoning` | addition only | `true` or `false` | `null` |
| `capability.persistent_reasoning` | addition only | `true` | `null` |
| `capability.reasoning_default` | addition only | exactly `{"type": "effort", "value": <nonempty effort>}` | `null` |
| `capability.temperature` | replacement only | boolean | a different published boolean |
| `model.status` | replacement of the stored `null` only | `"deprecated"` | `null` |
| `rate.output` | replacement only | sourced per-million-token rate | exact stored upstream token-rate object, without serve-time currency provenance |
| `rate.input_image` | addition only | sourced per-million-image-token input rate, distinct from text input | `null` |
| `rate.output_image` | addition only | sourced per-million-image-token rate | `null` |
| `rate.cached_input_audio` | addition only | sourced per-million-cached-audio-token rate, distinct from cached text | `null` |
| `rate.standby.per_second` | addition only | sourced price for live-session seconds while inference is paused: exactly `state`, `units`, `exponent`, `currency`, a positive `per` in seconds and a stated `unit_provenance` | `null` |
| `rate.reasoning` | addition only | exactly `{"state": "billed_as", "key": "rate.output"}` | `null` |

No other fact may be overridden: other facts have their own curated mechanism
or serve-time derivation (other rates: inheritance and billing planes; `wire.*`: §9;
`model.canonical_id`: §5), and two mechanisms writing one fact would make the
served value depend on which ran last. Context and output limits cannot be
added: ingest stores these limits as `null` when unpublished, and an addition
must never undo a withholding. The audio input conversion is not one of those
stored limits.
`rate.reasoning` is also the only fact key allowed to set `model_id` to `"*"`:
a provider-wide row fills an absent `rate.reasoning` on every stored model of
that provider with `capability.reasoning: true`, leaving any published reasoning
rate (price, stated zero or unpriced) in place. Provider-wide `rate.reasoning`
rows currently cover `anthropic`, `fireworks-ai`, `google`, `meta`, `moonshotai`,
`openai` and `xai`.
`capability.server_side_fallback`, `capability.mid_conversation_system`,
`capability.allowed_fallback_models`, the `route.refusal_fallback.*` keys,
`capability.effort_change_cache`, `capability.adaptive_thinking`, `capability.preserved_reasoning`,
`capability.persistent_reasoning` and `capability.reasoning_default` can only
be added, because models.dev has no such fields. Ingest stores
`model.status` on every row, as `null` when
models.dev publishes none, so a `model.status` row replaces that stored `null`
(`replaces: null`), only with `"deprecated"`: it marks a model its vendor has
deprecated while models.dev still publishes no status for it, so consumers
that skip deprecated rows stop routing to it. A status models.dev publishes is
never replaced. Whether a row is an addition follows its fact key, not a null
`replaces`. The loader counts malformed rows and duplicate
`(provider_id, model_id, fact_key, auth_method)` identities as rejects; at run
time claims arrive in signed releases rather than from the embedded copy.

A replacement applies only while the stored
upstream value equals `replaces`. Once models.dev publishes anything else, the
row stops applying and the upstream value is served, so an override can never
hide a later upstream change. An addition applies
only while the stored upstream row has no such fact, neither served nor
withheld: once models.dev publishes the key with any value, `null` included,
upstream wins. A row may specify `auth_method` only for a billing plane declared
for its `provider_id`. Plane-scoped rows apply on current plane reads only and
never enter `fact_override_era`. The scoped row's guard is tested on the
upstream value before the unscoped row can apply. Both current and `at_ms`
reads apply unscoped claims from `fact_override_era` (the claim in force now,
or in force at `at_ms`) and evaluate the guard against upstream at that
instant; neither reads the compiled file. Signed releases write
`fact_override_era`: first install imports the base's rows, and later releases
append changed or added claims and removal tombstones at their publication
instant (`published_at_ms`), never backdating to `established_at_ms`. Before
the first era or after a tombstone, upstream is served without an override.
`CatalogStore::append_fact_overrides` (first era at `established_at_ms`, later
changes at a boot instant, provenance-only edits ignored) is a boot-diff helper
used only by the test fixture loader and tests. `catalog.history` still
serves upstream eras only, and every applied override is
disclosed in the response's `fact_overrides` list
([wire contract](wire-contract.md) §5.8). Alias entries are built from the
target's ordinary read, so an alias can serve an unscoped override, disclosed
under the alias id. `capability.server_side_fallback`,
`capability.mid_conversation_system`, `capability.allowed_fallback_models`,
the `route.refusal_fallback.*` keys, `capability.effort_change_cache`,
`capability.adaptive_thinking`, `capability.preserved_reasoning`, `capability.persistent_reasoning` and
`capability.reasoning_default` are not projected onto aliases, because they
describe what the serving provider's API accepts or applies and an alias route
reaches the model another way. Curated model rows (§4) are fusiform's own data
and are never overridden.

Gemini 3.1 Flash Image splits its published $60/M image-output price from
$3/M text/thinking output. The embedded seed now publishes the correct $3/M
`rate.output` itself, so the former text-rate replacement is retired.
`rate.output_image` remains an addition and yields if upstream records that
key. The split is served on the public Google API row; the retired Antigravity
alias serves no prices, and Vertex is not overridden. Stored
`fact_override_era` claims retain the former replacement for historical reads
while it was in force; its withdrawal in a signed release ended the claim at
that release's publication time.
The [Google pricing page](https://ai.google.dev/gemini-api/docs/pricing)
also quotes image output token counts (747 at 0.5K, 1120 at 1K,
1680 at 2K, 2520 at 4K). They are quoted in the override's source text as
supporting evidence only; fusiform serves no fact for them.

[Cohere Embed 5 Pro and Fast](https://cohere.com/blog/embed-5#snapshot) both
charge $0.40 per million image input tokens. The `rate.input_image` additions
serve that rate without changing the text price published under `rate.input`.

One replacement row serves `limit.output` 65,536 for `google/gemini-4-argon`.
models.dev changed it from 65,536 to 32,768 on 2026-10-13; 32,768 is Google's
cap for a non-streaming request, while a streaming request returns up to
65,536 ([model page](https://ai.google.dev/gemini-api/docs/models/gemini-4-argon),
[latest-model guide](https://ai.google.dev/gemini-api/docs/generate-content/latest-model)).
Before it retired, `google/antigravity-gemini-4-argon` served 65,536 through
the target, matching the route's own declaration in the Antigravity plugin's
[`model-registry.ts`](https://github.com/cortexkit/antigravity-auth/blob/48919aa7ae9378ea19af17e7d9da5b986395f00a/packages/core/src/model-registry.ts).

`capability.effort_change_cache` is `true` only where the vendor documents a
mid-conversation effort change that keeps the cached prompt prefix, since
`true` is the only value that lets a runner change effort without losing
the cached prefix:

| Rows | Value | Source |
| --- | --- | --- |
| `openai/gpt-6-sol`, `gpt-6-luna`, `gpt-6-astra`, `gpt-6.1-sol`, `gpt-6.1-terra`, `gpt-6.2-sol`, `gpt-6.2-astra` | `true` | OpenAI's [reasoning guide](https://developers.openai.com/api/docs/guides/reasoning): a `configuration_update` item "preserves the original prompt prefix for prompt caching" "on supported GPT-6 and later models" |
| `anthropic/claude-fable-5-1`, `claude-fable-5-2`, `claude-opus-5`, `claude-opus-5-5`, `claude-sonnet-5-5`, `claude-haiku-5-5` | `true` | Anthropic's [per-message effort page](https://platform.claude.com/docs/en/build-with-claude/effort-per-message) lists them; "A per-message change leaves everything before it unchanged, so the cached prefix still matches." Sonnet 5.5 needs adaptive thinking and Haiku 5.5 thinking enabled. |
| `anthropic/claude-fable-5` | `false` | The same page names it as lacking per-message effort. |
| `openai/gpt-5.6-sol` | `false` | Outside OpenAI's GPT-6-and-later scope; a request-level change was measured to lose the cache on 2026-11-23. |

Every other row has no fact, which a runner treats like `false`.

`capability.adaptive_thinking` records whether a model accepts
`thinking: {type: "adaptive"}` on Anthropic's Messages format. Anthropic's
[adaptive thinking page](https://platform.claude.com/docs/en/build-with-claude/adaptive-thinking)
lists the supported models; its [extended thinking page](https://platform.claude.com/docs/en/build-with-claude/extended-thinking)
distinguishes manual thinking on Claude 4.5 from adaptive thinking on newer
models. The catalog records `false` on older Anthropic rows and on specific
Azure and OpenCode rows without a canonical Anthropic row. It does not
copy the fact to other routes. A reader can follow `model.canonical_id`
when a gateway or reseller row has no value of its own; absence still means
unknown if the canonical row has no value or does not exist.

`capability.preserved_reasoning` is `true` where the serving provider
documents that the model binds reasoning sent back from earlier in the
conversation to everything before it: once `system`, the tools or an earlier
message changes, the reasoning after that change is dropped or the request
is refused. `false` means the same provider documents that it does not. A
model that merely keeps earlier-turn reasoning in context (Anthropic's "keep
all prior turns" models, OpenAI's `reasoning.context: all_turns`) is a
different property, which fusiform does not serve:

| Rows | Value | Source |
| --- | --- | --- |
| `anthropic/claude-fable-5-1`, `claude-fable-5-2`, `claude-opus-5-5`, `claude-sonnet-5-5`, `claude-haiku-5-5` | `true` | Anthropic's [thinking page](https://platform.claude.com/docs/en/build-with-claude/thinking): "The models with preserved thinking are Claude Fable 5.2, Claude Mythos 5.2, Claude Fable 5.1, Claude Mythos 5.1, Claude Opus 5.5, Claude Sonnet 5.5, and Claude Haiku 5.5", whose thinking blocks fail a prefix check once "your code changes `system`, `tools`, or an earlier message" |
| `anthropic/claude-fable-5`, `claude-opus-5`, `claude-opus-4-8`, `claude-opus-4-7`, `claude-opus-4-6`, `claude-sonnet-5`, `claude-sonnet-4-6`, `claude-haiku-4-5`, `claude-haiku-4-5-20251001` | `false` | Anthropic's [prefix-checks page](https://platform.claude.com/docs/en/build-with-claude/preserved-thinking/prefix-checks): "On the Claude API, other models, such as Claude Opus 5, don’t run it" |
| `openai/gpt-6.2-sol`, `gpt-6.2-astra` | `true` | OpenAI's [reasoning guide](https://developers.openai.com/api/docs/guides/reasoning): "Starting with 6.2, reasoning items with a `safety_identifier` change or a modified conversation history (the prefix) will also be removed." |
| `openai/gpt-6.1-sol`, `gpt-6.1-terra`, `gpt-6-sol`, `gpt-6-astra`, `gpt-6-luna`, `gpt-5.6`, `gpt-5.6-sol`, `gpt-5.6-terra`, `gpt-5.6-luna`, `gpt-5.5`, `gpt-5.4` | `false` | The same guide bounds that removal to "GPT-6.2 and later" |
| `amazon-bedrock` Claude Fable 5.2, Fable 5.1, Opus 5.5, Sonnet 5.5 and Haiku 5.5, including the inference profile IDs listed in their AWS model cards | `true` | AWS's [preserved thinking guide](https://docs.aws.amazon.com/bedrock/latest/userguide/claude-messages-thinking-block-binding.html): "each thinking block is tied to the model and the conversation that produced it." The cards document this feature and list the profile IDs under Programmatic Access. |

Reseller rows get a value only when the reseller's own documentation covers
the behavior on those rows. AWS says Claude Mythos 5.1 does not run the prefix
check, but Bedrock has no catalog row for it. OpenRouter documents
[replaying reasoning unchanged](https://openrouter.ai/docs/guides/best-practices/reasoning-tokens#preserving-reasoning),
not a prefix check; Google does not document the behavior for Claude on
Antigravity. Those reseller rows, aliases and other undocumented rows have no
fact, which a reader treats as unknown, never as `false`.

Fifteen addition rows serve `capability.allowed_fallback_models` on
`anthropic` rows: the models a classifier-refused request may be retried on,
in Anthropic's order. The source is Anthropic's Models API, which the
[refusals and fallback page](https://platform.claude.com/docs/en/build-with-claude/refusals-and-fallback)
names as where the list is published (`allowed_fallback_models` with the
`server-side-fallback-2026-07-01` beta header), read from a capture of
`GET /v1/models` on a Claude subscription login on 2026-11-23. Fable 5,
5.1, 5.2 and Opus 5.5 list `claude-opus-4-8` then `claude-opus-5`; Opus 5
lists `claude-opus-4-8`; Sonnet 5.5 lists `claude-sonnet-5`. Haiku 5.5,
Sonnet 5, Opus 4.8 and the 4.x models the capture names serve `[]`, which
is the vendor stating that no target is permitted. Undated ids the capture
does not name (such as `claude-opus-4-5`) carry no fact.

Anthropic publishes no table of retry targets per refusal category; its
API chooses one server-side and says the choice changes. Two routes are
announced in its launch articles, and only these are served:
`anthropic/claude-fable-5` `route.refusal_fallback.bio` = `claude-opus-5`
("biology-related requests that are blocked on Fable 5 will now route to
Opus 5", [Opus 5 launch](https://www.anthropic.com/news/claude-opus-5)),
and `anthropic/claude-opus-5` `route.refusal_fallback.cyber` =
`claude-opus-4-8` ("any flagged requests will fall back to Opus 4.8 by
default", same article). Neither is copied to Fable 5.1 or 5.2, which the
articles do not name.

Five addition rows serve `capability.server_side_fallback` on `anthropic`
rows, from Anthropic's
[refusals and fallback page](https://platform.claude.com/docs/en/build-with-claude/refusals-and-fallback).
`true` means the Claude API accepts `fallbacks: "default"` with the
`server-side-fallback-2026-07-01` beta header for the model; an absent fact
means not stated.

| Model | Value | Basis |
| --- | --- | --- |
| `claude-fable-5`, `claude-fable-5-1`, `claude-opus-5`, `claude-opus-5-5` | `true` | The page names six models with safety classifiers, states the fallback generally for the Claude API, and excludes only Haiku 5.5; `claude-fable-5` is also its default-mode request example. The anthropic-auth plugin's [model table](https://github.com/cortexkit/anthropic-auth/blob/a9b4c35b1ed5aef217d29e6dc699d60589b0c9e2/packages/core/src/model-capabilities.ts) marks exactly these four true. No sentence names each model individually. |
| `claude-haiku-5-5` | `false` | "Claude Haiku 5.5 has no server-side fallback: with `fallbacks: "default"`, a declined request stays declined, and a list of fallback models returns a 400 error." |

`claude-sonnet-5-5` has no row. The page lists it among the models with
classifiers and shows a Sonnet 5.5 request falling back only in the
explicit-list form, while the anthropic-auth table marks it false; with the
two sources disagreeing, nothing is served for it.

Nine addition rows serve `capability.mid_conversation_system` on `anthropic`
rows only. It means support for a **persistent** `role: "system"` message inside
`messages`, without a beta header, not the beta turn-scoped `clear_at` variant.
The [mid-conversation system messages page](https://platform.claude.com/docs/en/build-with-claude/mid-conversation-system-messages)
explicitly lists the supported models and excludes Sonnet 5; the
[Opus 5.5 migration guide](https://platform.claude.com/docs/en/models/opus-5-5/migration-guide)
states that Opus 4.7 rejects the message with a 400 error. Each row quotes its
relevant sentence, accessed 2026-10-31, with review due 2026-12-30 (60 days).

| Model | Value |
| --- | --- |
| `claude-fable-5-1`, `claude-fable-5`, `claude-opus-5-5`, `claude-opus-4-8`, `claude-opus-5`, `claude-sonnet-5-5`, `claude-haiku-5-5` | `true` |
| `claude-sonnet-5`, `claude-opus-4-7` | `false` |

All other Anthropic rows, resellers, Bedrock, Vertex and Code Assist aliases
have no curated value; absence means not stated, never `false`.
`claude-mythos-preview` stays absent after its documented end-of-life.
The source also covers `claude-mythos-5-1` and `claude-mythos-5`, but the seed
does not carry them. They have no addition rows until the catalog carries
those ids, preserving the seed-presence gate. If models.dev ever publishes
the fact key, its value wins at the instant being read. The
`capability.mid_conversation_system` addition has dated claim history.

Forty-four addition rows serve `capability.reasoning_default`: the reasoning
effort a vendor documents its own API applying when a request names none, as
`{"type": "effort", "value": <effort>}`, so a runner can send it explicitly
instead of omitting effort. models.dev publishes no default. Each row quotes
the vendor's sentence, accessed 2026-11-18, with review due 2027-01-17
(60 days). A row is served only on the vendor's first-party row, never on
other rows sharing its `model.canonical_id`, because a reseller or gateway may
apply a different default or map efforts differently; alias routes state their
own `route.reasoning_default`. A row applies only while that row's
`capability.reasoning_options` lists the effort in an entry of type `effort`,
and the seed gate refuses a row whose seed options do not list it.

| Provider | Model | Value |
| --- | --- | --- |
| `openai` | `gpt-6.1-terra`, `gpt-6-luna`, `gpt-6-sol`, `gpt-6.1-sol`, `gpt-5.6`, `gpt-5.6-sol`, `gpt-5.6-terra`, `gpt-5.6-luna`, `gpt-5.5`, `gpt-5.4-pro` | `medium` |
| `openai` | `gpt-5.5-pro` | `high` |
| `openai` | `gpt-5.4`, `gpt-5.4-mini`, `gpt-5.4-nano`, `gpt-5.2`, `gpt-5.1` | `none` |
| `anthropic` | `claude-opus-5-5`, `claude-haiku-5-5` | `medium` |
| `anthropic` | `claude-sonnet-5-5`, `claude-fable-5`, `claude-fable-5-1`, `claude-fable-5-2`, `claude-opus-5` | `high` |
| `google` | `gemini-4-carbon`, `gemini-4-argon`, `gemini-3.8-flash`, `gemini-3.6-flash` | `medium` |
| `google` | `gemini-4-hydrogen` | `high` |
| `google` | `gemini-3.5-flash-lite` | `minimal` |
| `xai` | `grok-4.7`, `grok-4.6`, `grok-4.5` | `high` |
| `xai` | `grok-4.3` | `low` |
| `moonshotai` | `kimi-k3`, `kimi-k3.1-pro` | `max` |
| `deepseek` | `deepseek-flash` (DeepSeek V4.1 Flash), `deepseek-v4-pro` | `high` |
| `meta` | `muse-spark-1.1`, `muse-spark-1.2`, `muse-spark-1.3`, `muse-spark-1.2-contributor`, `muse-spark-1.3-contributor` | `high` |
| `meta` | `muse-wonder-1.0`, `muse-ember-1.0` | `max` |

Absence means the vendor documents no default, never a guess from the
options. `openai/gpt-6.2-sol` and `openai/gpt-6.2-astra` have no row: OpenAI's
pages state only that the API rejects effort `none` for them. Anthropic
documents `high` for Claude Mythos 5, 5.1 and 5.2, which the seed does not
carry, so they have no row.

Gates in `fact_overrides.rs` check rejects, review dates
(`fact_overrides_are_within_their_review_dates`, with a planted overdue row in
`planted_overdue_override_fails_the_review_gate`), and that each row would
apply over the embedded seed as ingest stores it
(`overrides_replace_what_the_embedded_seed_publishes`): a seed refresh that
moves a replaced value, that starts publishing an added key, or that drops the
model names the row to re-source or remove
(`planted_upstream_move_reports_the_stale_override`,
`planted_upstream_publication_reports_the_stale_addition`). Route tests in
`tests/it/fact_overrides.rs` cover named, bulk, paged, filtered, plane, alias,
historical, upstream-moved and upstream-published reads.

## 11. Operator quality grades (store)

These grades are the operator's judgments, not upstream facts or benchmark
measurements. On chat rows, ELO describes general quality; EQ describes writing
and judgment. Task grades use `quality.grade.transcription`,
`quality.grade.speech`, `quality.grade.image`, `quality.grade.video`,
`quality.grade.search` and `quality.grade.decision`. They compare only within
the same task, with higher values better. A row can carry several task grades
alongside ELO/EQ. Sharing a grade key is not enough: each row receives only
the task grades whose eligibility rules it meets at the read instant.
The published speech grades measure only how natural English speech sounds,
from public listening arenas. They say nothing about speed or other languages.
They guide routing selection, not request bytes. Grades live in the store's
append-only `quality_grade_era` table and take effect immediately, without a
build or restart. A binary upgrade never overwrites an operator judgment.

Migration v8 imports the former grade file once. Its frozen snapshot is
`crates/fusiform-store/src/quality-v8.json`, reachable only from the migration:
all original decimal tokens and the file's grading time are retained, with
`graded_by: "operator"` and an import reason. Reopening a v8 store imports
nothing, including when a model has subsequently been withdrawn.

Each catalog grade belongs to the served `model.canonical_id`, shared across providers.
Only a row with no canonical id falls back to its own `provider/model` key
(which can contain slashes inside the model id). An alias gets a grade only
when its served canonical id matches; it does not borrow a target's own-key
grade. Canonical links are applied before the join. Billing-plane reads use
the same grades as plain reads. Read-pool queries select the newest row by
insertion id per (key, kind); a withdrawal hides only that kind's grade.
Point-in-time `at_ms` catalog reads resolve grades in force at the requested
instant. Grade history is available separately.

All scores must be finite positive JSON numbers. They travel as exact
`serde_json::Number` values with `arbitrary_precision` and are stored as decimal
TEXT, never SQLite REAL. The positivity/finite check does not rewrite the
number: fractional trailing zeros survive storage and serving. A withdrawal
stores null in every numeric column. Migration v10 preserves every v8 row while
adding `grade`; a CHECK requires either the chat pair or the non-chat grade on
an active era, and no numbers on a withdrawal. No task grades are seeded.
Migration v13 adds `kind` and requires one of the five task kinds for a task
grade, and null for ELO/EQ. A legacy non-null `grade` refuses migration with
its row count instead of inventing a kind; all old columns otherwise remain
unchanged. Migration v15 adds the `decision` kind to both published and local
override grades, preserving every existing row and id.

Local engines use `local:<provider>/<model>` instead of catalog keys. Both
parts must be nonempty, with no whitespace or control characters; extra slashes
inside the model part are allowed. Local keys need no catalog row and never
attach to one, even if its provider/model matches. Only task grades and their
kind-scoped withdrawals are allowed; ELO/EQ and decommission marks are refused.

Operator commands (preview by default; `--commit` appends one row):

```sh
ck models grade <model> --elo N --eq N [--effort E | --effort-grade E] --reason TEXT [--commit]
ck models grade <key> --kind K --grade N --reason TEXT [--commit]
ck models withdraw-grade <key> [--kind K] --reason TEXT [--commit]
ck models grades [--model <key> | --prefix <prefix>]
```

`quality.grade` validates that a catalog key reaches a current served row.
ELO/EQ requires at least one reached chat row (absent `model.type` means chat)
and is served and counted only there. `--effort` names the effort that they were
measured at, `--effort-grade` another one: a grade for the measured effort itself
is refused, because its score is ELO/EQ. A media kind
requires at least one reached row whose modality list contains audio input
(transcription), audio output (speech), image output (image), or video output
(video). The lists are `capability.input_modalities` and
`capability.output_modalities`, not the primary type. Search grades instead
require `model.type=search` on at least one reached row, without a modality
requirement. Decision grades require `model.kind=decision` on at least one
reached row. Local keys skip catalog lookup. A preview shows the current and
proposed grade and the affected row count plus up to ten row ids. Task grade
writes and withdrawals count only reached rows that meet the kind's rule.
`quality.withdraw` refuses `no_coverage` without a current grade.
Omitted `kind` on withdrawal targets ELO/EQ, while a supplied kind targets only
that task grade. `quality.grades` lists all current grades; with `prefix`,
it lists current grades whose key starts with that literal string (routing
uses `local:`). `prefix` and `model` are exclusive. With `model`, it returns that key's
full history newest first, including times, reasons and withdrawals, and beside
it the key's effort-specific grades and workload settings. A key with
no history refuses `no_coverage`. The CLI calls those tools, never the database.

Committed grades and withdrawals advance `catalog_version` atomically with the
append, using the same `max(now_ms, current + 1)` rule as poll writes. Previews
write nothing and do not advance it. This also invalidates cached page plans
and oversized-response refusals. Consumers polling `catalog.status` therefore
observe a live grade change without needing an upstream poll.

`fact_prefixes` filters `quality.elo`, `quality.eq` and `quality.grade.<kind>` normally,
including `quality.`. A response containing any quality fact carries one `quality_scores`
attribution object. Its `graded_at_ms` is the newest `recorded_at_ms` among the
grades actually served in that response, not the date of an unrelated grade.
Filtered or paged responses with no quality facts omit it.

Gates cover populated-v7 migration exactness and constraints, reopen/import
idempotence, atomic grade/version writes, read-pool isolation, preview/commit,
validation and withdrawal. `route/quality_score_tests.rs` covers canonical and
own-key joins, aliases, billing planes, filters, page cache invalidation and
current and dated catalog reads. Golden cases pin both the served facts and the
three operator tools. The former CSV importer and its CI test are removed;
there is no compiled-in serving loader.

## 12. Model lineage (`model-lineage.json`)

This file carries routing's grouping, applied to models.dev's own family and
canonical fields. It is classification policy rather than a published vendor
fact, so it requires neither first-party quotes nor review dates. Each map has
a short `purpose` note and an `entries` object from exact keys to one of the
closed lineage strings: `claude`, `gpt`, `gemini`, `grok`, `qwen`, `kimi`, `glm`,
`deepseek`, `minimax`, `mistral`, `llama`. Unknown rows have no `model.lineage`;
`other` is not an accepted value.

The maps apply in order:

1. `models`: exact `provider/model` overrides, including alias identities that
   cannot use the ordinary family path.
2. `families`: exact upstream `model.family` values. All 67 families belonging
   to the eleven lineages in the embedded seed are mapped; other families are
   deliberately unmapped. Related Mistral families are grouped together, Gemma
   is `gemini`, and Muse is `llama` under routing's existing policy.
3. `labs`: the lab prefix of the served `model.canonical_id`, only when no family
   is present. An unmapped family does not fall through.
4. `providers`: first-party provider ids present in the seed, only when both
   family and canonical id are absent. This does not include reseller provider
   prefixes or inspect model names.

Aliases use only their own exact entry or served canonical id: neither the
copied target family nor the target's exact-model override establishes the
alias's classification. A missing canonical identity is not replaced with the
target's provider/model key.

Signed releases store `model-lineage.json` in `store_document_era` like other
curation documents. The loader reports malformed entries as rejects while
retaining independent valid classifications, and tests check the shipped file
has zero rejects. The route joins `model.lineage` from the stored published
curation only on current reads, before the final fact-prefix filter and equally
for plain and billing plane views. It is never served on `at_ms` reads. The
bundled file parser (`model_lineage.rs`) is used by fixture tests and
test helpers, not by the daemon at run time.

`route/model_lineage_tests.rs` checks the serving paths and compares every
embedded seed row with the dated routing glob reference supplied on
2026-10-29. Its explicit `model_lineage_routing_differences.json` allowlist is
grouped by one-line reasons and pins both sides of every difference; stale or
new differences fail the test. New family classifications must be reviewed,
not inferred from names or added merely to preserve a mistaken glob match.

## 13. Request protocols (`wire-families.json`)

`wire.family` is a byte-affecting fact about a route's verified request protocol,
not a claim about runner support. Absent means **the request protocol is not
verified**, never unsupported. `wire.api` is a base URL, not this token. Runners
publish the protocols and auth methods they can drive separately.

At run time the module loads this table from the signed `wire-families`
document in `store_document_era` (`PublishedCuration`); fixture tests parse the
bundled file. Each rule names exact `npm` packages,
`shapes` (`null` means the shape is absent, not a wildcard), one `wire_family`
token and a one-line `basis`. Today's rules cite broca's `wire_family` table at
[`d75a77db7249d4eb094ba667d1fa0d649e2e1682`](https://github.com/cortexkit/broca/blob/d75a77db7249d4eb094ba667d1fa0d649e2e1682/crates/broca-catalog/src/family.rs#L19-L40).
A new rule is added when someone verifies a package's protocol, citing the
package source or the provider's docs. A new or unverified package or shape
makes no fact, never a fallback to a different protocol.

Only `anthropic.messages`, `openai.responses`, `openai.chat_completions`,
`openai.chatgpt_responses`, `google.generate_content`, `google.code_assist` and
`aws.bedrock_converse` are admitted.
`openai.images` is verified from
https://platform.openai.com/docs/models/gpt-image-2.6-flare
(`/v1/images/generations` and `/v1/images/edits`, not Responses).
The upstream `images` shape alone does not identify OpenAI's request format.
It derives `openai.images` only for `@ai-sdk/openai`, `@ai-sdk/azure`,
`@ai-sdk/openai-compatible` and `@ai-sdk/xai`, whose OpenAI-style image models
POST to `/images/generations` relative to the API base. Other or missing SDKs
leave the family absent on `images` rows; the package table is not consulted.
The package sources are
[`@ai-sdk/openai`](https://github.com/vercel/ai/blob/%40ai-sdk/openai%402.0.85/packages/openai/src/image/openai-image-model.ts#L66-L80),
[`@ai-sdk/azure`'s OpenAI image model selection](https://github.com/vercel/ai/blob/%40ai-sdk/azure%402.0.87/packages/azure/src/azure-openai-provider.ts#L211-L217),
[`@ai-sdk/openai-compatible`](https://github.com/vercel/ai/blob/ai%406.0.0/packages/openai-compatible/src/image/openai-compatible-image-model.ts#L117-L140),
and [`@ai-sdk/xai`](https://github.com/vercel/ai/blob/%40ai-sdk/xai%405.0.51/packages/xai/src/xai-image-model.ts#L123-L183).
`google.interactions` is verified from
https://ai.google.dev/gemini-api/docs/omni
(`POST https://generativelanguage.googleapis.com/v1beta/interactions`).
`elevenlabs.text_to_speech` is also admitted, verified from
https://elevenlabs.io/docs/api-reference/text-to-speech/convert:
`POST https://api.elevenlabs.io/v1/text-to-speech/{voice_id}`, header `xi-api-key`.
The loader counts rejects for unknown
tokens, malformed rules, missing provenance and duplicate selectors; shipped
rules must have zero rejects. Alias and billing-plane loaders reject unknown
protocol tokens too.

Current upstream reads use `wire.npm` and `wire.shape` after endpoint corrections
for package table rules. Withheld endpoints get no protocol, and neither do routes that
only take live calls: `ws://` and `wss://` addresses, and `realtime` models without a
`wire.shape`, on billing planes too. Embedding, reranking, speech, transcription, audio
and video models get none from a package either (wire contract §4). Present alias
rows use their own curated `wire_family` (§3); retired aliases get none.
`billing-planes.json` may set an optional per-plane `wire_family` in place of the
row's value; unspecified planes inherit it. Only these planes override today:

- `openai/chatgpt` → `openai.chatgpt_responses`. OpenAI's Codex client at
  [`708e3e2c70142c75682a375669ca60754f76976d`](https://github.com/openai/codex/blob/708e3e2c70142c75682a375669ca60754f76976d/codex-rs/model-provider-info/src/lib.rs#L85)
  defines `CHATGPT_CODEX_BASE_URL` as `https://chatgpt.com/backend-api/codex`,
  selected for `AuthMode::Chatgpt` (lines 151–159 and 467–486). Its
  [`responses.rs` lines 135–150](https://github.com/openai/codex/blob/708e3e2c70142c75682a375669ca60754f76976d/codex-rs/codex-api/src/endpoint/responses.rs#L135-L150)
  constructs `POST /responses`.
- `meta/oauth` → `openai.responses`. Broca's pinned
  [`credential_persona_route` lines 9–17](https://github.com/cortexkit/broca/blob/d75a77db7249d4eb094ba667d1fa0d649e2e1682/crates/broca-catalog/src/family.rs#L9-L17)
  selects Responses at `https://api.meta.ai/v1` for Meta subscription credentials.
  Meta's [API reference](https://dev.meta.ai/docs/api-reference) describes
  `POST /v1/responses` as “OpenAI-compatible”; its
  [Responses guide](https://dev.meta.ai/docs/protocols/responses) says “Call
  `POST /v1/responses` with a `model` and `input`.” These docs verify the protocol,
  not subscription credential eligibility; that plane's source also records a
  successful subscription-login probe.

Curated plane-only and System One rows have no package-derived protocol. The
Meta plane has an explicit verified value; no protocol is inferred for the
Cloudflare or TypeSafe curated rows from their decision/extraction kind.
For upstream rows, derived `wire.family` is never stored and respects
`wire.family` and `wire.` fact-prefix filters. Package table rules are omitted
on `at_ms` reads; the image rule applies there using the recorded claims.
`tests/it/wire_families.rs` exercises real seed witnesses, endpoint withholding,
aliases, planes, history and filters through the served route.

## 14. Speed twins (`speed-twins.json`)

A speed twin is a separately named serving of the same model, not an alias
and not another capability tier. Each explicit row records `provider_id`,
`base_model_id`, `twin_model_id`, the closed service level in `mode`,
a vendor display `label`, the twin's exact quota-proxy `api_card`,
`source_ref`, verbatim `quote`, `established_at_ms` and `review_by_ms` exactly
60 days later. At run time the table is loaded and validated from the signed
`speed-twins` document (`PublishedCuration`, cached per store and catalog
version); fixture tests load the bundled file.

The pairs are `moonshotai/kimi-k3.1-pro` with `kimi-k3.1-pro-highspeed` and
`kimi-code-plan-global/k3.1-pro` with `k3.1-pro-highspeed`.
Moonshot's API quickstart states “We are also releasing Kimi K3.1 Pro Highspeed,
which delivers 2-3× the speed of K3.1 Pro for more responsive interactions.”
Kimi's models page states “identical model capabilities” and “approximately
2–3× speed, 2× quota usage”. Its membership page establishes HighSpeed on
legacy Allegretto and above and new Pro and above. The data quotes those
pages and the API pricing page's rule that Highspeed doubles regular input,
output and cache-write prices while cached input stays $0.20 per million.
The `kimi-for-coding` / `kimi-for-coding-highspeed` near-match is deliberately
excluded: Kimi identifies them as K2.8 Preview and K2.7 Code Highspeed,
respectively, so they are different models.

The optional `fireworks_rule` names the `fireworks-ai` provider, the router
suffixes and display labels in `levels`, and the dated first-party evidence.
It pairs `accounts/fireworks/routers/<name>-<level>` with
`accounts/fireworks/models/<name>` and with `accounts/fireworks/routers/<name>`
if present, only where both rows share a nonempty canonical ID. The twin's
`model.mode_of` names the models row when both bases qualify. Combined
`-flex-spot` and regional rows such as `-us` / `-us-spot` stay separate and
carry the pin-only `model.variant_of` marker. So do unpaired single-level
candidates. Missing or non-matching bases are reported by candidate ID. An
upstream rate for the same level takes precedence, with a conflict notice
instead of a paired level.

`src/speed_twins.rs` fences both ids' existence in the seed, collisions with
native base `.mode.<mode>` rates, twins that are also bases, and modes outside
the closed set. Every fence has a planted-violation test. The scheduled CI
suite also runs `speed_twins_are_within_their_review_dates`; an expired claim
names the source to re-read and requires re-dating both review timestamps
or removing the pairing. The overdue test drives both sides of the deadline.
The collision fence covers the seed only: upstream can start to price a level
after the pairing was signed. Reads therefore check the base's upstream row at
their own instant, and leave out a pair whose level that row prices.

Current serving copies each non-mode twin rate to the base's mode selector,
including its inherited-price marker, and adds `route.mode_wire_ids` and
`route.mode_labels`. The twin gains `model.mode_of` without losing any fact.
The `speed_twins` response array discloses the claim whenever a derived fact
survives filtering. Named, provider-wide and paged reads agree.
Billing-plane reads derive the base mode
only after projecting the twin onto its own sourced API card, preserving the
rule that unrelated API mode rates are stripped from quota proxies.

Dated reads and served history apply the explicit Kimi pairings over the twins'
stored history. For Fireworks they use the rule published at the requested
instant and the rows present then, so a newly observed twin starts no earlier
than both its coverage and the publication of the rule. Only mode rates
project: the routing facts and `speed_twins` disclosure are current-only. The
pairings and projected values do not create upstream rate eras on the base row.
`model.variant_of` is also available on dated catalog reads under the rule and
rows in force then, but not in served history.

## 15. Time windows (`time-windows.json`)

`time-windows.json` has schema `time-windows/v1` and an `entries` array. Each
entry is one dated definition of a provider's named price window: `provider`,
`window` (`peak` is the only name), optional `models` (model ids under the
provider; absent covers every row), an exact `multiplier`
`{numerator, denominator}` relative to the served base rate, `timezone` (`UTC`),
`spans`, optional `exceptions`, `established_at_ms` (when the vendor's schedule
took effect, not when it was verified), `review_by_ms`, `source_ref` and a
`quote` holding the first-party wording, followed by any assumption under
"Note:". A span lists ISO weekdays (Monday 1) and a start and end minute of the
UTC day, start inclusive and end exclusive; a span cannot cross midnight. An
exception is a half-open `from_ms`/`until_ms` interval with a `note` quoting
the notice it comes from.

The loader refuses an entry with overlapping spans, an end at or before its
start or past 1,440, an unknown or repeated weekday, a zero or negative
multiplier term, unsorted or overlapping exceptions, an empty source, quote or
note, a review date not after the start, an unknown window name or timezone,
an authored `until_ms`, an empty or repeated model list, and a repeated
provider, window and start. The publisher also refuses a model id the draft
catalog does not carry. `until_ms` is computed when serving: a later entry for
the same provider and window ends the earlier one at its own start.

Keep superseded schedules and append a new entry when a vendor changes its
spans, ratio or exceptions. DeepSeek's first schedule (2026-08-16T16:00Z) ran
every day; the second (2026-09-10T04:00Z) runs Monday to Friday except Chinese
public holidays, listed from the State Council notices for 2026 and 2027.
Adjusted working days are not exceptions. Add the next year's notice before the
review date. Ollama Cloud's window covers only its DeepSeek rows and starts at
the first archived pricing page that shows it.

At read time each priced token rate of a covered row gets
`<base>.window.<name>` at the base value times the multiplier, exactly, and
the reply lists the definitions in `time_windows`. Dated reads cut the newest
signed document at the read instant, so a vendor date earlier than publication
still prices the past. Tests in `fusiform-curate`'s `time_windows` module cover
the refusals; `fusiform-module`'s `time_windows` tests check the shipped file
against the seed's own time-of-day multipliers and the review date, and
`tests/it/time_windows.rs` covers serving.

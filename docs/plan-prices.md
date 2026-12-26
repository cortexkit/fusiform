# Plan prices

`plan.prices` serves curated subscription list prices keyed by
`(provider_id, tier)`, with the source and review date behind each one. It is a
separate plane from the model catalog: model rates come from the upstream and
are read per request, while a plan price is curated by hand and read rarely, by
whatever computes a subscription-versus-API comparison.

The rows are authored in `crates/fusiform-module/data/plan-prices.json`,
published in signed releases and held in the `plan_price_era` table (see
[`data-model.md`](data-model.md) §7). Unit tests named below
are in `crates/fusiform-module/src/plan_prices.rs` unless another file is named.

## 1. Request and response

Request: optional `provider_id`, a provider slug. Absent means every provider.
Optional `at_ms` selects the rows in force at that instant (Unix
milliseconds). Without `at_ms`, the tool reads the current rows. See
[`module-surface.md`](module-surface.md) for signed store configuration.

Response:

| Field | Meaning |
| --- | --- |
| `prices` | selected rows in force at `resolved_at_ms`, refusals included |
| `resolved_at_ms` | the requested `at_ms`, or "now" if omitted ([`data-model.md`](data-model.md) §3.5) |
| `tier_vocabulary` | a statement of what the `tier` strings name (§3) |
| `unit_policy` | a statement of what the prices are quoted on (§4) |
| `quota_pools` | optional list of established quota pool memberships (§5.3) |
| `service_tier_models` | optional list of model-specific speed-mode rates and entitlements (§5.4) |
| `charge_basis` | all dated billing-basis entries for provider/sign-in pairs through `resolved_at_ms`, even when prices are filtered by provider; hand-kept, or following from a provider's list prices; empty if none are established (see [wire contract §9](wire-contract.md#9-planprices)) |
| `credit_billing` | the whole published timeline for bought credit or extra usage, including future starts, even when prices are filtered by provider or date; omitted if no entries are established |

`credit_billing` describes paid extras, not the plan price or the usage already
included in a plan. At the call's date, match the exact provider and sign-in
method; a pair without a rule is unpriced, not free and not at the list price.
An entry with `basis: "list_price"` uses the ordinary model prices, including
the requested speed if there is a price for it. It may say that cache writes
count as input, that long prompts use base prices, or that a rule is unstated
and amounts that rely on it are estimates. See the [wire contract](wire-contract.md#9-planprices)
and [worked examples](../test-vectors/credit-billing-v1/README.md).

Each row in `prices`:

| Field | Present | Meaning |
| --- | --- | --- |
| `provider_id`, `tier` | always | the key |
| `provider_name` | when known to the catalog | the same display label as `provider.name` in `catalog.get`, at the read instant |
| `name` | when curated for the selected era | what the vendor calls the plan, without the company name |
| `price` | priced rows only | `minor_units`, `exponent`, `currency`, `period`; the amount is `minor_units × 10^-exponent` |
| `refusal_reason` | refusal rows only | why there is no price |
| `quota_value` | when curated, priced rows only | §5 |
| `service_tiers` | when curated, priced rows only | §5.1 |
| `concurrency` | when curated, priced rows only | §5.2 |
| `charge_basis` | when established for this plan at `resolved_at_ms` | `subscription_included` or `metered_api`; absent means unknown |
| `boundary_at_ms` | always | when the price took effect, as best the source allows |
| `established_by`, `established_at_ms` | always | who read the source and when |
| `review_by_ms` | always | when someone must read the source again |
| `source_ref` | always | the page the figure came from |

Rules:

1. `price` and `refusal_reason` are exclusive, and exactly one is present
   (`a_refusal_carries_no_money_parts_at_all`,
   `incoherent_rows_are_rejected_with_their_position`).
2. A refusal is a row, not an absence. "Tier observed and no published price"
   and "tier never looked at" are different states, and only the second is
   silent (`a_refusal_is_a_row_rather_than_a_silence`). A plan whose vendor
   publishes no price, such as an enterprise plan, is a refusal row with its
   `name`. The refusal for an ambiguous plan string (§3) and the one for a
   dropped key (§6) have no `name`, because neither is a plan.
3. A named provider with no rows is `no_coverage`: fusiform has not curated
   it, which is not a claim that the provider has no plans
   (`route::an_uncurated_provider_is_refused_rather_than_empty`).
4. Rows serve with their provenance
   (`route::plan_prices_serves_rows_with_their_provenance`).
5. A dated read returns the price and plan metadata, including `name`, in force
   at `at_ms`. A name-only revision of the current signed claim takes effect at
   publication and does not change the price's start date.
   A reader can fall back to `tier` when `name` is absent and to `provider_id`
   when `provider_name` is absent.

## 2. Matching a tier

The `tier` string is matched exactly. A tier that is renamed does not resolve
to the old price, because a renamed tier may be a repriced plan. Tier strings
are never normalised, because the same word names plans far apart in price at
different vendors.

## 3. Tier vocabulary

`tier` is the stable key for a vendor subscription tier, for example `max_20x`
for the Anthropic plan now called "Ultra". It is not the plan
string a vendor's API reports for an account. Those vocabularies do not map one
to one: an API may report the same string for several tiers. Mapping an account
to its tier is the consumer's job. Where an API string could name several
tiers, the file carries a refusal row for that string naming the candidates.
The served `tier_vocabulary` field states this
(`the_tier_vocabulary_is_a_served_statement`).

## 4. Unit policy

Prices are US list prices, monthly-billed, for a web subscription. An account
on an annual term, in another country, or subscribed through an app store pays
something else, and this plane cannot see which. The served `unit_policy` field
states this (`the_served_policy_is_a_statement_rather_than_an_argument`).

## 5. Quota value

`quota_value` is list-price USD of usage per USD of subscription capacity
consumed. It is optional and tagged by `state`:

| `state` | Fields | Meaning |
| --- | --- | --- |
| `measured` | `low`, `high`, `basis`, `token_mix`, `established_by`, `source_ref`, `as_of_ms`, `review_by_ms` | a dated measurement or an operator-stated figure, as a range |
| `not_established` | `refusal_reason`, `review_by_ms` | nobody has established the value |

1. Absent means not curated: unknown, never zero.
2. `low` and `high` are exact decimals, `units × 10^-exponent`. A consumer
   needing one number takes `low`, which undervalues the subscription.
3. Fusiform never estimates a quota value; the only sources are a dated
   measurement and a figure the operator states.
4. A quota value is stored in the plan's `plan_price_era` row but is not part of
   the price claim. A release that changes only a quota value adds a row at its
   publication, and the price keeps its start date
   (`plan_metadata_revision_keeps_price_origin_and_real_changes_break_the_run`,
   in `curation/published.rs`).
5. A refusal row carries no quota value, and neither does a tombstoned key
   (`a_price_refusal_cannot_carry_a_quota_value`,
   `route::plan_prices_joins_quota_values_and_omits_them_for_tombstones`).
   The same holds for `service_tiers` and `concurrency`: `curation-write` refuses a
   new document with either on a refusal cell, and an already signed one is served
   without them and doesn't stop a change to another document
   (`a_plan_refusal_is_authored_and_served_without_entitlements`, in
   `curation/published.rs`).
6. A malformed quota value is rejected without losing the row's price
   (`malformed_quota_is_rejected_without_losing_the_price`).

### 5.1. Service tiers

`service_tiers` records plan-wide speed modes. Absent means unknown, never
"no tiers". Standard is implicit and never listed. `state: "established"`
carries a nonempty `tiers` list plus `source_ref`, `established_by`,
`established_at_ms` and `review_by_ms`.
`state: "not_established"` carries `refusal_reason` and `review_by_ms` instead.

Each entry has `tier` (`fast` or `ultrafast` only), `included_usage_rate` and
optional `credit_rate`. Present rates are positive exact decimals, `{units, exponent}`,
relative to Standard: 25 with exponent 1 means 2.5x. The first rate consumes
the plan's included usage; the second consumes purchased credits after the
allowance runs out. Absent `credit_rate` means the vendor states no
purchased-credit rate, never zero. Tier names match model `rate.<dim>.mode.<name>` keys.

When the vendor's rate differs by model, an entry carries the highest rate among
the plan's models, so a reader using only this list may overestimate a call's
usage but never underestimate it. A mode that only some of the plan's models
get is not listed here; see §5.4 for model-specific entitlements and rates.

The plan-wide list for OpenAI Plus, Pro 100 and Pro 200 carries Fast only
(2.5x usage, 2x credits). Pro 500 also lists Ultrafast (8x usage, 6x credits).
These plan-wide entries quote OpenAI's pricing, speed and GPT-6.2 pages and
carry a 30-day review date.

Kimi Code Allegretto, Allegro, Vivace, Pro, Max and Ultra include Fast for
K3.1 Pro Highspeed at 2× quota usage, with no stated purchased-credit rate and
a 60-day review. Each source quotes Kimi's HighSpeed threshold (“Allegretto and
above” for legacy plans, “Pro and above” for new ones). Allegro's also quotes
the recorded first-party legacy price ordering (Allegretto $39, Allegro $99)
and Kimi's legacy-plan list. Other plans have no field. ChatGPT Business has
none because its Fast rate changes after December 31, 2026.
These are consumption rates, not speed guarantees; vendor display labels
are on model `route.mode_labels`, not on plan tiers.

Plan-wide and model-specific speed tiers are read from the same plan era as the
price and are omitted for tombstones. A metadata-only publication does not
change the price's effective date.
Malformed fields are counted rejects without dropping the price
(`malformed_service_tiers_are_counted_without_losing_the_price`).
The route test `route::plan_prices_joins_service_tiers_for_each_openai_plan`
checks each curated plan and omission on other providers.

### 5.2. Concurrency

`concurrency` records how many requests may run simultaneously per subscription
account. Absent means unknown, never unlimited and never zero. Its positive
integer `limit` is shared across all models for `scope: "account"`, or applies
separately to each model for `scope: "account_model"`. Only the latter permits
an optional `per_model` map of model keys to positive integer overrides; other
models use `limit`.

Each cap carries `source_ref`, a verbatim first-party `quote`,
`established_at_ms` and `review_by_ms`, due after 60 days. These are concurrent
requests, not a usage allowance or a requests-per-time rate. A cap is stored in
the plan's `plan_price_era` row, like the quota value (§5), so current and dated
reads serve the cap that was in force; tombstones carry none. A release that
changes only the cap adds a row at its publication, and the price keeps its start
date. Malformed caps are counted rejects without dropping the price;
their review dates expire independently of the price.

### 5.3. Quota pools

`quota_pools` is a top-level list, not a property of a subscription tier. It
describes which catalog models count against particular quota windows, not the
size or value of the allowance. Each entry has `provider_id` (the models.dev
provider id), `pool_id` (the quota reader's verbatim, case-sensitive window id),
`models` (nonempty list of provider-qualified catalog ids), `source_ref`, `quote`,
`established_at_ms` and `review_by_ms`. A missing pool means its membership is
not established. The field is omitted if no entries match. A `provider_id`
filter applies to both prices and pools; a requested provider without price
rows is still refused.

Signed-store reads use the quota-pool document in force at `resolved_at_ms`.
Before its first publication there are no established pools. A changed list
affects reads from its publication onward, not earlier reads. Every `plan.prices`
read, current or dated, serves the pool entries in force at the read instant
from the stored signed document (`store_document_era`).

### 5.4. Model-specific service tiers

`service_tier_models` is a top-level list, filtered by `provider_id` and omitted
when no entries apply. An entry names a `provider_id`, exact plan key `tier`,
`mode` (`fast` or `ultrafast`) and a nonempty list of `models` (provider-qualified
catalog ids). It carries `included_usage_rate`, optional `credit_rate`,
`source_ref`, a verbatim first-party `quote`, `established_at_ms` and `review_by_ms`.
Rates use the same positive exact decimals as plan-wide rates. An omitted
`credit_rate` is unknown; do not fill it from the plan-wide rate.

For a named model the entry grants the mode and replaces the plan-wide rates.
Unnamed models keep the plan-wide rates if known. Where neither supplies a
rate or entitlement, it is unknown, not zero or unavailable. On the four
OpenAI plans above, GPT-6.2 Astra and Sol use Fast at 2x included usage and 2x
purchased credits. Astra and Sol on Pro 500, and only Sol on Pro 200, use
Ultrafast at 6x included usage and 3x purchased credits. OpenAI's pricing page
says the 3x credit rate applies through February 28, 2027 and becomes 6x on
March 1, 2027, so those entries are due for review on February 28, 2027. Pro 200 does not list Ultrafast in the plan-wide list.

Current and dated reads select the model groups on the plan eras in force.
Signed metadata-only changes take effect on publication.
Older replies without model groups remain valid.

**Rolling back the daemon.** A build from before model-specific tiers cannot
read a plan era with the stored `{plan_wide, model_service_tiers}` object. It
returns `unavailable` for a `plan.prices` request selecting that era. Before
downgrading a signed-store deployment, publish a release that removes
`model_service_tiers` from the `plan-prices` cells while retaining the
plan-wide `service_tiers`. Let the newer daemon apply that release before
replacing it. This restores the legacy storage shape for current reads;
earlier eras that stored model groups keep the newer shape. Use a newer build
for dated reads that select those eras.

## 6. The file

A row exists for every plan that a customer can use through a sign-in
CortexKit supports. Plans a customer can't use there stay out, for example the
free Claude plan, which doesn't include Claude Code. Reviews are done per vendor
page, so many rows of one vendor share one page and one date. The price of a
plan sold per seat is the price of one seat; the cell's `note` says so.

`plan-prices.json` has schema `plan-prices/v1`, a `cells` array, and the
`unit_policy` and `tier_vocabulary` statements served above. Each cell:
`provider_id`, `tier`, `name` where known, either `price` or `refusal_reason`, optional
`quota_value`, `service_tiers`, `model_service_tiers` and `concurrency`,
`boundary_at_ms`, `established_by`, `established_at_ms`,
`review_by_ms`, `source_ref`, and an optional free-text `note` that is not
served.

Load rules (rejected rows are reported with their cell index):

- every provenance field is required;
- a cell with neither a price nor a refusal, or with both, is rejected;
- a price without `minor_units`, `exponent`, `currency` or `period`, or with an
  `exponent` that doesn't fit in 32 bits, is rejected;
- a present `name` must be a non-empty, trimmed string of at most 128 characters;
- a new priced cell must have a sourced `name`, except for OpenAI's `pro_100`,
  `pro_200` and `pro_500`, whose mapping to current names is not established.
  Refusal cells and previously signed documents can omit it;
- the same `(provider_id, tier, boundary_at_ms)` twice is rejected, because one
  copy would be silently ignored.

A new document can't carry a price that takes effect later: `curation-write` refuses
a `boundary_at_ms` in the future and says to publish the price on the day it takes
effect. Replay treats a plan's latest boundary as its current claim, so a later
change to the plan could start an announced price early or bring a cancelled one
back. A signed document that already has such a cell stays readable, and replays as
before.

The shipped file has no rejects (`the_shipped_file_has_no_rejects`).

The daemon never applies this file at start. First install imports the
`plan_price_era` rows from the signed history base, and each later release
writes the plan-price changes its document carries at publication (see
[`data-model.md`](data-model.md) §7 and §5 above). Re-applying the file with a
whole-file diff (`CatalogStore::append_plan_prices`) is a test-only helper:

- an unchanged row writes nothing
  (`schema_doc::re_applying_the_curated_file_is_a_no_op`, in the store crate);
- a changed price, or a price becoming a refusal, writes a new row;
- a key that disappears from the file is tombstoned with a refusal saying it is
  no longer carried, rather than left serving its old price
  (`schema_doc::a_key_dropped_from_the_file_is_tombstoned`).

To correct a mistyped price, edit the cell. Keeping its `boundary_at_ms` writes
the corrected row at that boundary in release replay. If it is the document's
latest boundary and an earlier release already carried plan prices, replay also
writes the corrected row at publication so it wins going forward without
erasing intervening history (`plan_price_changes` in
`crates/fusiform-module/src/curation/published.rs`).

## 7. Review dates

Nothing reveals a plan reprice: there is no fetch to contradict a stale value.
The review date on each row is therefore the only thing that can prompt anyone
to re-check a price, and it is a ceiling on how long a wrong value may
circulate. Each row carries its
own date; there is no file-level date.

The suite fails when any price, quota value or speed tier is past its review date
(`no_curated_price_is_past_its_review_date`). The failure message begins "NOT A
BUILD FAILURE", names each overdue row and its `source_ref`, and says what to
commit (`an_overdue_row_fires_and_the_message_is_actionable`,
`overdue_quota_values_fire_for_both_shapes`,
`overdue_service_tiers_fire_for_both_shapes`). CI's scheduled run exists so this
gate fires on a day nobody pushed. How to clear it is in
[`curated-data.md`](curated-data.md) §6.

# Plan prices

`plan.prices` serves curated subscription list prices keyed by
`(provider_id, tier)`, with the source and review date behind each one. It is a
separate plane from the model catalog: model rates come from the upstream and
are read per request, while a plan price is curated by hand and read rarely, by
whatever computes a subscription-versus-API comparison.

The rows are authored in `crates/fusiform-module/data/plan-prices.json`,
published in signed releases and held in the `plan_price_era` table (see
[`data-model.md`](data-model.md) §7). The bundled copy supplies the offline
snapshot until a release is available. Unit tests named below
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
| `resolved_at_ms` | the requested `at_ms`, or the current time if omitted |
| `tier_vocabulary` | a statement of what the `tier` strings name (§3) |
| `unit_policy` | a statement of what the prices are quoted on (§4) |
| `quota_pools` | optional list of established quota pool memberships (§5.3) |

Each row in `prices`:

| Field | Present | Meaning |
| --- | --- | --- |
| `provider_id`, `tier` | always | the key |
| `price` | priced rows only | `minor_units`, `exponent`, `currency`, `period`; the amount is `minor_units × 10^-exponent` |
| `refusal_reason` | refusal rows only | why there is no price |
| `quota_value` | when curated, priced rows only | §5 |
| `service_tiers` | when curated, priced rows only | §5.1 |
| `concurrency` | when curated, priced rows only | §5.2 |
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
   silent (`a_refusal_is_a_row_rather_than_a_silence`).
3. A named provider with no rows is `no_coverage`: fusiform has not curated
   it, which is not a claim that the provider has no plans
   (`route::an_uncurated_provider_is_refused_rather_than_empty`).
4. Rows serve with their provenance
   (`route::plan_prices_serves_rows_with_their_provenance`).
5. A dated read returns the price and plan metadata in force at `at_ms`,
   including when reading the built-in snapshot offline.

## 2. Matching a tier

The `tier` string is matched exactly. A tier that is renamed does not resolve
to the old price, because a renamed tier may be a repriced plan. Tier strings
are never normalised, because the same word names plans far apart in price at
different vendors.

## 3. Tier vocabulary

`tier` is the vendor's own name for a subscription tier as written on its
pricing page, for example `pro_200` for OpenAI's "Pro 200". It is not the plan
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
4. Quota values are joined onto served rows at read time and are not part of
   the stored price claim, so changing only a quota value writes no
   `plan_price_era` row (`changing_only_quota_value_writes_no_plan_price_era`).
5. A refusal row carries no quota value, and neither does a tombstoned key
   (`a_price_refusal_cannot_carry_a_quota_value`,
   `route::plan_prices_joins_quota_values_and_omits_them_for_tombstones`).
6. A malformed quota value is rejected without losing the row's price
   (`malformed_quota_is_rejected_without_losing_the_price`).

### 5.1. Service tiers

`service_tiers` records which speed modes a plan includes, not which models
offer them. Absent means unknown, never "no tiers". Standard is implicit and
never listed. `state: "established"` carries a nonempty `tiers` list plus
`source_ref`, `established_by`, `established_at_ms` and `review_by_ms`.
`state: "not_established"` carries `refusal_reason` and `review_by_ms` instead.

Each entry has `tier` (`fast` or `ultrafast` only), `included_usage_rate` and
optional `credit_rate`. Present rates are positive exact decimals, `{units, exponent}`,
relative to Standard: 25 with exponent 1 means 2.5x. The first rate consumes
the plan's included usage; the second consumes purchased credits after the
allowance runs out. Absent `credit_rate` means the vendor states no
purchased-credit rate, never zero. Tier names match model `rate.<dim>.mode.<name>` keys.

When the vendor's rate differs by model, an entry carries the highest rate among
the plan's models, so a reader may overestimate a call's usage but never
underestimate it. A mode that only some of the plan's models get is not listed.

OpenAI Plus, Pro 100 and Pro 200 list Fast only (2.5x usage, 2x credits; the
GPT-6.2 models cost 2x usage). Pro 500 lists Fast and Ultrafast (8x usage, 6x
credits; the GPT-6.2 models cost 6x usage and 3x credits until 28 February
2027). Pro 200's Ultrafast covers GPT-6.2 Sol only, so it is not listed. The
data quotes OpenAI's pricing, speed and GPT-6.2 pages and carries a 30-day
review date.
Kimi Code Allegro includes Fast for K3.1 Pro Highspeed at 2× quota usage,
with no stated purchased-credit rate and a 60-day review. Its source quotes
the recorded first-party legacy price ordering (Allegretto $39, Allegro $99),
Kimi's legacy-plan list and the “Allegretto and above” HighSpeed threshold.
The live pricing page now lists only new plans. Other providers have no field.
These are consumption rates, not speed guarantees; vendor display labels
are on model `route.mode_labels`, not on plan tiers.

Like quota values, service tiers are joined only on current reads, omitted for
tombstones and never stored. An entitlement-only change writes zero
`plan_price_era` rows (`changing_only_service_tiers_writes_no_plan_price_era`).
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
requests, not a usage allowance or a requests-per-time rate. Like service tiers,
caps are joined onto current reads by `(provider_id, tier)`, omitted for
tombstones, and never stored. Changing only concurrency writes no
`plan_price_era`. Malformed caps are counted rejects without dropping the price;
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
affects reads from its publication onward, not earlier reads. Before the first
verified release, dated reads from the built-in snapshot use each bundled pool's
`established_at_ms` instead of a signed publication time. Native mode serves
current pools only, from the compiled-in document, and does not accept `at_ms`.

## 6. The file

`plan-prices.json` has schema `plan-prices/v1`, a `cells` array, and the
`unit_policy` and `tier_vocabulary` statements served above. Each cell:
`provider_id`, `tier`, either `price` or `refusal_reason`, optional
`quota_value`, `service_tiers` and `concurrency`, `boundary_at_ms`, `established_by`, `established_at_ms`,
`review_by_ms`, `source_ref`, and an optional free-text `note` that is not
served.

Load rules (rejected rows are reported with their cell index):

- every provenance field is required;
- a cell with neither a price nor a refusal, or with both, is rejected;
- a price missing any of its four parts is rejected;
- the same `(provider_id, tier, boundary_at_ms)` twice is rejected, because one
  copy would be silently ignored.

The shipped file has no rejects (`the_shipped_file_has_no_rejects`).

Applying the file at start:

- an unchanged file writes nothing
  (`schema_doc::re_applying_the_curated_file_is_a_no_op`, in the store crate);
- a changed price, or a price becoming a refusal, writes a new row;
- a key that disappears from the file is tombstoned with a refusal saying it is
  no longer carried, rather than left serving its old price
  (`schema_doc::a_key_dropped_from_the_file_is_tombstoned`).

To correct a mistyped price, edit the cell and keep its `boundary_at_ms`: the
corrected row is written at the same boundary and supersedes the old one by
insertion order.

## 7. Review dates

Nothing reveals a plan reprice: there is no fetch to contradict a stale value.
The review date on each row is therefore the only thing that can prompt anyone
to re-check a price, and it is a ceiling on how long a wrong value may
circulate. Each row carries its
own date; there is no file-level date.

The suite fails when any price, quota value or service-tier field is past its review date
(`no_curated_price_is_past_its_review_date`). The failure message begins "NOT A
BUILD FAILURE", names each overdue row and its `source_ref`, and says what to
commit (`an_overdue_row_fires_and_the_message_is_actionable`,
`overdue_quota_values_fire_for_both_shapes`,
`overdue_service_tiers_fire_for_both_shapes`). CI's scheduled run exists so this
gate fires on a day nobody pushed. How to clear it is in
[`curated-data.md`](curated-data.md) §6.

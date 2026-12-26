# Billing planes

The same model can bill differently depending on how a caller authenticates:
an API key usually pays list prices per token, while a subscription consumes a
plan's quota (even if it authenticates with an API key). A billing plane is fusiform's statement of how one provider bills
one login method. Planes are authored in
`crates/fusiform-module/data/billing-planes.json` and reach the module in signed
releases from `https://models.cortexkit.io`. The module stores their history in
`store_document_era`, applies the stored document in force when a read is
served, and never reads the repository file or a compiled copy at run time.
For a subscription sign-in, the plane describes included usage; `plan.prices`
describes bought credit or extra usage in `credit_billing`.

Unit tests named below are in `crates/fusiform-module/src/route.rs`
(`billing_plane_tests::…`) or `crates/fusiform-module/src/billing_planes.rs`;
integration tests are libtest paths in the module crate's `--test it` target.

## 1. Selecting a plane

A `catalog.get` request selects a plane with `auth_method`:

1. `auth_method` is one of `apikey`, `chatgpt`, `oauth`, `antigravity`, `gateway`. Any
   other value is `bad_request`
   (`billing_plane_tests::auth_method_accepts_exactly_the_five_pinned_strings`).
   The set is closed so a new login method is refused until someone reviews how
   it bills.
2. `auth_method` requires `provider_id`; without it the read is `bad_request`
   (`billing_plane_tests::auth_method_requires_a_provider`).
3. Plane views are current-only. `auth_method` with `at_ms` is `no_coverage`
   (`billing_plane_tests::plane_views_refuse_every_point_in_time_read`).
4. A `(provider_id, auth_method)` pair with no declaration is `no_coverage`,
   except `apikey`. An undeclared login, including `gateway`, never falls back
   to the API card: API rows alone cannot establish how that login bills
   (`billing_plane_tests::undeclared_subscription_planes_never_fall_back_to_api_rows`,
   `golden_payload::plane_refusal_cases_never_fall_back_to_api_rows`).
5. An undeclared `apikey` plane serves the provider's published rows
   unchanged, with no provenance (`billing_plane_tests::an_undeclared_api_plane_serves_the_unmodified_published_card_without_provenance`).
6. A read without `auth_method` is the ordinary catalog, byte for byte
   (`billing_plane_tests::a_read_without_auth_method_keeps_the_pre_plane_wire_bytes`).

## 2. Plane kinds

| `kind` | Meaning | Allowed on |
| --- | --- | --- |
| `upstream` | the provider's published rows are the bill; rules may fill classes the provider did not publish | any login method |
| `quota_proxy` | a subscription billed as a flat fee against usage limits: API prices are relative quota stand-ins, not amounts billed or an established quota conversion formula | every method; `apikey` requires an explicit `rates_from_provider`, which may name the plane's own provider |

On a `quota_proxy` plane:

1. Every rate that is neither a `billed_as` rule nor already borrowed is marked `inherited_from` with
   basis `quota_proxy` and the row's real `model.family`
   (`billing_plane_tests::quota_proxies_mark_each_unmarked_rate_with_its_real_family`).
   A consumer must not treat a `quota_proxy` price as an amount billed.
2. A rate already borrowed from another row (by open-weight inheritance or
   through an alias, see [`wire-contract.md`](wire-contract.md) §4.4) keeps its
   original marker (`billing_plane_tests::quota_proxies_preserve_the_first_hop_of_inherited_rates`,
   `billing_plane_tests::quota_proxies_do_not_erase_alias_markers`).
3. API mode rates are dropped on every quota proxy, including borrowed API cards,
   because a subscription's access to a priced API mode is not established
   (`billing_plane_tests::quota_proxies_drop_all_mode_rates`,
    `billing_plane_tests::kimi_quota_proxy_drops_borrowed_mode_rates`).
   A sourced speed twin is the sole exception: its own separately priced card
   is joined afterward as the base row's speed mode, not retained from an API mode.
   A price that upstream publishes for that level on the base row doesn't end the
   pairing here, because this view doesn't serve it.

A `quota_proxy` declaration on `apikey` without an explicit price provider is rejected when the file loads
(`billing_planes.rs`: `a_quota_proxy_on_apikey_without_a_price_provider_is_rejected_with_position`).
The price provider may be the plane's own provider: then nothing is borrowed,
and the row's own rates are marked as in item 1 above, exactly as on the
Anthropic `oauth` plane (`billing_planes.rs`:
`an_apikey_quota_proxy_may_name_its_own_provider_as_the_price_source`;
`billing_plane_tests::an_own_provider_price_source_marks_its_own_rates_and_borrows_nothing`).

### Anthropic gateways: published API prices

The `(anthropic, gateway)` plane is `upstream`, with no billing rules. A
company's gateway forwards Anthropic Messages requests using the company's own
Anthropic API key, so calls bill at Anthropic's API card. Negotiated discounts
are not modelled. [Anthropic's pricing page](https://platform.claude.com/docs/en/about-claude/pricing)
lists “Base input tokens”, “5m cache writes”, “1h cache writes”, “Cache hits and
refreshes”, and “Output tokens” per million tokens. Established 2026-11-11;
review due 2027-01-10 (60 days).

There is no declared `(anthropic, apikey)` plane: it uses the implicit upstream
view in §1. Gateway reads use those same served rows, preserving all rates,
`rate.*.above_context.*` tiers, fast-mode and cache-lifetime (`ttl`) keys, with
no `inherited_from` marker. `wire.family` is `anthropic.messages`, and `wire.npm`
is unchanged. The sole fact difference is the endpoint: a gateway's address
belongs to the credential; the catalog serves no `wire.api` on gateway reads,
even when the caller explicitly selects `fact_prefixes: ["wire.api"]`. Keeping
Anthropic's upstream endpoint would risk sending the gateway credential to
the wrong host.

Named and provider-wide gateway reads match the API card byte for byte except
for `wire.api`. The Anthropic slice of an ordinary paged read also matches that
card; paging still refuses any `auth_method`, including `gateway`
(`golden_payload::anthropic_gateway_preserves_every_api_card_except_the_credential_endpoint`,
`golden_payload::anthropic_gateway_withholds_even_an_explicit_wire_api_filter`,
`golden_payload::anthropic_gateway_keeps_plane_refusals_and_the_paging_contract`).
No other provider has a gateway declaration: `(openai, gateway)` and
`(xai, gateway)` refuse `no_coverage` rather than falling back to their API
prices. Reads without `auth_method` are unchanged.

### Own-rate quota cards: OpenCode Go

The `(opencode-go, apikey)` plane declares `rates_from_provider: "opencode-go"`.
OpenCode Go is a subscription sold as an API key, and its docs value usage at
the per-model token prices models.dev publishes for `opencode-go`. Each
`rate.*` fact keeps its published value and gains `inherited_from` with
`provider_id: "opencode-go"`, the row's `model.family`, `basis: "quota_proxy"`
and no `model_id`. `model.canonical_id` is not followed. Mode rates are dropped
as on every quota proxy
(`golden_payload::opencode_go_apikey_serves_its_own_rates_as_quota_weights`).

The [Go docs](https://opencode.ai/v2/docs/console/go/) state: “Usage limits
are defined as monthly dollar amounts. The table below shows the monthly limit
for each plan and the token costs for each model. Token pricing is the same for
Go and Go Plus.” and “Each model has the following usage limits: 5-hour — 20%
of the monthly limit; weekly — 50%; and monthly — 100%.” The per-model monthly
limits ($15 for GPT 6 Luna, $60 for Kimi K2.7 Code, unlimited for the free
models, and so on) are quota limits, not prices, and are not curated as rates.
With Extra usage turned on, Go falls back to the account's pay-as-you-go
balance once a limit is reached; this plane cannot tell those billed calls
apart. No class rule is curated. Established 2026-10-22; review due 2026-12-21
(60 days).

### Cross-provider quota cards: Kimi Code

The `(kimi-code-plan-global, apikey)` plane declares
`rates_from_provider: "moonshotai"`. Routing derives `apikey` from the vault
credential `apikey:kimi-for-coding`; this provider's API key consumes a
subscription quota rather than buying Moonshot API tokens.

An exact `model.canonical_id` of `moonshotai/<id>` with a present
`(moonshotai, <id>)` row in the current catalog establishes a target. The plan's
entire rate card is replaced by the published non-mode `rate.*` facts on that
target, including base and context-tier keys. Each carries `inherited_from`
with `basis: "quota_proxy"`, the target provider, model id and family. API mode
prices are stripped because they cannot establish subscription mode access.
Plan-only keys are removed, not mixed into the API card.

The sourced `k3.1-pro-highspeed` twin instead uses the explicit
`moonshotai/kimi-k3.1-pro-highspeed` API card in `speed-twins.json`, despite
sharing the base's upstream canonical id. Its input/output proxy rates are
$4/$20 per million tokens; the base continues to use
`moonshotai/kimi-k3.1-pro` at $2/$10. The base's `mode.fast` copies the twin's
projected rates and origin markers after API modes have been stripped.
Only that twin-derived mode is exempt; unrelated API modes remain absent.

`InheritedFrom.family` is a required string in the existing wire type. As with
exact-row aliases, an absent or null target family uses the existing empty-string
sentinel; it is not a stated family name. The canonical id establishes the target
independently of family, so missing family does not block borrowing
(`billing_plane_tests::kimi_plan_borrows_only_exact_canonical_api_cards_without_changing_storage`).

While models.dev has no present row for that id, the hand-kept row for exactly
the same id lends its prices, under the same marker. That covers a model the
maker has priced but not opened yet, such as `moonshotai/kimi-k3.2-flash` for
the plan's `k3.2-flash`. A held row lends nothing, and models.dev's own row takes
over whole once it exists
(`billing_plane_tests::kimi_plan_borrows_an_announced_price_until_models_dev_publishes_the_model`).

If the canonical id is absent, names another provider, or has neither kind of
row, the plan's rate keys and the five base token classes read
`{"state":"unpriced","reason":"no_api_card"}` without a borrowed marker.
No similar-name or family match, alias, inherited API price, or plan zero is a
fallback. A target that exists but publishes no rate leaves those keys absent.
The caller's filter is applied last, on named and provider-wide reads
(`billing_plane_tests::kimi_plan_borrows_only_exact_canonical_api_cards_without_changing_storage`,
`golden_payload::kimi_plane_cases_pin_borrowed_cards_and_missing_api_coverage`).

The current canonical mappings send `k3` and `k3-256k` to
`moonshotai/kimi-k3`, and `kimi-for-coding-highspeed` to
`moonshotai/kimi-k2.7-code-highspeed`. `kimi-for-coding` names
`moonshotai/kimi-k2.8-preview`, for which the current catalog has no API row.

The [official membership guide](https://www.kimi.com/code/docs/en/kimi-code/membership.html)
states: “Kimi Code is the developer-focused AI coding service within Kimi
membership benefits, provided together with a Kimi membership subscription
and sharing the same quota. Requests from the CLI, VS Code, Desktop, and
third-party tools all count toward that quota.” It also states: “Both groups
share the Kimi membership monthly total quota: if the monthly total is reached,
Kimi Code quota is frozen until the monthly quota resets or you upgrade.”
The [credit rules](https://www.kimi.com/en/help/membership/membership-update-rules)
say usage is token-based and varies with model, context, tools and plan, but
these pages establish no numeric per-token-class conversion. Moonshot prices
are therefore explicitly a stand-in, not a measured subscription rate.
Established 2026-10-19; review due 2026-12-18 (60 days).

## 3. Rules

A plane may carry rules, each stating how one token class bills on that plane.

| `state` | Served value | Meaning |
| --- | --- | --- |
| `billed_as` | `{"state":"billed_as","key":"rate.<as_class>…"}` | tokens of this class are billed at another class's rate on the same row; a cache write with no surcharge is billed as input, not free |
| `stated_zero` | `{"state":"stated_zero"}` | the plane's source states this class is free |
| `not_established` | `{"state":"unpriced","reason":"not_established"}` | nobody has established what this class costs on this plane |

1. Rules are applied per context tier: a rule for `cache_write` also fills
   `rate.cache_write.above_context.<n>` for every tier the row's base or target
   class publishes (`billing_plane_tests::every_rule_state_uses_class_tiers_and_exact_model_scopes`).
2. On an `upstream` plane a rule never overwrites a key the provider
   published, including a stated zero or a tombstone; it fills only missing
   keys (`billing_plane_tests::upstream_rules_never_overwrite_a_published_key_but_fill_each_missing_tier`).
   A sourced `rate.reasoning` addition is not a published price: a plane
   rule for that key takes precedence over the addition.
   Cross-provider quota proxies also carry the donor's sourced reasoning
   addition when both rows are reasoning-capable and the donor does not
   publish a reasoning rate. The disclosure
   names the plan row and keeps the donor's source. On a `quota_proxy` plane
   a rule replaces the proxied price or addition
   (`billing_plane_tests::quota_rules_replace_published_prices_and_narrow_disclosures_last`).
3. A `billed_as` rule whose target key is absent on the row serves
   `not_established` instead, and the disclosure still names the target class
   (`billing_plane_tests::missing_billed_as_targets_are_disclosed_as_not_established`).
4. Targets are resolved against the row before any rule applies, so rule order
   cannot create chains (`billing_plane_tests::billed_as_targets_are_resolved_before_any_rule_outputs`).
5. Non-rate facts are untouched except for a plane's sourced `wire.family`
   and the gateway endpoint omission described in §2
   (`billing_plane_tests::plane_views_preserve_non_rate_facts`).
6. Nothing a plane does is stored, and a plane read does not move
   `catalog_version` (`billing_plane_tests::plane_views_never_change_stored_rows_or_catalog_version`).

## 4. What the response carries

- `plane`: `provider_id`, `auth_method`, `kind`, and for a declared plane its
  `source_ref` and `review_by_ms`. An undeclared `apikey` plane has `kind`
  `upstream` and no provenance.
- `billing_rules`: one entry per `(model, fact_key)` a rule set and the read
  kept, with `state`, `as_class` when the rule names one, and the rule's
  `source_ref`, `established_by`, `established_at_ms` and `review_by_ms`.
  The caller's `fact_prefixes` filter applies after the plane, and rule
  disclosures for facts the filter removed are dropped
  (`golden_payload::chatgpt_named_and_bulk_cases_apply_the_plane_before_each_filter`).
- Curated model rows whose `auth_methods` do not include the selected method
  are not served (see [`curated-data.md`](curated-data.md) §4).
- Upstream rows with a sourced `login_methods` allowlist also omit the row
  when the selected method is not listed. The disclosure is current-only,
  independent of `fact_prefixes`, and has the same member shape as `curated`.
  Unlisted upstream rows and aliases are unchanged. This serving rule does not
  assert that unlisted rows accept every subscription login: routing consumers
  restrict a non-`apikey` method to explicit rows once any row for that provider
  lists it. Without such a listing, absence still means any; for `apikey`,
  absence always means any.

The plane fields decode with the protocol crate
(`wire_types_decode_the_wire::plane_variants_and_both_disclosures_decode_from_real_served_bytes`).

## 5. The file

`billing-planes.json` has schema `billing-planes/v1` and a `planes` array. Each
plane:

| Field | Required | Meaning |
| --- | --- | --- |
| `provider_id` | yes | a models.dev provider slug |
| `auth_method` | yes | one of the five methods in §1 |
| `kind` | yes | `upstream` or `quota_proxy` |
| `rates_from_provider` | no | non-empty provider slug; only valid on `quota_proxy`; replace rates with the exact canonical row's non-mode rate card, unless it names the plane's own provider, which keeps the row's own rates |
| `source_ref` | yes | the source that states how this login method bills |
| `established_by`, `established_at_ms` | yes | who established the claim and when |
| `review_by_ms` | yes | when it must be re-verified |
| `rules` | no | array of rules |

Each rule: `class`, `state`, `as_class` (required for `billed_as` and
different from `class`), optional `model_ids` (absent means every model on the
plane; a list means exactly those ids), and its own `source_ref`,
`established_by`, `established_at_ms`, `review_by_ms`.

Load-time checks, each rejecting the offending row with its position in the
document (tests in `billing_planes.rs`):

- unknown `auth_method`, `kind`, `class` or `state`
  (`an_unknown_auth_method_is_rejected_with_position`,
   `unknown_classes_and_states_are_rejected_with_position`);
- `rates_from_provider` on a non-`quota_proxy` plane or an empty price provider
  (`a_price_provider_is_only_allowed_nonempty_on_a_quota_proxy`);
- a duplicate `(provider_id, auth_method)`
  (`duplicate_planes_name_the_original_document_position`);
- missing or empty provenance on a plane or a rule
  (`every_plane_provenance_field_is_required_with_position`,
  `every_rule_provenance_field_is_required_with_position`,
  `empty_provenance_is_rejected_on_planes_and_rules`);
- a `billed_as` rule with no `as_class`, or with `as_class` equal to `class`
  (`billed_as_without_a_distinct_target_is_rejected_with_position`);
- rules for the same class whose model scopes overlap
  (`overlapping_rule_scopes_are_rejected_with_position`);
- a `billed_as` rule whose target class has a rule of its own, or a chain or
  cycle of `billed_as` rules
  (`a_billed_as_target_with_any_overlapping_rule_is_rejected_in_either_order`,
  `plane_wide_chains_and_cycles_are_refused_before_removing_candidates`).

The shipped file has no rejects (`the_shipped_file_has_no_rejects`). Review
dates are a time-triggered gate: the suite fails when any plane or rule is past
its `review_by_ms`, including a plane with no rules
(`no_plane_or_rule_is_past_its_review_date`,
`an_overdue_ruleless_plane_fails_the_review_gate`). The fix is to re-read
each overdue claim's source and record a new review date; see
[`curated-data.md`](curated-data.md) §6.

## 6. What a plane does not claim

- Whether reasoning tokens are counted inside or outside a provider's reported
  output count. That is a usage-reporting fact for the consumer's usage
  normalizer, not a rate.
- A per-token cost for a subscription. `quota_proxy` prices are relative
  weights; scaling them to money is the consumer's policy.
- History. Plane views are current-only, and a point-in-time read serves what
  the upstream published.

# Bought credit or extra usage

`plan-prices-credit-billing.json` shows the `credit_billing` part of a
`plan.prices` reply on 2 January 2027 at 12:00 UTC. `list-prices.json` shows
the corresponding ordinary list rates from `catalog.get`, without
`auth_method`. `cases.json` gives fifteen calls and their expected results.

Find the entry for the exact provider and sign-in method at the call's
`at_ms`. An entry starts at `established_at_ms` and ends just before `until_ms`,
if present. Unlike `charge_basis`, the list contains the whole published
timeline, even for a dated reply or a `provider_id` filter. Future entries
are included because a scheduled start does not advance `rates_version` and
readers may be reusing a cached reply. Claude extra usage starts on
26 December 2026 at 00:00 UTC; ChatGPT credit starts on 1 January 2027 at
08:00 UTC. Before a pair's first entry, or if there is no entry, the call is
unpriced. An unknown `basis` or `above_context` value is also unpriced.

For `basis: "list_price"`, take the ordinary `rate.*` values in force when the
call was made. If the row itself says that a class is billed as another, as every row here
does for `rate.reasoning` with `rate.output`, start from that other class. Then, for each
token class:

1. Start with `rate.<class>`. If `billed_as` names it, take the replacement
   key and discard the cache lifetime.
2. Select the applicable `.above_context.<n>` band if the prompt is strictly
   above its threshold, unless `above_context` is `"base"`.
3. Append `.mode.<level>` for a nonstandard level. If there is no price for
   the mode, there is no fallback to Standard.
4. Append `.ttl.<lifetime>` to a cache write that step 1 did not replace. If
   the key for both the level and the lifetime is missing, don't fall back to
   either price alone.

Time windows still apply if a vendor has any; neither provider in these
examples has one. If one class of tokens has no price, the call's
amount is incomplete; the examples then say `unpriced`. A reader can still count the parts
that have a price, as long as it shows that something is missing. Prices are units per million tokens, with one unit worth
`10^-exponent` US dollars. Line amounts and totals are in billionths of a
dollar. `price_is_estimated` is true if the amount relies on a rule named in
`unstated`, or if `unstated` contains a word the reader doesn't know. It says
nothing about whether credit was used or how much the user paid for it.

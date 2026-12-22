# Plan prices before, during and after a withdrawal

What `plan.prices` answers while the catalog is trusted, while it is withdrawn,
and once it is trusted again.

- `verified.json` and `recovered.json`: one reply with priced plans. They differ
  only in `trust_id`, which names the trust period that the prices belong to. A
  reader drops prices whose `trust_id` is no longer the current one.
- `withdrawn.json`: the refusal `catalog_withdrawn`. It is the only one that means
  the list is no longer trusted, so a reader stops using the prices it kept.
- `unavailable.json`: the refusal `unavailable`. It says only that the module can't
  answer now; kept prices stay valid.

The replies come from a test store, not from anyone's computer. Some review dates
and evidence texts in them are older than those served today.

# Test vectors

[`providers-v1.json`](providers-v1.json) is the deterministic provider snapshot
consumed by the credential vault, pinned by commit and SHA-256 rather than fetched
at runtime. See [Provider vectors](../docs/curated-data.md#provider-vectors) for its
fields, sources, refresh cadence, and regeneration command.

[`vault-provider-ids-v1/`](vault-provider-ids-v1/) is the credential vault's
list of provider ids its rows name; a test keeps every one of them in the
provider vector.

[`document-budget-v1/`](document-budget-v1/) holds `catalog.get` replies that
show `limit.document_bytes_per_request`, pinned by tag for readers of that fact.

[`plan-prices-trust-v1/`](plan-prices-trust-v1/) holds `plan.prices` replies
before, during and after a withdrawal of the catalog.

[`credit-billing-v1/`](credit-billing-v1/) shows how to price calls paid for
with bought credit or extra usage, using `credit_billing` and catalog list prices.

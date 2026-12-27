# Causes samples

These samples show first-catalog health, two concurrent problems, a clock offset
in milliseconds, and two tool refusals. The health samples place Model Catalog's
computed causes beside `summary` as specified by the causes contract; the
current session protocol does not send that field yet.

Refresh with `UPDATE_CAUSES_VECTORS=1 cargo test --locked -p fusiform-module --lib causes_samples_match_live_health_and_refusals`.
`SHA256SUMS` covers the five JSON files.

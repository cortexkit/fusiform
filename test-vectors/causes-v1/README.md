# Causes samples

These samples show first-catalog health, two concurrent problems, a clock offset
in milliseconds, and two tool refusals. The health samples come from the
`health.check` answer, with causes beside `summary`.

Refresh with `UPDATE_CAUSES_VECTORS=1 cargo test --locked -p fusiform-module --lib causes_samples_match_live_health_and_refusals`.
`SHA256SUMS` covers the five JSON files.

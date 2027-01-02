# Own model replies

These are real Model Catalog replies for a local workstation and a gateway.
The provider ids and clock are fixed only for the test. The gateway offers a
maker-priced model, a typed price, a model with no price and a default output
limit, and a retired id. The paged read walks provider boundaries. The history
samples show when each price began, including an explicit zero and a change to
the maker's published price without a matching write to the gateway.
The last history sample asks for all rates at once (`served_by_key`).
`dated.json` reads the rates at an instant after the entry and at one before
it: before, there is nothing to price and the read refuses `no_coverage`, the
same code as for any model before it existed. It is not worth retrying.

`writes.json` records a committed `catalog.own_save` with a caller's
`request_id` and a model display name. The reply returns the new provider id.
The next save names that provider and leaves out one of its models, retiring
it. `catalog.own_remove` then retires the provider and its remaining model.
`recognize.json` records a single request with an exact id, a similar id, and
an unrecognized id. `refusals.json` shows a price with too many decimal
places, a negative price, two models with the same id, and an edit of the
removed provider. The last refusal carries `provider_removed`: retrying the
same edit cannot work, but the caller can offer to add the server again.

Run `cargo test --locked -p fusiform-module --lib own_models_vectors` to check
the replies. Set `UPDATE_OWN_MODELS_VECTORS=1` to regenerate them.

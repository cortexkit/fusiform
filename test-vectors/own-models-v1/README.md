# Own model replies

These are real Model Catalog replies for a local workstation and a gateway.
The provider ids and clock are fixed only for the test. The gateway offers a
maker-priced model, a typed price, a model with no price and a default output
limit, and a retired id. The paged read walks provider boundaries. The history
samples show when each price began, including an explicit zero and a change to
the maker's published price without a matching write to the gateway.

Run `cargo test --locked -p fusiform-module --lib own_models_vectors` to check
the replies. Set `UPDATE_OWN_MODELS_VECTORS=1` to regenerate them.

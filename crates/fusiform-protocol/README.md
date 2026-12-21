# fusiform-protocol

> [!WARNING]
> **Alpha.** fusiform-protocol is in early development and is not yet released for general use.
> Breaking changes will happen between versions, including changes to its settings,
> stored data and interfaces. Pin an exact version if you depend on it.

The wire contract of the fusiform daemon: the request and response types a
consumer compiles against to call fusiform's tools (`catalog.get`,
`catalog.history`, `catalog.status`, `catalog.correct`,
`catalog.mark_artifact`, `catalog.retract_artifact` and `plan.prices`), plus
the rate and currency types those responses carry and the refusal codes a
consumer matches on when a request is declined.

Types only: no store, no network, no runtime. The crate depends on `serde`
and `serde_json` and nothing else, and a test keeps its dependency tree that
shape, so depending on it does not couple a consumer to the daemon's
internals.

The default `exact-numbers` feature enables `serde_json/arbitrary_precision` so
grade numbers retain their original JSON text. Cargo unifies `serde_json`
features across a build. Readers that want ordinary JSON numbers instead can
depend on `fusiform-protocol` with `default-features = false`, provided nothing
else in their build enables `serde_json/arbitrary_precision`. The wire format
does not change.

The daemon itself lives in the same repository:
<https://github.com/cortexkit/fusiform>. What every field means, the refusal
codes, and the tests that prove each rule are in
[`docs/wire-contract.md`](https://github.com/cortexkit/fusiform/blob/master/docs/wire-contract.md).

## License

MIT.

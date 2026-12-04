# Document budget samples

`catalog.get` replies showing `limit.document_bytes_per_request`: the combined
size, in bytes, of all files one request may carry. It is served only on rows
whose vendor documents such a budget; absent means unknown, never unlimited.

- `openai-gpt-6.2-sol.json`: a row that carries the budget (50,000,000), next
  to its per-file `limit.document_bytes`.
- `openai-gpt-5.4-mini.json`: an OpenAI row without the budget, because it
  takes no file input; only `limit.request_bytes` applies.
- `anthropic-claude-opus-5-5.json`: a row without the budget; only
  `limit.request_bytes` applies.

The replies come from the served-payload golden at this commit
(`crates/fusiform-module/fixtures/served-payloads.json`), so `catalog_version`
and `resolved_at_ms` are fixed placeholders. `SHA256SUMS` covers the three
replies.

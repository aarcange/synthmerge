# synthllm

A self-contained, well-tested, fault-tolerant and highly configurable
asynchronous LLM client, extracted from the
[`synthmerge`](https://gitlab.com/aarcange/synthmerge) project where it has
been exercised continuously against many different LLM providers—hosted
APIs, OpenAI-compatible servers (`llama.cpp`, `vLLM`, Gemini, Google
Vertex), Anthropic and the Patchpal service.

`synthllm` has no knowledge of Git, patches, conflicts or kernel trees. It
is the inference layer only. Anything UI- or domain-specific lives in the
consumer crate.

## Highlights

- **Configurable, YAML-driven endpoints.** Endpoints, fallbacks, variants,
  retries, timeouts, and per-request JSON merges are all declared in a
  single YAML file.
- **Multiple endpoint flavours.** Native HTTP clients for:
  - OpenAI-compatible chat completions and legacy completions
    (`/v1/chat/completions` and `/v1/completions`), which also covers
    self-hosted servers (`llama.cpp`, `vLLM`) and the Gemini
    OpenAI-compatible API,
  - Anthropic Messages API,
  - Patchpal JSON-RPC service with multi-beam support.
- **Automatic fallback chains.** If all variants of an endpoint fail, the
  next fallback is tried. The index of the fallback that produced the
  result is reported back to the caller, so downstream logic can name the
  actual model that answered. `ApiClient::with_fallbacks(false)` disables
  the chain at runtime, without touching the configuration: the endpoint
  is then queried alone, exactly as if it declared no fallbacks (useful for
  benchmarks).
- **Variants and beams.** An endpoint can run several variants, and
  Patchpal endpoints can return several beams at once. On OpenAI-compatible
  endpoints, `n_probs: 2` adds the client-side perplexity beams (see
  below). All results are returned to the caller for ensemble voting or
  beam search. `ApiClient::query_variant` queries a single configured
  variant of the endpoint or of one of its fallbacks (the chain index
  selects the endpoint, the variant index its own variant) and returns its
  index and entries (`VariantResponse`), so the caller can name the model
  that answered and query the very same variant again; it never walks the
  chain by itself.
- **Transient-failure retry with exponential backoff.** Per-endpoint
  `delay`/`max_delay`/`retries` budget, with careful special-casing of
  errors that must **not** be retried:
  - context-size overflow,
  - provider usage limits,
  - content-filter recitations,
  - incomplete generations,
  - request timeouts (the request is abandoned for the endpoint, fallbacks
    are still tried; this saves energy on long generations).
- **Streaming with SSE.** Enable with `stream: true` in the endpoint
  `json` block. Streaming lets `read_timeout` catch stalled connections
  early, so `timeout` can be set very generously for long generations.
  The decoder handles:
  - CRLF and bare-LF framing,
  - `data:` fields with or without a leading space,
  - keepalive comments and `event:`/`id:`/`retry:` lines,
  - multi-byte UTF-8 split across chunk boundaries,
  - optional leading BOM,
  - OpenAI `[DONE]`, Anthropic `message_stop`, Gemini array chunks,
  - `stream_options: {include_usage: true}` usage reporting.
- **Response caching in LMDB.** Responses are hashed by endpoint name,
  model and request payload, and stored zstd-compressed in an
  append-friendly LMDB database. `--cache-overwrite` disables lookups so
  new responses overwrite existing entries while preserving the rest.
  This makes evaluator/benchmark runs reproducible and cheap, and lets
  offline analyses be replayed without re-querying providers.
- **GCP service account authentication.** JWT bearer flow against Google
  OAuth2, with the access token cached in-process and refreshed before
  expiry. Handles service-account JSON embedded anywhere in a larger file
  and `\n`-escaped private keys.
- **API-key authentication.** Bearer tokens from files (`api_key_file`),
  Anthropic-style `x-api-key` from files (`x_api_key_file`), and custom
  headers per endpoint or per variant.
- **TLS custom roots.** `root_certificate_pem` adds an extra CA on top of
  the system roots for internal gateways.
- **Structured-output grammars.** Emit GBNF or EBNF grammars to local
  servers (llama.cpp, vLLM) to constrain the output to the expected
  marker format.
- **Configurable output markers.** `PatchedCodeMarkers` lets a consumer
  choose the delimiters the model must emit around the payload. The
  grammar constraint and the logprob/perplexity helpers all follow the
  same markers, so different tasks can share the crate.
- **Logprob and perplexity helpers.** `prob::logprob` returns the lowest
  per-token probability of the payload region, and
  `api_client::ApiClient` can run a client-side perplexity search by
  re-querying the endpoint with narrowed alternatives (the narrowest
  alternative is the free continuation of the response, so only the
  remaining beams cost a request). Useful for confidence estimation and
  ensemble ranking.
- **Token accounting.** Input/output token counts and wall-clock duration
  are reported per response when the provider exposes them, either in the
  streaming `usage` chunk or in the final JSON body.
- **Per-endpoint JSON overrides.** The `json` block of the endpoint and of
  each variant is merged into the request payload, letting the caller
  tweak `temperature`, `reasoning_effort`, `thinking`, `n_probs`,
  `stream`, `stream_options`, etc. without touching the code.
- **Beams from `n_probs`.** Setting `n_probs: 2` on an OpenAI-compatible
  endpoint makes `prob::logprob` read the server's `top_logprobs` and run
  a client-side perplexity search: at the least confident positions it
  substitutes the second-most-likely token and keeps the server's
  continuation, returning up to two extra candidates as beams (`~ #1`,
  `~ #2`) next to the original one. It is an approximation of beam search,
  not a sampling one. `n_probs` is stripped from the payload while a
  perplexity re-query is in flight.
- **Prompt composition.** `EndpointContext` and `EndpointContextLayout`
  describe how the system/user message is assembled from the training
  example, the diff, the prompt, and per-variant context.
- **Strict validation.** `Config::load` rejects duplicate endpoint names,
  duplicate fallback names, duplicate variant names, conflicting
  endpoint/variant JSON keys, conflicting context fields, bad
  delay/max_delay ordering, unsupported `read_timeout` on endpoints that
  cannot stream, forbidden characters in names, live nested fallbacks, and
  mismatched `primary` flags between an endpoint and its fallbacks.

## What's in the crate

| Module | Responsibility |
| --- | --- |
| `config` | YAML schema, parsing and validation. |
| `api_client` | `ApiClient`, `ApiRequest`, `ApiResponse`, `VariantResponse`, retries, fallbacks, streaming, payload and header construction. |
| `sse_parser` | Incremental SSE framing. |
| `stream_accumulator` | Rebuilds an OpenAI-shaped JSON body from streamed deltas for OpenAI, Anthropic and Gemini. |
| `lmdb_cache` | `ApiCache` / `PatchLocatorCache` traits over an LMDB-backed binary store, with zstd compression. |
| `gcp_auth` | Service-account JWT → access-token exchange with refresh. |
| `markers` | `PatchedCodeMarkers`. |
| `prob` | `logprob` and `logprob_to_prob` helpers. |
| `logger` | `env_logger` initialisation. |

The traits `ApiCache` and `PatchLocatorCache` are both implemented by the
same `LmdbCacheImpl`. The `PatchLocatorCache` flavour is there because
other consumers (e.g. `synthcore::patch_locator`) use the same LMDB file
with a different database, uncompressed.

## Testing

The unit tests cover, among other things:

- SSE framing under arbitrary chunking, including byte-at-a-time feeds,
- Anthropic, Gemini, OpenAI, and error streams,
- truncated streams, error precedence, unknown block indices,
- config validation for every rejection rule above,
- logprob and perplexity helpers.

The tests do not require network access, an LMDB cache, or API keys.

The full example configuration that ships with `synthmerge`
(`synthmerge.yaml`) is validated by a unit test in the
`synthmerge` crate, so that file stays the source of truth for the
user-facing example while `synthllm` remains free of any consumer-specific
fixtures.

## Limitations

- The crate is a **client**. It does not ship a model, does not run
  inference, and does not manage tokens beyond what `logprob` needs.
- Tool-calling and multi-turn conversations are not first-class yet:
  `ApiRequest` is currently a single system/user exchange. Adding
  `tool_use`/`tool_result` messages is straightforward but is not
  implemented.
- `prob::logprob` expects OpenAI-style per-token logprobs. Providers that
  do not return them (most hosted APIs, Anthropic without additional
  configuration) silently yield `None`.
  The perplexity search assumes the grammar marker pair
  (`markers.start` and `markers.end`) occurs exactly once in the
  generated text.
- `n_probs` beams are spliced into the existing text rather than
  regenerated: the continuation of the top alternative at a low-confidence
  position is one of the server's `top_logprobs` candidates, not a new
  sample, so it is only as good as that candidate list.
- Streaming requires SSE; providers that use other framing are not
  supported.
- Rate-limits and usage-limit errors are treated as fatal for the endpoint
  and are **not** retried. Fallbacks still run; if there are none, the
  caller sees the error.

## License

[![License: GPL-3.0-or-later](https://img.shields.io/badge/License-GPL--3.0--or--later-blue.svg)](https://www.gnu.org/licenses/gpl-3.0.html) ![OR](https://img.shields.io/badge/OR-lightgrey.svg) [![License: AGPL-3.0-or-later](https://img.shields.io/badge/License-AGPL--3.0--or--later-blue.svg)](https://www.gnu.org/licenses/agpl-3.0.html)

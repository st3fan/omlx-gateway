# oMLX Gateway technology

## Gateway

Use stable Rust and Cargo. Serve HTTP requests with Axum on Tokio and use reqwest for the upstream connection to oMLX. Keep call history disabled by default and retain no conversation state. For optional local usage history use `rusqlite` with bundled SQLite. No database service is required.

### Hybrid OpenAI protocol handling

Use Serde and `serde_json` to parse the fields the gateway needs for discovery, routing, and validation. Both clients and oMLX already speak the same protocol. Rebuilding a complete request from SDK types can discard oMLX extensions such as `chat_template_kwargs` or add defaults the client never sent.

Require a gateway bearer key on every `/v1` route regardless of dashboard access. Use the configured upstream's credentials for outbound requests. Never forward the client's bearer key or expose upstream addresses and credentials in errors or response headers.

- For `GET /v1/models`, publish IDs and aliases as `prefix/original-id` when configured; only a single server may be unprefixed. Check for duplicate public IDs across all advertisements before filtering for `llm` and `vlm` capability. Preserve metadata such as `model_type` and `max_model_len`.
- For all four inference routes, require a JSON object with exactly one top-level `model` string. Select the server by its exact configured prefix and strip only that prefix and slash, preserving the full remaining ID including embedded slashes. A lone unprefixed server receives the full ID. Reject missing or unknown required prefixes and empty suffixes locally. Choose only among configured servers; never construct a destination URL from client input. Do not fetch a catalog or consult a cached routing table.
- Delegate model existence, aliases and endpoint capability to oMLX, including IDs omitted from discovery. Recommend disabling oMLX's `model_fallback`: nonexact names or fallback can run a different model, and response ID rewriting is not proof of which model ran. Preserve upstream `404` and other currently allowed 4xx statuses with sanitized bodies. Keep upstream authentication failures, server errors and timeouts private under existing mappings.
- Chat and text completions target oMLX's chat-capable models, but the upstream checks capability. For text completions, require one string `prompt` and a boolean `stream` if present. Reject batches, token arrays and a separate `suffix`. Leave prompt formatting and generation settings to the client.
- Except for the [stream usage option](#optional-local-usage-history), forward unprefixed completion requests and successful responses byte for byte. On prefixed routes, replace the top-level `model` token with the original ID on the request and the client-selected ID on the response, even when oMLX resolves an alias. Preserve other bytes, including tool arguments. Process server-sent events individually, passing through comments, events without `model` and `[DONE]`.
- Route Responses directly to the same path on the selected server, leaving model capability checks upstream. Require a boolean `stream` if present. Preserve `store`, including omission, and send `previous_response_id` only to that server. Keep no affinity or conversation state. Log neither the model nor the backend for Responses.
- Preserve Responses bytes except for prefixed model tokens: top-level `model` in the request and JSON reply, `response.model` in lifecycle events. Limit JSON replies and individual events to 4 MiB. Validate both plain and prefixed replies, including nested errors after HTTP 200. Return a generic 502 for invalid JSON replies. Abort failed or malformed streams without relaying the error. Expect `response.completed` or `response.incomplete` as the terminal event.
- Route `POST /v1/embeddings` by server prefix like other inference; leave model capability checks upstream. Label unique advertised embedding IDs and aliases `embedding:` in the private startup summary and exclude them from `GET /v1/models`, not from inference routing. Require a string `model` and one string or 1 to 64 strings in `input`. Allow only `encoding_format` (`float` or `base64`), positive integer `dimensions` and boolean `truncation` as optional fields. Reject explicit nulls, duplicate fields and unsupported inputs before forwarding. Forward `truncation` exactly as supplied, including omission. Never tokenize locally or retry without the flag.
- Require a JSON embedding list with usage and one indexed vector per input. Check both plain and prefixed replies for errors after keepalives, invalid vectors and the 4 MiB limit. Return a generic 502 on failure. Preserve the original bytes except for the top-level `model`, which must identify the selected public alias even on an unprefixed route. Never log input or vectors.
- For prefixed chat and all text completions, limit each upstream JSON response or individual stream event to 4 MiB. Check even unprefixed text responses because oMLX can return an error after sending a keepalive with HTTP 200. Return a generic 502 for malformed or oversized responses and upstream error objects. Abort an already started stream on invalid data. Never buffer a whole stream.

Keep `openai-protocol` out of the runtime unless a specific validation requirement calls for deeper protocol parsing.

### Local gateway scope

Use one independent gateway key and one or more oMLX origins. At startup, read `OMLX<N>_ENDPOINT` and `OMLX<N>_API_KEY` pairs and `OMLX<N>_PREFIX` labels from the environment. With multiple servers require distinct nonempty prefixes on every server; only a single server may omit its prefix. Prefixes are case-sensitive ASCII letters, digits, `-`, `_` or `.`. Require consecutive numbers from 1 without leading zeros. Validate all settings before sending requests. Report configuration errors by variable name without including values. Existing unprefixed, mixed or duplicate-prefix multi-server configurations must assign valid distinct prefixes and update every client model ID before upgrading; see the [migration instructions](README.md#migrating-existing-multi-server-configurations).

Discover all catalogs at startup and again for each authenticated model list request. Fetch once per server in parallel with a 15-second timeout per server. Merge in numeric server order regardless of response order. Never serve cached or partial lists. Inference authenticates and validates request structure but performs zero catalog requests, needs no prior list call and keeps its selected route for the entire response.

Require every catalog for startup and discovery so clients always see a complete list. If discovery fails, abort startup or return a generic 502 for the list request. Once startup succeeds, failed discovery or an unavailable server must not block inference on another server. Limit each catalog and each inference request to 4 MiB. Use a 10-second connection timeout and a 120-second upstream read timeout, without redirects, retries or failover.

Retain verified public IDs and capabilities from startup or the latest successful complete discovery solely for attribution. Record a requested model name only on an exact, unique, endpoint-compatible match; otherwise leave the model unset in usage and logs, even on success. Failed discovery does not replace attribution data. Newly added models route immediately but need a successful list or restart for future attribution. Attribution identifies the advertised ID requested, not proof of the model oMLX ran. Never use this data for dispatch or list responses.

### Startup and request logging

After discovery and listener binding both succeed, the executable always prints one startup summary to stdout. Include the gateway version and list each server in numeric order with its label, optional prefix, model count and every unique advertised public ID or alias with supported capability. Escape control characters. Report totals and count ambiguous IDs separately.

For each server, print only the hostname parsed from `OMLX<N>_ENDPOINT` and a masked hint such as `key=…7x` showing the last two characters of `OMLX<N>_API_KEY`. Mask the entire key if it has two characters or fewer. Never print any part of `GATEWAY_API_KEY` or a raw endpoint URL. Keep upstream hostnames and key hints confined to this summary. Redact them before sharing logs.

Write one stdout line per request, including rejections, when headers are ready. Limit it to the method, matched route or `unmatched`, status and milliseconds to headers. For attributed chat and text completions only, add the escaped verified catalog ID and the numbered backend label (`omlx1`, `omlx2`, etc.). Never include unverified requested names, raw URLs, queries, headers, credentials, addresses, payloads or raw errors.

### Optional local usage history

Leave history and the homepage off by default. Require `GATEWAY_USAGE_DIR` and exactly one access mode: a separate strong `GATEWAY_DASHBOARD_PASSWORD` for HTTP Basic authentication as `operator`, or `GATEWAY_DASHBOARD_PUBLIC=true` for anonymous access to `GET /` only. Accept only `true` or `false` for the public flag and default to `false`. Reject conflicting or incomplete settings at startup. Never infer public access from a missing or empty password. Embed the read-only page and its aggregate data in a single uncached response.

Keep one SQLite row per authenticated API call on a dedicated single-writer volume until the operator removes the history. Follow the field allowlist in `OBJECTIVE.md`. Use the matched route and only an attributed public ID; leave the model unset for unattributed calls and exclude them from dashboard model totals. Include discovery and failures, distinguishing stream interruption from HTTP status. Never record the homepage, authentication failures or internal requests. Keep SQLite operations off async workers. Reject unusable storage at startup; warn on the homepage if later writes fail without failing inference. No external telemetry.

When history is enabled, request `stream_options.include_usage: true` on streamed chat and text completions. If the client omitted the option or set it to `false`, record the extra usage-only event without forwarding it. If the client requested usage, forward it normally. Preserve other options and leave ambiguous or malformed options untouched. Never change requests for accounting when history is disabled, on non-streaming requests, or on Responses and embeddings.

Query UTC daily and rolling minute/hour aggregates for the homepage. Send only aggregates to the browser. Count one successful inference per completed reply, including an embedding batch or a valid `incomplete` Responses result. Do not tokenize locally or buffer whole streams. Distinguish missing usage from reported zero. Start a session on first success after startup or after 30 idle minutes per exact public ID. Keep the inactivity timer in memory only.

## Packaging and distribution

Run CI and build Docker images only on native Linux x86-64 (`linux/amd64`). Distribute the gateway at `ghcr.io/st3fan/omlx-gateway` in GitHub Container Registry (GHCR).

Build the locked release binary and copy it into a non-root distroless runtime with CA certificates. Verify the image platform and smoke-test the packaged gateway. Publish that same image without rebuilding it. Only the publishing job can write packages.

Publish `develop` for tested changes on `main`. Markdown-only pushes neither republish `develop` nor block a build already in progress. Publishing a stable GitHub Release triggers a build for both `X.Y.Z` and `latest`. A leading `v` is optional on the release tag.

## Hosting and deployment

The executable defaults to `127.0.0.1:8080`. The image sets `GATEWAY_BIND_ADDR=0.0.0.0:8080` so Docker can forward traffic into the container. Publish only to host loopback and keep other containers on the network trusted.

Run the gateway with Docker Compose on a Linux x86-64 host. Configure the upstream URLs at runtime so the container can reach the Macs running oMLX over a private network.

## Testing strategy

The default suite must run offline, even when live credentials are present. Live tests require an explicit request. Deployment, per-client key revocation and `/healthz` checks apply to later versions.

### Local development and CI

CI runs on pull requests and pushes to `main` unless every changed path ends in `.md`. This applies at any directory depth. Adding a non-Markdown file to a documentation PR triggers the full workflow. Published stable releases always run CI.

Each run checks `cargo fmt --check`, `cargo fetch --locked`, `cargo clippy --frozen --all-targets -- -D warnings`, `cargo build --frozen` and `cargo test --frozen`. After fetching dependencies, the Rust checks need no external services, models or credentials. Use synthetic data to test the [gateway contract](OBJECTIVE.md) at two levels:

- Check configuration, key validation and catalog merging. Require distinct nonempty prefixes with multiple servers and retain single-server compatibility. Preserve chat model IDs and aliases and exclude non-chat models and ambiguous IDs from discovery. Check that a duplicate disappears from the catalog without affecting unrelated models. Inference rejects invalid prefixes locally, not unknown or ambiguous model suffixes.
- Run integration tests with one, two and three local mock oMLX servers. Verify that `GET /v1/models` preserves numeric order when servers reply out of order and each completion request reaches only the selected server and route. Check raw prompts, generated text and generation settings byte for byte. Assert that the gateway never forwards requests it rejects.

Use `async-openai` as a test-only client to check standard OpenAI compatibility. Also send raw JSON fixtures with oMLX extensions and compare the bytes received by the mock with those sent by the client. Check that prefixes distinguish identical upstream IDs, literal collisions remain absent from discovery and attribution, nested IDs retain embedded slashes, and only the top-level model value changes in either direction. Test split and combined events with a mock that reports a resolved alias.

Use the mock servers to exercise cases that are hard to reproduce safely on live hardware:

- Count zero catalog calls on all four inference routes, including requests before listing, concurrency, streams and rejections. Require fresh parallel discovery for every list. Change models, aliases and metadata without restarting; new models must route immediately and gain future attribution only after complete discovery. Check that discovery failures leave healthy inference and prior attribution working. Delegate removed, wrong-type and missing models to the selected mock, preserving sanitized allowed errors. Verify that unknown names never reach logs, storage or dashboard model totals, even on upstream fallback success.
- Capture binary startup with synthetic hosts and keys. Check that the summary appears once on success and never on failure. Verify each hostname and masked suffix, including full masking for short keys. Keep real hostnames and key hints out of test reports and CI artifacts.
- Check every `/v1` route with valid, missing, invalid and duplicate bearer headers. Verify that public dashboard access does not authorize API calls. Keep client keys separate from upstream credentials. Verify that errors, request logs and HTTP responses reveal neither credentials nor upstream addresses, including the startup hints. When multiple keys are supported, verify that revoking one leaves another working.
- Check internal `GET /healthz` and deny unlisted routes and methods. Test timeouts, unavailable servers, malformed upstream responses, and client disconnects without disrupting a real server.
- Cover ordinary JSON replies, streamed responses, and tool calls with tool results. Have the mock send one event and hold the stream open. Require the client to receive that event within a timeout before letting the mock finish. This catches buffering that a final-response comparison would miss.

### Container smoke test

CI also runs the packaged gateway against the same two synthetic servers on the Linux Docker bridge. It checks that unauthenticated discovery fails, the gateway sends each upstream its own key, the authenticated catalog combines both servers' chat models, a prefixed model accepts Responses requests and an unlisted embedding model accepts text. To reproduce on Linux x86-64 with a local Docker daemon:

```sh
docker build -t omlx-gateway:ci .
cargo test --locked --test gateway -- --ignored --exact docker_smoke
```

The test publishes an ephemeral loopback port, recreates the read-only container on the same writable usage volume, and verifies that the operator can read the old counts and add new ones without duplication. It removes the containers and test volume when it finishes. Keep the test target and name explicit so the live suite stays disabled.

### Live test environment

Use these project environment variables only for authorized tests against the real oMLX servers. Multi-server tests require both endpoints and keys and two distinct, valid prefixes. The single-server unprefixed chat test requires only server 1's endpoint and key and ignores prefix variables. Embedding checks select an advertised embedding model from either prefixed server.

| Server | HTTPS endpoint | Upstream API key (secret) | Prefix |
| --- | --- | --- | --- |
| 1 | `OMLX1_ENDPOINT` | `OMLX1_API_KEY` | `OMLX1_PREFIX` |
| 2 | `OMLX2_ENDPOINT` | `OMLX2_API_KEY` | `OMLX2_PREFIX` |

Keep endpoint values private and store dedicated, revocable keys in project secrets. Never commit values, print them in failures, or include them in fixtures or CI artifacts. Keep live credentials out of ordinary CI and untrusted pull request jobs.

Mark live tests `#[ignore]` in `tests/live.rs`. On trusted code, run only the explicitly authorized test:

```sh
# Two servers with mandatory distinct prefixes
cargo test --locked --test live -- --ignored --exact two_live_servers_with_prefixes --test-threads=1

# One server without a prefix, even when prefix variables are set
cargo test --locked --test live -- --ignored --exact single_live_server_without_prefix --test-threads=1

# Embeddings only: compare direct and prefixed float and base64 replies
cargo test --locked --test live -- --ignored --exact live_embeddings --test-threads=1

# Responses only: compare direct and prefixed JSON and SSE with a strict schema and store: false
cargo test --locked --test live -- --ignored --exact live_responses --test-threads=1
```

Validate the required variables before sending requests. Report invalid or missing names without values. Each test creates a temporary client key and a loopback listener. Use short synthetic prompts, small output limits, and bounded timeouts. Run inference requests one at a time, including inference before the first gateway list call. Use advertised eligible IDs rather than probing missing or wrong-type models on live hardware; exercise fallback, attribution changes and discovery outages with offline mocks. Recommend disabling `model_fallback` separately; never change server settings or use administrative or model-management endpoints in tests.

### Live compatibility and latency checks

1. List models directly on each server. Derive public IDs from the full original IDs and aliases, applying each required prefix in multi-server tests. Check uniqueness across all advertisements before filtering for chat models. Select a model from each server by discovery. If a server has no eligible model, report which checks could not run. These catalogs select safe live fixtures, not gateway inference routes.
2. Send equivalent requests directly and through the gateway for each model. Compare response structure, model identity, incremental delivery, and stream completion rather than exact generated text. Verify that prefixed replies and stream events carrying `model` return the selected public ID even if oMLX resolves an alias. Exercise a tool-call round trip on a supporting model.
3. Check OpenCode and Pi with the same gateway base URL and separate client keys. Switch between models on different servers without changing the URL. Configure model entries explicitly if the client requires them.
4. For performance checks, compare repeated direct and proxied requests from the same client with the same model, prompt, and output limit. Warm the model and connections first. Measure time to first token, gaps between streamed chunks, and total duration at the client. Check the deployed path through Caddy or a Cloudflare Tunnel separately for buffering and confirm that `/healthz` stays private. The stdout timing ends at response headers and cannot measure token delivery.

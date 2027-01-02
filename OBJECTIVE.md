# oMLX Gateway objective

## Purpose and audience

Give developers who run their own oMLX servers one secure, OpenAI-compatible endpoint for their coding agents. A developer running small models on one Mac and large models on another should be able to switch models from anywhere without changing the agent's base URL or exposing either server directly.

## Desired outcomes

- Clients see one live catalog of chat-capable models across all configured oMLX servers. Require distinct nonempty server prefixes in multi-server configurations, publishing each full original ID or alias as `prefix/original-id`. A single server may omit its prefix. Omit ambiguous public IDs from discovery.
- Route inference only to the server selected by its exact configured prefix, stripping just the prefix and slash and preserving the remaining ID. Send the full ID to a lone unprefixed server. Inference needs no catalog fetch or prior list call, so an unavailable server does not block another after startup. Never retry or fail over to another server. Delegate model existence, aliases and endpoint capability to oMLX; an ID omitted from discovery is not necessarily rejected on inference. Recommend disabling oMLX's `model_fallback`: the gateway guarantees server selection, not which model oMLX actually runs.
- OpenCode and Pi can use models on any server. Preserve ordinary and streamed chat responses and tool calls for models that support them.
- Clients can use oMLX's native Responses API for structured output and streamed generation. Leave conversation storage to the selected server and preserve the client's storage preference.
- Code indexers can request text embeddings by exact model ID using the same base URL and key. List embedding IDs separately at startup and keep them out of chat discovery. Leave vector storage and indexing to clients.
- Operators can issue and revoke a separate API key for each client through local configuration. All valid keys grant the same access. Revoking one leaves the others working.
- Operators can enable a read-only homepage to compare sessions, requests and reported tokens across public model IDs, from the last hour to a full year. History survives container replacement on the same local volume. Operators can explicitly allow anyone who can reach the page to view these aggregates without a login.

## Security and privacy

Treat every request as untrusted, even behind Caddy or a Cloudflare Tunnel. Authenticate all API clients at the gateway and keep upstream addresses, credentials, and administration private. Clients choose a model, never a destination server.

| Endpoint | Access | Purpose |
| --- | --- | --- |
| `GET /v1/models` | Gateway bearer key | List available chat models |
| `POST /v1/chat/completions` | Gateway bearer key | Generate a reply to chat messages |
| `POST /v1/responses` | Gateway bearer key | Create a JSON or streamed response using a chat model |
| `POST /v1/completions` | Gateway bearer key | Continue one raw text prompt using the same server selection as chat |
| `POST /v1/embeddings` | Gateway bearer key | Embed one text or a batch of texts using an embedding model |
| `GET /` | Disabled by default. Requires a separate operator password unless explicitly made public | Review aggregate usage history |
| `GET /healthz` | Internal only | Check that the gateway is running |

Deny all other operations by default. Retain verified public IDs and capabilities from startup or the latest successful complete discovery solely for attribution, never routing or list responses. Keep no conversation state. Unless the operator enables local usage history, retain no call history. Only with history enabled retain operational metadata for each authenticated API call: completion time, matched route, attributed public model ID, status and outcome, streaming flag, reported token counts, duration, time to first output and whether the call started a session. Attribute a requested name only on an exact, unique, endpoint-compatible match; otherwise leave the model unset even on success and exclude the call from dashboard totals. Newly added models work immediately but need a successful list or restart for future attribution. Attribution identifies the advertised ID requested, not proof of the model oMLX ran. Never store unverified model names, client identifiers, addresses, credentials, raw URLs, headers or inference content. Send no metrics or telemetry elsewhere.

On every successful startup, print one stdout summary listing each server’s hostname, available models and the last two characters of its upstream API key. Mask keys of two characters or fewer completely. Treat startup output as private.

For local debugging, allow one stdout summary per request: method, matched route or `unmatched`, status and time to response headers. Only attributed chat and text completions may also include the escaped verified catalog model ID and a fixed backend label. Never log unverified requested names.

The startup hostname and key suffix are the only exceptions to the ban on logging addresses and credentials. Keep both out of request logs, errors and client responses. Never log any part of the gateway key, raw URLs, queries, headers, payloads or raw errors.

The gateway currently supports local use with one client key for all `/v1` routes. Keep the host port on loopback, including when running in Docker. Making the dashboard public does not change network access. Separate client keys, internal health checks and public API hosting remain future work.

## Direction and non-goals

Specialize in the OpenAI model discovery, chat, Responses, text completion and text embedding features that oMLX supports. Leave prompt formatting to clients, including fill-in-the-middle markers for inline code completion. Use real coding-agent workflows to judge compatibility. Expand the public API only when a concrete client need justifies it.

The initial scope excludes other providers and protocols, full OpenAI API coverage, automatic model selection, model management, administration APIs, per-key accounting, quotas, and permission tiers.

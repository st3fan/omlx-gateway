# oMLX Gateway objective

## Purpose and audience

Give developers who run their own oMLX servers one secure, OpenAI-compatible endpoint for their coding agents. A developer running small models on one Mac and large models on another should be able to switch models from anywhere without changing the agent's base URL or exposing either server directly.

## Desired outcomes

- Clients see one catalog of chat-capable models across all configured oMLX servers. Preserve the IDs and aliases that oMLX advertises by default. Let operators prefix them by server so clients can choose between copies of the same model.
- Route each public ID only to its corresponding server and original model. If a public ID is ambiguous, omit it from the catalog and reject requests for it. Never substitute another model.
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
| `POST /v1/completions` | Gateway bearer key | Continue one raw text prompt using the same model catalog as chat |
| `POST /v1/embeddings` | Gateway bearer key | Embed one text or a batch of texts using an embedding model |
| `GET /` | Disabled by default. Requires a separate operator password unless explicitly made public | Review aggregate usage history |
| `GET /healthz` | Internal only | Check that the gateway is running |

Deny all other operations by default. Keep the gateway stateless unless the operator enables local usage history. Only then retain operational metadata for each authenticated API call: completion time, matched route, routed public model ID, status and outcome, streaming flag, reported token counts, duration, time to first output and whether the call started a session. Never store client identifiers, addresses, credentials, raw URLs, headers or inference content. Send no metrics or telemetry elsewhere.

On every successful startup, print one stdout summary listing each server’s hostname, available models and the last two characters of its upstream API key. Mask keys of two characters or fewer completely. Treat startup output as private.

For local debugging, allow one stdout summary per request: method, matched route or `unmatched`, status and time to response headers. Only routed chat and text completions may also include the escaped catalog model ID and a fixed backend label.

The startup hostname and key suffix are the only exceptions to the ban on logging addresses and credentials. Keep both out of request logs, errors and client responses. Never log any part of the gateway key, raw URLs, queries, headers, payloads or raw errors.

The gateway currently supports local use with one client key for all `/v1` routes. Keep the host port on loopback, including when running in Docker. Making the dashboard public does not change network access. Separate client keys, internal health checks and public API hosting remain future work.

## Direction and non-goals

Specialize in the OpenAI model discovery, chat, Responses, text completion and text embedding features that oMLX supports. Leave prompt formatting to clients, including fill-in-the-middle markers for inline code completion. Use real coding-agent workflows to judge compatibility. Expand the public API only when a concrete client need justifies it.

The initial scope excludes other providers and protocols, full OpenAI API coverage, automatic model selection, model management, administration APIs, per-key accounting, quotas, and permission tiers.

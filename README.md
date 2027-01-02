# ![oMLX Gateway: One endpoint. All your models.](.github/omlx-gateway-header.png)

[![CI](https://github.com/st3fan/omlx-gateway/actions/workflows/ci.yml/badge.svg?branch=main&event=push)](https://github.com/st3fan/omlx-gateway/actions/workflows/ci.yml)

Use one OpenAI-compatible endpoint for model discovery, chat, [Responses](#responses), text completions and [text embeddings](#text-embeddings) across your [oMLX](https://github.com/jundot/omlx) servers. **For local use only. Do not expose the gateway publicly.**

## Configuring OpenCode

Add this provider to `opencode.json`:

```json
{
  "$schema": "https://opencode.ai/config.json",
  "providers": {
    "local": {
      "name": "Local LLM",
      "package": "@opencode/ai/providers/openai-compatible",
      "settings": {
        "baseURL": "{env:OMLX_GATEWAY_BASE_URL}",
        "apiKey": "{env:OMLX_GATEWAY_API_KEY}"
      },
      "discovery": { "format": "openai" }
    }
  }
}
```

Once the [gateway is running](#configuration), open a separate terminal. Use the same `GATEWAY_API_KEY` you chose below. Keep the oMLX server keys out of OpenCode.

```sh
export OMLX_GATEWAY_BASE_URL=http://127.0.0.1:8080/v1
export OMLX_GATEWAY_API_KEY='replace-with-your-gateway-key'
opencode
```

## Configuration

The gateway is configured with environment variables. [Generate and store a gateway key](#managing-api-keys), replace the example URLs and keys, then run **one** of the commands below in the same shell. Load real keys from your secret store rather than typing them into shell history.

```sh
export GATEWAY_API_KEY='replace-with-a-strong-independent-key'

export OMLX1_ENDPOINT=http://127.0.0.1:8000
export OMLX1_API_KEY='replace-with-first-omlx-key'
export OMLX1_PREFIX=MacBookPro

export OMLX2_ENDPOINT=https://studio.example.com
export OMLX2_API_KEY='replace-with-second-omlx-key'
export OMLX2_PREFIX=MacStudio
```

| Variable | Required | Value |
| --- | --- | --- |
| `GATEWAY_API_KEY` | Yes | Client bearer key. At least 32 characters and a zxcvbn score of 4/4. Never reuse an oMLX key. |
| `OMLX<N>_ENDPOINT` | Per server | HTTP(S) origin with optional port, **without** `/v1`. Use HTTPS for remote servers. |
| `OMLX<N>_API_KEY` | Per server | That server’s inference key. |
| `OMLX<N>_ALLOW_HTTP` | No | `false` by default. Set `true` to allow plaintext HTTP to any address for this server only. |
| `OMLX<N>_PREFIX` | For multiple servers | Distinct nonempty case-sensitive label per server: ASCII letters, digits, `-`, `_` or `.`. Only a single server may omit it to keep original IDs. |
| `GATEWAY_BIND_ADDR` | No | `IP:port`. Defaults to `127.0.0.1:8080` locally and `0.0.0.0:8080` inside Docker. |
| `GATEWAY_USAGE_DIR` | No | Existing private writable directory for [SQLite call history](#model-usage). Requires a dashboard password or explicit public access. |
| `GATEWAY_DASHBOARD_PASSWORD` | No | Separate operator password. Same strength requirements as `GATEWAY_API_KEY`. Requires `GATEWAY_USAGE_DIR`. |
| `GATEWAY_DASHBOARD_PUBLIC` | No | `false` by default. Set `true` to allow [anonymous dashboard access](#public-dashboard) with `GATEWAY_USAGE_DIR` and no dashboard password. |

Number servers from `1` without gaps. For one server, omit the `OMLX2_` variables. For more, repeat the pattern and pass the additional variables to Docker or Compose.

By default, HTTP works only on loopback, private IPv4 networks (`10.0.0.0/8`, `172.16.0.0/12`, `192.168.0.0/16`) and IPv6 unique local networks (`fc00::/7`). The gateway checks literal addresses and every new DNS lookup, including the startup fetch of `/v1/models`. If any answer falls outside those ranges, the gateway refuses the connection.

**HTTP exposes the upstream key, prompts and responses to anyone who can observe the connection.** Prefer HTTPS. Only set `OMLX2_ALLOW_HTTP=true`, for example, if you accept that risk for server 2.

If both servers offer `Qwen3-8B`, the example gives you `MacBookPro/Qwen3-8B` and `MacStudio/Qwen3-8B`. Discovery excludes duplicate public IDs, including duplicate advertisements within one server.

The gateway checks all servers in parallel at startup and on each authenticated `GET /v1/models`. Lists are always live, never cached or partial. If any server fails discovery, startup fails or that list request returns `502`.

Inference does not fetch catalogs or require a prior list call. Chat, text completions, Responses and embeddings route by the exact configured prefix. The gateway strips only that prefix and `/`, preserving the rest of the ID, including embedded slashes. A single unprefixed server receives the whole ID. Missing or unknown required prefixes and empty suffixes are rejected locally. Only the selected server receives inference, with no retries or failover. Once startup succeeds, an unavailable server or a failed list does not block inference on another server. Restart after changing environment variables.

**Disable oMLX's `model_fallback` setting when exact model selection matters.** oMLX, not the gateway, checks model existence, aliases and endpoint capability. It may resolve nonexact names or silently run its default LLM when fallback is enabled. An ID absent from discovery can still be sent upstream; a rewritten response ID identifies what the client requested, not proof of which model ran. Upstream `404` and other allowed client errors retain their status with sanitized bodies; upstream authentication failures, server errors and timeouts remain private.

### Migrating existing multi-server configurations

Before upgrading, assign every server a distinct valid `OMLX<N>_PREFIX`, as in the example above. Update all client model IDs, including explicitly configured chat, text, Responses and embedding IDs, from `original-id` to `prefix/original-id`. Recreate containers with the new environment and refresh client discovery. Unprefixed, mixed prefixed/unprefixed and duplicate-prefix multi-server configurations now fail validation before network access. A single server can remain unprefixed. Changing public IDs creates separate usage histories; existing history is not renamed or merged.

**Redact startup logs before sharing.** They list model IDs, server hostnames and the last two characters of each upstream key. Keys of two characters or fewer stay fully masked.

## Responses

`POST /v1/responses` goes directly to the selected oMLX server's Responses API. Use a chat model ID from `GET /v1/models`, including its prefix if configured. The gateway passes through instructions, input items, tools and structured output schemas. Set `stream=True` to receive server-sent events instead of a single JSON reply.

**Send `store=False` for sensitive input.** The gateway keeps no conversation state and forwards `store` exactly as sent. If you omit it, [oMLX v0.8.9 stores responses by default](https://github.com/jundot/omlx/blob/v0.8.9/omlx/server.py#L9045-L9056). The gateway's `Cache-Control: no-store` header only controls HTTP caching.

With the [client environment](#configuring-opencode) set and the OpenAI Python SDK installed, replace `MacStudio/Qwen3-8B` with your model ID:

```python
import os
from openai import OpenAI

client = OpenAI(
    base_url=os.environ["OMLX_GATEWAY_BASE_URL"],
    api_key=os.environ["OMLX_GATEWAY_API_KEY"],
)
reply = client.responses.create(
    model="MacStudio/Qwen3-8B",
    input="Reply with a JSON object with ok set to true.",
    store=False,
    text={"format": {
        "type": "json_schema", "name": "check", "strict": True,
        "schema": {
            "type": "object", "properties": {"ok": {"type": "boolean"}},
            "required": ["ok"], "additionalProperties": False,
        },
    }},
)
print(reply.output_text)
```

To continue a stored response, use a `model` that still routes to the server holding `previous_response_id`. The gateway never searches other servers for that ID. It supports creation only, with no lookup, deletion or background job management.

Requests, JSON replies and individual stream events each have a 4 MiB limit. A valid `incomplete` response can contain partial output. If the stream closes without `response.completed` or `response.incomplete`, treat it as a failure.

## Text embeddings

Point your indexer at the same `/v1` base URL and use the same gateway key as your chat client. Set the model ID explicitly. Look for `embedding:` in the private startup summary and use the full ID, including any server prefix. `GET /v1/models` lists only chat models to keep embedding models out of chat pickers. Clients that require automatic embedding discovery cannot use this route.

With the [client environment](#configuring-opencode) set, replace `MacStudio/embed` with your embedding ID:

```sh
curl --fail-with-body "$OMLX_GATEWAY_BASE_URL/embeddings" \
  -H "Authorization: Bearer $OMLX_GATEWAY_API_KEY" \
  -H 'Content-Type: application/json' \
  -d '{"model":"MacStudio/embed","input":["first snippet","second snippet"],"encoding_format":"float"}'
```

`POST /v1/embeddings` requires `model` and `input` (one string or an array of 1 to 64 strings). Optional fields are `encoding_format` (`float` by default or `base64`), `dimensions` (a positive integer) and `truncation` (a boolean). The gateway rejects duplicate fields, token arrays, media, `max_length`, `items`, `stream` and all other parameters. It stores no vectors or index.

To ask oMLX to keep the end of each input, add `"truncation": false` to the request above. This oMLX extension requires gateway v0.6.0 or later. Unlike the Responses API's `"auto"` or `"disabled"`, it takes `true` or `false`. The gateway forwards the flag unchanged and leaves it out if you omit it. [oMLX v0.8.9 defaults to `true`](https://github.com/jundot/omlx/blob/v0.8.9/omlx/api/embedding_models.py#L86-L89).

Keep inputs within the model's context window. Disabling truncation can increase memory use, and some model processors still clip text. Do not rely on a specific HTTP error for oversized inputs.

Both request and response bodies are limited to 4 MiB. A large batch of high-dimensional vectors can exceed the response limit even for short inputs. Try a smaller batch if you get `413` for an oversized request or `502` for an oversized reply.

## Managing API keys

Generate a key once with `openssl rand -hex 32` in a private terminal. Store the 64 hex characters (256 random bits) in a password manager or secret store. Keep keys out of source control, shell history, logs and shared terminal output. Use a separate inference key from each oMLX server.

**Before upgrading**, replace any weak gateway key. Startup requires at least 32 visible ASCII characters without commas or spaces, rejects the example key and requires the highest [zxcvbn](https://docs.rs/zxcvbn/) score. This screens for predictable patterns but cannot verify random generation. The length and score checks do not apply to oMLX keys.

Rotate keys every 90 days or sooner if the issuer requires it. **If you suspect exposure, revoke immediately.** Stop the gateway for a compromised client key or revoke a compromised upstream key at its issuer, even if this interrupts service.

1. For a gateway rotation, generate a new key and update `GATEWAY_API_KEY` and every client's `OMLX_GATEWAY_API_KEY`. All clients share one key. To revoke one client's access, give the replacement only to the remaining clients.
2. For an upstream rotation, issue a replacement on that oMLX server and update its `OMLX<N>_API_KEY`. Keep it out of clients.
3. Restart the gateway with the updated environment or recreate the container (`docker compose up -d --force-recreate`). Restart affected clients. A plain container restart keeps the old environment.
4. Verify `GET /v1/models` returns `200` with the current gateway key and `401` with a retired gateway key. For a planned upstream rotation, revoke the old key on oMLX and verify discovery still works. Remove retired copies from secret stores.

## Model usage

By default the gateway keeps no usage history and `/` returns `404`. To enable the homepage, choose [password protection](#private-dashboard) or [public access](#public-dashboard). Both modes use the same history and require a writable directory.

The top-left header links to the running image’s GitHub release and commit. `develop` images show only the short commit. Builds without an embedded revision omit the line. These details are also visible on public dashboards. The page contacts GitHub only when you follow a link.

For a local build, set the directory before starting the gateway:

```sh
export GATEWAY_USAGE_DIR="$HOME/.omlx-gateway-usage"
mkdir -p -m 700 "$GATEWAY_USAGE_DIR"
```

### Private dashboard

Load `GATEWAY_DASHBOARD_PASSWORD` from your secret store. Generate a separate password with `openssl rand -hex 32`. Never reuse the gateway or upstream keys.

For Docker, use gateway v0.7.0 or later. To enable the dashboard with the [Compose example](#running-from-docker-compose), save the following as `compose.override.yaml` next to `compose.yaml`, then run `docker compose up -d`:

```yaml
services:
  gateway:
    environment:
      GATEWAY_USAGE_DIR: /usage
      GATEWAY_DASHBOARD_PASSWORD: ${GATEWAY_DASHBOARD_PASSWORD:?set the dashboard password}
    volumes:
      - usage:/usage
volumes:
  usage:
```

For `docker run`, add `-e GATEWAY_DASHBOARD_PASSWORD -e GATEWAY_USAGE_DIR=/usage -v omlx-usage:/usage` before the image name. Keep the root filesystem read-only. A fresh named volume inherits the image directory's non-root ownership (UID 65532). A bind mount must already be writable by that user.

Open `http://127.0.0.1:8080/` and sign in as `operator` with the dashboard password. Keep the port on loopback. **HTTP Basic does not encrypt the password.** Do not put it in a URL or expose this page at a public proxy. Inference clients continue to use their bearer key.

### Public dashboard

**Anyone who can reach `GET /` can see the entire aggregate history**, including model IDs, prefixes, activity times and usage totals for current and past models. The flag does not change the listening address or open a port. Keep the host port on loopback. If you share the page through a proxy, forward only `GET /` and limit request rates. Every `/v1` route still requires a gateway bearer key.

Set `GATEWAY_DASHBOARD_PUBLIC=true` and **remove** `GATEWAY_DASHBOARD_PASSWORD`. An empty password still counts as set. The gateway rejects conflicting settings, missing directories and flag values other than `true` or `false`.

For Docker, use gateway v0.8.0 or later. Save the following as `compose.override.yaml` next to the [Compose example](#running-from-docker-compose), replacing any private dashboard override, then run `docker compose up -d`:

```yaml
services:
  gateway:
    environment:
      GATEWAY_USAGE_DIR: /usage
      GATEWAY_DASHBOARD_PUBLIC: "true"
    volumes:
      - usage:/usage
volumes:
  usage:
```

To restore the login, replace `GATEWAY_DASHBOARD_PUBLIC` with the password setting from the private example and run `docker compose up -d`. Keep the same project and volume to retain history.

### Reading the charts

Select a metric, model or period. **Last hour** shows one bar per minute. **Last 24 hours** and **Last 7 days** show one bar per hour. These windows end when you load the page. Longer ranges use UTC calendar days. Select a bar or day to see each model’s share. Reload to refresh. Each exact public ID has its own history, even after removal from discovery.

Only exact, unique, endpoint-compatible IDs verified at startup or the latest successful complete discovery receive model attribution in history and request logs. Other calls keep their model unset, even on success, and do not appear in the charts. Newly added models work immediately, but require a successful `GET /v1/models` or restart for future attribution. Failed discovery leaves prior attribution intact; it never supplies cached list responses or controls routing. Attribution identifies the advertised ID requested, not proof of the model oMLX ran.

- A session starts on the first successful inference after startup or after 30 minutes without a success for that ID. Clients share this estimate. Midnight does not split a session.
- Each successful inference counts once at completion. This includes an embedding batch and a valid `incomplete` Responses result. Streams must finish cleanly with `[DONE]` for chat or text, or a terminal Responses event. Discovery, errors and interrupted streams have history rows but do not count toward model totals.
- If an unprefixed chat reply or one of its stream events exceeds the 4 MiB inspection limit, the gateway passes it through, records the call as `unverified` and excludes it from the charts.
- Tokens come from oMLX. `*` means only some requests reported a total. `—` means none did. A reported zero counts as zero. The gateway cannot reconstruct missing historical counts.

### Streaming token counts

Starting with v0.9.0, the gateway automatically requests usage from oMLX for streamed chat and text completions when history is enabled. No extra setting is needed. If your client sends `"stream_options": {"include_usage": true}`, it receives the final usage event before `[DONE]`. If it omits the option or sets it to `false`, the gateway records the counts and removes that extra event from the client stream. With history disabled, the gateway leaves the option alone.

Earlier versions could miss reports that include both `prompt_tokens`/`completion_tokens` and `input_tokens`/`output_tokens`. The gateway now accepts both pairs and counts them once.

A server can still omit usage. To check all-time coverage locally, open `usage.db` read-only with SQLite and run the following query (`streaming` is `1` for streams and `0` for JSON replies):

```sql
SELECT endpoint, streaming, count(*) AS requests, count(*) - count(total_tokens) AS missing
FROM calls
WHERE outcome = 'success' AND model IS NOT NULL
GROUP BY endpoint, streaming;
```

### What the gateway stores

SQLite is bundled into the executable. Use a dedicated private directory for one gateway at a time. The `calls` table in `usage.db` keeps **one row per authenticated call to a known API route, indefinitely**. The database grows with traffic. Unset `GATEWAY_USAGE_DIR`, `GATEWAY_DASHBOARD_PASSWORD` and `GATEWAY_DASHBOARD_PUBLIC` to stop collecting without deleting history. The gateway leaves daily JSON files from earlier development builds untouched and does not import them.

Each row contains the UTC completion time (Unix milliseconds), matched endpoint, attributed public model ID if verified, HTTP status if available, outcome, whether the reply streamed, reported input, output and total tokens, elapsed milliseconds and a session-start flag. `first_token_ms` measures time from authentication to the first observed nonempty streamed text, reasoning or tool-argument delta. It is `NULL` when the gateway cannot observe it, including for non-streaming replies. An interrupted stream can have HTTP status `200`.

The database excludes homepage visits, authentication failures and internal discovery probes. It stores no prompts, replies, vectors, unrecognized model strings, raw URLs, credentials, IP addresses or client identifiers. Only aggregates reach the browser.

The gateway refuses to start with partial configuration or an unusable database. If a write fails later, inference continues. The homepage warns that totals may be incomplete. The gateway retries on the next authenticated API call and holds up to 1,024 pending rows in memory. Older pending rows are lost on overflow, and restarting before recovery loses any pending rows.

## Running Locally

Install [stable Rust and Cargo](https://rustup.rs/). From the repository root:

```sh
cargo run --release --locked
```

## Running in Docker

Starting with v0.9.0, gateway images support **Linux x86-64 (`linux/amd64`) only**. If you run the gateway on ARM64, pin `:0.8.0` instead of `:latest` or `:develop` until you move it to an x86-64 host. Version 0.8.0 is the last release with a native ARM64 image.

**Upgrading from v0.4.0:** Check your [gateway key](#managing-api-keys) and [upstream URLs](#configuration) before restarting. Weak gateway keys now prevent startup. For servers outside the allowed private networks, switch to HTTPS.

Your oMLX servers can stay on their Macs. In the [configuration](#configuration), use an address the container can reach over your private network for each server. Inside the container, `127.0.0.1` points to the gateway itself. For example:

```sh
export OMLX1_ENDPOINT=https://macbook.example.com
```

Keep the published port on loopback and use a trusted Docker network.

```sh
docker run --platform linux/amd64 --rm --read-only --cap-drop=ALL -p 127.0.0.1:8080:8080 \
  -e GATEWAY_API_KEY \
  -e OMLX1_ENDPOINT -e OMLX1_API_KEY -e OMLX1_PREFIX -e OMLX1_ALLOW_HTTP \
  -e OMLX2_ENDPOINT -e OMLX2_API_KEY -e OMLX2_PREFIX -e OMLX2_ALLOW_HTTP \
  ghcr.io/st3fan/omlx-gateway:0.10.0
```

## Running from Docker Compose

Use the same exports as [Docker](#running-in-docker). Save this as `compose.yaml`:

```yaml
services:
  gateway:
    image: ghcr.io/st3fan/omlx-gateway:0.10.0
    platform: linux/amd64
    read_only: true
    cap_drop: [ALL]
    ports:
      - "127.0.0.1:8080:8080"
    environment:
      - GATEWAY_API_KEY
      - OMLX1_ENDPOINT
      - OMLX1_API_KEY
      - OMLX1_PREFIX
      - OMLX1_ALLOW_HTTP
      - OMLX2_ENDPOINT
      - OMLX2_API_KEY
      - OMLX2_PREFIX
      - OMLX2_ALLOW_HTTP
```

```sh
docker compose up -d
docker compose logs gateway
```

See [image tags](TECHNOLOGY.md#packaging-and-distribution) and [testing](TECHNOLOGY.md#testing-strategy).

## Disclaimer

I wrote oMLX Gateway for my own setup using my [Agentic SDLC process](https://github.com/st3fan/sdlc-skill). I took great care to keep the quality high and follow best practices for coding, security, CI/CD and hosting.

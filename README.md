# ![oMLX Gateway: One endpoint. All your models.](.github/omlx-gateway-header.png)

[![CI](https://github.com/st3fan/omlx-gateway/actions/workflows/ci.yml/badge.svg?branch=main&event=push)](https://github.com/st3fan/omlx-gateway/actions/workflows/ci.yml)

Use one OpenAI-compatible base URL for one or more oMLX servers. Change only `model` to switch servers. The gateway is for local testing. **Do not expose it publicly.**

## Run locally

Set `GATEWAY_API_KEY` and one pair of environment variables per server. Replace `N` with consecutive numbers starting at 1. No configuration file or server count is needed.

| Variable | Value |
| --- | --- |
| `OMLX<N>_ENDPOINT` | Server origin including scheme and optional port, without `/v1`. Use HTTPS for remote servers. |
| `OMLX<N>_API_KEY` | That server's inference key |
| `OMLX<N>_PREFIX` | Optional public label for this server's models, such as `MacBookPro`. Omit it to keep the original IDs. |
| `GATEWAY_API_KEY` | A strong, independent bearer key for the client. Do not reuse an upstream key. |

Start with `OMLX1_ENDPOINT` and `OMLX1_API_KEY`. Existing two-server setups work unchanged. To add a third server, set `OMLX3_ENDPOINT` and `OMLX3_API_KEY` and restart. If you remove a server, renumber the remaining pairs to close any gap.

The gateway rejects gaps, incomplete pairs and empty values before contacting any server. It fetches all catalogs concurrently and starts listening only if every lookup succeeds. Restart after changing servers, models, aliases, prefixes or keys.

On every successful startup, the gateway prints each server’s hostname, masked upstream key (last two characters only), and routable model IDs. It masks keys of two characters or fewer completely. Redact the startup summary before sharing logs.

### Distinguish models by server

If two servers offer `Qwen3-8B`, give each a prefix to select them separately:

```sh
export OMLX1_PREFIX=MacBookPro
export OMLX2_PREFIX=Studio
```

Clients now choose `MacBookPro/Qwen3-8B` or `Studio/Qwen3-8B`. Leave `OMLX2_PREFIX` unset to keep `Qwen3-8B` on the second server. The gateway adds the slash and keeps the entire original ID or alias, including any slashes it contains. Update saved model selections when you change a prefix.

Prefixes are case-sensitive. Use one or more ASCII letters, digits, hyphens, underscores or dots. Choose public labels: clients and anyone reading stdout can see them.

### Docker

Use the development image from `main` on Linux AMD64 or ARM64. The `0.1.0` release requires exactly two servers and does not support prefixes. Each upstream URL must work from inside the container. On Docker Desktop, use `host.docker.internal` for a server on the host instead of `127.0.0.1`.

This example passes two pairs. For one server, omit the `OMLX2` line. For a third, add `-e OMLX3_ENDPOINT -e OMLX3_API_KEY` before the image name.

```sh
docker run --rm --read-only --cap-drop=ALL -p 127.0.0.1:8080:8080 \
  -e GATEWAY_API_KEY \
  -e OMLX1_ENDPOINT -e OMLX1_API_KEY -e OMLX1_PREFIX \
  -e OMLX2_ENDPOINT -e OMLX2_API_KEY -e OMLX2_PREFIX \
  ghcr.io/st3fan/omlx-gateway:develop
```

The image sets `GATEWAY_BIND_ADDR=0.0.0.0:8080` inside the container. Keep the host port on loopback as shown. Other containers on the same Docker network can still reach the gateway, so use a trusted network.

### From source

Install stable Rust and Cargo, then run `cargo run --release`. The native executable defaults to `127.0.0.1:8080`. Set `GATEWAY_BIND_ADDR` to another loopback `IP:port` if needed.

## CI and image tags

Every pull request builds and tests the gateway and Docker image on both architectures against local mock oMLX servers. CI uses synthetic responses and never needs live server credentials.

| Event | Tags published to `ghcr.io/st3fan/omlx-gateway` after checks pass |
| --- | --- |
| Pull request | None |
| Push to `main` | `develop` only |
| Publish a stable GitHub Release, e.g. `v0.2.0` or `0.2.0` | `0.2.0` and `latest`, both pointing to the same image |

Drafts, prereleases and Git tag pushes alone do not publish images.

## Switch models

Point an OpenAI Chat Completions client at `http://127.0.0.1:8080/v1` with the gateway key. Or use `curl` and `jq` in another shell with only `GATEWAY_API_KEY` set. Replace the example IDs below with one or more IDs from the list.

```sh
base=http://127.0.0.1:8080/v1
auth() { printf 'Authorization: Bearer %s\n' "$GATEWAY_API_KEY"; }
auth | curl -fsS -H @- "$base/models" | jq -r '.data[].id'

for model in small-model-id big-model-id; do
  body=$(jq -nc --arg model "$model" '{model:$model, messages:[{role:"user",content:"Say hello"}], max_tokens:32}')
  auth | curl -fsS -H @- --json "$body" "$base/chat/completions" | jq '.choices[0].message'
done
```

Only `GET /v1/models` and `POST /v1/chat/completions` are available. Use the exact `llm` or `vlm` ID from the gateway catalog. If two IDs still match after applying prefixes, the gateway omits them and rejects requests for that ID. It never tries another server on failure.

Chat requests must be JSON objects up to 4 MiB with exactly one top-level `model` field. Set `stream` to `true` for server-sent events. Without a prefix, the gateway forwards request and response bodies unchanged.

With a prefix, the gateway sends the original ID to oMLX and restores the selected ID in the reply and each streamed event that includes `model`. Only the top-level `model` value changes. Tool calls, message content and oMLX extensions stay intact. The gateway limits each upstream JSON reply or individual stream event to 4 MiB on these routes.

Stdout shows the method, route, status, and milliseconds to response headers. Routed chats also show the model ID and the numbered backend label, such as `omlx3`. This timing excludes the rest of the stream. Treat model names as visible to anyone who can read stdout.

Run `cargo test` for the offline suite. The [testing strategy](TECHNOLOGY.md#testing-strategy) describes the separate opt-in live checks.

## Configuring OpenCode

Add this provider to `opencode.json`. OpenCode discovers the models from all configured servers through `GET /v1/models`. Open `/models` and search for `Qwen3` to see both `MacBookPro/Qwen3-8B` and `Studio/Qwen3-8B` under **Local LLM** in the example above.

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
      "discovery": {
        "format": "openai"
      }
    }
  }
}
```

Set these variables in the shell where you start OpenCode. Replace the example URL with your gateway's base URL, including `/v1` (`http://127.0.0.1:8080/v1` for local testing). Set `OMLX_GATEWAY_API_KEY` to the gateway's `GATEWAY_API_KEY`. Keep all upstream keys on the gateway.

```sh
export OMLX_GATEWAY_BASE_URL=https://your.gateway.her/v1
export OMLX_GATEWAY_API_KEY=your-api-key-here
```

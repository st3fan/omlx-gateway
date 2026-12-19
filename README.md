# ![oMLX Gateway: One endpoint. All your models.](.github/omlx-gateway-header.png)

Use one OpenAI-compatible base URL for two oMLX servers. Change only `model` to switch servers. Version 0.1.0 listens on loopback for local testing. **Do not expose it publicly.**

## Run locally

Install stable Rust and Cargo. Set these five environment variables privately before starting the gateway:

| Variable | Value |
| --- | --- |
| `OMLX1_ENDPOINT`, `OMLX2_ENDPOINT` | Server origins including scheme and optional port, without `/v1`. Use HTTPS for remote servers. |
| `OMLX1_API_KEY`, `OMLX2_API_KEY` | Each server's own inference key |
| `GATEWAY_API_KEY` | A strong, independent bearer key for the client. Do not reuse an upstream key. |

Run `cargo run --release`. The gateway fetches both catalogs before listening on `127.0.0.1:8080`. If either lookup fails, startup stops. Restart after changing models, aliases or keys.

## Switch models

Point an OpenAI Chat Completions client at `http://127.0.0.1:8080/v1` with the gateway key. Or use `curl` and `jq` in another shell with only `GATEWAY_API_KEY` set. Pick one ID from each server in the list and replace the two example IDs below.

```sh
base=http://127.0.0.1:8080/v1
auth() { printf 'Authorization: Bearer %s\n' "$GATEWAY_API_KEY"; }
auth | curl -fsS -H @- "$base/models" | jq -r '.data[].id'

for model in small-model-id big-model-id; do
  body=$(jq -nc --arg model "$model" '{model:$model, messages:[{role:"user",content:"Say hello"}], max_tokens:32}')
  auth | curl -fsS -H @- --json "$body" "$base/chat/completions" | jq '.choices[0].message'
done
```

Only `GET /v1/models` and `POST /v1/chat/completions` are available. The catalog keeps the exact `llm` and `vlm` IDs and aliases that oMLX advertises. Duplicate IDs are unavailable until you make them unique and restart. The gateway never tries another server on failure.

Chat requests must be JSON objects up to 4 MiB with exactly one top-level `model` field. The gateway forwards the original bytes, including tool calls and oMLX extensions. Set `stream` to `true` for server-sent events.

Stdout shows the method, route, status, and milliseconds to response headers. Routed chats also show the model ID and `omlx1` or `omlx2`. This timing excludes the rest of the stream. Treat model names as visible to anyone who can read stdout.

Run `cargo test` for the offline suite. The [testing strategy](TECHNOLOGY.md#testing-strategy) describes the separate opt-in live checks.

## Configuring OpenCode

Add this provider to `opencode.json`. OpenCode discovers the models from both servers through `GET /v1/models` and lists them under **Local LLM**.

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

Set these variables in the shell where you start OpenCode. Replace the example URL with your gateway's base URL, including `/v1` (`http://127.0.0.1:8080/v1` for local testing). Set `OMLX_GATEWAY_API_KEY` to the gateway's `GATEWAY_API_KEY`. Keep both upstream keys on the gateway.

```sh
export OMLX_GATEWAY_BASE_URL=https://your.gateway.her/v1
export OMLX_GATEWAY_API_KEY=your-api-key-here
```

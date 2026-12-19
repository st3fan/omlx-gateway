# ![oMLX Gateway: One endpoint. All your models.](.github/omlx-gateway-header.png)

[![CI](https://github.com/st3fan/omlx-gateway/actions/workflows/ci.yml/badge.svg?branch=main&event=push)](https://github.com/st3fan/omlx-gateway/actions/workflows/ci.yml)

Use one OpenAI-compatible endpoint for model discovery, chat and [text completions](#text-completions) across your [oMLX](https://github.com/jundot/omlx) servers. **For local use only. Do not expose the gateway publicly.**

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

Open `/models` and search for a prefix like `MacBookPro` under **Local LLM**.

## Configuration

The gateway is configured with environment variables. Replace the example URLs and keys, then run **one** of the commands below in the same shell.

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
| `GATEWAY_API_KEY` | Yes | Client bearer key. Never reuse an oMLX key. |
| `OMLX<N>_ENDPOINT` | Per server | HTTP(S) origin with optional port, **without** `/v1`. Use HTTPS for remote servers. |
| `OMLX<N>_API_KEY` | Per server | That server’s inference key. |
| `OMLX<N>_PREFIX` | No | Case-sensitive label: ASCII letters, digits, `-`, `_` or `.`. Omit to keep original IDs. |
| `GATEWAY_BIND_ADDR` | No | `IP:port`. Defaults to `127.0.0.1:8080` locally and `0.0.0.0:8080` inside Docker. |

Number servers from `1` without gaps. For one server, omit the `OMLX2_` variables. For more, repeat the pattern and pass the additional variables to Docker or Compose.

If both servers offer `Qwen3-8B`, the example gives you `MacBookPro/Qwen3-8B` and `MacStudio/Qwen3-8B`. The gateway excludes duplicate IDs. It must reach every server at startup. Restart after changing models, aliases or configuration.

**Redact startup logs before sharing.** They list model IDs, server hostnames and the last two characters of each upstream key. Keys of two characters or fewer stay fully masked.

## Running Locally

Install [stable Rust and Cargo](https://rustup.rs/). From the repository root:

```sh
cargo run --release --locked
```

## Running in Docker

The examples pin `:0.2.0` for Linux AMD64 and ARM64. Use `:develop` to try the latest build from `main`.

On Docker Desktop, use `host.docker.internal` instead of `127.0.0.1` for oMLX on the host Mac:

```sh
export OMLX1_ENDPOINT=http://host.docker.internal:8000
```

Keep the published port on loopback and use a trusted Docker network.

```sh
docker run --rm --read-only --cap-drop=ALL -p 127.0.0.1:8080:8080 \
  -e GATEWAY_API_KEY \
  -e OMLX1_ENDPOINT -e OMLX1_API_KEY -e OMLX1_PREFIX \
  -e OMLX2_ENDPOINT -e OMLX2_API_KEY -e OMLX2_PREFIX \
  ghcr.io/st3fan/omlx-gateway:0.2.0
```

## Running from Docker Compose

Use the same exports as [Docker](#running-in-docker). Save this as `compose.yaml`:

```yaml
services:
  gateway:
    image: ghcr.io/st3fan/omlx-gateway:0.2.0
    read_only: true
    cap_drop: [ALL]
    ports:
      - "127.0.0.1:8080:8080"
    environment:
      - GATEWAY_API_KEY
      - OMLX1_ENDPOINT
      - OMLX1_API_KEY
      - OMLX1_PREFIX
      - OMLX2_ENDPOINT
      - OMLX2_API_KEY
      - OMLX2_PREFIX
```

```sh
docker compose up -d
docker compose logs gateway
```

See [image tags](TECHNOLOGY.md#packaging-and-distribution) and [testing](TECHNOLOGY.md#testing-strategy).

## Text completions

`POST /v1/completions` continues a single raw string. Use a [local build](#running-locally) or the `:develop` image from `main`. The `:0.2.0` image predates this endpoint.

Use the client variables [above](#configuring-opencode) and replace `MacBookPro/Qwen3-8B` with any ID from `GET /v1/models`. Both `llm` and `vlm` models accept text prompts. Read the generated text from `choices[0].text`:

```sh
curl -sS "$OMLX_GATEWAY_BASE_URL/completions" \
  -H "Authorization: Bearer $OMLX_GATEWAY_API_KEY" \
  -H 'Content-Type: application/json' \
  -d '{"model":"MacBookPro/Qwen3-8B","prompt":"def square(x):\n    return ","max_tokens":16}'
```

To stream the text as server-sent events until `data: [DONE]`, set `stream` to `true` and disable curl buffering with `-N`:

```sh
curl -sSN "$OMLX_GATEWAY_BASE_URL/completions" \
  -H "Authorization: Bearer $OMLX_GATEWAY_API_KEY" \
  -H 'Content-Type: application/json' \
  -d '{"model":"MacBookPro/Qwen3-8B","prompt":"def square(x):\n    return ","max_tokens":16,"stream":true}'
```

The gateway forwards `prompt` and generation settings unchanged. For fill-in-the-middle, include your model’s markers and both sides of the cursor in `prompt`. The gateway rejects batches, token arrays and a separate `suffix`.

## Disclaimer

I wrote oMLX Gateway for my own setup using my [Agentic SDLC process](https://github.com/st3fan/sdlc-skill). I took great care to keep the quality high and follow best practices for coding, CI/CD and hosting.

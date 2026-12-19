# oMLX Gateway technology

## Gateway

Use stable Rust and Cargo. Serve HTTP requests with Axum on Tokio and use reqwest for the upstream connection to oMLX. Keep the gateway stateless initially so operators do not need to provision a database.

## Packaging and distribution

Build a single native executable for each target. Distribute the gateway as a multi-platform Docker image at `ghcr.io/st3fan/omlx-gateway` in GitHub Container Registry (GHCR). Support both `linux/amd64` and `linux/arm64` so Docker can select the native build on Intel, AMD, and Apple Silicon hosts.

## Hosting and deployment

Run the gateway with Docker Compose. The default deployment runs the gateway container on the same Mac as oMLX. Make the upstream oMLX URL configurable at runtime so the gateway can also run on a separate machine without rebuilding the image.

## Development checks

Use `cargo fmt --check` for formatting, `cargo clippy` for linting, and `cargo test` for automated tests.

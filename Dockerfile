FROM --platform=$BUILDPLATFORM rust:1.100.1-slim-bookworm@sha256:47145dcd375f5f2a29b245a79009b5a341c6001cf42e9bff5f5e5ab9f4abf16a AS build
ARG BUILDPLATFORM
ARG TARGETPLATFORM
RUN [ "$BUILDPLATFORM" = linux/amd64 ] && [ "$TARGETPLATFORM" = linux/amd64 ] || \
    { echo 'The gateway requires a native linux/amd64 builder and target.' >&2; exit 1; }
WORKDIR /build
COPY Cargo.toml Cargo.lock ./
COPY src/ src/
RUN mkdir -m 0700 /usage
ARG GATEWAY_REVISION
ARG GATEWAY_RELEASE_TAG
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/build/target,sharing=locked \
    CARGO_PROFILE_RELEASE_STRIP=symbols cargo build --release --locked --bin omlx-gateway && \
    cp target/release/omlx-gateway /omlx-gateway

FROM gcr.io/distroless/cc-debian12:nonroot@sha256:9dac0a79194e45a7da0158a9c6da57b217585af0786db3845d1f0ec1a0dd182f
COPY --from=build /omlx-gateway /omlx-gateway
COPY --from=build --chown=65532:65532 /usage /usage
USER 65532:65532
ENV GATEWAY_BIND_ADDR=0.0.0.0:8080
EXPOSE 8080
ENTRYPOINT ["/omlx-gateway"]

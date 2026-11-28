# syntax=docker/dockerfile:1.7
# Home Assistant add-on image (aarch64). Built by GitHub Actions on a native arm64 runner;
# never on the Home Assistant host.
ARG BUILD_FROM=ghcr.io/home-assistant/aarch64-base:3.22

# ---- 1. web UI (static assets, embedded into the binary)
FROM denoland/deno:alpine-2.9.8 AS web
WORKDIR /src/web
COPY web/package.json web/deno.json web/deno.lock ./
RUN deno install --frozen
COPY web/ ./
RUN deno task build

# ---- 2. service binary (static musl)
FROM rust:1.99-alpine3.22 AS build
RUN apk add --no-cache musl-dev
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY crates ./crates
COPY examples ./examples
COPY --from=web /src/web/dist ./web/dist
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/usr/local/cargo/git \
    --mount=type=cache,target=/src/target \
    cargo build --release --locked -p ha-thermal-service \
 && cp target/release/ha-thermal-service /ha-thermal-service

# ---- 3. runtime
FROM ${BUILD_FROM}
ARG VERSION=dev
COPY --from=build /ha-thermal-service /usr/bin/ha-thermal-service
LABEL io.hass.type="addon" io.hass.arch="aarch64" io.hass.version="${VERSION}" \
      org.opencontainers.image.source="https://github.com/haeonlamb/ha-thermal" \
      org.opencontainers.image.description="ha-thermal smart heating/cooling add-on"
ENTRYPOINT ["/usr/bin/ha-thermal-service", "--data", "/data"]

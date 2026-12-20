# Multi-stage build for veloce-relay (stateless blind E2EE UDP relay)
FROM rust:1-slim-bookworm AS builder

WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY core ./core
COPY relay ./relay
COPY cli ./cli
COPY bench ./bench

RUN cargo build --release --locked -p veloce-relay

FROM debian:bookworm-slim

LABEL org.opencontainers.image.source="https://github.com/Niloyyy/Veloce" \
      org.opencontainers.image.description="Stateless blind end-to-end encrypted UDP relay and STUN/hole-punch coordinator for Veloce" \
      org.opencontainers.image.licenses="MIT OR Apache-2.0"

RUN useradd --system --uid 10001 --no-create-home veloce
COPY --from=builder /src/target/release/veloce-relay /usr/local/bin/veloce-relay

USER veloce
ENV VELOCE_RELAY_BIND=0.0.0.0:7878
EXPOSE 7878/udp

ENTRYPOINT ["/usr/local/bin/veloce-relay"]

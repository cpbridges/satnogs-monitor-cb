FROM rust:1.93-bookworm AS build
RUN apt-get update \
    && apt-get install -y --no-install-recommends cmake libglib2.0-dev pkg-config \
    && rm -rf /var/lib/apt/lists/*

WORKDIR /src/satnogs-monitor
COPY Cargo.toml Cargo.lock ./
COPY monitor/ monitor/
COPY satnogs-db-client/ satnogs-db-client/
COPY satnogs-network-client/ satnogs-network-client/

ENV CARGO_NET_GIT_FETCH_WITH_CLI=true
RUN cargo test --locked --workspace --release \
    && cargo build --locked --release --package satnogs-monitor

FROM debian:bookworm-slim
RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates libglib2.0-0 \
    && rm -rf /var/lib/apt/lists/*

COPY --from=build /src/satnogs-monitor/target/release/satnogs-monitor /usr/local/bin/satnogs-monitor
ENTRYPOINT ["/usr/local/bin/satnogs-monitor"]

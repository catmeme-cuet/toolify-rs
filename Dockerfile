FROM rust:1.93.1-bookworm AS build
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY src ./src
RUN cargo build --release --locked

FROM debian:trixie-slim
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates && rm -rf /var/lib/apt/lists/*
COPY --from=build /src/target/release/toolify-rs /usr/local/bin/toolify-rs
COPY LICENSE NOTICE /usr/share/doc/toolify-rs/
WORKDIR /app
USER 65532:65532
EXPOSE 8000
ENTRYPOINT ["/usr/local/bin/toolify-rs"]
CMD ["--config", "/app/config.yaml"]

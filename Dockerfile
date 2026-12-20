# ---- build ----
FROM rust:1-bookworm AS build
WORKDIR /src
COPY Cargo.toml Cargo.lock build.rs ./
COPY src ./src
COPY crates ./crates
COPY tests/redis ./tests/redis
RUN cargo build --release

# ---- runtime ----
FROM debian:bookworm-slim
LABEL org.opencontainers.image.title="yasql" \
      org.opencontainers.image.description="Single-node MySQL-protocol-compatible SQL server" \
      org.opencontainers.image.licenses="MIT" \
      org.opencontainers.image.source="https://github.com/holihur/yasql"
RUN useradd --system --uid 10001 --home /data yasql \
 && mkdir -p /data && chown yasql /data
COPY --from=build /src/target/release/yasql /usr/local/bin/yasql
USER yasql
WORKDIR /data
VOLUME ["/data"]
EXPOSE 3306
STOPSIGNAL SIGTERM
# 0.0.0.0 is required inside a container; publish deliberately (-p 127.0.0.1:3306:3306).
ENTRYPOINT ["/usr/local/bin/yasql"]
CMD ["--host", "0.0.0.0", "--port", "3306", "--storage", "wal", "--data-dir", "/data"]

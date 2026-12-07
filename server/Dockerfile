# Build from the repo root: docker build -f server/Dockerfile -t burrow-server .
# Run: docker run -p 8080:8080 -v burrow:/data burrow-server
FROM rust:1-slim-bookworm AS build
WORKDIR /src
COPY . .
RUN cargo build --release --locked -p burrow-server

FROM debian:bookworm-slim
RUN useradd --system --uid 10001 --home-dir /data --shell /usr/sbin/nologin burrow \
    && mkdir /data && chown burrow:burrow /data
COPY --from=build /src/target/release/burrow-server /usr/local/bin/burrow-server
USER burrow
ENV BURROW_DB=/data/burrow.db \
    BURROW_ADDR=0.0.0.0:8080
VOLUME /data
EXPOSE 8080
CMD ["burrow-server"]

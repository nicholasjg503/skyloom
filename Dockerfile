FROM rust:1-slim-bookworm AS build
WORKDIR /src
COPY . .
RUN cargo build --release --locked -p skyloom

FROM debian:bookworm-slim
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates && rm -rf /var/lib/apt/lists/* \
 && useradd --create-home skyloom && mkdir /data && chown skyloom /data
COPY --from=build /src/target/release/skyloom /usr/local/bin/skyloom
USER skyloom
VOLUME /data
EXPOSE 8000
ENV SKYLOOM_DATA=/data SKYLOOM_LISTEN=0.0.0.0:8000
CMD ["skyloom", "serve"]

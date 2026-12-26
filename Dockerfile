FROM docker.io/library/rust:1-slim AS build
ARG TRAKT_CLIENT_ID=
ARG WETRAKR_CLIENT_ID=
ARG SIMKL_CLIENT_ID=
ARG MDBLIST_CLIENT_ID=
ENV TRAKT_CLIENT_ID=$TRAKT_CLIENT_ID WETRAKR_CLIENT_ID=$WETRAKR_CLIENT_ID SIMKL_CLIENT_ID=$SIMKL_CLIENT_ID MDBLIST_CLIENT_ID=$MDBLIST_CLIENT_ID
WORKDIR /app
COPY Cargo.toml Cargo.lock ./
COPY src ./src
COPY templates ./templates
RUN cargo build --release --locked && \
    mkdir -p /rootfs/data && chown 10001:10001 /rootfs/data && \
    cp target/release/aiotracker /rootfs/aiotracker && \
    ldd /rootfs/aiotracker | awk '/=> \// { print $3 } /^[[:space:]]*\// { print $1 }' | xargs -r cp -L --parents -t /rootfs

FROM scratch
COPY --from=build /rootfs/ /
USER 10001:10001
ENV LISTEN_ADDR=0.0.0.0:8080 DATABASE_PATH=/data/aiotracker.sqlite
EXPOSE 8080
ENTRYPOINT ["/aiotracker"]

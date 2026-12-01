# syntax=docker/dockerfile:1
# Keep the Rust version in step with rust-toolchain.toml, and the Debian
# release (trixie = 13) in step with the distroless runtime image below.
FROM rust:1.100-trixie AS chef
# cargo-chef splits the build in two: the dependencies are compiled from a recipe
# that only changes with Cargo.toml and Cargo.lock, so a code change reuses that
# layer and recompiles only this crate.
RUN cargo install cargo-chef --locked --version 0.1.78
WORKDIR /app

FROM chef AS planner
COPY Cargo.toml Cargo.lock ./
COPY src ./src
RUN cargo chef prepare --recipe-path recipe.json

FROM chef AS build
COPY --from=planner /app/recipe.json recipe.json
RUN cargo chef cook --release --locked --recipe-path recipe.json
COPY Cargo.toml Cargo.lock ./
COPY migrations ./migrations
COPY resources ./resources
COPY src ./src
RUN cargo build --release --locked
# The stack's Compose healthchecks (and this image's HEALTHCHECK) run
# `bash -ec 'exec 3<>/dev/tcp/127.0.0.1/4001 ...'` inside the container, so the runtime image
# carries bash and its one library beyond libc. Debian (and distroless) merge /lib into
# /usr/lib, so the library goes under /usr/lib. /app/logs must be writable by uid 10001.
RUN set -eu; \
    tinfo="$(ldd /usr/bin/bash | awk '/libtinfo/ { print $3 }')"; \
    target="/runtime$(dirname "$(readlink -f "$tinfo")")"; \
    mkdir -p /runtime/usr/bin "$target" /runtime/app/logs; \
    cp /usr/bin/bash /runtime/usr/bin/bash; \
    cp -L "$tinfo" "$target/$(basename "$tinfo")"; \
    cp target/release/backend-rs /runtime/app/backend; \
    chown -R 10001:10001 /runtime/app

# Runs as uid/gid 10001 in /app (the owner of existing log volumes) with the binary as PID 1.
FROM gcr.io/distroless/cc-debian13
COPY --from=build /runtime/ /
WORKDIR /app
USER 10001:10001
EXPOSE 4001 9091
HEALTHCHECK --interval=10s --timeout=5s --start-period=30s --retries=6 \
    CMD ["bash", "-ec", "exec 3<>/dev/tcp/127.0.0.1/4001; printf 'GET /actuator/health HTTP/1.0\\r\\nHost: localhost\\r\\n\\r\\n' >&3; read -r _ status _ <&3; test \"$status\" = 200"]
ENTRYPOINT ["/app/backend"]
# Compose files still pass `-Xmx384m` as the command; the binary ignores its arguments.
CMD ["-Xmx384m"]

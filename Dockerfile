# syntax=docker/dockerfile:1

# A small image for looking at a process from outside its container, for
# example from `kubectl debug` or `docker run --pid=container:NAME`. The image
# holds one static binary and nothing else: no shell, no package manager.
#
#   docker build -t memwhy .
#   docker run --rm --pid=host --cap-add SYS_PTRACE memwhy 1234
#
# Why those two flags:
#
#   --pid=host         memwhy reads /proc/PID of the process, so that process
#                      has to be visible. A container only sees its own
#                      processes unless it shares a PID namespace. Use
#                      --pid=container:NAME to look at one container only.
#   --cap-add SYS_PTRACE  /proc/PID/{maps,mem,pagemap} of another process are
#                      guarded by a ptrace access check. Inside a container
#                      root does not pass it without this capability, and
#                      Yama's ptrace_scope=1 refuses it for anyone who is not
#                      the target's parent. memwhy never calls ptrace(2); it
#                      only needs the permission that the check stands for.
#
# Add `--cap-add DAC_READ_SEARCH` as well when the container drops the default
# capabilities (`--cap-drop ALL`) and the target runs as another user: files
# under /proc/PID belong to that user. docs/kubernetes.md has the details.
#
# On Ubuntu and Debian hosts with AppArmor, docker's default profile also
# stops the container from reading a process that is not confined by that same
# profile, which includes every ordinary host process (--pid=host). The symptom
# is exit status 4 although the two flags above are present. Add
# `--security-opt apparmor=unconfined` for host processes. Reading another
# container that runs under the same default profile is expected to work
# without it, but that is not confirmed yet (CI records it).
#
# This is not --privileged, and it does not need to be.

ARG RUST_VERSION=1.85

FROM rust:${RUST_VERSION}-alpine AS build
# Alpine's Rust targets musl, so the binary is static without any flags. The
# release profile in Cargo.toml (thin LTO, stripped) applies as usual.
RUN apk add --no-cache musl-dev
WORKDIR /src
# The workspace manifest names tests/truth/harness.rs, and cargo refuses to
# load a manifest whose test file is missing, so the tests folder comes along.
COPY Cargo.toml Cargo.lock ./
COPY crates crates
COPY tests tests
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/src/target \
    cargo build --release --locked -p memwhy \
    && install -D target/release/memwhy /out/usr/local/bin/memwhy

FROM scratch
LABEL org.opencontainers.image.title="memwhy" \
      org.opencontainers.image.description="Explains where a live Linux process's memory went, without pausing it" \
      org.opencontainers.image.source="https://github.com/yagna-1/memwhy" \
      org.opencontainers.image.licenses="MIT OR Apache-2.0"
COPY --from=build /out/usr/local/bin/memwhy /usr/local/bin/memwhy
COPY LICENSE-MIT LICENSE-APACHE /licenses/
# Without a PATH the runtime falls back to its own default. Set it so that
# `kubectl debug ... -- memwhy 1` finds the binary.
ENV PATH=/usr/local/bin

# Root, on purpose. A user that is not root loses the capability added with
# --cap-add (it is not inherited across exec for a non-root user), so memwhy
# would be refused on every process but its own. The image has no shell and no
# network code, and memwhy opens /proc files read-only.
USER 0:0
ENTRYPOINT ["/usr/local/bin/memwhy"]

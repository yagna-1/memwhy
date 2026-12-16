# Changelog

All notable changes are listed here. The format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and the project
follows [Semantic Versioning](https://semver.org/).

## [Unreleased]

## [0.1.0] - Unreleased

First release. Replace "Unreleased" with the date when tagging (see `docs/RELEASING.md`).

### Added

- `memwhy PID|NAME` explains where a live Linux process's resident memory went, without pausing, signalling or attaching to it.
- Every resident byte lands in exactly one bucket, and the buckets add up to the resident size shown by `/proc/PID/pagemap`. What cannot be
  explained is reported as `unknown`.
- Each finding carries a confidence of `exact`, `estimated` or `unknown`.
- A glibc decoder (2.28 to 2.42) that reports live memory, memory held in caches and fragmentation, and predicts what `malloc_trim` would return.
- `--json` output with a versioned schema, and plain text output that starts with one sentence and gives at most three actions.
- Container and cgroup v2 limits when the process runs in a container.
- Static musl release binaries for x86_64 and aarch64 with `SHA256SUMS` and build attestations, and `scripts/install.sh`.
- A Dockerfile and `docs/kubernetes.md` for use from `kubectl debug`.

# Releasing

1. Make sure `main` is green, including the weekly `Public cases` workflow.
2. Set the version in `Cargo.toml` (`workspace.package.version` and the `memwhy-core` dependency). Run `cargo build --locked` so `Cargo.lock` agrees.
3. In `CHANGELOG.md`, change `## [X.Y.Z] - Unreleased` to `## [X.Y.Z] - YYYY-MM-DD`. These lines become the release notes, and the release
   fails if the section is missing or empty (`scripts/ci/changelog-section.sh X.Y.Z`).
4. Commit, merge to `main`, then tag that commit: `git tag -s vX.Y.Z && git push origin vX.Y.Z`.
5. The `Release` workflow checks the tag, builds static musl binaries for x86_64 and aarch64 on native runners, runs a smoke check on each,
   writes `SHA256SUMS`, attests the archives and creates the GitHub release. A tag with a `-` in it (`0.2.0-rc.1`) is marked as a pre-release.
6. Check the release: download an archive, run `sha256sum --check --ignore-missing SHA256SUMS` and
   `gh attestation verify FILE --repo yagna-1/memwhy`, and try `scripts/install.sh --version X.Y.Z` on a clean machine.
7. Publishing to crates.io is separate and manual. Open Actions, `Release`, `Run workflow`, choose the tag (not a branch) and type the
   version. The job refuses unless the input, the tag and `Cargo.toml` agree and the GitHub release exists. It publishes `memwhy-core`
   and then `memwhy`.

One-time setup: create a GitHub environment named `crates-io` with a required reviewer and put the `CARGO_REGISTRY_TOKEN` secret there only.
Restrict the token to publishing these two crates. Protect `v*` tags so only maintainers can create them.

Not in the archives yet: shell completions and a man page. The binary cannot print them; a man page kept at `docs/memwhy.1` is packaged if it exists.
The Dockerfile image is not published by the workflow; build it with `docker build -t memwhy .`.

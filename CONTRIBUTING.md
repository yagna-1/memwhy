# Contributing

Thank you for helping. memwhy has one job: say where a process's memory went, and be right. Read `docs/DESIGN.md` first; it is the contract.

## Setup

You need Linux, Rust 1.85 or newer (the minimum supported version), `gcc` for the truth programs and `jq` for the CI scripts.

    git clone https://github.com/yagna-1/memwhy
    cd memwhy
    cargo build --release
    sudo target/release/memwhy $$      # explain your own shell

Before every pull request these must pass:

    cargo fmt --all --check
    cargo clippy --workspace --all-targets --locked -- -D warnings
    cargo test --workspace --locked

Style is in `docs/DESIGN.md`: no `unwrap`, `expect`, indexing or unchecked arithmetic on bytes read from a target, every loop capped, every
allocation bounded, comments that say why. Plain English, sentence case, no hype.

## Running the truth tests

Truth tests run memwhy against small programs that count their own memory, and compare. memwhy reads processes it did not start, so the kernel
(Yama `ptrace_scope`) requires root:

    cargo test --release -p memwhy --test truth --no-run     # prints the test executable's path
    sudo env MEMWHY_BIN=$PWD/target/release/memwhy target/release/deps/truth-HASH

Without root the harness prints `SKIP` and exits 0. A skip is not a pass; CI treats it as a failure.
Useful variables are documented at the top of `tests/truth/harness.rs`: `MEMWHY_TRUTH_GLIBC` (run against another glibc install),
`MEMWHY_TRUTH_RUNS` and `MEMWHY_TRUTH_SEED`. Arguments select cases by name. Check the installer with `python3 scripts/ci/test_install.py`.
The ten public cases: `sudo python3 tests/cases/run.py --memwhy target/release/memwhy`.

**Pass marks are never loosened.** They are in `docs/DESIGN.md`. If your change misses one, report the real number and the reason in the pull
request. A test that cannot fail is worthless, so compare against an independent truth, such as the program's own count or the runtime's own
statistics. Do not skip a test or special-case a test program to get green.

## Adding a decoder

A decoder recognises one allocator or runtime and claims address ranges (`Decoder` in `crates/memwhy-core/src/decoder.rs`).

1. **Write the type.** Add `crates/memwhy-core/src/decoders/NAME/mod.rs` with a type that implements `Decoder`: `name()` (such as `"jemalloc"`),
   `detect(&Target) -> Detection` and `decode(&Target) -> Result<Decoded, DecodeError>`. Runtimes that sit on top of an allocator (Python, Go)
   use `Layer::Runtime`; allocators use the default.
2. **Detect without symbols.** `detect` returns `Absent`, or `Present` with the version and one phrase of evidence. Do not rely on debug symbols or
   on the target being unstripped. Reading goes through `Target::mem`, whose `read_exact_at` either fills the buffer or fails.
3. **Decode safely.** Return `Claim { start, len, kind, owner }` values that do not overlap each other, using the bucket kinds from the
   vocabulary in `docs/DESIGN.md` (`live`, `cached_free`, `fragmented`, `unused_top`, `allocator_overhead`, `runtime_live`, `runtime_free`).
   Check every length against its mapping, cap every walk with `Limits`, retry torn reads and report them, and return `Confidence::Estimated`
   with a reason wherever you infer instead of read.
4. **Register it.** Add one line to `builtin()` in `crates/memwhy-core/src/decoders/mod.rs`. Accounting turns your claims into resident bytes;
   you do not change it, and the sum of the buckets must still equal the resident bytes.
5. **Test against a truth.** Add synthetic-memory unit tests (see `decoders/glibc/testkit.rs`) for the layouts and for garbage and truncated memory,
   and a truth program in `tests/truth/` that counts its own memory with the allocator's own statistics. Meet the pass mark for your area in
   `docs/DESIGN.md` on every supported version, record the measured numbers in the pull request, and add a line to `CHANGELOG.md`.

## Pull requests

Small commits with short imperative subjects (`Add the jemalloc decoder`). One topic per pull request. Fill in the template, including numbers.
Report security problems privately: see `SECURITY.md`. Be kind: see `CODE_OF_CONDUCT.md`.

By contributing you agree that your work is licensed under MIT OR Apache-2.0, as the project is.

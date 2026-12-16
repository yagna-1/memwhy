# Architecture

memwhy explains where the resident memory of a live Linux process went. It reads
`/proc/PID` and nothing else: it never stops, signals or attaches to the target.

## Crates

- `memwhy-core` holds everything that is not command-line. It can be used as a library.
- `memwhy` is the command line: argument parsing, name lookup, text and JSON output, exit codes.

## How one inspection runs

`inspect(pid, options)` in `memwhy-core/src/inspect.rs`:

1. `proc::LiveProcess::open` reads `status`, `maps`, `cmdline`, opens
   `pagemap` and `mem`, and probes the executable and its libraries (ELF build id,
   symbols, libc version). A kernel thread or a zombie is refused with a clear error.
   If only `mem` is refused (Yama `ptrace_scope`, missing capability) the run goes on
   without decoders and the report says what to run to get them.
2. Every decoder in the registry is asked `detect`. Those that answer `Present` are
   run, each inside `catch_unwind`, under a time budget and a read budget.
3. Each decoder returns claims: address ranges with a bucket kind, such as "in use by
   the program" or "freed but still held". `account` turns claims into resident bytes
   by looking at the page table, and assigns every other resident page to a default
   bucket (code, other mapped files, stacks, shared memory, unknown).
4. The report is built. The buckets add up to the resident bytes exactly. This is
   checked on every run, in release builds too, and a mismatch is an error and not a
   silent rounding.

`smaps_rollup` is deliberately not read: the kernel walks every page table under the
address-space lock to produce it, which stalls the target's own `mmap` calls for
milliseconds on a large process. The resident total is cross-checked against `VmRSS`.

Swapped pages are reported separately and never added to the resident total.

## Reading a hostile process

The target's memory is untrusted input. The rules are enforced in code and by lints
(`unwrap`, `expect`, indexing and `panic` are denied workspace-wide):

- Every loop has a cap from `Limits`. Every allocation sized from target data is checked.
- `ProcMem` looks at the page table before each read and refuses pages that are swapped
  out or never touched, so that inspecting a process does not bring pages in or create
  them in the target.
- Torn reads are expected. A heap walk re-reads `top` before and after and retries.
- Lists are followed with cycle detection and are cut at the first entry that does not
  validate.
- Garbage in gives a lower confidence level and an explanation, never a panic or a hang.

## Overlap rules

Claims inside one decoder must not overlap; the earlier start wins and the repair is
reported as a warning. Between decoders, runtimes win over allocators, then registration
order decides. Whatever no decoder claims keeps its default bucket.

## The glibc decoder

`decoders/glibc/` is split by job:

| File | Job |
|---|---|
| `layout.rs` | Struct offsets for the arena (two layouts) and tcache (64 or 76 bins), size classes |
| `discover.rs` | Finds `main_arena` by shape, follows `next` to the thread arenas |
| `heap.rs` | Heap regions, merging of heaps split by madvise, the streaming chunk walk |
| `caches.rs` | Fast bins and tcache, safe-linking detected from data, cycle detection |
| `mmapped.rs` | Blocks that malloc mapped on their own |
| `reclaim.rs` | What `malloc_trim` would release |
| `assemble.rs` | Totals, per-arena and per-size-class numbers |
| `testkit.rs`, `tests.rs` | Synthetic heaps with known answers, corrupt heaps, fuzzing |

The layout is detected from the data, not from the version string, because
distributions backport changes. A chunk is in use when the next chunk's `PREV_INUSE`
bit is set; chunks in tcache or fast bins look in use and are corrected from the lists.

# Contributing

## Exit codes

| Code | Meaning |
|---|---|
| 0 | Report written. It may carry warnings. |
| 1 | Unexpected failure. The message says what to report. |
| 2 | Bad command line. |
| 3 | No such process, or it exited while being read. |
| 4 | Not allowed to read the process. The message gives the exact command to retry. |
| 5 | The name matches several processes. They are listed. |
| 6 | Kernel thread or zombie: there is no memory to explain. |

## How a decoder works

A decoder is a type that implements `memwhy_core::decoder::Decoder`:

```
fn name(&self) -> &'static str;
fn layer(&self) -> Layer { Layer::Allocator }      // Layer::Runtime for CPython, Go, the JVM
fn detect(&self, t: &Target) -> Detection;          // cheap: look at mapped libraries and symbols
fn decode(&self, t: &Target) -> Result<Decoded, DecodeError>;
```

`Target` gives the pid, the parsed mappings, `mem` (a `Memory` that reads the process),
what is known about the executable and its libraries, and the `Limits`. `decode` returns
`Decoded`: claims, `DecoderStats` for the report, a `Confidence` and notes in plain words.

## Adding one in an afternoon

1. Create `crates/memwhy-core/src/decoders/yours/mod.rs` with a unit struct that implements
   `Decoder`. Copy the shape of `glibc/mod.rs`: `detect` looks at `t.exe.libcs` or the
   mappings, `decode` finds the allocator's state, walks it with bounded reads and returns
   claims.
2. Add one line to `builtin()` in `crates/memwhy-core/src/decoders/mod.rs`:
   `Box::new(yours::YoursDecoder)`. Registration order is the tie-break between allocators.
3. Build a synthetic process in a test module the way `glibc/testkit.rs` does: a
   `FakeMemory`, a few `Mapping`s, and the structures laid out exactly as the allocator lays
   them out, so the expected totals are known. Test the corrupt cases: a size that is zero,
   a list that loops, memory that ends early. The decoder must return an error or a lower
   confidence, never panic.
4. Check against the real thing with a truth test (below) on every version you support.

Rules that reviewers will check:

- No `unwrap`, `expect`, `[]` indexing or unchecked arithmetic on bytes from the target.
- Every loop is capped from `Limits`; every allocation sized from the target is bounded.
- Claims describe resident memory only through the page table: claim address ranges, not
  byte counts. `account` does the counting.
- Say `Estimated` with a reason when something was guessed. Never round up to `Exact`.

## Writing a truth test

A truth test compares memwhy with a program that counts its own bytes. The glibc ones are
in `tests/truth/`:

- `alloc_truth.c` allocates and frees through wrappers that keep a running total. It prints
  its total on `SIGUSR2` and calls `malloc_trim` on `SIGUSR1`.
- `harness.rs` builds it with `gcc`, starts it with the parameters of a case, runs
  `memwhy --json` on it and compares. It skips with a printed reason when `gcc` is missing
  or when memwhy may not read its children.

To add a case for a new allocator, write a C or script program that reports the number the
allocator itself believes (`stats.allocated`, `sys._debugmallocstats`, `runtime/metrics`),
add a function in `harness.rs` that starts it, runs memwhy and checks the pass mark from
`docs/DESIGN.md`, and add the function to the `cases` list in `main`.

Run them with:

```
cargo test -p memwhy --test truth                    # every case, system glibc
cargo test -p memwhy --test truth -- 40 threads      # cases whose name contains "40 threads"
MEMWHY_GLIBC_LAB=/path/to/lab tests/truth/matrix.sh  # every glibc in a folder, one table
```

Never loosen a pass mark or special-case a program to get a case green. If a mark is missed,
the number and the reason belong in the pull request.

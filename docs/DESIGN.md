# memwhy design

`memwhy <pid>` answers one question: **why is this process using so much memory?**
It reads a live Linux process from outside. It never stops it, injects into it, or needs a restart or debug symbols.

## Promises (these are tested, not aspirations)
1. **Every resident byte lands in exactly one bucket.** Buckets sum to the RSS that `/proc/PID/pagemap` shows. What we cannot explain is
   shown as `unknown`, never hidden or guessed.
2. **Read only.** We open `/proc/PID/{maps,smaps_rollup,pagemap,mem,status,...}` for reading. No ptrace attach, no signals, no writes.
3. **Honest confidence.** Each finding carries `exact`, `estimated` or `unknown`. A torn read is retried, then reported.
4. **Hostile input is normal.** Target memory is untrusted bytes that change while we read. No panic, no unbounded loop, no unbounded
   allocation, whatever the bytes say. Every walk has a step cap; every length is checked against its mapping.
5. **An answer, not a dump.** The report starts with one plain sentence, then the breakdown, then at most three actions.

## Vocabulary (use these words everywhere: code, JSON, docs)
Bucket kinds (`BucketKind`, serialised in snake_case):
`live` in use by the program · `cached_free` freed, held in per-thread or per-CPU caches for reuse · `fragmented` freed, but kept resident
by the allocator between live blocks · `unused_top` never-used or trimmed-off end of a heap · `allocator_overhead` headers, metadata ·
`runtime_live`/`runtime_free` memory managed by a language runtime (Python, Go) · `code` program files and libraries · `file_mapped` other
mapped files · `shared` shared memory and tmpfs · `stack` · `anonymous` mapped directly, owner not known · `kernel` vdso and similar · `unknown`.

## Layout
One Cargo workspace. MSRV 1.85. `#![forbid(unsafe_code)]` everywhere except `memwhy-trace`.

    crates/memwhy-core    library: process access, page accounting, decoders, model, diff, advice, cgroup. No printing.
    crates/memwhy         binary: CLI, text and JSON rendering
    crates/memwhy-trace   optional (feature `trace`): eBPF recorder that names the library behind new mappings
    tests/truth           small programs that count their own memory, and the harness that compares
    docs/                 this file, user docs, JSON schema

## Core contracts (memwhy-core)

```rust
/// Where bytes come from. Live process, or a fake in tests.
pub trait Memory {
    /// Reads exactly `buf.len()` bytes at `addr`, or fails. Never partial.
    fn read_exact_at(&self, addr: u64, buf: &mut [u8]) -> Result<(), ReadError>;
}
pub struct Mapping { pub start: u64, pub end: u64, pub perms: Perms, pub offset: u64, pub inode: u64, pub path: MapPath }
pub enum MapPath { Anonymous, File(PathBuf), Heap, Stack, Special(String), Shared(String) }   // "(deleted)", memfd, /dev/shm, [anon:name] handled

/// Everything a decoder may look at. Built once per attempt.
pub struct Target<'a> { pub pid: u32, pub maps: &'a [Mapping], pub mem: &'a dyn Memory, pub exe: &'a ExeInfo, pub limits: &'a Limits }

/// A decoder recognises one allocator or runtime and claims address ranges.
pub trait Decoder {
    fn name(&self) -> &'static str;                         // "glibc", "cpython", "jemalloc", "go", ...
    fn detect(&self, t: &Target) -> Detection;              // Absent | Present { version: Option<String>, evidence: String }
    fn decode(&self, t: &Target) -> Result<Decoded, DecodeError>;
}
pub struct Decoded {
    pub claims: Vec<Claim>,        // non-overlapping within a decoder
    pub stats: DecoderStats,       // live_bytes, live_blocks, free_bytes, arenas, per-size-class table (optional), reclaimable hint
    pub confidence: Confidence,    // Exact | Estimated(reason)
    pub notes: Vec<String>,
}
pub struct Claim { pub start: u64, pub len: u64, pub kind: BucketKind, pub owner: &'static str }
```

**Accounting** (`account.rs`) turns claims into resident bytes: for each mapping read pagemap, split each resident page between the claims that
overlap it, give the remainder to the mapping's default bucket. Decoder order matters only for overlaps: runtimes (cpython, go) sit on top of
allocators (glibc, jemalloc...). If a runtime claims bytes inside an allocator's `live` block, the runtime wins for those bytes.
Overlaps are resolved deterministically and covered by property tests. Invariant checked in release builds too: sum(buckets) == resident bytes.

**Report** (`model.rs`): `Report { schema_version, tool_version, taken_at, process, rss_bytes, buckets, allocators, mappings_top, container,
findings, advice, coverage, warnings, elapsed_ms }`, all `serde` round-trippable, all sizes in bytes as integers.

**Findings and advice** (`advice.rs`) are rules over a `Report` (and optionally an older one). Each rule: id, condition, plain sentence, evidence
numbers, confidence, at most one action, and for actions a *predicted* saving where we can compute it. No rule may claim "leak" from one snapshot;
leaks need growth.

## glibc decoder: what the prototype proved (see /home/claude/spike/src/main.rs)
- Find `main_arena` in a stripped libc by shape: 254 bin pointers that are self-pointing or point into the heap, `next` linking to an arena-shaped
  address or itself, `top` inside `[heap]`. The "mostly empty bins" shortcut FAILED with 40 threads; do not reintroduce it.
- Layout: bins at arena+112 for >= 2.27; `next` = bins+254*8+16. Heaps are 64 MB aligned, linked by `heap_info.prev`.
- Free blocks in tcache and fastbins look used: walk them, unscrambling pointers for >= 2.32. glibc 2.42 changed the tcache struct: support both.
- Torn reads: re-read `top` and the region together, up to 12 tries, keep the best.
- Reclaimable by `malloc_trim`: whole pages inside free chunks after merging fastbin neighbours, plus the main heap's top.

## Pass marks
| Area | Mark |
|---|---|
| glibc live bytes vs the program's own count | within 1% on 2.28, 2.31, 2.35, 2.39, 2.42; 40 random runs; busy program worst 2% |
| reclaimable prediction vs real `malloc_trim` | within 5% |
| CPython 3.8 to 3.15 live bytes vs `sys._debugmallocstats` | within 1% |
| jemalloc 5.2.1, 5.3, 5.4 vs `stats.allocated`/`active`/`resident` | within 5% |
| Go vs `runtime/metrics` | within 5% |
| Buckets sum to resident bytes | always, exactly |
| Pause caused in target | not measurable against an idle baseline |
| Garbage or truncated memory | no panic, no hang, bounded time and memory (fuzzed) |
| Own footprint on a 1 GB target | under 1.5 s and under 300 MB, after optimisation |

## Style
Errors with `thiserror` in core and plain words plus a next step in the CLI. No `unwrap`/`expect`/indexing on data from the target.
`cargo fmt`, `clippy -D warnings`. Public items documented. Comments explain why, not what. Few dependencies, each justified in Cargo.toml.
Commit messages: short imperative subject, body only when needed.

# Public memory cases

Ten problems that real teams reported in public, rebuilt as small programs. The list was fixed on 2026-12-16, before memwhy could run any of them.

**Pass mark:** memwhy explains at least 95% of resident memory (or, for container cases, of the container's charge) in at least 8 of 10, and points at the
documented cause in at least 3 where the tools people reached for did not.

| # | Report | What was documented as the cause | memwhy must say |
|---|---|---|---|
| 1 | [Python exporter with large thread pools](https://discuss.python.org/t/memory-leak-when-using-concurrent-futures-threadpoolexecutor-with-glibc-but-possibly-not-with-jemalloc/108311) | No true leak; glibc and Python pools keep memory | Mostly freed memory held by glibc arenas and Python pools; not a leak |
| 2 | [CPython #56058: memory not returned after parsing XML](https://github.com/python/cpython/issues/56058) | Python frees it, glibc keeps it | Freed memory held by glibc, with the amount `malloc_trim` would return |
| 3 | [lance #7242: growth in repeated merge_insert](https://github.com/lance-format/lance/issues/7242) | glibc per-thread arena fragmentation | Number of arenas, fragmented share, arena cap advice |
| 4 | [media-processor #273: transcode worker keeps 1.9 GB per run](https://github.com/solidDoWant/media-processor/issues/273) | glibc holds memory freed by short-lived threads | Live memory tiny, freed memory huge |
| 5 | [Go #33376: heap idle is not released](https://github.com/golang/go/issues/33376) | Go runtime keeps or lazily frees idle heap | Go free heap resident, not live objects |
| 6 | [protobuf #10088: memory grows in the Python package](https://github.com/protocolbuffers/protobuf/issues/10088) | Native extension memory | Growth is native live memory, not Python objects |
| 7 | [Mistral: vLLM memory growth outside the heap](https://mistral.ai/news/debugging-memory-leak-in-vllm) | A library (UCX) queues mapped regions | Memory is mapped directly, and trace names the library |
| 8 | [rolldown #10985: growth with mimalloc v3](https://github.com/rolldown/rolldown/issues/10985) | mimalloc fragmentation across threads | mimalloc pages mostly free |
| 9 | [BetterUp: FastAPI growth on musl](https://build.betterup.com/chasing-a-memory-leak-in-our-async-fastapi-service-how-jemalloc-fixed-our-rss-creep/) | musl allocator keeps memory; Python heap flat | musl heap mostly free while Python objects stay small |
| 10 | [Pods killed while process memory is small](https://dev.to/florient_4262fab5463a691/why-your-pods-get-oomkilled-while-memory-looks-free-decoding-cgroups-v2-1adj) | tmpfs and page cache count towards the container limit | Container charge is tmpfs, not the process |

A rebuilt case imitates the documented mechanism. It is not the original program, and each case file says what is real and what is imitated.

# whererss: feasibility prototype

Explains where a running Linux program's memory went, from outside, without pausing it and without debug symbols.
This is a test of the hard part, not a finished tool.

## Run
    cargo build --release
    sudo ./target/release/whererss <pid>

Library naming (needs root, clang and a kernel with BPF ring buffers):

    cd own && clang -O2 -g -target bpf -c own.bpf.c -o own.o && cargo build --release
    sudo ./target/release/own <pid> <seconds>

## Tests
    gcc -O1 -w -pthread t/frag.c -o t/frag && strip t/frag
    python3 t/run.py    # six cases against a program that counts its own memory
    python3 t/many.py   # 40 fresh runs
    python3 t/busy.py   # 30 reads of a program that keeps allocating; also times gdb
    cd t && python3 pyrun.py /usr/bin/python3.12

The test scripts use /home/claude/spike paths; change them to yours.

## Results on 2026-12-16 (glibc 2.39, x86-64, 2 cores)
- Live memory: worst error 0.29% over 40 fresh runs; 0.46% to 0.57% worst over 30 reads of a busy program
- Memory that would come back after malloc_trim: within 0.6 MB of what really came back in all six cases
- Python 3.11, 3.12, 3.13: live object bytes within 400 bytes of sys._debugmallocstats()
- Longest pause seen in the target: 2.0 ms while being read, 2.9 ms when left alone, 132 ms with gdb malloc_info

## Not done
- Only one glibc version tested. No musl, jemalloc, tcmalloc, Go or Java. jemalloc shows up as "owner unknown".
- Library naming only covers memory mapped after the probe starts, and was tested on one small example.
- Not tried on a real production program, in a container, or on ARM.
- The heap layout is fixed to 64-bit glibc with 64 MB arenas. Memory swapped to disk is ignored.

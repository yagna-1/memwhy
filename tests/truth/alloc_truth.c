/*
 * A program that knows exactly how many bytes it holds.
 *
 * Every block is allocated and freed through the wrappers below, which keep a
 * running total of the size glibc really gives each block: malloc_usable_size
 * plus the 8 bytes of chunk header, or 16 when the block is mmapped. memwhy is
 * checked against that number.
 *
 * Usage: alloc_truth KEEP BUSY THREADS BLOCKS MAXSIZE BIG [ADVISE]
 *   KEEP     percent of each thread's blocks that stay allocated (0 to 100)
 *   BUSY     1 keeps every thread replacing its kept blocks with new ones of a
 *            random size after the setup, so the live total stays about the same
 *   THREADS  number of worker threads
 *   BLOCKS   blocks per thread in each of three rounds
 *   MAXSIZE  block sizes are random between 32 and 32 + MAXSIZE bytes
 *   BIG      number of extra 5 MB blocks to keep for the whole run
 *   ADVISE   1 also fills the main heap, then calls madvise with HUGEPAGE,
 *            DONTDUMP and DONTFORK on whole pages inside live blocks, which
 *            makes the kernel split heaps into many touching mappings
 *
 * Standard output: "ready" when the setup is done. Then SIGUSR2 prints
 * "live BYTES gap NANOSECONDS mean NANOSECONDS" and SIGUSR1 runs malloc_trim
 * and prints "trimmed". A 1 ms ticker thread maps, touches and unmaps one page
 * per tick; gap is the longest and mean the average time that took since the
 * last SIGUSR2, which shows whether anything held the address-space lock of
 * the process.
 */
#define _GNU_SOURCE
#include <malloc.h>
#include <pthread.h>
#include <signal.h>
#include <stdint.h>
#include <stdatomic.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <time.h>
#include <unistd.h>

static atomic_long live;
static atomic_long max_gap_ns;
static atomic_long sum_gap_ns;
static atomic_long ticks;
static atomic_int setup_done;
static volatile int running = 1;
static int keep_percent, busy, threads, blocks, max_size, big, advise;

static long chunk_size(void *p)
{
	size_t usable = malloc_usable_size(p);
	int mmapped = (((size_t *)p)[-1] & 2) != 0;
	return (long)usable + (mmapped ? 16 : 8);
}

static void *take(size_t n)
{
	void *p = malloc(n);
	if (!p)
		_exit(70);
	memset(p, 1, n);
	atomic_fetch_add(&live, chunk_size(p));
	return p;
}

static void give(void *p)
{
	atomic_fetch_sub(&live, chunk_size(p));
	free(p);
}

static void say(const char *fmt, long a, long b, long c)
{
	char buf[128];
	int n = snprintf(buf, sizeof buf, fmt, a, b, c);
	if (n > 0 && write(1, buf, (size_t)n) < 0)
		_exit(71);
}

/* Calls madvise on the whole pages inside a block, rotating through advice
 * values that give a mapping flags of its own. */
static void split_around(void *p, size_t n, int *turn)
{
	static const int advice[] = {MADV_HUGEPAGE, MADV_DONTDUMP, MADV_DONTFORK};
	uintptr_t first = ((uintptr_t)p + 4095) & ~(uintptr_t)4095;
	uintptr_t last = ((uintptr_t)p + n) & ~(uintptr_t)4095;
	if (last >= first + 4096) {
		madvise((void *)first, 4096, advice[*turn % 3]);
		(*turn)++;
	}
}

static void *worker(void *arg)
{
	unsigned seed = (unsigned)(long)arg * 7919u + 1u;
	void **v = take((size_t)blocks * sizeof *v);
	for (int round = 0; round < 3; round++) {
		for (int i = 0; i < blocks; i++)
			v[i] = take(32 + (size_t)rand_r(&seed) % (size_t)max_size);
		for (int i = 0; i < blocks; i++) {
			if (round < 2 || i % 100 >= keep_percent) {
				give(v[i]);
				v[i] = NULL;
			}
		}
	}
	if (advise) {
		int turn = 0;
		for (int i = 0; i < blocks && turn < 300; i++)
			if (v[i])
				split_around(v[i], malloc_usable_size(v[i]), &turn);
	}
	atomic_fetch_add(&setup_done, 1);
	while (running) {
		if (!busy) {
			usleep(1000);
			continue;
		}
		for (int i = 0; i < 2000; i++) {
			int k = rand_r(&seed) % blocks;
			if (!v[k])
				continue;
			give(v[k]);
			v[k] = take(32 + (size_t)rand_r(&seed) % (size_t)max_size);
		}
	}
	return NULL;
}

static void *ticker(void *arg)
{
	(void)arg;
	struct timespec nap = {0, 1000000}, a, b;
	for (;;) {
		nanosleep(&nap, NULL);
		/* Mapping, touching and unmapping a page takes the address-space
		 * lock for writing and faults a page in, so this section takes
		 * longer if anything holds the lock for long, such as a reader of
		 * this process. Only the section is timed, so that waiting for a
		 * CPU does not count as a stall caused by a reader. */
		clock_gettime(CLOCK_MONOTONIC, &a);
		void *page = mmap(NULL, 4096, PROT_READ | PROT_WRITE,
				  MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
		if (page != MAP_FAILED) {
			*(volatile char *)page = 1;
			munmap(page, 4096);
		}
		clock_gettime(CLOCK_MONOTONIC, &b);
		long gap = (b.tv_sec - a.tv_sec) * 1000000000L + (b.tv_nsec - a.tv_nsec);
		atomic_fetch_add(&sum_gap_ns, gap);
		atomic_fetch_add(&ticks, 1);
		long seen = atomic_load(&max_gap_ns);
		while (gap > seen && !atomic_compare_exchange_weak(&max_gap_ns, &seen, gap))
			;
	}
	return NULL;
}

static void on_trim(int sig)
{
	(void)sig;
	malloc_trim(0);
	if (write(1, "trimmed\n", 8) < 0)
		_exit(71);
}

static void on_show(int sig)
{
	(void)sig;
	long n = atomic_exchange(&ticks, 0);
	long sum = atomic_exchange(&sum_gap_ns, 0);
	say("live %ld gap %ld mean %ld\n", atomic_load(&live),
	    atomic_exchange(&max_gap_ns, 0), n ? sum / n : 0);
}

int main(int argc, char **argv)
{
	if (argc != 7 && argc != 8) {
		fprintf(stderr, "usage: %s KEEP BUSY THREADS BLOCKS MAXSIZE BIG [ADVISE]\n", argv[0]);
		return 64;
	}
	keep_percent = atoi(argv[1]);
	busy = atoi(argv[2]);
	threads = atoi(argv[3]);
	blocks = atoi(argv[4]);
	max_size = atoi(argv[5]);
	big = atoi(argv[6]);
	advise = argc == 8 && atoi(argv[7]) != 0;
	if (threads < 1 || blocks < 1 || max_size < 1)
		return 64;
	signal(SIGUSR1, on_trim);
	signal(SIGUSR2, on_show);
	pthread_t t;
	pthread_create(&t, NULL, ticker, NULL);
	for (long i = 0; i < threads; i++)
		pthread_create(&t, NULL, worker, (void *)i);
	for (int i = 0; i < big; i++)
		take(5000000);
	if (advise) {
		int turn = 0;
		unsigned seed = 12345;
		for (int i = 0; i < blocks; i++) {
			size_t n = 32 + (size_t)rand_r(&seed) % (size_t)max_size;
			void *p = take(n);
			if (turn < 300)
				split_around(p, n, &turn);
		}
	}
	while (atomic_load(&setup_done) < threads)
		usleep(2000);
	if (write(1, "ready\n", 6) < 0)
		return 71;
	for (;;)
		pause();
}

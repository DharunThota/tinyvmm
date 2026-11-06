/* PROBE (e4-model-gap): a minimal barrier watcher that records TSC and
 * CLOCK_MONOTONIC at every 10 ms poll and acknowledges on a generation
 * change, printing its last two pre-change wakes and its first post-change
 * wake. */
#define _GNU_SOURCE
#include <stdint.h>
#include <stdio.h>
#include <time.h>
#include <x86intrin.h>

#include "genid_barrier.h"
#include "genid_mmio.h"

static uint64_t mono_ns(void)
{
    struct timespec t;
    clock_gettime(CLOCK_MONOTONIC, &t);
    return (uint64_t)t.tv_sec * 1000000000u + (uint64_t)t.tv_nsec;
}

/* `phaseprobe N`: just print N consecutive wake intervals (us) and exit.
 * `phaseprobe -N`: the same, but reading the generation register (one MMIO
 * exit) at every wake, as the watcher does. */
static int intervals(int n)
{
    struct timespec ten = {0, 10000000L};
    volatile uint32_t *regs = NULL;
    if (n < 0) {
        n = -n;
        regs = genid_mmio_open();
    }
    uint64_t last = mono_ns();
    for (int i = 0; i < n; i++) {
        nanosleep(&ten, NULL);
        if (regs)
            (void)genid_mmio_generation(regs);
        uint64_t now = mono_ns();
        printf("%llu ", (unsigned long long)((now - last) / 1000));
        last = now;
    }
    printf("\n");
    return 0;
}

int main(int argc, char **argv)
{
    if (argc > 1)
        return intervals(atoi(argv[1]));
    volatile uint32_t *regs = genid_mmio_open();
    uint16_t port = 0;
    if (!regs)
        return 1;
    uint8_t id = genid_barrier_register(&port);
    uint32_t seen = genid_mmio_generation(regs);
    struct timespec ten = {0, 10000000L};
    uint64_t ring[8] = {0};
    unsigned n = 0;
    fprintf(stderr, "phaseprobe: watcher %u\n", id);
    for (;;) {
        nanosleep(&ten, NULL);
        uint64_t tsc = __rdtsc(), mono = mono_ns();
        uint32_t g = genid_mmio_generation(regs);
        if (g != seen) {
            if (id)
                genid_barrier_ack(port, id, g);
            /* oldest..newest pre-change wake TSCs, then the post-change wake */
            printf("PHASE w_tsc=%llu w_mono=%llu ring=", (unsigned long long)tsc, (unsigned long long)mono);
            for (unsigned i = 0; i < 8; i++)
                printf("%llu%s", (unsigned long long)ring[(n + i) % 8], i < 7 ? ":" : "\n");
            fflush(stdout);
            seen = g;
        }
        ring[n++ % 8] = tsc;
    }
}

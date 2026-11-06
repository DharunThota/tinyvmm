/*
 * genid_agent.c - the guest agent (SRS FR-6.4). Static binary, runs as root.
 *
 * Watches the generation-ID device. When the generation changes - this VM is
 * a new copy, restored from a snapshot - it reseeds the kernel's random pool
 * from the device's fresh UUID:
 *
 *   1. write the UUID to /dev/urandom: mixes it into the input pool, no credit;
 *   2. RNDADDENTROPY on /dev/random: mixes it again, crediting 128 bits;
 *   3. RNDRESEEDCRNG on /dev/random: reseed the CRNG from the pool *now*,
 *      instead of at its next scheduled reseed (up to 300 s later in 5.10).
 *
 * Step 3 is the one that matters for a clone: until the CRNG reseeds, every
 * clone's /dev/urandom and getrandom() continue from the same CRNG state.
 * (On kernels >= 6.11 it is also what invalidates vDSO getrandom() state.)
 * The guest kernel's own vmgenid driver would do this, but it is found
 * through ACPI, which tinyvmm does not provide (SRS C2).
 *
 * There is no interrupt to wait on without a kernel driver (SRS C3), so the
 * agent polls the generation register, by default every 10 ms. That interval
 * bounds how long a clone runs on the snapshot's CRNG state; it is a
 * parameter of the M7 barrier measurements (E4).
 *
 * A clone can be restored before its kernel's CRNG has finished initializing
 * (a snapshot taken early in boot, on a guest without RDRAND/RDSEED). Then
 * RNDRESEEDCRNG fails with ENODATA: the 5.10.245 kernel (which carries the
 * 5.18 random.c design) refuses to reseed a CRNG that is not ready yet
 * (random_ioctl, drivers/char/random.c). That is not an error here. The UUID
 * has already been credited, so it goes into the entropy that completes the
 * initialization, and the kernel reseeds itself when that happens. The agent
 * marks the reseed deferred and retries on every poll until it succeeds, so
 * "reseeded" is logged only once it is true.
 *
 * Readiness barrier (M7, FR-7.2): if the VMM announces a barrier, the agent
 * registers as a watcher and acknowledges each generation once the kernel
 * pool has really been reseeded (a deferred reseed acknowledges when it
 * completes). So a clone's "ready" implies a reseeded kernel CRNG. Other
 * watchers are separate processes that watch the device themselves.
 *
 * Usage: genid-agent [-i POLL_MS]
 *        genid-agent --reseed-now
 * Logs one line per event to stderr, prefixed "genid-agent:".
 *
 * --reseed-now (E3 harness): force one CRNG reseed and exit, printing the
 * guest uptime at which it happened. E3 calls it just before a snapshot so
 * that the clones' kernel CRNGs share a known birth time, which fixes their
 * self-healing window (docs/STATUS.md, "Finding for E3").
 */
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <linux/random.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ioctl.h>
#include <time.h>
#include <unistd.h>

#include "genid_barrier.h"
#include "genid_mmio.h"

static void die(const char *what)
{
    fprintf(stderr, "genid-agent: %s: %s\n", what, strerror(errno));
    exit(1);
}

static uint64_t now_ns(void)
{
    struct timespec ts;
    clock_gettime(CLOCK_MONOTONIC, &ts);
    return (uint64_t)ts.tv_sec * 1000000000u + (uint64_t)ts.tv_nsec;
}

/* Steps 1 and 2: feed the UUID to the kernel pool, crediting it. */
static void feed_pool(const uint8_t uuid[16])
{
    /* struct rand_pool_info ends in a flexible array; give it room for 16 bytes. */
    struct {
        struct rand_pool_info info;
        uint8_t buf[16];
    } add;
    int urandom = open("/dev/urandom", O_WRONLY | O_CLOEXEC);
    int random = open("/dev/random", O_WRONLY | O_CLOEXEC);

    if (urandom < 0 || random < 0)
        die("open /dev/urandom or /dev/random");
    if (write(urandom, uuid, 16) != 16)
        die("write /dev/urandom");

    add.info.entropy_count = 128;          /* bits credited */
    add.info.buf_size = 16;                /* bytes */
    memcpy(add.buf, uuid, 16);
    if (ioctl(random, RNDADDENTROPY, &add) != 0)
        die("ioctl RNDADDENTROPY");
    close(urandom);
    close(random);
}

/* Step 3: force a CRNG reseed. Returns 1 if done, 0 if the CRNG is not
 * initialized yet (ENODATA; retry later). Any other failure is fatal. */
static int force_reseed(void)
{
    int random = open("/dev/random", O_WRONLY | O_CLOEXEC);
    int ok;

    if (random < 0)
        die("open /dev/random");
    ok = ioctl(random, RNDRESEEDCRNG) == 0;
    if (!ok && errno != ENODATA)
        die("ioctl RNDRESEEDCRNG");
    close(random);
    return ok;
}

int main(int argc, char **argv)
{
    long poll_ms = 10;
    int opt;

    if (argc == 2 && strcmp(argv[1], "--reseed-now") == 0) {
        char up[64] = "?";
        int done = force_reseed();      /* dies on anything but ENODATA */
        int fd = open("/proc/uptime", O_RDONLY | O_CLOEXEC);
        if (fd >= 0) {
            ssize_t n = read(fd, up, sizeof up - 1);
            up[n > 0 ? n : 0] = '\0';
            up[strcspn(up, " \n")] = '\0';
            close(fd);
        }
        /* stdout, one line, so a harness can parse it from the console. */
        printf("genid-agent: reseed-now %s at uptime %s\n", done ? "done" : "refused (CRNG not ready)", up);
        return done ? 0 : 1;
    }

    while ((opt = getopt(argc, argv, "i:")) != -1) {
        if (opt == 'i' && (poll_ms = strtol(optarg, NULL, 10)) >= 1 && poll_ms <= 10000)
            continue;
        fprintf(stderr, "usage: genid-agent [-i POLL_MS]   (1 <= POLL_MS <= 10000)\n");
        return 2;
    }

    volatile uint32_t *regs = genid_mmio_open();
    if (regs == NULL) {
        fprintf(stderr, "genid-agent: no generation-ID device (is '" GENID_CMDLINE_KEY "' on the kernel command line?)\n");
        return 1;
    }

    uint32_t seen = genid_mmio_generation(regs);
    uint16_t barrier_port = 0;
    uint8_t watcher = genid_barrier_register(&barrier_port);
    if (watcher != 0)
        fprintf(stderr, "genid-agent: watching generation %u, polling every %ld ms, barrier watcher %u\n",
                seen, poll_ms, watcher);
    else
        fprintf(stderr, "genid-agent: watching generation %u, polling every %ld ms, no barrier\n", seen, poll_ms);

    struct timespec interval = { poll_ms / 1000, (poll_ms % 1000) * 1000000L };
    /* Set while a reseed is owed but the CRNG was not ready to take it. */
    int deferred = 0;
    uint64_t deferred_since = 0;

    for (;;) {
        nanosleep(&interval, NULL);
        uint32_t current = genid_mmio_generation(regs);

        if (current != seen) {
            uint8_t uuid[16];
            uint64_t started = now_ns();
            genid_mmio_uuid(regs, uuid);
            feed_pool(uuid);
            if (force_reseed()) {
                deferred = 0;
                if (watcher != 0)
                    genid_barrier_ack(barrier_port, watcher, current);
                fprintf(stderr, "genid-agent: generation %u -> %u: kernel pool reseeded in %llu us\n",
                        seen, current, (unsigned long long)((now_ns() - started) / 1000));
            } else {
                if (!deferred)
                    deferred_since = started;
                deferred = 1;
                fprintf(stderr, "genid-agent: generation %u -> %u: UUID credited, but the CRNG is not "
                        "initialized yet; reseed deferred\n", seen, current);
            }
            seen = current;
        } else if (deferred && force_reseed()) {
            deferred = 0;
            if (watcher != 0)
                genid_barrier_ack(barrier_port, watcher, seen);
            fprintf(stderr, "genid-agent: generation %u: deferred reseed done; kernel pool reseeded "
                    "%llu ms after the generation change\n",
                    seen, (unsigned long long)((now_ns() - deferred_since) / 1000000));
        }
    }
}

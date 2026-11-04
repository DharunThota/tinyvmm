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
 * Not here yet: notifying registered watchers. That is FR-7, built in M7.
 *
 * Usage: genid-agent [-i POLL_MS]
 * Logs one line per event to stderr, prefixed "genid-agent:".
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

/* Feed the UUID to the kernel pool and force a CRNG reseed (steps 1-3). */
static void reseed_kernel(const uint8_t uuid[16])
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
    if (ioctl(random, RNDRESEEDCRNG) != 0)
        die("ioctl RNDRESEEDCRNG");
    close(urandom);
    close(random);
}

int main(int argc, char **argv)
{
    long poll_ms = 10;
    int opt;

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
    fprintf(stderr, "genid-agent: watching generation %u, polling every %ld ms\n", seen, poll_ms);

    struct timespec interval = { poll_ms / 1000, (poll_ms % 1000) * 1000000L };
    for (;;) {
        nanosleep(&interval, NULL);
        uint32_t current = genid_mmio_generation(regs);
        if (current == seen)
            continue;

        uint8_t uuid[16];
        uint64_t started = now_ns();
        genid_mmio_uuid(regs, uuid);
        reseed_kernel(uuid);
        fprintf(stderr, "genid-agent: generation %u -> %u: kernel pool reseeded in %llu us\n",
                seen, current, (unsigned long long)((now_ns() - started) / 1000));
        seen = current;
    }
}

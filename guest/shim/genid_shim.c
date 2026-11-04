/*
 * genid_shim.c - generation-aware reseed shim, loaded with LD_PRELOAD
 * (SRS FR-6.5).
 *
 * The problem it fixes: a userspace PRNG keeps its state in ordinary process
 * memory. Fork the process, or clone the VM it runs in, and every copy
 * continues from the same state, emitting the same "random" numbers.
 *
 * What the shim does: it interposes the libc PRNG entry points. On each call
 * it reads the generation counter from the generation record (genid.h). If
 * the counter has moved since this process last seeded, its memory must have
 * been duplicated, so it reseeds from the record's fresh UUID before letting
 * the call through.
 *
 * What it deliberately does NOT use: the process ID. OpenSSL detects fork that
 * way, and a VM clone changes no PID, so a PID check is blind to exactly the
 * event this project is about. The generation record is the only signal.
 *
 * What it cannot fix: values the application already derived before the
 * duplication (a session key, a pre-generated nonce). Reseeding changes future
 * output only. The demo prints one such value to show this.
 *
 * Where the record comes from:
 *   - M6L (host, no VMM): a fork harness installs it on file descriptor
 *     GENID_FD, read with pread();
 *   - M6 (inside a tinyvmm guest): the generation-ID MMIO device, found via
 *     the kernel command line and mapped from /dev/mem (genid_mmio.h). Each
 *     check costs one MMIO exit, about a microsecond or two; the UUID is read
 *     only when the generation has moved.
 * The descriptor is tried first, so M6L behaves exactly as before.
 *
 * Simplification: srandom() takes a 32-bit seed, so the reseed folds the
 * 128-bit UUID down to 32 bits. That is enough to make clones diverge, which is
 * what M6L measures. A production shim would replace the generator's full state.
 */
#define _GNU_SOURCE
#include <dlfcn.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

#include "genid.h"
#include "genid_mmio.h"

static long (*real_random)(void);
static void (*real_srandom)(unsigned int);
static int  (*real_rand)(void);
static void (*real_srand)(unsigned int);

/* The generation this process last (re)seeded at. Stored in ordinary memory on
 * purpose: when the process is forked or its VM cloned, the copy inherits this
 * stale value, and that mismatch is how the copy notices. */
static uint32_t seeded_generation;
static int      have_seeded_generation;

static int verbose;

static void *resolve(const char *name)
{
    void *fn = dlsym(RTLD_NEXT, name);
    if (fn == NULL) {
        /* Failing loudly beats silently returning unseeded numbers. */
        fprintf(stderr, "genid_shim: cannot resolve %s: %s\n", name, dlerror());
        abort();
    }
    return fn;
}

__attribute__((constructor))
static void shim_init(void)
{
    real_random  = (long (*)(void))resolve("random");
    real_srandom = (void (*)(unsigned int))resolve("srandom");
    real_rand    = (int  (*)(void))resolve("rand");
    real_srand   = (void (*)(unsigned int))resolve("srand");
    verbose      = getenv("GENID_SHIM_VERBOSE") != NULL;
}

/* The device page, mapped on first use inside a tinyvmm guest. */
static volatile uint32_t *mmio_regs;
static int mmio_probed;

/* Read the generation record. Returns 0 on success, -1 if there is no valid
 * record (no device installed); then the shim simply passes calls through. */
static int read_record(uint32_t *generation, uint8_t uuid[16])
{
    uint8_t rec[GENID_RECORD_SIZE];
    uint32_t magic;

    if (pread(GENID_FD, rec, sizeof rec, 0) == (ssize_t)sizeof rec) {
        memcpy(&magic, rec + GENID_OFF_MAGIC, sizeof magic);
        if (magic != GENID_MAGIC)
            return -1;
        memcpy(generation, rec + GENID_OFF_GENERATION, sizeof *generation);
        if (uuid != NULL)
            memcpy(uuid, rec + GENID_OFF_UUID, 16);
        return 0;
    }

    /* Not thread-safe, like the rest of this shim: the demo is single-threaded,
     * and a threaded consumer would need pthread_once here and a lock around
     * the generation check. */
    if (!mmio_probed) {
        mmio_regs = genid_mmio_open();
        mmio_probed = 1;
    }
    if (mmio_regs == NULL)
        return -1;
    *generation = genid_mmio_generation(mmio_regs);
    if (uuid != NULL)
        genid_mmio_uuid(mmio_regs, uuid);
    return 0;
}

/* FNV-1a, folding the 16-byte UUID into srandom()'s 32-bit seed. */
static uint32_t fold_uuid(const uint8_t uuid[16])
{
    uint32_t h = 2166136261u;
    for (int i = 0; i < 16; i++) {
        h ^= uuid[i];
        h *= 16777619u;
    }
    return h;
}

/* Called before every PRNG draw. */
static void check_generation(void)
{
    uint32_t generation;
    uint8_t uuid[16];

    if (read_record(&generation, NULL) != 0)
        return;                         /* no device: pass through */

    if (!have_seeded_generation) {      /* first sight: adopt it */
        seeded_generation = generation;
        have_seeded_generation = 1;
        return;
    }
    if (generation == seeded_generation)
        return;                         /* still the same copy */

    /* The generation moved: this memory was duplicated. Reseed from the
     * record's fresh UUID before the caller draws anything. glibc's rand()
     * shares random()'s state, so one srandom() covers both. */
    if (read_record(&generation, uuid) != 0)
        return;
    real_srandom(fold_uuid(uuid));
    if (verbose)
        fprintf(stderr, "genid_shim: generation %u -> %u, reseeded\n",
                seeded_generation, generation);
    seeded_generation = generation;
}

/* The application seeding its own generator: record the generation it seeded at. */
static void note_seeded_now(void)
{
    uint32_t generation;

    if (read_record(&generation, NULL) == 0) {
        seeded_generation = generation;
        have_seeded_generation = 1;
    }
}

long random(void)            { check_generation(); return real_random(); }
int  rand(void)              { check_generation(); return real_rand(); }
void srandom(unsigned int s) { real_srandom(s); note_seeded_now(); }
void srand(unsigned int s)   { real_srand(s);   note_seeded_now(); }

/*
 * forkdemo.c - M6L vulnerability demonstrator (SRS FR-6.6, host-only form).
 *
 * One process plays two roles, kept apart below:
 *
 *   the WORKLOAD  - an application that seeds a userspace PRNG once at
 *                   startup, derives a session secret from it, and then serves
 *                   requests by drawing random bytes, a UUID and a nonce;
 *
 *   the HARNESS   - a stand-in for the VMM. It warms the workload up once,
 *                   then "clones" it N times with fork(), handing each clone its
 *                   own generation record (genid.h) the way the VMM will hand
 *                   each restored VM its own generation device in M6.
 *
 * Without the shim every clone prints identical values. With the shim
 * (LD_PRELOAD=libgenidshim.so) each clone notices its generation moved and
 * reseeds, so the values diverge - except the secret derived before the fork,
 * which no reseed can retract.
 *
 * Usage:  forkdemo N [--no-device]
 *   --no-device  install no generation record at all (negative control: the
 *                shim then has no signal and the clones must stay identical).
 *
 * Output: one line per clone, written with a single write():
 *   clone=<i> pid=<pid> bytes=<hex> uuid=<uuid> nonce=<hex> presecret=<hex>
 */
#define _GNU_SOURCE
#include <errno.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/random.h>
#include <sys/wait.h>
#include <unistd.h>

#include "genid.h"

#define MAX_CLONES 64

static void die(const char *what)
{
    fprintf(stderr, "forkdemo: %s: %s\n", what, strerror(errno));
    exit(1);
}

/* ------------------------------------------------------------- WORKLOAD -- */

static uint8_t presecret[8];   /* derived once, before any clone exists */

static void workload_init(void)
{
    unsigned int seed;

    /* Seed from real entropy, once, like a real application would. */
    if (getrandom(&seed, sizeof seed, 0) != (ssize_t)sizeof seed)
        die("getrandom");
    srandom(seed);

    for (size_t i = 0; i < sizeof presecret; i++)
        presecret[i] = (uint8_t)(random() & 0xff);
}

static void draw(uint8_t *out, size_t n)
{
    for (size_t i = 0; i < n; i++)
        out[i] = (uint8_t)(random() & 0xff);
}

static void hex(char *dst, const uint8_t *src, size_t n)
{
    for (size_t i = 0; i < n; i++)
        sprintf(dst + 2 * i, "%02x", src[i]);
}

/* Serve one "request" and print what it drew. */
static void workload_serve(int clone)
{
    uint8_t bytes[8], u[16], nonce[16];
    char hb[2 * sizeof bytes + 1], hn[2 * sizeof nonce + 1], hp[2 * sizeof presecret + 1];
    char uuid[37], line[256];

    draw(bytes, sizeof bytes);
    draw(u, sizeof u);
    u[6] = (u[6] & 0x0f) | 0x40;           /* RFC 9562 version 4 */
    u[8] = (u[8] & 0x3f) | 0x80;           /* RFC 9562 variant  */
    draw(nonce, sizeof nonce);             /* stands in for a TLS client random */

    hex(hb, bytes, sizeof bytes);
    hex(hn, nonce, sizeof nonce);
    hex(hp, presecret, sizeof presecret);
    snprintf(uuid, sizeof uuid,
             "%02x%02x%02x%02x-%02x%02x-%02x%02x-%02x%02x-%02x%02x%02x%02x%02x%02x",
             u[0], u[1], u[2], u[3], u[4], u[5], u[6], u[7],
             u[8], u[9], u[10], u[11], u[12], u[13], u[14], u[15]);

    int len = snprintf(line, sizeof line,
                       "clone=%d pid=%d bytes=%s uuid=%s nonce=%s presecret=%s\n",
                       clone, (int)getpid(), hb, uuid, hn, hp);
    if (write(STDOUT_FILENO, line, (size_t)len) != len)
        die("write");
}

/* -------------------------------------------------------------- HARNESS -- */

/* Build a generation record in a fresh memfd. The UUID is drawn from the host
 * CSPRNG, as the VMM's device will draw it (SRS FR-6.3). */
static int make_record(uint32_t generation)
{
    uint8_t rec[GENID_RECORD_SIZE] = {0};
    uint32_t magic = GENID_MAGIC;
    int fd = memfd_create("genid", MFD_CLOEXEC);

    if (fd < 0)
        die("memfd_create");
    memcpy(rec + GENID_OFF_MAGIC, &magic, sizeof magic);
    memcpy(rec + GENID_OFF_GENERATION, &generation, sizeof generation);
    if (getrandom(rec + GENID_OFF_UUID, 16, 0) != 16)
        die("getrandom");
    if (pwrite(fd, rec, sizeof rec, 0) != (ssize_t)sizeof rec)
        die("pwrite");
    return fd;
}

/* "Install the device": put the record at the fixed location readers look. */
static void install_record(int fd)
{
    if (dup2(fd, GENID_FD) < 0)
        die("dup2");
}

int main(int argc, char **argv)
{
    int n, with_device = 1;
    pid_t pids[MAX_CLONES];

    if (argc < 2 || argc > 3 || (n = atoi(argv[1])) < 1 || n > MAX_CLONES) {
        fprintf(stderr, "usage: forkdemo N [--no-device]   (1 <= N <= %d)\n", MAX_CLONES);
        return 2;
    }
    if (argc == 3) {
        if (strcmp(argv[2], "--no-device") != 0) {
            fprintf(stderr, "forkdemo: unknown option %s\n", argv[2]);
            return 2;
        }
        with_device = 0;
    }

    /* The original runs at generation 1. The shim sees this generation when
     * the workload seeds, and remembers it. */
    if (with_device) {
        int fd = make_record(1);
        install_record(fd);
        close(fd);
    }

    /* Warm the workload up once - this is the state every clone inherits. */
    workload_init();

    /* Clone it N times. Every clone gets generation 2 and its own UUID, the way
     * each VM restored from one snapshot gets its own generation device. */
    for (int i = 0; i < n; i++) {
        int fd = with_device ? make_record(2) : -1;
        pid_t pid = fork();

        if (pid < 0)
            die("fork");
        if (pid == 0) {
            if (with_device) {
                install_record(fd);
                close(fd);
            }
            workload_serve(i);
            _exit(0);
        }
        if (with_device)
            close(fd);
        pids[i] = pid;
    }

    int failed = 0;
    for (int i = 0; i < n; i++) {
        int status;
        if (waitpid(pids[i], &status, 0) < 0)
            die("waitpid");
        if (!WIFEXITED(status) || WEXITSTATUS(status) != 0) {
            fprintf(stderr, "forkdemo: clone %d failed (status 0x%x)\n", i, status);
            failed = 1;
        }
    }
    return failed;
}

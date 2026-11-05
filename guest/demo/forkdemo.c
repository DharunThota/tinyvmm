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
#include "workload.h"

#define MAX_CLONES 64

static void die(const char *what)
{
    fprintf(stderr, "forkdemo: %s: %s\n", what, strerror(errno));
    exit(1);
}

/* ------------------------------------------------------------- WORKLOAD -- */

/* The application itself lives in workload.h, shared with vmdemo. */

static void serve_clone(int clone)
{
    char prefix[64], line[256];

    snprintf(prefix, sizeof prefix, "clone=%d pid=%d", clone, (int)getpid());
    int len = workload_serve(line, sizeof line, prefix);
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
            serve_clone(i);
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

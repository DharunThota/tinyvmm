/*
 * vmdemo.c - in-guest vulnerability demonstrator (SRS FR-6.6, M6 form).
 *
 * The same application as forkdemo (workload.h), but cloned the way M6 is
 * about: the whole VM is snapshotted and restored N times. So it runs in two
 * phases, with the snapshot in between:
 *
 *   before the snapshot: seed the PRNG, derive the secret, print "ready";
 *   after each restore:  serve one request per line written to REQUEST_FIFO.
 *
 * Dynamically linked on purpose, so the LD_PRELOAD shim (FR-6.5) can attach.
 *
 * Usage: vmdemo LABEL REQUEST_FIFO
 * Output, per request, one write():
 *   demo=<LABEL> bytes=<hex> uuid=<uuid> nonce=<hex> presecret=<hex>
 */
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

#include "workload.h"

static void die(const char *what)
{
    fprintf(stderr, "vmdemo: %s: %s\n", what, strerror(errno));
    exit(1);
}

int main(int argc, char **argv)
{
    if (argc != 3) {
        fprintf(stderr, "usage: vmdemo LABEL REQUEST_FIFO\n");
        return 2;
    }
    const char *label = argv[1];

    /* O_RDWR on a FIFO (Linux, fifo(7)): open does not wait for a writer, and
     * reads never see end-of-file when a writer closes, so the demo keeps
     * waiting for the next request instead of exiting. */
    int requests = open(argv[2], O_RDWR | O_CLOEXEC);
    if (requests < 0)
        die("open request FIFO");

    workload_init();

    char prefix[96], line[320];
    snprintf(prefix, sizeof prefix, "demo=%s", label);
    int len = snprintf(line, sizeof line, "vmdemo: %s ready, pid %d\n", label, (int)getpid());
    if (write(STDOUT_FILENO, line, (size_t)len) != len)
        die("write");

    char req[64];
    ssize_t n;
    while ((n = read(requests, req, sizeof req)) > 0) {
        /* One request per newline received. */
        for (ssize_t i = 0; i < n; i++) {
            if (req[i] != '\n')
                continue;
            len = workload_serve(line, sizeof line, prefix);
            if (write(STDOUT_FILENO, line, (size_t)len) != len)
                die("write");
        }
    }
    die("read request FIFO");
}

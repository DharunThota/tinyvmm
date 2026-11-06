/*
 * ticketd.c - an asynchronous consumer of the generation signal: what the
 * readiness barrier protects (M7; design: docs/plans/m7-barrier-design.md §1).
 *
 * It stands in for a server that holds generation-dependent state and does
 * NOT re-check the generation on every request, because checking per request
 * is too expensive or impossible for that state:
 *
 *   - a "session ticket key" (as a TLS server keeps), and
 *   - a pool of pre-generated nonces.
 *
 * Requests are served from that state. A watcher thread polls the generation
 * device. When the generation changes (this VM is a clone), it rebuilds the
 * state from getrandom(), which takes --refresh-ms, standing in for key
 * generation and cache rebuilds. Only then does it acknowledge the generation
 * to the VMM's barrier. Until then, every clone serves the same key and the
 * same nonces: the unsafe window the barrier exists to keep traffic out of.
 *
 * Usage: ticketd [--refresh-ms N] [--poll-ms P] REQUEST_FIFO
 * One request per newline written to REQUEST_FIFO. Output, one write() each:
 *   ticket key=<hex> nonce=<hex> state_generation=<g>
 */
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <pthread.h>
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/random.h>
#include <time.h>
#include <unistd.h>

#include "genid_barrier.h"
#include "genid_mmio.h"

#define NONCES 64

static void die(const char *what)
{
    fprintf(stderr, "ticketd: %s: %s\n", what, strerror(errno));
    exit(1);
}

struct state {
    uint8_t key[16];
    uint8_t nonces[NONCES][16];
    unsigned next;
    uint32_t generation;    /* the generation this state was built for */
};

static struct state current;
static pthread_mutex_t lock = PTHREAD_MUTEX_INITIALIZER;
static volatile uint32_t *regs;
static uint16_t barrier_port;
static uint8_t watcher;
static long refresh_ms = 200, poll_ms = 10;

static void build(struct state *s, uint32_t generation)
{
    if (getrandom(s->key, sizeof s->key, 0) != (ssize_t)sizeof s->key ||
        getrandom(s->nonces, sizeof s->nonces, 0) != (ssize_t)sizeof s->nonces)
        die("getrandom");
    s->next = 0;
    s->generation = generation;
}

static void sleep_ms(long ms)
{
    struct timespec t = { ms / 1000, (ms % 1000) * 1000000L };
    while (nanosleep(&t, &t) != 0 && errno == EINTR)
        ;
}

static void *watch(void *unused)
{
    (void)unused;
    for (;;) {
        sleep_ms(poll_ms);
        uint32_t g = genid_mmio_generation(regs);
        pthread_mutex_lock(&lock);
        uint32_t have = current.generation;
        pthread_mutex_unlock(&lock);
        if (g == have)
            continue;

        fprintf(stderr, "ticketd: generation %u -> %u: refreshing ticket key and nonces (%ld ms)\n",
                have, g, refresh_ms);
        /* The refresh happens off to the side; requests keep being served
         * from the old state until the swap, as in a real server. */
        struct state fresh;
        sleep_ms(refresh_ms);
        build(&fresh, g);
        pthread_mutex_lock(&lock);
        current = fresh;
        pthread_mutex_unlock(&lock);
        if (watcher != 0)
            genid_barrier_ack(barrier_port, watcher, g);
        fprintf(stderr, "ticketd: generation %u: refreshed%s\n", g, watcher != 0 ? ", acknowledged" : "");
    }
    return NULL;
}

static void hex(char *dst, const uint8_t *src, size_t n)
{
    for (size_t i = 0; i < n; i++)
        sprintf(dst + 2 * i, "%02x", src[i]);
}

static void deregister(void)
{
    if (watcher != 0)
        genid_barrier_deregister(barrier_port, watcher);
}

/* SIGTERM (e.g. `kill`) exits through atexit, so the watcher deregisters
 * instead of leaving a strict barrier waiting on a process that is gone. */
static void on_term(int sig)
{
    (void)sig;
    exit(0);
}

int main(int argc, char **argv)
{
    int i;
    for (i = 1; i + 1 < argc && strncmp(argv[i], "--", 2) == 0; i += 2) {
        long v = strtol(argv[i + 1], NULL, 10);
        if (strcmp(argv[i], "--refresh-ms") == 0 && v >= 0 && v <= 60000)
            refresh_ms = v;
        else if (strcmp(argv[i], "--poll-ms") == 0 && v >= 1 && v <= 10000)
            poll_ms = v;
        else
            break;
    }
    if (i != argc - 1) {
        fprintf(stderr, "usage: ticketd [--refresh-ms 0..60000] [--poll-ms 1..10000] REQUEST_FIFO\n");
        return 2;
    }
    /* O_RDWR on a FIFO: never blocks on open, never sees EOF (fifo(7)). */
    int requests = open(argv[i], O_RDWR | O_CLOEXEC);
    if (requests < 0)
        die("open request FIFO");
    regs = genid_mmio_open();
    if (regs == NULL) {
        fprintf(stderr, "ticketd: no generation-ID device\n");
        return 1;
    }

    build(&current, genid_mmio_generation(regs));
    watcher = genid_barrier_register(&barrier_port);
    atexit(deregister);
    signal(SIGTERM, on_term);
    pthread_t thread;
    if ((errno = pthread_create(&thread, NULL, watch, NULL)) != 0)
        die("pthread_create");

    char line[160];
    int len = snprintf(line, sizeof line, "ticketd: ready, generation %u, barrier watcher %u, refresh %ld ms\n",
                       current.generation, watcher, refresh_ms);
    if (write(STDOUT_FILENO, line, (size_t)len) != len)
        die("write");

    char req[64];
    ssize_t n;
    while ((n = read(requests, req, sizeof req)) > 0) {
        for (ssize_t k = 0; k < n; k++) {
            if (req[k] != '\n')
                continue;
            char hk[33], hn[33];
            pthread_mutex_lock(&lock);
            hex(hk, current.key, 16);
            hex(hn, current.nonces[current.next++ % NONCES], 16);
            uint32_t g = current.generation;
            pthread_mutex_unlock(&lock);
            len = snprintf(line, sizeof line, "ticket key=%s nonce=%s state_generation=%u\n", hk, hn, g);
            if (write(STDOUT_FILENO, line, (size_t)len) != len)
                die("write");
        }
    }
    die("read request FIFO");
}

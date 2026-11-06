/*
 * genid_barrier.h - register with and acknowledge the tinyvmm readiness
 * barrier (SRS FR-7.1, FR-7.2; design: docs/plans/m7-barrier-design.md).
 * Header-only, shared by the agent and the demo consumer.
 *
 * Protocol, one 32-bit I/O port (layout shared with crates/devices/src/genid.rs):
 *   inl  -> register: the new watcher id (1..255), or 0 if the registry is full
 *   outl <- (id << 24) | (generation & 0xffffff): acknowledge that generation
 *   outl <- (id << 24) | 0: deregister
 *
 * Discovery and safety: the port is used only if the VMM announces it on the
 * kernel command line ("tinyvmm.barrier=<port>"), exactly as the generation
 * device is found (genid_mmio.h). On a plain host nothing here touches an
 * I/O port. Requires root (ioperm needs CAP_SYS_RAWIO).
 */
#ifndef TINYVMM_GENID_BARRIER_H
#define TINYVMM_GENID_BARRIER_H

#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/io.h>

#include "genid_mmio.h"

#define GENID_BARRIER_CMDLINE_KEY "tinyvmm.barrier="
#define GENID_ACK_GENERATION_MASK 0x00ffffffu

/* Port from /proc/cmdline, or 0 if not announced. */
static inline uint16_t genid_barrier_port(void)
{
    char buf[4096];
    int fd = open("/proc/cmdline", O_RDONLY | O_CLOEXEC);
    ssize_t n;
    const char *p;

    if (fd < 0)
        return 0;
    n = read(fd, buf, sizeof buf - 1);
    close(fd);
    if (n <= 0)
        return 0;
    buf[n] = '\0';
    for (p = buf; (p = strstr(p, GENID_BARRIER_CMDLINE_KEY)) != NULL; p++) {
        if (p == buf || p[-1] == ' ') {
            unsigned long port = strtoul(p + strlen(GENID_BARRIER_CMDLINE_KEY), NULL, 0);
            return port > 0 && port <= 0xfffc ? (uint16_t)port : 0;
        }
    }
    return 0;
}

/* Register as a watcher. Returns the id (1..255) and sets *port, or returns
 * 0 if there is no barrier (not announced, ioperm refused, registry full). */
static inline uint8_t genid_barrier_register(uint16_t *port)
{
    uint16_t p = genid_barrier_port();
    uint32_t id;

    if (p == 0 || ioperm(p, 4, 1) != 0)
        return 0;
    id = inl(p);
    if (id == 0 || id > 255)        /* 0: full; 0xffffffff: nothing on the port */
        return 0;
    *port = p;
    return (uint8_t)id;
}

static inline void genid_barrier_ack(uint16_t port, uint8_t id, uint32_t generation)
{
    outl(((uint32_t)id << 24) | (generation & GENID_ACK_GENERATION_MASK), port);
}

static inline void genid_barrier_deregister(uint16_t port, uint8_t id)
{
    outl((uint32_t)id << 24, port);
}

#endif

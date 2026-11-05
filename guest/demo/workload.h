/*
 * workload.h - the vulnerable application shared by both demonstrators
 * (SRS FR-6.6): forkdemo (M6L, host, clones by fork) and vmdemo (M6, inside
 * the guest, clones by VM snapshot). Same code, so the two results compare.
 *
 * The application seeds a userspace PRNG once at startup from real entropy,
 * derives a "session secret" from it, then serves requests: each request
 * draws random bytes, a UUID and a nonce from the PRNG.
 *
 * Header-only; the including program provides die().
 */
#ifndef TINYVMM_WORKLOAD_H
#define TINYVMM_WORKLOAD_H

#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <sys/random.h>

static void die(const char *what);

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

/* Serve one "request": format "<prefix> bytes=.. uuid=.. nonce=.. presecret=..\n"
 * into line. Returns the length. */
static int workload_serve(char *line, size_t size, const char *prefix)
{
    uint8_t bytes[8], u[16], nonce[16];
    char hb[2 * sizeof bytes + 1], hn[2 * sizeof nonce + 1], hp[2 * sizeof presecret + 1];
    char uuid[37];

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

    return snprintf(line, size, "%s bytes=%s uuid=%s nonce=%s presecret=%s\n",
                    prefix, hb, uuid, hn, hp);
}

#endif

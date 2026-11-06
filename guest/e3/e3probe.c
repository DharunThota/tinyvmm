/*
 * e3probe.c - the consumer for E3, the coverage table (SRS §6).
 *
 * One process holds every consumer class E3 asks about, initialized BEFORE
 * the snapshot, and after each restore answers one request per newline on
 * REQUEST_FIFO with one fresh sample from each:
 *
 *   getrandom   getrandom(2), the syscall;
 *   arc4random  glibc arc4random_buf;
 *   openssl     OpenSSL RAND_bytes (its DRBG drew once before the snapshot);
 *   prng        random(), seeded once at startup (srandom) from getrandom;
 *   presecret   8 bytes derived from that PRNG at startup (never redrawn).
 *
 * It also reports whether the vDSO exports a getrandom (vgetrandom, Linux
 * >= 6.11): E3's vDSO row is only measurable if it does.
 *
 * Dynamically linked (glibc, libcrypto), so the LD_PRELOAD shim can attach.
 *
 * Usage: e3probe LABEL REQUEST_FIFO
 *        e3probe --crng-reseed
 *
 * --crng-reseed is E3's measurement setup, not a mitigation: force one kernel
 * CRNG reseed (RNDRESEEDCRNG), print the guest uptime, exit. The harness runs
 * it immediately before the snapshot so that clones' kernel CRNGs share a
 * known seed age, which fixes their self-heal window (docs/STATUS.md,
 * "Finding for E3"). It lives here, in the experiment's own probe, rather
 * than in genid-agent: a reseed-on-demand mode for the agent is future work.
 * Output per request, one write():
 *   E3 label=L up=<uptime s> getrandom=<hex> arc4random=<hex> openssl=<hex> prng=<hex> presecret=<hex>
 */
#define _GNU_SOURCE
#include <elf.h>
#include <errno.h>
#include <fcntl.h>
#include <linux/random.h>
#include <sys/ioctl.h>
#include <openssl/rand.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/auxv.h>
#include <sys/random.h>
#include <unistd.h>

static void die(const char *what)
{
    fprintf(stderr, "e3probe: %s: %s\n", what, strerror(errno));
    exit(1);
}

static void hex(char *dst, const uint8_t *src, size_t n)
{
    for (size_t i = 0; i < n; i++)
        sprintf(dst + 2 * i, "%02x", src[i]);
}

/* Does the vDSO's dynamic symbol table name a getrandom? Walks the section
 * headers of the vDSO image the kernel maps (AT_SYSINFO_EHDR) and prints the
 * symbols as evidence. Returns 1 yes, 0 no, -1 could not tell. */
static int vdso_has_getrandom(void)
{
    const Elf64_Ehdr *eh = (const Elf64_Ehdr *)getauxval(AT_SYSINFO_EHDR);
    if (eh == NULL || memcmp(eh->e_ident, ELFMAG, SELFMAG) != 0 || eh->e_shoff == 0)
        return -1;
    const Elf64_Shdr *sh = (const Elf64_Shdr *)((const char *)eh + eh->e_shoff);
    int found = 0, any = 0;
    fprintf(stderr, "e3probe: vDSO symbols:");
    for (int i = 0; i < eh->e_shnum; i++) {
        if (sh[i].sh_type != SHT_DYNSYM)
            continue;
        const Elf64_Sym *sym = (const Elf64_Sym *)((const char *)eh + sh[i].sh_offset);
        const char *str = (const char *)eh + sh[sh[i].sh_link].sh_offset;
        for (size_t k = 0; k < sh[i].sh_size / sizeof *sym; k++) {
            const char *name = str + sym[k].st_name;
            if (*name == '\0')
                continue;
            any = 1;
            fprintf(stderr, " %s", name);
            if (strstr(name, "getrandom") != NULL)
                found = 1;
        }
    }
    fprintf(stderr, "\n");
    return any ? found : -1;
}

static void uptime(char *up, size_t size)
{
    int fd = open("/proc/uptime", O_RDONLY | O_CLOEXEC);
    ssize_t m = fd >= 0 ? read(fd, up, size - 1) : -1;
    up[m > 0 ? m : 0] = '\0';
    up[strcspn(up, " \n")] = '\0';
    if (fd >= 0)
        close(fd);
}

static uint8_t presecret[8];

/* --crng-reseed: see the header. Exit status 0 if the reseed happened. */
static int crng_reseed(void)
{
    char up[64] = "?";
    int random_fd = open("/dev/random", O_WRONLY | O_CLOEXEC);
    if (random_fd < 0)
        die("open /dev/random");
    int done = ioctl(random_fd, RNDRESEEDCRNG) == 0;
    if (!done && errno != ENODATA)
        die("ioctl RNDRESEEDCRNG");
    close(random_fd);
    int fd = open("/proc/uptime", O_RDONLY | O_CLOEXEC);
    if (fd >= 0) {
        ssize_t n = read(fd, up, sizeof up - 1);
        up[n > 0 ? n : 0] = '\0';
        up[strcspn(up, " \n")] = '\0';
        close(fd);
    }
    /* stdout, one line, so a harness can parse it from the console. */
    printf("e3probe: crng-reseed %s at uptime %s\n", done ? "done" : "refused (CRNG not ready)", up);
    return done ? 0 : 1;
}

int main(int argc, char **argv)
{
    if (argc == 2 && strcmp(argv[1], "--crng-reseed") == 0)
        return crng_reseed();
    if (argc != 3) {
        fprintf(stderr, "usage: e3probe LABEL REQUEST_FIFO | e3probe --crng-reseed\n");
        return 2;
    }
    const char *label = argv[1];
    int requests = open(argv[2], O_RDWR | O_CLOEXEC);   /* see vmdemo.c: never EOF */
    if (requests < 0)
        die("open request FIFO");

    /* Initialize every consumer before the snapshot. */
    unsigned int seed;
    uint8_t scratch[16];
    if (getrandom(&seed, sizeof seed, 0) != (ssize_t)sizeof seed)
        die("getrandom");
    srandom(seed);
    for (size_t i = 0; i < sizeof presecret; i++)
        presecret[i] = (uint8_t)(random() & 0xff);
    arc4random_buf(scratch, sizeof scratch);
    if (RAND_bytes(scratch, sizeof scratch) != 1) {
        fprintf(stderr, "e3probe: RAND_bytes failed\n");
        return 1;
    }
    int vdso = vdso_has_getrandom();

    char line[512];
    int len = snprintf(line, sizeof line, "e3probe: %s ready, pid %d, vdso_getrandom=%d\n", label,
                       (int)getpid(), vdso);
    if (write(STDOUT_FILENO, line, (size_t)len) != len)
        die("write");

    char req[64];
    ssize_t n;
    while ((n = read(requests, req, sizeof req)) > 0) {
        for (ssize_t r = 0; r < n; r++) {
            if (req[r] != '\n')
                continue;
            uint8_t g[16], a[16], o[16], p[8];
            char hg[33], ha[33], ho[33], hp[17], hs[17], up[64];
            /* Kernel first; its uptime is what the self-heal window is checked against. */
            if (getrandom(g, sizeof g, 0) != (ssize_t)sizeof g)
                die("getrandom");
            uptime(up, sizeof up);
            arc4random_buf(a, sizeof a);
            if (RAND_bytes(o, sizeof o) != 1)
                die("RAND_bytes");
            for (size_t i = 0; i < sizeof p; i++)
                p[i] = (uint8_t)(random() & 0xff);
            hex(hg, g, 16);
            hex(ha, a, 16);
            hex(ho, o, 16);
            hex(hp, p, 8);
            hex(hs, presecret, 8);
            len = snprintf(line, sizeof line,
                           "E3 label=%s up=%s getrandom=%s arc4random=%s openssl=%s prng=%s presecret=%s\n",
                           label, up, hg, ha, ho, hp, hs);
            if (write(STDOUT_FILENO, line, (size_t)len) != len)
                die("write");
        }
    }
    die("read request FIFO");
}

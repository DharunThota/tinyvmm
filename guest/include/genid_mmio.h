/*
 * genid_mmio.h - find and read the generation-ID device from inside a
 * tinyvmm guest (SRS FR-6.1, FR-6.4, FR-6.5). Header-only, shared by the
 * guest agent and the reseed shim.
 *
 * Discovery: the VMM appends "tinyvmm.genid=<physical address>" to the kernel
 * command line, the way virtio-mmio devices are announced. Nothing maps any
 * physical memory unless that parameter is present. That matters because the
 * shim also runs on a plain host (M6L): there, physical 0xd0000000 may be a
 * real PCI device, and reading its registers through /dev/mem could have side
 * effects.
 *
 * Access: the page is mapped from /dev/mem and read only with aligned 32-bit
 * volatile loads, one KVM_EXIT_MMIO each. A wider or vector load (which a
 * plain memcpy may emit) would also work for KVM's emulator in most cases,
 * but 32-bit loads are the access every MMIO emulator supports.
 *
 * Requires root (CAP_SYS_RAWIO) for /dev/mem; the initramfs runs as root.
 */
#ifndef TINYVMM_GENID_MMIO_H
#define TINYVMM_GENID_MMIO_H

#include <fcntl.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <unistd.h>

#include "genid.h"

#define GENID_CMDLINE_KEY "tinyvmm.genid="
#define GENID_PAGE_SIZE   4096

/* Physical address from /proc/cmdline, or 0 if the parameter is absent. */
static inline uint64_t genid_cmdline_address(void)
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

    for (p = buf; (p = strstr(p, GENID_CMDLINE_KEY)) != NULL; p++) {
        /* Only a whole parameter: at the start, or after a space. */
        if (p == buf || p[-1] == ' ') {
            char *end;
            unsigned long long addr = strtoull(p + strlen(GENID_CMDLINE_KEY), &end, 0);
            if (end != p + strlen(GENID_CMDLINE_KEY) && addr % GENID_PAGE_SIZE == 0)
                return addr;
            return 0;
        }
    }
    return 0;
}

/* Map the device and check its magic. Returns the register page, or NULL if
 * there is no device (not advertised, /dev/mem unavailable, or wrong magic).
 * The mapping is kept for the life of the process. */
static inline volatile uint32_t *genid_mmio_open(void)
{
    uint64_t addr = genid_cmdline_address();
    volatile uint32_t *regs;
    void *page;
    int fd;

    if (addr == 0)
        return NULL;
    fd = open("/dev/mem", O_RDONLY | O_SYNC | O_CLOEXEC);
    if (fd < 0)
        return NULL;
    page = mmap(NULL, GENID_PAGE_SIZE, PROT_READ, MAP_SHARED, fd, (off_t)addr);
    close(fd);  /* the mapping keeps its own reference */
    if (page == MAP_FAILED)
        return NULL;
    regs = (volatile uint32_t *)page;
    if (regs[GENID_OFF_MAGIC / 4] != GENID_MAGIC) {
        munmap(page, GENID_PAGE_SIZE);
        return NULL;
    }
    return regs;
}

static inline uint32_t genid_mmio_generation(volatile uint32_t *regs)
{
    return regs[GENID_OFF_GENERATION / 4];
}

static inline void genid_mmio_uuid(volatile uint32_t *regs, uint8_t uuid[16])
{
    for (int i = 0; i < 4; i++) {
        uint32_t word = regs[GENID_OFF_UUID / 4 + i];
        memcpy(uuid + 4 * i, &word, sizeof word);
    }
}

#endif

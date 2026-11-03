/*
 * genid.h - layout of the generation-ID record (SRS FR-6.1).
 *
 * This is the contract every guest-side component reads. From M6 the VMM
 * serves it as an MMIO register region. In M6L, which has no VMM, the fork
 * harness stands in for the VMM: it writes the same record into a memfd and
 * installs that memfd on GENID_FD in each forked child, so readers use
 * pread(GENID_FD, ...). The offsets below are the contract either way.
 *
 * All fields are little-endian. tinyvmm is x86_64-only (SRS 2.2).
 */
#ifndef TINYVMM_GENID_H
#define TINYVMM_GENID_H

#include <stdint.h>

/* u32 "TVGI" read as little-endian. Lets a reader tell a real generation
 * record from whatever else might be at the same location, the way virtio-mmio
 * uses its MagicValue register. */
#define GENID_MAGIC          0x49475654u

#define GENID_OFF_MAGIC      0x00   /* u32 */
#define GENID_OFF_GENERATION 0x04   /* u32, monotonic, bumped on every restore and clone */
#define GENID_OFF_UUID       0x08   /* 16 bytes, fresh host entropy on every restore and clone */
#define GENID_RECORD_SIZE    0x18

/* M6L only: the file descriptor the fork harness installs the record on.
 * Replaced by the MMIO register region from M6. */
#define GENID_FD             100

#endif

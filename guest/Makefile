# Guest-side components. M6L builds them for the host; from M6 they also go
# into the guest's initramfs.
#
#   make -C guest          build into guest/build/
#   make -C guest clean

CC     ?= cc
CFLAGS ?= -O2 -g -std=c11 -Wall -Wextra -Werror
BUILD  := build

all: $(BUILD)/forkdemo $(BUILD)/libgenidshim.so

# The initramfs needs BusyBox from scripts/fetch-guest.sh, so it is not part of
# `all`: M6L's tests must keep building on a machine that has not fetched it.
initramfs: $(BUILD)/initramfs.cpio

# M6 guest programs. The agent is static. vmdemo is dynamic so that the
# LD_PRELOAD shim can attach to it, which means the guest needs a dynamic
# loader and libc: this host's glibc, copied in (decision of 4 Nov; its
# version is recorded in docs/STATUS.md, since Arch updates change it).
GLIBC_DIR ?= /usr/lib
GUEST_BINS := $(BUILD)/genid-agent $(BUILD)/vmdemo $(BUILD)/ticketd $(BUILD)/phaseprobe $(BUILD)/libgenidshim.so \
              $(BUILD)/sysroot/ld-linux-x86-64.so.2 $(BUILD)/sysroot/libc.so.6

$(BUILD)/initramfs.cpio: initramfs/files.list initramfs/init initramfs/snapshot-now tools/mkcpio.py cache/busybox $(GUEST_BINS) | $(BUILD)
	python3 -I tools/mkcpio.py initramfs/files.list $@ .

$(BUILD)/genid-agent: agent/genid_agent.c include/genid.h include/genid_mmio.h include/genid_barrier.h | $(BUILD)
	$(CC) $(CFLAGS) -Iinclude -static -o $@ agent/genid_agent.c

# PROBE (e4-model-gap), throwaway.
$(BUILD)/phaseprobe: demo/phaseprobe.c include/genid_mmio.h include/genid_barrier.h | $(BUILD)
	$(CC) $(CFLAGS) -Iinclude -static -o $@ demo/phaseprobe.c

# M7: the asynchronous consumer the readiness barrier protects. Static.
$(BUILD)/ticketd: demo/ticketd.c include/genid.h include/genid_mmio.h include/genid_barrier.h | $(BUILD)
	$(CC) $(CFLAGS) -Iinclude -static -pthread -o $@ demo/ticketd.c

$(BUILD)/vmdemo: demo/vmdemo.c demo/workload.h | $(BUILD)
	$(CC) $(CFLAGS) -Iinclude -o $@ demo/vmdemo.c

$(BUILD)/sysroot/%: $(GLIBC_DIR)/% | $(BUILD)
	mkdir -p $(BUILD)/sysroot
	cp $< $@

cache/busybox:
	@echo "guest/cache/busybox is missing: run scripts/fetch-guest.sh first" >&2
	@false

$(BUILD)/forkdemo: demo/forkdemo.c demo/workload.h include/genid.h | $(BUILD)
	$(CC) $(CFLAGS) -Iinclude -o $@ demo/forkdemo.c

$(BUILD)/libgenidshim.so: shim/genid_shim.c include/genid.h include/genid_mmio.h | $(BUILD)
	$(CC) $(CFLAGS) -Iinclude -fPIC -shared -o $@ shim/genid_shim.c -ldl

$(BUILD):
	mkdir -p $@

clean:
	rm -rf $(BUILD)

.PHONY: all clean initramfs

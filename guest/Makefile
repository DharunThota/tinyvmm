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

$(BUILD)/initramfs.cpio: initramfs/files.list initramfs/init initramfs/snapshot-now tools/mkcpio.py cache/busybox | $(BUILD)
	python3 -I tools/mkcpio.py initramfs/files.list $@ .

cache/busybox:
	@echo "guest/cache/busybox is missing: run scripts/fetch-guest.sh first" >&2
	@false

$(BUILD)/forkdemo: demo/forkdemo.c include/genid.h | $(BUILD)
	$(CC) $(CFLAGS) -Iinclude -o $@ demo/forkdemo.c

$(BUILD)/libgenidshim.so: shim/genid_shim.c include/genid.h | $(BUILD)
	$(CC) $(CFLAGS) -Iinclude -fPIC -shared -o $@ shim/genid_shim.c -ldl

$(BUILD):
	mkdir -p $@

clean:
	rm -rf $(BUILD)

.PHONY: all clean initramfs

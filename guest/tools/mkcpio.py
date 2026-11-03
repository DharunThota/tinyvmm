#!/usr/bin/env python3
"""
mkcpio.py - build an initramfs (newc cpio) from a gen_init_cpio file list.

Usage: mkcpio.py LIST OUT [BASEDIR]

Why not `cpio -o`: the guest needs a /dev/console character device in its
initramfs, and creating device nodes needs root (mknod). C4 forbids root. So this
writes the archive format directly, the same way the kernel's own
usr/gen_init_cpio does; the list file uses that tool's syntax:

    dir   <name> <mode> <uid> <gid>
    nod   <name> <mode> <uid> <gid> <c|b> <major> <minor>
    file  <name> <source> <mode> <uid> <gid>
    slink <name> <target> <mode> <uid> <gid>

Output is deterministic: every mtime is 0 and inode numbers are assigned in list
order, so identical inputs give a byte-identical archive.

Format reference: Documentation/driver-api/early-userspace/buffer-format.rst
(the "newc" format: magic 070701, thirteen 8-digit hex fields, name, data, each
padded to a 4-byte boundary, terminated by an entry named TRAILER!!!).
"""
import os
import stat
import sys

def pad4(n):
    return (4 - n % 4) % 4

def entry(ino, mode, uid, gid, nlink, name, data=b"", rdevmajor=0, rdevminor=0):
    name_b = name.encode() + b"\0"
    fields = [ino, mode, uid, gid, nlink, 0,  # mtime 0: reproducible
              len(data), 0, 0, rdevmajor, rdevminor, len(name_b), 0]
    header = b"070701" + b"".join(b"%08X" % f for f in fields)
    out = header + name_b
    out += b"\0" * pad4(len(out))
    out += data
    out += b"\0" * pad4(len(data))
    return out

def main():
    if len(sys.argv) not in (3, 4):
        sys.exit("usage: mkcpio.py LIST OUT [BASEDIR]")
    listfile, outfile = sys.argv[1], sys.argv[2]
    base = sys.argv[3] if len(sys.argv) == 4 else os.path.dirname(listfile)

    archive = bytearray()
    ino = 1
    with open(listfile) as f:
        for lineno, line in enumerate(f, 1):
            parts = line.split()
            if not parts or parts[0].startswith("#"):
                continue
            kind, name = parts[0], parts[1].lstrip("/")
            try:
                if kind == "dir":
                    mode, uid, gid = int(parts[2], 8), int(parts[3]), int(parts[4])
                    archive += entry(ino, stat.S_IFDIR | mode, uid, gid, 2, name)
                elif kind == "nod":
                    mode, uid, gid = int(parts[2], 8), int(parts[3]), int(parts[4])
                    ftype = {"c": stat.S_IFCHR, "b": stat.S_IFBLK}[parts[5]]
                    archive += entry(ino, ftype | mode, uid, gid, 1, name,
                                     rdevmajor=int(parts[6]), rdevminor=int(parts[7]))
                elif kind == "file":
                    with open(os.path.join(base, parts[2]), "rb") as src:
                        data = src.read()
                    mode, uid, gid = int(parts[3], 8), int(parts[4]), int(parts[5])
                    archive += entry(ino, stat.S_IFREG | mode, uid, gid, 1, name, data)
                elif kind == "slink":
                    mode, uid, gid = int(parts[3], 8), int(parts[4]), int(parts[5])
                    archive += entry(ino, stat.S_IFLNK | mode, uid, gid, 1, name,
                                     parts[2].encode())
                else:
                    sys.exit(f"{listfile}:{lineno}: unknown entry type {kind!r}")
            except (IndexError, ValueError, KeyError) as e:
                sys.exit(f"{listfile}:{lineno}: malformed entry ({e}): {line.strip()}")
            ino += 1

    archive += entry(0, 0, 0, 0, 1, "TRAILER!!!")
    with open(outfile, "wb") as out:
        out.write(archive)

if __name__ == "__main__":
    main()

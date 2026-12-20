#!/usr/bin/env python3
"""Writes a state/gc/condemned file (the envelope of lunix-format gcfile.rs, body version 1) that lists one segment.

usage: condemned.py FILE SEGMENT_HEX BYTES   (SEGMENT_HEX: the 16 hex digits of the file name under segments/)
       condemned.py --selftest

The device cell x1c.sh plants it with the daemon stopped, for a segment that is still referenced and whose bucket object it
removed: the collector finds a listed object that is referenced, which is the repair path (sync.repair.*,
gc.remote.repair.*). The same events the in-process cell X1-A scripts (tests/exit2_x1.rs, Prov::Repair).
"""
import struct
import sys

MAGIC = b"LUNIXGCC"
VER = 1
BODY_VER = 1
KIND_SEGMENT = 1


def _table():
    t = []
    for i in range(256):
        c = i
        for _ in range(8):
            c = (c >> 1) ^ 0x82F63B78 if c & 1 else c >> 1
        t.append(c)
    return t


_T = _table()


def crc32c(data: bytes) -> int:
    c = 0xFFFFFFFF
    for b in data:
        c = _T[(c ^ b) & 0xFF] ^ (c >> 8)
    return c ^ 0xFFFFFFFF


def encode(seg: int, nbytes: int, condemned_at_ms: int = 1) -> bytes:
    body = struct.pack("<I", 1) + struct.pack("<BQQQ", KIND_SEGMENT, seg, condemned_at_ms, nbytes)
    head = MAGIC + struct.pack("<HHI", VER, BODY_VER, len(body)) + body
    return head + struct.pack("<I", crc32c(head))


def main(argv):
    if argv[1:] == ["--selftest"]:
        assert crc32c(b"123456789") == 0xE3069283, "crc32c check value"
        b = encode(0x2000000EE, 4096)
        assert b[:8] == MAGIC and len(b) == 8 + 8 + 4 + 25 + 4, len(b)
        assert struct.unpack("<I", b[-4:])[0] == crc32c(b[:-4])
        print("ok")
        return 0
    if len(argv) != 4:
        print(__doc__, file=sys.stderr)
        return 2
    seg = int(argv[2], 16)
    n = int(argv[3])
    if n <= 0:
        print("condemned.py: the byte count must be positive", file=sys.stderr)
        return 2
    with open(argv[1], "wb") as f:
        f.write(encode(seg, n))
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv))

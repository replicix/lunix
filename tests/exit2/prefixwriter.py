#!/usr/bin/env python3
"""The prefix-writer of the exit2 device cells (plan M17 X1, check 4).

    prefixwriter.py FILE ACKLOG [--interval-ms 100] [--max N]

Appends one checksummed record per interval to FILE and fsyncs after each
append; after the fsync returned, one line "k monotonic_ns" goes to ACKLOG
(flushed, not fsynced: the log only says what the writer was told). A crash may
cut the file at any record boundary but may never leave a hole, so what
survives must be records 0..m with m at least the last acknowledged counter
minus what the bounded RPO allows. SIGTERM ends it between two records.

Record k is 64 bytes: magic 8, k 8, seed 8, pad 32 (a hash chain of k), crc32 8.
"""
import os
import signal
import struct
import sys
import time
import zlib

MAGIC = 0x5846325052454658  # "XF2PREFX"
REC = 64


def record(k, seed):
    pad = bytearray()
    h = (seed ^ (k * 0x9E3779B97F4A7C15)) & 0xFFFFFFFFFFFFFFFF
    for _ in range(4):
        h = (h * 6364136223846793005 + 1442695040888963407) & 0xFFFFFFFFFFFFFFFF
        pad += struct.pack("<Q", h)
    body = struct.pack("<QQQ", MAGIC, k, seed) + bytes(pad)
    return body + struct.pack("<Q", zlib.crc32(body))


stop = False


def main():
    global stop
    a = sys.argv[1:]
    if len(a) < 2:
        sys.exit("usage: prefixwriter.py FILE ACKLOG [--interval-ms N] [--max N] [--seed N]")
    path, ack = a[0], a[1]
    iv, mx, seed = 100, None, 1
    i = 2
    while i < len(a):
        if a[i] == "--interval-ms":
            iv = int(a[i + 1])
        elif a[i] == "--max":
            mx = int(a[i + 1])
        elif a[i] == "--seed":
            seed = int(a[i + 1])
        else:
            sys.exit("prefixwriter: bad argument " + a[i])
        i += 2

    def term(*_):
        global stop
        stop = True

    signal.signal(signal.SIGTERM, term)
    signal.signal(signal.SIGINT, term)
    fd = os.open(path, os.O_WRONLY | os.O_CREAT | os.O_APPEND, 0o600)
    log = open(ack, "a", buffering=1)
    k = os.fstat(fd).st_size // REC
    nxt = time.monotonic()
    while not stop and (mx is None or k < mx):
        os.write(fd, record(k, seed))
        os.fsync(fd)
        log.write("%d %d\n" % (k, time.monotonic_ns()))
        k += 1
        nxt += iv / 1000.0
        d = nxt - time.monotonic()
        if d > 0:
            time.sleep(d)
        else:
            nxt = time.monotonic()
    os.close(fd)


if __name__ == "__main__":
    main()

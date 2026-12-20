#!/usr/bin/env python3
"""Checks the prefix-writer's file after a crash (plan M17 X1, check 4).

    verify_prefix.py FILE ACKLOG [--seed N] [--cut-ns T] [--slack-ns S]

Contiguity: the file is records 0..m, each valid and in order; a partial last
record (a torn append) is tolerated only as the very last bytes, anything else
after a bad record is a violation. Bounded loss: with --cut-ns (the monotonic
time of the crash) every counter acknowledged at least --slack-ns before it must
be present (m > k). Prints "records=m acked=a" and exits 0 when clean, 1 on a
violation (reasons on stderr), 2 on a usage error.
"""
import sys
import zlib

sys.dont_write_bytecode = True  # a root run must not leave a root-owned __pycache__ in the synced tree
sys.path.insert(0, __import__("os").path.dirname(__import__("os").path.abspath(__file__)))
from prefixwriter import REC, record  # noqa: E402


def check(data, seed):
    """-> (m, problems): m valid records in order from 0."""
    m = 0
    problems = []
    n = len(data) // REC
    while m < n and data[m * REC:(m + 1) * REC] == record(m, seed):
        m += 1
    tail = data[m * REC:]
    # allowed after the last whole record: nothing, or a torn append (a proper
    # prefix of the next record); anything else is a hole or a bad record
    if tail and not (len(tail) < REC and tail == record(m, seed)[:len(tail)]):
        problems.append("bytes after record %d are not a prefix of record %d (%d bytes)" % (m - 1, m, len(tail)))
    return m, problems


def main():
    a = sys.argv[1:]
    if len(a) < 2:
        print(__doc__, file=sys.stderr)
        return 2
    path, ack = a[0], a[1]
    seed, cut, slack = 1, None, 0
    i = 2
    while i < len(a):
        if a[i] == "--seed":
            seed = int(a[i + 1])
        elif a[i] == "--cut-ns":
            cut = int(a[i + 1])
        elif a[i] == "--slack-ns":
            slack = int(a[i + 1])
        else:
            return 2
        i += 2
    data = open(path, "rb").read()
    m, problems = check(data, seed)
    acked, must = 0, 0
    for line in open(ack):
        f = line.split()
        if len(f) != 2:
            continue  # a torn last line of the log itself
        k, t = int(f[0]), int(f[1])
        acked = max(acked, k + 1)
        if cut is not None and t <= cut - slack:
            must = max(must, k + 1)
    if cut is not None and m < must:
        problems.append("records=%d but counter %d was acknowledged %d ms before the crash" % (m, must - 1, slack // 1_000_000))
    print("records=%d acked=%d must=%d" % (m, acked, must))
    for p in problems:
        print("violation: " + p, file=sys.stderr)
    return 1 if problems else 0


if __name__ == "__main__":
    sys.exit(main())

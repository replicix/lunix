#!/usr/bin/env python3
"""A TCP forwarder in front of MinIO for the exit2 cells (plan M17, design 4.2).

    python3 -I tcpgate.py --listen 127.0.0.1:PORT --target 127.0.0.1:PORT \
        --ctl PATH.sock [--log PATH] [--ready PATH]

It forwards bytes unchanged and follows the HTTP/1.1 exchange on each
connection only to count requests per method, to log "time method path status"
(never a header, so never a credential), and to hold a request.

Control socket (a Unix socket; one command line per connection, one reply):
  mode                         the current mode
  mode pass | mode partition   partition: open connections are reset, new ones
                               are closed at once (a bucket that does not answer)
  hold METHODS [N [SUBSTR]]    park the next N (default 1) requests whose method is
                               one of METHODS (comma list) and whose target (path
                               and query) contains SUBSTR, before they reach the
                               server (hold-and-release)
  release                      forward every parked request, unarm hold
  held                         the number of parked requests
  counts                       JSON: requests per method, ranged_get (GETs with a Range header), total,
                               bytes both ways
  reset                        zero the counters
  quit                         stop (open connections are closed)

A held request is parked after its head is read and before any byte of it is
sent on: the server has not seen it, so a late release is a late request.
"""
import argparse
import asyncio
import json
import os
import sys
import time

CRLF2 = b"\r\n\r\n"


class State:
    def __init__(self):
        self.partition = False
        self.hold_methods = ()
        self.hold_match = ""
        self.hold_left = 0
        self.parked = []  # asyncio.Event
        self.counts = {}
        self.ranged = 0  # GETs that carry a Range header
        self.total = 0
        self.up = 0
        self.down = 0
        self.conns = set()
        self.log = None
        self.stop = asyncio.Event()

    def count(self, method):
        self.counts[method] = self.counts.get(method, 0) + 1
        self.total += 1


def hdrs(head):
    out = {}
    for line in head.split(b"\r\n")[1:]:
        k, _, v = line.partition(b":")
        if k:
            out[k.strip().lower()] = v.strip()
    return out


async def read_head(r):
    try:
        return await r.readuntil(CRLF2)
    except asyncio.IncompleteReadError as e:
        if e.partial:
            raise
        return None


async def relay_body(r, w, h, st, up, head_only=False, status=None):
    """Copies one message body; returns when the message is complete."""
    if head_only or (status is not None and (status in (204, 304) or 100 <= status < 200)):
        return
    te = h.get(b"transfer-encoding", b"").lower()
    if b"chunked" in te:
        while True:
            line = await r.readuntil(b"\r\n")
            w.write(line)
            n = int(line.split(b";")[0].strip() or b"0", 16)
            if n == 0:
                # trailers until an empty line
                while True:
                    t = await r.readuntil(b"\r\n")
                    w.write(t)
                    if t == b"\r\n":
                        break
                break
            data = await r.readexactly(n + 2)
            w.write(data)
            add_bytes(st, up, len(data))
            await w.drain()
        await w.drain()
        return
    cl = h.get(b"content-length")
    if cl is None:
        if status is not None:  # a response with no length ends at close
            while True:
                data = await r.read(65536)
                if not data:
                    return
                w.write(data)
                add_bytes(st, up, len(data))
                await w.drain()
        return
    left = int(cl)
    while left:
        data = await r.read(min(left, 65536))
        if not data:
            raise asyncio.IncompleteReadError(b"", left)
        w.write(data)
        left -= len(data)
        add_bytes(st, up, len(data))
        await w.drain()


def add_bytes(st, up, n):
    if up:
        st.up += n
    else:
        st.down += n


def clean_path(target):
    # the path only; a query string can carry a signature (presigned URLs)
    return target.split(b"?", 1)[0].decode("latin-1")


async def handle(cr, cw, args, st):
    task = asyncio.current_task()
    if st.partition:
        cw.close()
        return
    try:
        sr, sw = await asyncio.open_connection(*args.target)
    except OSError:
        cw.close()
        return
    st.conns.add((cw, sw, task))
    pending = asyncio.Queue()  # (method, path) per request awaiting its response

    async def up():
        while True:
            head = await read_head(cr)
            if head is None:
                break
            line = head.split(b"\r\n", 1)[0].split(b" ")
            method = line[0].decode("latin-1")
            raw = line[1].decode("latin-1") if len(line) > 1 else ""
            path = clean_path(line[1]) if len(line) > 1 else ""
            h = hdrs(head)
            st.count(method)
            if method == "GET" and b"range" in h:
                st.ranged += 1
            if st.hold_left > 0 and method in st.hold_methods and st.hold_match in raw:
                st.hold_left -= 1
                ev = asyncio.Event()
                st.parked.append(ev)
                await ev.wait()
                st.parked.remove(ev)
            await pending.put((method, path, time.time()))
            sw.write(head)
            add_bytes(st, True, len(head))
            await sw.drain()
            if h.get(b"expect", b"").lower() == b"100-continue":
                pass  # the server answers 100; the body follows from the client
            await relay_body(cr, sw, h, st, True)
        sw.write_eof() if sw.can_write_eof() else None

    async def down():
        while True:
            head = await read_head(sr)
            if head is None:
                break
            status = int(head.split(b" ", 2)[1])
            h = hdrs(head)
            cw.write(head)
            add_bytes(st, False, len(head))
            await cw.drain()
            if 100 <= status < 200:
                continue
            try:
                method, path, t0 = pending.get_nowait()
            except asyncio.QueueEmpty:
                method, path, t0 = "?", "?", time.time()
            await relay_body(sr, cw, h, st, False, head_only=(method == "HEAD"), status=status)
            if st.log:
                st.log.write("%.3f %s %s %d\n" % (t0, method, path, status))
                st.log.flush()
        cw.write_eof() if cw.can_write_eof() else None

    try:
        await asyncio.gather(up(), down())
    except (asyncio.IncompleteReadError, ConnectionError, asyncio.CancelledError, OSError, ValueError):
        pass
    finally:
        st.conns.discard((cw, sw, task))
        for w in (cw, sw):
            try:
                w.close()
            except Exception:
                pass


def reset_all(st):
    for cw, sw, task in list(st.conns):
        task.cancel()
        for w in (cw, sw):
            try:
                w.transport.abort()
            except Exception:
                pass


async def control(r, w, st):
    try:
        line = (await asyncio.wait_for(r.readline(), 5)).decode().split()
        cmd = line[0] if line else ""
        if cmd == "mode" and len(line) == 2 and line[1] in ("pass", "partition"):
            st.partition = line[1] == "partition"
            if st.partition:
                reset_all(st)
            out = "ok"
        elif cmd == "mode" and len(line) == 1:
            out = "partition" if st.partition else "pass"
        elif cmd == "hold" and len(line) in (2, 3, 4):
            st.hold_methods = tuple(m.upper() for m in line[1].split(","))
            st.hold_left = int(line[2]) if len(line) >= 3 else 1
            st.hold_match = line[3] if len(line) == 4 else ""
            out = "ok"
        elif cmd == "release":
            st.hold_left = 0
            for ev in list(st.parked):
                ev.set()
            out = "ok"
        elif cmd == "held":
            out = str(len(st.parked))
        elif cmd == "counts":
            out = json.dumps({"methods": st.counts, "total": st.total, "bytes_up": st.up,
                              "bytes_down": st.down, "held": len(st.parked),
                              "ranged_get": st.ranged}, sort_keys=True)
        elif cmd == "reset":
            st.counts, st.total, st.up, st.down, st.ranged = {}, 0, 0, 0, 0
            out = "ok"
        elif cmd == "quit":
            st.stop.set()
            out = "ok"
        else:
            out = "error: unknown command"
    except Exception as e:  # a bad control line must not stop the gate
        out = "error: %s" % type(e).__name__
    w.write((out + "\n").encode())
    try:
        await w.drain()
    except ConnectionError:
        pass
    w.close()


def addr(s):
    h, _, p = s.rpartition(":")
    return h, int(p)


async def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--listen", required=True, type=addr)
    ap.add_argument("--target", required=True, type=addr)
    ap.add_argument("--ctl", required=True)
    ap.add_argument("--log")
    ap.add_argument("--ready")
    args = ap.parse_args()
    for h, _ in (args.listen, args.target):
        if h not in ("127.0.0.1", "localhost", "::1"):
            sys.exit("tcpgate: loopback addresses only")
    st = State()
    if args.log:
        st.log = open(args.log, "a", buffering=1)
    if os.path.exists(args.ctl):
        os.unlink(args.ctl)
    srv = await asyncio.start_server(lambda r, w: handle(r, w, args, st), *args.listen)
    old = os.umask(0o077)
    ctl = await asyncio.start_unix_server(lambda r, w: control(r, w, st), path=args.ctl)
    os.umask(old)
    if args.ready:
        open(args.ready, "w").write("ready\n")
    await st.stop.wait()
    srv.close()
    ctl.close()
    reset_all(st)
    for ev in list(st.parked):
        ev.set()
    if os.path.exists(args.ctl):
        os.unlink(args.ctl)


if __name__ == "__main__":
    asyncio.run(main())

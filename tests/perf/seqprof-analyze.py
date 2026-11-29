#!/usr/bin/env python3
"""seqprof analysis (run locally on a pulled result dir; reads files only).
usage: seqprof-analyze.py OUTDIR   (OUTDIR = seqprof-<mode>-out: partA/, rawpre/, rawpost/, devstat.tsv, side/)
Per seqw cell: fio rate, device bytes written over the cell window (status-before .. status-idle10 file times, devstat.tsv),
guest bytes, stored (compressed) bytes, map bytes, amplification, device-ceiling rate = raw rate / amplification."""
import json, os, sys, glob, statistics as st

out = sys.argv[1]

def jl(p):
    return json.load(open(p))

def devstat(p):
    rows = []
    for line in open(p):
        f = line.split()
        if len(f) >= 8:
            rows.append((float(f[0]), int(f[7]) * 512))  # write sectors -> bytes (col 8: ts + 7th stat field)
    return rows

def dev_at(rows, t):
    best = min(rows, key=lambda r: abs(r[0] - t))
    return best[1]

def get(d, *keys):
    for k in keys:
        if d is None:
            return None
        d = d.get(k)
    return d

def find_key(d, key):
    if isinstance(d, dict):
        for k, v in d.items():
            if k == key:
                return v
            r = find_key(v, key)
            if r is not None:
                return r
    return None

rows = devstat(os.path.join(out, "devstat.tsv")) if os.path.exists(os.path.join(out, "devstat.tsv")) else []
raw = {}
for side in ("rawpre", "rawpost"):
    p = os.path.join(out, side, "rawbase.tsv")
    if os.path.exists(p):
        for line in list(open(p))[1:]:
            f = line.rstrip("\n").split("\t")
            if f[0] == "seqw":
                raw.setdefault(side, []).append(float(f[3]))
print("raw seqw bytes/s:", {k: [round(x / 1e9, 4) for x in v] for k, v in raw.items()})
# raw device amplification check: window = 35 s before the fio json mtime
for side in ("rawpre", "rawpost"):
    for f in sorted(glob.glob(os.path.join(out, side, "raw", "fio-seqw-rep*.json"))):
        if rows:
            t1 = os.path.getmtime(f); t0 = t1 - 35
            d = dev_at(rows, t1) - dev_at(rows, t0)
            j = json.loads(open(f).read()[open(f).read().index("{"):])
            wb = j["jobs"][0]["write"]["io_bytes"]
            print(f"  {side} {os.path.basename(f)}: device {d/1e9:.2f} GB over ~35 s, fio io_bytes {wb/1e9:.2f} GB (includes ramp)")
rawmed = statistics_med = None
allraw = [x for v in raw.values() for x in v]
rawmed = st.median(allraw) if allraw else None

res = {}
for line in open(os.path.join(out, "partA", "results.jsonl")):
    r = json.loads(line)
    c = r["cell"].split("/")
    if len(c) == 5 and c[3] == "seqw":
        res[r["cell"]] = r
print()
hdr = "cell\tGB/s\tdev GB\tguest GB\tstored GB\tmap GB\tamp\tceiling GB/s\tvs ceiling\tthrottled_ms\tdelayed_writes\tstops"
print(hdr)
tab = {}
for cell, r in sorted(res.items()):
    d = os.path.join(out, "partA", "raw", cell.replace("/", "_"))
    sb = jl(os.path.join(d, "status-before.json")); si = jl(os.path.join(d, "status-idle10.json"))
    t0 = os.path.getmtime(os.path.join(d, "status-before.json")); t1 = os.path.getmtime(os.path.join(d, "status-idle10.json"))
    dev = (dev_at(rows, t1) - dev_at(rows, t0)) if rows else float("nan")
    g = si["stats"]["bytes_written"] - sb["stats"]["bytes_written"]
    sc = si["stats"].get("stored_clen", 0) - sb["stats"].get("stored_clen", 0)
    mp = si["stats"].get("map_bytes_written", 0) - sb["stats"].get("map_bytes_written", 0)
    amp = dev / g if g else float("nan")
    bw = float(r["bw_bytes"])
    ceil = rawmed / amp if rawmed else float("nan")
    d0 = lambda k: (find_key(sb, k) or 0)
    thr = (find_key(si, "throttled_ms") or 0) - d0("throttled_ms"); dly = (find_key(si, "delayed_writes") or 0) - d0("delayed_writes"); stops = (find_key(si, "stops") or 0) - d0("stops")
    print(f"{cell}\t{bw/1e9:.3f}\t{dev/1e9:.1f}\t{g/1e9:.1f}\t{sc/1e9:.1f}\t{mp/1e9:.2f}\t{amp:.2f}\t{ceil/1e9:.3f}\t{bw/ceil if ceil == ceil else float("nan"):.2f}\t{thr}\t{dly}\t{stops}")
print()
for f in sorted(glob.glob(os.path.join(out, "side", "*.blk.tsv"))):
    ent = []
    for line in open(f):
        k, n, b = line.rstrip("\n").split("\t"); kk = k.split(" ")
        if len(kk) != 3: continue
        c, dv, rw = kk; ent.append((c, dv, rw, int(n), int(b)))
    if not ent:
        continue
    ublk = {dv for c, dv, rw, n, b in ent if c == "fio"}   # fio only writes the ublk device
    guest = sum(b for c, dv, rw, n, b in ent if dv in ublk)
    cls = {"journal (lunix-q*)": 0, "store segments (lunix-seal)": 0, "fs journal (jbd2)": 0, "lunix-coord": 0, "kworker/other": 0}
    for c, dv, rw, n, b in ent:
        if dv in ublk: continue
        key = ("journal (lunix-q*)" if c.startswith("lunix-q") else "store segments (lunix-seal)" if c == "lunix-seal"
               else "fs journal (jbd2)" if c.startswith("jbd2") else "lunix-coord" if c == "lunix-coord" else "kworker/other")
        cls[key] += b
    dev = sum(cls.values())
    print(f"{os.path.basename(f)}: guest (ublk) {guest/1e9:.2f} GB in 8 s, device {dev/1e9:.2f} GB, amp {dev/guest if guest else 0:.3f}")
    for k, v in cls.items():
        print(f"   {k:30s} {v/1e9:7.3f} GB  {v/guest if guest else 0:6.3f} x guest  {100*v/dev if dev else 0:5.1f} % of device bytes")

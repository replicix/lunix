# `lunix` command line

Every `lunix` command and flag, from the `clap` definitions in
`crates/lunix-cli/src/`. The protocol behind it is in
[control-protocol.md](control-protocol.md). Run `lunix COMMAND --help` for the
text the binary prints.

```
lunix [--socket PATH] [--timeout T] COMMAND
```

| global flag | default | meaning |
|---|---|---|
| `--socket PATH` | `/run/lunix/ctl.sock` | the control socket of `lunixd` |
| `--timeout T` | `10m` | how long to wait for the daemon's reply (`500ms`, `60s`, `5m`, `1h`). The long calls (`attach`, `detach`, `backend add`, `volume import`) and `quiesce` never use it: the daemon bounds them |

Sizes are digits with an optional `K`, `M`, `G` or `T` suffix (powers of 1024).
Durations are digits with `ms`, `s`, `m` or `h`. Secrets are read from a terminal
prompt, `--passphrase-fd` or a key file, never from the command line or the
environment, and no bucket credential is a CLI concept.

## Exit codes

| code | meaning |
|---|---|
| 0 | success |
| 1 | generic error, including a daemon that cannot be reached |
| 2 | usage error; also `unsupported`, `invalid`, `backend_not_configured`, `clock_skew` |
| 3 | busy (the volume or device is in use); `index_lazy` (a `gc` while the index of an imported volume is still loading) |
| 4 | not found |
| 5 | no space |
| 6 | downgrade, wrong key, rollback, fork, `lease_stale`, `epoch_below_pin` |
| 7 | journal damage found and the attach asked to refuse |
| 8 | bucket unreachable |
| 9 | lease held by another host (`--wait`, or see `--steal`) |
| 10 | `detach --release` did not release the lease: `left_to_expire`, `fenced` or `held` |
| 11 | `still_running`: the daemon stopped waiting for a call, which goes on there (see `lunix status`) |
| 12 | `detach` finished but the volume is not durable (`not_durable`: a referenced bucket object may be missing, or the condemned list was lost), for a detach that asks for the release (not `--no-wait`): keep the local copy |
| 13 | `lease_unreleased`: the lease expired without being released, so waiting does not help (not returned yet) |

Failures print `lunix: CLASS: MESSAGE` on stderr, then, for an attach, a
`hint:` line when there is advice (`lease_held`, `bucket_unreachable`,
`rollback`, `fork`, `fork_unverifiable`, `journal_damage`, `downgrade`,
`wrong_kmk`). `lunix fsck` exits 0 clean, 1 warnings only, 2 at least one error, 64
usage ([fsck.md](fsck.md)). `lunix doctor` exits 0 authority-capable, 1
capable with warnings, 2 not capable, mirror-only, or could not run (a bad
argument included).

## Volumes

### `volume create NAME --size SIZE --dir DIR`

| flag | default | meaning |
|---|---|---|
| `--size SIZE` | required | a multiple of 4096 bytes |
| `--dir DIR` | required | where the volume's files go (made absolute here) |
| `--chunk SIZE` | `64K` | a power of two from 16K to 1M |
| `--encrypt` / `--integrity` / `--plain` | integrity | mutually exclusive. The default writes a random key to `<dir>/<uuid>/integrity.key` (0600); `--plain` has no key material and refuses `--key-file` and `--passphrase` |
| `--passphrase`, `--passphrase-fd FD` | | add a passphrase slot |
| `--key-file FILE` | | use this key file for the first slot |
| `--compress POLICY` | `auto` | `auto`, `lz4`, `zstd:N` (-7 to 22), `none` |
| `--id-len BYTES` | `16` | map id prefix, 16 or 32 |
| `--store-max-percent N` | daemon's `store_max_percent` (200) | cap of the local store as a percentage of the size, 100 to 10000, 0 for none |

### `volume list [--json]`

### `volume import NAME URL --dir DIR`

Makes a local volume from a bucket. The index loads lazily and warms in the
daemon; the attach of an imported volume takes about ten seconds while the lazy
index loads (measured, see the
[wire report](../plans/v1/reports/p2-wire.md)).

| flag | meaning |
|---|---|
| `--dir DIR` | required, made absolute |
| `--backend ID` | the id the volume gets (`main` when absent) |
| `--key-file FILE`, `--passphrase`, `--passphrase-fd FD`, `--fingerprint HEX` | unlock material and the expected key fingerprint (32 hex digits) |
| `--force` | imports a volume whose CONFIG says it is detached from its backends; prints its consequence and needs `--yes` |
| `--yes` | confirms `--force` (a terminal answer alone does not) |

The URL carries no credentials; one with `user:password@` is refused without
being echoed.

## `attach NAME`

| flag | meaning |
|---|---|
| `--queues N` | 1 to 16 |
| `--depth D` | 1 to 4096 |
| `--cpus LIST` | CPUs of the queue threads, such as `2-5,8` |
| `--max-io-buf SIZE` | at least 256K |
| `--key-file FILE`, `--passphrase`, `--passphrase-fd FD`, `--fingerprint HEX` | unlock material (a key file excludes the passphrase options) |
| `--credential-mode encrypted\|integrity` | the mode of the credential; a passphrase for an integrity volume needs `integrity` |
| `--on-journal-damage wipe\|refuse` | the daemon's default when absent |
| `--allow-unverifiable-fork` | attach although the chain back to this host's rollback floor cannot be walked (audited) |
| `--wait[=DUR]` | backend volume: wait for a held lease or an unreachable bucket. The value needs `=` (`--wait=5m`). Alone (or `--wait=default`) it waits the daemon's default for the volume, the lease ttl plus two clock-skew allowances. Without it there is no wait |
| `--steal` | takes a lease that is still live; the other host's unpublished commits are lost when it is fenced, and its in-flight bucket deletes may still land: this voids the delete fence of that host. Prints that and needs `--yes`. Excludes `--reclaim` |
| `--reclaim` | takes back this host's own unexpired lease using the local record; voids the delete fence of the previous run of this host |
| `--yes` | confirms `--steal` |

On success it prints `attached NAME as DEVICE (N queues, depth D)` and, for a
backend volume, `backend: lease epoch E, reconcile CASE (R rounds)` and the bytes
set aside. A first attach on this host also prints the rollback-floor note. There
is no `--floor-override` flag: the wire field answers `unsupported` (see
[attach-matrix.md](attach-matrix.md#restored-bucket)). A backend attach fails
with `bucket_unreachable` (exit 8, retry with `--wait`), `lease_held` (exit 9),
`clock_skew` (2), `lease_stale`, `epoch_below_pin`, `rollback` or `fork` (6),
`backend_not_configured` (2). A failed attach never releases the lease: it
expires after one ttl and this host retakes it at once with `--reclaim`; an
attach that fails after the EPOCH was written has consumed an epoch.

## `detach NAME`

| flag | meaning |
|---|---|
| `--release` | exit non-zero (10) unless the lease was released. Releasing is the default behaviour of the daemon; the flag only makes the exit code say it |
| `--no-wait` | does not publish the final commit and does not release the lease; the lease expires on its own. Excludes `--release` |

Prints `detached NAME` and, for a backend volume, one of: `lease released at
commit N`; `the lease was left to expire (REASON; N not published)`; `the lease
was fenced by another host`; `the lease is held by another host`; `not durable, the lease was not released
(N repairs of referenced bucket objects pending, the condemned list was lost);
keep the local copy; attach again; the collector repairs on its own passes
(`lunix gc NAME` starts one); STEP` (exit 12 for a detach that asks for the
release, which is the default; exit 12 is not the exit 10 of `--release`
finding the lease left to expire). STEP depends on the cause: with repairs
pending, "detach once `lunix status NAME` shows nothing queued under gc
repair"; with only the lost-list marker, "detach once `lunix gc NAME
--bucket-compare` shows the marker cleared"; with both, both conditions; with
neither, "detach again; if it repeats, `lunix gc NAME --bucket-compare` shows
what the bucket lacks". The volume is detached when this prints, so the first
step is an attach, and one pass is not enough: an entry needs its HEAD after
the settle time, an asynchronous repair, an unlist and a clearing pass, so the
detach may need several attempts (the bound is in `gc.md`). A referenced
object's bucket copy may be gone and this volume's local copy the last one, so
nothing may be destroyed or imported on the strength of this detach. A
`--no-wait` detach leaves the lease to expire without this check and exits 0;
with the lost-list marker standing its reason gains `; the condemned list was
lost: keep the local copy`. Reasons:
`--no-wait`, the final commit did not reach the bucket within the publish bound,
publication stopped, the lease release was not confirmed (or the stop of the
remote half was not idle), the final cut did not cover the journal, the chain
moved after the final cut, the final cut failed. An unknown byte figure prints
as `u64::MAX` (18446744073709551615 bytes). The lease is released only after a
final FULL that covers every write is on the bucket; a detach after a live
`backend add` never releases, see
[attach-matrix.md](attach-matrix.md#after-a-live-backend-add).

## `backend`

- `backend add NAME URL [--id ID] [--role authority] [--accept-warnings] [--keep-store] [--yes]`.
  Adds a bucket to a local volume, under load if the volume is attached. `--id`
  defaults to `main`; `--role` is `authority` (`mirror` is `unsupported`);
  `--accept-warnings` accepts the add's preflight warnings (separate from
  `--yes`); `--keep-store` keeps a full local replica, evicts nothing, and cannot
  be changed back without phase 5; `--yes` answers the plain-volume warning
  without a terminal (without a terminal and without `--yes` the command refuses,
  exit 2, "needs --yes"). The warning is always printed. After an add on a keyed
  volume it prints a note that the bucket holds no key. It also notes that the
  remote garbage collector starts at the next attach and, when the evictor did
  not start, that eviction does too. The credentials come from the daemon's
  environment.
- `backend ls NAME [--json]`: the backends of the newest local CONFIG, no bucket
  call: `ID ROLE STATE AUTHORITY URL`.

## `mode NAME MODE [--interval T] [--max-unsynced SIZE]`

`MODE` is `async`, `local`, `sync` or `write-through`. `--interval` and
`--max-unsynced` apply to `async` only (a usage error otherwise). `async` writes
the values to `volume.json` and takes effect at the next attach; `sync`,
`write-through` and `local` on a volume with a backend are `unsupported`.

## `status [NAME] [--json]`

One volume, or all (no volume: the volumes' statuses one after the other). A
volume with a backend adds lines starting `bucket`:

| line | content |
|---|---|
| `bucket` | the attach note, when the volume is not attached |
| `bucket lease` | lease state word (`claiming`, `held`, `expired`, `fencing`, `fenced`), authority epoch, time valid, holder |
| `bucket fence` | `claiming`, `live`, `fencing`, `fenced` |
| `bucket publish` | publisher state, and `stopped by: ...` for a fatal stop |
| `bucket unsynced` | bytes of at most the bound, oldest age (`n/a` when the daemon has no source) |
| `bucket commits` | published cut seq, authority tip seq |
| `bucket index` | `complete`, or `lazy, N runs left` / `lazy, runs left not counted yet` |
| `bucket warm` | phase and work left |
| `bucket requests` | get, put, list, head, delete, failed (`n/a`: not counted), hedged |
| `bucket cache` | hit ratio (`n/a` before a read), slab, evicted segments, remote read timeouts, cold read-modify-writes |
| `bucket eviction` | `running`, `not started`, `eviction starts at next attach`, `no evictor: condemned list` |
| `bucket trust` | remote state trusted or not for deletes |
| `bucket set aside` | bytes of unpublished commits set aside, when above zero |
| `remote gc` | `armed`, `not armed`, `closed` or `remote gc starts at next attach`; last scan age or `no scan yet`; deletes sent; ambiguous |
| `gc compaction` | `off until the next attach (the remote half closed)`, when it is |
| `gc closed` | which evidence closed: kind evidence, head evidence, commit reads |
| `gc uncondemned`, `gc orphan runs`, `gc backoffs` | shown only when above zero |

Unsourced figures print `n/a`, never zero. `--json` prints the wire body
([control-protocol.md](control-protocol.md#volume_status)).

## Other commands

- `resize NAME SIZE`: grow only.
- `space NAME [--floor X] [--on-full wait|error] [--full-timeout T] [--cache-max SIZE] [--json]`: no option is a query.
- `gc NAME --bucket-compare [--json]`: compares every local sealed object
  (segment, map pack, index run) with one complete LIST of the bucket, once, and
  deletes nothing (a volume with a backend, its remote half adopted; it excludes
  `--dry-run`, `--status`, `--remote-scan`). A LIST absence is confirmed by a
  HEAD; a segment or map pack the bucket lacks is asked of the publisher (put
  back from the local copy, then confirmed), an index run it lacks waits for the
  next FULL that names it. Prints how many objects are on the bucket, of this
  tenure, on the condemned list, repairing, lost and unaccounted, the
  time left before the not-before time (process start plus the remote grace
  floor: nothing is repaired or cleared before it), and what happened to the
  lost-list marker: it stands, it was written (objects the bucket lacks were
  found while none stood), or it was cleared (every object accounted for, the
  list complete, no repair pending). While the marker stands after the compare
  a `next step` line names the first cause that holds: the LIST did not finish;
  lost objects (no local copy that verifies, another size under the same id, or
  a repair that failed for good: publication has stopped and the local copy
  must be kept); the not-before time; queued repairs; listed objects the
  collector owns; an index run waiting for the next FULL.
- `gc NAME [--dry-run] [--status] [--remote-scan] [--json]`: a pass on request, a
  dry run (changes nothing), or the collector's state. `--remote-scan` (a volume
  with a backend, with the half adopted) lists the bucket first and prints what
  it holds by kind: packs, runs, commits, evidence, unknown keys, and whether the
  listing completed. `--dry-run` on a backend volume is `unsupported` (use
  `fsck --bucket`). `--remote-scan` excludes `--status`; `--dry-run` excludes
  `--status`. A pass on a volume whose index is still lazy is refused until the
  warm-up finishes.
- `fsck NAME [--dir DIR] [--deep] [--rebuild-index] [--repair [--gc] [--truncate-tip] [--reset-floor] [--delete-orphans] [--repair-pins]] [--bucket URL [--volume UUID] [--sample N%] [--rate B/s] [--retain-last N]] [--key-file FILE] [--passphrase] [--passphrase-fd FD] [--json]`:
  see [fsck.md](fsck.md). `--bucket` is read only, works on an attached volume,
  conflicts with the repair flags, and reads the bucket credentials from
  `LUNIX_S3_FSCK_ACCESS_KEY_ID` and `LUNIX_S3_FSCK_SECRET_ACCESS_KEY` (or the
  AWS chain), with `LUNIX_S3_FSCK_{ENDPOINT,REGION,PATH_STYLE,ALLOW_HTTP}` for
  what the URL does not say.
- `key ls NAME`, `key add-slot NAME`, `key rm-slot NAME --slot N`: the key slots
  of a detached volume (`--dir`, `--unlock-key-file`, `--unlock-passphrase`,
  `--unlock-passphrase-fd`, `--key-file`, `--passphrase`, `--json` where they
  apply).

## `doctor URL [--json] [--thorough] [--id ID]`

Probes a bucket in the CLI process, without a daemon: may it be an authority,
and how fast is it. The URL is
`s3://BUCKET[/PREFIX][?region=R&endpoint=URL&path_style=1&allow_http=1]`. The
credentials come from the CLI user's environment (`LUNIX_S3_<ID>_ACCESS_KEY_ID`,
`_SECRET_ACCESS_KEY`, `_SESSION_TOKEN`; `--id` default `doctor`) or the AWS
credential chain. Everything it writes goes under `PREFIX/lunix-doctor/<run-id>/`
and is removed. A default run sends at most 400 requests and moves at most 64 MiB;
`--thorough` raises that to 10000 requests and 3 GB (20 create and 100 swap rounds,
16 MiB objects).

## Running `lunixd`

```
lunixd [--config PATH]              serve (default /etc/lunix/lunixd.toml)
lunixd --list-crashpoints           print the crash points of this build
lunixd ctl [--socket PATH] [JSON]   send one raw request (JSON, or - for stdin)
lunixd check --dir VOLDIR           offline self-check of a detached volume
```

`lunixd check` refuses a volume whose newest local CONFIG names a backend and
points to `fsck` (`fsck --bucket`). A request with a `passphrase` is refused on
the command line of `lunixd ctl`; pass it on stdin.

### Credentials

A backend's keys come from the **daemon's own environment**, never from
`lunixd.toml`, a request or the CLI. Per backend `<id>`, the first hit wins:

1. `<prefix>_ACCESS_KEY_ID`, `<prefix>_SECRET_ACCESS_KEY` and optionally
   `<prefix>_SESSION_TOKEN`, where `<prefix>` is `backend.<id>.env_prefix`,
   default `LUNIX_S3_<ID>` (`<ID>` is the id in upper case, every other
   character `_`). One key without the other is an error.
2. `backend.<id>.profile`: the static keys of that profile of the shared
   credentials file (`AWS_SHARED_CREDENTIALS_FILE`, else `$HOME/.aws/credentials`);
   a missing profile is an error, never a fall-through. SSO and role profiles are
   not supported.
3. Neither set: with `backend.<id>.chain = true` the AWS credential chain
   decides when the client opens. Without it (the default) the backend is
   refused with `invalid`; the chain is never a silent fall-through.

Error texts name variables and profiles, never values. Two backends may not
share a prefix.

### `lunixd.toml`

A flat file of `key = value` lines (strings in double quotes, integers,
`true`/`false`, `#` comments); a section header, an unknown key or a malformed
value is an error. The phase 1 keys are tabled in the module doc of
`crates/lunixd/src/config.rs`. The keys of a volume with a bucket:

| key | default | meaning |
|---|---|---|
| `backend.<id>.endpoint` | none | endpoint URL of a non-AWS provider (`http://` needs `allow_http`) |
| `backend.<id>.region` | none | region; unset leaves it to the AWS chain |
| `backend.<id>.path_style` | `false` | path-style addressing |
| `backend.<id>.allow_http` | `false` | allow a plain `http://` endpoint (loopback MinIO) |
| `backend.<id>.env_prefix` | `LUNIX_S3_<ID>` | environment prefix of the credentials |
| `backend.<id>.profile` | none | credentials-file profile |
| `backend.<id>.chain` | `false` | `true` lets the AWS credential chain sign when the environment and the profile give no keys |
| `s3_threads` | 4 | worker threads of the bucket runtime, built at the first backend use; 1 to 64 |
| `gc_remote_grace_ms` | 240000 | the one grace of the tier's delete marks and of the remote half of GC; above 0; has a floor, below |
| `gc_remote_scan_ms` | 604800000 (7 days) | longest age of the last full bucket scan before the driver scans again |
| `gc_remote_get_rate` | `"gc_rate"` | bytes per second compaction may GET from the bucket; `"gc_rate"` follows the volume, an integer above 0 is explicit |
| `detach_publish_timeout_ms` | 120000 | bound of a detach's publish drain, also the drain an attach may need for a backlog |
| `detach_cut_bound_ms` | 30000 | bound of a detach's final cut |
| `detach_drain_probe_ms` | 5000 | how often a detach with stalled writes probes until the device is gone |
| `remote_stop_bound_ms` | 40000 | bound of the remote half's stop before a release |
| `remote_stop_join_ms` | 5000 | bound of each join while it stops |
| `quiesce_publish_ms` | 5000 | best-effort publish drain at a quiesce (SIGTERM); 0 turns it off |
| `attach_poll_ms` | 2000 | slice of every wait loop of an attach (SIGTERM waits at most one slice) |
| `startup_attach_wait_ms` | 0 | how long startup recovery of a backend volume waits for the bucket |
| `evict_batch_bytes` | 8388608 | slab bytes the evictor drops per step; at least 2 MiB |
| `evict_segment_batch` | 4 | segments proven (HEAD) and made durable together; 1 to 64 |
| `evict_trickle_ms` | 1000 | the evictor's background trickle |
| `evict_guard_margin_ms` | 30000 | lease time the evictor's guard needs before it frees a local copy; keep it below `lease.ttl_ms` |
| `timeouts.engine_ms` | derived | the engine's final-commit watchdog. Unset: 120000 for a local volume and the detach bound for a backend volume. A value below that bound is refused at load |

`gc_remote_grace_ms` has a floor: the client's call span for a PUT of 32 MiB
(its call cap plus the body at the minimum rate) plus the lease's
clock-skew allowance, 72 s with the defaults (the default floor and the
documented minimum; the default grace is 240 s), so that an object a PUT of this host may still be putting has landed
or failed before the grace ends. It is checked at config load against the
defaults and again at each attach against the client that attach built and the
volume's skew allowance; a value below it is refused. The same single value is
the grace of the tier and of the half. Index runs and map packs may be larger
than 32 MiB; a condemned one waits at least the call span of its own size plus
the allowance (see "One grace" in [gc.md](gc.md)).

The detach bound is `remote_stop_bound_ms + detach_cut_bound_ms +
detach_publish_timeout_ms + 4 x remote_stop_join_ms` plus the 10 s release cap
and a 30 s margin (250 s with the defaults). The four joins are those of the
stop's last phase (the retired half, the publisher, the renewer, the tier).

With a backend configured, `quiesce_timeout_ms` (default 45000) must exceed
`quiesce_publish_ms + 4 x remote_stop_join_ms` plus 5 s reserved for the
engine's local final commit, one more `remote_stop_join_ms` of headroom for the
remote stop and a 2 s slack for the time between the stages (37 s with the
defaults), or the load is refused (and a backend attach refuses the same
sum); the rest is the budget of the remote stop.

### Unit file stop timeout

A stop (SIGTERM) quiesces the volumes one after the other, each up to
`quiesce_timeout_ms` (45 s by default). Set `TimeoutStopSec=` in the `lunixd`
unit file above `quiesce_timeout_ms` times the number of volumes the daemon
serves: `TimeoutStopSec=90` for two volumes with the default timeout, and
more as volumes are added (it must be strictly above the product, not equal
to it). A shorter value has the service manager kill the daemon in the middle
of a quiesce: the volumes are then recovered as after a crash and nothing was
released. The daemon never changes its unit. At start, and again whenever a
call has grown the volume count, it reads the unit's value and logs a warning
when it does not cover the count; when the value cannot be read (not started by
systemd, a control-group layout it does not read) it says so at debug level.

### Unit file environment

Set these in the `lunixd` unit file:

```
Environment=MALLOC_ARENA_MAX=2
Environment=MALLOC_MMAP_THRESHOLD_=131072
```

`lunixd` denies `unsafe`, so `mallopt` is not an option. With glibc's defaults
the arenas multiply to the cap (128 on a 16-CPU host) and the daemon keeps freed
memory in them. Measured with both settings together on a 1 GiB write plus
publish (the same throughput in both runs): the peak resident set of the write
dropped from 1.27 to 0.80 GiB and the resident set left after the detach from 384
to 141 MiB (full run: peak 1689 to 1080 MiB). The effect is the arena cap; the
threshold line is a precaution whose separate effect was not isolated. On the
import path the settings change almost nothing. They do not bound the base of
0.5 to 1.0 GiB per attached backend volume; budget about 1.1 GiB per volume of
this shape. Details: [wire report](../plans/v1/reports/p2-wire.md#measure).

Stopping the daemon (SIGTERM) is not a handoff: it does not release the
lease; the restart reclaims it from the local record. Use `detach` to hand a
volume to another host.

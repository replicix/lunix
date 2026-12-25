# Control protocol

The protocol between `lunix` (and `lunixd ctl`) and `lunixd` on the control
socket. The types are in `crates/lunix-iface/src/ctl/` (`msg.rs`, `bucket.rs`,
`frame.rs`, `secret.rs`, `unsupported.rs`); this page lists what they do.
The command line that uses it is in [cli.md](cli.md). The protocol version is
`1`; Lunix is work in progress and the protocol has no compatibility promise
beyond that number.

## Framing and envelope

- A frame is a `u32` big-endian length, then that many bytes of one JSON object.
  The length is checked against `MAX_FRAME` (1 MiB) before anything is allocated;
  a zero length, a longer frame or a truncated one is answered once with `invalid`
  (id 0) and the connection is closed. A connection idle for `conn_idle_timeout_ms`
  (60 s) is closed by the daemon.
- Request: `{"v":1,"id":7,"method":"attach","params":{...}}`. Unit methods
  (`ping`, `volume_list`, `quiesce_all`) carry no `params`.
- Response: `{"v":1,"id":7,"ok":{"type":"attached",...}}` or
  `{"v":1,"id":7,"err":{"code":"busy","message":"..."}}`. The `id` is echoed
  (0 when the request could not be parsed).
- A `v` other than 1 is answered `invalid`. An unparsable request is answered
  `invalid` ("malformed request") and the connection stays open.
- Every `params` struct rejects unknown fields (`deny_unknown_fields`); an unknown
  top-level key beside `v`, `id` and `method` is tolerated. Optional request fields
  are `#[serde(default)]`, so a request of an older client stays valid.
- An unknown `code` decodes as `unknown` in a client (exit 1).
- `Request::validate` runs before any call: failures are answered `invalid`, and a
  refused mutating request is audited ([audit.log](#auditlog)).
- `message` is at most 512 characters, for people, and never holds a secret.
- `busy` (optional, only on a `busy` error, absent otherwise) is the typed
  reason: `{"kind":"stuck_engine","why":"..."}` says an engine of an earlier,
  abandoned attach round still holds the volume (a retry shortly finds it free,
  or the daemon must restart when it could not drop it). A client acts on
  `kind`, never on `message`; an unknown `kind` decodes as `unknown`.
  Clients replace control characters before printing it.

Bounds checked by `validate`:

| field | rule |
|---|---|
| volume `name` | `[A-Za-z0-9._-]`, 1 to 64 bytes, not `.` or `..` |
| paths (`dir`, `key_file`) | absolute, at most 4096 bytes, no NUL |
| `queues` | 1 to 16; `depth` 1 to 4096; `max_io_buf_bytes` 256 KiB to 32 MiB |
| `cpus` | digits, `,` and `-`, at most 256 bytes |
| `size_bytes` (create, resize) | non-zero, multiple of 4096 |
| `chunk_size` | power of two, 16 KiB to 1 MiB; `id_len` 0, 16 or 32; `map_fanout` 256 or 512 |
| `store_max_percent` | 0, or 100 to 10000; zstd level -7 to 22 |
| `url` | 1 to 2048 bytes, no control characters |
| backend `id` | `[a-z0-9._-]`, 1 to 64 bytes |
| `fingerprint` | 32 lowercase hex digits |
| `interval_ms` (mode), `full_timeout_ms` (space) | not 0 |
| key material with mode `plain` | refused |

## Secrets

The only request fields that carry key material are `passphrase` (a `Secret`,
lowercase hex on the wire, at most 4096 bytes) and `key_file` (a path the daemon
reads), both inside `Credential` or `volume_create`. No request, response, log
line, audit line or error string carries a bucket credential: the daemon reads
them from its own environment (see [cli.md](cli.md#running-lunixd)). A test walks
the serde schema of every request and fails on a field named like `key`, `secret`,
`token` or `password` that is not a `Credential`. A bucket URL with userinfo,
query or fragment is refused by the normaliser; only the normalised URL is stored
in CONFIG, status, audit and logs. Never log a serialised request that holds a
`Secret`.

## Requests and responses

`Credential` = `{passphrase?, key_file?, fingerprint?, mode?}` (`mode`:
`encrypted` or `integrity`; with key material and no `mode` it is `encrypted`).

| method | params | success body |
|---|---|---|
| `ping` | none | `pong{version, daemon}` |
| `volume_create` | `name, dir, size_bytes, chunk_size=65536, mode=integrity, compress=auto, id_len=16, map_fanout?, key_file?, passphrase?, store_max_percent?` | `volume_created{name, uuid, dir, mode, key_file?}` |
| `volume_list` | none | `volume_list{volumes:[{name, uuid, dir, size_bytes, mode, device?}]}` |
| `volume_status` | `name` | `volume_status` (below) |
| `attach` | `name, queues?, depth?, cpus?, max_io_buf_bytes?, credential?, on_journal_damage?, allow_unverifiable_fork=false, wait_ms?, wait_default=false, steal=false, reclaim=false, floor_override=false` | `attached{device, dev_id, queues, depth, recovered, first_attach, lease_epoch?, case?, set_aside_bytes, rounds}` |
| `detach` | `name, release=true, no_wait=false` (a bare `{"name":..}` is a releasing, waiting detach) | `detached{outcome?}` |
| `resize` | `name, size_bytes` (grow only) | `resized{size_bytes}` |
| `space` | `name, free_floor?, on_full?, full_timeout_ms?, cache_max?` (all absent: a query) | `space{settings, figures}` |
| `quiesce_all` | none | `quiesced{devices}` |
| `gc` | `name, dry_run=false, remote_scan=false` | `gc{pass, dry_run, segments_condemned, segments_deleted, packs_deleted, runs_deleted, commits_deleted, segments_compacted, bytes_freed, bytes_moved, scan?}` |
| `gc_bucket_compare` | `name` | `gc_bucket_compare{complete, local, on_bucket, this_tenure, listed, repairing, lost, unaccounted, not_before_ms?, marked, cleared, list_lost}`: every local sealed object compared with one complete LIST of the bucket (a LIST absence confirmed by a HEAD), once, on the remote driver's thread; no delete power. `invalid` for a volume without a backend or a live-added one, `busy` while the half is not adopted yet or a compare already waits, `not_found` for an unknown volume, `io` when the LIST or a request failed (no partial answer) |
| `gc_status` | `name` | `gc_status` (the collector's snapshot: `state`, `condemned_pending`, `condemned_segments`, `condemned_segments_held`, `moved_pending`, `last_pass`, `stats`, `last_finished_ms`, `requests`, `segment_grace_ms`, `reclaim`, `refs`, `mark`; see [gc.md](gc.md)) |
| `backend_add` | `name, url, id="main", role=authority, keep_store=false, ack_plain=false, accept_warnings=false` | `backend_added{id, tier, epoch, evicting}` |
| `backend_list` | `name` | `backend_list{backends:[{id, url, role, state, authority}]}` |
| `volume_import` | `name, url, dir, backend?, credential?, force=false` | `volume_imported{uuid, tip_seq, mode, tier, index:"lazy"}` |
| `mode` | `name, mode, interval_ms?, max_unsynced?` | `mode{mode, applied}` |

Enumerations (snake_case on the wire): `mode` of a volume `encrypted`,
`integrity`, `plain`; `compress` `{policy: auto|lz4|zstd{level}|none}`;
`on_journal_damage` `wipe` or `refuse`; backend `role` `authority` or `mirror`;
`tier` `store` or `cache`; backend row `state` `joining`, `catching_up`,
`in_sync`, `draining`, `removed`; `mode` `async`, `local`, `sync`,
`write_through`; `applied` `now` or `next_attach`; attach `case` `same`,
`backlog`, `adopt`, `diverged`, `stale`.

Notes on single calls:

- `attach`: `wait_ms` waits that long for a held lease or an unreachable bucket
  (no wait when absent). `wait_default` asks for the daemon default (lease
  `ttl + 2 x skew_allowance` of the volume) and is ignored when `wait_ms` is set.
  `steal` takes a live lease and `reclaim` retakes this host's own unexpired lease
  from its local record; they exclude each other in the CLI. `floor_override` is
  reserved: it is answered `unsupported` before any I/O (see
  [attach-matrix.md](attach-matrix.md#restored-bucket)). `lease_epoch`, `case`,
  `set_aside_bytes` and `rounds` are absent or zero for a volume without a
  backend.
- `detach`: `outcome` is absent for a volume without a backend. For a backend
  volume it is one of `released{final_seq}`, `left_to_expire{reason,
  unpublished_bytes}`, `not_durable{repairs_pending, list_lost}` (the lease is
  not released: a referenced object's repair is pending or the condemned list
  was lost, the marker `state/gc/lost` stands), `fenced`, `held`. The daemon never sends `held` today: an
  engine detach that finds a control hold or an unconfirmed attach is answered
  `left_to_expire` with that reason. `unpublished_bytes` of `18446744073709551615`
  (`u64::MAX`) means the size is not known. `release=false` and `no_wait=true`
  never release; `no_wait` also does not publish the final commit. The call
  answers `busy` when the device cannot be stopped (nothing changes) or when the
  slot is already detaching.
- `backend_add`: the plan is `add` or a finish of an interrupted add. `ack_plain`
  answers the plain-volume warning, `accept_warnings` the warnings of the add's
  preflight. A live add arms the tier and the evictor; the remote half of GC
  starts at the next attach.
- `backend_list` reads the newest local CONFIG and calls no bucket.
- `volume_import` loads the index lazily; the warm-up goes on in the daemon and
  `volume_status` shows it.
- `mode`: `async` persists `interval_ms` and `max_unsynced` to `volume.json`
  and answers `applied: next_attach` (`now` when nothing changed); `async` on a
  volume without a backend is `invalid`; `local` on a local volume is a no-op
  answered `now`. The other cases are `unsupported` (see below).
- `gc` with `remote_scan` lists the bucket on the volume's driver thread and
  returns what it found in `scan{packs, runs, commits?, evidence, unknown,
  complete}` (`commits` is absent when that listing did not finish). It answers
  `invalid` on a volume with no backend or with a live-added backend that has
  no half yet, and `busy` while the half is not adopted yet or a scan on request
  is already waiting. A `gc` on a volume whose index is still lazy is refused by
  the engine with its own typed error ("the index is lazy: gc waits until it is
  whole"); the answer code is `index_lazy`.
- `gc` with `dry_run` on a volume with a backend is `unsupported`.
- `gc` on a volume that is not attached is `invalid`; a second pass on request
  on one volume while one runs is `busy`.

## `volume_status`

`volume_status{name, uuid, state, size_bytes, chunk_size, mode, device?, stats,
space, throttle, journal_used, journal_capacity, journal_marks_written,
journal_marks_skipped, write_path, locked_bytes, last_commit_seq,
last_commit_ms?, dedup_ratio?, compression_ratio?, rollback_floor?, backend?}`.

- `state`: `detached`, `attached`, `recovering`, `read_only`,
  `attaching{step, waited_ms}`, `detaching`, `adding{step}`, `importing{step}`.
  An attach, detach, add or import in progress is shown from a progress cell:
  `volume_status` never waits for the volume's slot.
- `stats` is `EngineStats`, `space` is `SpaceFigures{used, limit, fs_free,
  journal, segments, cache, map, index, commits, headroom_held, waiters}`,
  `throttle` is `ThrottleStatus` and `write_path` is `WritePathStatus`; their
  fields are documented on the types in `lunix-iface`.
- `rollback_floor` is `{max_commit_seq, tip_hash}` (64 hex digits).
- `backend` is absent for a volume without a backend (and from an older daemon).

### `backend`

| field | meaning |
|---|---|
| `authority_epoch` | the epoch held |
| `lease` | `{state, valid_for_ms?, holder?}`; `state` is one of `claiming` (held, this attach's EPOCH not confirmed: writes park), `held` (live, time left), `expired` (live, no time left: renewal overdue), `fencing` (no renewal by the deadline: writes park; a renewal returns to `held`), `fenced` (another epoch took the lease or the grace ran out: read-only until a detach and a fresh attach) |
| `fence` | `claiming`, `live`, `fencing` or `fenced` |
| `unsynced_bytes`, `unsynced_max` | bytes committed locally and not published, and the bound |
| `rpo_age_ms` | age of the oldest unpublished commit; absent when the daemon has no source (the tracker answers nothing until the tip passes a commit it refused, and for a live-added backend) |
| `authority_tip`, `published_cut_seq` | the authority tip's and the last published cut's `commit_seq` |
| `index_state` | `complete` or `lazy{runs_left?}` (`runs_left` absent until a warm-up counted) |
| `requests` | `{get, put, list, head, delete, errors?}`; `errors` is absent: the client keeps no such count |
| `hedges` | hedged reads sent |
| `cache_hit_ratio` | absent before the first read |
| `slab_bytes`, `evicted_segments`, `remote_read_timeouts`, `cold_rmw` | tier and engine counters |
| `remote_trusted` | the remote state is trusted for deletes |
| `set_aside_bytes` | bytes set aside by the last reconcile |
| `publish` | `{state, fatal?}`; `state` is `idle`, `backlog`, `live`, `stopped`, `fenced` or `dead`; `fatal` names the error of a stop for good |
| `remote_gc` | `{armed, closed, compaction_off_until_reattach, kinds_closed, heads_closed, commit_reads_closed, scan_age_ms?, ambiguous, sent, uncondemned_after_send, uncondemned_marked, runs_without_local_file?, starts_at_next_attach, kind_read_backoffs, repair:{queued, done, lost}, unproven, list_lost}` (`repair`: repairs of referenced objects whose DELETE may have landed, pending now, confirmed and given up this tenure; `lost` also counts a segment that may still be used and is neither local nor in the bucket; `unproven`: segments the evictor found absent from the bucket at the local size; `list_lost`: the lost-list marker `state/gc/lost` stands) |
| `warm` | `{phase, left}`; `phase` is `runs`, `segments`, `finishing`, `done`, `paused`, `stopped`, `complete` (index whole, no warm-up) or `not started` |
| `eviction` | `running`, `not_started`, `starts_at_next_attach`, `no_evictor_condemned_list` |
| `attach_note` | why the volume is not attached (`attach needed: ...`), when it is not |

Figures with no source are absent on the wire and print as `n/a` in `lunix
status`: `rpo_age_ms`, `requests.errors`,
`runs_without_local_file` (also absent while the index is lazy) and the lazy
`runs_left`. An absent figure is never a zero.

## Short and long calls

`call_timeout_ms` (default 600000) bounds the reply of an ordinary call. A call
that outlives its bound is answered `still_running` and goes on in the daemon.

These calls leave that class and carry their own bound; `volume_status` shows
their progress:

| call | reply bound (plus `call_timeout_ms` as margin) |
|---|---|
| `attach` | its wait (`wait_ms`, or the default wait) plus `detach_publish_timeout_ms` (the drain of a backlog) |
| `detach` | the detach bound (the larger of `timeouts.engine_ms` and the sum in [cli.md](cli.md#lunixdtoml)) |
| `backend_add` | the add's hold budget and retry backoffs |
| `volume_import` | none: only the client's hang-up ends the wait |
| `gc` without `dry_run` | none: the same |

A long call without a bound checks every second that the client is still there;
a client that hung up gets nothing and the call goes on. `quiesce_all` runs
without a timeout and exits the daemon. It first asks every remote driver to
stop (a volume whose slot is busy stops its own driver in its own quiesce), so a
`gc --remote-scan` call waiting on a later volume's driver does not sit behind
the quiesces of the earlier volumes. The `lunix` client sets no read timeout
for `attach`, `detach`, `backend_add`, `volume_import` and `quiesce_all`.

Calls that mutate wait behind a running quiesce (`busy`, "a quiesce of every
device is running") and are refused while the daemon exits (`busy`, "the daemon
is shutting down").

## Errors

| code | exit | when |
|---|---|---|
| `busy` | 3 | the slot is taken, an add or detach is running, a quiesce or exit is running, the volume `LOCK` is busy, a stuck engine of an abandoned attach round still holds the volume (typed `busy.kind` `stuck_engine`), a wait ended by shutdown |
| `index_lazy` | 3 | a `gc` on a volume whose index is still loading (an import's warm-up): ask again later |
| `not_found` | 4 | no such volume |
| `no_space` | 5 | no space |
| `downgrade`, `wrong_kmk` | 6 | the credential or pin does not match the volume's mode or key |
| `rollback`, `fork`, `fork_unverifiable` | 6 | R4: the tip is below this host's floor, the chain forks from it, or cannot be walked; now also from the bucket-side check |
| `lease_stale` | 6 | the lease's epoch is below the newest verified epoch: the bucket looks restored from a backup; the message names the recovery (see [attach-matrix.md](attach-matrix.md#restored-bucket)) |
| `epoch_below_pin` | 6 | the chain tip's epoch is below the epoch pinned on this host; never waived |
| `journal_damage` | 7 | journal damage found and the attach asked to refuse |
| `bucket_unreachable` | 8 | a bucket call failed transiently past its bound (`--wait`, or none), or the lease cannot renew right after the attach (no device is started) |
| `lease_held` | 9 | a live lease of another host; the message gives holder, cluster and deadline |
| `lease_unreleased` | 13 | another owner's lease expired without being released; waiting does not help (not returned yet) |
| `invalid` | 2 | a bound failed, an epoch is exhausted, a plain backend without `ack_plain`, `mode async` on a local volume, an add's refusal text, `gc` on a detached volume, `gc --remote-scan` without a half |
| `unsupported` | 2 | the fixed texts below |
| `backend_not_configured` | 2 | the volume's CONFIG names a backend `lunixd.toml` does not configure; answered before any I/O |
| `clock_skew` | 2 | the bucket's `Date` differs from this host's wall clock by more than the volume's `skew_allowance`; the message gives both times |
| `io` | 1 | a host I/O error |
| `internal` | 1 | a bug or an unclassified failure |
| `still_running` | 11 | a call outlived the daemon's reply bound, or its client hung up: the call is neither cancelled nor failed, and its result (a detach's lease hand-off included) is not known to the caller; `volume_status` shows it |
| `unknown` | 1 | a code this client does not know |

`unsupported` texts are fixed constants (`ctl/unsupported.rs`), each starting with
the mode or flag it names:

| text |
|---|
| `attach --floor-override: not supported yet; to attach a restored bucket, delete the stale lease object by hand (docs: reference/attach-matrix.md, restored bucket), then attach again` |
| `mode sync: not supported yet; it arrives in phase 3` |
| `mode write-through: not supported yet; it arrives in phase 3` |
| `local none: not supported yet; it arrives in phase 3` |
| `mode local on a volume with a backend means removing its last backend; it arrives in phase 5` |
| `backend role mirror: not supported yet; it arrives in phase 5` |
| `attach of a keep-store volume that is behind the bucket needs hydration; it arrives in phase 5; re-import it as a cache volume` |
| `gc --dry-run on a volume with a backend judges commits by the local rule only; use fsck --bucket` |
| `import --at-commit: arrives in phase 4` |

## CLI exit codes

The `lunix` exit code is the table above for a daemon error. Besides it: 0
success; 1 also for a daemon that cannot be reached or a broken stream; 2 for a
usage error; 10 when `detach --release` finished the detach but the lease was
not released (`left_to_expire`, `fenced` or `held`, a CLI-side check of the
`detached` body, no wire code); 12 when a detach that asked for the release (the default; not
`--no-wait`) answered `not_durable`; 11 `still_running`. `lunixd ctl` exits with the
code of the error. `fsck` and `doctor` have their own codes, see
[cli.md](cli.md#exit-codes).

## The control socket

`socket` in `lunixd.toml` (default `/run/lunix/ctl.sock`). Access is by file mode
only; the peer's uid, gid and pid (`SO_PEERCRED`) are recorded in the audit log.

- The path must be shorter than 108 bytes (`sun_path`); a path of 108 bytes or
  more is refused.
- The mode is 0600; with `socket_group` it is 0660 with that group.
- Start order: the parent directory is created. A lock file `.<name>.lock` next
  to the socket (mode 0600, never unlinked) is locked with `flock` and the lock
  is held until the daemon exits (a draining daemon that no longer listens still
  keeps it); a second daemon on the same socket
  fails with "another lunixd is starting or running on this socket". A parent
  directory writable by group or others is logged as a warning.
- Under the lock the daemon connects to the path. A live answer is an error
  (address in use). A socket file is removed as stale **only** when the connect
  is refused (`ECONNREFUSED`: nobody listens). A path that exists and is not a
  socket, or any other connect error on an existing path, is an error.
- The socket is bound inside a private staging directory `.<name>.bind` (mode
  0700, swept under the lock at every start). It is bound in that directory
  directly, and through `/proc/self/fd/<directory fd>` only when the staging
  path would be too long for `sun_path`. The final mode and group are set
  there, and it is published by
  `link` (never a rename, so it can never replace a live socket) followed by
  unlinking the staged name. No umask is changed. A failure to remove the staged
  name after the link is logged; the next start sweeps it.
- Mixed versions: an older `lunixd` takes no start lock, so against it only the
  connect probe and the `link` protect a live socket. Do not run an old and a new
  binary on one socket directory during an upgrade; stop the old daemon first.
- Upgrade: the load-time floor of `gc_remote_grace_ms` moved from 40 s to 72 s
  (see [cli.md](cli.md)). A config with a value in 40000 to 71999 now makes the
  daemon refuse to start, local-only volumes included, and the error names the
  key. Raise it (the default is 240000) before the upgrade.
- The direct bind goes by path: a staging directory swapped for another one
  after the sweep puts the socket elsewhere (the permission step then fails
  cleanly, and the stray socket stays until it is removed by hand).

## audit.log

`<state_dir>/audit.log` (mode 0600, one JSON object per line, appended and
synced; the first line of a fresh log also syncs the directory) and the same
text in the daemon log (target `lunixd::audit`). A line that cannot be written is
logged and does not fail the call, except where a caller must not go on without
it (a steal's intent: the steal does not happen).

**Call lines.** Written for every mutating call: every method except `ping`,
`volume_list`, `volume_status`, `gc_status` and `backend_list`; `gc_bucket_compare` is audited like `gc`; `space` only when
it changes something; `gc` only without `dry_run`. Fields: `ts_ms`, `uid`,
`gid`, `pid`, `method`, `volume`, `outcome` (`ok`, `error`, `unsupported`,
`intent`), `code`, `message`, and when they apply `backend` (id), `url`
(normalised, add and import), `dir` (import) and `overrides`: any of
`allow_unverifiable_fork`, `steal`, `reclaim`, `floor_override`, `no_wait`,
`force`, `remote_scan`, `keep_store`. Parameters are never recorded. A request
that uses an override first writes a line with `outcome: "intent"`, before the
call can take effect, then the outcome line; a refused `floor_override` shows the
intent and an `unsupported` outcome. A mutating request refused by `validate` is
recorded with `outcome: "error"` and `code: "invalid"`.

**Event lines.** `{"ts_ms":..,"kind":"event","event":NAME,"fields":{..}}`:

| event | fields | written |
|---|---|---|
| `steal_intent` | `volume, from_host, from_cluster, from_epoch, new_epoch` | before the lease CAS of a steal |
| `steal_done` | `new_epoch, result` (`won`, `lost`, `unknown`: ambiguous, it may have landed or still land) | after it |
| `lease_acquired` | `mode` (`normal`, `steal`, `reclaim`), `epoch` | at P2 of an attach, so an attach that took the lease and then failed is in the log too |
| `attach_completed` | `epoch, rounds` | an attach with a backend finished |
| `attach_failed` | `why` | an attach failed after `lease_acquired`, or in the last steps |
| `reconcile_set_aside` | `bytes, commits`, and `then:"failed"` | one line per offline reconcile round that discarded journal bytes or set commits aside (bytes or commits above zero). `then:"failed"` marks a run that failed after it discarded; its figures are upper bounds: not all of the bytes or commits may have been discarded (a destroy that failed is still counted, and a retry counts it again). Never sum a failed line with a later done line |
| `remote_half_armed` | `epoch` | the remote half of GC was armed |
| `remote_half_closed` | `why` | a worker of the half is gone; the driver rebuilds the half |
| `remote_compaction_off` | `why, until` | two rebuilds failed: compaction stays off until the next attach |

No audit line, status field, log line or error string carries a credential.

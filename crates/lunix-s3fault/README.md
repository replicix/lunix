# lunix-s3fault

A fault-injecting `object_store::ObjectStore` for tests (plan 02, M1). The real S3 client
of `lunix-s3` runs on top of it, so retries, error classification and CAS read-back are tested.

```rust
let bucket = Bucket::builder().preset(Preset::AwsLike).seed(7).build(); // Bucket::new() for defaults
let a = bucket.handle("daemon-a");   // Arc<FaultyStore>: one daemon, own script, clock offset, liveness
let b = bucket.handle("daemon-b");   // a second daemon on the same durable state
a.script(OpKind::Put, "commit/", Calls::Nth(1), Fault::AppliedThenTimeout);
```

- **Rules** (`script(sel, key_substring, Calls, Fault)`): `Status`, `Bodiless`, `Timeout`,
  `AppliedThen`, `AppliedThenTimeout`, `Truncated`, `Corrupt`, `Latency`, `Hold`, `StaleList`, `StaleGet`,
  `Reject412OnRetry`, `Throttle`, `LandsLater`, `AppliedPartial`. `Latency` and `Hold` add to the
  first other fault of a call. Reads treat `Applied*` as the failure the caller sees.
- `StaleGet` keeps the replaced versions of every small key (at most 16 x 64 KiB per key, never pruned): fine for tests, not for
  long in-process runs over many keys.
- **Sent requests outlive their caller**: a mutation runs in a task the bucket owns, so a client
  timeout or a cancelled hedge does not stop it landing (`bucket.settle().await` waits for such
  tasks; `hold_all_not_sent` is the opt-in for "never sent"). ETags are content MD5s, survive restore.
- **Handle controls**: `partition`, `set_clock_offset`, `hold_all`, `crash_at(CrashPoint, nth)`,
  `kill`, `counters`; bucket: `held`, `wait_held`, `release`, `release_all`.
- **Op log**: `bucket.ops()` (`OpRecord`, one total order; `applied_seq` orders landings),
  `ops_text()` (canonical lines). `bucket.image()` / `Bucket::from_image` snapshot and restore
  (async; ETags are not preserved).
- **Multipart**: `put_multipart_opts` (put `CompleteMode::IfNoneMatch` in the options'
  extensions; fake-only, real `AmazonS3` ignores it) or `handle.begin_multipart`. Open uploads:
  `bucket.open_uploads()`; parts under 5 MiB (not the last) fail the complete, see `min_part_size`.
  A batch `delete_stream` of 2+ keys is one `DeleteBatch` request; LIST pages (`list_page`, 1000).
- **Presets**: `MinioLike` (default), `AwsLike` and `OvhLike` (409 for an overlapping `If-Match`
  loser), `NoConditional`, `VersionedNonAtomic`, `B2Like`.
- **Time**: latency sleeps on tokio's clock and timestamps use the bucket `Clock` (default
  `TokioClock`; the daemon under test must use it too): run under `start_paused`. Use a
  current-thread runtime when request order matters.
- Later milestones may add faults, not change these signatures. Provenance: `PROVENANCE`.

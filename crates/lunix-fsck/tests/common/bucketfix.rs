//! A bucket image of a `common::build` volume, for the `--bucket` tests.
//!
//! The local volume is built by the real crates; its commits, segments, packs,
//! index runs and descriptor are mirrored into a `lunix-s3fault` bucket under
//! the names `local_to_bucket` gives them, the family keyring and a sealed
//! lease are added. Tampering goes through a second backend handle
//! (`arrange`), so the op log of the `fsck` handle shows only what the check
//! did: `assert_read_only` fails on any mutation or multipart op of it.
#![allow(dead_code)]

use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use lunix_format::commit::{Commit, CommitKind, CommonHeader, EpochCommit};
use lunix_format::lease::Lease;
use lunix_format::paths;
use lunix_format::{CommitSeq, Epoch, ObjId, TimeMs, VolumeUuid};
use lunix_fsck::{check_bucket, BucketOptions, Report};
use lunix_iface::crypto::{CommitCodec, MetaCodec};
use lunix_iface::gc::DeleteFence;
use lunix_s3::{Backend, BackendConfig, Lane};
use lunix_s3fault::{Bucket, OpKind};
use tokio::runtime::Runtime;

use super::common::{self, build, Built, Spec};

/// The lease's host name.
pub const HOST: &str = "host-a";

pub struct BucketFix {
    pub built: Built,
    pub bucket: Arc<Bucket>,
    pub rt: Runtime,
    pub uuid: VolumeUuid,
    arrange: Backend,
}

fn runtime() -> Runtime {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("runtime")
}

impl BucketFix {
    /// Builds the local volume and mirrors it; the lease is live until
    /// `deadline_ms` and has epoch `lease_epoch`.
    pub fn with_lease(spec: &Spec, lease_epoch: u64, deadline_ms: u64, released: bool) -> Self {
        Self::from_built(build(spec), lease_epoch, deadline_ms, released)
    }

    /// [`with_lease`](Self::with_lease) over a volume the caller built (and
    /// maybe changed, for instance by a real `--repair --gc`).
    pub fn from_built(built: Built, lease_epoch: u64, deadline_ms: u64, released: bool) -> Self {
        let rt = runtime();
        let bucket = Bucket::new();
        let arrange = Backend::from_store(
            "arrange",
            "",
            bucket.handle("arrange"),
            rt.handle().clone(),
            BackendConfig::default(),
        )
        .expect("arrange backend")
        .for_volume(&built.desc.volume_uuid);
        let uuid = built.desc.volume_uuid;
        let fix = Self {
            built,
            bucket,
            rt,
            uuid,
            arrange,
        };
        fix.mirror();
        fix.put_lease(lease_epoch, deadline_ms, released);
        fix
    }

    /// A live lease of epoch 1 (the chain's epoch is 0), far in the future.
    pub fn new(spec: &Spec) -> Self {
        Self::with_lease(spec, 1, u64::MAX / 2, false)
    }

    fn mirror(&self) {
        for sub in ["state/commits", "segments", "map", "index", "gc"] {
            // A volume that never ran GC has no evidence directory.
            if sub == "gc" && !self.built.dir.join(sub).is_dir() {
                continue;
            }
            for name in common::list(&self.built.dir, sub) {
                let rel = format!("{sub}/{name}");
                // The local index directory also holds files that are not runs.
                let Ok(Some(key)) = paths::local_to_bucket(&rel) else {
                    assert_eq!(sub, "index", "{rel} must map to a bucket name");
                    continue;
                };
                self.put(&key, self.built.read(&rel));
            }
        }
        self.put("volume", self.built.desc_bytes.clone());
        if let Some(kr) = &self.built.keyring_path {
            let key = self
                .arrange
                .keyring_key(&self.built.desc.family_id)
                .expect("keyring key");
            let bytes = std::fs::read(kr).expect("keyring file");
            self.arrange
                .put_plain(&key, Bytes::from(bytes), Lane::Flush)
                .expect("put keyring");
        }
    }

    pub fn put_lease(&self, epoch: u64, deadline_ms: u64, released: bool) {
        let lease = Lease {
            released,
            epoch: Epoch(epoch),
            deadline: TimeMs(deadline_ms),
            host: HOST.to_owned(),
            cluster: String::new(),
            transferred_to: None,
        };
        let sealed = self
            .built
            .crypto
            .meta()
            .seal_lease(&lease)
            .expect("seal lease");
        self.put("lease", sealed);
    }

    /// PUT (overwrite) the volume-relative object `rel`.
    pub fn put(&self, rel: &str, bytes: Vec<u8>) {
        let key = self.arrange.volume_key(rel).expect("key");
        self.arrange
            .put_plain(&key, Bytes::from(bytes), Lane::Flush)
            .expect("put");
    }

    pub fn get(&self, rel: &str) -> Vec<u8> {
        let key = self.arrange.volume_key(rel).expect("key");
        self.arrange.get(&key, 1 << 32).expect("get").body.to_vec()
    }

    pub fn exists(&self, rel: &str) -> bool {
        let key = self.arrange.volume_key(rel).expect("key");
        self.arrange.head(&key).is_ok()
    }

    pub fn delete(&self, rel: &str) {
        let key = self.arrange.volume_key(rel).expect("key");
        let fence = DeleteFence {
            epoch: Epoch(0),
            valid_until: Duration::from_secs(1 << 40),
        };
        self.arrange.delete(&key, &fence).expect("delete");
    }

    /// Flips one byte (xor 0x5a) at `at` of `rel`.
    pub fn flip(&self, rel: &str, at: usize) {
        let mut b = self.get(rel);
        b[at] ^= 0x5a;
        self.put(rel, b);
    }

    pub fn truncate(&self, rel: &str, len: usize) {
        let mut b = self.get(rel);
        b.truncate(len);
        self.put(rel, b);
    }

    pub fn seg(&self, id: ObjId) -> String {
        paths::segment(id)
    }

    pub fn pack(&self, id: ObjId) -> String {
        paths::map_pack(id)
    }

    pub fn commit(&self, seq: u64) -> String {
        paths::commit(CommitSeq(seq))
    }

    /// Puts the sealed evidence object of pass `pass` whose body is `lines`.
    pub fn put_evidence(&self, pass: u64, lines: &str) {
        let name = paths::gc_pass(pass).expect("pass name");
        let mut body = Vec::new();
        lunix_format::gcfile::GcPassBody {
            bytes: lines.as_bytes().to_vec(),
        }
        .encode(&mut body)
        .expect("encode body");
        let sealed = self
            .built
            .crypto
            .meta()
            .seal(lunix_format::ObjectKind::Gc, &name, &body)
            .expect("seal evidence");
        self.put(&name, sealed);
    }

    /// A volume whose lease is released: nobody is running GC.
    pub fn dead(spec: &Spec) -> Self {
        Self::with_lease(spec, 1, 1, true)
    }

    /// The authenticated footer of segment `id`, from the bucket's bytes.
    pub fn footer_of(&self, id: ObjId) -> lunix_cache::tier::footer::Footer {
        use lunix_cache::tier::footer::{open_footer, parse_trailer};
        use lunix_format::segment::{ContainerKind, TRAILER_LEN};
        let obj = self.get(&self.seg(id));
        let tail = &obj[obj.len() - TRAILER_LEN..];
        let size = u64::try_from(obj.len()).expect("size");
        let t = parse_trailer(tail, Some(size), ContainerKind::Segment, id).expect("trailer");
        let off = usize::try_from(t.footer_off).expect("off");
        let env = &obj[off..off + t.footer_len as usize];
        open_footer(
            &**self.built.crypto.meta(),
            self.built.desc.crypto_mode.extent_ovh(),
            ContainerKind::Segment,
            id,
            &t,
            env,
        )
        .expect("footer")
    }

    /// Options carrying this volume's credential and a clock before the
    /// lease's deadline.
    pub fn opts(&self) -> BucketOptions {
        let mut o = BucketOptions::default();
        o.credentials.key_file = self.built.key_file.clone();
        o.now = Some(TimeMs(1_800_000_000_000));
        o
    }

    pub fn deep(&self) -> BucketOptions {
        BucketOptions {
            deep: true,
            ..self.opts()
        }
    }

    /// Runs the check through a backend on the `fsck` handle and asserts that
    /// it read and never wrote.
    pub fn check(&self, opts: &BucketOptions) -> Report {
        self.check_with(opts, |_| {})
    }

    /// [`check`](Self::check) with a fault script on the `fsck` handle.
    pub fn check_with(
        &self,
        opts: &BucketOptions,
        script: impl FnOnce(&lunix_s3fault::FaultyStore),
    ) -> Report {
        let handle = self.bucket.handle("fsck");
        script(&handle);
        let backend = Backend::from_store(
            "fsck",
            "",
            handle,
            self.rt.handle().clone(),
            BackendConfig::default(),
        )
        .expect("fsck backend");
        let report = check_bucket(&backend, self.uuid, opts);
        self.assert_read_only();
        report
    }

    /// [`check_with`](Self::check_with), and `between` runs (a fixture
    /// committing a new tip, say) while the check's second HEAD of `probe`
    /// is parked: after the first pass, before the second reads the tip.
    /// Bounded: a check that never reaches the second probe fails the test.
    pub fn check_between_rounds(
        &self,
        opts: &BucketOptions,
        probe: &str,
        first: impl FnOnce(&lunix_s3fault::FaultyStore),
        between: impl FnOnce(&Self) + Send,
    ) -> Report {
        use lunix_s3fault::{Calls, Fault, Select};
        let stop = std::sync::atomic::AtomicBool::new(false);
        let reached = std::sync::atomic::AtomicBool::new(false);
        let report = std::thread::scope(|sc| {
            let watcher = sc.spawn(|| {
                for _ in 0..1200 {
                    if stop.load(std::sync::atomic::Ordering::SeqCst) {
                        return;
                    }
                    if self.bucket.held().iter().any(|h| h.key.ends_with(probe)) {
                        reached.store(true, std::sync::atomic::Ordering::SeqCst);
                        between(self);
                        self.bucket.release_all();
                        return;
                    }
                    std::thread::sleep(Duration::from_millis(25));
                }
                self.bucket.release_all();
            });
            let report = self.check_with(opts, |h| {
                first(h);
                h.script(
                    Select::Kind(OpKind::Head),
                    probe,
                    Calls::Nth(2),
                    Fault::Hold,
                );
            });
            stop.store(true, std::sync::atomic::Ordering::SeqCst);
            watcher.join().expect("watcher");
            report
        });
        assert!(
            reached.load(std::sync::atomic::Ordering::SeqCst),
            "the check never probed the tip a second time"
        );
        report
    }

    /// The op log of the `fsck` handle: reads only, and at least one.
    pub fn assert_read_only(&self) {
        let ops: Vec<_> = self
            .bucket
            .ops()
            .into_iter()
            .filter(|o| &*o.handle == "fsck")
            .collect();
        let reads = ops
            .iter()
            .filter(|o| {
                matches!(
                    o.kind,
                    OpKind::Get | OpKind::GetRange | OpKind::Head | OpKind::List
                )
            })
            .count();
        assert!(reads > 0, "the check sent no read at all: vacuous");
        let writes: Vec<String> = ops
            .iter()
            .filter(|o| {
                o.kind.is_mutation()
                    || matches!(
                        o.kind,
                        OpKind::MultipartCreate
                            | OpKind::MultipartPart
                            | OpKind::MultipartComplete
                            | OpKind::MultipartAbort
                    )
            })
            .map(|o| o.to_string())
            .collect();
        assert!(writes.is_empty(), "the check wrote:\n{}", writes.join("\n"));
    }

    /// A new EPOCH commit on top of the chain (a takeover): `epoch` and the
    /// next slot; returns its sequence number.
    pub fn append_epoch(&self, epoch: u64) -> u64 {
        let tip = self.built.known.tip;
        let tip_bytes = self.get(&self.commit(tip));
        let codec = self.built.crypto.meta();
        let parent = codec
            .open_commit(CommitSeq(tip), &tip_bytes)
            .expect("open tip");
        let seq = tip + 1;
        let common = CommonHeader {
            kind: CommitKind::Epoch,
            commit_seq: CommitSeq(seq),
            epoch: Epoch(epoch),
            parent_hash: codec.object_hash(&tip_bytes),
            created_at: TimeMs(parent.common().created_at.0 + 1000),
        };
        let sealed = codec
            .seal_commit(&Commit::Epoch(EpochCommit {
                common,
                claim_nonce: [7; 16],
                authority: None,
            }))
            .expect("seal epoch");
        self.put(&self.commit(seq), sealed.bytes);
        seq
    }
}

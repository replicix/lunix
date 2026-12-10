//! Fixtures of the import policy tests: a bucket on the fault store holding a
//! real sealed descriptor, a real family keyring and a chain sealed by the
//! volume's own codec, in each crypto mode. Included by path; needs
//! `chain_common` as a sibling module for the chain builder.
#![allow(dead_code)] // each test binary uses a part of the fixtures

use std::sync::Arc;

use bytes::Bytes;
use lunix_crypto::keyring::{self, KeyFile, NewSlot, Unlock};
use lunix_crypto::{check_attach, seal_descriptor, AttachRequest, Credential, VolumeCrypto};
use lunix_format::commit::{
    Backend as ConfigBackend, BackendRole, BackendState, Commit, CommitKind, ConfigCommit, Full,
};
use lunix_format::keyring::RootKind;
use lunix_format::volume::{CodecPolicy, VolumeDescriptor};
use lunix_format::{paths, CommitSeq, CryptoMode, FamilyId, IdLen, Profile, TimeMs, VolumeUuid};
use lunix_iface::crypto::CommitCodec;
use lunix_s3::{Backend, Lane};
use lunix_s3fault::{Bucket, FaultyStore, OpKind, OpRecord};
use lunix_sync::import::{ImportCredential, ImportRequest, Registrar, Registration};

use crate::chain_common::{fast_config, shared_rt, volume_uuid, Builder, Item, PREFIX};

pub const MODES: [CryptoMode; 3] = [
    CryptoMode::Encrypted,
    CryptoMode::Integrity,
    CryptoMode::Plain,
];

/// The two chunk sizes every parsing test runs over.
pub const CHUNKS: [u32; 2] = [16_384, 65_536];

/// A bucket with one volume in it.
pub struct World {
    pub mode: CryptoMode,
    pub chunk: u32,
    pub bucket: Arc<Bucket>,
    pub handle: Arc<FaultyStore>,
    /// The bucket's backend, not yet scoped to the volume.
    pub root: Backend,
    /// The same, scoped to the volume.
    pub vol: Backend,
    /// The descriptor as sealed (valid MAC).
    pub desc: VolumeDescriptor,
    /// What the bucket's `volume` object holds.
    pub volume_bytes: Vec<u8>,
    pub keyring: Option<Vec<u8>>,
    pub key_file: KeyFile,
    pub crypto: VolumeCrypto,
    /// The import URL of the bucket.
    pub url: String,
    /// The data directory of the import.
    pub dir: tempfile::TempDir,
    /// A real bucket's client (not scoped to a volume), when the world is on
    /// one instead of the fault store (the MinIO cells of run G).
    pub external: Option<Backend>,
}

fn lean(id_len: IdLen) -> IdLen {
    id_len
}

impl World {
    pub fn new(mode: CryptoMode, chunk: u32) -> Self {
        Self::build(mode, chunk, IdLen::ThirtyTwo, false)
    }

    /// A descriptor whose stored MAC (or checksum) has one bit flipped.
    pub fn tampered(mode: CryptoMode, chunk: u32) -> Self {
        Self::build(mode, chunk, IdLen::ThirtyTwo, true)
    }

    pub fn with_id_len(mode: CryptoMode, chunk: u32, id_len: IdLen) -> Self {
        Self::build(mode, chunk, lean(id_len), false)
    }

    /// A world on a real bucket: `root` reaches it, `url` is the import URL.
    pub fn on_backend(mode: CryptoMode, chunk: u32, root: Backend, url: String) -> Self {
        Self::build_on(mode, chunk, IdLen::ThirtyTwo, false, Some((root, url)))
    }

    fn build(mode: CryptoMode, chunk: u32, id_len: IdLen, tamper_mac: bool) -> Self {
        Self::build_on(mode, chunk, id_len, tamper_mac, None)
    }

    fn build_on(
        mode: CryptoMode,
        chunk: u32,
        id_len: IdLen,
        tamper_mac: bool,
        external: Option<(Backend, String)>,
    ) -> Self {
        let family = FamilyId([0x45; 16]);
        let mut desc = VolumeDescriptor {
            crypto_mode: mode,
            profile: Profile::Default,
            block_size: 4096,
            chunk_size: chunk,
            map_fanout: 512,
            id_len,
            codec_policy: CodecPolicy::Auto,
            codec_level: 1,
            volume_uuid: volume_uuid(),
            family_id: family,
            kmk_fingerprint: [0; 16],
            created_at: TimeMs(1_794_441_600_000),
            lineage: Vec::new(),
            mac: [0; 32],
        };
        let key_file = KeyFile::generate().expect("key file");
        let keyring = match mode {
            CryptoMode::Plain => {
                seal_descriptor(&mut desc, None).expect("seal");
                None
            }
            CryptoMode::Integrity | CryptoMode::Encrypted => {
                let kind = if mode == CryptoMode::Encrypted {
                    RootKind::Kmk
                } else {
                    RootKind::Ik
                };
                let c =
                    keyring::create(Profile::Default, family, kind, &NewSlot::KeyFile(&key_file))
                        .expect("keyring");
                seal_descriptor(&mut desc, Some(&c.root)).expect("seal");
                Some(c.bytes)
            }
        };
        let credential = match mode {
            CryptoMode::Encrypted => Some(Credential::Key(Unlock::KeyFile(&key_file))),
            CryptoMode::Integrity => Some(Credential::Integrity(Unlock::KeyFile(&key_file))),
            CryptoMode::Plain => None,
        };
        let crypto = check_attach(
            &desc,
            keyring.as_deref(),
            &AttachRequest {
                credential,
                ..AttachRequest::default()
            },
        )
        .unwrap_or_else(|e| panic!("the fixture attaches: {e}"))
        .crypto;

        let mut stored = desc.clone();
        if tamper_mac {
            stored.mac[7] ^= 0x01;
        }
        let mut volume_bytes = Vec::new();
        stored.encode(&mut volume_bytes).expect("encode");

        let rt = shared_rt();
        let bucket = Bucket::new();
        let handle = bucket.handle("owner");
        let (root, url, external) = match external {
            Some((root, url)) => (root.clone(), url, Some(root)),
            None => (
                Backend::from_store(
                    "import",
                    PREFIX,
                    handle.clone(),
                    rt.handle().clone(),
                    fast_config(),
                )
                .expect("backend"),
                format!("s3://test-bucket/{PREFIX}"),
                None,
            ),
        };
        let vol = root.for_volume(&volume_uuid());
        let world = Self {
            mode,
            chunk,
            bucket,
            handle,
            root,
            vol,
            desc,
            volume_bytes,
            keyring,
            key_file,
            crypto,
            url,
            dir: tempfile::tempdir().expect("tempdir"),
            external,
        };
        world.put_object(&paths::volume(), &world.volume_bytes);
        if let Some(kr) = &world.keyring {
            let key = world.root.keyring_key(&family).expect("keyring key");
            world
                .root
                .put_plain(&key, Bytes::copy_from_slice(kr), Lane::Bulk)
                .expect("keyring");
        }
        world
    }

    pub fn keyed(&self) -> bool {
        self.mode != CryptoMode::Plain
    }

    pub fn family(&self) -> FamilyId {
        self.desc.family_id
    }

    pub fn codec(&self) -> &dyn CommitCodec {
        self.crypto.meta().as_ref()
    }

    pub fn uuid(&self) -> VolumeUuid {
        volume_uuid()
    }

    pub fn label(&self) -> String {
        format!("{:?}/{}", self.mode, self.chunk)
    }

    /// Writes (or replaces) the volume-relative object `rel`.
    pub fn put_object(&self, rel: &str, body: &[u8]) {
        let key = self.vol.volume_key(rel).expect("key");
        self.vol
            .put_plain(&key, Bytes::copy_from_slice(body), Lane::Bulk)
            .expect("put");
    }

    /// Replaces the bucket's family keyring.
    pub fn put_keyring(&self, bytes: &[u8]) {
        let key = self.root.keyring_key(&self.family()).expect("keyring key");
        self.root
            .put_plain(&key, Bytes::copy_from_slice(bytes), Lane::Bulk)
            .expect("keyring");
    }

    /// Where the local family keyring of this volume lives.
    pub fn local_keyring_path(&self) -> std::path::PathBuf {
        let dir = self.dir.path().to_str().expect("utf-8 tempdir");
        paths::local_keyring_path(dir, &self.family()).into()
    }

    /// Writes the local family keyring (creating its directory).
    pub fn put_local_keyring(&self, bytes: &[u8]) {
        let path = self.local_keyring_path();
        std::fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
        std::fs::write(&path, bytes).expect("local keyring");
    }

    /// A builder whose genesis is this volume's.
    pub fn builder(&self) -> Builder<'_> {
        let codec = self.codec();
        let mut b = Builder {
            codec,
            items: Vec::new(),
        };
        let hash = codec.object_hash(&self.volume_bytes);
        push(
            &mut b,
            Commit::Full(Full::genesis(hash, 1 << 30, [9; 32], TimeMs(1000))),
        );
        b
    }

    /// Creates commit `seq` of `b` in the bucket.
    pub fn put_commit(&self, b: &Builder<'_>, seq: u64) {
        let key = self
            .vol
            .volume_key(&paths::commit(CommitSeq(seq)))
            .expect("key");
        let out = self
            .vol
            .put_create(&key, Bytes::copy_from_slice(&b.get(seq).bytes), Lane::Bulk)
            .expect("put commit");
        assert_eq!(out, lunix_s3::Created::Created, "seeding commit {seq}");
    }

    pub fn put_commits(&self, b: &Builder<'_>, seqs: impl IntoIterator<Item = u64>) {
        for s in seqs {
            self.put_commit(b, s);
        }
    }

    /// Replaces the stored bytes of commit `seq`.
    pub fn replace_commit(&self, seq: u64, bytes: &[u8]) {
        self.put_object(&paths::commit(CommitSeq(seq)), bytes);
    }

    /// The request of a well-behaved import of this volume.
    pub fn request(&self) -> ImportRequest<'_> {
        ImportRequest {
            name: "vol",
            dir: self.dir.path(),
            backend_url: &self.url,
            volume: self.uuid(),
            credential: match self.mode {
                CryptoMode::Encrypted => {
                    Some(ImportCredential::Key(Unlock::KeyFile(&self.key_file)))
                }
                CryptoMode::Integrity => {
                    Some(ImportCredential::Integrity(Unlock::KeyFile(&self.key_file)))
                }
                CryptoMode::Plain => None,
            },
            fingerprint: None,
            pin: None,
            keyring_seq_seen: 0,
            force: false,
            at_commit: None,
            json: None,
        }
    }

    /// The standard chain: genesis FULL (0), EPOCH (1), CONFIG naming this
    /// bucket (2), all put in the bucket.
    pub fn seed_standard(&self) -> Builder<'_> {
        let mut b = self.builder();
        b.epoch(1);
        config(&mut b, 1, false, Some(&self.url));
        self.put_commits(&b, 0..=2);
        b
    }

    pub fn ops_len(&self) -> usize {
        self.bucket.ops().len()
    }

    pub fn ops_since(&self, n: usize) -> Vec<OpRecord> {
        self.bucket.ops().split_off(n)
    }

    /// Files and directories of the data directory.
    pub fn dir_entries(&self) -> usize {
        std::fs::read_dir(self.dir.path())
            .expect("read dir")
            .count()
    }
}

/// Seals `commit` and appends it to `b`.
pub fn push(b: &mut Builder<'_>, commit: Commit) -> usize {
    let sealed = b.codec.seal_commit(&commit).expect("seal");
    b.items.push(Item {
        commit,
        bytes: sealed.bytes,
        hash: sealed.hash,
    });
    b.items.len() - 1
}

/// Appends a CONFIG. `authority` is the URL of the one backend, or `None` for
/// a detached CONFIG with no backends.
pub fn config(b: &mut Builder<'_>, epoch: u64, detached: bool, authority: Option<&str>) -> usize {
    let common = b.header(CommitKind::Config, epoch);
    let (authority_id, backends) = match authority {
        Some(url) => (
            "b1".to_owned(),
            vec![ConfigBackend {
                id: "b1".to_owned(),
                url: url.to_owned(),
                role: BackendRole::Authority,
                state: BackendState::InSync,
                since_seq: CommitSeq(0),
            }],
        ),
        None => (String::new(), Vec::new()),
    };
    push(
        b,
        Commit::Config(ConfigCommit {
            common,
            config_version: 1,
            detached,
            authority: authority_id,
            policy_ver: 0,
            backends,
            policy: Vec::new(),
        }),
    )
}

/// What a request left in the bucket and what it read, over `ops`.
pub struct Seen {
    pub mutations: usize,
    pub lease: usize,
    pub data: usize,
    pub commit_lists: usize,
}

pub fn seen(ops: &[OpRecord]) -> Seen {
    let mut s = Seen {
        mutations: 0,
        lease: 0,
        data: 0,
        commit_lists: 0,
    };
    for op in ops {
        if op.kind.is_mutation() {
            s.mutations += 1;
        }
        // A LIST's key is its prefix without the trailing slash.
        let part = |name: &str| op.key.split('/').any(|c| c == name);
        if part("lease") {
            s.lease += 1;
        }
        if part("segments") || part("map") || part("index") {
            s.data += 1;
        }
        if op.kind == OpKind::List && part("commits") {
            s.commit_lists += 1;
        }
    }
    s
}

/// The op budget of an admitted import (D9): no write, no `lease`, nothing
/// under `segments/`, `map/` or `index/`, at most two LISTs of `commits/`.
pub fn assert_budget(ops: &[OpRecord], label: &str) {
    let s = seen(ops);
    assert_eq!(s.mutations, 0, "{label}: import wrote to the bucket");
    assert_eq!(s.lease, 0, "{label}: import touched the lease");
    assert_eq!(s.data, 0, "{label}: import touched segments, map or index");
    assert!(
        s.commit_lists <= 2,
        "{label}: {} LISTs of commits/",
        s.commit_lists
    );
}

/// A registry that `admit` never reaches: nothing is registered.
pub struct NoRegistry;

impl Registrar for NoRegistry {
    fn name_taken(&self, _name: &str) -> Result<bool, lunix_iface::Error> {
        Ok(false)
    }
    fn uuid_registered(&self, _volume: &VolumeUuid) -> Result<bool, lunix_iface::Error> {
        Ok(false)
    }
    fn register(&self, _entry: &Registration<'_>) -> Result<(), lunix_iface::Error> {
        Err(lunix_iface::Error::Refused {
            why: "admit does not register",
        })
    }
}

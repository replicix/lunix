//! A minimal rig for the collector tests of M14 run C: the phase 1 `Vol`
//! with a remote half over fakes of every port (reaper, tier, HEAD, lease,
//! commit kinds). Run F's fault store and oracle recount extend it.
#![allow(dead_code)]

#[path = "../common/mod.rs"]
pub mod common;

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use lunix_format::{CommitSeq, Epoch, ObjId, PackId, SegId};
use lunix_gc::condemned::ObjectRef;
use lunix_gc::remote::commits::Probe;
use lunix_gc::remote::config::{RemoteConfig, RemoteGetRate};
use lunix_gc::remote::epoch::OpenFloor;
use lunix_gc::remote::gate::Authority;
use lunix_gc::remote::half::{HalfParts, RemoteGc};
use lunix_gc::remote::ports::{
    AuthorityRead, CommitKinds, HeadAnswer, Heads, LocalSide, OwnEpoch, Sender, Settle, Settled,
    SubmitFail, Unsent, WindowFacts,
};
use lunix_gc::remote::queue::key_of;
use lunix_gc::Gc;
use lunix_iface::gc::RemoteKey;
use lunix_iface::store::{CommitStore, SegmentStore};
use lunix_iface::{Error, Result};

pub use common::Vol;

/// The remote grace of the rig: longer than the volume's `GRACE` (60 s).
pub const REMOTE_GRACE: Duration = Duration::from_secs(240);

/// How the fake reaper settles a key on `pump`.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Policy {
    Deleted,
    AlreadyGone,
    Ambiguous,
    Unsent,
}

#[derive(Default)]
struct Inner {
    authority: Option<Authority>,
    window: Option<WindowFacts>,
    listed: bool,
    queue: VecDeque<RemoteKey>,
    settled: Vec<Settled>,
    /// Every key a DELETE was "sent" for, in order.
    sent: Vec<String>,
    bucket: BTreeSet<String>,
    kinds: BTreeMap<u64, Probe>,
    kind_errors: BTreeSet<u64>,
    heads: BTreeMap<u64, HeadAnswer>,
    head_requests: Vec<u64>,
    cleared: Vec<ObjectRef>,
    clear_refused: bool,
    forgotten: Vec<ObjectRef>,
    rerecorded: Vec<u64>,
    unlinked: Vec<u64>,
    submit_fail: Option<SubmitFail>,
    cancels: u64,
    remote_only: BTreeSet<u64>,
}

/// The fake world behind every port of the half.
pub struct Fake {
    inner: Mutex<Inner>,
    store: lunix_testkit::MemStore,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

impl Fake {
    fn new(store: lunix_testkit::MemStore) -> Arc<Self> {
        Arc::new(Self {
            inner: Mutex::new(Inner {
                authority: Some(Authority::Confirmed),
                listed: true,
                ..Inner::default()
            }),
            store,
        })
    }

    /// Marks a segment as evicted: its unlink frees no local bytes.
    pub fn set_remote_only(&self, seg: SegId) {
        lock(&self.inner).remote_only.insert(seg.raw());
    }

    /// What a dead process loses: the queue and the answers nobody took.
    pub fn forget_inflight(&self) {
        let mut g = lock(&self.inner);
        g.queue.clear();
        g.settled.clear();
    }

    /// How many queued keys the collector cancelled before they were sent.
    pub fn cancels(&self) -> u64 {
        lock(&self.inner).cancels
    }

    pub fn set_authority(&self, a: Authority) {
        lock(&self.inner).authority = Some(a);
    }

    pub fn set_window(&self, w: Option<WindowFacts>) {
        lock(&self.inner).window = w;
    }

    pub fn set_listed(&self, on: bool) {
        lock(&self.inner).listed = on;
    }

    pub fn set_kind(&self, seq: u64, p: Probe) {
        lock(&self.inner).kinds.insert(seq, p);
    }

    pub fn fail_kind(&self, seq: u64, on: bool) {
        let mut g = lock(&self.inner);
        if on {
            g.kind_errors.insert(seq);
        } else {
            g.kind_errors.remove(&seq);
        }
    }

    pub fn set_head(&self, seg: SegId, a: HeadAnswer) {
        lock(&self.inner).heads.insert(seg.raw(), a);
    }

    pub fn head_requests(&self) -> Vec<u64> {
        lock(&self.inner).head_requests.clone()
    }

    pub fn refuse_clear(&self, on: bool) {
        lock(&self.inner).clear_refused = on;
    }

    pub fn fail_submit(&self, f: Option<SubmitFail>) {
        lock(&self.inner).submit_fail = f;
    }

    /// Keys queued for the reaper and not yet pumped.
    pub fn queued(&self) -> Vec<String> {
        lock(&self.inner)
            .queue
            .iter()
            .map(|k| k.as_str().to_owned())
            .collect()
    }

    /// Keys a DELETE was sent for (any outcome but unsent).
    pub fn sent(&self) -> Vec<String> {
        lock(&self.inner).sent.clone()
    }

    pub fn in_bucket(&self, key: &str) -> bool {
        lock(&self.inner).bucket.contains(key)
    }

    pub fn put_in_bucket(&self, key: &str) {
        lock(&self.inner).bucket.insert(key.to_owned());
    }

    pub fn cleared(&self) -> Vec<ObjectRef> {
        lock(&self.inner).cleared.clone()
    }

    pub fn forgotten(&self) -> Vec<ObjectRef> {
        lock(&self.inner).forgotten.clone()
    }

    pub fn rerecorded(&self) -> Vec<u64> {
        lock(&self.inner).rerecorded.clone()
    }

    pub fn unlinked(&self) -> Vec<u64> {
        lock(&self.inner).unlinked.clone()
    }

    /// Settles every queued key by `policy` (the reaper's thread).
    pub fn pump(&self, policy: Policy) -> usize {
        let mut g = lock(&self.inner);
        let mut n = 0;
        while let Some(key) = g.queue.pop_front() {
            n += 1;
            let settle = match policy {
                Policy::Deleted => {
                    g.sent.push(key.as_str().to_owned());
                    g.bucket.remove(key.as_str());
                    Settle::Deleted
                }
                Policy::AlreadyGone => {
                    g.sent.push(key.as_str().to_owned());
                    Settle::AlreadyGone
                }
                Policy::Ambiguous => {
                    g.sent.push(key.as_str().to_owned());
                    Settle::Ambiguous
                }
                Policy::Unsent => Settle::Unsent(Unsent::Fence),
            };
            g.settled.push(Settled { key, settle });
        }
        n
    }
}

impl OwnEpoch for Fake {
    fn epoch(&self) -> Epoch {
        Epoch(1)
    }
}

impl AuthorityRead for Fake {
    fn authority(&self) -> Authority {
        lock(&self.inner).authority.unwrap_or(Authority::NoToken)
    }

    fn window(&self) -> Option<WindowFacts> {
        lock(&self.inner).window
    }

    fn commits_listed(&self) -> bool {
        lock(&self.inner).listed
    }
}

impl Sender for Fake {
    fn submit(&self, key: &RemoteKey) -> std::result::Result<(), SubmitFail> {
        let mut g = lock(&self.inner);
        if let Some(f) = g.submit_fail {
            return Err(f);
        }
        if g.queue.contains(key) {
            return Err(SubmitFail::Busy);
        }
        g.queue.push_back(key.clone());
        Ok(())
    }

    fn cancel(&self, key: &RemoteKey) -> bool {
        let mut g = lock(&self.inner);
        let before = g.queue.len();
        g.queue.retain(|k| k != key);
        let removed = g.queue.len() != before;
        if removed {
            g.cancels += 1;
        }
        removed
    }

    fn drain(&self) -> Vec<Settled> {
        std::mem::take(&mut lock(&self.inner).settled)
    }

    fn is_closed(&self) -> bool {
        false
    }
}

impl LocalSide for Fake {
    fn unlink_segment(&self, seg: SegId) -> Result<u64> {
        let remote_only = {
            let mut g = lock(&self.inner);
            g.unlinked.push(seg.raw());
            g.remote_only.contains(&seg.raw())
        };
        let n = SegmentStore::delete(&self.store, seg)?;
        // An evicted segment has no local bytes: `unlink_local` frees 0.
        Ok(if remote_only { 0 } else { n })
    }

    fn clear_segment_mark(&self, seg: SegId) -> bool {
        let mut g = lock(&self.inner);
        if g.clear_refused {
            return false;
        }
        g.cleared.push(ObjectRef::Segment(seg));
        true
    }

    fn clear_pack_mark(&self, pack: PackId) -> bool {
        let mut g = lock(&self.inner);
        if g.clear_refused {
            return false;
        }
        g.cleared.push(ObjectRef::Pack(pack));
        true
    }

    fn mark_remote(&self, seg: SegId, _size: u64) -> Result<()> {
        lock(&self.inner).rerecorded.push(seg.raw());
        Ok(())
    }

    fn forget_scanned(&self, obj: ObjectRef) {
        lock(&self.inner).forgotten.push(obj);
    }
}

impl Heads for Fake {
    fn request(&self, seg: SegId) {
        lock(&self.inner).head_requests.push(seg.raw());
    }

    fn take(&self, seg: SegId) -> Option<HeadAnswer> {
        lock(&self.inner).heads.remove(&seg.raw())
    }
}

impl CommitKinds for Fake {
    fn probe(&self, seq: CommitSeq) -> Result<Option<Probe>> {
        let g = lock(&self.inner);
        if g.kind_errors.contains(&seq.0) {
            return Err(Error::Io(std::io::Error::other("injected kind read error")));
        }
        if let Some(p) = g.kinds.get(&seq.0) {
            return Ok(Some(*p));
        }
        drop(g);
        // The bucket holds what the store holds: a FULL by default.
        match CommitStore::get(&self.store, seq) {
            Ok(_) => Ok(Some(Probe::Kind(lunix_format::commit::CommitKind::Full))),
            Err(e) if e.kind() == lunix_iface::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e),
        }
    }
}

/// A volume whose collector has a remote half over the fakes. The token is
/// confirmed at time 0, epoch 1; the engine opened at `(1, 1)`.
pub fn remote_vol(extents_per_segment: u64) -> (Vol, Arc<Fake>) {
    let mut v = Vol::new(extents_per_segment);
    let fake = Fake::new(v.store.clone());
    let half = half_over(&fake, Duration::ZERO);
    v.gc = Gc::new(Arc::new(v.store.clone()), v.cfg).with_remote(Arc::new(half));
    (v, fake)
}

/// A half over `fake` whose token was confirmed at `confirmed_at`.
pub fn half_over(fake: &Arc<Fake>, confirmed_at: Duration) -> RemoteGc {
    half_with_floor(fake, confirmed_at, ObjId::new(1, 1).expect("id"))
}

/// As [`half_over`], for an engine whose first id of this instance is `floor`.
pub fn half_with_floor(fake: &Arc<Fake>, confirmed_at: Duration, floor: ObjId) -> RemoteGc {
    RemoteGc::new(HalfParts {
        config: RemoteConfig::new(
            REMOTE_GRACE,
            Duration::from_secs(3600),
            RemoteGetRate::SameAsGc,
        )
        .expect("config"),
        auth: fake.clone(),
        open_floor: OpenFloor::new(floor),
        confirmed_at,
        sender: fake.clone(),
        local: fake.clone(),
        heads: fake.clone(),
        kinds: fake.clone(),
    })
}

/// The bucket key of a segment.
pub fn seg_key(seg: SegId) -> String {
    key_of(ObjectRef::Segment(seg))
        .expect("key")
        .as_str()
        .to_owned()
}

/// A dead segment: written, overwritten and cut past `retain_last`, so no
/// retained FULL reaches it. Returns it.
pub fn dead_segment(v: &mut Vol) -> SegId {
    v.write(0, 1);
    v.commit().expect("commit");
    let dead = v.hint(0).seg;
    for seed in 2..8 {
        v.write(0, seed);
        v.commit().expect("commit");
    }
    dead
}

/// Steps until the pass is done, advancing the clock by `dt` between steps.
pub fn pass_with(v: &mut Vol, dt: Duration) {
    for _ in 0..10_000 {
        let p = v.step().expect("step");
        if p.done || p.state == lunix_iface::gc::GcState::Idle {
            return;
        }
        v.clock.advance(dt);
    }
    panic!("a pass did not finish");
}

fn high_water(commits: &[lunix_format::commit::Commit]) -> u64 {
    use lunix_format::commit::Commit;
    commits
        .iter()
        .filter_map(|c| match c {
            Commit::Full(f) => Some(f),
            _ => None,
        })
        .flat_map(|f| {
            f.new_segments
                .iter()
                .chain(&f.map_packs)
                .chain(&f.index_packs)
                .chain(f.map_root.pack.iter())
                .map(|id| id.raw())
                .collect::<Vec<_>>()
        })
        .max()
        .unwrap_or(0)
}

/// Runs `f` over the volume's view (the one the phase 1 `Vol` builds).
pub fn with_view<R>(v: &Vol, f: impl FnOnce(&lunix_iface::gc::GcView<'_>) -> R) -> R {
    use lunix_iface::gc::{GcView, TipInfo};
    let view = GcView {
        retained: &v.retained,
        tip: TipInfo {
            commit_seq: v.tip.common.commit_seq,
            map_root: v.tip.map_root,
            chain_floor: v.tip.chain_floor,
            high_water_mark: high_water(&v.retained),
            newest_config: None,
        },
        pins: &v.store,
        map: &*v.map,
        index: &*v.index,
        segments: &v.store,
        packs: &v.store,
        commits: &v.store,
        commit_codec: &*v.commit_codec,
        extents: &*v.codec,
        state: &v.store,
        space: &*v.space,
        clock: &*v.clock,
        params: v.params(),
    };
    f(&view)
}

/// One urgent pass (it aborts the pass in progress first).
pub fn urgent(v: &mut Vol, want: u64) -> Result<lunix_iface::gc::GcProgress> {
    use lunix_iface::gc::Collector;
    let mut gc = std::mem::replace(&mut v.gc, Gc::new(Arc::new(v.store.clone()), v.cfg));
    let r = with_view(v, |view| gc.urgent(view, want));
    v.gc = gc;
    r
}

/// A sealed segment no commit names and no entry points into: an output of an
/// earlier owner (or of a retry of this process), above the volume's mark.
pub fn orphan_segment(v: &Vol) -> SegId {
    use lunix_format::{Codec, ExtentKind, Level};
    use lunix_iface::crypto::EncodingDesc;
    let data = common::data_of(9_999);
    let id = v.codec.chunk_id(ExtentKind::Data, &data);
    let mut ext = Vec::new();
    v.codec
        .seal(
            ExtentKind::Data,
            &id,
            &EncodingDesc {
                codec: Codec::Raw,
                level: Level(0),
                ulen: common::CHUNK,
                dict_id: None,
            },
            &data,
            &mut ext,
        )
        .expect("seal");
    let mut w = v.store.open_segment().expect("open");
    w.append_extent(&id, None, &ext).expect("append");
    w.seal(None).expect("seal segment").seg
}

/// As [`remote_vol`], with one condition of rule 3 switched off (the `mutate`
/// feature, `tests/remote_mutate.rs`).
#[cfg(feature = "mutate")]
pub fn remote_vol_gate_off(
    extents_per_segment: u64,
    gate: lunix_gc::remote::gate::Gate,
    confirmed_at: Duration,
    floor: ObjId,
) -> (Vol, Arc<Fake>) {
    let mut v = Vol::new(extents_per_segment);
    let fake = Fake::new(v.store.clone());
    let half = half_with_floor(&fake, confirmed_at, floor).with_gate_off(gate);
    v.gc = Gc::new(Arc::new(v.store.clone()), v.cfg).with_remote(Arc::new(half));
    (v, fake)
}

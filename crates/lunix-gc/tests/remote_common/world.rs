//! A volume with owners that follow one another (M14 run F).
//!
//! One `Vol` is the volume's content; the **bucket** is a [`FaultStore`] that
//! every owner shares. A takeover gives the volume a new lease epoch, a new
//! collector with its own half, a new `Fake` of the ports and an index built
//! as a new host builds it: from the runs the tip's `index_packs` name, with
//! none of the old owner's flags, at the new dedup scope. The old owner's
//! `Fake` is still there (a zombie): what it sent is in the bucket's log, and
//! a `Hold` it met lands when the test says so.
//!
//! What this approximates: the local store stays the one `MemStore` across
//! owners (a real host starts from the import), and a "publication" is the
//! harness copying the names of what the local store holds into the bucket,
//! not the publisher. What a new owner finds in that store when it takes over
//! is *inherited*: the oracle counts it only while the bucket has it too (49
//! M1), because a real importer has no other copy. The collector, the remote
//! half and its gate are the real ones. The index is the testkit's
//! `MemIndex`, with the dedup gate of `lunix-testkit/src/index.rs`; the
//! contract test `gate_allows` (`lunix-iface/src/contract/index.rs`) ties
//! `LsmIndex` to the same rule.
#![allow(dead_code, reason = "each test binary uses part of the rig")]

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::Duration;

use lunix_format::commit::{Commit, CommitKind, CommonHeader, Full};
use lunix_format::local::RollbackFloor;
use lunix_format::node::DataEntry;
use lunix_format::{
    ChunkId, Codec, CommitSeq, Epoch, ExtentKind, Hint, IdLen, IdPrefix, Level, LineageIdx, ObjId,
    SegId, WriteSeq,
};
use lunix_gc::remote::gate::Authority;
use lunix_gc::remote::ports::WindowFacts;
use lunix_gc::Gc;
use lunix_iface::clock::Clock;
use lunix_iface::crypto::{CommitCodec, EncodingDesc};
use lunix_iface::index::ChunkIndex;
use lunix_iface::map::{entry_hint, ChunkNo};
use lunix_iface::space::{SpaceGate, SpaceKind};
use lunix_iface::store::{
    CommitStore, IdAllocator, PackStore, PinKind, PinRoot, SegmentStore, SegmentWriter, VolumeDir,
};
use lunix_iface::Result;
use lunix_testkit::{IndexImage, MemIndex};

use super::fault::FaultStore;
use super::oracle::{self, Report};
use super::{common, half_with_floor, pass_with, Fake, Vol};

const STEP: Duration = Duration::from_secs(100);

/// One volume, its owners and the shared bucket.
pub struct World {
    pub v: Vol,
    pub bucket: Arc<FaultStore>,
    /// The ports of the owner that runs now.
    pub fake: Arc<Fake>,
    pub epoch: u64,
    pending: BTreeMap<u64, Option<u64>>,
    /// Index runs made and not published: only this host has them.
    local_runs: BTreeSet<String>,
    /// What the current owner found in the local store when it took over.
    inherited: BTreeSet<String>,
    /// Sizes of the index runs this world made (the lists give the rest).
    run_sizes: BTreeMap<String, u64>,
    /// Commit numbers published (every commit of this world is a FULL).
    commit_kinds: BTreeSet<u64>,
    upto: Option<SegId>,
    published: BTreeSet<String>,
    /// The index as the last commit left it: what a new host derives its own
    /// from (the runs of the tip).
    pub tip_index: IndexImage,
    /// The index as it was when the bucket last received a publication.
    pub published_index: IndexImage,
    /// The FULLs of the authority window at the last publication: from the
    /// two-level floor to the tip (G30, S1 of review 40).
    pub window: Vec<CommitSeq>,
    /// Dedup lookups that hit / missed in `commit`.
    pub dedup_hits: u64,
    pub dedup_misses: u64,
    /// A change of every half this world builds (the mutation check of the
    /// gate runner switches one gate off with it).
    half_hook: Option<HalfHook>,
    /// The next takeover is by a lazy host: it lists every segment of the
    /// bucket (the tier does), so the local list keeps them all.
    lazy_next: bool,
    /// The cross-epoch dedup gate is on (the index of a new host is at the
    /// new scope). Off only to measure what the gate costs.
    dedup_gate: bool,
}

/// What a test does to each half the world builds.
pub type HalfHook = fn(lunix_gc::remote::half::RemoteGc) -> lunix_gc::remote::half::RemoteGc;

impl World {
    /// A volume whose first owner has lease epoch 1. `eps` extents per
    /// segment.
    pub fn new(eps: u64) -> Self {
        Self::shaped(eps, common::Shape::default())
    }

    /// As [`new`](Self::new), for a volume of `shape` (chunk size and mode).
    pub fn shaped(eps: u64, shape: common::Shape) -> Self {
        Self::with_chunks(eps, common::CHUNKS, shape)
    }

    /// As [`shaped`](Self::shaped), for a volume of `chunks` chunks.
    pub fn with_chunks(eps: u64, chunks: u64, shape: common::Shape) -> Self {
        let mut v = Vol::shaped(eps, chunks, shape);
        let bucket = FaultStore::new();
        // The ids of this owner's tenure are of its epoch.
        v.store
            .mem_ids()
            .observe(ObjId::new(1, 1).expect("id").raw());
        v.index.set_dedup_scope(1);
        let fake = Fake::with_bucket(v.store.clone(), bucket.clone(), 1);
        fake.answer_heads_from_bucket(true);
        fake.answer_kinds_from_bucket(true);
        let half = half_with_floor(&fake, Duration::ZERO, ObjId::new(1, 1).expect("id"));
        v.gc = Gc::new(Arc::new(v.store.clone()), v.cfg).with_remote(Arc::new(half));
        let tip_index = v.index.image();
        let published_index = tip_index.clone();
        let mut w = Self {
            v,
            bucket,
            fake,
            epoch: 1,
            pending: BTreeMap::new(),
            local_runs: BTreeSet::new(),
            inherited: BTreeSet::new(),
            run_sizes: BTreeMap::new(),
            commit_kinds: BTreeSet::new(),
            upto: None,
            published: BTreeSet::new(),
            tip_index,
            published_index,
            window: Vec::new(),
            dedup_hits: 0,
            dedup_misses: 0,
            half_hook: None,
            lazy_next: false,
            dedup_gate: true,
        };
        w.publish();
        w
    }

    pub fn write(&mut self, ci: u64, seed: u64) {
        self.pending.insert(ci % self.v.chunks, Some(seed));
    }

    pub fn discard(&mut self, ci: u64) {
        self.pending.insert(ci % self.v.chunks, None);
    }

    /// The hint of chunk `ci` at the tip.
    pub fn hint(&self, ci: u64) -> Hint {
        self.v.hint(ci)
    }

    pub fn chunk_id(&self, seed: u64) -> ChunkId {
        self.v.id_of(seed)
    }

    /// A cut and FULL of this owner's epoch. A write whose id the index
    /// answers for dedup (`get_for_dedup`, the gate included) names the hit's
    /// extent and writes nothing; any other write makes a new extent.
    pub fn commit(&mut self) -> Result<()> {
        let v = &mut self.v;
        let mut writer: Option<Box<dyn SegmentWriter>> = None;
        let mut new_segments: Vec<SegId> = Vec::new();
        let mut inserts: Vec<(ChunkId, Hint)> = Vec::new();
        let mut sets: Vec<(u64, Option<DataEntry>)> = Vec::new();
        let pending = std::mem::take(&mut self.pending);
        for (&ci, op) in &pending {
            let Some(seed) = *op else {
                sets.push((ci, None));
                continue;
            };
            let data = v.data_of(seed);
            let id = v.codec.chunk_id(ExtentKind::Data, &data);
            if let Some(hit) = v.index.get_for_dedup(&id)? {
                self.dedup_hits += 1;
                sets.push((
                    ci,
                    Some(DataEntry {
                        lineage: LineageIdx(0),
                        seg: hit.hint.seg,
                        off: hit.hint.off,
                        clen: hit.hint.clen,
                        prefix: IdPrefix::of(&id, IdLen::Sixteen),
                    }),
                ));
                continue;
            }
            self.dedup_misses += 1;
            if writer.as_ref().is_some_and(|w| w.is_full()) {
                let s = writer.take().expect("writer").seal(None)?;
                v.space.charge(SpaceKind::Segments, s.size_bytes)?;
                new_segments.push(s.seg);
            }
            let w = match &mut writer {
                Some(w) => w,
                None => writer.insert(v.store.open_segment()?),
            };
            let mut ext = Vec::new();
            v.codec.seal(
                ExtentKind::Data,
                &id,
                &EncodingDesc {
                    codec: Codec::Raw,
                    level: Level(0),
                    ulen: v.shape.chunk,
                    dict_id: None,
                },
                &data,
                &mut ext,
            )?;
            let h = w.append_extent(&id, None, &ext)?;
            inserts.push((id, h));
            sets.push((
                ci,
                Some(DataEntry {
                    lineage: LineageIdx(0),
                    seg: h.seg,
                    off: h.off,
                    clen: h.clen,
                    prefix: IdPrefix::of(&id, IdLen::Sixteen),
                }),
            ));
        }
        if let Some(w) = writer.take() {
            let s = w.seal(None)?;
            v.space.charge(SpaceKind::Segments, s.size_bytes)?;
            new_segments.push(s.seg);
        }
        let mut rehints = Vec::new();
        if !v.moved.is_empty() {
            let olds: std::collections::HashMap<Hint, Hint> =
                v.moved.iter().map(|m| (m.old, m.new)).collect();
            let root = v.tip.map_root;
            v.map.walk_leaves(&root, &mut |ci, e| {
                if let Some(&new) = olds.get(&entry_hint(e)) {
                    rehints.push((ci, entry_hint(e), new));
                }
            })?;
            new_segments.extend(v.moved.iter().map(|m| m.new.seg));
            v.moved.clear();
        }
        {
            let mut txn = v.map.begin_update()?;
            for (ci, e) in &sets {
                match e {
                    Some(e) => txn.set(ChunkNo(*ci), *e)?,
                    None => txn.set_hole(ChunkNo(*ci))?,
                }
            }
            for (ci, old, new) in &rehints {
                txn.rehint(*ci, *old, *new)?;
            }
            txn.commit()?;
        }
        let mut pack = v.store.open_pack()?;
        let res = v.map.seal(&mut *pack)?;
        let mut map_packs = Vec::new();
        if !pack.is_empty() {
            let sp = pack.seal()?;
            v.space.charge(SpaceKind::Map, sp.size_bytes)?;
            map_packs.push(sp.pack);
        }
        let seq = CommitSeq(v.tip.common.commit_seq.0 + 1);
        let chain_floor = CommitSeq(seq.0.saturating_sub(1)).max(v.tip.chain_floor);
        new_segments.sort_unstable();
        new_segments.dedup();
        let tip_bytes = v.store.get(v.tip.common.commit_seq)?;
        let full = Full {
            common: CommonHeader {
                kind: CommitKind::Full,
                commit_seq: seq,
                epoch: Epoch(self.epoch),
                parent_hash: v.commit_codec.object_hash(&tip_bytes),
                created_at: v.clock.now(),
            },
            cut_seq: WriteSeq(seq.0),
            size: v.tip.size,
            chain_floor,
            map_root: res.root,
            heat: None,
            map_packs,
            new_segments: new_segments.clone(),
            // The manifest as it is when the cut is sealed: a FULL names every
            // run the index holds, so a host that imports the tip derives the
            // whole index (49 S8), and a run the index has dropped is not named.
            index_packs: v.index.runs()?.into_iter().map(|r| r.id).collect(),
        };
        let sealed = v.commit_codec.seal_commit(&Commit::Full(full.clone()))?;
        v.store.put(seq, &sealed.bytes)?;
        v.space
            .charge(SpaceKind::Commits, sealed.bytes.len() as u64)?;
        v.tip = full.clone();
        v.retained.push(Commit::Full(full));
        v.retained.retain(|r| r.common().commit_seq >= chain_floor);
        v.store.raise_rollback_floor(&RollbackFloor {
            max_commit_seq: seq,
            tip_hash: sealed.hash,
        })?;
        if let Some(&m) = new_segments.iter().max() {
            self.upto = Some(self.upto.map_or(m, |u| u.max(m)));
        }
        for (id, h) in inserts {
            v.index.insert(id, h)?;
        }
        if let Some(upto) = self.upto {
            for r in v.index.persist(upto)? {
                v.space.charge(SpaceKind::Index, r.size_bytes)?;
                self.local_runs.insert(oracle::run_key(r.id));
                self.run_sizes.insert(oracle::run_key(r.id), r.size_bytes);
            }
        }
        self.tip_index = v.index.image();
        Ok(())
    }

    /// Writes and cuts `n` FULLs of overwrites of chunk 0 (`from..from + n`
    /// as seeds): what makes older extents dead.
    pub fn overwrite(&mut self, from: u64, n: u64) {
        for seed in from..from + n {
            self.write(0, seed);
            self.commit().expect("commit");
        }
    }

    /// The tip's FULL.
    pub fn tip_seq(&self) -> CommitSeq {
        self.v.tip.common.commit_seq
    }

    /// The FULLs the local store retains, ascending.
    pub fn retained_seqs(&self) -> Vec<CommitSeq> {
        self.v
            .retained
            .iter()
            .map(|c| c.common().commit_seq)
            .collect()
    }

    /// Puts the names of everything the local store holds that was never put
    /// before into the bucket (the publisher's job), moves the authority tip
    /// to the local tip and the window floor to the least `chain_floor` of
    /// the retained FULLs.
    pub fn publish(&mut self) {
        let store = &self.v.store;
        // A segment is immutable: its footer goes into the bucket model with it
        // (a ranged GET of the footer answers it, 49 S6).
        let mut footers: BTreeMap<String, lunix_format::segment::FooterBody> = BTreeMap::new();
        let mut keys: Vec<(String, u64)> = Vec::new();
        for s in SegmentStore::list(store).expect("segments") {
            let key = oracle::segment_key(s.seg);
            if !self.published.contains(&key) {
                footers.insert(
                    key.clone(),
                    SegmentStore::footer(store, s.seg).expect("the footer of a listed segment"),
                );
            }
            keys.push((key, s.size_bytes));
        }
        keys.extend(
            lunix_iface::store::PackRead::list_packs(store)
                .expect("packs")
                .into_iter()
                .map(|p| (oracle::pack_key(p.pack), p.size_bytes)),
        );
        for c in CommitStore::list(store).expect("commits") {
            keys.push((oracle::commit_key(c.seq), c.size_bytes));
        }
        for k in std::mem::take(&mut self.local_runs) {
            let n = self.run_size(&k);
            keys.push((k, n));
        }
        // Runs the retained FULLs name (a takeover's index may have made none
        // of its own).
        for f in self.retained_fulls() {
            for r in &f.index_packs {
                let k = oracle::run_key(*r);
                if !self.published.contains(&k) {
                    let n = self.run_size(&k);
                    keys.push((k, n));
                }
            }
        }
        for c in CommitStore::list(store).expect("commits") {
            self.commit_kinds.insert(c.seq.0);
        }
        for (k, n) in keys {
            if self.published.insert(k.clone()) {
                match footers.remove(&k) {
                    Some(f) => self.bucket.put_segment(&k, n, f),
                    None => self.bucket.put(&k, n),
                }
            }
        }
        self.announce();
    }

    /// The size of the index run `key`: what the world recorded when it
    /// persisted the run, else what the index lists for it (a `Vol` commit of
    /// a phase 1 history made runs the world did not see). A run neither
    /// knows has no known size, and a size defaulted to 0 would undercount
    /// the bucket bytes the churn bound is checked against: it is a failure of
    /// the rig.
    pub fn run_size(&self, key: &str) -> u64 {
        if let Some(n) = self.run_sizes.get(key) {
            return *n;
        }
        self.v
            .index
            .all_runs()
            .expect("the index lists its runs")
            .into_iter()
            .find(|r| oracle::run_key(r.id) == key)
            .map(|r| r.size_bytes)
            .unwrap_or_else(|| panic!("the world does not know the size of the run {key}"))
    }

    /// The FULLs this owner cut and has not published: above the authority
    /// tip of the last publication.
    pub fn backlog(&self) -> Vec<CommitSeq> {
        let published = self.window.last().copied().unwrap_or(CommitSeq(0));
        (published.0 + 1..=self.tip_seq().0)
            .map(CommitSeq)
            .collect()
    }

    /// The pins of a publisher at this moment: `Unpublished` for the FULLs of
    /// the backlog, `AuthorityWindow` for the published window. A publisher
    /// that lags keeps the collector from the objects these name only by them.
    pub fn pin_publisher(&self) {
        self.set_pins(&self.backlog(), &self.window);
    }

    /// The window facts and the commit kinds of the bucket, to the ports of
    /// the owner that runs; nothing is uploaded.
    fn announce(&mut self) {
        for s in &self.commit_kinds {
            self.fake.set_kind(
                *s,
                lunix_gc::remote::commits::Probe::Kind(lunix_format::commit::CommitKind::Full),
            );
        }
        let tip = self.tip_seq();
        let floor = self
            .retained_fulls()
            .iter()
            .map(|f| f.chain_floor)
            .min()
            .unwrap_or(tip);
        self.window = (floor.0..=tip.0).map(CommitSeq).collect();
        self.fake.set_window(Some(WindowFacts {
            authority_tip: tip,
            floor,
        }));
        self.published_index = self.v.index.image();
        self.tip_index = self.published_index.clone();
    }

    fn retained_fulls(&self) -> Vec<Full> {
        self.v
            .retained
            .iter()
            .filter_map(|c| match c {
                Commit::Full(f) => Some(f.clone()),
                _ => None,
            })
            .collect()
    }

    /// The pins of a publisher: `Unpublished` for each FULL in `unpublished`,
    /// `AuthorityWindow` for each in `window`.
    pub fn set_pins(&self, unpublished: &[CommitSeq], window: &[CommitSeq]) {
        let mk = |kind: PinKind, seq: &CommitSeq| PinRoot {
            kind,
            name: seq.to_string(),
            commit_seq: *seq,
            deadline: None,
        };
        let mut roots: Vec<PinRoot> = unpublished
            .iter()
            .map(|s| mk(PinKind::Unpublished, s))
            .collect();
        roots.extend(window.iter().map(|s| mk(PinKind::AuthorityWindow, s)));
        self.v.store.set_pins(roots);
    }

    /// One collector pass with time between passes, then the reaper's answers
    /// by the bucket's own script, then stage C.
    pub fn pass(&mut self) {
        self.v.clock.advance(Duration::from_secs(300));
        pass_with(&mut self.v, STEP);
        self.fake.pump(super::Policy::Store);
        self.v.step().expect("stage C");
    }

    /// Passes until `done` holds, at most `max`.
    pub fn until(&mut self, max: usize, mut done: impl FnMut(&World) -> bool) -> bool {
        for _ in 0..max {
            if done(self) {
                return true;
            }
            self.pass();
        }
        done(self)
    }

    /// Passes until `key` is queued for the reaper (not pumped), then returns.
    pub fn until_queued(&mut self, key: &str, max: usize) -> bool {
        for _ in 0..max {
            self.v.clock.advance(Duration::from_secs(300));
            pass_with(&mut self.v, STEP);
            if self.fake.queued().iter().any(|k| k == key) {
                return true;
            }
            self.fake.pump(super::Policy::Store);
            self.v.step().expect("stage C");
        }
        false
    }

    /// Turns the cross-epoch dedup gate off for later takeovers (a new host's
    /// index stays at scope 0, as a phase 1 index is): the measure of what the
    /// gate costs in dedup hits (design 16).
    pub fn set_dedup_gate(&mut self, on: bool) {
        self.dedup_gate = on;
    }

    /// Changes the half of the owner that runs now and of every later owner
    /// (the mutation check of the gate runner).
    pub fn set_half_hook(&mut self, hook: Option<HalfHook>) {
        self.half_hook = hook;
        self.restart_gc(Arc::new(lunix_gc::config::NoHooks));
    }

    fn gated(&self, half: lunix_gc::remote::half::RemoteGc) -> lunix_gc::remote::half::RemoteGc {
        match self.half_hook {
            Some(hook) => hook(half),
            None => half,
        }
    }

    /// A process restart of the collector: nothing in memory but the files
    /// and the list; the reaper's queue and answers are lost. `hooks` stop it
    /// at a crash point when they say so.
    pub fn restart_gc(&mut self, hooks: Arc<dyn lunix_gc::config::GcHooks>) {
        self.fake.forget_inflight();
        let half = self.gated(half_with_floor(
            &self.fake,
            Duration::ZERO,
            ObjId::new(self.epoch, 1).expect("id"),
        ));
        self.v.gc = Gc::with_hooks(Arc::new(self.v.store.clone()), self.v.cfg, hooks)
            .with_remote(Arc::new(half));
    }

    fn assert_no_backlog(&self) {
        let unpublished: Vec<String> = oracle::local_keys(&self.v)
            .into_iter()
            .filter(|k| !self.published.contains(k))
            .collect();
        assert!(
            unpublished.is_empty() && self.local_runs.is_empty(),
            "a takeover with a backlog: use `takeover_adopting`: {unpublished:?}"
        );
    }

    /// The old owner stops being the owner and a new one begins: epoch + 1,
    /// the new host's index (`image`, at the new scope), a collector with a
    /// half of its own. Returns the old owner's ports. Nothing may be
    /// unpublished: a test with a backlog uses `takeover_adopting`.
    pub fn takeover_with_index(&mut self, image: &IndexImage) -> Arc<Fake> {
        self.assert_no_backlog();
        self.swap_owner(image, false)
    }

    /// The takeover itself, with no backlog check (the adopting path has set
    /// the backlog aside).
    ///
    /// `warm`: the new host also absorbs the footers of the window's segments
    /// into its index, as the warm of an import does (the runs of the tip do
    /// not hold the entries of the last cuts).
    fn swap_owner(&mut self, image: &IndexImage, warm: bool) -> Arc<Fake> {
        let old = Arc::clone(&self.fake);
        old.set_authority(Authority::EpochChanged);
        self.become_a_fresh_host();
        self.epoch += 1;
        let ids = self.v.store.mem_ids();
        ids.observe(ObjId::new(self.epoch, 1).expect("id").raw());
        let ix = MemIndex::from_image(ids, image);
        if warm {
            let mut segs: Vec<SegId> = self
                .retained_fulls()
                .iter()
                .flat_map(|f| f.new_segments.iter().copied())
                .collect();
            segs.sort_unstable();
            segs.dedup();
            for seg in segs {
                // A window segment the local store no longer holds is a real
                // warm's GET of the bucket's footer; the rig has none. The
                // oracle reports the segment if it is gone from the bucket too.
                let Ok(f) = SegmentStore::footer(&self.v.store, seg) else {
                    continue;
                };
                for e in f.entries {
                    ix.insert(
                        e.chunk_id,
                        Hint {
                            seg,
                            off: e.off,
                            clen: e.clen,
                        },
                    )
                    .expect("absorb");
                }
            }
        }
        if self.dedup_gate {
            ix.set_dedup_scope(self.epoch);
        }
        self.v.index = Arc::new(ix);
        let fake = Fake::with_bucket(self.v.store.clone(), self.bucket.clone(), self.epoch);
        fake.answer_heads_from_bucket(true);
        fake.answer_kinds_from_bucket(true);
        let half = self.gated(half_with_floor(
            &fake,
            Duration::ZERO,
            ObjId::new(self.epoch, 1).expect("id"),
        ));
        self.v.gc = Gc::new(Arc::new(self.v.store.clone()), self.v.cfg).with_remote(Arc::new(half));
        self.fake = fake;
        // Nothing is uploaded here: what the old owner left unpublished is
        // not the successor's to publish (49 M1).
        self.inherited = oracle::local_keys(&self.v);
        self.published.extend(self.inherited.iter().cloned());
        self.local_runs.clear();
        self.announce();
        old
    }

    /// The new host's local store holds what the import brings: the segments
    /// the retained FULLs name, not what the old owner kept for itself (a
    /// dead segment whose DELETE was in doubt). Without this the oracle's
    /// "present" would count the old owner's local copy.
    fn become_a_fresh_host(&mut self) {
        let mut named = BTreeSet::new();
        for f in self.retained_fulls() {
            let n = oracle::named_by(&self.v, &f);
            named.extend(n.keys);
            named.extend(n.entries.into_iter().map(|(k, _)| k));
        }
        for s in SegmentStore::list(&self.v.store).expect("segments") {
            if !self.lazy_next && !named.contains(&oracle::segment_key(s.seg)) {
                SegmentStore::delete(&self.v.store, s.seg).expect("the old owner's own copy");
            }
        }
        // The new host has no condemned list of its own yet.
        lunix_iface::store::GcStateStore::store_condemned(
            &self.v.store,
            &lunix_gc::condemned::CondemnedList::default()
                .to_file()
                .expect("an empty list encodes"),
        )
        .expect("the list is replaced");
    }

    /// The successor adopts the chain **as the bucket has it** at `tip`: the
    /// local commits above it (the old owner's unpublished backlog) are set
    /// aside, the tip, the retained FULLs and the map are those of `tip`, and
    /// the index is the one published with it. Then a takeover as usual.
    pub fn takeover_adopting(&mut self, tip: CommitSeq) -> Arc<Fake> {
        let store = self.v.store.clone();
        let f = oracle::full_of(&store, &*self.v.commit_codec, tip);
        // Only the tip can be set aside: newest first.
        let mut above: Vec<CommitSeq> = CommitStore::list(&store)
            .expect("commits")
            .into_iter()
            .map(|c| c.seq)
            .filter(|s| *s > tip)
            .collect();
        above.sort_unstable_by(|a, b| b.cmp(a));
        for seq in above {
            CommitStore::set_aside(&store, seq).expect("set aside");
        }
        let source: Arc<dyn lunix_iface::map::NodeSource> = Arc::new(store.clone());
        let map = lunix_map::RadixMap::open(
            self.v.codec.clone(),
            source,
            &f.map_root,
            self.v.chunks,
            lunix_map::MapConfig::new(256, IdLen::Sixteen),
        )
        .expect("the map of the adopted tip opens from the packs that are left");
        let mut retained = Vec::new();
        for n in f.chain_floor.0..=tip.0 {
            retained.push(Commit::Full(oracle::full_of(
                &store,
                &*self.v.commit_codec,
                CommitSeq(n),
            )));
        }
        self.v.tip = f;
        self.v.retained = retained;
        self.v.map = Arc::new(map);
        self.pending.clear();
        self.set_pins(&[], &[]);
        let image = self.runs_only(&self.published_index, &self.v.tip);
        self.swap_owner(&image, true)
    }

    /// A takeover by a host whose index is derived from the tip's runs.
    pub fn takeover(&mut self) -> Arc<Fake> {
        self.assert_no_backlog();
        let image = self.runs_only(&self.tip_index, &self.v.tip);
        self.swap_owner(&image, true)
    }

    /// A takeover by a host that imported lazily: every segment it inherits
    /// is in the bucket and not on its disk. The local file stays in the rig
    /// (its footer reads need it), but the half sees the segment as
    /// remote-only (an unlink frees 0 bytes: the E path of R12), and the
    /// oracle already counts an inherited key only while the bucket has it.
    pub fn takeover_lazy(&mut self) -> Arc<Fake> {
        self.lazy_next = true;
        let old = self.takeover();
        self.lazy_next = false;
        for s in SegmentStore::list(&self.v.store).expect("segments") {
            self.fake.set_remote_only(s.seg);
        }
        old
    }

    /// Everything present: the bucket, and what the current owner holds
    /// locally **of its own making**. An inherited local key counts only while
    /// the bucket has it too.
    pub fn present(&self) -> BTreeSet<String> {
        let mut p: BTreeSet<String> = oracle::local_keys(&self.v)
            .into_iter()
            .filter(|k| !self.inherited.contains(k))
            .collect();
        p.extend(self.bucket.keys());
        p.extend(self.local_runs.iter().cloned());
        p
    }

    /// The image a new host derives from the runs `tip` names: those run
    /// files and no other, none of the old host's drop, condemn or lazy state
    /// (49 S8).
    fn runs_only(&self, image: &IndexImage, tip: &Full) -> IndexImage {
        let named: Vec<u64> = tip.index_packs.iter().map(|r| r.raw()).collect();
        image.of_runs(&named)
    }

    /// The oracle's own index: the run files **the roots name** (the union of
    /// their `index_packs`), read afresh from what the index persisted, with
    /// none of the collector's flags, scope, vouches or memtable and none of
    /// the runs it persisted after the last cut (49 S6, 50 M4). Also returns
    /// the runs a root names that the index no longer holds.
    pub fn oracle_index(&self, roots: &[CommitSeq]) -> (MemIndex, Vec<String>) {
        let image = self.v.index.image();
        let held: BTreeSet<u64> = image.run_ids().into_iter().collect();
        let mut named: BTreeSet<u64> = BTreeSet::new();
        for seq in roots {
            let f = oracle::full_of(&self.v.store, &*self.v.commit_codec, *seq);
            named.extend(f.index_packs.iter().map(|r| r.raw()));
        }
        let gone: Vec<String> = named
            .iter()
            .filter(|r| !held.contains(r))
            .map(|r| format!("a root names the index run {r:#x}, which the index no longer holds"))
            .collect();
        let named: Vec<u64> = named.into_iter().collect();
        let index = MemIndex::from_image(self.v.store.mem_ids(), &image.of_runs(&named));
        (index, gone)
    }

    /// The oracle over `roots` (FULL commits). A root whose commit the local
    /// store no longer holds is a finding (`missing`), not a root the oracle
    /// skips; any other read failure of a root is an oracle error.
    pub fn recount(&self, roots: &[CommitSeq]) -> Report {
        let mut readable = Vec::new();
        let (mut lost, mut failed) = (Vec::new(), Vec::new());
        for seq in roots {
            match CommitStore::get(&self.v.store, *seq) {
                Ok(_) => readable.push(*seq),
                Err(e) if e.kind() == lunix_iface::ErrorKind::NotFound => {
                    let key = oracle::commit_key(*seq);
                    if self.bucket.has(&key) {
                        // The oracle reads the local store: the bucket's copy
                        // cannot be walked here, so this is not "missing".
                        failed.push(format!(
                            "root {seq:?} is gone locally and held by the bucket: not walked"
                        ));
                    } else {
                        lost.push(key);
                    }
                }
                Err(e) => failed.push(format!("root {seq:?} could not be read: {e}")),
            }
        }
        let (index, gone) = self.oracle_index(&readable);
        let mut report = oracle::recount(
            &self.v,
            &self.v.store,
            &readable,
            &self.present(),
            Some(&index),
            Some(&self.bucket),
        );
        report.roots += lost.len() + failed.len();
        report.missing.extend(lost);
        report.errors.extend(gone);
        report.errors.extend(failed);
        report
    }
}

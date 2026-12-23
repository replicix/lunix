# `lunix fsck` and `lunix-fsck`

The offline checker of a Lunix volume, as a library (`lunix-fsck`), the `lunix-fsck`
binary and, from M16, `lunix fsck NAME [--bucket URL]`. A run is a list of
**findings**, each with a stable code, a severity and an object; nothing else decides
the exit code.

| exit | meaning |
|---|---|
| 0 | clean (notes allowed) |
| 1 | warnings only |
| 2 | at least one error |
| 64 | usage |

`--json` prints the report as one JSON document (`exit`, `volume`, `mode`, `tip`,
`findings` with `code`, `severity`, `object`, `message`, `range`, `counts` per code,
`stats`, `uncovered`). At most 24 findings of one code are listed; `counts` has all of them.
No credential is ever printed: not in a finding, not in an error, not in the JSON.

## A local volume

`lunix-fsck [--deep] [--key-file F | --passphrase-fd N] <volume-dir>` takes the volume
`LOCK` (so it refuses a volume a daemon has attached) and checks, in order: the volume and
keys, the commit chain and R4, the map walk from every retained root (R2), segments and
packs (R3), the index, the journal, the ratios. The module documentation of `lunix-fsck`
lists the eight checks. It writes nothing unless a repair flag says so
(`--repair`, `--rebuild-index`, `--delete-orphans`, `--gc`, `--truncate-tip`,
`--reset-floor`, `--repair-pins`).

Two checks of the review of M14 are in the chain check:

- `pins.max_epoch` above the tip's epoch is `epoch_below_pin` (error): this host has seen a
  newer owner than the chain shows, so the chain is older than what it attached before.
- `chain_floor` against the older of the last `retain_last` FULLs (EPOCH and CONFIG commits do
  not count): **below** it is `chain_floor_low` (error: a writer never writes one), **above** it
  is `chain_floor` (warning: `retain_last` was raised, or another writer).

### The cache role

A volume whose `volume.json` says `tier = cache` keeps only some of its sealed segments; the
evictor drops one from the disk after it wrote a footer sidecar (`cache/foot/<id>`) and an
`evicted` record in `cache/inventory`. For such a volume a segment that a retained map names
and the disk lacks is judged like this:

| the disk lacks the segment, and | result |
|---|---|
| a sidecar opens (trailer and footer through the volume's `MetaCodec`, R3) | fine; the sidecar stands in for the footer, entries resolve against it, the ratios are known |
| the inventory records it `evicted`, no usable sidecar | fine; its entries are not resolved locally and the ratios are not reported |
| neither | `missing_local` (warning) |

Evicted data is never `map_entry_unresolved` or `missing`. The local checks (journal, index,
packs, checkpoint) are unchanged and run on what is resident. Two judgments are narrowed per
segment, never wholesale, and the report's "not covered" list says so: `index_extra` /
`index_stale` skip the index entries that hint at a segment evicted without a sidecar and judge
every other entry; the GC checks of GC's own files (the condemned list) always run, while the
dry run is not reported and `gc_liveness` counts the segments on the disk only: GC's mark reads
the disk's footers, so fsck's recount does not let the stand-in footer of an evicted segment
confirm a copy either, and both counters read zero for such a segment (the comparison stays exact
for every segment, a difference on an on-disk segment is an error; GC of such a volume runs
against the bucket, see `--bucket`). A damaged sidecar is as good as none (it is untrusted disk).
Nothing in `cache/` is written.

`--repair --gc` and `--repair --delete-orphans` are refused on every cache-role volume
(`tier = cache`), whether anything is evicted or not, and no evidence on the disk is consulted: an
offline pass reads the disk's segments only, while the copy of a chunk the index names may be in
the bucket alone, and the inventory and sidecars that would show it can be torn. The refusal comes
first, before any other check of the repair. Garbage collection of such a volume is the daemon's:
open the volume. A store-role volume is unchanged. If `volume.json` is missing or damaged the role
is unknown, but the `volume_json` error stops both repairs anyway.

A cache volume also holds sidecars for segments that no retained map names any more (condemned or
compacted away, still held by GC's retention window and grace period); the index keeps their
entries until GC deletes the segment. Those segments get no stand-in in the resolution (so
orphans, ratios, `gc_liveness` and repairs are unaffected), but each index entry that hints at one
is checked against the sidecar footer: it is fine when the footer lists that chunk id at that
offset with that length, and `index_stale` / `index_extra` otherwise (a chunk that a sidecar footer
holds counts as stored, so such an entry is `index_stale`, and `index_extra` only when no segment
holds the chunk). An entry for such a segment
with no usable sidecar but an `evicted` inventory record is not judged; the "not covered" list
says "cache role: N index entries name evicted segments with no sidecar; not judged locally". An
entry whose segment has no container, no sidecar and no inventory record is judged as in the
store role (a genuinely extra or stale entry), with one exception, unfinished GC work: a remote delete drops
the cache records of a segment (slab, sidecar, inventory record) before it sends the DELETE, and the
pass that finishes it drops the index entries and the condemned flag in one update, so a stop in
between leaves entries of a segment with no container, no sidecar and no inventory record. When
that segment is BOTH flagged condemned in the index AND on GC's condemned list
(`state/gc/condemned`, which must decode), its entries are not judged: they are counted in a
`gc_pending` note ("N index entries name K condemned segments whose cache records are gone; the
pass that settles them drops the entries"), and the index never offers a flagged entry for
dedup. A flag without the list entry, a list entry without the flag, a list that does not decode,
an inventory that does not read, or an inventory record of any state leaves the entry judged as
above (the `evicted` record, as before, is not judged and is counted in the "not covered" list).
So `index_extra` and `index_stale` are expected empty at rest in both roles; what is left
is a real finding (or, in the cache role, an entry the list above names as not judged or as
pending GC work).

The note is only for a segment that no retained root names or references. The roots are the
retained FULLs and GC's retained set below `chain_floor`; a commit below that set is no root,
whether or not GC has condemned or deleted it yet. A root references the segment when a map entry
that no footer fsck holds confirms hints at it, or the index names it for that entry's id prefix.
An entry its hint confirms in another segment keeps that copy, as in the liveness recount. A
flagged, listed segment without cache records that a root does name or reference is the warning
`condemned_referenced`: referenced data may be missing from the bucket. fsck is offline and
cannot tell whether the object is there, so run `--bucket`. It is a warning, not an error, because
a stop before the DELETE leaves the object in the bucket, and the daemon's HEAD then restores the
inventory record. A stop between a condemn and its recheck can leave it too (a commit made
meanwhile may use the segment again); the daemon's next passes then clear it. One that stays after
those passes is a real finding. No note is
given either while the root set is not whole: a pin on a commit outside the walked ones,
unreadable pins, or a commit below `chain_floor` that does not authenticate; the entries are then
`index_extra` / `index_stale` as judged otherwise.

Map packs are not segments: a cache volume never holds all of them (import fetches none, an offline
reconcile leaves them, and the cache tier reads `map/<pack>` from the bucket on demand). So a map
node whose pack is not on the disk of a cache-role volume is `map_pack_remote` (warning, once per
pack), not `map_node_missing`; run `--bucket` to check the pack. The walk does not descend below that
node and counts the skipped subtrees. A pack that is on the disk and fails its own checks stays
`map_node_missing` (error), and so does an absent pack on a store-role volume. What the skipped
subtrees would have told is not claimed: the chunk ratios are not reported, the GC checks and `--truncate-tip` see an incomplete walk, and `index_extra` / `index_stale` skip the index entries
that hint at a segment fsck holds no container for. Every error in a subtree that was walked is still
reported. The "not covered" list states the number of skipped subtrees and packs.

While any subtree was skipped (in any retained root's walk, the tip's included) no `orphan` or
`crash_leftover` is reported for segments and packs: a container that nothing walked references
may be referenced below the skipped node, so an operator must not delete it by hand. The "not
covered" list says "orphans are not judged: N map subtrees were not walked"; `--delete-orphans`
is refused on a cache volume in any case (see above). The byte totals per category are plain file
sizes and classify nothing as unreferenced.

## A bucket: `--bucket`

```
lunix-fsck --bucket s3://bucket[/prefix] --volume UUID [--deep [--sample N%]] [--rate B/s]
           [--retain-last N] [--local-dir DIR] [--key-file F | --passphrase-fd N] [--json]
```

**Read only.** The check never writes to the bucket and never touches a local volume
directory: it sends `GET`, ranged `GET`, `HEAD` and `LIST` and nothing else (the tests assert
zero mutations and zero multipart requests from the op log of every run, and the sources of the
check name no write call). It does not use the cache tier: that would create a slab and a
`cache/` directory.

S3 credentials come from the environment (`LUNIX_S3_FSCK_ACCESS_KEY_ID`,
`LUNIX_S3_FSCK_SECRET_ACCESS_KEY`, optional `LUNIX_S3_FSCK_SESSION_TOKEN`) or the AWS chain;
`LUNIX_S3_FSCK_ENDPOINT`, `_REGION`, `_PATH_STYLE`, `_ALLOW_HTTP` fill what the URL does not
say. `--local-dir DIR` reads a local copy's `state/pins` (the rollback floor, `max_epoch`, the
pin, `max_keyring_seq`), `state/gc/condemned`, the markers `state/gc/lost` and `state/gc/tenure`
and `integrity.key`, read only. A condemned list that does not decode does not fail the run: it is
recorded and the run reports `gc_list_lost`. `--retain-last`
(default 2) is the volume's `retain_last`, which the bucket does not record.

What is checked:

1. The `volume` object, the family keyring and the attach check (the same unlock as a local run).
2. The chain from the discovered tip to the newest FULL's `chain_floor`, every commit
   authenticated and linked (`commit_missing`, `commit_auth`, `chain_broken`, `bucket_unsupported`
   for a TRANSFER or DELTA). R4 as for an attach of the host the local copy comes from: with no
   floor given, the note `no_floor`; with one, `rollback`, `fork`, `fork_unverifiable`;
   `epoch_below_pin` against `--local-dir`'s `max_epoch`. `chain_floor` against `retain_last` as
   above.
3. The lease object through `open_lease_fresh`: `lease_stale` (an older epoch than the chain's:
   a replay), `lease_auth`, and the note `lease_absent`.
4. **The map walk from every retained root:** the FULLs from `chain_floor` to the tip and the
   FULLs below it that GC keeps, down to the lowest `chain_floor` a retained FULL records. Nodes
   are read by ranged GET from `map/<pack>` and checked as for a local volume (`map_node_*`).
   Every commit from `chain_floor` down to that lowest floor is inside GC's retained set: one
   that is missing is `commit_missing`, one that does not link to the commit above it is
   `chain_broken`, one that cannot be read is `io`; the walk ends there and the roots below are
   not walked (what only they name is then reported, not excused). An unreadable history below
   the window leaves `chain_floor` against `retain_last` unjudged (`io` and a "not covered" line).
   Commits below that are isolated leftovers (kept EPOCH commits, the newest CONFIG): not roots,
   not orphans, not checked.
5. Every entry of every root against **one LIST** of `segments/`: the segment is listed
   (`bucket_missing_object`), its size is at least `off + OVH + clen`
   (`bucket_size_mismatch`), and, for the tip, its authenticated footer holds an extent at `off`
   with that length and id prefix (`map_entry_unresolved`). A stale hint of an older root may be an
   extent compaction moved; the check does not read index entries, so it does not judge it.
6. Segment and pack footers by ranged GET (R3): `container_trailer`, `footer_auth`,
   `footer_corrupt`. A pack whose footer fails counts as absent.
7. The newest FULL's index runs (its `index_packs` is the whole manifest at the cut): present,
   trailer consistent with the size, BLAKE3 `run_hash` over everything before the trailer
   (`bucket_run`). The runs of every other retained FULL get a membership check only, in the same
   `index/` LIST (`bucket_missing_object`, "named by retained FULL N"); snapshot, reader and hold
   roots are not checked.
8. `gc/` evidence objects authenticate and decode (`bucket_evidence`, a warning).
9. Objects nothing names (`bucket_orphan`, a warning): listed segments, packs and runs that no
   retained root names or reaches and that neither the local condemned list (`--local-dir`) nor
   the decoded `gc/` evidence of the bucket condemns (a `condemn` line not followed by an
   `uncondemn` or `delete` line of a later pass).
   The message gives the class: the id's epoch below the chain's newest (a past owner's leftover),
   equal to the lease's (an upload in flight, or this owner's leftover), above the chain's
   (a newer owner's upload). An orphan is a report and a cost, never an error: remote GC condemns
   and deletes it, and what it deleted late (the zombie of M14) is simply absent. Incomplete
   multipart uploads are not objects and are not looked at.
10. `--deep`: every extent of the containers in use is opened over ranged GETs of adjacent
    extents (tag or AEAD, bounded decompression, recomputed chunk id: `extent_auth`, `extent_id`,
    `footer_entries`); with every extent selected the region is also hashed on the way
    (`seg_hash`). `--sample N%` (only with `--deep`) opens a deterministic share of the extents (chosen by their ids; the
    region is then not hashed). `--rate B/s` paces every bulk read.

### Attribution and the local copy

Applied only after the live-volume rule below has settled the findings (an ordinary race with the
owner's GC always has a `delete` line and stays the warning `bucket_live_race`). A loss that
stands (`bucket_missing_object`, or `map_node_missing` for a pack the LIST does not hold) becomes
`bucket_referenced_deleted` when a `gc/` evidence line says GC deleted the object, or the object
is condemned and not released, or (`--local-dir`) the local condemned list holds it. Its message
says `repairable: true` when `--local-dir` is given and the owner's local copy of the object
exists, `repairable: false` when it does not, `repairable: unknown` without `--local-dir`.

With `--local-dir`:

- A loss with a local copy, no evidence line, no list entry and no lost-list marker is an I-R1
  violation (a retained root names an object nothing accounts for): `bucket_missing_object`, whose
  message says so. When the list is lost (below), the message names `gc_list_lost` instead.
- `gc_list_lost` (warning): the condemned list does not decode, or is absent while
  `state/gc/tenure` stands, or `state/gc/lost` stands: the record of an earlier DELETE may be gone.
  The rule is the daemon's own (`LocalVolume::condemned_list_lost` in `lunix-store`, used by the
  store when it replaces the list and by fsck), not a second copy: a list the daemon drained is an
  empty file it keeps, which is not lost, even after a tenure.
- `bucket_size_differs_local` (error): a listed segment, map pack or index run a retained root
  names has another size in the bucket than the sealed local file (objects are write-once).

### Policy for harness cells

A cell accepts "no errors; allowed warning codes listed", not "exit 0". The allowed list is per
cell and opt-in; there is no global allowance. `bucket_orphan` (the leak of the deferred remote-GC
absence driver) may be listed by any cell that runs GC. `gc_list_lost` may be listed only by a
cell that injects list loss (a corrupted or removed condemned list, a standing marker).
`bucket_live_race` and `bucket_evidence` are never listed: a cell that deliberately runs fsck
against a live GC is a separate spec decision. Any error finding, or a warning outside the cell's
list, fails the cell. The exit codes themselves are unchanged (0 clean, 1 warnings only, 2 at
least one error).

### A live volume

While the owner's lease is live its GC (`retain_last` 2 by default) deletes old objects as the check
reads, and `import` can meet the same. A 404 for an object a retained root names (`commit_missing`,
`bucket_missing_object`, `map_node_missing`) is therefore held apart. If any exists and the lease is
live (authentic, fresh against the chain's epoch, not released, not past its deadline, clock
readable, chain verified), the pass is thrown away and run again from tip discovery, at most 16
times (`MAX_CLAIM_ROUNDS`); the retry stops early when the tip did not move since the round before,
because no GC deletes what an unchanged tip names. A retry opens extents (`--deep`) only for the
objects the round before held apart. What persists is the error: a loss named by the tip the pass
read at is real whoever holds the lease, a commit at or above `chain_floor` included. Every loss of
an earlier round that the last pass did not reproduce is judged, whether or not the last pass is
clean, and none vanishes: when the last pass is complete (a verified chain and a map walk that
reached every reference) and its tip still names the object, the pass read it and the 404 was
transient; when the lease is live, the tip advanced since the round and no longer names the object,
it is the warning `bucket_live_race`; in every other case (an incomplete last pass, a tip that did
not advance or went back, a dead lease) it stays the original error. The last round is not
re-checked at a final tip: on a volume whose tip keeps moving for all 16 rounds a 404 of the last
pass is an error that a further read might have cleared (a false exit 2, never a false clean); run
again. Only absence is excused: a footer that does not authenticate is an error whoever
holds the lease. A lease whose chain did not load is never live (its freshness is judged against
`max_epoch`); an unreadable system clock is the finding `io` and makes no lease live. `import`
follows the same rule: warn, retry at the new tip.

### Not covered

Index entries, `heat/`, `dicts/`, snapshots, readers and holds (their roots are not walked and
the objects only they name are not checked), incomplete multipart uploads, and, without `--deep`,
the extent bytes (the footers still verify).

## Finding codes

| code | severity | meaning |
|---|---|---|
| `volume_parse` | error | the volume descriptor does not parse |
| `volume_mac` | error | the descriptor MAC or checksum does not verify |
| `keyring_parse` | error | the keyring is missing or does not parse |
| `credential` | error | no credential was given, or it unwraps no slot (a damaged keyring looks the same) |
| `attach` | error | the attach check refused the volume (downgrade, mode mismatch, pinned fingerprint) |
| `keyring_rollback` | error | the keyring is older than the highest keyring_seq this host has seen |
| `busy` | error | the volume is locked by another process |
| `io` | error | an i/o error stopped a check |
| `volume_json` | error | volume.json is missing or invalid |
| `state_pins` | error | state/pins is rejected (a rejected file is never read as 'no floor') |
| `state_device` | warning | state/device does not parse or names another volume |
| `checkpoint` | warning | a checkpoint slot is damaged or describes a commit above the tip (a hint only) |
| `pin_object` | error | a snapshots/, readers/ or holds/ object does not authenticate |
| `condemned_invalid` | warning | state/gc/condemned does not decode (ignored; GC re-marks) |
| `no_floor` | note | no rollback floor is recorded: rollback of earlier history cannot be detected on this host |
| `no_commit` | error | state/commits holds no commit |
| `tip_auth` | error | the tip does not authenticate (repair: --repair --truncate-tip) |
| `tip_not_full` | error | the tip is not a FULL commit |
| `commit_missing` | error | a commit at or above chain_floor, or inside GC's retained set below it, is missing |
| `commit_auth` | error | a retained commit does not authenticate or decode |
| `chain_broken` | error | commit_seq, parent_hash or epoch of a link is wrong, or genesis does not name the volume |
| `commit_below_floor` | warning | a commit file below chain_floor does not authenticate (legal only while condemned; inside GC's retained set it is `commit_auth`, an error) |
| `chain_floor` | warning | chain_floor is above the older of the last retain_last FULL commits (retain_last was raised, or another writer) |
| `chain_floor_low` | error | chain_floor is below the older of the last retain_last FULL commits (the writer never writes one) |
| `chain_floor_above_tip` | error | chain_floor is above the tip |
| `created_at` | warning | created_at decreases along the chain (a clock step; never a mount error, D17) |
| `size` | error | the tip's size is not a multiple of the chunk size |
| `rollback` | error | the tip is below the rollback floor in state/pins |
| `fork` | error | the chain has another commit than the one the rollback floor recorded |
| `floor_window` | note | commits between the rollback floor and GC's retained set are kept as chain links only (ADR-31): authenticated and linked, what they name is not checked |
| `fork_unverifiable` | error | a link between the tip and the rollback floor is missing or does not authenticate |
| `map_node_missing` | error | a map node's pack is missing (a store-role volume) or failed its own checks (any role) |
| `map_node_loc` | error | a map child's location is not an extent of its pack |
| `map_node_auth` | error | a map node extent does not authenticate |
| `map_node_corrupt` | error | a map node extent is structurally invalid |
| `map_node_codec` | error | a map node is not codec 0 (R2) |
| `map_node_id` | error | a map node extent carries another id than the hash its parent names (R2) |
| `map_node_hash` | error | a map node's recomputed hash differs from child_hash (R2) |
| `map_node_shape` | error | a map node's level, fanout or children do not fit its position |
| `map_root` | error | the map root does not fit the commit's size or its empty-root hash |
| `map_entry_range` | error | a map entry lies past the end of the volume |
| `map_entry_unresolved` | error | a map entry resolves to no extent, by hint or through the index |
| `index_invariant` | error | a map entry with a stale hint does not resolve once the index is rebuilt from the footers |
| `container_trailer` | error | a segment or pack trailer is damaged or names another object |
| `footer_auth` | error | a footer does not authenticate (R3); the container counts as absent |
| `footer_corrupt` | error | a footer does not decode or contradicts its trailer |
| `seg_hash` | error | the extent region does not match the footer's seg_hash (R3) |
| `footer_entries` | error | the extents found in the region differ from the footer entries (offset, length, codec or id) |
| `extent_auth` | error | an extent's tag or AEAD does not verify, or its id is not the recomputed id (--deep) |
| `extent_id` | error | an extent's header id differs from its footer entry (--deep) |
| `orphan` | warning | a sealed segment or pack that no retained root references and nothing condemns (volume closed cleanly) |
| `crash_leftover` | warning | a sealed segment or pack that no retained root references (the volume was not closed cleanly) |
| `leftover` | warning | a temporary or unsealed file (repair: --repair) |
| `index_run` | error | an index run or the manifest is damaged (repair: --rebuild-index) |
| `index_missing` | warning | chunks of segments the retained chain names have no index entry (mount's catch-up restores them) |
| `index_lost` | error | chunks of segments in use that the retained chain does not name have no index entry: mount's catch-up does not restore them, only --rebuild-index does |
| `index_stale` | warning | index entries name an extent that is not at that location |
| `index_extra` | warning | index entries for chunks no segment holds |
| `index_file` | warning | an unnamed or unreadable file in index/ |
| `journal_uuid` | error | a journal file belongs to another volume |
| `journal_residue` | note | journal damage above the floor with valid records after it in its lane: it holds no durable record unless a number at or below the flushed watermark is missing, which journal_loss reports (ADR-4, E1 sign-off 2026-11-16); recovery wipes from the first gap |
| `journal_damage_below_floor` | note | journal damage at or below the floor: covered by the commit, costs nothing (a commit does not sync the journal, so a crash can tear such records; E1) |
| `journal_tail` | note | a torn last record of a lane: crash residue, legal |
| `journal_loss` | error | the merged write_seq order (records and marks) misses a number at or below the flushed watermark, or holds one twice: durable records are lost, `on_journal_damage = refuse` refuses |
| `ignored_after_gap` | note | the merged write_seq order (records and marks) misses a number above the flushed watermark: crash residue, recovery ignores and wipes the valid records beyond it |
| `journal_file` | warning | a file in journal/ has an unusable name or header |
| `plain_notice` | note | a plain volume detects corruption only: no check can find a writer who recomputed the checksums |
| `missing_local` | warning | a cache-role volume's retained map names a segment that is not on disk and has neither a footer sidecar nor an inventory entry (the bucket may still hold it; run fsck --bucket) |
| `condemned_referenced` | warning | cache role: a retained root names or references a condemned and listed segment whose container, sidecar and inventory record are gone: referenced data may be missing from the bucket (fsck is offline: run fsck --bucket) |
| `map_pack_remote` | warning | a cache-role volume's retained map names a map pack that is not on disk (a cache volume faults map packs in from the bucket); the subtree below it was not walked (run fsck --bucket) |
| `epoch_below_pin` | error | the chain's newest epoch is below pins.max_epoch: an older chain than this host has already attached |
| `bucket_missing_object` | error | a segment, map pack or index run a retained root names is not in the bucket (bucket_live_race, a warning, only when the owner's GC explains it: see a live volume) |
| `bucket_size_mismatch` | error | a bucket object is shorter than the extent (offset + overhead + length) a retained root names in it |
| `bucket_referenced_deleted` | error | a retained root names a segment, map pack or index run that is not in the bucket although the bucket's gc/ evidence says GC deleted it, or it is condemned and not released, or (--local-dir) the local condemned list holds it; the message says whether the owner's local copy exists (repairable) or not |
| `gc_list_lost` | warning | --local-dir: the local condemned list does not decode, or is absent on a volume that had a backend tenure, or state/gc/lost stands: the record of an earlier DELETE may be gone (the daemon's clearing pass repairs the bucket from local copies) |
| `bucket_size_differs_local` | error | --local-dir: a sealed segment, map pack or index run a retained root names has another size in the bucket than the local file (objects are write-once: one of the two is damaged) |
| `bucket_orphan` | warning | a segment, map pack or index run in the bucket that no retained root names and GC has not condemned (classified by the epoch of its id; a report and a cost, never an error) |
| `lease_stale` | error | the lease object authenticates but its epoch is below the chain's newest epoch (a replayed older lease) |
| `lease_auth` | error | the lease object does not authenticate or decode |
| `lease_absent` | note | the bucket holds no lease object (no host has attached the volume, or it was removed) |
| `bucket_live_race` | warning | an object a retained root names is missing while the owner's lease is live and a re-read at the new tip did not clear it: the tip advanced and no longer names the object, so the owner's GC (retain_last) raced this check; run again |
| `bucket_evidence` | warning | a gc/ evidence object does not authenticate or does not decode |
| `bucket_junk` | note | keys under segments/, map/, index/ or gc/ that are not object names of this format (counted, never read; commits/ is not listed) |
| `bucket_unsupported` | error | the window holds a TRANSFER or DELTA commit, or the volume uses a feature this version cannot read |
| `bucket_run` | error | an index run the newest FULL names does not decode or does not hash to its trailer |
| `repair_refused` | error | a requested repair was refused; nothing was changed by it |
| `gc_pending` | note | GC work is pending: a listed object still exists in state/gc, or (cache role) index entries name condemned segments whose cache records are gone |
| `gc_liveness` | error | per-segment live bytes recounted by fsck differ from lunix-gc's mark (both over the segments on the disk) |
| `gc_dry_run` | note | what a GC pass would condemn, delete and compact now (finish it with --repair --gc) |
| `gc_unchecked` | warning | GC's mark, the liveness recount or the dry run failed: the GC checks did not run (--repair --gc refuses) |
| `gc_repaired` | note | --repair --gc finished GC's work offline (passes and bytes freed) |

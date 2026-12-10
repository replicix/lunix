//! The import policy (M13, run C): the attach matrix through `import`, the
//! downgrade and rollback refusals, the local keyring rules (Fable S7), the
//! chain policy, and the authority and CONFIG search (Fable S8). Every test
//! runs over the three crypto modes and two chunk sizes where it parses or
//! seals a commit. The bucket is the in-process fault store.

mod chain_common;
#[path = "import_common/policy.rs"]
mod policy;

use std::collections::BTreeSet;

use lunix_crypto::keyring::{self, KeyFile, NewSlot, Unlock, UnlockOptions};
use lunix_crypto::AttachError;
use lunix_format::commit::CommitKind;
use lunix_format::keyring::{Keyring, RootKind};
use lunix_format::local::Pin;
use lunix_format::{CommitSeq, CryptoMode, IdLen, Profile};
use lunix_s3fault::{Calls, Fault, OpKind};
use lunix_sync::chain::ChainError;
use lunix_sync::import::{
    admit, Admitted, ImportCredential, ImportError, ImportPorts, ImportRequest, LocalKeyringFault,
    NoImportPoints,
};

use policy::{assert_budget, config, seen, NoRegistry, World, CHUNKS, MODES};

const MATRIX: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../docs/reference/attach-matrix.md"
);

fn run(w: &World, req: &ImportRequest<'_>) -> Result<Admitted, ImportError> {
    admit(
        req,
        &ImportPorts {
            backend: &w.root,
            points: &NoImportPoints,
            registrar: &NoRegistry,
            store: lunix_store::StoreOptions::default(),
        },
    )
}

fn refused(w: &World, req: &ImportRequest<'_>) -> ImportError {
    match run(w, req) {
        Ok(_) => panic!("{}: the import was admitted", w.label()),
        Err(e) => e,
    }
}

fn admitted(w: &World, req: &ImportRequest<'_>) -> Admitted {
    run(w, req).unwrap_or_else(|e| panic!("{}: refused: {e}", w.label()))
}

fn worlds() -> Vec<World> {
    MODES
        .iter()
        .flat_map(|m| CHUNKS.iter().map(|c| World::new(*m, *c)))
        .collect()
}

fn keyed_worlds() -> Vec<World> {
    worlds().into_iter().filter(World::keyed).collect()
}

/// The keyring of `w` with one more slot: sequence 2.
fn newer_keyring(w: &World) -> Vec<u8> {
    let bytes = w.keyring.as_deref().expect("keyed");
    let kr = Keyring::decode(bytes).expect("decode");
    let u = keyring::unlock(
        bytes,
        Profile::Default,
        &w.family(),
        &Unlock::KeyFile(&w.key_file),
        0,
        &UnlockOptions::default(),
    )
    .expect("unlock");
    let extra = KeyFile::generate().expect("key file");
    let (kr2, _) =
        keyring::add_slot(&kr, Profile::Default, &u.root, &NewSlot::KeyFile(&extra)).expect("add");
    keyring::encode(&kr2).expect("encode")
}

/// A decodable keyring of the same family and sequence 1 that is not `w`'s.
fn other_keyring(w: &World) -> Vec<u8> {
    let kind = if w.mode == CryptoMode::Encrypted {
        RootKind::Kmk
    } else {
        RootKind::Ik
    };
    let kf = KeyFile::generate().expect("key file");
    keyring::create(Profile::Default, w.family(), kind, &NewSlot::KeyFile(&kf))
        .expect("keyring")
        .bytes
}

// ---------------------------------------------------------------------------
// The attach matrix (docs/reference/attach-matrix.md, Tables A to D)
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
enum Cred {
    Key,
    Integrity,
    None,
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
enum Fp {
    Right,
    Wrong,
    Absent,
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
enum PinSpec {
    Right,
    Wrong,
    Absent,
    Records(CryptoMode),
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
struct Case {
    desc: CryptoMode,
    cred: Cred,
    mac_valid: bool,
    fp: Fp,
    pin: PinSpec,
}

struct Expected {
    row: u32,
    case: Case,
    result: String,
}

fn clean(cell: &str) -> String {
    cell.replace('`', "").trim().to_owned()
}

fn parse_desc(s: &str) -> CryptoMode {
    let s = clean(s);
    if s.starts_with("unencrypted") || s == "plain" {
        CryptoMode::Plain
    } else if s == "integrity" {
        CryptoMode::Integrity
    } else if s == "encrypted" {
        CryptoMode::Encrypted
    } else {
        panic!("unknown descriptor {s:?}")
    }
}

fn parse_cred(s: &str) -> Cred {
    match clean(s).as_str() {
        "key" => Cred::Key,
        "integrity" => Cred::Integrity,
        "none" => Cred::None,
        other => panic!("unknown credential {other:?}"),
    }
}

fn parse_fps(s: &str) -> Vec<Fp> {
    let s = clean(s);
    match s.as_str() {
        "right" => vec![Fp::Right],
        "wrong" => vec![Fp::Wrong],
        "absent" => vec![Fp::Absent],
        _ if s.starts_with("any") => vec![Fp::Right, Fp::Wrong, Fp::Absent],
        other => panic!("unknown fingerprint {other:?}"),
    }
}

fn parse_pins(s: &str) -> Vec<PinSpec> {
    let s = clean(s);
    match s.as_str() {
        "right" => vec![PinSpec::Right],
        "wrong" => vec![PinSpec::Wrong],
        "absent" => vec![PinSpec::Absent],
        "records encrypted" => vec![PinSpec::Records(CryptoMode::Encrypted)],
        "records integrity" => vec![PinSpec::Records(CryptoMode::Integrity)],
        "records plain" => vec![PinSpec::Records(CryptoMode::Plain)],
        _ if s.starts_with("any") => vec![PinSpec::Right, PinSpec::Wrong, PinSpec::Absent],
        other => panic!("unknown pin {other:?}"),
    }
}

fn parse_macs(s: &str) -> Vec<bool> {
    match clean(s).as_str() {
        "valid" => vec![true],
        "invalid" => vec![false],
        other => panic!("unknown MAC {other:?}"),
    }
}

/// The rows of Tables A to D, merged rows expanded. The expected results are
/// loaded from the file, never derived here.
fn load_matrix() -> (usize, Vec<Expected>) {
    let text = std::fs::read_to_string(MATRIX).expect("attach-matrix.md");
    let mut rows = 0;
    let mut out = Vec::new();
    for line in text.lines() {
        // Table E is the rollback-anchor stage of the chain step; import does
        // not reach it (D15).
        if line.starts_with("## Table E") {
            break;
        }
        let Some(rest) = line.strip_prefix("| ") else {
            continue;
        };
        let cells: Vec<&str> = rest.trim_end().trim_end_matches('|').split('|').collect();
        let Ok(row) = cells[0].trim().parse::<u32>() else {
            continue;
        };
        rows += 1;
        match cells.len() {
            8 => {
                let desc = parse_desc(cells[1]);
                let cred = parse_cred(cells[2]);
                for mac_valid in parse_macs(cells[3]) {
                    for fp in parse_fps(cells[4]) {
                        for pin in parse_pins(cells[5]) {
                            out.push(Expected {
                                row,
                                case: Case {
                                    desc,
                                    cred,
                                    mac_valid,
                                    fp,
                                    pin,
                                },
                                result: clean(cells[6]),
                            });
                        }
                    }
                }
            }
            7 => {
                assert!(clean(cells[3]).starts_with("any (18)"), "row {row}");
                let desc = parse_desc(cells[1]);
                let cred = parse_cred(cells[2]);
                for mac_valid in [true, false] {
                    for fp in [Fp::Right, Fp::Wrong, Fp::Absent] {
                        for pin in [PinSpec::Right, PinSpec::Wrong, PinSpec::Absent] {
                            out.push(Expected {
                                row,
                                case: Case {
                                    desc,
                                    cred,
                                    mac_valid,
                                    fp,
                                    pin,
                                },
                                result: clean(cells[4]),
                            });
                        }
                    }
                }
            }
            n => panic!("row {row}: {n} cells"),
        }
    }
    (rows, out)
}

fn flipped(fp: [u8; 16]) -> [u8; 16] {
    let mut f = fp;
    f[3] ^= 0x40;
    f
}

/// The request of one matrix combination.
fn matrix_request<'a>(w: &'a World, case: Case) -> ImportRequest<'a> {
    let right = w.desc.kmk_fingerprint;
    let keyed = case.desc != CryptoMode::Plain;
    let mut req = w.request();
    req.fingerprint = match case.fp {
        Fp::Absent => None,
        // A plain volume has no fingerprint: right and wrong both mean that
        // one was supplied.
        Fp::Right => Some(right),
        Fp::Wrong => Some(if keyed { flipped(right) } else { [1; 16] }),
    };
    req.pin = match case.pin {
        PinSpec::Absent => None,
        PinSpec::Right => Some(Pin {
            mode: case.desc,
            fingerprint: right,
        }),
        PinSpec::Wrong => Some(if keyed {
            Pin {
                mode: case.desc,
                fingerprint: flipped(right),
            }
        } else {
            Pin {
                mode: CryptoMode::Integrity,
                fingerprint: [7; 16],
            }
        }),
        PinSpec::Records(mode) => Some(Pin {
            mode,
            fingerprint: if mode == CryptoMode::Plain {
                [0; 16]
            } else {
                right
            },
        }),
    };
    let unlock = Unlock::KeyFile(&w.key_file);
    req.credential = match case.cred {
        Cred::Key => Some(ImportCredential::Key(unlock)),
        Cred::Integrity => Some(ImportCredential::Integrity(unlock)),
        Cred::None => None,
    };
    req
}

fn result_name(r: &Result<Admitted, ImportError>) -> String {
    match r {
        Ok(a) if a.record_pin().is_some() => "Ok+pin".into(),
        Ok(_) => "Ok".into(),
        Err(ImportError::Attach(AttachError::Downgrade)) => "Downgrade".into(),
        Err(ImportError::Attach(AttachError::NeedCredential)) => "NeedCredential".into(),
        Err(ImportError::Attach(AttachError::ModeMismatch)) => "ModeMismatch".into(),
        Err(ImportError::Attach(AttachError::BadMac)) => "BadMac".into(),
        Err(ImportError::Attach(AttachError::WrongKmk)) => "WrongKmk".into(),
        Err(other) => format!("{other:?}"),
    }
}

#[test]
fn import_attach_matrix_rows() {
    let (rows, cases) = load_matrix();
    assert_eq!(rows, 119, "rows of tables A, B, C and D");
    assert_eq!(cases.len(), 186, "combinations the 119 rows cover");
    let ids: BTreeSet<u32> = cases.iter().map(|c| c.row).collect();
    assert_eq!(ids.len(), 119, "every row is run");

    // One bucket per descriptor mode, chunk size and MAC state; each holds a
    // complete chain with a CONFIG, so `Ok` means the whole policy passed.
    let mut pool = Vec::new();
    for mode in MODES {
        for chunk in CHUNKS {
            for valid in [true, false] {
                let w = if valid {
                    World::new(mode, chunk)
                } else {
                    World::tampered(mode, chunk)
                };
                w.seed_standard();
                pool.push((mode, chunk, valid, w));
            }
        }
    }
    let mut failures = Vec::new();
    let mut runs = 0;
    for e in &cases {
        for (mode, chunk, valid, w) in &pool {
            if *mode != e.case.desc || *valid != e.case.mac_valid {
                continue;
            }
            let before = w.ops_len();
            let req = matrix_request(w, e.case);
            let got = run(w, &req);
            runs += 1;
            let name = result_name(&got);
            if name != e.result {
                failures.push(format!(
                    "row {} ({mode:?}/{chunk}): {:?} expected {}, got {name}",
                    e.row, e.case, e.result
                ));
            }
            if let Ok(ok) = &got {
                if let Some(p) = ok.record_pin() {
                    assert_eq!(p.mode, e.case.desc, "row {}", e.row);
                    assert_eq!(p.fingerprint, w.desc.kmk_fingerprint, "row {}", e.row);
                }
                assert_budget(&w.ops_since(before), &format!("row {}", e.row));
            } else {
                // A refusal reads the descriptor (and the keyring) and nothing
                // else: no chain request leaves.
                let s = seen(&w.ops_since(before));
                assert_eq!(s.mutations, 0, "row {}", e.row);
                assert_eq!(s.commit_lists, 0, "row {}: a refusal listed commits", e.row);
            }
        }
    }
    assert_eq!(
        runs,
        cases.len() * CHUNKS.len(),
        "every combination, both chunk sizes"
    );
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

// ---------------------------------------------------------------------------
// Downgrade, MAC, keyring rollback
// ---------------------------------------------------------------------------

#[test]
fn import_downgrade_refused() {
    for w in worlds() {
        w.seed_standard();
        let before = w.ops_len();
        match w.mode {
            CryptoMode::Plain => {
                // A credential for a plain volume, then a fingerprint.
                let kf = KeyFile::generate().expect("key file");
                let mut req = w.request();
                req.credential = Some(ImportCredential::Key(Unlock::KeyFile(&kf)));
                assert!(
                    matches!(
                        refused(&w, &req),
                        ImportError::Attach(AttachError::Downgrade)
                    ),
                    "{}: key for plain",
                    w.label()
                );
                let mut req = w.request();
                req.credential = Some(ImportCredential::Integrity(Unlock::KeyFile(&kf)));
                assert!(matches!(
                    refused(&w, &req),
                    ImportError::Attach(AttachError::Downgrade)
                ));
                let mut req = w.request();
                req.fingerprint = Some([1; 16]);
                assert!(matches!(
                    refused(&w, &req),
                    ImportError::Attach(AttachError::Downgrade)
                ));
                // A pin that recorded a keyed mode.
                let mut req = w.request();
                req.pin = Some(Pin {
                    mode: CryptoMode::Encrypted,
                    fingerprint: [7; 16],
                });
                assert!(matches!(
                    refused(&w, &req),
                    ImportError::Attach(AttachError::Downgrade)
                ));
            }
            CryptoMode::Integrity => {
                // A key credential for an integrity volume; a pin of a higher mode.
                let mut req = w.request();
                req.credential = Some(ImportCredential::Key(Unlock::KeyFile(&w.key_file)));
                assert!(matches!(
                    refused(&w, &req),
                    ImportError::Attach(AttachError::Downgrade)
                ));
                let mut req = w.request();
                req.pin = Some(Pin {
                    mode: CryptoMode::Encrypted,
                    fingerprint: w.desc.kmk_fingerprint,
                });
                assert!(matches!(
                    refused(&w, &req),
                    ImportError::Attach(AttachError::Downgrade)
                ));
            }
            CryptoMode::Encrypted => {
                // No credential is not a downgrade but it is refused; an
                // integrity credential is another mode.
                let mut req = w.request();
                req.credential = None;
                assert!(matches!(
                    refused(&w, &req),
                    ImportError::Attach(AttachError::NeedCredential)
                ));
                let mut req = w.request();
                req.credential = Some(ImportCredential::Integrity(Unlock::KeyFile(&w.key_file)));
                assert!(matches!(
                    refused(&w, &req),
                    ImportError::Attach(AttachError::ModeMismatch)
                ));
            }
        }
        let s = seen(&w.ops_since(before));
        assert_eq!(s.mutations, 0, "{}", w.label());
        assert_eq!(s.commit_lists, 0, "{}: a refusal read the chain", w.label());
        assert_eq!(w.dir_entries(), 0, "{}: a refusal wrote locally", w.label());
    }
}

#[test]
fn import_tampered_descriptor_mac() {
    for mode in MODES {
        for chunk in CHUNKS {
            // The stored MAC (or checksum) is wrong.
            let w = World::tampered(mode, chunk);
            w.seed_standard();
            let before = w.ops_len();
            assert!(
                matches!(
                    refused(&w, &w.request()),
                    ImportError::Attach(AttachError::BadMac)
                ),
                "{}: flipped MAC",
                w.label()
            );
            assert_eq!(seen(&w.ops_since(before)).commit_lists, 0);

            // A byte of a MAC-covered field (created_at) is flipped and the
            // structure still decodes.
            let w = World::new(mode, chunk);
            let mut bad = w.volume_bytes.clone();
            bad[85] ^= 0x01;
            w.put_object(&lunix_format::paths::volume(), &bad);
            assert!(
                matches!(
                    refused(&w, &w.request()),
                    ImportError::Attach(AttachError::BadMac)
                ),
                "{}: flipped created_at",
                w.label()
            );
            assert_eq!(w.dir_entries(), 0);
        }
    }
}

#[test]
fn import_keyring_rollback_refused() {
    for w in keyed_worlds() {
        w.seed_standard();
        // The bucket replays an older keyring than the host has seen.
        let newer = newer_keyring(&w);
        w.put_local_keyring(&newer);
        let local_before = std::fs::read(w.local_keyring_path()).expect("local keyring");
        assert!(
            matches!(
                refused(&w, &w.request()),
                ImportError::Attach(AttachError::KeyringRollback)
            ),
            "{}: local keyring newer than the bucket's",
            w.label()
        );
        assert_eq!(
            std::fs::read(w.local_keyring_path()).expect("local keyring"),
            local_before,
            "{}: the local keyring was touched",
            w.label()
        );
        std::fs::remove_file(w.local_keyring_path()).expect("remove");

        // The same through the request: a sequence seen elsewhere.
        w.put_keyring(&newer);
        let mut req = w.request();
        req.keyring_seq_seen = 3;
        assert!(
            matches!(
                refused(&w, &req),
                ImportError::Attach(AttachError::KeyringRollback)
            ),
            "{}: seen 3, bucket 2",
            w.label()
        );
        req.keyring_seq_seen = 2;
        let ok = admitted(&w, &req);
        assert_eq!(ok.keyring_seq(), Some(2));
    }
}

// ---------------------------------------------------------------------------
// Local keyring (S7)
// ---------------------------------------------------------------------------

#[test]
fn import_local_keyring_rejected_refused() {
    for w in worlds() {
        w.seed_standard();
        if !w.keyed() {
            // A plain volume has no keyring and takes no family directory: a
            // stray file there is not consulted.
            w.put_local_keyring(b"garbage");
            admitted(&w, &w.request());
            continue;
        }
        let good = w.keyring.clone().expect("keyring");
        let mut flipped_magic = good.clone();
        flipped_magic[0] ^= 0xff;
        let cases: [(&str, Vec<u8>); 4] = [
            ("garbage", b"not a keyring".to_vec()),
            ("empty", Vec::new()),
            ("truncated", good[..good.len() - 1].to_vec()),
            ("bad magic", flipped_magic),
        ];
        for (what, bytes) in cases {
            w.put_local_keyring(&bytes);
            let before = w.ops_len();
            let e = refused(&w, &w.request());
            assert!(
                matches!(
                    e,
                    ImportError::LocalKeyringRejected(LocalKeyringFault::Decode(_))
                ),
                "{}: {what}: {e:?}",
                w.label()
            );
            // Never "absent": nothing is overwritten, nothing is read past it.
            assert_eq!(
                std::fs::read(w.local_keyring_path()).expect("local keyring"),
                bytes,
                "{}: {what}: the file was replaced",
                w.label()
            );
            assert_eq!(seen(&w.ops_since(before)).commit_lists, 0, "{what}");
        }
        // A keyring of another family under this family's path.
        let mut other = w.desc.clone();
        other.family_id = lunix_format::FamilyId([0x99; 16]);
        let kf = KeyFile::generate().expect("key file");
        let kind = if w.mode == CryptoMode::Encrypted {
            RootKind::Kmk
        } else {
            RootKind::Ik
        };
        let foreign = keyring::create(
            Profile::Default,
            other.family_id,
            kind,
            &NewSlot::KeyFile(&kf),
        )
        .expect("keyring")
        .bytes;
        w.put_local_keyring(&foreign);
        assert!(
            matches!(
                refused(&w, &w.request()),
                ImportError::LocalKeyringRejected(LocalKeyringFault::WrongFamily)
            ),
            "{}: another family's keyring",
            w.label()
        );
        // A path that exists and cannot be read as a file is an error too.
        std::fs::remove_file(w.local_keyring_path()).expect("remove");
        std::fs::create_dir(w.local_keyring_path()).expect("dir in its place");
        assert!(
            matches!(refused(&w, &w.request()), ImportError::Io { .. }),
            "{}: an unreadable keyring path",
            w.label()
        );
        std::fs::remove_dir(w.local_keyring_path()).expect("remove dir");
        // Absent is the one case that passes.
        admitted(&w, &w.request());
    }
}

#[test]
fn import_equal_seq_unequal_keyring_forks() {
    for w in keyed_worlds() {
        w.seed_standard();
        // Same sequence (1), other bytes: two keyrings of one family that fork.
        let other = other_keyring(&w);
        assert_ne!(Some(other.as_slice()), w.keyring.as_deref());
        assert_eq!(Keyring::decode(&other).expect("decode").keyring_seq, 1);
        w.put_local_keyring(&other);
        assert!(
            matches!(refused(&w, &w.request()), ImportError::KeyringFork),
            "{}: equal sequence, unequal bytes",
            w.label()
        );
        // The same bytes are the same keyring.
        w.put_local_keyring(w.keyring.as_deref().expect("keyring"));
        let ok = admitted(&w, &w.request());
        assert_eq!(ok.keyring_seq(), Some(1));
        // A local keyring below the bucket's is replaced later, not a fork.
        w.put_keyring(&newer_keyring(&w));
        let ok = admitted(&w, &w.request());
        assert_eq!(ok.keyring_seq(), Some(2));
    }
}

#[test]
fn import_lean_keyed_refused() {
    for mode in MODES {
        for chunk in CHUNKS {
            let w = World::with_id_len(mode, chunk, IdLen::Zero);
            w.seed_standard();
            let before = w.ops_len();
            if mode == CryptoMode::Plain {
                // Plain is exempt: nothing authenticates the map's ids there anyway.
                admitted(&w, &w.request());
                continue;
            }
            let e = refused(&w, &w.request());
            let want = if mode == CryptoMode::Encrypted {
                "encrypted"
            } else {
                "integrity"
            };
            assert!(
                matches!(&e, ImportError::LeanKeyed { mode } if *mode == want),
                "{}: {e:?}",
                w.label()
            );
            assert_eq!(seen(&w.ops_since(before)).commit_lists, 0, "{}", w.label());
        }
    }
}

#[test]
fn import_at_commit_unsupported() {
    for w in worlds() {
        w.seed_standard();
        let before = w.ops_len();
        let mut req = w.request();
        req.at_commit = Some(CommitSeq(1));
        assert!(
            matches!(refused(&w, &req), ImportError::Unsupported { .. }),
            "{}",
            w.label()
        );
        assert_eq!(
            w.ops_since(before).len(),
            0,
            "{}: a request left",
            w.label()
        );
        assert_eq!(w.dir_entries(), 0);
    }
}

// ---------------------------------------------------------------------------
// The chain: TRANSFER, DELTA
// ---------------------------------------------------------------------------

#[test]
fn import_transfer_tip_refused() {
    for w in worlds() {
        // A TRANSFER at the tip.
        let mut b = w.builder();
        b.epoch(1);
        config(&mut b, 1, false, Some(&w.url));
        b.transfer(1, "other");
        w.put_commits(&b, 0..=3);
        let e = refused(&w, &w.request());
        assert!(
            matches!(&e, ImportError::Chain(ChainError::AuthorityMoved { seq, .. }) if *seq == CommitSeq(3)),
            "{}: {e:?}",
            w.label()
        );
        assert_eq!(w.dir_entries(), 0);

        // And one inside the window, under newer commits.
        let w = World::new(w.mode, w.chunk);
        let mut b = w.builder();
        b.epoch(1);
        config(&mut b, 1, false, Some(&w.url));
        b.transfer(1, "other");
        b.epoch(2);
        w.put_commits(&b, 0..=4);
        let e = refused(&w, &w.request());
        assert!(
            matches!(&e, ImportError::Chain(ChainError::AuthorityMoved { .. })),
            "{}: {e:?}",
            w.label()
        );
    }
}

#[test]
fn import_delta_in_window_unsupported() {
    for w in worlds() {
        let mut b = w.builder();
        b.epoch(1);
        config(&mut b, 1, false, Some(&w.url));
        b.delta(1);
        b.epoch(1);
        w.put_commits(&b, 0..=4);
        let e = refused(&w, &w.request());
        assert!(
            matches!(
                &e,
                ImportError::Chain(ChainError::Unsupported { seq, kind })
                    if *seq == CommitSeq(3) && *kind == CommitKind::Delta
            ),
            "{}: {e:?}",
            w.label()
        );
        assert_eq!(w.dir_entries(), 0);
    }
}

// ---------------------------------------------------------------------------
// CONFIG and authority
// ---------------------------------------------------------------------------

/// The bucket of a CONFIG that lies below `chain_floor`: commit 0 (the
/// genesis) is gone, as GC leaves it, the CONFIG is commit 1, and the window
/// is `[2 .. 4]`.
fn below_floor_bucket<'a>(
    w: &'a World,
    authority: Option<&str>,
    detached: bool,
) -> chain_common::Builder<'a> {
    let mut b = w.builder();
    config(&mut b, 0, detached, authority);
    b.epoch(1);
    b.full(1, 2);
    b.epoch(1);
    w.put_commits(&b, 1..=4);
    b
}

#[test]
fn import_no_config_refused() {
    for w in worlds() {
        // An unfinished initial sync: genesis and an EPOCH, no CONFIG. A lease
        // is in the bucket and is never read: refusal is decided on the chain.
        let mut b = w.builder();
        b.epoch(1);
        w.put_commits(&b, 0..=1);
        w.put_object(
            &lunix_format::paths::lease(),
            b"a lease with no EPOCH of its own",
        );
        let before = w.ops_len();
        assert!(
            matches!(refused(&w, &w.request()), ImportError::NoConfig),
            "{}",
            w.label()
        );
        let s = seen(&w.ops_since(before));
        assert_eq!(s.lease, 0, "{}: the lease was read", w.label());
        assert_eq!(s.mutations, 0);
        assert_eq!(w.dir_entries(), 0);

        // The same bucket with a CONFIG and the same lease imports.
        config(&mut b, 1, false, Some(&w.url));
        w.put_commit(&b, 2);
        let before = w.ops_len();
        let ok = admitted(&w, &w.request());
        assert_eq!(ok.config_seq(), (CommitSeq(2), false));
        assert_budget(&w.ops_since(before), &w.label());

        // A window with no CONFIG over a floor above commits that are no
        // CONFIG either: the listing finds nothing, and that is `NoConfig`.
        let w = World::new(w.mode, w.chunk);
        let mut b = w.builder();
        b.epoch(1);
        b.epoch(1);
        b.full(1, 2);
        b.epoch(1);
        w.put_commits(&b, 1..=4);
        assert!(
            matches!(refused(&w, &w.request()), ImportError::NoConfig),
            "{}: no CONFIG below the floor",
            w.label()
        );

        // A CONFIG below the floor is found and named.
        let w = World::new(w.mode, w.chunk);
        below_floor_bucket(&w, Some(&w.url), false);
        let ok = admitted(&w, &w.request());
        assert_eq!(ok.config_seq(), (CommitSeq(1), true), "{}", w.label());
        assert_eq!(ok.verified().chain_floor, CommitSeq(2));
    }
}

#[test]
fn import_detached_local_needs_force() {
    for w in worlds() {
        // Detached, its authority still named.
        let mut b = w.builder();
        b.epoch(1);
        config(&mut b, 1, true, Some(&w.url));
        w.put_commits(&b, 0..=2);
        let mut req = w.request();
        assert!(
            matches!(refused(&w, &req), ImportError::Detached),
            "{}",
            w.label()
        );
        assert_eq!(w.dir_entries(), 0);
        req.force = true;
        admitted(&w, &req);

        // Detached with no backend at all.
        let w = World::new(w.mode, w.chunk);
        let mut b = w.builder();
        b.epoch(1);
        config(&mut b, 1, true, None);
        w.put_commits(&b, 0..=2);
        let mut req = w.request();
        assert!(
            matches!(refused(&w, &req), ImportError::Detached),
            "{}: no backends",
            w.label()
        );
        req.force = true;
        admitted(&w, &req);

        // Force does not excuse another bucket.
        let w = World::new(w.mode, w.chunk);
        let mut b = w.builder();
        b.epoch(1);
        config(&mut b, 1, true, Some("s3://elsewhere/x"));
        w.put_commits(&b, 0..=2);
        let mut req = w.request();
        req.force = true;
        assert!(matches!(
            refused(&w, &req),
            ImportError::AuthorityUrlMismatch { .. }
        ));
    }
}

#[test]
fn import_authority_url_mismatch() {
    for w in worlds() {
        let mut b = w.builder();
        b.epoch(1);
        config(&mut b, 1, false, Some("s3://other-bucket/vols"));
        w.put_commits(&b, 0..=2);
        let e = refused(&w, &w.request());
        let ImportError::AuthorityUrlMismatch { authority, import } = &e else {
            panic!("{}: {e:?}", w.label())
        };
        assert_eq!(authority, "s3://other-bucket/vols");
        assert_eq!(import, &w.url, "both URLs are named");
        assert_eq!(w.dir_entries(), 0);

        // The comparison is on the normal form: a trailing slash is the same URL.
        let w = World::new(w.mode, w.chunk);
        let mut b = w.builder();
        b.epoch(1);
        config(&mut b, 1, false, Some(&format!("{}/", w.url)));
        w.put_commits(&b, 0..=2);
        admitted(&w, &w.request());
        let mut req = w.request();
        let slashed = format!("{}/", w.url);
        req.backend_url = &slashed;
        admitted(&w, &req);

        // A CONFIG below the floor is read only after it authenticates: the
        // newest one is forged, and the older authentic one is not used in its
        // place.
        let w = World::new(w.mode, w.chunk);
        let mut b = w.builder();
        config(&mut b, 0, false, Some(&w.url));
        config(&mut b, 0, false, Some("s3://other-bucket/vols"));
        b.epoch(1);
        b.full(1, 3);
        b.epoch(1);
        w.put_commits(&b, 1..=5);
        // The same bytes, unforged, are read: the newest CONFIG names another
        // bucket. So the refusal below is about authentication alone.
        assert!(matches!(
            refused(&w, &w.request()),
            ImportError::AuthorityUrlMismatch { .. }
        ));
        let mut forged = b.get(2).bytes.clone();
        let last = forged.len() - 1;
        forged[last] ^= 0x01;
        w.replace_commit(2, &forged);
        let e = refused(&w, &w.request());
        assert!(
            matches!(&e, ImportError::Chain(ChainError::Unauthenticated { seq, .. }) if *seq == CommitSeq(2)),
            "{}: {e:?}",
            w.label()
        );
        assert_eq!(w.dir_entries(), 0);
    }
}

#[test]
fn import_config_404_restarts_bounded() {
    for w in worlds() {
        below_floor_bucket(&w, Some(&w.url), false);
        let key = lunix_format::paths::commit(CommitSeq(1));

        // Without a fault: one LIST to find the tip, one for the CONFIG.
        let before = w.ops_len();
        admitted(&w, &w.request());
        let ops = w.ops_since(before);
        assert_eq!(seen(&ops).commit_lists, 2, "{}", w.label());
        assert_budget(&ops, &w.label());

        // A listed key that 404s once (a live owner's GC between the LIST and
        // the GET) restarts the search from the LIST and then succeeds.
        let calls_before = w.handle.calls(OpKind::Get, &key);
        w.handle
            .script(OpKind::Get, &key, Calls::First(1), Fault::Status(404));
        let before = w.ops_len();
        let ok = admitted(&w, &w.request());
        assert_eq!(ok.config_seq(), (CommitSeq(1), true));
        let ops = w.ops_since(before);
        assert_eq!(seen(&ops).commit_lists, 3, "{}: one restart", w.label());
        assert_eq!(
            w.handle.calls(OpKind::Get, &key) - calls_before,
            2,
            "{}: the 404 and the retry",
            w.label()
        );
        assert_budget_lists(&ops, 3);
        w.handle.clear();

        // A key that keeps vanishing ends in a typed error after three rounds,
        // never a skip to an older CONFIG or "no CONFIG".
        let calls_before = w.handle.calls(OpKind::Get, &key);
        w.handle
            .script(OpKind::Get, &key, Calls::Every, Fault::Status(404));
        let before = w.ops_len();
        let e = refused(&w, &w.request());
        assert!(
            matches!(e, ImportError::ConfigUnstable { rounds: 3 }),
            "{}: {e:?}",
            w.label()
        );
        assert_eq!(
            w.handle.calls(OpKind::Get, &key) - calls_before,
            3,
            "{}: three rounds",
            w.label()
        );
        assert_eq!(seen(&w.ops_since(before)).commit_lists, 4, "{}", w.label());
        assert_eq!(w.dir_entries(), 0);
        w.handle.clear();
    }
}

/// Only the writes, lease and data rules of the budget: the restart rounds
/// are the one thing that may list more than twice.
fn assert_budget_lists(ops: &[lunix_s3fault::OpRecord], lists: usize) {
    let s = seen(ops);
    assert_eq!(s.mutations, 0, "import wrote to the bucket");
    assert_eq!(s.lease, 0, "import touched the lease");
    assert_eq!(s.data, 0, "import touched segments, map or index");
    assert_eq!(s.commit_lists, lists);
}

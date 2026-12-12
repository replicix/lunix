//! The `gc/` evidence objects: each authenticates under the volume's
//! `MetaCodec` and its body decodes. A damaged one is a warning (evidence is
//! diagnosis, not a root of anything); one that was pruned between the LIST
//! and the GET is not a finding.
//!
//! The decoded lines also say which objects GC condemned: those that are
//! still condemned at the end of the newest pass (a `condemn` not followed by
//! an `uncondemn` or a `delete`) are expected leftovers, not orphans.

use std::collections::HashSet;

use lunix_format::gcfile::GcPassBody;
use lunix_format::{paths, ObjId, ObjectKind};
use lunix_iface::crypto::MetaCodec;

use super::io::{not_found, read_failed};
use super::listing::Listing;
use super::{Ctx, Out};
use crate::code;
use crate::report::Finding;

/// What one evidence line says about an object, if it is about a segment,
/// pack or run.
enum Line {
    Condemn(ObjId),
    Release(ObjId),
}

/// Reads one JSON line of a pass (`docs/reference/gc.md`). `Ok(None)` is a
/// line about something else (a commit, a compaction, a deferral).
fn parse(line: &[u8]) -> Result<Option<Line>, String> {
    let v: serde_json::Value = serde_json::from_slice(line).map_err(|e| e.to_string())?;
    let field = |k: &str| v.get(k).and_then(serde_json::Value::as_str);
    let (Some(action), Some(kind)) = (field("action"), field("kind")) else {
        return Err("no action or kind".to_owned());
    };
    if !matches!(kind, "segment" | "pack" | "run") {
        return Ok(None);
    }
    let release = match action {
        "condemn" => false,
        "uncondemn" | "delete" => true,
        _ => return Ok(None),
    };
    let id = field("id")
        .filter(|h| h.len() == 16)
        .and_then(|h| u64::from_str_radix(h, 16).ok())
        .and_then(|raw| ObjId::from_raw(raw).ok())
        .ok_or_else(|| "no object id".to_owned())?;
    Ok(Some(if release {
        Line::Release(id)
    } else {
        Line::Condemn(id)
    }))
}

/// Applies the lines of one pass to the condemned set; the first line that
/// does not read is returned.
fn apply(body: &[u8], condemned: &mut HashSet<ObjId>) -> Result<(), String> {
    for line in body.split(|b| *b == b'\n').filter(|l| !l.is_empty()) {
        match parse(line)? {
            Some(Line::Condemn(id)) => {
                condemned.insert(id);
            }
            Some(Line::Release(id)) => {
                condemned.remove(&id);
            }
            None => {}
        }
    }
    Ok(())
}

/// Checks every evidence object and returns the ids they leave condemned.
pub(super) fn check(cx: &Ctx<'_>, listing: &Listing, out: &mut Out) -> HashSet<ObjId> {
    let cap = u64::from(ObjectKind::Gc.max_body_len()) + 64;
    let meta: &dyn MetaCodec = cx.crypto.meta().as_ref();
    let mut condemned = HashSet::new();
    for &pass in &listing.evidence {
        let obj = match paths::gc_pass(pass) {
            Ok(o) => o,
            Err(e) => {
                out.push(Finding::new(
                    code::BUCKET_EVIDENCE,
                    "gc/",
                    format!("the listed pass number {pass} is not a pass name: {e}"),
                ));
                continue;
            }
        };
        let bytes = match cx.rd.get(&obj, cap) {
            Ok(b) => b,
            Err(e) if not_found(&e) => continue,
            Err(e) => {
                out.push(read_failed(&obj, "read the evidence", &e));
                continue;
            }
        };
        let opened = meta
            .open(ObjectKind::Gc, &obj, &bytes)
            .map_err(|e| e.to_string())
            .and_then(|body| GcPassBody::decode(&body).map_err(|e| e.to_string()))
            .and_then(|body| {
                apply(&body.bytes, &mut condemned)
                    .map_err(|e| format!("an evidence line does not read: {e}"))
            });
        if let Err(why) = opened {
            out.push(Finding::new(code::BUCKET_EVIDENCE, &obj, why));
        }
    }
    condemned
}

#[cfg(test)]
mod tests {
    use super::*;

    fn id(n: u64) -> ObjId {
        ObjId::new(0, n).expect("id")
    }

    fn line(action: &str, kind: &str, id: ObjId) -> String {
        format!(
            "{{\"time\":1,\"action\":\"{action}\",\"kind\":\"{kind}\",\"id\":\"{:016x}\",\"bytes\":1,\"reason\":\"r\"}}\n",
            id.raw()
        )
    }

    #[test]
    fn condemned_until_released_or_deleted() {
        let mut set = HashSet::new();
        let body = [
            line("condemn", "segment", id(1)),
            line("condemn", "pack", id(2)),
            line("condemn", "run", id(3)),
            line("uncondemn", "pack", id(2)),
            line("delete", "run", id(3)),
            line("condemn", "commit", id(9)),
        ]
        .concat();
        apply(body.as_bytes(), &mut set).expect("reads");
        assert_eq!(set, HashSet::from([id(1)]));
    }

    #[test]
    fn a_line_that_does_not_read_is_an_error() {
        let mut set = HashSet::new();
        assert!(apply(b"{\"action\":\"condemn\",\"kind\":\"segment\"}\n", &mut set).is_err());
        assert!(apply(b"not json\n", &mut set).is_err());
    }
}

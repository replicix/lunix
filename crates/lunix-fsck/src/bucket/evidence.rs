//! The `gc/` evidence objects: each authenticates under the volume's
//! `MetaCodec` and its body decodes. A damaged one is a warning (evidence is
//! diagnosis, not a root of anything); one that was pruned between the LIST
//! and the GET is not a finding.

use lunix_format::gcfile::GcPassBody;
use lunix_format::{paths, ObjectKind};
use lunix_iface::crypto::MetaCodec;

use super::io::{not_found, read_failed};
use super::listing::Listing;
use super::{Ctx, Out};
use crate::code;
use crate::report::Finding;

pub(super) fn check(cx: &Ctx<'_>, listing: &Listing, out: &mut Out) {
    let cap = u64::from(ObjectKind::Gc.max_body_len()) + 64;
    let meta: &dyn MetaCodec = cx.crypto.meta().as_ref();
    for &pass in &listing.evidence {
        let Ok(obj) = paths::gc_pass(pass) else {
            continue;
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
            .and_then(|body| {
                GcPassBody::decode(&body)
                    .map(|_| ())
                    .map_err(|e| e.to_string())
            });
        if let Err(why) = opened {
            out.push(Finding::new(code::BUCKET_EVIDENCE, &obj, why));
        }
    }
}

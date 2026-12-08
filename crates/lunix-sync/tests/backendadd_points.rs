//! The list of crash points of the add is the list the code has (as
//! `publish_crash.rs` does for the publisher): a `point!` site that `POINTS`
//! does not list, or a listed name without a site, fails.

use std::collections::BTreeSet;
use std::path::Path;

use lunix_sync::backendadd::POINTS;

fn sites(dir: &Path, out: &mut BTreeSet<String>) {
    for e in std::fs::read_dir(dir).expect("dir") {
        let p = e.expect("entry").path();
        if p.is_dir() {
            sites(&p, out);
        } else if p.extension().is_some_and(|x| x == "rs") {
            let text = std::fs::read_to_string(&p).expect("read");
            for part in text.split("point!(").skip(1) {
                // `point!(self.points, "backendadd.x")`; the copy's are `copy.x`
                if let Some(q) = part.split('"').nth(1) {
                    if q.starts_with("backendadd.")
                        || q.starts_with("copy.")
                        || q.starts_with("barrier.")
                    {
                        out.insert(q.to_owned());
                    }
                }
            }
        }
    }
}

#[test]
fn points_is_the_list_of_the_sources() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/backendadd");
    let mut found = BTreeSet::new();
    sites(&dir, &mut found);
    let listed: BTreeSet<String> = POINTS.iter().map(|s| (*s).to_owned()).collect();
    assert_eq!(found, listed, "POINTS and the point! sites differ");
    assert_eq!(listed.len(), POINTS.len(), "a name is listed twice");
}

/// The claim's points ride the add's hook: the list is the one `chain/claim.rs`
/// has (every `hit("epoch....")` of it).
#[test]
fn claim_points_are_the_list_of_the_claim() {
    use lunix_sync::backendadd::CLAIM_POINTS;
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/chain/claim.rs");
    let text = std::fs::read_to_string(path).expect("read claim.rs");
    let mut found = BTreeSet::new();
    for part in text.split("hit(\"").skip(1) {
        if let Some(name) = part.split('"').next() {
            if name.starts_with("epoch.") {
                found.insert(name.to_owned());
            }
        }
    }
    let listed: BTreeSet<String> = CLAIM_POINTS.iter().map(|s| (*s).to_owned()).collect();
    assert!(!found.is_empty(), "the walk found no claim point");
    assert_eq!(found, listed, "CLAIM_POINTS and claim.rs differ");
}

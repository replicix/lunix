//! The only bucket keys the reaper ever deletes or scans (strict parsers).
//!
//! A remote delete is permanent, so the reaper does not trust the caller's
//! key: `lease`, `volume`, `head`, `dicts/`, `heat/`, `snapshots/`, `holds/`
//! and every other name are refused before a request exists. A key is exactly
//! `<dir>/<16 lowercase hex digits>` with `dir` one of the five below; a
//! nested key (`commits/tmp/...`, `gc/space/...`), another width, uppercase
//! hex or a suffix is unknown and never a candidate (B6).

use lunix_format::ObjId;

/// What a deletable key names.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Kind {
    /// `segments/<id>`.
    Segment,
    /// `map/<id>`: a map pack.
    Pack,
    /// `index/<id>`: an index run.
    Run,
    /// `commits/<seq>`.
    Commit,
    /// `gc/<pass>`: an evidence object.
    Evidence,
}

/// A key the reaper may handle.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Parsed {
    /// The directory.
    pub kind: Kind,
    /// The number in the name: an object id, a commit seq or a pass.
    pub raw: u64,
}

fn hex16(s: &str) -> Option<u64> {
    if s.len() == 16
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        u64::from_str_radix(s, 16).ok()
    } else {
        None
    }
}

/// Parses a volume-relative key; `None` for everything the reaper must not
/// touch. Object ids must be valid ids and an evidence pass is at least 1.
pub fn classify(key: &str) -> Option<Parsed> {
    let (dir, name) = key.split_once('/')?;
    let raw = hex16(name)?;
    let kind = match dir {
        "segments" => Kind::Segment,
        "map" => Kind::Pack,
        "index" => Kind::Run,
        "commits" => Kind::Commit,
        "gc" => Kind::Evidence,
        _ => return None,
    };
    let valid = match kind {
        Kind::Segment | Kind::Pack | Kind::Run => ObjId::from_raw(raw).is_ok(),
        Kind::Commit => true,
        Kind::Evidence => raw != 0,
    };
    valid.then_some(Parsed { kind, raw })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_five_directories_with_sixteen_lowercase_digits_parse() {
        let id = ObjId::new(1, 7).expect("id").raw();
        let ok = |dir: &str, raw: u64| format!("{dir}/{raw:016x}");
        assert_eq!(
            classify(&ok("segments", id)),
            Some(Parsed {
                kind: Kind::Segment,
                raw: id
            })
        );
        assert_eq!(classify(&ok("map", id)).map(|p| p.kind), Some(Kind::Pack));
        assert_eq!(classify(&ok("index", id)).map(|p| p.kind), Some(Kind::Run));
        assert_eq!(
            classify(&ok("commits", 0)).map(|p| p.kind),
            Some(Kind::Commit)
        );
        assert_eq!(classify(&ok("gc", 1)).map(|p| p.kind), Some(Kind::Evidence));
        for bad in [
            "lease",
            "volume",
            "head",
            "dicts/00000001",
            "heat/0000000000000001",
            "snapshots/0000000000000001",
            "commits/tmp/0000000000000001",
            "gc/space/0000000000000001",
            "commits/000000000000000A",
            "commits/00000000000000001",
            "commits/0000000000000001.tmp",
            "commits/",
            "/commits/0000000000000001",
            "gc/0000000000000000",
            "",
        ] {
            assert_eq!(classify(bad), None, "{bad:?}");
        }
    }
}

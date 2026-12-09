//! MSR Cambridge reader. Input files are untrusted data: a line that does not
//! parse is counted and skipped, nothing is executed, arithmetic is checked.
use std::io::{BufRead, BufReader};
use std::path::Path;
use std::process::{Command, Stdio};

use crate::SimError;

/// Block size every request is rounded outwards to.
pub const BLK: u64 = 4096;
/// A request longer than this is a parse error (as the spike).
const MAX_LEN: u64 = 1 << 30;

/// One request. `t` is the trace clock in microseconds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Req {
    pub t: u64,
    pub off: u64,
    pub len: u64,
    pub write: bool,
}

/// Round `[off, off + len)` outwards to whole blocks.
pub fn align(off: u64, len: u64) -> Option<(u64, u64)> {
    if len == 0 || len > MAX_LEN {
        return None;
    }
    let end = off.checked_add(len)?;
    let s = off & !(BLK - 1);
    let e = end.checked_add(BLK - 1)? & !(BLK - 1);
    Some((s, e - s))
}

/// MSR Cambridge: `Timestamp(100 ns filetime),Hostname,DiskNumber,Type,Offset,Size,ResponseTime`.
pub fn parse_msr(line: &str) -> Option<Req> {
    let mut f = line.trim().split(',').map(str::trim);
    let ts: u64 = f.next()?.parse().ok()?;
    let _host = f.next()?;
    let _disk = f.next()?;
    let write = match f.next()? {
        "Write" | "write" => true,
        "Read" | "read" => false,
        _ => return None,
    };
    let off: u64 = f.next()?.parse().ok()?;
    let len: u64 = f.next()?.parse().ok()?;
    let (off, len) = align(off, len)?;
    Some(Req {
        t: ts / 10,
        off,
        len,
        write,
    })
}

/// Counts of one pass over a file.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ReadStats {
    pub lines: u64,
    pub bad_lines: u64,
}

/// Stream a trace file and call `f` for each request in file order. A `.gz`
/// file goes through `gzip -dc` (nothing is decompressed to disk). A decoder
/// that exits with an error is an error: a truncated file must not give a
/// silently short trace.
pub fn for_each_req(
    path: &Path,
    mut f: impl FnMut(Req) -> Result<(), SimError>,
) -> Result<ReadStats, SimError> {
    let mut st = ReadStats::default();
    let mut handle = |line: &[u8]| -> Result<(), SimError> {
        if line.iter().all(u8::is_ascii_whitespace) {
            return Ok(());
        }
        st.lines += 1;
        match parse_msr(&String::from_utf8_lossy(line)) {
            Some(r) => f(r),
            None => {
                st.bad_lines += 1;
                Ok(())
            }
        }
    };
    let io = |what: &'static str| {
        let p = path.to_path_buf();
        move |source: std::io::Error| SimError::Io {
            what,
            path: p.clone(),
            source,
        }
    };
    if path.extension().is_some_and(|e| e == "gz") {
        let mut ch = Command::new("gzip")
            .arg("-dc")
            .arg("--")
            .arg(path)
            .stdout(Stdio::piped())
            .spawn()
            .map_err(io("spawn gzip"))?;
        let out = ch.stdout.take().ok_or(SimError::NoPipe)?;
        for l in BufReader::with_capacity(1 << 20, out).split(b'\n') {
            handle(&l.map_err(io("read gzip output"))?)?;
        }
        let status = ch.wait().map_err(io("wait for gzip"))?;
        if !status.success() {
            return Err(SimError::Decoder {
                path: path.to_path_buf(),
                status: status.to_string(),
            });
        }
    } else {
        let file = std::fs::File::open(path).map_err(io("open"))?;
        for l in BufReader::with_capacity(1 << 20, file).split(b'\n') {
            handle(&l.map_err(io("read"))?)?;
        }
    }
    Ok(st)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_an_msr_line() {
        let r = parse_msr("128166385295514663,hm,0,Write,9056014336,2048,2833").expect("parses");
        assert_eq!(
            r,
            Req {
                t: 12_816_638_529_551_466,
                off: 9_056_014_336,
                len: 4096,
                write: true
            }
        );
        let r = parse_msr("1,hm,0,Read,4095,2,5").expect("parses");
        assert_eq!(
            (r.off, r.len, r.write),
            (0, 8192, false),
            "rounded outwards"
        );
    }

    #[test]
    fn rejects_bad_lines() {
        for l in [
            "",
            "1,hm,0,Trim,0,512,1",
            "x,hm,0,Read,0,512,1",
            "1,hm,0,Read,0,0,1",
            "1,hm,0,Read,0,2000000000,1",
            "1,hm,0,Read",
            "1,hm,0,Read,18446744073709551615,512,1",
        ] {
            assert_eq!(parse_msr(l), None, "{l:?}");
        }
    }

    #[test]
    fn streams_a_plain_file_and_counts_bad_lines() {
        let dir = std::env::temp_dir().join(format!("segsim-trace-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let p = dir.join("v.csv");
        std::fs::write(
            &p,
            "1,v,0,Read,0,4096,1\nnot a line\n\n2,v,0,Write,4096,4096,1\n",
        )
        .expect("write fixture");
        let mut got = Vec::new();
        let st = for_each_req(&p, |r| {
            got.push(r);
            Ok(())
        })
        .expect("reads");
        std::fs::remove_dir_all(&dir).expect("clean up");
        assert_eq!(
            st,
            ReadStats {
                lines: 3,
                bad_lines: 1
            }
        );
        assert_eq!(got.len(), 2);
        assert!(!got[0].write && got[1].write);
    }
}

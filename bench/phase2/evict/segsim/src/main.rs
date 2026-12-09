//! segsim command line.
//!
//!   segsim run --vol NAME --chunk 16384,65536 [--scan] [--threads N] --out DIR FILE
//!   segsim gate DIR
//!   segsim golden [--seed S] [--cap C] [--accesses N]
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use segsim::layout::Builder;
use segsim::replay::{run_volume, H_INFO, H_ROWS};
use segsim::{gate, golden, trace, SimError};

const USAGE: &str = "usage:\n  segsim run --vol NAME --chunk 16384,65536 [--scan] [--threads N] --out DIR FILE\n  segsim gate DIR\n  segsim golden [--seed S] [--cap C] [--accesses N]";

fn usage(m: &str) -> SimError {
    SimError::Usage(format!("{m}\n{USAGE}"))
}

fn num<T: std::str::FromStr>(flag: &str, v: Option<&String>) -> Result<T, SimError> {
    v.and_then(|s| s.parse().ok())
        .ok_or_else(|| usage(&format!("{flag} needs a number")))
}

fn write_atomic(path: &Path, text: &str) -> Result<(), SimError> {
    let tmp = path.with_extension("tmp");
    let io = |what, p: &Path| {
        let p = p.to_path_buf();
        move |source| SimError::Io {
            what,
            path: p,
            source,
        }
    };
    std::fs::write(&tmp, text).map_err(io("write", &tmp))?;
    std::fs::rename(&tmp, path).map_err(io("rename to", path))
}

fn run(args: &[String]) -> Result<(), SimError> {
    let (mut vol, mut chunks, mut scan, mut threads) = (None, vec![16384u64, 65536], false, 1usize);
    let (mut out, mut file) = (None, None);
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--vol" => vol = it.next().cloned(),
            "--chunk" => {
                chunks = it
                    .next()
                    .ok_or_else(|| usage("--chunk needs a list"))?
                    .split(',')
                    .map(|c| c.parse().map_err(|_| usage("--chunk needs numbers")))
                    .collect::<Result<_, _>>()?;
            }
            "--scan" => scan = true,
            "--threads" => threads = num("--threads", it.next())?,
            "--out" => out = it.next().map(PathBuf::from),
            f if !f.starts_with("--") && file.is_none() => file = Some(PathBuf::from(f)),
            f => return Err(usage(&format!("unexpected {f}"))),
        }
    }
    let (Some(vol), Some(out), Some(file)) = (vol, out, file) else {
        return Err(usage("run needs --vol, --out and a file"));
    };
    std::fs::create_dir_all(&out).map_err(|source| SimError::Io {
        what: "create",
        path: out.clone(),
        source,
    })?;
    let (mut info_text, mut rows_text) = (format!("{H_INFO}\n"), format!("{H_ROWS}\n"));
    for &c in &chunks {
        let mut b = Builder::new(c)?;
        let st = trace::for_each_req(&file, |r| b.push(r))?;
        let layout = b.finish();
        eprintln!(
            "{vol} chunk {c}: {} lines ({} unparsable), {} events, {} sealed segments",
            st.lines,
            st.bad_lines,
            layout.events.len(),
            layout.sealed
        );
        let (info, rows) = run_volume(&vol, c, &layout, (st.lines, st.bad_lines), scan, threads)?;
        info_text.push_str(&info.csv());
        info_text.push('\n');
        for r in rows {
            rows_text.push_str(&r.csv());
            rows_text.push('\n');
        }
    }
    // The rows file goes last: a volume without it did not finish.
    write_atomic(&out.join(format!("{vol}.info.csv")), &info_text)?;
    write_atomic(&out.join(format!("{vol}.rows.csv")), &rows_text)
}

fn main_inner() -> Result<(), SimError> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("run") => run(&args[1..]),
        Some("gate") => {
            let [_, dir] = args.as_slice() else {
                return Err(usage("gate needs one directory"));
            };
            let (infos, rows) = gate::load(Path::new(dir))?;
            print!("{}", gate::report(&infos, &rows)?);
            Ok(())
        }
        Some("golden") => {
            let (mut seed, mut cap, mut n) = (golden::SEED, golden::CAP, golden::ACCESSES);
            let mut it = args[1..].iter();
            while let Some(a) = it.next() {
                match a.as_str() {
                    "--seed" => seed = num("--seed", it.next())?,
                    "--cap" => cap = num("--cap", it.next())?,
                    "--accesses" => n = num("--accesses", it.next())?,
                    f => return Err(usage(&format!("unexpected {f}"))),
                }
            }
            print!("{}", golden::render(seed, cap, n));
            Ok(())
        }
        _ => Err(usage("a subcommand is needed")),
    }
}

fn main() -> ExitCode {
    match main_inner() {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("segsim: {e}");
            ExitCode::FAILURE
        }
    }
}

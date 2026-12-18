//! Snapshots of `--help` for every command, and the documented defaults.

mod common;

use common::{assert_snapshot, run_bare};

const COMMANDS: &[&[&str]] = &[
    &[],
    &["volume"],
    &["volume", "create"],
    &["volume", "list"],
    &["volume", "import"],
    &["backend"],
    &["backend", "add"],
    &["backend", "ls"],
    &["mode"],
    &["doctor"],
    &["attach"],
    &["detach"],
    &["status"],
    &["resize"],
    &["space"],
    &["gc"],
    &["fsck"],
    &["key"],
    &["key", "ls"],
    &["key", "add-slot"],
    &["key", "rm-slot"],
];

#[test]
fn help_of_every_command_matches_its_snapshot() {
    for cmd in COMMANDS {
        let mut args: Vec<&str> = cmd.to_vec();
        args.push("--help");
        let o = run_bare(&args);
        assert_eq!(o.code, 0, "{cmd:?}: {}", o.stderr);
        let name = if cmd.is_empty() {
            "help.txt".to_owned()
        } else {
            format!("help-{}.txt", cmd.join("-"))
        };
        assert_snapshot(&name, &o.stdout);
    }
}

#[test]
fn create_help_documents_the_default_mode() {
    let o = run_bare(&["volume", "create", "--help"]);
    assert!(o.stdout.contains("--integrity"), "{}", o.stdout);
    assert!(o.stdout.contains("(the default)"), "{}", o.stdout);
    assert!(o.stdout.contains("integrity.key"), "{}", o.stdout);
    assert!(o.stdout.contains("(default: integrity)"), "{}", o.stdout);
}

#[test]
fn help_lists_the_exit_codes() {
    let o = run_bare(&["--help"]);
    for code in [
        "0  success",
        "3  busy",
        "4  not found",
        "5  no space",
        "6  downgrade",
        "8  bucket unreachable",
        "9  lease held",
        "10  detach --release",
        "12  detach finished but the volume is not durable",
    ] {
        assert!(o.stdout.contains(code), "{code}");
    }
}

/// The one line each flag's help gives about what it voids (design 6). The
/// snapshots hold the whole text; these keep a regenerated snapshot honest.
#[test]
fn help_states_what_each_flag_voids() {
    let cases: &[(&[&str], &str)] = &[
        (
            &["attach"],
            "takes a lease that is still live; the other host's unpublished commits are lost when it is fenced, and its in-flight bucket deletes may still land: this voids the delete fence of that host",
        ),
        (
            &["attach"],
            "takes back this host's own unexpired lease using the local record; voids the delete fence of the previous run of this host",
        ),
        (
            &["volume", "import"],
            "imports a volume whose CONFIG says it is detached from its backends",
        ),
        (
            &["detach"],
            "does not publish the final commit and does not release the lease; the lease expires on its own",
        ),
        (
            &["detach"],
            "exit non-zero unless the lease was released",
        ),
        (
            &["backend", "add"],
            "keeps a full local replica; evicts nothing; cannot be changed back without phase 5",
        ),
    ];
    for (cmd, text) in cases {
        let mut args = cmd.to_vec();
        args.push("--help");
        let o = run_bare(&args);
        assert!(
            o.stdout.contains(text),
            "{cmd:?} help lacks {text:?}:\n{}",
            o.stdout
        );
    }
}

#[test]
fn there_is_no_floor_override_flag() {
    for cmd in [&["attach"][..], &["detach"], &["volume", "import"]] {
        let o = run_bare(&[cmd, &["--help"]].concat());
        assert!(
            !o.stdout.contains("floor-override"),
            "{cmd:?}: {}",
            o.stdout
        );
    }
    let o = run_bare(&["attach", "v", "--floor-override"]);
    assert_eq!(o.code, 2, "{}", o.stderr);
}

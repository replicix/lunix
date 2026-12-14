//! The command line: the `clap` tree of the `lunix` binary.

use std::path::PathBuf;

use clap::{Args, Parser, Subcommand, ValueEnum};
use lunix_format::local::{FreeFloor, OnFull};
use lunix_iface::ctl::{BackendRole, Compress, JournalDamagePolicy, ModeKind, VolumeMode};

use crate::doctor::DoctorArgs;
use crate::fsck::FsckArgs;
use crate::key::KeyArgs;
use crate::parse::{
    parse_compress, parse_duration_ms, parse_floor, parse_id_len, parse_size, parse_size_u32,
};
use crate::secret_input::PassphraseArgs;

/// The control socket the daemon listens on by default.
pub const DEFAULT_SOCKET: &str = "/run/lunix/ctl.sock";

const EXIT_CODES: &str = "\
Exit codes:
  0  success
  1  generic error (including a daemon that cannot be reached)
  2  usage error
  3  busy (the volume or device is in use)
  4  not found
  5  no space
  6  downgrade, wrong key, rollback or fork (the credential or history does not match)
  7  journal damage found and the attach asked to refuse
  8  bucket unreachable
  9  lease held by another host (wait with --wait, or see --steal)
 10  detach --release did not release the lease (left to expire, or fenced)
 11  the daemon stopped waiting for a call, which goes on there (see `lunix status`)
 12  detach finished but the volume is not durable: keep the local copy (see `lunix status`)

Sizes are digits with an optional K, M, G or T suffix (powers of 1024).
Secrets are read from a terminal prompt, --passphrase-fd or a key file, never from
the command line or the environment.";

/// The `lunix` command line.
#[derive(Debug, Parser)]
#[command(name = "lunix", version, about = "Command line client of lunixd", after_help = EXIT_CODES)]
#[command(disable_help_subcommand = true)]
pub struct Cli {
    /// The control socket of lunixd.
    #[arg(long, global = true, value_name = "PATH", default_value = DEFAULT_SOCKET)]
    pub socket: PathBuf,

    /// How long to wait for the daemon's reply (500ms, 60s, 5m, 1h); attach
    /// and gc can be slow, so the default is generous.
    #[arg(long, global = true, value_name = "T", value_parser = parse_duration_ms, default_value = "10m")]
    pub timeout: u64,

    /// What to do.
    #[command(subcommand)]
    pub command: Command,
}

/// The subcommands.
#[derive(Debug, Subcommand)]
pub enum Command {
    /// Create and list volumes.
    Volume(VolumeArgs),
    /// Attach a volume and expose it as /dev/lunix/NAME.
    Attach(AttachArgs),
    /// Detach a volume.
    Detach(DetachArgs),
    /// Add a bucket to a local volume, or list a volume's backends.
    Backend(BackendArgs),
    /// Change a volume's durability mode.
    Mode(ModeCmdArgs),
    /// Probe a bucket: may it be an authority, and how fast is it.
    Doctor(DoctorArgs),
    /// Show one volume's status, or every volume's.
    Status(StatusArgs),
    /// Grow a volume.
    Resize(ResizeArgs),
    /// Show or change a volume's space policy.
    Space(SpaceArgs),
    /// Run a garbage-collection pass, a dry run, or show the collector state.
    Gc(GcArgs),
    /// Check (and repair) a detached volume offline.
    Fsck(FsckArgs),
    /// List and change the key slots of a detached volume.
    Key(KeyArgs),
}

/// A command that names one volume.
#[derive(Debug, Args)]
pub struct NameArg {
    /// The volume name.
    pub name: String,
}

/// `lunix volume ...`
#[derive(Debug, Args)]
pub struct VolumeArgs {
    /// The volume action.
    #[command(subcommand)]
    pub command: VolumeCommand,
}

/// The `volume` actions.
#[derive(Debug, Subcommand)]
pub enum VolumeCommand {
    /// Create a volume (integrity mode unless told otherwise).
    Create(CreateArgs),
    /// List the volumes the daemon knows.
    List(ListArgs),
    /// Make a local volume from a bucket.
    Import(ImportArgs),
}

/// The three mode flags, mutually exclusive.
#[derive(Debug, Args)]
#[group(multiple = false)]
pub struct ModeArgs {
    /// Encrypted volume: AEAD extents and sealed metadata. Takes the same
    /// key options as the default mode.
    #[arg(long)]
    pub encrypt: bool,

    /// Integrity volume (the default): keyed tags and HMACs detect tampering
    /// by anyone without the key; the contents are not encrypted. A random key
    /// is written to <dir>/<uuid>/integrity.key (0600) unless --key-file or
    /// --passphrase says otherwise, and attach finds it by itself.
    #[arg(long)]
    pub integrity: bool,

    /// Plain volume: unkeyed checksums detect corruption only and protect
    /// against nobody who can write the storage. No key material is created,
    /// so it cannot be combined with --key-file or --passphrase.
    #[arg(long, conflicts_with_all = ["key_file", "passphrase", "passphrase_fd"])]
    pub plain: bool,
}

impl ModeArgs {
    /// The mode the flags select; integrity when none was given.
    pub fn mode(&self) -> VolumeMode {
        if self.encrypt {
            VolumeMode::Encrypted
        } else if self.plain {
            VolumeMode::Plain
        } else {
            VolumeMode::Integrity
        }
    }
}

/// `lunix volume create`
#[derive(Debug, Args)]
#[command(after_help = "\
Modes: --encrypt, --integrity and --plain are mutually exclusive (default: integrity).
The default writes a random key to <dir>/<uuid>/integrity.key (0600); attach reads it
by itself. --passphrase adds a passphrase slot for a volume that moves between hosts.")]
pub struct CreateArgs {
    /// The volume name (letters, digits, `.`, `_`, `-`; at most 64).
    pub name: String,

    /// Volume size (a multiple of 4096 bytes), such as 200G.
    #[arg(long, value_name = "SIZE", value_parser = parse_size)]
    pub size: u64,

    /// The directory that holds the volume's files (made absolute here: the
    /// daemon does not share this process's working directory).
    #[arg(long, value_name = "DIR")]
    pub dir: PathBuf,

    /// Chunk size: a power of two from 16K to 1M.
    #[arg(long, value_name = "SIZE", value_parser = parse_size_u32, default_value = "64K")]
    pub chunk: u32,

    /// The volume mode (default: integrity).
    #[command(flatten)]
    pub mode: ModeArgs,

    /// Add a passphrase slot (for a volume that moves between hosts).
    #[command(flatten)]
    pub pass: PassphraseArgs,

    /// Use this existing key file for the first slot instead of a generated one.
    #[arg(long, value_name = "FILE")]
    pub key_file: Option<PathBuf>,

    /// Compression: auto, lz4, zstd:N (N from -7 to 22) or none.
    #[arg(long, value_name = "POLICY", value_parser = parse_compress, default_value = "auto")]
    pub compress: Compress,

    /// Length of the chunk-id prefix kept in the block map: 16 or 32.
    #[arg(long, value_name = "BYTES", value_parser = parse_id_len, default_value = "16")]
    pub id_len: u8,

    /// Cap the volume's local store at this percentage of its size (space.cache_max_percent; the cap follows a grow), 100 to 10000, or 0 for no cap. Default: the daemon's store_max_percent (200). `lunix space --cache-max` replaces it with an absolute cap
    #[arg(long, value_name = "PERCENT")]
    pub store_max_percent: Option<u32>,
}

/// `lunix volume list`
#[derive(Debug, Args)]
pub struct ListArgs {
    /// Print JSON instead of a table.
    #[arg(long)]
    pub json: bool,
}

/// How a credential is declared on attach.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum CredentialMode {
    /// The credential unlocks an encrypted volume (the default when a key or
    /// passphrase is given).
    Encrypted,
    /// The credential is an integrity credential (a passphrase or key file for an
    /// integrity volume).
    Integrity,
}

/// The journal damage policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum DamageArg {
    /// Log the damage and wipe the damaged tail (a torn last record is
    /// always crash residue and is wiped).
    Wipe,
    /// Refuse to attach on damage in the middle of the journal; run fsck.
    Refuse,
}

impl From<DamageArg> for JournalDamagePolicy {
    fn from(d: DamageArg) -> Self {
        match d {
            DamageArg::Wipe => Self::Wipe,
            DamageArg::Refuse => Self::Refuse,
        }
    }
}

/// `lunix attach`
#[derive(Debug, Args)]
pub struct AttachArgs {
    /// The volume name.
    pub name: String,

    /// Number of queues (1 to 16; the daemon's default when absent).
    #[arg(long, value_name = "N", value_parser = clap::value_parser!(u16).range(1..=16))]
    pub queues: Option<u16>,

    /// Queue depth (1 to 4096).
    #[arg(long, value_name = "D", value_parser = clap::value_parser!(u16).range(1..=4096))]
    pub depth: Option<u16>,

    /// CPUs for the queue threads, such as 2-5,8.
    #[arg(long, value_name = "LIST")]
    pub cpus: Option<String>,

    /// Largest I/O buffer, at least 256K (such as 1M).
    #[arg(long, value_name = "SIZE", value_parser = parse_size_u32)]
    pub max_io_buf: Option<u32>,

    /// A key file the daemon reads to unlock the volume (an integrity volume
    /// with its own integrity.key needs nothing).
    #[arg(long, value_name = "FILE", conflicts_with_all = ["passphrase", "passphrase_fd"])]
    pub key_file: Option<PathBuf>,

    /// The unlock passphrase.
    #[command(flatten)]
    pub pass: PassphraseArgs,

    /// The key fingerprint you expect, 32 lowercase hex digits.
    #[arg(long, value_name = "HEX")]
    pub fingerprint: Option<String>,

    /// The mode of your credential. A passphrase or key file for an integrity
    /// volume must say `integrity`; the default with key material is `encrypted`.
    #[arg(long, value_enum, value_name = "MODE")]
    pub credential_mode: Option<CredentialMode>,

    /// What to do about journal damage found at recovery (the daemon's
    /// configured default when absent).
    #[arg(long, value_enum, value_name = "POLICY")]
    pub on_journal_damage: Option<DamageArg>,

    /// Attach although the commit chain back to this host's rollback floor
    /// cannot be walked (audited by the daemon).
    #[arg(long)]
    pub allow_unverifiable_fork: bool,

    /// Volume with a backend: wait for a held lease or an unreachable bucket
    /// for DUR (with no value: as long as the daemon's own default for the
    /// volume, its lease ttl plus two clock-skew allowances)
    #[arg(
        long,
        value_name = "DUR",
        num_args = 0..=1,
        require_equals = true,
        default_missing_value = DEFAULT_WAIT,
        value_parser = parse_wait,
    )]
    pub wait: Option<WaitArg>,

    /// takes a lease that is still live; the other host's unpublished commits are lost when it is fenced, and its in-flight bucket deletes may still land: this voids the delete fence of that host (needs --yes)
    #[arg(long, conflicts_with = "reclaim")]
    pub steal: bool,

    /// takes back this host's own unexpired lease using the local record; voids the delete fence of the previous run of this host
    #[arg(long)]
    pub reclaim: bool,

    /// Confirms --steal after its consequence is printed (a terminal answer alone does not).
    #[arg(long)]
    pub yes: bool,
}

/// What `--wait` alone means: the token the parser reads as "the daemon's
/// default" (the request carries `wait_default`, no duration).
pub const DEFAULT_WAIT: &str = "default";

/// The value of `--wait`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WaitArg {
    /// `--wait` alone (or `--wait=default`): the daemon's default wait.
    Default,
    /// `--wait=DUR`, in milliseconds.
    Ms(u64),
}

/// `default`, or a duration (`500ms`, `60s`, `5m`, `1h`).
///
/// # Errors
/// A message naming the problem.
pub fn parse_wait(s: &str) -> Result<WaitArg, String> {
    if s == DEFAULT_WAIT {
        Ok(WaitArg::Default)
    } else {
        parse_duration_ms(s).map(WaitArg::Ms)
    }
}

/// `lunix detach`
#[derive(Debug, Args)]
pub struct DetachArgs {
    /// The volume name.
    pub name: String,

    /// exit non-zero unless the lease was released (exit 10 when it was left to expire or fenced, 12 when the volume is not durable)
    #[arg(long, conflicts_with = "no_wait")]
    pub release: bool,

    /// does not publish the final commit and does not release the lease; the lease expires on its own
    #[arg(long)]
    pub no_wait: bool,
}

/// `lunix backend ...`
#[derive(Debug, Args)]
pub struct BackendArgs {
    /// The backend action.
    #[command(subcommand)]
    pub command: BackendCommand,
}

/// The `backend` actions.
#[derive(Debug, Subcommand)]
pub enum BackendCommand {
    /// Add a bucket to a local volume (the credentials come from the daemon's environment).
    Add(BackendAddArgs),
    /// List the backends of a volume's newest CONFIG (no bucket call).
    Ls(BackendLsArgs),
}

/// The role a backend is added with.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum RoleArg {
    /// Holds the authority.
    Authority,
    /// A mirror (not supported yet; the daemon says so).
    Mirror,
}

impl From<RoleArg> for BackendRole {
    fn from(r: RoleArg) -> Self {
        match r {
            RoleArg::Authority => Self::Authority,
            RoleArg::Mirror => Self::Mirror,
        }
    }
}

/// `lunix backend add`
#[derive(Debug, Args)]
pub struct BackendAddArgs {
    /// The volume name.
    pub name: String,

    /// The bucket, s3://BUCKET[/PREFIX]; it carries no credentials.
    pub url: String,

    /// The backend id (letters, digits, `.`, `_`, `-`).
    #[arg(long, value_name = "ID", default_value = "main")]
    pub id: String,

    /// The role of the backend.
    #[arg(long, value_enum, value_name = "ROLE", default_value = "authority")]
    pub role: RoleArg,

    /// Accept the warnings of the add's preflight (separate from --yes).
    #[arg(long)]
    pub accept_warnings: bool,

    /// keeps a full local replica; evicts nothing; cannot be changed back without phase 5
    #[arg(long)]
    pub keep_store: bool,

    /// Answer the plain-volume warning without a terminal (needed when stdin is not one).
    #[arg(long)]
    pub yes: bool,
}

/// `lunix backend ls`
#[derive(Debug, Args)]
pub struct BackendLsArgs {
    /// The volume name.
    pub name: String,

    /// Print JSON instead of a table.
    #[arg(long)]
    pub json: bool,
}

/// `lunix volume import`
#[derive(Debug, Args)]
pub struct ImportArgs {
    /// The new volume's name.
    pub name: String,

    /// The bucket, s3://BUCKET[/PREFIX]; it carries no credentials.
    pub url: String,

    /// The directory that will hold the volume (made absolute here).
    #[arg(long, value_name = "DIR")]
    pub dir: PathBuf,

    /// The backend id the volume gets (the daemon's default, main, when absent).
    #[arg(long, value_name = "ID")]
    pub backend: Option<String>,

    /// A key file the daemon reads to unlock the volume.
    #[arg(long, value_name = "FILE", conflicts_with_all = ["passphrase", "passphrase_fd"])]
    pub key_file: Option<PathBuf>,

    /// The unlock passphrase.
    #[command(flatten)]
    pub pass: PassphraseArgs,

    /// The key fingerprint you expect, 32 lowercase hex digits.
    #[arg(long, value_name = "HEX")]
    pub fingerprint: Option<String>,

    /// imports a volume whose CONFIG says it is detached from its backends (needs --yes)
    #[arg(long)]
    pub force: bool,

    /// Confirms --force after its consequence is printed (a terminal answer alone does not).
    #[arg(long)]
    pub yes: bool,
}

/// The durability modes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum ModeWord {
    /// Publish behind the local commit.
    Async,
    /// No backend.
    Local,
    /// Phase 3: the daemon answers unsupported.
    Sync,
    /// Phase 3: the daemon answers unsupported.
    WriteThrough,
}

impl From<ModeWord> for ModeKind {
    fn from(m: ModeWord) -> Self {
        match m {
            ModeWord::Async => Self::Async,
            ModeWord::Local => Self::Local,
            ModeWord::Sync => Self::Sync,
            ModeWord::WriteThrough => Self::WriteThrough,
        }
    }
}

/// `lunix mode`
#[derive(Debug, Args)]
pub struct ModeCmdArgs {
    /// The volume name.
    pub name: String,

    /// The mode wanted.
    #[arg(value_enum, value_name = "MODE")]
    pub mode: ModeWord,

    /// async only: the publish interval, such as 30s (the daemon's default when absent).
    #[arg(long, value_name = "T", value_parser = parse_duration_ms)]
    pub interval: Option<u64>,

    /// async only: the most bytes that may be committed locally and not yet published, such as 1G (the daemon's default when absent).
    #[arg(long, value_name = "SIZE", value_parser = parse_size)]
    pub max_unsynced: Option<u64>,
}

/// `lunix status`
#[derive(Debug, Args)]
pub struct StatusArgs {
    /// The volume (every volume when absent).
    pub name: Option<String>,

    /// Print JSON instead of text.
    #[arg(long)]
    pub json: bool,
}

/// `lunix resize`
#[derive(Debug, Args)]
pub struct ResizeArgs {
    /// The volume name.
    pub name: String,

    /// The new size (grow only), such as 300G.
    #[arg(value_name = "SIZE", value_parser = parse_size)]
    pub size: u64,
}

/// What a full volume does.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum OnFullArg {
    /// Block writers until space returns.
    Wait,
    /// Fail the write.
    Error,
}

impl From<OnFullArg> for OnFull {
    fn from(o: OnFullArg) -> Self {
        match o {
            OnFullArg::Wait => Self::Wait,
            OnFullArg::Error => Self::Error,
        }
    }
}

/// `lunix space`
#[derive(Debug, Args)]
pub struct SpaceArgs {
    /// The volume name.
    pub name: String,

    /// Free-space floor on the host file system: a percentage (10%) or a size.
    #[arg(long, value_name = "X", value_parser = parse_floor)]
    pub floor: Option<FreeFloor>,

    /// What writers do when the space ladder is exhausted.
    #[arg(long, value_enum, value_name = "POLICY")]
    pub on_full: Option<OnFullArg>,

    /// How long writers wait for space: 500ms, 60s, 5m or 1h.
    #[arg(long, value_name = "T", value_parser = parse_duration_ms)]
    pub full_timeout: Option<u64>,

    /// The most the local cache may grow to.
    #[arg(long, value_name = "X", value_parser = parse_size)]
    pub cache_max: Option<u64>,

    /// Print JSON instead of text.
    #[arg(long)]
    pub json: bool,
}

/// `lunix gc`
#[derive(Debug, Args)]
pub struct GcArgs {
    /// The volume name.
    pub name: String,

    /// Change nothing; report what a pass would do.
    #[arg(long, conflicts_with = "status")]
    pub dry_run: bool,

    /// Show the collector's state instead of running a pass.
    #[arg(long)]
    pub status: bool,

    /// Volume with a backend: also list the bucket and report what it holds by kind
    #[arg(long, conflicts_with = "status")]
    pub remote_scan: bool,

    /// Volume with a backend: compare the local sealed objects with the bucket once (no deletes)
    #[arg(long, conflicts_with_all = ["status", "dry_run", "remote_scan"])]
    pub bucket_compare: bool,

    /// Print JSON instead of text.
    #[arg(long)]
    pub json: bool,
}

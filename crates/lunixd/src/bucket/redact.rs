//! The redaction scaffold (M16 2.3): sentinel secrets for the daemon's and the
//! CLI's environment, and a check that none of them appears in any output.
//!
//! Run A uses it on the factory, the config and every error text; run I adds
//! the control responses, the audit log and the log lines, and the CLI runs
//! its commands under the same sentinels.

/// One sentinel per secret the daemon can hold: distinct, long and unlikely to
/// occur by chance.
pub const SENTINELS: [(&str, &str); 3] = [
    ("ACCESS_KEY_ID", "SENTINEL-ak-7f3a91c2d4e65b08"),
    ("SECRET_ACCESS_KEY", "SENTINEL-sk-b1d4e07a93c25f68"),
    ("SESSION_TOKEN", "SENTINEL-st-0e6c2a8d51f7b394"),
];

/// A secret found in an output.
#[derive(Debug, PartialEq, Eq)]
pub struct Leak {
    /// Which variable the secret belongs to (never its value).
    pub variable: &'static str,
}

/// The environment of a backend with prefix `prefix`, sentinels in it.
pub fn sentinel_env(prefix: &str) -> Vec<(String, String)> {
    SENTINELS
        .iter()
        .map(|(var, value)| (format!("{prefix}_{var}"), (*value).to_owned()))
        .collect()
}

/// Looks `name` up in `env`: the closure shape the factory takes.
pub fn lookup(env: &[(String, String)]) -> impl Fn(&str) -> Option<String> + Send + Sync + 'static {
    let env = env.to_vec();
    move |name| env.iter().find(|(k, _)| k == name).map(|(_, v)| v.clone())
}

/// Fails when `text` contains a sentinel value.
///
/// # Errors
/// [`Leak`] naming the variable.
pub fn assert_clean(text: &str) -> Result<(), Leak> {
    for (var, value) in SENTINELS {
        if text.contains(value) {
            return Err(Leak { variable: var });
        }
    }
    Ok(())
}

//! The authority check of §8.4 step 3: a pure function of the newest CONFIG.
//!
//! The attach driver calls it again on the newest CONFIG after the refresh
//! and after reconcile case (c), before the EPOCH (S8): a CONFIG below the
//! floor is opened, not linked, so a bucket writer could have left an older
//! authentic one in place of the newest.

use lunix_format::commit::ConfigCommit;

use super::error::ImportError;
use crate::backendadd::url::normalise;

/// Checks `config` against the import URL (`normal_url`, already
/// normalised).
///
/// A detached volume is refused unless `force`. Otherwise the authority
/// backend's URL, normalised the same way, must equal `normal_url` (phase 2
/// has one backend). A detached CONFIG with no backends has no authority and
/// passes with `force`.
///
/// # Errors
/// [`ImportError::Detached`], [`ImportError::AuthorityUrlMismatch`],
/// [`ImportError::AuthorityUnknown`].
pub(crate) fn check(
    config: &ConfigCommit,
    normal_url: &str,
    force: bool,
) -> Result<(), ImportError> {
    if config.detached && !force {
        return Err(ImportError::Detached);
    }
    if config.authority.is_empty() {
        // Only a detached volume with no backends may have none; a decoded
        // CONFIG that is not detached cannot reach here empty, and if it
        // did, refusing is the safe side.
        return if config.detached {
            Ok(())
        } else {
            Err(ImportError::AuthorityUnknown { id: String::new() })
        };
    }
    let backend = config
        .backends
        .iter()
        .find(|b| b.id == config.authority)
        .ok_or_else(|| ImportError::AuthorityUnknown {
            id: config.authority.clone(),
        })?;
    let authority = match normalise(&backend.url) {
        Ok((_, normal)) => normal,
        // A URL that does not parse is not the import URL.
        Err(_) => backend.url.clone(),
    };
    if authority != normal_url {
        return Err(ImportError::AuthorityUrlMismatch {
            authority,
            import: normal_url.to_owned(),
        });
    }
    Ok(())
}

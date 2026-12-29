//! `kaban-index status` and `purge-derived` (stage1-spec G1-F7, G1-S6 revalidation on
//! `status`, RS-3 derived data lifecycle; stage1-plan CG4.6): the trust state of a repository
//! as `revalidate` finds it (a mismatch revokes the mark here too) and the deletion of every
//! derived file (everything in the directory except the trust mark, which is the user's, not
//! derived). Code graphs live in the project database (spec 11 T16), never here.
//!
//! ```text
//!   trust_state(&dir.handle, &identity) ==> Trusted | NotTrusted | Revoked | Malformed | Io
//!   purge_derived(&dir) ==> Purged { files, directories }   (the `trust` file survives)
//! ```

use kaban_codegraph::identity::{DirHandle, RepoIdentity};
use rustix::fs::AtFlags;
use serde::Serialize;
use thiserror::Error;

use crate::identity_cli::AdmittedDir;
use crate::trust::{self, TRUST_FILE, TrustError};

/// The trust state as `status` and `doctor` print it (`revalidate` ran: a mismatch has revoked
/// the mark by the time this value exists).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TrustState {
    /// The mark exists and the live identity matches it.
    Trusted,
    /// No mark.
    NotTrusted,
    /// The identity changed; the mark was deleted now.
    Revoked,
    /// The record did not parse; deleted now.
    Malformed,
    /// The record could not be read (filesystem class).
    Io,
}

impl TrustState {
    /// The fixed text.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Trusted => "trusted",
            Self::NotTrusted => "not trusted",
            Self::Revoked => "revoked (identity changed; run kaban-index trust again)",
            Self::Malformed => "revoked (record malformed; run kaban-index trust again)",
            Self::Io => "unreadable",
        }
    }
}

/// Revalidate the mark against the live identity (G1-S6: on `status` and `doctor` too).
#[must_use]
pub fn trust_state(dir: &DirHandle, id: &RepoIdentity) -> TrustState {
    match trust::revalidate(dir, id) {
        Ok(()) => TrustState::Trusted,
        Err(TrustError::NotTrusted) => TrustState::NotTrusted,
        Err(TrustError::Revoked) => TrustState::Revoked,
        Err(TrustError::Malformed) => TrustState::Malformed,
        Err(_) => TrustState::Io,
    }
}

/// What `purge_derived` removed.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct Purged {
    /// Files unlinked (snapshots, logs, markers, temp files).
    pub files: usize,
    /// Directories removed with their contents (scratch, caches).
    pub directories: usize,
}

/// Why a purge did not complete.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
#[non_exhaustive]
pub enum PurgeError {
    /// An entry could not be removed; the errno class.
    #[error("purge: {0}")]
    Remove(&'static str),
}

/// Delete every derived file of the repository directory (RS-3): every entry except the trust
/// mark. Files go through the admitted handle (`unlinkat`); directories (scratch `run-<pid>`,
/// caches) are removed with their contents.
///
/// # Errors
/// [`PurgeError::Remove`] on the first entry that could not be removed (the rest is left).
pub fn purge_derived(dir: &AdmittedDir) -> Result<Purged, PurgeError> {
    let rd = std::fs::read_dir(&dir.path).map_err(|_| PurgeError::Remove("read_dir"))?;
    let mut purged = Purged::default();
    for entry in rd.flatten() {
        let name = entry.file_name();
        if name == TRUST_FILE {
            continue;
        }
        let is_dir = entry.file_type().is_ok_and(|t| t.is_dir());
        if is_dir {
            std::fs::remove_dir_all(entry.path()).map_err(|_| PurgeError::Remove("dir"))?;
            purged.directories += 1;
        } else {
            rustix::fs::unlinkat(&dir.handle, name.as_os_str(), AtFlags::empty())
                .map_err(|_| PurgeError::Remove("unlink"))?;
            purged.files += 1;
        }
    }
    Ok(purged)
}

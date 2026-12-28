//! The crate's closed error enums (stage1-plan CG2.1, CG2.2; cg-join-v1 §2).
//!
//! Every variant is a class, never a carrier of input bytes: `Display` prints the class name
//! and nothing else, so a value that failed the grammar, a refused path or a snapshot file name
//! can never leak through an error message (G1-S4 "no echo", G1-S8). A driver failure
//! (`ReadError::Sql`) keeps the `rusqlite::Error` behind the core
//! [`BackendSource`] holder (M4 MT-8a, `GM2a` RG2-1): SQLite's own message may quote a function
//! or object name from the snapshot, so `Display`, `Debug` and the `source()` chain all stop at
//! the holder's fixed text; a test or an operator downcasts through [`BackendSource::driver`].

use kaban_core::BackendSource;
use thiserror::Error;

/// Why a string is not a SCIP symbol under the grammar of G1-S4 (`symbol::parse`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Error)]
#[non_exhaustive]
pub enum SymbolError {
    /// Longer than [`crate::symbol::MAX_SYMBOL_BYTES`] bytes.
    #[error("symbol oversize")]
    Oversize,
    /// Contains a control character (Unicode category Cc, including NUL, tab and newline).
    #[error("symbol control character")]
    ControlCharacter,
    /// The shape is not `scheme manager package version descriptors+` or `local <id>`: a missing
    /// or empty segment, an unterminated escape, an unknown descriptor suffix, no descriptor.
    #[error("symbol malformed")]
    Malformed,
    /// The string parses but `format(parse(s)) != s`: an identifier escaped in backticks that
    /// needs no escaping, or a character outside the unescaped identifier set left unescaped.
    #[error("symbol not canonical")]
    NonCanonical,
}

/// Why a string is not a repository-relative path (G1-F15 rule, applied by `ref::parse_ref`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Error)]
#[non_exhaustive]
pub enum PathError {
    /// The empty string names no file.
    #[error("path empty")]
    Empty,
    /// Longer than [`crate::r#ref::MAX_PATH_BYTES`] bytes.
    #[error("path oversize")]
    Oversize,
    /// Begins with `/`.
    #[error("path leading slash")]
    LeadingSlash,
    /// Has a `..` component.
    #[error("path parent component")]
    ParentComponent,
    /// Contains a NUL byte.
    #[error("path nul")]
    Nul,
    /// Contains a control character other than NUL.
    #[error("path control character")]
    ControlCharacter,
}

/// Why a string is not a `ref` of stage1-spec §4.2 (`ref::parse_ref`); the typed handler maps
/// every variant to the single class `ref_invalid` (G1-S4).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Error)]
#[non_exhaustive]
pub enum RefError {
    /// Not one of the closed prefixes `scip:`, `local:`, `file:`.
    #[error("ref unknown prefix")]
    UnknownPrefix,
    /// A `local:` ref without the `:` that separates the path from the symbol.
    #[error("ref malformed")]
    Malformed,
    /// The path part failed the repository-relative path rule.
    #[error("ref path: {0}")]
    Path(#[from] PathError),
    /// The SCIP part failed the symbol grammar.
    #[error("ref symbol: {0}")]
    Symbol(#[from] SymbolError),
}

/// Why a reader query failed (`CodeGraphReader`).
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum ReadError {
    /// More than one non-external `kind = 'symbol'` row shares the key (stage1-spec §4.2).
    #[error("ambiguous symbol")]
    Ambiguous,
    /// A column holds a value outside its closed set (the snapshot is not one this reader wrote).
    #[error("snapshot malformed: {column}")]
    Malformed {
        /// The column whose value was refused.
        column: &'static str,
    },
    /// A request argument is outside its bound (`depth` above `Limits::depth_max`).
    #[error("argument out of range: {argument}")]
    OutOfRange {
        /// The argument's name.
        argument: &'static str,
    },
    /// SQLite failed; the driver error is behind the redacting holder.
    #[error("sqlite failed")]
    Sql(#[source] BackendSource),
    /// The code view is not live in the project database (never imported, or dropped).
    #[error("code view unavailable")]
    Unavailable,
    /// The view's meta names a schema newer than this reader reads (positive evidence only).
    #[error("code view written by a newer schema")]
    TooNew,
    /// The store refused or failed a named statement.
    #[error("store refused the statement")]
    Store(#[source] kaban_core::StoreError),
}

impl From<rusqlite::Error> for ReadError {
    fn from(e: rusqlite::Error) -> Self {
        Self::Sql(BackendSource::new(e))
    }
}

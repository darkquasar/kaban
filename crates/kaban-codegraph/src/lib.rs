//! kaban v4 code graph (stage1-spec §3; stage1-plan GM2): the SCIP symbol grammar and the
//! discriminated `ref` parse (G1-S4), the repository identity walk, the reader contract and the
//! resolution trait the engine reads a commit's code graph through (cg-join-v1 §4, §6). The
//! graph itself lives in the project database (spec 11 T16); its vocabulary is `kaban-core`'s,
//! re-exported here under the reader's names.
//!
//! This crate spawns nothing (G1-S3) and depends on `kaban-core` and `rusqlite` only, never on
//! `kaban-policy`, `kaban-store-sqlite` or `kaban-api` (G1-E3, cg-join-v1 §2).
//!
//! ```text
//!   symbol.rs (grammar) <== ref.rs (discriminated parse)      error.rs (closed classes)
//!   identity.rs (handle walk, (dev, ino, btime), root commits, repo_id HMAC; CG4.1, G1-S6)
//!   reader.rs (trait, NodeRow, Policy)  limits.rs
//!   queries/ (SqliteCodeReader: the named statements at a code view over GraphStore::query)
//!   provider.rs (SnapshotProvider, Resolved, HeadInput, SnapshotRef, NoSnapshot, HeadCache)
//! ```

pub mod error;
pub mod identity;
pub mod limits;
pub mod provider;
pub mod queries;
pub mod reader;
pub mod r#ref;
pub mod symbol;

pub use error::{PathError, ReadError, RefError, SymbolError};
pub use identity::{
    CommonDirHandle, DirHandle, FsIdentity, IdentityError, RepoIdKey, RepoIdentity, fs_identity,
    repo_id, resolve_common_dir, root_commits, walk, worktree_reciprocal,
};
pub use kaban_core::{
    CodeKind as NodeKind, CodeRange as Range, CodeRel as EdgeType, ROLE_DEFINITION, ROLE_TEST,
    SCIP_KIND_NAMES,
};
pub use limits::{Depth, Limits};
pub use provider::{
    HeadCache, HeadInput, IsolationTier, NoSnapshot, Resolved, SnapshotProvider, SnapshotRef,
};
pub use queries::SqliteCodeReader;
pub use reader::{
    CodeGraphReader, FileId, How, Meta, NodeId, NodeRow, Policy, RowId, reader_policy_flag,
};
pub use r#ref::{Ref, check_repo_relative_path, parse_ref};
pub use symbol::{Descriptor, Symbol, format, name, normalise_version, parent, parse};

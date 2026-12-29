//! kaban memory core: the labelled-property-graph model, the [`GraphStore`] portability seam
//! (an umbrella over the role traits [`MemoryStore`], [`SchemaStore`], [`SessionStore`],
//! [`ChangeLogStore`], [`LeaseStore`] and [`IngestStore`]), the
//! [`Sink`] seam over the `ChangeLog`, id/time helpers and the store error type.
//!
//! Everything above this crate (policy, service layer, adapters) speaks in nodes, typed edges,
//! labels and traversals, never SQL. `kaban-storage-engine` is the first implementation; a
//! Cypher-capable engine would implement the same trait.

// Modules are private; the supported surface is the flat re-export list below
// (`proj-pub-use-reexport`, review R0-7).
mod artifact;
mod audit;
mod canon;
mod changelog;
pub mod config;
mod error;
pub mod git;
pub mod ident;
mod ids;
mod lease;
mod lifecycle;
mod model;
pub mod ontology;
/// The one-shot process runner (stage1-plan CG1.1): public as a module so the spawn lint can
/// name `kaban_core::process` and so `Exec`, `EnvAllowlist`, `Monitor` keep their own namespace.
pub mod process;
pub mod query_budget;
mod sink;
mod store;
pub mod text_index;
mod validator;
mod view;

pub use artifact::{
    ArtifactDiagnostics, ArtifactKey, ArtifactSource, BuiltinProducer, DerivedArtifact,
    GazetteerClaimSet, SourceRev, artifact_key,
};
pub use audit::{Actor, ActorId, Durability, InvalidActorId, WorkspaceId, WriteCtx};
// canonical JSON, `props_schema` validator subset (engine-plan E1.1)
pub use canon::canonical_json;
pub use error::{BackendSource, Result, StoreError};
pub use ids::{InvalidNodeId, NodeId, new_id, now_iso};
pub use lease::Lease;
// `RuleSet` (engine-plan E1.4): the live EN-F4 ontology rules read from the loaded files
pub use lifecycle::{
    INGEST_OWNER, InvalidTransition, LIFECYCLE_RELS, Lifecycle, ReactivateRefusal, RuleSet,
    StoreScope, is_lifecycle_rel, lifecycle_transition, reconciliation_transition,
};
pub use model::{
    BatchReport, BodyLocation, CodeEdge, CodeKind, CodeLayerInput, CodeNode, CodeOccurrence,
    CodeRange, CodeRef, CodeRefFilter, CodeRel, ConventionProps, DecisionProps, Edge, EdgeDiff,
    EdgeFilter, EdgeRescanAction, Evidence, FailureProps, ForgetMode, ForgetOutcome, Hit,
    IndexMeta, LinkReq, Location, NewNode, Node, Op, OpOutcome, OutcomeKind, ROLE_DEFINITION,
    ROLE_TEST, RecallMode, RecallQuery, RedactedStrings, RememberOutcome, RescanAction,
    RescanCursor, RescanJudge, RescanReport, SCIP_KIND_NAMES, SqlValue, TraverseDirection,
    TraverseQuery, TraverseResult, TypeDeclaration, TypeDef, WorkspaceFilter, WriteBatch,
};
// view names and commit ids (spec 11 T5)
pub use validator::{
    Error as PropsError, Keyword, Schema, SchemaError, ValidatorLimits, first_error_text, validate,
};
pub use view::{CommitSha, InvalidCommitSha, InvalidViewName, ViewName};
// hook session scratch, briefing and failure pairing (core-plan C4.3/C4.4; M4-12 to M4-17)
pub use model::{
    EvidenceRun, FailurePatch, PendingFailuresQuery, PendingScope, SessionEdit, SessionEditKind,
};
// typed edge owners (EN-E4) and the producer vocabulary moved out of reconciliation
pub use model::{ExtractorKind, Fixed, FixedError, Method, Producer};
// ontologies as data (engine-plan E1.2)
pub use ontology::{
    KindName, NamespaceSet, Ns, ONTOLOGY_ERROR_TEXTS, Ontology, OntologyError, OntologyFile,
    Qualified, RelName, resolve, split_stored, stored_name,
};
// the one normalisation contract before registry lookups (E1.9a RE3-2)
pub use ontology::resolve::normalise_stored;
// the `ChangeLog` and its sinks (engine-plan E2.0; EN-E10b)
pub use changelog::{Change, ChangeEntity, ChangeOp};
pub use sink::{Ack, Sink, SinkId, SinkReport, run_sink};

/// The shipped ontologies (engine-spec §3.1, EN-F2, EN-N1; engine-plan E1.3), embedded in the
/// binary as strings and loaded first by every store and registry: `kaban-core.yaml`
/// (namespace `core`) and `adr.yaml` (namespace `adr`). The files are the source of truth for
/// the builtin `schema_type` seed rows (OWN-38); the store derives them from [`shipped::resolved`].
pub mod shipped {
    use crate::ontology::{NamespaceSet, Ontology, OntologyError, OntologyFile, resolve};

    /// `kaban-core.yaml`: the `core` namespace.
    pub const KABAN_CORE_YAML: &str = include_str!("../ontology/kaban-core.yaml");
    /// `adr.yaml`: the `adr` namespace (extends `core`).
    pub const ADR_YAML: &str = include_str!("../ontology/adr.yaml");
    /// `code.yaml`: the `code` namespace (extends `core`): the code graph's rows and relations.
    pub const CODE_YAML: &str = include_str!("../ontology/code.yaml");
    /// `git.yaml`: the `git` namespace (extends `core`): the git history producer's rows.
    pub const GIT_YAML: &str = include_str!("../ontology/git.yaml");
    /// The meta-schema every ontology file is validated against (EN-F1).
    pub const META_SCHEMA_YAML: &str = crate::ontology::meta::META_SCHEMA_YAML;
    /// The shipped files in load order, with the name each is known by.
    pub const FILES: [(&str, &str); 4] = [
        ("kaban-core.yaml", KABAN_CORE_YAML),
        ("adr.yaml", ADR_YAML),
        ("code.yaml", CODE_YAML),
        ("git.yaml", GIT_YAML),
    ];

    /// The shipped files parsed, in load order.
    ///
    /// # Errors
    /// Never for the shipped bytes (a test asserts it); the type is kept so a caller does not
    /// unwrap.
    pub fn files() -> Result<Vec<OntologyFile>, OntologyError> {
        FILES
            .iter()
            .map(|(_, text)| OntologyFile::from_yaml(text))
            .collect()
    }

    /// The shipped files resolved into one ontology (no other namespace loaded).
    ///
    /// # Errors
    /// As [`files`]; never for the shipped bytes.
    pub fn resolved() -> Result<Ontology, OntologyError> {
        resolve(&files()?, &NamespaceSet::new())
    }
}
#[allow(deprecated)] // the EN-E10b alias, re-exported for one minor version (removed in 3.2)
pub use store::OutboxStore;
pub use store::{
    ChangeLogStore, GraphStore, IngestStore, LeaseStore, MemoryStore, QueryExecution, QueryLimits,
    RowSet, SchemaStore, SessionStore, Statement,
};
pub use store::{
    DatabaseFileModes, DocumentIndexSummary, FailedDocumentRow, MaintenanceOutcome,
    StoreCapabilities,
};
pub use store::{
    IngestJob, InvalidJobId, JobClaimRequest, JobFinishOutcome, JobFinishRequest,
    JobFinishStateUpdate, JobId, JobLease, JobOpenRequest, JobStatus, JobSubmitContract,
    JobSubmitReceipt, JobSubmitRequest, JobSubmitStateUpdate, PendingJob,
};
// the CG-JOIN v1 anchor predicates (engine-plan E2.6; cg-join-v1 §3)
pub use store::AnchorPredicates;

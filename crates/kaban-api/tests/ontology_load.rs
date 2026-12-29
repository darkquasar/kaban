//! Ontology loading at the seam (engine-spec §3.1, EN-F2, EN-S7, EN-S8, EN-N1; engine-plan
//! E1.3): the shipped files reproduce today's builtin `schema_type` rows byte for byte and
//! `schema_describe` exposes their namespace; `OntologyRegistry::load_file` stores a user
//! namespace under `ns:Kind` names, records `index_meta` hashes, is idempotent, refuses builtin
//! redefinitions, gates every string as content and fails closed on a containment escape.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)] // test code: failures are the assertion

mod common;

use kaban_api::{ApiConfig, KabanApi};
use kaban_core::{
    IngestStore, MemoryStore, NewNode, NodeId, Op, SchemaStore, SqlValue, TypeDef, WriteBatch,
};
use kaban_policy::Policy;
use kaban_storage_engine::SqliteStore;
use std::sync::Arc;

/// The builtin `schema_type` rows exactly as `schema.rs` `SEED_LABELS` seeded them before E1.3
/// (`b5fadd4`): `(name, description)`, every other column at its default.
const TODAYS_LABELS: [(&str, &str); 14] = [
    (
        "Fact",
        "A verified statement about the world, code or project.",
    ),
    ("Idea", "A proposal or hypothesis not yet acted upon."),
    (
        "Failure",
        "Something that went wrong: a bug, outage, failed approach.",
    ),
    (
        "Improvement",
        "A change that made something better, or a fix.",
    ),
    ("Decision", "A choice made, with its rationale."),
    ("Insight", "A derived reflection or lesson learned."),
    (
        "Entity",
        "A named thing: project, file, symbol, service, person.",
    ),
    (
        "Episode",
        "A sanitized source interaction or event used as provenance.",
    ),
    (
        "Convention",
        "A rule the project follows, with its rationale.",
    ),
    (
        "CodeRef",
        "A pointer to code: repo, commit, path, symbol, line.",
    ),
    ("Document", "An ingested document (docs-ingest)."),
    ("Section", "A section of an ingested document."),
    ("Chunk", "A retrievable chunk of a section."),
    ("Tag", "A tag node for TAGGED edges."),
];

/// `SEED_RELS` before E1.3, the same way.
const TODAYS_RELS: [(&str, &str); 15] = [
    ("RELATES_TO", "Generic association."),
    ("ABOUT", "Memory is about an Entity."),
    ("PART_OF", "Containment / membership."),
    ("DERIVED_FROM", "Derived from a source memory or episode."),
    ("CAUSED_BY", "Failure was caused by the target."),
    ("FIXED_BY", "Failure was fixed by the target."),
    ("SUPERSEDES", "Newer memory replaces the older one."),
    ("CONTRADICTS", "Two memories conflict."),
    ("INVALIDATES", "Source shows the target is no longer valid."),
    ("DEPENDS_ON", "Dependency."),
    ("MENTIONS", "Mentions an entity."),
    ("EVIDENCE_FOR", "Supports the target claim."),
    ("NEXT", "Reading order between sections or chunks."),
    ("LINKS_TO", "A document links to another document."),
    ("TAGGED", "Tagged with a Tag node."),
];

/// Namespace membership of the shipped names (engine-spec §3.1 "Qualified and stored names").
const CORE_NAMES: [&str; 15] = [
    "Document",
    "Section",
    "Chunk",
    "Entity",
    "CodeRef",
    "Tag",
    "MENTIONS",
    "ABOUT",
    "EVIDENCE_FOR",
    "DERIVED_FROM",
    "PART_OF",
    "NEXT",
    "LINKS_TO",
    "TAGGED",
    "RELATES_TO",
];

fn api_over(store: &Arc<SqliteStore>) -> KabanApi {
    KabanApi::with_config(
        Arc::clone(store) as Arc<dyn kaban_core::GraphStore>,
        Policy::empty(),
        store.signer(),
        ApiConfig::default(),
    )
}

/// A seeded row as `schema_describe` must render it: today's columns untouched, `ns` added.
fn expected(kind: &str, name: &str, description: &str) -> TypeDef {
    let ns = if CORE_NAMES.contains(&name) {
        "core"
    } else {
        "adr"
    };
    TypeDef {
        kind: kind.into(),
        name: name.into(),
        ns: Some(ns.into()),
        description: description.into(),
        from_kinds: vec![],
        to_kinds: vec![],
        directed: true,
        props_schema: None,
        builtin: true,
        declaration: kaban_core::TypeDeclaration::default(),
    }
}

fn key(d: &TypeDef) -> (String, String) {
    (d.kind.clone(), d.name.clone())
}

/// The identity columns of a seed row (`kind`, `name`, `ns`, `description`, `builtin`); the
/// declared columns (`from_kinds`, `to_kinds`, `directed`, `props_schema`, the JSON
/// declaration) are the shipped files' since E1.8 (E1.7 R1/R2) and are asserted separately.
fn identity(d: &TypeDef) -> String {
    format!(
        "{} {} {:?} {:?} builtin={}",
        d.kind, d.name, d.ns, d.description, d.builtin
    )
}

fn assert_same(actual: &[TypeDef], expected: &[TypeDef]) {
    let mut actual: Vec<&TypeDef> = actual.iter().collect();
    let mut expected: Vec<&TypeDef> = expected.iter().collect();
    actual.sort_by_key(|d| key(d));
    expected.sort_by_key(|d| key(d));
    let actual: Vec<String> = actual.iter().map(|d| identity(d)).collect();
    let expected: Vec<String> = expected.iter().map(|d| identity(d)).collect();
    assert_eq!(actual, expected);
}

/// EN-F4 byte-identical behaviour (engine-spec §3.1): a fresh store seeded from the shipped
/// `kaban-core.yaml` and `adr.yaml` holds exactly the 14 labels and 16 rels `SEED_LABELS` /
/// `SEED_RELS` held before, with the same names and descriptions and the other columns at their
/// defaults; `schema_describe` adds only `ns` (`core` or `adr` by the spec's membership lists).
#[test]
fn the_shipped_files_reproduce_todays_seed_rows_and_schema_describe_adds_only_ns() {
    let store = Arc::new(SqliteStore::open_memory().unwrap());
    let api = api_over(&store);

    let described = api.schema_describe().unwrap();

    let labels: Vec<TypeDef> = TODAYS_LABELS
        .iter()
        .map(|(n, d)| expected("label", n, d))
        .collect();
    let rels: Vec<TypeDef> = TODAYS_RELS
        .iter()
        .map(|(n, d)| expected("rel", n, d))
        .collect();
    // the `code` (spec 11 T16) and `git` (T19) namespaces ship after these seed rows: their
    // rows are their own
    let seeded = |defs: &[TypeDef]| -> Vec<TypeDef> {
        defs.iter()
            .filter(|d| !matches!(d.ns.as_deref(), Some("code" | "git")))
            .cloned()
            .collect()
    };
    assert_same(&seeded(&described.labels), &labels);
    assert_same(&seeded(&described.relationships), &rels);
    // E1.8 (E1.7 R1/R2): the declared columns are the shipped files' values, not the seed
    // placeholders; the `core` rels and the ungoverned kinds declare nothing
    let rel = |name: &str| {
        described
            .relationships
            .iter()
            .find(|d| d.name == name)
            .unwrap()
    };
    assert_eq!(rel("SUPERSEDES").from_kinds, vec!["Decision".to_owned()]);
    assert!(rel("RELATES_TO").from_kinds.is_empty() && rel("RELATES_TO").to_kinds.is_empty());
    assert!(!rel("CONTRADICTS").directed);
    let label = |name: &str| described.labels.iter().find(|d| d.name == name).unwrap();
    assert!(label("Decision").props_schema.is_some());
    assert!(label("Decision").declaration.rules.is_some());
    assert!(label("Fact").declaration.rules.is_none());
    assert!(
        seeded(&described.relationships)
            .iter()
            .all(|d| d.declaration == kaban_core::TypeDeclaration::default())
    );
    // the raw store rows carry their namespace, persisted since 0004 (E1.7): the stored
    // name is bare in the table and `ns` is read from the column
    let raw = store.schema().unwrap();
    // core and adr (29), code (3 kinds, 7 rels), git (2 kinds, 4 rels)
    assert_eq!(raw.len(), 45);
    assert!(raw.iter().all(|d| d.ns.is_some() && d.builtin));
}

/// EN-N1: the three embedded strings total at most 20 KiB.
#[test]
fn test_ontology_bytes() {
    let total = kaban_core::shipped::META_SCHEMA_YAML.len()
        + kaban_core::shipped::KABAN_CORE_YAML.len()
        + kaban_core::shipped::ADR_YAML.len();
    assert!(
        total <= 20 * 1024,
        "embedded ontology strings: {total} bytes"
    );
    assert!(
        kaban_core::shipped::resolved().is_ok(),
        "the shipped files resolve"
    );
}

/// A reject-class canary (the builtin `aws-access-key-id` rule) that must never be stored.
const SECRET_CANARY: &str = "AKIAQWERTYUIOPASDFGH";

/// A file-backed repository scratch: `<root>/.kaban/ontology/`, a store and an API whose
/// containment root is `root`.
struct Repo {
    scratch: common::Scratch,
    store: Arc<SqliteStore>,
    api: KabanApi,
    registry: kaban_api::OntologyRegistry,
}

impl Repo {
    fn new(name: &str) -> Self {
        Self::with_catalog(name, kaban_core::config::CatalogCfg::default())
    }

    fn with_catalog(name: &str, catalog: kaban_core::config::CatalogCfg) -> Self {
        let scratch = common::Scratch::new("kaban-ontology", name);
        std::fs::create_dir_all(scratch.0.join(".kaban/ontology")).unwrap();
        let store = Arc::new(
            SqliteStore::open(&scratch.db(), &scratch.keys())
                .unwrap()
                .with_catalog_config(catalog)
                .unwrap(),
        );
        let api = api_over(&store);
        let registry = kaban_api::OntologyRegistry::new(Some(scratch.0.clone())).unwrap();
        Self {
            scratch,
            store,
            api,
            registry,
        }
    }

    fn root(&self) -> &std::path::Path {
        &self.scratch.0
    }

    fn write(&self, name: &str, text: &str) -> std::path::PathBuf {
        let path = self.root().join(".kaban/ontology").join(name);
        std::fs::write(&path, text).unwrap();
        path
    }

    fn meta(&self, key: &str) -> Option<String> {
        kaban_core::IngestStore::index_meta(&*self.store)
            .unwrap()
            .get(key)
            .map(str::to_owned)
    }

    fn changes_len(&self) -> usize {
        kaban_core::ChangeLogStore::changes_read(&*self.store, 0, 10_000)
            .unwrap()
            .len()
    }

    /// Every byte of the database and its WAL and shared-memory sides (what a leak would land
    /// in), as one lossy string.
    fn disk_bytes(&self) -> String {
        let mut all = Vec::new();
        for suffix in ["", "-wal", "-shm"] {
            let mut name = self.scratch.db().into_os_string();
            name.push(suffix);
            if let Ok(bytes) = std::fs::read(&name) {
                all.extend(bytes);
            }
        }
        String::from_utf8_lossy(&all).into_owned()
    }
}

/// The shipped `adr.yaml` renamed to namespace `incidents` (the plan's fixture): the same eight
/// kinds and six rels, the `Labelled` mixin and Decision's EN-F3a schema. Every bare
/// reference is qualified with `incidents:` because a bare name declared both here and in
/// `adr` is `ambiguous_kind` by engine-spec §3.1 (no owning-namespace exception; E1.3a).
const INCIDENTS_YAML: &str = r#"ontology: incidents
version: 1
extends: [core]
mixins:
  Labelled: {rules: {display: {label: Record, plural: Records}}}
kinds:
  Fact: {description: "A verified statement.", props_schema: {type: object}}
  Idea: {description: "A proposal.", props_schema: {type: object}}
  Insight: {description: "A lesson learned.", props_schema: {type: object}}
  Improvement: {description: "A fix.", props_schema: {type: object}}
  Episode: {description: "Provenance.", props_schema: {type: object}}
  Decision:
    description: "A choice made, with its rationale."
    props_schema: {"type": "object", "additionalProperties": false, "required": ["rationale"], "properties": {"decision": {"type": "string"}, "rationale": {"type": "string", "minLength": 1}}}
    rules: {display: {label: Decision, plural: Decisions}, dedup: title+scope}
    rank: {boost: 1.2, expand_rels: [CAUSED_BY, FIXED_BY, SUPERSEDES], expand_depth: 2}
    fts_fields: [props.rationale]
  Convention:
    description: "A rule the project follows."
    props_schema: {type: object, additionalProperties: false, properties: {rule: {type: string}}}
    rules: {display: {label: Convention, plural: Conventions}, dedup: title+scope}
  Failure:
    description: "Something that went wrong."
    mixins: [incidents:Labelled]
    props_schema: {type: object, additionalProperties: false, properties: {error_text: {type: string}}}
rels:
  SUPERSEDES: {from: [incidents:Decision], to: [incidents:Decision], directed: true, description: "Newer replaces older.", on_link: archive_target}
  CONTRADICTS: {from: [], to: [], directed: false, description: "Two memories conflict."}
  INVALIDATES: {from: [], to: [], directed: true, description: "Target no longer valid."}
  DEPENDS_ON: {from: [], to: [], directed: true, description: "Dependency."}
  CAUSED_BY: {from: [incidents:Failure], to: [], directed: true, description: "Caused by the target."}
  FIXED_BY: {from: [incidents:Failure], to: [], directed: true, description: "Fixed by the target."}
source_types: {adr: {kinds: [incidents:Decision, incidents:Fact], paths: ["docs/adr/**"]}}
default_kind: incidents:Fact
"#;

fn incidents_yaml() -> String {
    INCIDENTS_YAML.to_owned()
}

#[test]
#[expect(
    clippy::print_stderr,
    reason = "record observed extent states and independently checked public query results"
)]
fn the_work_file_loads_typed_columns_and_rollups_under_the_qualified_label() {
    let repo = Repo::with_catalog(
        "typed-work",
        kaban_core::config::CatalogCfg {
            seal_ops: kaban_core::config::SealOps {
                text: 1,
                graph: 1,
                ..Default::default()
            },
            fold_depth: 1,
            ..Default::default()
        },
    );
    let file = repo.write(
        "work.yaml",
        include_str!("../../kaban-core/fixtures/ontology/work.yaml"),
    );
    repo.registry.load_file(&repo.api, &file).unwrap();
    let task = repo
        .api
        .schema_describe()
        .unwrap()
        .labels
        .into_iter()
        .find(|label| label.name == "work:Task")
        .unwrap();
    let task = serde_json::to_value(task).unwrap();
    assert_eq!(task["columns"][0]["name"], "state");
    assert_eq!(task["rollups"][0]["name"], "tasks_by_state");
    let epics: Vec<_> = (0..50).map(|_| NodeId::new()).collect();
    let tasks: Vec<_> = (0..1000).map(|_| NodeId::new()).collect();
    let initial = extent_counts(&repo);
    write(
        &repo,
        vec![record(&NodeId::new(), "Entity", serde_json::json!({}))],
    );
    let core = extent_counts(&repo);
    let core_classes = staged_classes(&initial, &core);
    assert_eq!(
        core_classes,
        ["graph_layer".to_owned(), "text_tier".to_owned()]
    );
    for half in epics.chunks(25) {
        write(
            &repo,
            half.iter()
                .map(|id| record(id, "work:Epic", serde_json::json!({})))
                .collect(),
        );
    }
    let epic_counts = extent_counts(&repo);
    assert_eq!(staged_classes(&core, &epic_counts), core_classes);
    let mut ops = Vec::new();
    for (i, id) in tasks.iter().enumerate() {
        let state = if i % 4 == 0 { "done" } else { "open" };
        ops.push(record(
            id,
            "work:Task",
            serde_json::json!({"output":format!("taskmarker{i}"),"state":state}),
        ));
        ops.push(Op::UpsertEdge {
            src: id.clone(),
            dst: epics[i % epics.len()].clone(),
            rel: "work:PART_OF".into(),
            props: None,
        });
        if ops.len() == 1_000 {
            write(&repo, std::mem::take(&mut ops));
        }
    }
    assert_eq!(
        staged_classes(&epic_counts, &extent_counts(&repo)),
        core_classes
    );
    // The fixture's PART_OF points from the task to its epic. A distinct, outgoing
    // edge from that epic returns the marker task's public identity through expansion.
    let marker = 719;
    let epic = &epics[marker % epics.len()];
    write(
        &repo,
        vec![Op::UpsertEdge {
            src: epic.clone(),
            dst: tasks[marker].clone(),
            rel: "RELATES_TO".into(),
            props: None,
        }],
    );
    let mut missing = Vec::new();
    for stage in ["sediment", "sealed", "folded"] {
        match stage {
            "sealed" => assert_work_compaction(&repo, kaban_storage_engine::WorkKind::Seal),
            "folded" => {
                // A fold needs a second sealed extent. These two independent core writes
                // add two text packs and graph operations without changing the work corpus.
                for _ in 0..2 {
                    write(
                        &repo,
                        vec![record(&NodeId::new(), "Entity", serde_json::json!({}))],
                    );
                }
                assert_work_compaction(&repo, kaban_storage_engine::WorkKind::Seal);
                let second = extent_counts(&repo);
                for class in &core_classes {
                    assert_eq!(second[class], (0, 2), "{class} before fold");
                }
                assert_work_compaction(&repo, kaban_storage_engine::WorkKind::Fold);
            }
            _ => {}
        }
        let counts = extent_counts(&repo);
        for class in &core_classes {
            let (pending, live) = counts[class];
            if stage == "sediment" {
                assert!(pending > 0 && live == 0, "{stage} {class}: {counts:?}");
            } else {
                assert_eq!((pending, live), (0, 1), "{stage} {class}");
            }
        }
        eprintln!("{stage} (pending,live): {counts:?}");
        for (group, expected) in [("done", 250), ("open", 750)] {
            assert_count(
                &repo,
                "work:Task",
                "state",
                group,
                "tasks_by_state",
                expected,
            );
        }
        for (i, epic) in epics.iter().enumerate() {
            let linked = repo
                .store
                .traverse(&kaban_core::TraverseQuery {
                    start_ids: vec![epic.clone()],
                    rels: vec!["work:PART_OF".into()],
                    ..Default::default()
                })
                .unwrap()
                .edges;
            let actual = linked
                .into_iter()
                .map(|edge| edge.src)
                .collect::<std::collections::BTreeSet<_>>();
            let expected = tasks
                .iter()
                .skip(i)
                .step_by(epics.len())
                .map(ToString::to_string)
                .collect();
            assert_eq!(actual, expected);
        }
        assert_search(&repo.store, "taskmarker719", &tasks[marker]);
        let public = |sql: &str, params: Vec<SqlValue>| {
            repo.store.query(
                &kaban_core::Statement {
                    sql: sql.into(),
                    view: kaban_core::ViewName::Main,
                    params,
                },
                &kaban_core::QueryLimits {
                    rows: 1500,
                    ..Default::default()
                },
            )
        };
        let target = SqlValue::Text(tasks[marker].to_string());
        let parent = SqlValue::Text(epic.to_string());
        let joined = public(
            "SELECT s.id,p.id,c.id FROM search(?1,1) s
            JOIN expand(s.id,'work:PART_OF',1,1) p JOIN expand(p.id,'RELATES_TO',1,1) c
            WHERE p.kind='node' AND c.kind='node'",
            vec![SqlValue::Text("taskmarker719".into())],
        )
        .unwrap();
        assert_eq!(
            joined.rows,
            vec![vec![target.clone(), parent.clone(), target.clone()]],
            "{stage}"
        );
        assert!(!joined.truncated);
        eprintln!(
            "{stage} public search/task -> PART_OF/epic -> RELATES_TO/task matched all three IDs"
        );
        for (subject, result, expected) in [
            (
                "rollup",
                public(
                    "SELECT state,value FROM rollup_tasks_by_state ORDER BY state",
                    vec![],
                ),
                vec![
                    vec![SqlValue::Text("done".into()), SqlValue::Integer(250)],
                    vec![SqlValue::Text("open".into()), SqlValue::Integer(750)],
                ],
            ),
            (
                "canonical edge endpoints",
                public(
                    "SELECT src,dst FROM edges WHERE rel='work:PART_OF' AND src=?1",
                    vec![target.clone()],
                ),
                vec![vec![target.clone(), parent.clone()]],
            ),
            (
                "declared relationship",
                public(
                    "SELECT dst FROM \"work:PART_OF\" WHERE src=?1",
                    vec![target.clone()],
                ),
                vec![vec![parent.clone()]],
            ),
            (
                "declared task",
                public(
                    "SELECT id,state FROM \"work:Task\" WHERE id=?1",
                    vec![target.clone()],
                ),
                vec![vec![target, SqlValue::Text("open".into())]],
            ),
            (
                "declared epic",
                public(
                    "SELECT id FROM \"work:Epic\" WHERE id=?1",
                    vec![parent.clone()],
                ),
                vec![vec![parent]],
            ),
        ] {
            match result {
                Ok(set) => {
                    assert_eq!(set.rows, expected, "{stage} {subject}");
                    assert!(!set.truncated);
                }
                Err(e) => missing.push(format!("{stage} {subject}: {e}")),
            }
        }
        match public("SELECT * FROM model()", vec![]) {
            Ok(set) => {
                assert!(!set.truncated);
                for (view, column) in [
                    ("work:Epic", "id"),
                    ("work:Task", "state"),
                    ("rollup_tasks_by_state", "value"),
                ] {
                    assert!(
                        set.rows.iter().any(|row| [view, column]
                            .into_iter()
                            .all(|s| row.contains(&SqlValue::Text(s.into())))),
                        "{stage}: {view}.{column}"
                    );
                }
            }
            Err(e) => missing.push(format!("{stage} model(): {e}")),
        }
    }
    assert_eq!(
        missing,
        Vec::<String>::new(),
        "admitted ontology query surface"
    );
}

#[test]
fn a_mixin_cannot_declare_label_local_columns_or_rollups() {
    let repo = Repo::new("mixin-declarations");
    for field in [
        "columns: [{name: cost, ty: real}]",
        "rollups: [{name: calls, label: 'work:Task', group_by: [], op: count}]",
    ] {
        let text = format!(
            "ontology: work\nversion: 1\nmixins:\n  Measured:\n    {field}\nkinds:\n  Task: {{description: task, mixins: [Measured]}}\nrels: {{}}\n"
        );
        let path = repo.write("work.yaml", &text);
        let err = repo.registry.load_file(&repo.api, &path).unwrap_err();
        assert_eq!(err.to_string(), "ontology_conflict");
        assert!(
            !repo
                .store
                .schema()
                .unwrap()
                .iter()
                .any(|d| d.name == "work:Task")
        );
    }
}

#[test]
fn model_maps_colliding_sql_names_and_records_per_commit_relationships() {
    let repo = Repo::new("query-model-names");
    let path = repo.write(
        "scoped.yaml",
        r"ontology: scoped
version: 1
extends: [core]
kinds: {}
rels:
  HISTORY: {from: [], to: [], directed: true, description: commit history, per_commit: true}
  MEASURED:
    from: []
    to: []
    directed: true
    props_schema: {type: object, properties: {weight: {type: integer}}}
",
    );
    repo.registry.load_file(&repo.api, &path).unwrap();
    let prototype = repo
        .store
        .schema()
        .unwrap()
        .into_iter()
        .find(|d| d.name == "Entity")
        .unwrap();
    for name in ["Nodes", "Topic", "TOPIC"] {
        let mut def = prototype.clone();
        def.name = name.into();
        def.ns = None;
        def.builtin = false;
        def.description = "synthetic label".into();
        def.declaration = kaban_core::TypeDeclaration::default();
        if name == "Nodes" {
            def.declaration.columns = serde_json::from_value(
                serde_json::json!([{"name":"weight","ty":"integer"},{"name":"value","ty":"text"}]),
            )
            .unwrap();
            def.declaration.rollups = serde_json::from_value(serde_json::json!([
                {"name":"weight_counts","label":"Nodes","op":"count","group_by":["value","weight"]}
            ]))
            .unwrap();
        }
        repo.store.schema_extend(def).unwrap();
    }
    let query = |sql: &str, params: Vec<SqlValue>| {
        repo.store.query(
            &kaban_core::Statement {
                sql: sql.into(),
                params,
                view: kaban_core::ViewName::Main,
            },
            &kaban_core::QueryLimits::default(),
        )
    };
    let mut aliases = std::collections::BTreeSet::new();
    for name in ["Nodes", "Topic", "TOPIC"] {
        let id = NodeId::new();
        write(
            &repo,
            vec![record(&id, name, serde_json::json!({"weight":37}))],
        );
        let params = vec![SqlValue::Text(name.into())];
        let metadata = query(
            "SELECT sql_name FROM model()
                            WHERE kind='label' AND declared_name=?1 AND column_name='id'",
            params,
        )
        .unwrap();
        let [row] = metadata.rows.as_slice() else {
            panic!("missing {name} mapping: {metadata:?}")
        };
        let [SqlValue::Text(sql_name)] = row.as_slice() else {
            panic!("invalid name mapping")
        };
        assert!(aliases.insert(sql_name.to_ascii_lowercase()));
        assert!(!sql_name.eq_ignore_ascii_case("nodes"));
        let projection = if name == "Nodes" { "id,weight" } else { "id" };
        let result = query(
            &format!(
                "SELECT {projection} FROM \"{}\"",
                sql_name.replace('"', "\"\"")
            ),
            vec![],
        )
        .unwrap();
        let mut expected = vec![SqlValue::Text(id.to_string())];
        if name == "Nodes" {
            expected.push(SqlValue::Integer(37));
        }
        assert_eq!(result.rows, vec![expected]);
        assert_eq!(
            query(
                "SELECT label FROM nodes WHERE id=?1",
                vec![SqlValue::Text(id.to_string())]
            )
            .unwrap()
            .rows,
            vec![vec![SqlValue::Text(name.into())]]
        );
    }
    let groups = query(
        "SELECT sql_column FROM model() WHERE sql_name='rollup_weight_counts'
                      AND column_name='value' AND sql_column <> 'value'",
        vec![],
    )
    .unwrap();
    let [row] = groups.rows.as_slice() else {
        panic!("missing group column: {groups:?}")
    };
    let [SqlValue::Text(group)] = row.as_slice() else {
        panic!("invalid group column")
    };
    let sql = format!(
        "SELECT \"{}\",weight,value FROM rollup_weight_counts",
        group.replace('"', "\"\"")
    );
    assert_eq!(
        query(&sql, vec![]).unwrap().rows,
        vec![vec![
            SqlValue::Null,
            SqlValue::Integer(37),
            SqlValue::Integer(1)
        ]]
    );
    let (src, dst) = (NodeId::new(), NodeId::new());
    write(
        &repo,
        vec![
            record(&src, "Entity", serde_json::json!({})),
            record(&dst, "Entity", serde_json::json!({})),
            Op::UpsertEdge {
                src: src.clone(),
                dst: dst.clone(),
                rel: "scoped:MEASURED".into(),
                props: Some(serde_json::json!({"weight":41})),
            },
        ],
    );
    // a per-commit relation is never a row edge (spec 11 T16): it lives in code views only
    let history = repo.store.apply_batch(
        WriteBatch::new(
            kaban_core::WorkspaceId::default(),
            vec![Op::UpsertEdge {
                src: src.clone(),
                dst: dst.clone(),
                rel: "scoped:HISTORY".into(),
                props: None,
            }],
        ),
        &kaban_core::WriteCtx::new(kaban_core::WorkspaceId::default(), kaban_core::Actor::Agent),
    );
    assert!(
        matches!(
            &history,
            Err(kaban_core::StoreError::CodeRefused("per_commit_rel"))
        ),
        "{history:?}"
    );
    assert_eq!(
        query("SELECT src,dst,weight FROM \"scoped:MEASURED\"", vec![])
            .unwrap()
            .rows,
        vec![vec![
            SqlValue::Text(src.to_string()),
            SqlValue::Text(dst.to_string()),
            SqlValue::Integer(41)
        ]]
    );
    assert_eq!(
        query("SELECT rel FROM edges", vec![]).unwrap().rows,
        vec![vec![SqlValue::Text("scoped:MEASURED".into())]]
    );
    // Rows and graph agree at one view: a per-commit relation is reached at a code view only.
    let history_expand = query(
        "SELECT id FROM expand(?1,'scoped:HISTORY',1,10)",
        vec![SqlValue::Text(src.to_string())],
    );
    assert!(
        matches!(&history_expand, Err(kaban_core::StoreError::QueryRefused { reason, .. })
            if reason.contains("scoped:HISTORY") && reason.contains("code@")),
        "{history_expand:?}"
    );
    let arguments = query(
        "SELECT column_name FROM model() WHERE kind='function'
                         AND sql_name='search' AND role='argument' ORDER BY column_name",
        vec![],
    )
    .unwrap();
    assert_eq!(
        arguments.rows,
        vec![
            vec![SqlValue::Text("k".into())],
            vec![SqlValue::Text("q".into())]
        ]
    );
    let history = query(
        "SELECT per_commit,sql_name FROM model()
                       WHERE kind='rel' AND declared_name='scoped:HISTORY'",
        vec![],
    )
    .unwrap();
    assert_eq!(
        history.rows,
        vec![vec![SqlValue::Integer(1), SqlValue::Null]]
    );
    assert!(query("SELECT * FROM \"scoped:HISTORY\"", vec![]).is_err());
}

/// Class names map to (pending sediment rows, live extents).
fn extent_counts(repo: &Repo) -> std::collections::BTreeMap<String, (u64, u64)> {
    repo.store
        .catalog_status()
        .unwrap()
        .classes
        .into_iter()
        .map(|c| (c.class, (c.sediment_rows, c.live)))
        .collect()
}

fn staged_classes(
    before: &std::collections::BTreeMap<String, (u64, u64)>,
    after: &std::collections::BTreeMap<String, (u64, u64)>,
) -> Vec<String> {
    after
        .iter()
        .filter(|(name, (pending, _))| *pending > before.get(*name).map_or(0, |c| c.0))
        .map(|(name, _)| name.clone())
        .collect()
}

fn assert_work_compaction(repo: &Repo, kind: kaban_storage_engine::WorkKind) {
    let report = repo.store.compact().unwrap();
    for class in ["graph_layer", "text_tier"] {
        assert!(
            report
                .published
                .iter()
                .any(|unit| unit.class == class && unit.kind == kind),
            "expected {class} {kind:?}, got {report:?}"
        );
    }
}

fn record(id: &NodeId, kind: &str, props: serde_json::Value) -> Op {
    Op::UpsertNode {
        id: id.clone(),
        node: NewNode {
            kind: kind.into(),
            text: format!("Record {id}"),
            props: Some(props),
            ..Default::default()
        },
    }
}

fn write(repo: &Repo, ops: Vec<Op>) {
    repo.store
        .apply_batch(
            WriteBatch::new(kaban_core::WorkspaceId::default(), ops),
            &kaban_core::WriteCtx::new(
                kaban_core::WorkspaceId::default(),
                kaban_core::Actor::Agent,
            ),
        )
        .unwrap();
}

fn assert_count(repo: &Repo, label: &str, field: &str, group: &str, name: &str, expected: i64) {
    let raw = rusqlite::Connection::open(repo.scratch.db()).unwrap();
    let count = raw.query_row("SELECT count(*) FROM node WHERE kind=? AND lifecycle='active' AND json_extract(props,?)=?",
        rusqlite::params![label,format!("$.{field}"),group],|row| row.get::<_,i64>(0)).unwrap();
    assert_eq!(count, expected);
    assert_eq!(
        repo.store
            .rollup(name, &[SqlValue::Text(group.into())])
            .unwrap(),
        SqlValue::Integer(count)
    );
}

fn assert_search(store: &SqliteStore, term: &str, id: &NodeId) {
    let hits = store
        .recall(&kaban_core::RecallQuery {
            query: term.into(),
            ..Default::default()
        })
        .unwrap();
    assert!(
        hits.iter().any(|hit| hit.node.id == id.as_str()),
        "declared output field must be searchable for {term}"
    );
}

#[test]
fn schema_extend_registers_the_tool_call_columns_and_rollups() {
    let repo = Repo::new("typed-api");
    let request = serde_json::json!({
        "kind":"label", "name":"ToolCall", "description":"A tool invocation",
        "fts_fields":["props.output"],
        "columns":[{"name":"tool","ty":"text","indexed":true},{"name":"ms","ty":"integer"}],
        "rollups":[{"name":"calls_by_tool","label":"ToolCall","group_by":["tool"],"op":"count"}]
    });
    let result = repo
        .api
        .schema_extend(serde_json::from_value(request).unwrap())
        .unwrap();
    let result = serde_json::to_value(result).unwrap();
    assert_eq!(result["columns"][0]["name"], "tool");
    assert_eq!(result["rollups"][0]["name"], "calls_by_tool");
    let ids: Vec<_> = (0..100).map(|_| NodeId::new()).collect();
    let mut ops = Vec::new();
    for (i, id) in ids.iter().enumerate() {
        let tool = if i % 5 == 0 { "edit" } else { "read" };
        ops.push(record(
            id,
            "ToolCall",
            serde_json::json!({"tool":tool,"ms":i,"output":format!("toolmarker{i}")}),
        ));
        if i > 0 {
            ops.push(Op::UpsertEdge {
                src: id.clone(),
                dst: ids[i - 1].clone(),
                rel: "RELATES_TO".into(),
                props: None,
            });
        }
    }
    write(&repo, ops);
    assert_count(&repo, "ToolCall", "tool", "edit", "calls_by_tool", 20);
    assert_count(&repo, "ToolCall", "tool", "read", "calls_by_tool", 80);
    let last = repo.store.get(&ids[99], false).unwrap().unwrap();
    assert_eq!(last.props["ms"], 99);
    let edges = repo
        .store
        .traverse(&kaban_core::TraverseQuery {
            start_ids: vec![ids[99].clone()],
            ..Default::default()
        })
        .unwrap()
        .edges;
    assert!(
        edges
            .iter()
            .any(|e| e.src == ids[99].as_str() && e.dst == ids[98].as_str())
    );
    assert_search(&repo.store, "toolmarker99", &ids[99]);
    let reopened = SqliteStore::open(&repo.scratch.db(), &repo.scratch.keys()).unwrap();
    assert_search(&reopened, "toolmarker99", &ids[99]);
}

#[test]
fn changing_declared_text_reprojects_existing_rows_or_rolls_back_the_declaration() {
    let repo = Repo::new("reproject-label");
    let extend = |kind: &str, fields: &[&str]| {
        repo.api.schema_extend(
            serde_json::from_value(serde_json::json!({
                "kind":"label", "name":kind, "description":"record", "fts_fields":fields
            }))
            .unwrap(),
        )
    };
    extend("Report", &[]).unwrap();
    extend("Memo", &["props.note"]).unwrap();
    let other = SqliteStore::open(&repo.scratch.db(), &repo.scratch.keys()).unwrap();
    let id = NodeId::new();
    let memo = NodeId::new();
    write(
        &repo,
        vec![
            record(
                &id,
                "Report",
                serde_json::json!({"note":"ultramarine", "next":"cinnabar"}),
            ),
            record(&memo, "Memo", serde_json::json!({"note":"saffron"})),
        ],
    );
    let previous_ident = repo.meta("ident_fields_resolved");
    let raw = rusqlite::Connection::open(repo.scratch.db()).unwrap();
    raw.execute_batch(
        "CREATE TRIGGER refuse_projection BEFORE INSERT ON cat_sediment
        WHEN new.class='text_tier' BEGIN SELECT raise(ABORT,'projection refused'); END;",
    )
    .unwrap();
    let metadata = repo.meta("fts_fields_resolved");
    assert!(
        extend("Report", &["props.note"]).is_err(),
        "a failed text stage must refuse schema_extend"
    );
    assert_eq!(repo.meta("fts_fields_resolved"), metadata);
    assert_eq!(
        repo.store
            .schema()
            .unwrap()
            .into_iter()
            .find(|d| d.name == "Report")
            .unwrap()
            .declaration
            .fts_fields,
        Vec::<String>::new()
    );
    raw.execute_batch("DROP TRIGGER refuse_projection").unwrap();
    extend("Report", &["props.note"]).unwrap();
    assert_search(&other, "ultramarine", &id);
    extend("Report", &["props.next"]).unwrap();
    assert_search(&other, "cinnabar", &id);
    assert_search(&other, "saffron", &memo);
    assert!(
        other
            .recall(&kaban_core::RecallQuery {
                query: "ultramarine".into(),
                ..Default::default()
            })
            .unwrap()
            .iter()
            .all(|hit| hit.node.id != id.as_str())
    );
    assert_eq!(repo.meta("ident_fields_resolved"), previous_ident);
    assert_eq!(
        repo.meta("ident_terms_version").as_deref(),
        Some(kaban_core::ident::TEXT_ANALYZER_VERSION)
    );
    repo.store
        .set_index_meta("ident_terms_version", "pending")
        .unwrap();
    extend("Report", &[]).unwrap();
    assert_eq!(repo.meta("ident_terms_version").as_deref(), Some("pending"));
    let reopened = SqliteStore::open(&repo.scratch.db(), &repo.scratch.keys()).unwrap();
    assert_search(&reopened, "saffron", &memo);
    assert!(
        reopened
            .recall(&kaban_core::RecallQuery {
                query: "cinnabar".into(),
                ..Default::default()
            })
            .unwrap()
            .iter()
            .all(|hit| hit.node.id != id.as_str())
    );
}

#[test]
fn declaration_strings_pass_the_schema_write_and_read_policy() {
    let repo = Repo::new("declaration-policy");
    let policy = Policy::parse(b"words: [{term: nightjar, action: reject, id: codename}]").unwrap();
    let strict = KabanApi::with_config(
        Arc::clone(&repo.store) as Arc<dyn kaban_core::GraphStore>,
        Policy::from_file(policy, "test".into()).unwrap(),
        repo.store.signer(),
        ApiConfig::default(),
    );
    let request = || {
        serde_json::from_value(serde_json::json!({
            "kind": "label", "name": "Report", "description": "A report",
            "columns": [{"name": "nightjar", "ty": "text"}]
        }))
        .unwrap()
    };
    let err = strict.schema_extend(request()).unwrap_err();
    assert!(
        matches!(&err, kaban_api::ApiError::Rejected {rules, ..} if rules.iter().any(|rule| rule == "codename"))
    );
    assert!(!err.to_string().contains("nightjar"));
    assert!(
        repo.store
            .schema()
            .unwrap()
            .iter()
            .all(|d| d.name != "Report")
    );
    repo.api.schema_extend(request()).unwrap();
    assert!(
        strict
            .schema_describe()
            .unwrap()
            .labels
            .iter()
            .all(|d| d.name != "Report")
    );
}

/// EN-F2: a user namespace loads under stored `ns:Kind` names, `schema_describe` shows the
/// namespace and the stored name, `index_meta` records the blake3 hash and the version, and a
/// reload with the same bytes writes nothing (`changed: false`, zero `changes` rows).
#[test]
fn a_user_namespace_loads_under_stored_names_records_its_hash_and_reloads_idempotently() {
    let repo = Repo::new("load");
    let text = incidents_yaml();
    let path = repo.write("incidents.yaml", &text);
    let before = repo.changes_len();

    let report = repo.registry.load_file(&repo.api, &path).unwrap();

    assert_eq!(report.ns, "incidents");
    assert_eq!(report.version, 1);
    assert_eq!(
        report.hash,
        blake3::hash(text.as_bytes()).to_hex().to_string()
    );
    assert_eq!((report.kinds, report.rels), (8, 6));
    assert!(report.changed);
    let described = repo.api.schema_describe().unwrap();
    let decision = described
        .labels
        .iter()
        .find(|d| d.name == "incidents:Decision")
        .expect("stored under the qualified name");
    assert_eq!(decision.ns.as_deref(), Some("incidents"));
    assert!(!decision.builtin);
    assert!(
        decision.props_schema.is_some(),
        "the merged props_schema is stored"
    );
    let supersedes = described
        .relationships
        .iter()
        .find(|d| d.name == "incidents:SUPERSEDES")
        .unwrap();
    assert_eq!(
        supersedes.from_kinds,
        vec!["incidents:Decision".to_owned()],
        "endpoints are stored names"
    );
    // the shipped rows are untouched
    assert!(
        described
            .labels
            .iter()
            .any(|d| d.name == "Decision" && d.builtin)
    );
    assert_eq!(
        repo.meta("ontology_hash:incidents").as_deref(),
        Some(report.hash.as_str())
    );
    assert_eq!(
        repo.meta("ontology_version:incidents").as_deref(),
        Some("1")
    );
    assert_eq!(
        repo.changes_len(),
        before,
        "schema rows write no changes rows"
    );

    // the registry sees the kind
    let view = repo.registry.kind("incidents:Decision").unwrap();
    assert_eq!(view.id.to_string(), "incidents:Decision");
    assert!(view.rules.is_some());
    assert!(repo.registry.rule_set().dedups("incidents:Decision"));

    // reload: same bytes, nothing written
    let again = repo.registry.load_file(&repo.api, &path).unwrap();
    assert!(!again.changed);
    assert_eq!(again.hash, report.hash);
    assert_eq!(repo.changes_len(), before);
    let list = repo.registry.list();
    assert_eq!(
        list.iter().map(|o| o.ns.as_str()).collect::<Vec<_>>(),
        ["core", "adr", "code", "git", "incidents"]
    );
}

/// EN-F2: a user file redefining `adr:Decision` fails `ontology_builtin_immutable` and stores
/// nothing; so does a bare `user` file that reuses a shipped name.
#[test]
fn a_user_file_redefining_a_builtin_fails_ontology_builtin_immutable_and_stores_nothing() {
    let repo = Repo::new("builtin");
    let adr = repo.write("adr.yaml", kaban_core::shipped::ADR_YAML);
    let err = repo.registry.load_file(&repo.api, &adr).unwrap_err();
    assert_eq!(err.to_string(), "ontology_builtin_immutable");
    assert!(repo.meta("ontology_hash:adr").is_none());

    let user = repo.write(
        "user.yaml",
        "ontology: user\nversion: 1\nkinds:\n  Decision:\n    description: \"mine\"\nrels: {}\n",
    );
    let err = repo.registry.load_file(&repo.api, &user).unwrap_err();
    assert_eq!(err.to_string(), "ontology_builtin_immutable");
    assert!(repo.meta("ontology_hash:user").is_none());
    let described = repo.api.schema_describe().unwrap();
    let decision = described
        .labels
        .iter()
        .find(|d| d.name == "Decision")
        .unwrap();
    assert_eq!(decision.description, "A choice made, with its rationale.");
}

/// EN-S8: a reject-class canary in a kind description fails the load with rule ids only,
/// `schema_type` is unchanged, and the canary reaches neither the database, its WAL, the
/// audit chain nor the error text.
#[test]
fn a_canary_in_a_description_is_rejected_with_rule_ids_only_and_nothing_is_stored() {
    let repo = Repo::new("canary");
    let text = incidents_yaml().replacen(
        "description: \"A choice made, with its rationale.\"",
        &format!("description: \"A choice made, key {SECRET_CANARY} leaked.\""),
        1,
    );
    assert!(
        text.contains(SECRET_CANARY),
        "the fixture carries the canary"
    );
    let path = repo.write("incidents.yaml", &text);
    let before = repo.api.schema_describe().unwrap();

    let err = repo.registry.load_file(&repo.api, &path).unwrap_err();

    match &err {
        kaban_api::ApiError::Rejected { rules, .. } => {
            assert!(rules.iter().any(|r| r == "aws-access-key-id"), "{rules:?}");
        }
        other => panic!("expected a rejection, got {other}"),
    }
    assert!(!err.to_string().contains(SECRET_CANARY));
    let after = repo.api.schema_describe().unwrap();
    assert_eq!(
        format!("{before:?}"),
        format!("{after:?}"),
        "schema_type unchanged"
    );
    assert!(repo.meta("ontology_hash:incidents").is_none());
    assert!(repo.registry.kind("incidents:Decision").is_none());
    assert!(!repo.disk_bytes().contains(SECRET_CANARY), "canary on disk");
}

/// EN-S7 (E1.3a RE1-2): a FIFO named `blocked.yaml` under `.kaban/ontology/` cannot hold the
/// startup load: discovery skips the non-regular entry and loads the regular files beside it;
/// the load is bounded by a 2 s test-side timeout so a regression fails instead of hanging.
#[test]
fn startup_discovery_skips_a_fifo_and_loads_the_regular_files_without_blocking() {
    let repo = Repo::new("fifo");
    repo.write("incidents.yaml", &incidents_yaml());
    let fifo = repo.root().join(".kaban/ontology/blocked.yaml");
    let status = std::process::Command::new("mkfifo")
        .arg(&fifo)
        .status()
        .unwrap();
    assert!(status.success(), "mkfifo(1)");

    let (tx, rx) = std::sync::mpsc::channel();
    let api = repo.api.clone();
    let registry = repo.registry.clone();
    std::thread::spawn(move || {
        let _ = tx.send(
            registry
                .load_startup(&api)
                .map(|reports| reports.into_iter().map(|r| r.ns).collect::<Vec<_>>()),
        );
    });

    let loaded = rx
        .recv_timeout(std::time::Duration::from_secs(2))
        .expect("the startup load returned within 2 s (a FIFO must not block it)")
        .unwrap();
    assert_eq!(loaded, ["incidents".to_owned()]);
    assert!(repo.registry.kind("incidents:Decision").is_some());
    // the FIFO itself, named explicitly, is refused as not a regular file, at once
    let err = repo.registry.load_file(&repo.api, &fifo).unwrap_err();
    assert!(
        err.to_string()
            .contains("is a symlink, lies outside the repository, or changed"),
        "{err}"
    );
}

/// EN-F2 (E1.3a RE1-7): two concurrent loads of different namespaces into one registry both end
/// up published; a lost update (both starting from the shipped state, the second publication
/// overwriting the first) would drop one. Twenty rounds on a fresh registry each, two scoped
/// threads per round.
#[test]
fn two_concurrent_loads_of_different_namespaces_are_both_published_every_time() {
    let repo = Repo::new("concurrent");
    let minimal = |ns: &str| {
        format!(
            "ontology: {ns}\nversion: 1\nkinds:\n  Thing: {{description: \"a {ns} thing\"}}\nrels: {{}}\n"
        )
    };
    let a = repo.write("a.yaml", &minimal("alpha"));
    let b = repo.write("b.yaml", &minimal("beta"));

    for round in 0..20 {
        let registry = kaban_api::OntologyRegistry::new(Some(repo.root().to_path_buf())).unwrap();
        let barrier = std::sync::Barrier::new(2);
        std::thread::scope(|s| {
            for path in [&a, &b] {
                let (registry, api, barrier) = (&registry, &repo.api, &barrier);
                s.spawn(move || {
                    barrier.wait();
                    registry.load_file(api, path).unwrap();
                });
            }
        });
        let loaded: Vec<String> = registry.list().into_iter().map(|o| o.ns).collect();
        assert!(
            loaded.contains(&"alpha".to_owned()) && loaded.contains(&"beta".to_owned()),
            "round {round}: {loaded:?}"
        );
        assert!(registry.kind("alpha:Thing").is_some() && registry.kind("beta:Thing").is_some());
    }
}

/// The pre-0004 store seam (RP-1): `schema_extend` keeps today's texts for `vendor`,
/// `Vendor-X` and `INCIDENTS:Decision`, accepts the stored name `incidents:Decision`, still
/// refuses a builtin row, and a `remember` with kind `incidents:Decision` persists and recalls
/// under that stored name.
#[test]
fn schema_extend_accepts_stored_names_keeps_todays_rejections_and_remember_round_trips() {
    let store = Arc::new(SqliteStore::open_memory().unwrap());
    let api = api_over(&store);
    let extend = |name: &str| {
        api.schema_extend(kaban_api::SchemaExtendRequest {
            kind: "label".into(),
            name: name.into(),
            description: "an incident decision".into(),
            from_kinds: vec![],
            to_kinds: vec![],
            directed: None,
            props_schema: None,
            ..Default::default()
        })
    };
    for bad in ["vendor", "Vendor-X", "INCIDENTS:Decision"] {
        let err = extend(bad).unwrap_err().to_string();
        assert_eq!(
            err,
            format!("invalid name '{bad}': labels are PascalCase alphanumerics, <=64 chars"),
            "{bad}"
        );
    }
    let builtin = extend("Decision").unwrap_err().to_string();
    assert_eq!(builtin, "type 'Decision' is builtin and cannot be changed");

    let def = extend("incidents:Decision").unwrap();
    assert_eq!(def.name, "incidents:Decision");
    let described = api.schema_describe().unwrap();
    let row = described
        .labels
        .iter()
        .find(|d| d.name == "incidents:Decision")
        .unwrap();
    assert_eq!(row.ns.as_deref(), Some("incidents"));
    let custom = described.labels.iter().find(|d| d.name == "Custom");
    assert!(custom.is_none());

    let id = api
        .remember(kaban_api::RememberRequest {
            kind: "incidents:Decision".into(),
            text: "retry the flaky deploy step once".into(),
            ..Default::default()
        })
        .unwrap()
        .id;
    let hits = api
        .recall(kaban_api::RecallRequest {
            query: "flaky deploy".into(),
            ..Default::default()
        })
        .unwrap();
    let card = hits.results.iter().find(|c| c.id == id).expect("recalled");
    assert_eq!(card.kind, "incidents:Decision");
    // a bare user row reads as the `user` namespace
    extend("Custom").unwrap();
    let described = api.schema_describe().unwrap();
    let custom = described
        .labels
        .iter()
        .find(|d| d.name == "Custom")
        .unwrap();
    assert_eq!(custom.ns.as_deref(), Some("user"));
}

/// E1.7 R2 (engine-plan E1.8): the five `schema_type` JSON declaration columns are written
/// from the loaded ontology at the load seam, shipped and user alike, as canonical JSON, and
/// `schema_describe` exposes them: a loaded `incidents:Incident` reads back its `governed`
/// block and `display`; the shipped `Decision` carries its `governed`, `rank` and `extract`;
/// a kind declaring none (`incidents:Decision`, `Fact`) has `None`, never `{}`.
#[test]
fn the_json_declaration_columns_are_written_at_the_load_seam_and_described() {
    let repo = Repo::new("json-columns");
    // the kaban-core fixture: `Incident` and `Outage` with a `rules` block, `Decision` without
    let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../kaban-core/fixtures/ontology/incidents.yaml");
    let path = repo.write("incidents.yaml", &std::fs::read_to_string(fixture).unwrap());
    repo.registry.load_file(&repo.api, &path).unwrap();
    let described = repo.api.schema_describe().unwrap();
    let label = |name: &str| {
        described
            .labels
            .iter()
            .find(|d| d.name == name)
            .unwrap_or_else(|| panic!("{name}"))
            .clone()
    };

    let incident = label("incidents:Incident");
    let rules = incident.declaration.rules.expect("Incident has rules");
    assert_eq!(rules["dedup"], "none");
    assert_eq!(rules["display"]["plural"], "Incidents");
    assert!(rules.get("acceptance").is_none() && rules.get("serialize").is_none());
    // the block as declared (an undeclared optional leaf such as `icon` renders `null`: the
    // meta types serialize by derive only, E1.8)
    let display = incident.declaration.display.clone().unwrap();
    assert_eq!(
        (&display["label"], &display["plural"]),
        (
            &serde_json::json!("Incident"),
            &serde_json::json!("Incidents")
        )
    );
    assert!(
        incident.declaration.rank.is_none()
            && incident.declaration.extract.is_none()
            && incident.declaration.column_weights.is_none()
    );
    // canonical JSON (E1.1 `canon.rs`): sorted keys, no spaces
    assert_eq!(
        serde_json::to_string(&rules).unwrap(),
        kaban_core::canonical_json(&rules)
    );

    let outage = label("incidents:Outage");
    assert_eq!(outage.declaration.rules.unwrap()["dedup"], "none");

    let decision = label("Decision");
    assert!(decision.builtin);
    assert_eq!(decision.declaration.rules.unwrap()["dedup"], "title+scope");
    assert_eq!(decision.declaration.rank.unwrap()["expand_depth"], 2);
    assert_eq!(decision.declaration.extract.unwrap()["enabled"], true);
    assert_eq!(decision.declaration.display.unwrap()["plural"], "Decisions");

    for plain in ["incidents:Decision", "Fact"] {
        let d = label(plain);
        assert!(
            d.declaration.rules.is_none()
                && d.declaration.rank.is_none()
                && d.declaration.display.is_none(),
            "{plain} declares none"
        );
    }
}

#[test]
fn redeploying_ontology_keeps_runtime_text_and_drops_old_ontology_only_fields() {
    let repo = Repo::new("runtime-redeploy");
    repo.api
        .schema_extend(
            serde_json::from_value(serde_json::json!({
                "kind":"label","name":"Report","description":"record","fts_fields":["props.note"]
            }))
            .unwrap(),
        )
        .unwrap();
    let report = NodeId::new();
    let fact = NodeId::new();
    write(
        &repo,
        vec![
            record(&report, "Report", serde_json::json!({"note":"saffron"})),
            record(
                &fact,
                "Fact",
                serde_json::json!({"transient":"ultramarine"}),
            ),
        ],
    );
    let mut overlay = kaban_core::shipped::resolved().unwrap();
    let kind = overlay
        .kinds
        .iter_mut()
        .find(|(name, _)| kaban_core::stored_name(name) == "Fact")
        .unwrap()
        .1;
    kind.fts_fields = vec!["props.transient".into()];
    let store = SqliteStore::open(&repo.scratch.db(), &repo.scratch.keys())
        .unwrap()
        .with_ontology(Arc::new(overlay))
        .unwrap();
    assert_search(&store, "ultramarine", &fact);
    assert_search(&store, "saffron", &report);
    let mut replacement = kaban_core::shipped::resolved().unwrap();
    replacement
        .kinds
        .retain(|name, _| kaban_core::stored_name(name) != "Fact");
    let store = store.with_ontology(Arc::new(replacement)).unwrap();
    assert_search(&store, "saffron", &report);
    assert!(
        store
            .recall(&kaban_core::RecallQuery {
                query: "ultramarine".into(),
                ..Default::default()
            })
            .unwrap()
            .iter()
            .all(|hit| hit.node.id != fact.as_str())
    );
}

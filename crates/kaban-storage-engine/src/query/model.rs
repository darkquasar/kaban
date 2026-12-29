//! The SQL names and fixed projections derived from the statement's ontology snapshot.
use super::declarations::{self, Declaration};
use super::functions::{ARGUMENTS, DESCRIPTIONS, FUNCTIONS};
use crate::rollup::{identifier, key_column, literal};
use crate::sql_error::SqlResultExt;
use kaban_core::query_budget::{BudgetLease, QueryBudget};
use kaban_core::{Result, ViewName};
use kaban_vtab::Value;
use rusqlite::Transaction;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write;

type Reads = BTreeMap<String, BTreeSet<String>>;

struct View {
    public: String,
    columns: BTreeSet<String>,
    reads: Reads,
}

pub(super) struct Model {
    // Each private accessor belongs to exactly one installed projection.
    private: BTreeMap<String, View>,
    public: BTreeMap<String, String>,
    pub(super) rows: Vec<Vec<Value>>,
    pub(super) max_row_bytes: u64,
    /// The stored names of the per-commit relations: no row view, reached at a `code@` view.
    pub(super) per_commit: BTreeSet<String>,
    /// The lowercase names of `main`'s schema objects: a statement may not count their rows.
    stored: BTreeSet<String>,
    storage: BudgetLease,
}

struct Object<'a> {
    kind: &'a str,
    ontology: &'a str,
    declared: &'a str,
    sql: Option<String>,
    description: &'a str,
    /// A relation's comma-separated `from_kinds` and `to_kinds`; `None` for any other object.
    endpoints: Option<(&'a str, &'a str)>,
}

fn described<'a>(table: &[(&str, &'a str)], name: &str) -> &'a str {
    table
        .iter()
        .find_map(|(n, text)| (*n == name).then_some(*text))
        .unwrap_or_default()
}

fn text(s: &str) -> Value {
    Value::Text(s.to_owned())
}

fn reserved(name: &str, view: &ViewName) -> bool {
    matches!(name, "nodes" | "edges" | "body")
        || (name == "code_symbol_names" && matches!(view, ViewName::Code(_)))
        || FUNCTIONS.iter().any(|(fixed, _)| *fixed == name)
        || name.starts_with("sqlite_")
}

/// The leading @ cannot occur in validated ontology identifiers. The encoded identity
/// preserves ASCII case even under SQLite's case-insensitive name comparison.
fn distinct(kind: &str, ns: &str, name: &str) -> String {
    let mut out = format!("@{kind}.{ns}.");
    for b in name.bytes() {
        let _ = write!(out, "{b:02x}");
    }
    out
}

fn reads(entries: &[(&str, &[&str])]) -> Reads {
    entries
        .iter()
        .map(|(table, cols)| ((*table).into(), cols.iter().map(|c| (*c).into()).collect()))
        .collect()
}

type Fields = Vec<(String, String, String)>; // declared name, SQL name, fixed SQL expression

fn fixed(fields: &[(&str, &str)]) -> Fields {
    fields
        .iter()
        .map(|(c, e)| ((*c).into(), (*c).into(), (*e).into()))
        .collect()
}

fn extend_fields(fields: &mut Fields, items: Vec<(String, String)>) {
    let reserved: BTreeSet<_> = fields
        .iter()
        .map(|(_, name, _)| name.to_ascii_lowercase())
        .collect();
    let mut counts = BTreeMap::new();
    for (name, _) in &items {
        *counts.entry(name.to_ascii_lowercase()).or_insert(0_usize) += 1;
    }
    for (name, expr) in items {
        let key = name.to_ascii_lowercase();
        let sql = if reserved.contains(&key)
            || counts[&key] > 1
            || name.starts_with('@')
            || name.contains('\0')
        {
            distinct("column", "", &name)
        } else {
            name.clone()
        };
        fields.push((name, sql, expr));
    }
}

impl Model {
    pub(super) fn install(
        tx: &Transaction<'_>,
        prefix: &str,
        view: &ViewName,
        budget: &QueryBudget,
    ) -> Result<Self> {
        // Fixed functions and the two canonical views have a schema-independent footprint.
        let mut storage = budget.reserve(32768)?;
        let defs = declarations::read(tx, budget, &mut storage)?;
        let mut model = Self {
            private: BTreeMap::new(),
            public: BTreeMap::new(),
            rows: vec![],
            max_row_bytes: 0,
            per_commit: BTreeSet::new(),
            stored: BTreeSet::new(),
            storage,
        };
        model.read_stored(tx, "main", budget)?;
        let mut counts = BTreeMap::new();
        for d in defs.values() {
            if !d.per_commit {
                *counts.entry(d.name.to_ascii_lowercase()).or_insert(0_usize) += 1;
            }
            for r in &d.rollups {
                *counts
                    .entry(format!("rollup_{}", r.name.to_ascii_lowercase()))
                    .or_insert(0) += 1;
            }
        }
        let mapped = |kind: &str, ns: &str, name: &str| {
            let key = name.to_ascii_lowercase();
            if reserved(&key, view) || counts.get(&key).is_some_and(|n| *n > 1) {
                distinct(kind, ns, name)
            } else {
                name.to_owned()
            }
        };
        for &(name, columns) in FUNCTIONS {
            let object = Object {
                kind: "function",
                ontology: "",
                declared: name,
                sql: Some(name.into()),
                description: described(DESCRIPTIONS, name),
                endpoints: None,
            };
            for c in columns {
                // SQL needs distinct column names for a result depth and an input depth.
                let declared = if c.name == "max_depth" {
                    "depth"
                } else {
                    c.name
                };
                let (role, note) = if c.argument.is_some() {
                    ("argument", Some(described(ARGUMENTS, c.name)))
                } else {
                    ("column", None)
                };
                let published = note.unwrap_or(object.description);
                super::charge(&mut model.storage, published.len() as u64)?;
                model.metadata(&object, Some((declared, c.name)), role, false, note);
            }
        }
        if matches!(view, ViewName::Code(_)) {
            model.view(
                tx,
                prefix,
                &Object {
                    kind: "view",
                    ontology: "code",
                    declared: "code_symbol_names",
                    sql: Some("code_symbol_names".into()),
                    description: "The present symbols and their names at this code view.",
                    endpoints: None,
                },
                fixed(&[("id", "n.id"), ("name", "s.name")]),
                &format!(
                    "FROM main.cat_code_symbol s CROSS JOIN main.node n ON n.rid=s.rid
                     JOIN main.code_node(n.id) c ON c.present=1 AND c.name=s.name
                     WHERE s.view={} AND n.kind='code:Symbol' AND n.lifecycle IN ('active','archived')",
                    literal(&view.to_string())
                ),
                reads(&[
                    ("cat_code_symbol", &["view", "rid", "name"]),
                    ("node", &["rid", "id", "kind", "lifecycle"]),
                ]),
            )?;
        }
        let nodes = Object {
            kind: "view",
            ontology: "",
            declared: "nodes",
            sql: Some("nodes".into()),
            description: "Every present node.",
            endpoints: None,
        };
        model.view(
            tx,
            prefix,
            &nodes,
            fixed(&[
                ("id", "n.id"),
                ("label", "n.kind"),
                ("summary", "n.summary"),
                ("tags", "n.tags"),
                ("status", "n.status"),
                ("created_at", "n.created_at"),
                ("updated_at", "n.updated_at"),
                ("workspace", "n.workspace_id"),
                ("lifecycle", "n.lifecycle"),
                ("dup_key", "n.dup_key"),
            ]),
            "FROM main.node n WHERE n.lifecycle IN ('active','archived')",
            reads(&[(
                "node",
                &[
                    "id",
                    "kind",
                    "summary",
                    "tags",
                    "status",
                    "created_at",
                    "updated_at",
                    "workspace_id",
                    "lifecycle",
                    "dup_key",
                ],
            )]),
        )?;
        for d in defs.values().filter(|d| d.kind == "rel" && d.per_commit) {
            super::charge(
                &mut model.storage,
                (size_of::<String>() + d.name.len()) as u64,
            )?;
            model.per_commit.insert(d.name.clone());
        }
        let rels: Vec<_> = model.per_commit.iter().map(|name| literal(name)).collect();
        let mut edge_filter = String::new();
        if !rels.is_empty() {
            let _ = write!(edge_filter, " AND e.rel NOT IN ({})", rels.join(","));
        }
        let edges = Object {
            kind: "view",
            ontology: "",
            declared: "edges",
            sql: Some("edges".into()),
            description: "Every edge between present nodes, but per-commit relations.",
            endpoints: None,
        };
        let mut edge = Self::endpoints();
        edge.extend(fixed(&[
            ("rel", "e.rel"),
            ("confidence", "e.confidence"),
            ("created_at", "e.created_at"),
            ("producer", "e.producer"),
            ("method", "e.method"),
            ("score", "e.score"),
        ]));
        model.view(
            tx,
            prefix,
            &edges,
            edge,
            &format!("{}{}", Self::EDGE_FROM, edge_filter),
            reads(&[
                ("node", &["rid", "id", "lifecycle"]),
                (
                    "edge",
                    &[
                        "src",
                        "dst",
                        "rel",
                        "confidence",
                        "created_at",
                        "producer",
                        "method",
                        "score",
                    ],
                ),
            ]),
        )?;
        for d in defs.values() {
            budget.check()?;
            let ns = &d.ns;
            let object = Object {
                kind: &d.kind,
                ontology: ns,
                declared: &d.name,
                sql: (!d.per_commit).then(|| mapped(&d.kind, ns, &d.name)),
                description: &d.description,
                endpoints: (d.kind == "rel").then_some((&d.from_kinds, &d.to_kinds)),
            };
            if d.per_commit {
                model.metadata(&object, None, "relationship", true, None);
            } else if d.kind == "label" {
                model.label(tx, prefix, &object, d)?;
            } else if d.kind == "rel" {
                let mut fields = Self::endpoints();
                let mut allow = reads(&[
                    ("node", &["id", "rid", "lifecycle"]),
                    ("edge", &["src", "dst", "rel"]),
                ]);
                if !d.props.is_empty() {
                    let mut declared = Vec::new();
                    for k in &d.props {
                        let path = literal(&format!("$.{}", serde_json::to_string(k)?));
                        declared.push((k.clone(), format!("json_extract(e.props,{path})")));
                    }
                    extend_fields(&mut fields, declared);
                    allow
                        .entry("edge".into())
                        .or_default()
                        .insert("props".into());
                }
                model.view(
                    tx,
                    prefix,
                    &object,
                    fields,
                    &format!("{} AND e.rel={}", Self::EDGE_FROM, literal(&d.name)),
                    allow,
                )?;
            }
            for r in &d.rollups {
                let name = format!("rollup_{}", r.name);
                let object = Object {
                    kind: "rollup",
                    ontology: ns,
                    declared: &r.name,
                    sql: Some(mapped("rollup", ns, &name)),
                    description: "",
                    endpoints: None,
                };
                let mut fields = fixed(&[("value", "r.value")]);
                extend_fields(
                    &mut fields,
                    r.group_by
                        .iter()
                        .enumerate()
                        .map(|(i, k)| (k.clone(), key_column(i)))
                        .collect(),
                );
                fields.rotate_left(1);
                model.view(
                    tx,
                    prefix,
                    &object,
                    fields,
                    &format!("FROM main.rollup r WHERE r.name={}", literal(&r.name)),
                    reads(&[("rollup", &["name", "key", "value"])]),
                )?;
            }
        }
        // The views just installed are stored objects too: a private one is never a free name.
        model.read_stored(tx, "temp", budget)?;
        Ok(model)
    }
    /// Adds the lowercase name of every object stored in `schema` (`main` or `temp`).
    fn read_stored(
        &mut self,
        tx: &Transaction<'_>,
        schema: &str,
        budget: &QueryBudget,
    ) -> Result<()> {
        let mut names = tx
            .prepare(&format!("SELECT lower(name) FROM {schema}.sqlite_master"))
            .sql()?;
        let mut names = names.query([]).sql()?;
        while let Some(row) = names.next().sql()? {
            budget.check()?;
            let name: String = row.get(0).sql()?;
            super::charge(&mut self.storage, (size_of::<String>() + name.len()) as u64)?;
            self.stored.insert(name);
        }
        Ok(())
    }
    const EDGE_FROM: &'static str = "FROM main.edge e JOIN main.node s ON s.rid=e.src JOIN main.node d ON d.rid=e.dst WHERE s.lifecycle IN ('active','archived') AND d.lifecycle IN ('active','archived')";
    fn endpoints() -> Fields {
        fixed(&[("src", "s.id"), ("dst", "d.id")])
    }

    fn label(
        &mut self,
        tx: &Transaction<'_>,
        prefix: &str,
        obj: &Object<'_>,
        d: &Declaration,
    ) -> Result<()> {
        let mut fields = fixed(&[("id", "n.id")]);
        let mut from = "FROM main.node n".to_owned();
        let mut plus = "";
        let mut allow = reads(&[("node", &["id", "kind", "lifecycle"])]);
        if !d.columns.is_empty() {
            let table = format!("col_{}", d.name);
            // SQLite's view flattening drops the read of the rowid alias `rid`, which leaves
            // an unnamed read of the column table when no declared column is selected. The
            // always-true self-comparison keeps one named read of an ordinary column.
            from = format!(
                "FROM main.{} c JOIN main.node n ON n.rid=c.rid AND c._active IS c._active",
                identifier(&table)
            );
            // Without statistics SQLite prefers node_scope (kind, lifecycle) over a column's
            // own index, a walk of every row of the label per lookup. Unary `+` keeps the
            // lifecycle off node's indexes, which leaves node_kind (kind) and the column's
            // index one equality each, and the column table leading the join wins that tie;
            // node's id still drives an id lookup and node_kind a read of the whole label.
            plus = "+";
            allow.entry("node".into()).or_default().insert("rid".into());
            let mut cols = BTreeSet::from(["rid".to_owned(), "_active".to_owned()]);
            extend_fields(
                &mut fields,
                d.columns
                    .iter()
                    .map(|c| {
                        cols.insert(c.clone());
                        (c.clone(), format!("c.{}", identifier(c)))
                    })
                    .collect(),
            );
            allow.insert(table, cols);
        }
        let _ = write!(
            from,
            " WHERE {plus}n.lifecycle IN ('active','archived') AND n.kind={}",
            literal(&d.name)
        );
        self.view(tx, prefix, obj, fields, &from, allow)
    }

    fn metadata(
        &mut self,
        obj: &Object<'_>,
        column: Option<(&str, &str)>,
        role: &str,
        per_commit: bool,
        note: Option<&str>,
    ) {
        let optional = |s: &str| if s.is_empty() { Value::Null } else { text(s) };
        let row = vec![
            text(obj.kind),
            text(obj.ontology),
            text(obj.declared),
            obj.sql.as_deref().map_or(Value::Null, text),
            column.map_or(Value::Null, |(c, _)| text(c)),
            column.map_or(Value::Null, |(_, s)| text(s)),
            text(role),
            Value::Integer(i64::from(per_commit)),
            optional(note.unwrap_or(obj.description)),
            obj.endpoints.map_or(Value::Null, |(from, _)| text(from)),
            obj.endpoints.map_or(Value::Null, |(_, to)| text(to)),
        ];
        let bytes = row
            .iter()
            .map(|v| {
                size_of::<Value>() as u64
                    + 48
                    + if let Value::Text(s) = v {
                        s.len() as u64
                    } else {
                        0
                    }
            })
            .sum();
        self.max_row_bytes = self.max_row_bytes.max(bytes);
        self.rows.push(row);
    }

    fn view(
        &mut self,
        tx: &Transaction<'_>,
        prefix: &str,
        obj: &Object<'_>,
        fields: Fields,
        from: &str,
        reads: Reads,
    ) -> Result<()> {
        let public = obj
            .sql
            .as_deref()
            .ok_or_else(|| super::refused("model", "missing SQL view name"))?;
        // Object names are repeated once for each discoverable column.
        super::charge(
            &mut self.storage,
            (fields.len() as u64).saturating_mul(
                512 + 2 * (public.len() + obj.declared.len() + obj.ontology.len()) as u64
                    + (obj.description.len() + obj.endpoints.map_or(0, |(f, t)| f.len() + t.len()))
                        as u64,
            ),
        )?;
        let private = format!("{prefix}_{}", self.private.len());
        let mut names = Vec::new();
        let mut projection = Vec::new();
        let mut cols = BTreeSet::new();
        for (declared, name, expr) in fields {
            let quoted = identifier(&name);
            projection.push(format!("{expr} AS {quoted}"));
            names.push(quoted);
            self.metadata(obj, Some((&declared, &name)), "column", false, None);
            cols.insert(name);
        }
        let projection = projection.join(",");
        let columns = names.join(",");
        let quoted = identifier(public);
        tx.execute_batch(&format!(
            "CREATE TEMP VIEW {private} AS SELECT {projection} {from};
             CREATE TEMP VIEW {quoted} AS SELECT {columns} FROM temp.{private}"
        ))
        .sql()?;
        self.public.insert(public.into(), private.clone());
        self.private.insert(
            private,
            View {
                public: public.into(),
                columns: cols,
                reads,
            },
        );
        Ok(())
    }
    pub(super) fn allows_read(
        &self,
        db: Option<&str>,
        table: &str,
        column: &str,
        source: Option<&str>,
    ) -> bool {
        match db {
            Some("temp") => {
                if let Some(v) = self.public.get(table).and_then(|key| self.private.get(key)) {
                    return column.is_empty() || v.columns.contains(column);
                }
                self.private.get(table).is_some_and(|v| {
                    source == Some(v.public.as_str())
                        && (column.is_empty() || v.columns.contains(column))
                })
            }
            Some("main") => {
                source
                    .and_then(|s| self.private.get(s))
                    .and_then(|v| v.reads.get(table))
                    .is_some_and(|cols| cols.contains(column))
                    || FUNCTIONS.iter().any(|(name, cols)| {
                        *name == table
                            && (column.is_empty() || cols.iter().any(|c| c.name == column))
                    })
            }
            _ => false,
        }
    }
    /// Whether a read of `table` that takes no column (SQLite's read of a CTE or subquery, or
    /// of an unqualified table counted without a column) reaches no private rows: a public view
    /// or a name that is no stored object.
    pub(super) fn allows_unnamed(&self, table: &str, source: Option<&str>) -> bool {
        let lower = table.to_ascii_lowercase();
        self.allows_read(Some("temp"), table, "", source)
            || !(self.stored.contains(&lower)
                || lower.starts_with("sqlite_")
                || lower.starts_with("pragma_"))
    }
    pub(super) fn allows_json(&self, source: Option<&str>) -> bool {
        source.is_some_and(|s| self.private.contains_key(s))
    }
}

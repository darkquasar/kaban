//! One Cypher query, parsed with the pinned openCypher parser, lowered to one SQL subquery over
//! the public views. The match below is exhaustive over what is supported; every other syntax
//! node, including the parser's `#[non_exhaustive]` fallthroughs, is refused by its name, so a
//! valid prefix is never lowered with the rest dropped.
use super::super::model::Model;
use super::super::{ROW_CEILING, charge, limit, refused};
use crate::rollup::{identifier, literal};
use kaban_core::query_budget::{BudgetLease, QueryBudget};
use kaban_core::{Result, ViewName};
use kaban_vtab::Value;
use open_cypher::ast::{
    BinaryOperator as B, ClauseKind, Expr, ExprKind, IntegerRadix, LabelExpression,
    LabelExpressionKind, LiteralKind, MatchClause, Name, NodePattern, ParameterName, PathFactor,
    PathFactorKind, PathMode, ProjectionClause, ProjectionItemKind, QuantifierKind, QueryKind,
    RelationshipDirection, RelationshipPattern, StatementKind, UnaryOperator,
};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write;

/// The deepest expression nesting lowered; chains such as `a OR b OR ...` nest without brackets.
const MAX_NESTING: u64 = 256;

/// `cypher` (`<body> RETURN <items>`) as one parenthesized SQL subquery whose columns are the
/// item aliases.
pub(super) fn lower(
    cypher: &str,
    model: &Model,
    view: &ViewName,
    budget: &QueryBudget,
) -> Result<String> {
    let parsed = open_cypher::parse(cypher).map_err(|e| {
        let reason = e
            .diagnostics()
            .first()
            .map_or_else(|| "invalid pattern".to_owned(), |d| d.message.clone());
        refused("pattern syntax", &reason)
    })?;
    let [statement] = parsed.program.statements.as_slice() else {
        return Err(refused(
            "statements",
            "one pattern query per GRAPH_TABLE clause",
        ));
    };
    let StatementKind::Query(query) = &statement.kind else {
        return Err(refused("pattern syntax", "not a query"));
    };
    if query.mode.is_some() {
        return Err(refused("EXPLAIN", "a pattern query has no execution mode"));
    }
    let QueryKind::Regular(regular) = &query.query.kind else {
        return Err(refused("pattern syntax", "not a query"));
    };
    if !regular.unions.is_empty() {
        return Err(refused("UNION", "not lowered yet"));
    }
    let mut lowering = Lowering {
        model,
        view,
        budget,
        lease: budget.reserve(0)?,
        vars: BTreeMap::new(),
        sources: Vec::new(),
        filters: Vec::new(),
    };
    let clauses = &regular.head.kind.clauses;
    for (i, clause) in clauses.iter().enumerate() {
        budget.check()?;
        match &clause.kind {
            ClauseKind::Match(m) => lowering.pattern(m)?,
            ClauseKind::Return(r) if i + 1 == clauses.len() => {
                return lowering.select(&r.projection);
            }
            other => return Err(refused(clause_name(other), "outside the pattern language")),
        }
    }
    Err(refused(
        "COLUMNS",
        "a GRAPH_TABLE clause needs COLUMNS (...)",
    ))
}

fn clause_name(clause: &ClauseKind) -> &'static str {
    match clause {
        ClauseKind::Use(_) => "USE",
        ClauseKind::Match(m) if m.optional => "OPTIONAL MATCH",
        ClauseKind::Match(_) => "MATCH",
        ClauseKind::Unwind(_) => "UNWIND",
        ClauseKind::Let(_) => "LET",
        ClauseKind::Create(_) => "CREATE",
        ClauseKind::Insert(_) => "INSERT",
        ClauseKind::Merge(_) => "MERGE",
        ClauseKind::Delete(_) => "DELETE",
        ClauseKind::Set(_) => "SET",
        ClauseKind::Remove(_) => "REMOVE",
        ClauseKind::Foreach(_) => "FOREACH",
        ClauseKind::LoadCsv(_) => "LOAD CSV",
        ClauseKind::Call(_) => "CALL",
        ClauseKind::With(_) => "WITH",
        ClauseKind::Return(_) => "RETURN",
        ClauseKind::Select(_) => "SELECT",
        ClauseKind::Next(_) => "NEXT",
        ClauseKind::Filter(_) => "FILTER",
        ClauseKind::Finish => "FINISH",
        _ => "clause",
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Role {
    Node,
    Edge,
    /// One correlated `expand` stream: a variable-length hop, a `shortestPath` pair or a
    /// per-commit one-step edge.
    Path,
}

/// The `expand` columns a [`Role::Path`] variable reads.
const PATH_COLUMNS: [&str; 5] = ["id", "depth", "kind", "from_id", "rel"];

/// Which rows of its `expand` stream a [`Role::Path`] source keeps.
#[derive(Clone, Copy)]
enum Stream {
    /// `*m..n` (GRA-08): node rows from depth `m` on and every edge row, the endpoint bound to
    /// the row's `id`.
    Hop { lower: u8 },
    /// A `shortestPath` pair: node rows only, one per reached endpoint.
    Pairs,
    /// A per-commit one-step edge: edge rows only.
    Edge,
}

/// One aliased row source of the subquery: a node or edge view, or a correlated `expand`.
struct Source {
    role: Role,
    alias: String,
    /// The quoted public view or the table-function call the source reads.
    view: String,
    /// The model object whose columns the view publishes: (`kind`, declared name).
    object: (&'static str, String),
    /// The join condition on the sources before it (none for the first).
    on: Vec<String>,
    /// The alias of the `nodes` or `edges` row joined for a core field, once one is read.
    core: Option<String>,
    /// SQL for the edge's stored relationship name, for uniqueness and the core join.
    rel: String,
    /// For a [`Role::Path`] source: the SQL its right node's id equals.
    endpoint: String,
}

struct Lowering<'a> {
    model: &'a Model,
    view: &'a ViewName,
    budget: &'a QueryBudget,
    /// The SQL text built so far, charged before it grows: edge uniqueness alone grows with
    /// the square of the chain length.
    lease: BudgetLease,
    vars: BTreeMap<String, usize>,
    sources: Vec<Source>,
    filters: Vec<String>,
}

fn text(v: &Value) -> Option<&str> {
    match v {
        Value::Text(s) => Some(s),
        _ => None,
    }
}

fn name(n: &Name) -> Result<&str> {
    if n.kind.text.contains('\0') {
        return Err(refused("name", "embedded NUL"));
    }
    Ok(&n.kind.text)
}

impl Lowering<'_> {
    /// The SQL view name of the model object `kind`/`declared`, and whether it is per-commit.
    fn object(&self, kind: &str, declared: &str) -> Result<Option<(String, bool)>> {
        let mut found: Option<(String, bool)> = None;
        for row in &self.model.rows {
            if row.first().and_then(text) != Some(kind)
                || row.get(2).and_then(text) != Some(declared)
            {
                continue;
            }
            let per_commit = matches!(row.get(7), Some(Value::Integer(1)));
            let sql = row.get(3).and_then(text).unwrap_or_default().to_owned();
            match &found {
                Some((other, _)) if *other != sql => {
                    return Err(refused(
                        declared,
                        "ambiguous: declared by more than one ontology",
                    ));
                }
                _ => found = Some((sql, per_commit)),
            }
        }
        Ok(found)
    }

    /// The SQL column of `column` on the model object `kind`/`declared`.
    fn column(&self, kind: &str, declared: &str, column: &str) -> Option<String> {
        self.model.rows.iter().find_map(|row| {
            (row.first().and_then(text) == Some(kind)
                && row.get(2).and_then(text) == Some(declared)
                && row.get(6).and_then(text) == Some("column")
                && row.get(4).and_then(text) == Some(column))
            .then(|| row.get(5).and_then(text).map(str::to_owned))
            .flatten()
        })
    }

    fn push(&mut self, role: Role, view: &str, object: (&'static str, String)) -> usize {
        let n = self.sources.len();
        self.sources.push(Source {
            role,
            alias: identifier(&format!("g{n}")),
            // The public views are temporary: qualified, no outer CTE of the same name shadows
            // them.
            view: format!("temp.{}", identifier(view)),
            object,
            on: Vec::new(),
            core: None,
            rel: String::new(),
            endpoint: String::new(),
        });
        n
    }

    fn bind(&mut self, variable: Option<&Name>, role: Role) -> Result<Option<usize>> {
        let Some(variable) = variable else {
            return Ok(None);
        };
        let var = name(variable)?;
        match self.vars.get(var) {
            Some(&n) if self.sources[n].role == role && role == Role::Node => Ok(Some(n)),
            Some(_) => Err(refused(var, "a variable bound twice")),
            None => Ok(None),
        }
    }

    fn pattern(&mut self, m: &MatchClause) -> Result<()> {
        if m.optional {
            return Err(refused("OPTIONAL MATCH", "not lowered yet"));
        }
        if let Some(mode) = &m.mode {
            return Err(refused(
                match mode.kind {
                    PathMode::Walk => "WALK",
                    PathMode::Trail => "TRAIL",
                    PathMode::Simple => "SIMPLE",
                    PathMode::Acyclic => "ACYCLIC",
                    _ => "path mode",
                },
                "path modes are outside the pattern language",
            ));
        }
        if !m.hints.is_empty() {
            return Err(refused(
                "USING",
                "planner hints are outside the pattern language",
            ));
        }
        let [part] = m.pattern.parts.as_slice() else {
            return Err(refused(
                "multi-pattern MATCH",
                "one connected pattern per MATCH",
            ));
        };
        if part.kind.binding.is_some() {
            return Err(refused(
                "path binding",
                "path variables are outside the pattern language",
            ));
        }
        if part.kind.selector.is_some() {
            return Err(refused("path selector", "outside the pattern language"));
        }
        let (factors, shortest) = match part.kind.path.kind.factors.as_slice() {
            [
                PathFactor {
                    kind:
                        PathFactorKind::LegacyShortest {
                            all: false,
                            pattern,
                        },
                    ..
                },
            ] => (pattern.kind.factors.as_slice(), true),
            factors => (factors, false),
        };
        if shortest && factors.len() != 3 {
            return Err(refused(
                "shortestPath",
                "one relationship between two node patterns",
            ));
        }
        let mut factors = factors.iter();
        let mut left = match factors.next().map(|f| &f.kind) {
            Some(PathFactorKind::Node(node)) => self.node(node, None)?,
            other => return Err(refused(factor_name(other), "outside the pattern language")),
        };
        let mut edges = Vec::new();
        while let Some(factor) = factors.next() {
            self.budget.check()?;
            let PathFactorKind::Relationship(rel) = &factor.kind else {
                return Err(refused(
                    factor_name(Some(&factor.kind)),
                    "outside the pattern language",
                ));
            };
            let edge = self.edge(rel, left, shortest)?;
            let right = match factors.next().map(|f| &f.kind) {
                Some(PathFactorKind::Node(node)) => self.node(node, Some((edge, left, rel)))?,
                other => return Err(refused(factor_name(other), "outside the pattern language")),
            };
            // One-step edges, stored or per-commit; a variable-length hop has no single edge.
            if !self.sources[edge].rel.is_empty() {
                edges.push(edge);
            }
            left = right;
        }
        // Cypher binds each relationship at most once per MATCH: an edge is its stored
        // (src, rel, dst), read from a per-commit edge row as (from_id, rel, id).
        let ends = |s: &Source| match s.role {
            Role::Path => (
                format!("{}.\"from_id\"", s.alias),
                format!("{}.\"id\"", s.alias),
            ),
            Role::Node | Role::Edge => (
                format!("{}.\"src\"", s.alias),
                format!("{}.\"dst\"", s.alias),
            ),
        };
        for (i, &x) in edges.iter().enumerate() {
            for &y in &edges[i + 1..] {
                self.budget.check()?;
                let (a, b) = (&self.sources[x], &self.sources[y]);
                if a.rel.starts_with('\'') && b.rel.starts_with('\'') && a.rel != b.rel {
                    continue;
                }
                let ((a_src, a_dst), (b_src, b_dst)) = (ends(a), ends(b));
                let filter = format!(
                    "NOT ({a_src} = {b_src} AND {a_dst} = {b_dst} AND {} = {})",
                    a.rel, b.rel
                );
                charge(&mut self.lease, filter.len() as u64)?;
                self.filters.push(filter);
            }
        }
        if let Some(w) = &m.where_clause {
            let filter = self.expr(w, 0)?;
            self.filters.push(filter);
        }
        Ok(())
    }

    /// Binds a node pattern; `after` names the edge it closes, its left node and the pattern.
    fn node(
        &mut self,
        node: &NodePattern,
        after: Option<(usize, usize, &RelationshipPattern)>,
    ) -> Result<usize> {
        let label = match &node.labels {
            None => None,
            Some(labels) => Some(single_label(labels)?),
        };
        let n = if let Some(n) = self.bind(node.variable.as_ref(), Role::Node)? {
            if let Some(label) = label
                && self.sources[n].object != ("label", label.to_owned())
            {
                return Err(refused(
                    "multiple labels",
                    "a node has one label in a pattern",
                ));
            }
            n
        } else {
            let (view, object) = match label {
                None => ("nodes".to_owned(), ("view", "nodes".to_owned())),
                Some(label) => match self.object("label", label)? {
                    Some((sql, _)) => (sql, ("label", label.to_owned())),
                    None => return Err(refused(label, "unknown label")),
                },
            };
            let n = self.push(Role::Node, &view, object);
            if let Some(variable) = &node.variable {
                self.vars.insert(name(variable)?.to_owned(), n);
            }
            n
        };
        if let Some((edge, left, rel)) = after {
            let (l, r, e) = (
                self.sources[left].alias.clone(),
                self.sources[n].alias.clone(),
                self.sources[edge].alias.clone(),
            );
            let condition = match rel.direction.kind {
                _ if self.sources[edge].role == Role::Path => {
                    format!("{} = {r}.\"id\"", self.sources[edge].endpoint)
                }
                RelationshipDirection::Right => format!("{e}.\"dst\" = {r}.\"id\""),
                RelationshipDirection::Left => format!("{e}.\"src\" = {r}.\"id\""),
                RelationshipDirection::Undirected | RelationshipDirection::Both => format!(
                    "(({e}.\"src\" = {l}.\"id\" AND {e}.\"dst\" = {r}.\"id\") \
                     OR ({e}.\"dst\" = {l}.\"id\" AND {e}.\"src\" = {r}.\"id\"))"
                ),
                _ => return Err(refused("relationship direction", "not supported")),
            };
            // A node bound earlier is already joined: the edge carries its condition.
            let at = if n > edge { n } else { edge };
            self.sources[at].on.push(condition);
        }
        self.properties(n, node.properties.as_deref(), node.where_clause.as_deref())?;
        Ok(n)
    }

    /// Binds a relationship pattern leaving node source `left`; inside `shortestPath` when
    /// `shortest`.
    fn edge(&mut self, rel: &RelationshipPattern, left: usize, shortest: bool) -> Result<usize> {
        if rel.graph_quantifier.is_some() {
            return Err(refused(
                "graph quantifier",
                "write a bounded [*m..n] inside the brackets",
            ));
        }
        let bounds = rel
            .legacy_quantifier
            .as_ref()
            .map(|q| bounds(&q.kind))
            .transpose()?;
        if let Some(variable) = &rel.variable {
            let var = name(variable)?;
            if shortest {
                return Err(refused(
                    "shortestPath",
                    "a relationship variable; read the path through shortest_path",
                ));
            }
            if self.vars.contains_key(var) {
                return Err(refused(var, "a variable bound twice"));
            }
        }
        let mut types = Vec::new();
        if let Some(labels) = &rel.labels {
            rel_types(labels, &mut types)?;
        }
        let mut stored = Vec::new();
        let mut per_commit = None;
        for t in &types {
            match self.object("rel", t)? {
                Some((_, true)) if matches!(self.view, ViewName::Main) => {
                    return Err(refused(
                        t,
                        "a per-commit relationship is reached at a code@ view",
                    ));
                }
                Some((_, true)) => per_commit = per_commit.or(Some(*t)),
                Some((sql, false)) => stored.push(sql),
                None => return Err(refused(t, "unknown relationship type")),
            }
        }
        // Checked before the stream is chosen: no hop form mixes the two graphs.
        if let Some(t) = per_commit
            && !stored.is_empty()
        {
            return Err(refused(
                t,
                "a per-commit relationship alternates only with per-commit ones",
            ));
        }
        let stream = match (bounds, per_commit) {
            (Some((lower, _)), _) if shortest && lower != 1 => {
                return Err(refused("shortestPath", "the lower bound is 1"));
            }
            (_, _) if shortest => Some(Stream::Pairs),
            (Some((lower, _)), _) => Some(Stream::Hop { lower }),
            (None, Some(_)) => Some(Stream::Edge),
            (None, None) => None,
        };
        let n = if let Some(stream) = stream {
            let upper = bounds.map_or(1, |(_, upper)| upper);
            self.stream(rel, left, &types, upper, stream)?
        } else if let ([t], [sql]) = (types.as_slice(), stored.as_slice()) {
            let n = self.push(Role::Edge, sql, ("rel", (*t).to_owned()));
            self.sources[n].rel = literal(t);
            n
        } else {
            let n = self.push(Role::Edge, "edges", ("view", "edges".to_owned()));
            let alias = self.sources[n].alias.clone();
            self.sources[n].rel = format!("{alias}.\"rel\"");
            if !types.is_empty() {
                let list: Vec<String> = types.iter().map(|t| literal(t)).collect();
                self.sources[n]
                    .on
                    .push(format!("{alias}.\"rel\" IN ({})", list.join(", ")));
            }
            n
        };
        if let Some(variable) = &rel.variable {
            self.vars.insert(name(variable)?.to_owned(), n);
        }
        if self.sources[n].role == Role::Edge {
            let (e, l) = (&self.sources[n].alias, &self.sources[left].alias);
            let condition = match rel.direction.kind {
                RelationshipDirection::Right => format!("{e}.\"src\" = {l}.\"id\""),
                RelationshipDirection::Left => format!("{e}.\"dst\" = {l}.\"id\""),
                RelationshipDirection::Undirected | RelationshipDirection::Both => {
                    format!("({e}.\"src\" = {l}.\"id\" OR {e}.\"dst\" = {l}.\"id\")")
                }
                _ => return Err(refused("relationship direction", "not supported")),
            };
            self.sources[n].on.push(condition);
        }
        self.properties(n, rel.properties.as_deref(), rel.where_clause.as_deref())?;
        Ok(n)
    }

    /// A correlated `expand(left, rels, upper, 1500, dir)` source keeping the `stream` rows;
    /// untyped, it follows every relationship visible at the view.
    fn stream(
        &mut self,
        rel: &RelationshipPattern,
        left: usize,
        types: &[&str],
        upper: u8,
        stream: Stream,
    ) -> Result<usize> {
        let rels = if types.is_empty() {
            let main = matches!(self.view, ViewName::Main);
            let visible: BTreeSet<&str> = self
                .model
                .rows
                .iter()
                .filter(|row| row.first().and_then(text) == Some("rel"))
                .filter(|row| !(main && matches!(row.get(7), Some(Value::Integer(1)))))
                .filter_map(|row| row.get(2).and_then(text))
                .collect();
            visible.into_iter().collect::<Vec<_>>().join(",")
        } else {
            types.join(",")
        };
        let dir = match rel.direction.kind {
            RelationshipDirection::Right => "out",
            RelationshipDirection::Left => "in",
            RelationshipDirection::Undirected | RelationshipDirection::Both => "both",
            _ => return Err(refused("relationship direction", "not supported")),
        };
        let l = self.sources[left].alias.clone();
        let call = format!(
            "expand({l}.\"id\", {}, {upper}, {ROW_CEILING}, '{dir}')",
            literal(&rels)
        );
        let n = self.push(Role::Path, "", ("view", "expand".to_owned()));
        let e = self.sources[n].alias.clone();
        let source = &mut self.sources[n];
        source.view = call;
        source.endpoint = format!("{e}.\"id\"");
        match stream {
            Stream::Hop { lower } if lower > 1 => source.on.push(format!(
                "({e}.\"kind\" = 'edge' OR {e}.\"depth\" >= {lower})"
            )),
            Stream::Hop { .. } => {}
            Stream::Pairs => source.on.push(format!("{e}.\"kind\" = 'node'")),
            Stream::Edge => {
                source.on.push(format!("{e}.\"kind\" = 'edge'"));
                source.rel = format!("{e}.\"rel\"");
                // Edge rows run from `from_id` to `id` in the edge's own direction.
                source.endpoint = match dir {
                    "out" => format!("{e}.\"id\""),
                    "in" => format!("{e}.\"from_id\""),
                    _ => format!(
                        "CASE WHEN {e}.\"from_id\" = {l}.\"id\" THEN {e}.\"id\" \
                         ELSE {e}.\"from_id\" END"
                    ),
                };
            }
        }
        Ok(n)
    }

    /// Inline `{key: value}` properties and a pattern `WHERE` become filters.
    fn properties(&mut self, n: usize, map: Option<&Expr>, filter: Option<&Expr>) -> Result<()> {
        match map.map(|m| &m.kind) {
            None => {}
            Some(ExprKind::Map(entries)) => {
                for entry in entries {
                    let column = self.property(n, name(&entry.key)?)?;
                    let value = self.expr(&entry.value, 0)?;
                    self.filters.push(format!("({column} = {value})"));
                }
            }
            Some(ExprKind::Parameter(_)) => {
                return Err(refused(
                    "property map parameter",
                    "write the properties inline",
                ));
            }
            Some(_) => return Err(refused("property map", "write the properties inline")),
        }
        if let Some(filter) = filter {
            let filter = self.expr(filter, 0)?;
            self.filters.push(filter);
        }
        Ok(())
    }

    /// The SQL for property `key` of source `n`: a column of its own view, else a core field
    /// of its `nodes` or `edges` row.
    fn property(&mut self, n: usize, key: &str) -> Result<String> {
        if self.sources[n].role == Role::Path {
            if !PATH_COLUMNS.contains(&key) {
                return Err(refused(key, "unknown property"));
            }
            return Ok(format!("{}.{}", self.sources[n].alias, identifier(key)));
        }
        let (kind, declared) = &self.sources[n].object;
        if let Some(column) = self.column(kind, declared, key) {
            return Ok(format!("{}.{}", self.sources[n].alias, identifier(&column)));
        }
        let core = match self.sources[n].role {
            Role::Node => "nodes",
            Role::Edge | Role::Path => "edges",
        };
        let Some(column) = self.column("view", core, key) else {
            return Err(refused(key, "unknown property"));
        };
        // `c<n>` joins the core row of source `g<n>`.
        let alias = self.sources[n]
            .core
            .get_or_insert_with(|| identifier(&format!("c{n}")));
        Ok(format!("{alias}.{}", identifier(&column)))
    }

    fn expr(&mut self, e: &Expr, nesting: u64) -> Result<String> {
        if nesting > MAX_NESTING {
            return Err(limit("pattern_depth", MAX_NESTING + 1));
        }
        let sub = |e: &Expr, this: &mut Self| this.expr(e, nesting + 1);
        Ok(match &e.kind {
            ExprKind::Literal(l) => match &l.kind {
                LiteralKind::Null => "NULL".into(),
                LiteralKind::Boolean(b) => if *b { "1" } else { "0" }.into(),
                LiteralKind::Integer(i) => {
                    let (digits, radix) = match i.radix {
                        IntegerRadix::Decimal => (i.text.as_str(), 10),
                        IntegerRadix::Hexadecimal => (i.text.get(2..).unwrap_or_default(), 16),
                        IntegerRadix::Octal => (i.text.get(2..).unwrap_or_default(), 8),
                        _ => return Err(refused("integer literal", "unknown radix")),
                    };
                    i64::from_str_radix(&digits.replace('_', ""), radix)
                        .map_err(|_| refused("integer literal", "outside the 64-bit range"))?
                        .to_string()
                }
                LiteralKind::Float(f) => {
                    let v: f64 = f
                        .text
                        .replace('_', "")
                        .parse()
                        .map_err(|_| refused("float literal", "not a number"))?;
                    if !v.is_finite() {
                        return Err(refused("float literal", "not finite"));
                    }
                    format!("{v:?}")
                }
                LiteralKind::String(s) => {
                    if s.value.contains('\0') {
                        return Err(refused("string literal", "embedded NUL"));
                    }
                    literal(&s.value)
                }
                _ => return Err(refused("literal", "outside the pattern language")),
            },
            ExprKind::Parameter(p) => match &p.name {
                ParameterName::Positional(n) => match n.parse::<u32>() {
                    Ok(slot) if slot > 0 => format!("?{slot}"),
                    _ => {
                        return Err(refused(
                            &format!("parameter ${n}"),
                            "parameters number from $1",
                        ));
                    }
                },
                ParameterName::Named(_) => {
                    return Err(refused("named parameter", "use numbered parameters $1..$N"));
                }
                _ => return Err(refused("parameter", "use numbered parameters $1..$N")),
            },
            ExprKind::Variable(v) => {
                let var = name(v)?;
                match self.vars.get(var) {
                    Some(&n) if self.sources[n].role == Role::Node => {
                        format!("{}.\"id\"", self.sources[n].alias)
                    }
                    Some(_) => {
                        return Err(refused(var, "a relationship is read by its properties"));
                    }
                    None => return Err(refused(var, "unknown variable")),
                }
            }
            ExprKind::Property { expression, key } => {
                let ExprKind::Variable(v) = &expression.kind else {
                    return Err(refused("property access", "read a property of a variable"));
                };
                let var = name(v)?;
                let Some(&n) = self.vars.get(var) else {
                    return Err(refused(var, "unknown variable"));
                };
                self.property(n, name(key)?)?
            }
            ExprKind::Parenthesized(inner) => sub(inner, self)?,
            ExprKind::Unary { operator, operand } => {
                let operand = sub(operand, self)?;
                match operator.kind {
                    UnaryOperator::Not => format!("(NOT {operand})"),
                    UnaryOperator::Minus => format!("(- {operand})"),
                    _ => return Err(refused("unary +", "outside the pattern language")),
                }
            }
            ExprKind::Binary {
                left,
                operator,
                right,
            } => {
                let op = match operator.kind {
                    B::Or => "OR",
                    B::And => "AND",
                    B::Equal => "=",
                    B::NotEqual => "<>",
                    B::Less => "<",
                    B::LessEqual => "<=",
                    B::Greater => ">",
                    B::GreaterEqual => ">=",
                    B::In => "IN",
                    other => return Err(refused(operator_name(other), "not lowered yet")),
                };
                let l = sub(left, self)?;
                let r = if op == "IN" {
                    let ExprKind::List(items) = &right.kind else {
                        return Err(refused("IN", "the right side is a literal list"));
                    };
                    let mut list = Vec::with_capacity(items.len());
                    for item in items {
                        list.push(sub(item, self)?);
                    }
                    format!("({})", list.join(", "))
                } else {
                    sub(right, self)?
                };
                format!("({l} {op} {r})")
            }
            ExprKind::Is {
                expression,
                negated,
                predicate: open_cypher::ast::IsPredicate::Null,
            } => {
                let inner = sub(expression, self)?;
                format!("({inner} IS {}NULL)", if *negated { "NOT " } else { "" })
            }
            other => return Err(refused(expr_name(other), "not lowered yet")),
        })
    }

    fn select(&mut self, p: &ProjectionClause) -> Result<String> {
        if p.quantifier.is_some() {
            return Err(refused("DISTINCT", "not lowered yet"));
        }
        if p.order_by.is_some() {
            return Err(refused("ORDER BY", "not lowered yet"));
        }
        if p.skip.is_some() || p.offset.is_some() {
            return Err(refused("SKIP", "not lowered yet"));
        }
        if p.limit.is_some() {
            return Err(refused("LIMIT", "not lowered yet"));
        }
        let mut seen = BTreeSet::new();
        let mut items = Vec::with_capacity(p.items.len());
        for item in &p.items {
            let ProjectionItemKind::Expression {
                expression,
                alias: Some(alias),
            } = &item.kind
            else {
                return Err(refused("COLUMNS", "each item is <expression> AS <alias>"));
            };
            let alias = name(alias)?;
            // SQLite folds ASCII case in names: `x` and `X` are one column.
            if !seen.insert(alias.to_ascii_lowercase()) {
                return Err(refused("COLUMNS", "each alias names one column"));
            }
            let value = self.expr(expression, 0)?;
            items.push(format!("{value} AS {}", identifier(alias)));
        }
        // Each source adds its view, alias, joins and keywords; the filters are joined once.
        let size = items.iter().map(String::len).sum::<usize>()
            + self
                .sources
                .iter()
                .map(|s| {
                    s.view.len()
                        + 2 * s.alias.len()
                        + s.on.iter().map(|o| o.len() + 5).sum::<usize>()
                        + 160
                })
                .sum::<usize>()
            + self.filters.iter().map(|f| f.len() + 5).sum::<usize>()
            + 32;
        charge(&mut self.lease, size as u64)?;
        let mut sql = String::with_capacity(size);
        let _ = write!(sql, "(SELECT {}", items.join(", "));
        for (i, s) in self.sources.iter().enumerate() {
            if i == 0 {
                let _ = write!(sql, " FROM {} AS {}", s.view, s.alias);
            } else if s.on.is_empty() {
                let _ = write!(sql, " JOIN {} AS {}", s.view, s.alias);
            } else {
                let _ = write!(
                    sql,
                    " JOIN {} AS {} ON {}",
                    s.view,
                    s.alias,
                    s.on.join(" AND ")
                );
            }
            if let Some(core) = &s.core {
                let on = match s.role {
                    Role::Node => format!("{core}.\"id\" = {}.\"id\"", s.alias),
                    Role::Edge | Role::Path => format!(
                        "{core}.\"src\" = {0}.\"src\" AND {core}.\"dst\" = {0}.\"dst\" \
                         AND {core}.\"rel\" = {1}",
                        s.alias, s.rel
                    ),
                };
                let view = match s.role {
                    Role::Node => "nodes",
                    Role::Edge | Role::Path => "edges",
                };
                let _ = write!(sql, " JOIN temp.{} AS {core} ON {on}", identifier(view));
            }
        }
        if !self.filters.is_empty() {
            let _ = write!(sql, " WHERE {}", self.filters.join(" AND "));
        }
        sql.push(')');
        Ok(sql)
    }
}

/// The `(lower, upper)` hops of a `[*m..n]` quantifier: the upper bound is required, the lower
/// one defaults to 1, and both lie in 1..=255 (the `expand` depth range).
fn bounds(q: &QuantifierKind) -> Result<(u8, u8)> {
    let (lower, upper) = match q {
        QuantifierKind::Fixed(n) => (Some(n), n),
        QuantifierKind::Range {
            lower,
            upper: Some(upper),
        } => (lower.as_ref(), upper),
        QuantifierKind::ZeroOrMore
        | QuantifierKind::OneOrMore
        | QuantifierKind::Range { upper: None, .. } => {
            return Err(refused("unbounded [*]", "write an upper bound, [*m..n]"));
        }
        _ => return Err(refused("quantifier", "write a bounded [*m..n]")),
    };
    let hops = |n: &str| {
        n.parse::<u8>()
            .map_err(|_| refused("variable-length bounds", "at most 255 hops"))
    };
    let lower = lower.map_or(Ok(1), |n| hops(n))?;
    let upper = hops(upper)?;
    if lower == 0 {
        return Err(refused(
            "zero-length relationship",
            "a variable-length hop starts at 1",
        ));
    }
    if lower > upper {
        return Err(refused(
            "variable-length bounds",
            "the lower bound exceeds the upper one",
        ));
    }
    Ok((lower, upper))
}

/// The one label name of a node pattern.
fn single_label(labels: &LabelExpression) -> Result<&str> {
    match &labels.kind {
        LabelExpressionKind::Name(n) => name(n),
        LabelExpressionKind::Parenthesized(inner) => single_label(inner),
        LabelExpressionKind::And(_) => Err(refused(
            "multiple labels",
            "a node has one label in a pattern",
        )),
        LabelExpressionKind::Or(_) => Err(refused(
            "label alternation",
            "a node has one label in a pattern",
        )),
        LabelExpressionKind::Not(_) => {
            Err(refused("label negation", "outside the pattern language"))
        }
        LabelExpressionKind::Wildcard => {
            Err(refused("label wildcard", "outside the pattern language"))
        }
        _ => Err(refused("label expression", "outside the pattern language")),
    }
}

/// The relationship types of `[:A|B]`, in written order.
fn rel_types<'a>(labels: &'a LabelExpression, out: &mut Vec<&'a str>) -> Result<()> {
    match &labels.kind {
        LabelExpressionKind::Name(n) => out.push(name(n)?),
        LabelExpressionKind::Parenthesized(inner) => rel_types(inner, out)?,
        LabelExpressionKind::Or(parts) => {
            for part in parts {
                rel_types(part, out)?;
            }
        }
        LabelExpressionKind::And(_) => {
            return Err(refused(
                "relationship type conjunction",
                "an edge has one type",
            ));
        }
        LabelExpressionKind::Not(_) => {
            return Err(refused(
                "relationship type negation",
                "outside the pattern language",
            ));
        }
        LabelExpressionKind::Wildcard => {
            return Err(refused(
                "relationship type wildcard",
                "omit the type instead",
            ));
        }
        _ => {
            return Err(refused(
                "relationship type expression",
                "outside the pattern language",
            ));
        }
    }
    Ok(())
}

fn factor_name(factor: Option<&PathFactorKind>) -> &'static str {
    match factor {
        None => "pattern",
        Some(PathFactorKind::Node(_)) => "node pattern",
        Some(PathFactorKind::Relationship(_)) => "relationship pattern",
        Some(PathFactorKind::QuantifiedNode { .. }) => "quantified node",
        Some(PathFactorKind::Parenthesized { .. }) => "parenthesized path pattern",
        Some(PathFactorKind::Subpath { .. }) => "path binding",
        Some(PathFactorKind::LegacyShortest { all: true, .. }) => "allShortestPaths",
        Some(PathFactorKind::LegacyShortest { all: false, .. }) => "shortestPath",
        Some(_) => "path pattern",
    }
}

fn operator_name(op: B) -> &'static str {
    match op {
        B::Xor => "XOR",
        B::RegexMatch => "=~",
        B::StartsWith => "STARTS WITH",
        B::EndsWith => "ENDS WITH",
        B::Contains => "CONTAINS",
        B::Add => "+",
        B::Subtract => "-",
        B::Multiply => "*",
        B::Divide => "/",
        B::Remainder => "%",
        B::Power => "^",
        B::Concat => "||",
        _ => "operator",
    }
}

fn expr_name(e: &ExprKind) -> &'static str {
    match e {
        ExprKind::Wildcard => "*",
        ExprKind::List(_) => "list",
        ExprKind::Map(_) => "map",
        ExprKind::MapProjection(_) => "map projection",
        ExprKind::Is { .. } => "IS predicate",
        ExprKind::DynamicProperty { .. } => "dynamic property",
        ExprKind::Index { .. } => "list index",
        ExprKind::Slice { .. } => "list slice",
        ExprKind::Function(_) => "function call",
        ExprKind::Case(_) => "CASE",
        ExprKind::ListComprehension(_) => "list comprehension",
        ExprKind::PatternComprehension(_) => "pattern comprehension",
        ExprKind::Reduce(_) => "reduce",
        ExprKind::QuantifiedPredicate(_) => "quantified predicate",
        ExprKind::Subquery(_) => "subquery",
        ExprKind::Pattern(_) => "pattern predicate",
        ExprKind::Error(_) => "pattern syntax",
        _ => "expression",
    }
}

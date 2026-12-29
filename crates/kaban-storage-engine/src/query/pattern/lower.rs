//! One Cypher query, parsed with the pinned openCypher parser, lowered to one SQL subquery over
//! the public views. The match below is exhaustive over what is supported; every other syntax
//! node, including the parser's `#[non_exhaustive]` fallthroughs, is refused by its name, so a
//! valid prefix is never lowered with the rest dropped.
use super::super::functions::FUNCTIONS;
use super::super::model::Model;
use super::super::{ROW_CEILING, charge, limit, refused};
use crate::rollup::{identifier, literal};
use kaban_core::query_budget::{BudgetLease, QueryBudget};
use kaban_core::{Result, ViewName};
use kaban_vtab::Value;
use open_cypher::ast::{
    BinaryOperator as B, ClauseKind, Expr, ExprKind, FunctionInvocation, IntegerRadix,
    LabelExpression, LabelExpressionKind, LiteralKind, MatchClause, Name, NodePattern, NullOrder,
    ParameterName, PathFactor, PathFactorKind, PathMode, Pattern, ProjectionClause,
    ProjectionItemKind, QuantifierKind, QueryKind, RelationshipDirection, RelationshipPattern,
    SetQuantifier, SingleQuery, SortDirection, StatementKind, SubqueryExpressionKind,
    UnaryOperator, UnionOperator, WithClause,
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
    let parsed = match open_cypher::parse(cypher) {
        Ok(parsed) => parsed,
        Err(e) => {
            if let Some(construct) = excluded(cypher, budget)? {
                return Err(refused(construct, "outside the pattern language"));
            }
            let reason = e
                .diagnostics()
                .first()
                .map_or_else(|| "invalid pattern".to_owned(), |d| d.message.clone());
            return Err(refused("pattern syntax", &reason));
        }
    };
    let [statement] = parsed.program.statements.as_slice() else {
        return Err(refused(
            "statements",
            "one pattern query per GRAPH_TABLE clause",
        ));
    };
    let StatementKind::Query(query) = &statement.kind else {
        let construct = excluded(cypher, budget)?.unwrap_or("pattern syntax");
        return Err(refused(construct, "not a query"));
    };
    if query.mode.is_some() {
        return Err(refused("EXPLAIN", "a pattern query has no execution mode"));
    }
    let QueryKind::Regular(regular) = &query.query.kind else {
        return Err(refused("pattern syntax", "not a query"));
    };
    let (head, names, mut lease) = single(&regular.head, model, view, budget)?;
    if regular.unions.is_empty() {
        return Ok(head);
    }
    // Each arm is its own scope; the arms' leases hold their text until the union is built.
    let mut arms = Vec::with_capacity(regular.unions.len());
    charge(&mut lease, head.len() as u64 + 16)?;
    let mut sql = format!("(SELECT * FROM {head}");
    let mut first = None;
    for branch in &regular.unions {
        budget.check()?;
        let operator = match branch.operator.kind {
            UnionOperator::All => "UNION ALL",
            UnionOperator::Default | UnionOperator::Distinct => "UNION",
            _ => return Err(refused("UNION", "UNION or UNION ALL")),
        };
        if *first.get_or_insert(operator) != operator {
            return Err(refused("UNION", "UNION and UNION ALL never mix"));
        }
        let (arm, arm_names, arm_lease) = single(&branch.query, model, view, budget)?;
        if arm_names != names {
            return Err(refused("UNION", "every arm returns the same column names"));
        }
        charge(&mut lease, arm.len() as u64 + 32)?;
        let _ = write!(sql, " {operator} SELECT * FROM {arm}");
        arms.push(arm_lease);
    }
    sql.push(')');
    Ok(sql)
}

/// The first excluded clause keyword in `cypher`, read token by token as the clause scanner
/// reads it (never inside a string, name or comment): it names a refusal the parser rejects
/// before the lowering can.
fn excluded(cypher: &str, budget: &QueryBudget) -> Result<Option<&'static str>> {
    const WORDS: [(&str, &str); 16] = [
        ("alter", "ALTER"),
        ("call", "CALL"),
        ("create", "CREATE"),
        ("delete", "DELETE"),
        ("deny", "DENY"),
        ("detach", "DELETE"),
        ("drop", "DROP"),
        ("foreach", "FOREACH"),
        ("grant", "GRANT"),
        ("load", "LOAD CSV"),
        ("merge", "MERGE"),
        ("remove", "REMOVE"),
        ("revoke", "REVOKE"),
        ("set", "SET"),
        ("show", "SHOW"),
        ("terminate", "TERMINATE"),
    ];
    let b = cypher.as_bytes();
    let mut poll = super::Poll::new(budget);
    let mut at = 0;
    while at < b.len() {
        poll.tick()?;
        let blank = super::space(b, at);
        if blank > 0 {
            at += blank;
            continue;
        }
        // The clause scanner already read these tokens: none is unterminated.
        let next = super::cypher_token(b, at, &mut poll)?;
        let token = &b[at..next];
        if let Some((_, construct)) = WORDS
            .iter()
            .find(|(word, _)| token.eq_ignore_ascii_case(word.as_bytes()))
        {
            return Ok(Some(construct));
        }
        at = next;
    }
    Ok(None)
}

/// One query of a UNION in a fresh scope: its clauses, then its `RETURN` as one subquery, the
/// Cypher names of its columns and the lease charged for its text.
fn single(
    query: &SingleQuery,
    model: &Model,
    view: &ViewName,
    budget: &QueryBudget,
) -> Result<(String, Vec<String>, BudgetLease)> {
    let mut lowering = Lowering::new(model, view, budget)?;
    let clauses = &query.kind.clauses;
    for (i, clause) in clauses.iter().enumerate() {
        budget.check()?;
        match &clause.kind {
            ClauseKind::Match(m) => lowering.pattern(m)?,
            ClauseKind::With(w) => lowering.with(w)?,
            ClauseKind::Return(r) if i + 1 == clauses.len() => {
                let (sql, carried) = lowering.select(&r.projection, false)?;
                let names = carried
                    .into_iter()
                    .map(|c| match c {
                        Carry::Node(name, _) | Carry::Value(name) => name,
                    })
                    .collect();
                return Ok((sql, names, lowering.lease));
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
    /// The rows of the scope before a `WITH`, read only through the bindings it carries.
    Scope,
}

/// How a source joins the sources before it.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Join {
    Inner,
    /// A node carried across `WITH`, read again by id: null when an OPTIONAL MATCH left it so.
    Carried,
    /// A source of OPTIONAL MATCH branch `n`.
    Optional(usize),
    /// A source of the query around an `EXISTS` subquery: read there by its alias, not joined.
    Outer,
}

/// The sources `first..end` of one OPTIONAL MATCH and the filters of its pattern and `WHERE`.
struct Branch {
    first: usize,
    end: usize,
    filters: Vec<String>,
}

/// What one `WITH` item carries into the next scope, by name.
enum Carry {
    /// A node variable and its label, read again from its view by id.
    Node(String, Option<String>),
    /// A projected value.
    Value(String),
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
#[derive(Clone)]
struct Source {
    role: Role,
    alias: String,
    /// The quoted public view or the table-function call the source reads.
    view: String,
    /// The model object whose columns the view publishes: (`kind`, declared name).
    object: (&'static str, String),
    /// The join condition on the sources before it (none for the first).
    on: Vec<String>,
    join: Join,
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
    /// Node and relationship variables in scope, by source.
    vars: BTreeMap<String, usize>,
    /// Value variables a `WITH` projected, as SQL.
    values: BTreeMap<String, String>,
    sources: Vec<Source>,
    filters: Vec<String>,
    branches: Vec<Branch>,
    /// Inside an OPTIONAL MATCH: the variables bound before it stay bound whatever it matches.
    optional: bool,
    /// Inside a projection item: whether an aggregate was lowered; `None` where none may be.
    aggregates: Option<bool>,
    /// Variable and property reads lowered so far, outside aggregate arguments: an item holding
    /// an aggregate reads none of its own.
    references: usize,
    /// Inside an EXISTS: the sources bound outside it (the first `inherited`); only reads of
    /// those count as [`Self::references`]. Every source outside an EXISTS.
    inherited: usize,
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

impl<'a> Lowering<'a> {
    fn new(model: &'a Model, view: &'a ViewName, budget: &'a QueryBudget) -> Result<Self> {
        Ok(Self {
            model,
            view,
            budget,
            lease: budget.reserve(0)?,
            vars: BTreeMap::new(),
            values: BTreeMap::new(),
            sources: Vec::new(),
            filters: Vec::new(),
            branches: Vec::new(),
            optional: false,
            aggregates: None,
            references: 0,
            inherited: usize::MAX,
        })
    }

    /// Records a read of source `n` when it is bound outside the EXISTS being lowered.
    fn read(&mut self, n: usize) {
        if n < self.inherited {
            self.references += 1;
        }
    }

    /// The SQL view name of the model object `kind`/`declared`, and whether it is per-commit.
    fn object(&self, kind: &str, declared: &str) -> Result<Option<(String, bool)>> {
        let mut found: Option<(String, bool)> = None;
        let mut poll = super::Poll::new(self.budget);
        for row in &self.model.rows {
            poll.tick()?;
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
    fn column(&self, kind: &str, declared: &str, column: &str) -> Result<Option<String>> {
        let mut poll = super::Poll::new(self.budget);
        for row in &self.model.rows {
            poll.tick()?;
            if row.first().and_then(text) == Some(kind)
                && row.get(2).and_then(text) == Some(declared)
                && row.get(6).and_then(text) == Some("column")
                && row.get(4).and_then(text) == Some(column)
            {
                return Ok(row.get(5).and_then(text).map(str::to_owned));
            }
        }
        Ok(None)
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
            join: Join::Inner,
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
        if self.values.contains_key(var) {
            return Err(refused(var, "a value, not a node or relationship"));
        }
        match self.vars.get(var) {
            Some(&n) if self.sources[n].role == role && role == Role::Node => {
                // An endpoint bound before reads it, as an EXISTS endpoint reads its outer node.
                self.read(n);
                Ok(Some(n))
            }
            Some(_) => Err(refused(var, "a variable bound twice")),
            None => Ok(None),
        }
    }

    /// One MATCH; an OPTIONAL one becomes a [`Branch`] of the sources and filters it adds.
    fn pattern(&mut self, m: &MatchClause) -> Result<()> {
        let (first, mark) = (self.sources.len(), self.filters.len());
        if m.optional && first == 0 {
            return Err(refused(
                "OPTIONAL MATCH",
                "an OPTIONAL MATCH follows a MATCH",
            ));
        }
        self.optional = m.optional;
        // Inside the branch a variable gaining a label reads the labelled source; after it the
        // variables bound before it read their own sources again.
        let outer = m.optional.then(|| self.vars.clone());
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
        self.path(&m.pattern)?;
        if let Some(w) = &m.where_clause {
            let filter = self.expr(w, 0)?;
            self.filters.push(filter);
        }
        if m.optional {
            let end = self.sources.len();
            if end == first {
                return Err(refused(
                    "OPTIONAL MATCH",
                    "an OPTIONAL MATCH binds a new node or relationship",
                ));
            }
            let branch = self.branches.len();
            for s in &mut self.sources[first..] {
                s.join = Join::Optional(branch);
            }
            let filters = self.filters.split_off(mark);
            self.branches.push(Branch {
                first,
                end,
                filters,
            });
            self.vars.extend(outer.unwrap_or_default());
            self.optional = false;
        }
        Ok(())
    }

    /// One connected pattern: its node and relationship sources and its filters, each
    /// relationship bound at most once.
    fn path(&mut self, pattern: &Pattern) -> Result<()> {
        let [part] = pattern.parts.as_slice() else {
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
            Role::Node | Role::Edge | Role::Scope => (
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
        Ok(())
    }

    /// A node source reading `label`'s view, or every node without one.
    fn node_view(&mut self, label: Option<&str>) -> Result<usize> {
        let (view, object) = match label {
            None => ("nodes".to_owned(), ("view", "nodes".to_owned())),
            Some(label) => match self.object("label", label)? {
                Some((sql, _)) => (sql, ("label", label.to_owned())),
                None => return Err(refused(label, "unknown label")),
            },
        };
        Ok(self.push(Role::Node, &view, object))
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
            // A mandatory MATCH of a node that may be null (an OPTIONAL MATCH left it so) keeps
            // only the rows where it is present.
            if !self.optional && self.sources[n].join != Join::Inner {
                let filter = present(&self.sources[n]);
                self.filters.push(filter);
            }
            match label {
                Some(label) if self.sources[n].object != ("label", label.to_owned()) => {
                    if self.sources[n].object.0 == "label" {
                        return Err(refused(
                            "multiple labels",
                            "a node has one label in a pattern",
                        ));
                    }
                    // A variable bound without a label gains one: its label's view, by id.
                    let labelled = self.node_view(Some(label))?;
                    let on = format!(
                        "{}.\"id\" = {}.\"id\"",
                        self.sources[labelled].alias, self.sources[n].alias
                    );
                    self.sources[labelled].on.push(on);
                    if let Some(variable) = &node.variable {
                        self.vars.insert(name(variable)?.to_owned(), labelled);
                    }
                    labelled
                }
                _ => n,
            }
        } else {
            let n = self.node_view(label)?;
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
            if self.vars.contains_key(var) || self.values.contains_key(var) {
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
            let mut poll = super::Poll::new(self.budget);
            let mut visible = BTreeSet::new();
            for row in &self.model.rows {
                poll.tick()?;
                if row.first().and_then(text) == Some("rel")
                    && !(main && matches!(row.get(7), Some(Value::Integer(1))))
                    && let Some(rel) = row.get(2).and_then(text)
                {
                    visible.insert(rel);
                }
            }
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
        // A start an OPTIONAL MATCH left null reaches nothing: `expand` reads a NULL `src` as no
        // node at all.
        let call = format!(
            "main.expand({l}.\"id\", {}, {upper}, {ROW_CEILING}, '{dir}')",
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
        if let Some(column) = self.column(kind, declared, key)? {
            return Ok(format!("{}.{}", self.sources[n].alias, identifier(&column)));
        }
        let core = match self.sources[n].role {
            Role::Node | Role::Scope => "nodes",
            Role::Edge | Role::Path => "edges",
        };
        let Some(column) = self.column("view", core, key)? else {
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
                if let Some(len) = self.values.get(var).map(String::len) {
                    self.references += 1;
                    // A projected value may be long (a CASE): each copy is charged first.
                    charge(&mut self.lease, len as u64)?;
                    return Ok(self.values[var].clone());
                }
                match self.vars.get(var) {
                    Some(&n) if self.sources[n].role == Role::Node => {
                        self.read(n);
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
                self.read(n);
                self.property(n, name(key)?)?
            }
            ExprKind::Parenthesized(inner) => sub(inner, self)?,
            ExprKind::Unary { operator, operand } => {
                if operator.kind == UnaryOperator::Not && pattern_predicate(operand) {
                    return Err(refused(
                        "negated pattern predicate",
                        "outside the pattern language",
                    ));
                }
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
                let r = match &right.kind {
                    ExprKind::List(items) if op == "IN" => {
                        let mut list = Vec::with_capacity(items.len());
                        for item in items {
                            list.push(sub(item, self)?);
                        }
                        format!("({})", list.join(", "))
                    }
                    ExprKind::Function(f) if op == "IN" => self.call(f, nesting, true)?,
                    _ if op == "IN" => {
                        return Err(refused(
                            "IN",
                            "the right side is a literal list or a table function",
                        ));
                    }
                    _ => sub(right, self)?,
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
            ExprKind::Function(f) => self.function(f, nesting)?,
            ExprKind::Case(c) => {
                // Each append is charged before it is written: `WHEN 1, 2 THEN x` of a simple
                // CASE is one WHEN per operand, so `x` is copied once per operand.
                let mut sql = String::from("(CASE");
                if let Some(operand) = &c.operand {
                    let operand = sub(operand, self)?;
                    charge(&mut self.lease, operand.len() as u64 + 1)?;
                    let _ = write!(sql, " {operand}");
                }
                for alternative in &c.alternatives {
                    let then = sub(&alternative.then, self)?;
                    for when in &alternative.when {
                        let when = sub(when, self)?;
                        charge(&mut self.lease, (when.len() + then.len()) as u64 + 12)?;
                        let _ = write!(sql, " WHEN {when} THEN {then}");
                    }
                }
                if let Some(e) = &c.else_expression {
                    let e = sub(e, self)?;
                    charge(&mut self.lease, e.len() as u64 + 6)?;
                    let _ = write!(sql, " ELSE {e}");
                }
                sql.push_str(" END)");
                sql
            }
            ExprKind::Subquery(q) if q.kind.kind == SubqueryExpressionKind::Exists => {
                self.exists(|child| {
                    let QueryKind::Regular(regular) = &q.query.kind else {
                        return Err(refused("EXISTS", "not a query"));
                    };
                    if !regular.unions.is_empty() {
                        return Err(refused("UNION", "outside an EXISTS subquery"));
                    }
                    for clause in &regular.head.kind.clauses {
                        child.budget.check()?;
                        match &clause.kind {
                            ClauseKind::Match(m) if !m.optional => child.pattern(m)?,
                            other => {
                                return Err(refused(
                                    clause_name(other),
                                    "an EXISTS subquery holds MATCH clauses only",
                                ));
                            }
                        }
                    }
                    Ok(())
                })?
            }
            other => return Err(refused(expr_name(other), "not lowered yet")),
        })
    }

    /// An aggregate (`count`, `sum`, `avg`, `min`, `max` and `collect`, a JSON array of the
    /// non-null values) inside a projection item only and never nested; `exists(pattern)`; or
    /// a GRA-01 function as a value.
    fn function(&mut self, f: &FunctionInvocation, nesting: u64) -> Result<String> {
        let [function] = f.name.parts.as_slice() else {
            return Err(refused("function call", "outside the pattern language"));
        };
        let function = name(function)?;
        let lowered = function.to_ascii_lowercase();
        let sql = match lowered.as_str() {
            "count" | "sum" | "avg" | "min" | "max" => lowered.as_str(),
            "collect" => "json_group_array",
            "exists" => {
                let [
                    Expr {
                        kind: ExprKind::Pattern(pattern),
                        ..
                    },
                ] = f.arguments.as_slice()
                else {
                    return Err(refused(function, "takes one pattern"));
                };
                return self.exists(|child| child.path(pattern));
            }
            _ => return self.call(f, nesting, false),
        };
        if self.aggregates.is_none() {
            return Err(refused(
                function,
                "an aggregate is a WITH or COLUMNS item, never nested",
            ));
        }
        let distinct = match f.quantifier.as_ref().map(|q| q.kind) {
            None | Some(SetQuantifier::All) => "",
            Some(SetQuantifier::Distinct) => "DISTINCT ",
            Some(_) => return Err(refused("set quantifier", "outside the pattern language")),
        };
        let argument = match f.arguments.as_slice() {
            [star]
                if sql == "count"
                    && distinct.is_empty()
                    && matches!(star.kind, ExprKind::Wildcard) =>
            {
                "*".to_owned()
            }
            [argument] => {
                self.aggregates = None;
                let references = self.references;
                let argument = self.expr(argument, nesting + 1)?;
                self.references = references;
                argument
            }
            _ => return Err(refused(function, "takes one argument")),
        };
        self.aggregates = Some(true);
        // `collect` copies its argument twice.
        charge(&mut self.lease, 2 * argument.len() as u64 + 64)?;
        Ok(match sql {
            "json_group_array" => format!(
                "json_group_array({distinct}{argument}) FILTER (WHERE {argument} IS NOT NULL)"
            ),
            // Cypher sums no values to 0.
            "sum" => format!("coalesce(sum({distinct}{argument}), 0)"),
            _ => format!("{sql}({distinct}{argument})"),
        })
    }

    /// A GRA-01 function or `search` (GRA-01 from Cypher): arguments in the SQL order, a node
    /// variable standing for its id. A one-row function is its value; a ranked one takes the
    /// node first and is that node's value; a multi-row one is only the right side of `IN`
    /// (`set`), its node rows.
    fn call(&mut self, f: &FunctionInvocation, nesting: u64, set: bool) -> Result<String> {
        let [function] = f.name.parts.as_slice() else {
            return Err(refused("function call", "outside the pattern language"));
        };
        let function = name(function)?;
        let lowered = function.to_ascii_lowercase();
        let Some(&(sql, call)) = CALLS.iter().find(|(n, _)| *n == lowered) else {
            return Err(refused(function, "not lowered yet"));
        };
        if f.quantifier.is_some() {
            return Err(refused(function, "takes no ALL or DISTINCT"));
        }
        // The SQL signature's argument count, after the node a ranked lookup takes first.
        let ranked = usize::from(matches!(call, Call::Ranked(_)));
        let Some(given) = f.arguments.len().checked_sub(ranked) else {
            return Err(refused(function, "takes the node first"));
        };
        let (required, most) = FUNCTIONS
            .iter()
            .find(|(n, _)| *n == sql)
            .map_or(&[][..], |(_, columns)| columns)
            .iter()
            .filter_map(|c| c.argument.as_ref())
            .fold((0, 0), |(r, m), a| (r + usize::from(a.required), m + 1));
        if !(required..=most).contains(&given) {
            return Err(refused(
                function,
                &format!(
                    "takes {} arguments",
                    if required == most {
                        format!("{}", required + ranked)
                    } else {
                        format!("{} to {}", required + ranked, most + ranked)
                    }
                ),
            ));
        }
        // An aggregate never nests inside a call's arguments.
        let aggregates = self.aggregates.take();
        let mut args = Vec::with_capacity(f.arguments.len());
        for argument in &f.arguments {
            args.push(self.expr(argument, nesting + 1)?);
        }
        self.aggregates = aggregates;
        // Qualified, so that an outer CTE of the same name never stands in for the function.
        Ok(match (call, set) {
            (Call::Row(column), false) => {
                format!("(SELECT \"{column}\" FROM main.{sql}({}))", args.join(", "))
            }
            (Call::Ranked(column), false) => {
                let node = args.remove(0);
                format!(
                    "(SELECT \"{column}\" FROM main.{sql}({}) WHERE \"id\" = {node})",
                    args.join(", ")
                )
            }
            (Call::Rows(filter), true) => {
                format!(
                    "(SELECT \"id\" FROM main.{sql}({}){filter})",
                    args.join(", ")
                )
            }
            (Call::Rows(_), false) => {
                return Err(refused(
                    "table function in expression",
                    "a multi-row function is read as x IN fn(...)",
                ));
            }
            (Call::Row(_) | Call::Ranked(_), true) => {
                return Err(refused(function, "one value: compare it, not IN"));
            }
        })
    }

    /// `EXISTS { MATCH ... }` or `exists(pattern)`, lowered by `body` in a child scope: it reads
    /// the variables in scope through their aliases, and its own sources and variables stay
    /// inside the correlated subquery.
    fn exists(&mut self, body: impl FnOnce(&mut Self) -> Result<()>) -> Result<String> {
        let mut child = Lowering::new(self.model, self.view, self.budget)?;
        child.inherited = self.inherited.min(self.sources.len());
        // The child renders no outer source: it copies only their bindings, charged first,
        // never their SQL.
        let names = self.vars.keys().chain(self.values.keys());
        let size = names.map(String::len).sum::<usize>()
            + self.values.values().map(String::len).sum::<usize>()
            + self
                .sources
                .iter()
                .map(|s| {
                    s.alias.len()
                        + s.object.1.len()
                        + s.rel.len()
                        + s.endpoint.len()
                        + s.core.as_ref().map_or(0, String::len)
                        + 64
                })
                .sum::<usize>();
        charge(&mut child.lease, size as u64)?;
        child.vars.clone_from(&self.vars);
        child.values.clone_from(&self.values);
        child.sources = self
            .sources
            .iter()
            .map(|s| Source {
                role: s.role,
                alias: s.alias.clone(),
                view: String::new(),
                object: s.object.clone(),
                on: Vec::new(),
                join: Join::Outer,
                core: s.core.clone(),
                rel: s.rel.clone(),
                endpoint: s.endpoint.clone(),
            })
            .collect();
        body(&mut child)?;
        self.references += child.references;
        // A core field of an outer source read inside joins its core row outside.
        for (outer, inner) in self.sources.iter_mut().zip(&child.sources) {
            if outer.core.is_none() {
                outer.core.clone_from(&inner.core);
            }
        }
        let sql = child.render("(SELECT 1".to_owned(), "")?;
        charge(&mut self.lease, sql.len() as u64 + 7)?;
        Ok(format!("EXISTS {sql}"))
    }

    /// `WITH`: the scope so far becomes one subquery; the next scope reads it through the
    /// bindings it projects (nodes again by id, values by column) and nothing else.
    fn with(&mut self, w: &WithClause) -> Result<()> {
        let (sql, carried) = self.select(&w.projection, true)?;
        self.vars.clear();
        self.values.clear();
        self.sources.clear();
        self.filters.clear();
        self.branches.clear();
        let scope = self.push(Role::Scope, "", ("view", "WITH".to_owned()));
        self.sources[scope].view = sql;
        let alias = self.sources[scope].alias.clone();
        for (i, carry) in carried.into_iter().enumerate() {
            let column = format!("{alias}.{}", identifier(&format!("w{i}")));
            match carry {
                Carry::Node(var, label) => {
                    let n = self.node_view(label.as_deref())?;
                    let source = &mut self.sources[n];
                    source.join = Join::Carried;
                    source
                        .on
                        .push(format!("{}.\"id\" = {column}", source.alias));
                    self.vars.insert(var, n);
                }
                Carry::Value(var) => {
                    self.values.insert(var, column);
                }
            }
        }
        if let Some(filter) = &w.where_clause {
            let filter = self.expr(filter, 0)?;
            self.filters.push(filter);
        }
        Ok(())
    }

    /// The scope as one parenthesized SELECT of the projection `p`, and what a `WITH` (`with`)
    /// carries (a `COLUMNS` list: its names, as values): its columns are `w0, w1, ...`, a
    /// `COLUMNS` list's are the aliases. Items holding no aggregate group the rows when another
    /// item holds one.
    fn select(&mut self, p: &ProjectionClause, with: bool) -> Result<(String, Vec<Carry>)> {
        let clause = if with { "WITH" } else { "COLUMNS" };
        let distinct = match p.quantifier.as_ref().map(|q| q.kind) {
            None | Some(SetQuantifier::All) => "",
            Some(SetQuantifier::Distinct) => "DISTINCT ",
            Some(_) => return Err(refused("set quantifier", "outside the pattern language")),
        };
        let mut seen = BTreeSet::new();
        let (mut items, mut keys, mut names, mut carried) =
            (Vec::new(), Vec::new(), Vec::new(), Vec::new());
        let mut aggregated = false;
        // Each item's name, SQL and node source, in scope again for ORDER BY.
        let mut projected = Vec::new();
        for (i, item) in p.items.iter().enumerate() {
            let ProjectionItemKind::Expression { expression, alias } = &item.kind else {
                return Err(refused(
                    if with { "WITH *" } else { clause },
                    "each item is <expression> AS <alias>",
                ));
            };
            let variable = match &expression.kind {
                ExprKind::Variable(v) if with => Some(name(v)?),
                _ => None,
            };
            let Some(out) = alias.as_ref().map(name).transpose()?.or(variable) else {
                return Err(refused(clause, "each item is <expression> AS <alias>"));
            };
            // SQLite folds ASCII case in names: `x` and `X` are one column.
            if !seen.insert(out.to_ascii_lowercase()) {
                return Err(refused(clause, "each alias names one column"));
            }
            self.aggregates = Some(false);
            let references = self.references;
            let value = self.expr(expression, 0);
            let aggregate = self.aggregates == Some(true);
            self.aggregates = None;
            let value = value?;
            if aggregate {
                if self.references != references {
                    return Err(refused(
                        clause,
                        "an item holding an aggregate reads variables only inside it",
                    ));
                }
                aggregated = true;
            } else {
                // By position: a literal key is no column ordinal.
                keys.push((i + 1).to_string());
            }
            let column = if with {
                format!("w{i}")
            } else {
                out.to_owned()
            };
            // Only a WITH item carries a node (`variable` is none in COLUMNS); `expr` refused a
            // relationship variable: it is read by its properties.
            let node = variable.and_then(|v| self.vars.get(v)).copied();
            // The value is copied for ORDER BY and into its item.
            charge(&mut self.lease, (2 * value.len() + column.len()) as u64 + 8)?;
            projected.push((out.to_owned(), value.clone(), node));
            carried.push(match node {
                Some(n) => {
                    let (kind, declared) = &self.sources[n].object;
                    Carry::Node(out.to_owned(), (*kind == "label").then(|| declared.clone()))
                }
                None => Carry::Value(out.to_owned()),
            });
            items.push(format!("{value} AS {}", identifier(&column)));
            names.push((out, column));
        }
        let mut tail = String::new();
        if aggregated && !keys.is_empty() {
            let _ = write!(tail, " GROUP BY {}", keys.join(", "));
        }
        if let Some(order) = &p.order_by {
            // Sort expressions read the projected names over the scope's own.
            let scope = (self.vars.clone(), self.values.clone());
            for (out, value, node) in projected {
                if let Some(n) = node {
                    self.values.remove(&out);
                    self.vars.insert(out, n);
                } else {
                    self.vars.remove(&out);
                    self.values.insert(out, value);
                }
            }
            let mut terms = Vec::with_capacity(order.items.len());
            for item in &order.items {
                let projected = match &item.expression.kind {
                    ExprKind::Variable(v) => {
                        let v = name(v)?;
                        names
                            .iter()
                            .find(|(n, _)| *n == v)
                            .map(|(_, c)| identifier(c))
                    }
                    _ => None,
                };
                let term = match projected {
                    Some(column) => column,
                    None => self.expr(&item.expression, 0)?,
                };
                let direction = match item.direction.as_ref().map(|d| d.kind) {
                    None | Some(SortDirection::Ascending) => "",
                    Some(SortDirection::Descending) => " DESC",
                    Some(_) => return Err(refused("sort direction", "ASC or DESC")),
                };
                let nulls = match item.nulls.as_ref().map(|d| d.kind) {
                    // Cypher sorts null after every value.
                    None if direction.is_empty() => " NULLS LAST",
                    None | Some(NullOrder::First) => " NULLS FIRST",
                    Some(NullOrder::Last) => " NULLS LAST",
                    Some(_) => return Err(refused("null order", "NULLS FIRST or NULLS LAST")),
                };
                // Copied into its term, then into the joined ORDER BY.
                charge(&mut self.lease, 2 * term.len() as u64 + 32)?;
                terms.push(format!("{term}{direction}{nulls}"));
            }
            let _ = write!(tail, " ORDER BY {}", terms.join(", "));
            (self.vars, self.values) = scope;
        }
        let skip = p.skip.as_ref().or(p.offset.as_ref());
        let skip = skip.map(|e| self.page(e, "SKIP")).transpose()?;
        let limit = p
            .limit
            .as_ref()
            .map(|e| self.page(e, "LIMIT"))
            .transpose()?;
        match (limit, skip) {
            (Some(l), Some(s)) => _ = write!(tail, " LIMIT {l} OFFSET {s}"),
            (Some(l), None) => _ = write!(tail, " LIMIT {l}"),
            (None, Some(s)) => _ = write!(tail, " LIMIT -1 OFFSET {s}"),
            (None, None) => {}
        }
        let size = items.iter().map(|i| i.len() + 2).sum::<usize>() + 16;
        charge(&mut self.lease, size as u64)?;
        let head = format!("(SELECT {distinct}{}", items.join(", "));
        let sql = self.render(head, &tail)?;
        Ok((sql, carried))
    }

    /// A `SKIP` or `LIMIT` count: an integer literal, or a parameter that fails the statement
    /// when it is negative or no number (SQLite reads a NULL count as a type mismatch).
    fn page(&mut self, e: &Expr, clause: &str) -> Result<String> {
        match &e.kind {
            ExprKind::Literal(l) if matches!(l.kind, LiteralKind::Integer(_)) => self.expr(e, 0),
            ExprKind::Parameter(_) => {
                let p = self.expr(e, 0)?;
                Ok(format!("(CASE WHEN {p} + 0 >= 0 THEN {p} END)"))
            }
            _ => Err(refused(clause, "a nonnegative integer or a parameter")),
        }
    }

    /// `head`, the scope's sources and filters, then `tail`, each piece charged before it is
    /// appended. An OPTIONAL branch is one unit: its first source joins only rows that complete
    /// the branch, and a row taking that source but not all of the rest is dropped, so it
    /// matches whole or leaves every variable of it null. Its filters are copied twice.
    fn render(&mut self, head: String, tail: &str) -> Result<String> {
        let size = head.len() + self.filters.iter().map(String::len).sum::<usize>();
        charge(&mut self.lease, size as u64)?;
        let mut filters = self.filters.clone();
        for branch in &self.branches {
            let sources = &self.sources[branch.first..branch.end];
            let size = sources
                .iter()
                .map(|s| {
                    s.view.len() + 2 * s.alias.len() + s.on.iter().map(String::len).sum::<usize>()
                })
                .chain(branch.filters.iter().map(String::len))
                .sum::<usize>()
                + 64 * (sources.len() + branch.filters.len());
            charge(&mut self.lease, 2 * size as u64)?;
            if let [first, rest @ ..] = sources
                && !rest.is_empty()
            {
                let mut whole: Vec<String> = rest.iter().map(present).collect();
                whole.extend(branch.filters.iter().cloned());
                filters.push(format!(
                    "(NOT {} OR ({}))",
                    present(first),
                    whole.join(" AND ")
                ));
            }
        }
        let mut sql = head;
        let mut first = true;
        for (i, s) in self.sources.iter().enumerate() {
            // The source's view (a WITH scope's whole text) and its conditions are copied into
            // the piece: charged before they are copied, the rest of the piece after.
            let copied =
                s.view.len() + s.alias.len() + 2 * s.on.iter().map(String::len).sum::<usize>();
            charge(&mut self.lease, copied as u64)?;
            let mut on = s.on.clone();
            let keyword = match s.join {
                Join::Outer => continue,
                _ if first => {
                    first = false;
                    filters.append(&mut on);
                    "FROM"
                }
                Join::Inner => "JOIN",
                Join::Carried => "LEFT JOIN",
                Join::Optional(b) => {
                    let branch = &self.branches[b];
                    if i == branch.first {
                        on.extend(self.completes(branch));
                    } else {
                        on.push(present(&self.sources[branch.first]));
                    }
                    "LEFT JOIN"
                }
            };
            let mut piece = format!(" {keyword} {} AS {}", s.view, s.alias);
            if !on.is_empty() {
                let _ = write!(piece, " ON {}", on.join(" AND "));
            }
            if let Some((core, on)) = core(s) {
                let keyword = if s.join == Join::Inner {
                    "JOIN"
                } else {
                    "LEFT JOIN"
                };
                let _ = write!(piece, " {keyword} {core} ON {on}");
            }
            charge(&mut self.lease, piece.len().saturating_sub(copied) as u64)?;
            sql.push_str(&piece);
        }
        // The filters are joined, then copied with the tail into the last piece.
        let copied = 2 * filters.iter().map(|f| f.len() + 5).sum::<usize>() + tail.len() + 8;
        charge(&mut self.lease, copied as u64)?;
        let mut piece = String::new();
        if !filters.is_empty() {
            let _ = write!(piece, " WHERE {}", filters.join(" AND "));
        }
        piece.push_str(tail);
        piece.push(')');
        charge(&mut self.lease, piece.len().saturating_sub(copied) as u64)?;
        sql.push_str(&piece);
        Ok(sql)
    }

    /// The condition that `branch`'s other sources and its filters complete a match from its
    /// first source: copies under the same aliases shadow the outer ones.
    fn completes(&self, branch: &Branch) -> Option<String> {
        let mut from = Vec::new();
        let mut on = Vec::new();
        for (i, s) in self.sources[branch.first..branch.end].iter().enumerate() {
            if i > 0 {
                from.push(format!("{} AS {}", s.view, s.alias));
                on.extend(s.on.iter().cloned());
            }
            if let Some((core, core_on)) = core(s) {
                from.push(core);
                on.push(core_on);
            }
        }
        on.extend(branch.filters.iter().cloned());
        match (from.is_empty(), on.is_empty()) {
            (true, true) => None,
            (true, false) => Some(format!("({})", on.join(" AND "))),
            (false, true) => Some(format!("EXISTS (SELECT 1 FROM {})", from.join(", "))),
            (false, false) => Some(format!(
                "EXISTS (SELECT 1 FROM {} WHERE {})",
                from.join(", "),
                on.join(" AND ")
            )),
        }
    }
}

/// How a GRA-01 function reads inside a pattern expression.
#[derive(Clone, Copy)]
enum Call {
    /// One row: this column.
    Row(&'static str),
    /// One row per node: this column of the node's row.
    Ranked(&'static str),
    /// Many rows: their ids, after this filter, as the right side of `IN`.
    Rows(&'static str),
}

/// Node rows only: an edge row's `id` is its endpoint, the start itself for incoming edges.
const NODE_ROWS: &str = " WHERE \"kind\" = 'node'";

/// The GRA-01 functions and `search`, by SQL name.
const CALLS: &[(&str, Call)] = &[
    ("degree", Call::Row("degree")),
    ("reachable", Call::Row("reachable")),
    ("jaccard", Call::Row("score")),
    ("adamic_adar", Call::Row("score")),
    ("clustering", Call::Row("score")),
    ("triangle_count", Call::Row("count")),
    ("pagerank", Call::Ranked("score")),
    ("ppr", Call::Ranked("score")),
    ("wcc", Call::Ranked("component")),
    ("expand", Call::Rows(NODE_ROWS)),
    ("closure", Call::Rows(NODE_ROWS)),
    ("reverse_closure", Call::Rows(NODE_ROWS)),
    ("time_window_expand", Call::Rows(NODE_ROWS)),
    ("shortest_path", Call::Rows("")),
    ("weighted_shortest_path", Call::Rows("")),
    ("meet", Call::Rows("")),
    ("common_neighbours", Call::Rows("")),
    ("topo_order", Call::Rows("")),
    ("search", Call::Rows("")),
];

/// Whether `e` is an `EXISTS` subquery, `exists(pattern)` or a pattern, bracketed or not.
fn pattern_predicate(e: &Expr) -> bool {
    match &e.kind {
        ExprKind::Parenthesized(inner) => pattern_predicate(inner),
        ExprKind::Subquery(q) => q.kind.kind == SubqueryExpressionKind::Exists,
        ExprKind::Pattern(_) => true,
        ExprKind::Function(f) => {
            matches!(f.name.parts.as_slice(), [n] if n.kind.text.eq_ignore_ascii_case("exists"))
        }
        _ => false,
    }
}

/// The `nodes` or `edges` row joined for a core field of `s`, once one is read, and its
/// join condition.
fn core(s: &Source) -> Option<(String, String)> {
    let core = s.core.as_ref()?;
    let (view, on) = match s.role {
        Role::Node | Role::Scope => ("nodes", format!("{core}.\"id\" = {}.\"id\"", s.alias)),
        Role::Edge | Role::Path => (
            "edges",
            format!(
                "{core}.\"src\" = {0}.\"src\" AND {core}.\"dst\" = {0}.\"dst\" \
                 AND {core}.\"rel\" = {1}",
                s.alias, s.rel
            ),
        ),
    };
    Some((format!("temp.{} AS {core}", identifier(view)), on))
}

/// A condition true on every row of `s` and false on the null row a LEFT JOIN adds.
fn present(s: &Source) -> String {
    let column = match s.role {
        Role::Node | Role::Scope => "id",
        Role::Edge => "src",
        Role::Path => "kind",
    };
    format!("{}.\"{column}\" IS NOT NULL", s.alias)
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

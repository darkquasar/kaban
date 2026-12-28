//! `GRAPH_TABLE(kaban MATCH ... COLUMNS (...))` clauses inside public SQL (QRY-03).
//!
//! [`rewrite`] finds each clause outside SQLite strings, quoted names and comments, scans its
//! body with Cypher's lexical rules (so `(a)-->(b)` is no SQL comment and a `//` comment may
//! hold `COLUMNS`), parses `<body> RETURN <items>` with the pinned openCypher parser and
//! replaces the clause with the lowered subquery. The lowered SQL names only public views and
//! its own aliases; the guard, authorizer and limits then treat it as any other statement.
mod lower;

use super::model::Model;
use super::{charge, limit, refused};
use kaban_core::query_budget::{BudgetLease, QueryBudget};
use kaban_core::{Result, ViewName};
use std::borrow::Cow;
use std::ops::Range;

/// The deepest bracket nesting a clause may hold: the lowering recurses on it (PC-17).
const MAX_DEPTH: u64 = 64;
/// The most Cypher tokens one clause may hold: binary chains nest without brackets.
const MAX_TOKENS: u64 = 4096;
/// Bytes reserved per body byte before parsing: the token stream and the owned syntax tree.
const PARSE_FACTOR: u64 = 64;

/// `sql` with every pattern clause replaced by its lowered subquery, borrowed when it holds
/// none, and the lease on the rewritten text's memory, which the caller holds while SQLite
/// prepares it. A clause outside the supported scope is refused by the construct's name;
/// bracket depth, token count and memory are bounded before parsing.
pub(super) fn rewrite<'s>(
    sql: &'s str,
    model: &Model,
    view: &ViewName,
    budget: &QueryBudget,
) -> Result<(Cow<'s, str>, BudgetLease)> {
    let mut lease = budget.reserve(0)?;
    let mut out = String::new();
    let mut copied = 0;
    let mut at = 0;
    let bytes = sql.as_bytes();
    while at < bytes.len() {
        let next = sql_token(bytes, at);
        if bytes[at..next].eq_ignore_ascii_case(b"graph_table")
            && let Some(open) = sql_paren(bytes, next)
        {
            budget.check()?;
            let clause = Clause::scan(sql, open)?;
            let _parse =
                budget.reserve(((clause.end - open) as u64).saturating_mul(PARSE_FACTOR))?;
            let cypher = format!(
                "{}\nRETURN {}",
                &sql[clause.body.clone()],
                &sql[clause.items.clone()]
            );
            let lowered = lower::lower(&cypher, model, view, budget)?;
            let kept = &sql[copied..at];
            charge(&mut lease, (kept.len() + lowered.len()) as u64)?;
            out.push_str(kept);
            out.push_str(&lowered);
            copied = clause.end;
            at = clause.end;
            continue;
        }
        at = next;
    }
    if copied == 0 {
        return Ok((Cow::Borrowed(sql), lease));
    }
    charge(&mut lease, (sql.len() - copied) as u64)?;
    out.push_str(&sql[copied..]);
    Ok((Cow::Owned(out), lease))
}

fn word_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'$' || !b.is_ascii()
}

/// The end of the SQLite token at `at`: a word, a string or quoted name, a comment, or one byte.
fn sql_token(b: &[u8], at: usize) -> usize {
    let until = |from: usize, close: &[u8]| {
        b[from..]
            .windows(close.len())
            .position(|w| w == close)
            .map_or(b.len(), |i| from + i + close.len())
    };
    match b[at] {
        c if word_byte(c) => at + b[at..].iter().take_while(|c| word_byte(**c)).count(),
        // A doubled quote inside a quoted run reads as two adjacent runs.
        q @ (b'\'' | b'"' | b'`') => until(at + 1, &[q]),
        b'[' => until(at + 1, b"]"),
        b'-' if b.get(at + 1) == Some(&b'-') => until(at + 2, b"\n"),
        b'/' if b.get(at + 1) == Some(&b'*') => until(at + 2, b"*/"),
        _ => at + 1,
    }
}

/// The position of the `(` that opens a clause, when only whitespace and comments follow the
/// `GRAPH_TABLE` word.
fn sql_paren(b: &[u8], mut at: usize) -> Option<usize> {
    while let Some(c) = b.get(at) {
        match (c, b.get(at + 1)) {
            (b'(', _) => return Some(at),
            (c, _) if c.is_ascii_whitespace() => at += 1,
            (b'-', Some(b'-')) | (b'/', Some(b'*')) => at = sql_token(b, at),
            _ => return None,
        }
    }
    None
}

/// One `GRAPH_TABLE(kaban <body> COLUMNS (<items>))` clause, as byte ranges of the statement.
struct Clause {
    body: Range<usize>,
    items: Range<usize>,
    /// The position just past the clause's closing `)`.
    end: usize,
}

impl Clause {
    /// Splits the clause whose `(` is at `open` with Cypher's lexical rules, bounding its
    /// bracket depth and token count before anything is parsed.
    fn scan(sql: &str, open: usize) -> Result<Self> {
        let b = sql.as_bytes();
        let mut depth = 1_u64;
        let mut tokens = 0_u64;
        let mut body = None;
        let mut columns = None;
        let mut items = None;
        let mut items_end = None;
        let mut at = open + 1;
        loop {
            let Some(&c) = b.get(at) else {
                return Err(refused("GRAPH_TABLE", "unbalanced brackets"));
            };
            if c.is_ascii_whitespace() {
                at += 1;
                continue;
            }
            tokens += 1;
            if tokens > MAX_TOKENS {
                return Err(limit("pattern_tokens", MAX_TOKENS + 1));
            }
            let start = at;
            at = cypher_token(b, at)?;
            if comment(&b[start..at]) {
                continue;
            }
            if let (Some(body), Some(columns), Some(items), Some(items_end)) =
                (body, columns, items, items_end)
            {
                if c != b')' {
                    return Err(refused(
                        "COLUMNS",
                        "COLUMNS (...) ends the GRAPH_TABLE clause",
                    ));
                }
                return Ok(Self {
                    body: body..columns,
                    items: items..items_end,
                    end: at,
                });
            }
            if body.is_none() {
                if !b[start..at].eq_ignore_ascii_case(b"kaban") {
                    return Err(refused("GRAPH_TABLE", "the graph name must be kaban"));
                }
                body = Some(at);
                continue;
            }
            match c {
                b'(' | b'[' | b'{' => {
                    depth += 1;
                    if depth > MAX_DEPTH {
                        return Err(limit("pattern_depth", MAX_DEPTH + 1));
                    }
                    if columns.is_some() && items.is_none() {
                        items = Some(at);
                    }
                }
                b')' | b']' | b'}' => {
                    depth -= 1;
                    if depth == 0 {
                        return Err(refused(
                            "COLUMNS",
                            "a GRAPH_TABLE clause needs COLUMNS (<expression> AS <alias>, ...)",
                        ));
                    }
                    if depth == 1 && items.is_some() {
                        items_end = Some(start);
                    }
                }
                _ if depth == 1
                    && columns.is_none()
                    && b[start..at].eq_ignore_ascii_case(b"columns")
                    && next_significant(b, at)? == Some(b'(') =>
                {
                    columns = Some(start);
                }
                _ => {}
            }
        }
    }
}

fn comment(token: &[u8]) -> bool {
    matches!(token, [b'/', b'/' | b'*', ..])
}

/// The end of the Cypher token at `at`: a word, a string, an escaped name, a comment, or one
/// byte. Cypher strings escape with a backslash and names double their backtick.
fn cypher_token(b: &[u8], at: usize) -> Result<usize> {
    let unterminated = || refused("GRAPH_TABLE", "unterminated string, name or comment");
    let mut i = at + 1;
    Ok(match b[at] {
        c if word_byte(c) => at + b[at..].iter().take_while(|c| word_byte(**c)).count(),
        q @ (b'\'' | b'"') => loop {
            match b.get(i) {
                None => return Err(unterminated()),
                Some(b'\\') => i += 2,
                Some(c) if *c == q => break i + 1,
                Some(_) => i += 1,
            }
        },
        b'`' => loop {
            match (b.get(i), b.get(i + 1)) {
                (None, _) => return Err(unterminated()),
                (Some(b'`'), Some(b'`')) => i += 2,
                (Some(b'`'), _) => break i + 1,
                _ => i += 1,
            }
        },
        b'/' if b.get(i) == Some(&b'/') => b[i..]
            .iter()
            .position(|c| *c == b'\n')
            .map_or(b.len(), |n| i + n),
        b'/' if b.get(i) == Some(&b'*') => b[i + 1..]
            .windows(2)
            .position(|w| w == b"*/")
            .map(|n| i + 1 + n + 2)
            .ok_or_else(unterminated)?,
        _ => i,
    })
}

/// The first byte after `at` that is neither whitespace nor inside a Cypher comment.
fn next_significant(b: &[u8], mut at: usize) -> Result<Option<u8>> {
    while let Some(&c) = b.get(at) {
        if c.is_ascii_whitespace() {
            at += 1;
            continue;
        }
        let end = cypher_token(b, at)?;
        if !comment(&b[at..end]) {
            return Ok(Some(c));
        }
        at = end;
    }
    Ok(None)
}

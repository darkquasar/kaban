//! Typed lexical, whole-name and fuzzy queries over catalog text. The compound identifier
//! operand stays a conjunction when lexical retrieval widens. Field weights affect BM25,
//! filters apply before collection, and every page uses the total order (score desc, rid asc).

use crate::schema::{ACTIVE, CONTENT, Fields, RID};
use crate::{Error, Result};
use kaban_core::config::Recall;
use kaban_core::ident::{QueryClass, classify};
use kaban_core::query_budget::QueryBudget;
use kaban_core::text_index::{MatchMode, Searched, SeedFilter, TextHit, TextQuery};
use kaban_core::{Ontology, stored_name};
use std::cmp::Reverse;
use std::collections::BTreeSet;
use tantivy::collector::{Collector, SegmentCollector, TopDocs};
use tantivy::query::Weight;
use tantivy::query::{
    Bm25StatisticsProvider, BooleanQuery, BoostQuery, ConstScoreQuery, DisjunctionMaxQuery,
    EmptyQuery, FuzzyTermQuery, Occur, PhrasePrefixQuery, PhraseQuery, Query, TermQuery,
};
use tantivy::schema::{Field, IndexRecordOption};
use tantivy::{
    DocAddress, DocId, DocSet, Index, Score, Searcher, SegmentOrdinal, SegmentReader, TERMINATED,
    TantivyError, Term,
};

/// EN-F29 defaults for [`CONTENT`], as `recall.rs` has them.
const DEFAULT_COLUMN_WEIGHTS: [f64; 4] = [1.0, 1.5, 1.0, CODE_BOOST as f64];
/// A query longer than this is cut (Turso's guard; the grammar is linear, the cut is a cap).
const MAX_QUERY_BYTES: usize = 16 * 1024;
/// At most this many operands take part.
const MAX_OPERANDS: usize = 64;
/// Whole names take precedence over identifier parts in lexical ranking.
const NAME_BOOST: f32 = 4.0;
const CODE_BOOST: f32 = 2.0;
/// At most this many fuzzy terms per query (the trigram expression caps its grams at 64).
const MAX_FUZZY_TERMS: usize = 32;
/// Tokens shorter than this are not fuzzy-matched (a trigram needs three characters).
const MIN_FUZZY_CHARS: usize = 3;
/// The dictionary terms [`expansions`] visits between two budget checks (PC-17).
const TERM_BATCH: u32 = 1024;
/// The matching documents [`Budgeted`] collects between two budget checks (C8, PC-17).
const DOC_BATCH: u32 = 1024;

#[cfg(test)]
thread_local! {
    /// The dictionary terms [`expansions`] visited: the tests count them.
    pub(crate) static TERMS_VISITED: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    /// The documents [`Budgeted`] collected: the tests count them.
    pub(crate) static DOCS_COLLECTED: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    /// [`Budgeted`] cancels its budget once it has collected this many documents.
    pub(crate) static CANCEL_AT_DOC: std::cell::Cell<u64> = const { std::cell::Cell::new(u64::MAX) };
    /// The segments [`Budgeted`] built a scorer for: the tests count them.
    pub(crate) static SEGMENTS_SCORED: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
    /// [`Budgeted`] cancels its budget on entering the segment with this ordinal.
    pub(crate) static CANCEL_AT_SEGMENT: std::cell::Cell<u32> = const { std::cell::Cell::new(u32::MAX) };
}

/// Effective `[text, summary, tags, ident_terms]` weights.
type Columns = [f32; 4];

/// The column weights: the configured defaults and the kinds with their own `column_weights`
/// (ontology order), applied as boosts per kind branch.
#[derive(Debug, Clone)]
pub(crate) struct Weights {
    defaults: Columns,
    profiles: Vec<(String, Columns)>,
}

impl Weights {
    #[allow(clippy::cast_possible_truncation)] // column weights are small configured reals
    pub(crate) fn of(ontology: &Ontology, recall: &Recall) -> Self {
        let defaults: [f64; 4] = std::array::from_fn(|i| {
            recall
                .column_weights
                .get(CONTENT[i])
                .copied()
                .unwrap_or(DEFAULT_COLUMN_WEIGHTS[i])
        });
        let profiles = ontology
            .kinds
            .iter()
            .filter_map(|(name, kind)| {
                let w = kind.column_weights.as_ref()?;
                let own = [w.text, w.summary, w.tags, w.ident_terms];
                Some((
                    stored_name(name),
                    std::array::from_fn(|i| own[i].unwrap_or(defaults[i]) as f32),
                ))
            })
            .collect();
        Self {
            defaults: defaults.map(|w| w as f32),
            profiles,
        }
    }
}

/// One lexical operand: an explicit phrase or one token, `prefix` for a trailing `*`.
#[derive(Debug, PartialEq, Eq)]
struct Operand {
    words: String,
    prefix: bool,
    quoted: bool,
}

/// Quoted phrases retain order. Bare operands preserve identifier and path separators, drop
/// single-character operands, and accept a trailing prefix marker.
fn operands(query: &str) -> Vec<Operand> {
    let mut end = query.len().min(MAX_QUERY_BYTES);
    while !query.is_char_boundary(end) {
        end -= 1;
    }
    let split = |s: &str| -> Vec<String> {
        s.split(|c: char| !c.is_alphanumeric() && !"_-.:/".contains(c))
            .filter(|w| !w.is_empty())
            .map(str::to_owned)
            .collect()
    };
    let mut out = Vec::new();
    let mut rest = query[..end].trim();
    while !rest.is_empty() && out.len() < MAX_OPERANDS {
        if let Some(quoted) = rest.strip_prefix('"') {
            let (phrase, tail) = quoted.split_once('"').unwrap_or((quoted, ""));
            let words = split(phrase);
            if !words.is_empty() {
                out.push(Operand {
                    quoted: true,
                    words: words.join(" "),
                    prefix: false,
                });
            }
            rest = tail.trim_start();
        } else {
            let end = rest
                .find(|c: char| c.is_whitespace() || c == '"')
                .unwrap_or(rest.len());
            let word = &rest[..end];
            let prefix = word.ends_with('*');
            let tokens: Vec<String> = split(word.trim_end_matches('*'))
                .into_iter()
                .filter(|t| t.len() >= 2)
                .collect();
            let last = tokens.len().saturating_sub(1);
            for (i, words) in tokens.into_iter().enumerate() {
                out.push(Operand {
                    words,
                    quoted: false,
                    prefix: prefix && i == last,
                });
            }
            rest = rest[end..].trim_start();
        }
    }
    out.truncate(MAX_OPERANDS);
    out
}

/// The token texts of `text` under `field`'s analyzer.
fn tokens(index: &Index, field: Field, text: &str) -> Result<Vec<String>> {
    let mut analyzer = index.tokenizer_for_field(field)?;
    let mut stream = analyzer.token_stream(text);
    let mut out = Vec::new();
    while let Some(token) = stream.next() {
        out.push(token.text.clone());
    }
    Ok(out)
}

fn raw_term(field: Field, value: &str) -> Box<dyn Query> {
    Box::new(TermQuery::new(
        Term::from_field_text(field, value),
        IndexRecordOption::Basic,
    ))
}

fn any_of(field: Field, values: &[String]) -> Box<dyn Query> {
    Box::new(BooleanQuery::new(
        values
            .iter()
            .map(|v| (Occur::Should, raw_term(field, v)))
            .collect(),
    ))
}

/// The index-side filters at constant score zero: lifecycle `active`, the workspace, any of
/// the kinds, any of the tags. The candidate exclusion and the `CodeRef` link stay with the
/// caller's revalidation (SS-11).
fn filters(fields: &Fields, filter: &SeedFilter<'_>) -> Vec<(Occur, Box<dyn Query>)> {
    let mut out: Vec<Box<dyn Query>> = vec![raw_term(fields.lifecycle, ACTIVE)];
    if let Some(ws) = filter.workspace_id {
        out.push(raw_term(fields.workspace, ws));
    }
    if !filter.kinds.is_empty() {
        out.push(any_of(fields.kind, filter.kinds));
    }
    if !filter.tags.is_empty() {
        out.push(any_of(fields.tag, filter.tags));
    }
    out.into_iter()
        .map(|q| {
            (
                Occur::Must,
                Box::new(ConstScoreQuery::new(q, 0.0)) as Box<dyn Query>,
            )
        })
        .collect()
}

/// The first byte string above every one that starts with `prefix` (`None`: nothing is above
/// a prefix of `0xFF` bytes), the end of the dictionary range a prefix covers.
fn prefix_end(prefix: &[u8]) -> Option<Vec<u8>> {
    let mut end = prefix.to_owned();
    while let Some(last) = end.pop() {
        if last < u8::MAX {
            end.push(last + 1);
            return Some(end);
        }
    }
    None
}

/// The number of terms of `field`'s dictionary under `prefix` in the segment holding the most
/// of them, at least one. `PhrasePrefixQuery` cuts its expansion per segment at
/// `max_expansions` (50 by default, which silently drops lexemes and lets a filtered-out
/// workspace's terms consume the budget); set from the dictionary, the cut is never reached,
/// so a prefix matches every term under it whatever the segment layout. The scan checks
/// `budget` every [`TERM_BATCH`] terms (PC-17).
fn expansions(
    searcher: &Searcher,
    field: Field,
    prefix: &[u8],
    budget: &QueryBudget,
) -> Result<u32> {
    let end = prefix_end(prefix);
    let mut most: u32 = 1;
    for segment in searcher.segment_readers() {
        let inverted = segment.inverted_index(field)?;
        let mut range = inverted.terms().range().ge(prefix);
        if let Some(end) = &end {
            range = range.lt(end);
        }
        let mut stream = range.into_stream()?;
        let mut count: u32 = 0;
        while stream.advance() {
            if count.is_multiple_of(TERM_BATCH) {
                budget.check()?;
            }
            #[cfg(test)]
            TERMS_VISITED.set(TERMS_VISITED.get() + 1);
            count = count.saturating_add(1);
        }
        most = most.max(count);
    }
    Ok(most)
}

/// `operand` on `field`: a term, a phrase, or a prefix (one token or a phrase) expanded over
/// the whole dictionary ([`expansions`]).
fn operand_on(
    searcher: &Searcher,
    field: Field,
    tokens: &[String],
    prefix: bool,
    budget: &QueryBudget,
) -> Result<Box<dyn Query>> {
    let terms: Vec<Term> = tokens
        .iter()
        .map(|t| Term::from_field_text(field, t))
        .collect();
    let Some(last) = terms.last().cloned() else {
        return Ok(Box::new(EmptyQuery));
    };
    Ok(match (terms.len(), prefix) {
        (1, false) => Box::new(TermQuery::new(last, IndexRecordOption::WithFreqs)),
        (_, false) => Box::new(PhraseQuery::new(terms)),
        (_, true) => {
            let under = expansions(searcher, field, last.serialized_value_bytes(), budget)?;
            let mut query = PhrasePrefixQuery::new(terms);
            query.set_max_expansions(under);
            Box::new(query)
        }
    })
}

/// The content match under one weight profile: every operand (`Must`) or any (`Should`), each
/// operand matching any of the four content fields, analyzed once with the query analyzer
/// (the `text` field's: the FTS5 twin on both sides).
fn content(
    searcher: &Searcher,
    fields: &Fields,
    ops: &[Operand],
    occur: Occur,
    weights: Columns,
    identifier: bool,
    budget: &QueryBudget,
) -> Result<Option<Box<dyn Query>>> {
    let mut clauses: Vec<(Occur, Box<dyn Query>)> = Vec::new();
    for op in ops {
        let stemmed = tokens(searcher.index(), fields.content[0], &op.words)?;
        if stemmed.is_empty() {
            continue;
        }
        let code = fields.code;
        let parts = tokens(searcher.index(), code, &op.words)?;
        // A hyphen or sentence punctuation alone does not turn prose into code.
        // Internal dots in qualified names still count as identifier separators.
        let compound = !op.quoted
            && parts.len() > 1
            && (!op.words.contains(['-', '.']) || classify(&op.words) == QueryClass::Identifier);
        let mut per_field: Vec<(Occur, Box<dyn Query>)> = Vec::new();
        let prefix = op.prefix || (compound && op.words.contains('_'));
        if compound || op.quoted {
            let code_query = if compound {
                let mut required = Vec::with_capacity(parts.len());
                for (i, part) in parts.iter().enumerate() {
                    required.push((
                        Occur::Must,
                        operand_on(
                            searcher,
                            code,
                            std::slice::from_ref(part),
                            prefix && i + 1 == parts.len(),
                            budget,
                        )?,
                    ));
                }
                Box::new(BooleanQuery::new(required)) as Box<dyn Query>
            } else {
                operand_on(searcher, code, &parts, op.prefix, budget)?
            };
            per_field.push((
                Occur::Should,
                Box::new(BoostQuery::new(code_query, weights[3])),
            ));
        }
        if !op.prefix && !op.quoted {
            let name = tokens(searcher.index(), fields.name, &op.words)?;
            if let Some(term) = name.first() {
                per_field.push((
                    Occur::Should,
                    Box::new(BoostQuery::new(
                        raw_term(fields.name, term),
                        weights[3] * (NAME_BOOST / CODE_BOOST),
                    )),
                ));
            }
        }
        if !compound && !parts.is_empty() {
            let mut identifier_query =
                operand_on(searcher, fields.content[3], &parts, op.prefix, budget)?;
            if op.prefix && parts.len() == 1 {
                let name = tokens(searcher.index(), fields.name, &op.words)?;
                let whole = operand_on(searcher, fields.name, &name, true, budget)?;
                // The whole spelling can cross a case boundary. Count a prefix that
                // also matches a part only once, as a single identifier-field match.
                identifier_query =
                    Box::new(DisjunctionMaxQuery::new(vec![identifier_query, whole]));
            }
            per_field.push((
                Occur::Should,
                Box::new(BoostQuery::new(
                    identifier_query,
                    if identifier {
                        2.0 * weights[3]
                    } else {
                        weights[3]
                    },
                )),
            ));
        }
        // The established explicit snake prefix also matches a prose phrase, including on
        // a projection containing only ordinary text (e.g. "shore_quok*" in "shore quokka").
        if !compound || (op.prefix && op.words.contains('_') && stemmed.len() == parts.len()) {
            for (field, weight) in fields.content[..3].iter().zip(weights) {
                per_field.push((
                    Occur::Should,
                    Box::new(BoostQuery::new(
                        operand_on(searcher, *field, &stemmed, op.prefix, budget)?,
                        weight,
                    )),
                ));
            }
        }
        clauses.push((occur, Box::new(BooleanQuery::new(per_field))));
    }
    Ok((!clauses.is_empty()).then(|| Box::new(BooleanQuery::new(clauses)) as Box<dyn Query>))
}

/// The lexical query: the per-kind weight profiles as disjoint branches (a kind term at
/// constant score selects the branch), the default profile for every other kind, then the
/// filters. An identifier query doubles the `ident_terms` weight, as `recall.rs` does.
#[allow(clippy::too_many_arguments)] // the query's parts and the budget its prefix scans check
fn lexical(
    searcher: &Searcher,
    fields: &Fields,
    weights: &Weights,
    ops: &[Operand],
    occur: Occur,
    identifier: bool,
    filter: &SeedFilter<'_>,
    budget: &QueryBudget,
) -> Result<Option<Box<dyn Query>>> {
    let Some(default) = content(
        searcher,
        fields,
        ops,
        occur,
        weights.defaults,
        identifier,
        budget,
    )?
    else {
        return Ok(None);
    };
    let text: Box<dyn Query> = if weights.profiles.is_empty() {
        default
    } else {
        let mut branches: Vec<(Occur, Box<dyn Query>)> = Vec::new();
        let mut others: Vec<(Occur, Box<dyn Query>)> = vec![(Occur::Must, default)];
        for (kind, profile) in &weights.profiles {
            if let Some(q) = content(searcher, fields, ops, occur, *profile, identifier, budget)? {
                branches.push((
                    Occur::Should,
                    Box::new(BooleanQuery::new(vec![
                        (
                            Occur::Must,
                            Box::new(ConstScoreQuery::new(raw_term(fields.kind, kind), 0.0)),
                        ),
                        (Occur::Must, q),
                    ])),
                ));
            }
            others.push((Occur::MustNot, raw_term(fields.kind, kind)));
        }
        branches.push((Occur::Should, Box::new(BooleanQuery::new(others))));
        Box::new(BooleanQuery::new(branches))
    };
    let mut all = vec![(Occur::Must, text)];
    all.extend(filters(fields, filter));
    Ok(Some(Box::new(BooleanQuery::new(all))))
}

/// Rank an exact surface match above its distance-one neighbours; short parts are exact.
fn fuzzy_term(field: Field, text: &str, prefix: bool) -> Box<dyn Query> {
    if text.chars().count() < MIN_FUZZY_CHARS {
        return raw_term(field, text);
    }
    let term = Term::from_field_text(field, text);
    let fuzzy = if prefix {
        FuzzyTermQuery::new_prefix(term.clone(), 1, true)
    } else {
        FuzzyTermQuery::new(term.clone(), 1, true)
    };
    Box::new(BooleanQuery::new(vec![
        (
            Occur::Should,
            Box::new(TermQuery::new(term, IndexRecordOption::WithFreqs)),
        ),
        (Occur::Should, Box::new(fuzzy)),
    ]))
}

/// Each fuzzy operand matches its whole surface spelling or all of its code parts.
fn fuzzy(
    searcher: &Searcher,
    fields: &Fields,
    text: &str,
    filter: &SeedFilter<'_>,
) -> Result<Option<Box<dyn Query>>> {
    let mut seen = BTreeSet::new();
    let mut clauses: Vec<(Occur, Box<dyn Query>)> = Vec::new();
    let mut remaining = MAX_FUZZY_TERMS;
    for op in operands(text) {
        if !seen.insert((op.words.clone(), op.prefix)) {
            continue;
        }
        let parts = tokens(searcher.index(), fields.code, &op.words)?;
        if parts.is_empty()
            || parts.len() > remaining
            || !parts
                .iter()
                .any(|part| part.chars().count() >= MIN_FUZZY_CHARS)
        {
            continue;
        }
        remaining -= parts.len();
        let required = parts
            .iter()
            .enumerate()
            .map(|(i, part)| {
                (
                    Occur::Must,
                    fuzzy_term(fields.code, part, op.prefix && i + 1 == parts.len()),
                )
            })
            .collect();
        let mut alternatives: Vec<(Occur, Box<dyn Query>)> =
            vec![(Occur::Should, Box::new(BooleanQuery::new(required)))];
        let surface = tokens(searcher.index(), fields.fuzzy, &op.words)?;
        if let [word] = surface.as_slice() {
            alternatives.push((Occur::Should, fuzzy_term(fields.fuzzy, word, op.prefix)));
        }
        clauses.push((Occur::Should, Box::new(BooleanQuery::new(alternatives))));
    }
    if clauses.is_empty() {
        return Ok(None);
    }
    let mut all: Vec<(Occur, Box<dyn Query>)> =
        vec![(Occur::Must, Box::new(BooleanQuery::new(clauses)))];
    all.extend(filters(fields, filter));
    Ok(Some(Box::new(BooleanQuery::new(all))))
}

/// BM25 statistics with one document frequency per term across the four content fields (the
/// largest of the four), the way FTS5's `bm25()` counts a term's rows whichever column holds
/// it. Per-field counting gave the short derived `ident_terms` field a large idf for an
/// ordinary word that takes an identifier shape in a few rows (`cell` from `T-cell`), and the
/// configured 2.0 boost multiplied it, so those rows out-ranked the prose matches on prose
/// queries (`SciFact`, `s31-ss13a-accuracy/results-production.md`). Field lengths stay per field.
struct SharedIdf<'a> {
    searcher: &'a Searcher,
    content: [Field; 4],
}

impl Bm25StatisticsProvider for SharedIdf<'_> {
    fn total_num_tokens(&self, field: Field) -> tantivy::Result<u64> {
        self.searcher.total_num_tokens(field)
    }

    fn total_num_docs(&self) -> tantivy::Result<u64> {
        self.searcher.total_num_docs()
    }

    fn doc_freq(&self, term: &Term) -> tantivy::Result<u64> {
        let value = term.value();
        let (true, Some(text)) = (self.content.contains(&term.field()), value.as_str()) else {
            return self.searcher.doc_freq(term);
        };
        let mut most = 0;
        for field in self.content {
            most = most.max(
                self.searcher
                    .doc_freq(&Term::from_field_text(field, text))?,
            );
        }
        Ok(most)
    }
}

/// Hits `skip..skip + want` of the total order `(score desc, rid asc)`: the sort key is the
/// score and the `rid` fast value, computed for every match, so the order is the same whatever
/// the segments and never falls back to a document address. The key is never made up: every
/// segment's `rid` column is opened fallibly before the collector runs (a segment without it
/// is [`Error::Corrupt`]), and a document without a value carries `None`, which [`hit`]
/// refuses; so a malformed segment is reported, never ranked under a synthetic key.
fn top(
    searcher: &Searcher,
    fields: &Fields,
    query: &dyn Query,
    skip: usize,
    want: usize,
    hidden: &[DocAddress],
    budget: &QueryBudget,
) -> Result<Vec<TextHit>> {
    for segment in searcher.segment_readers() {
        segment
            .fast_fields()
            .i64(RID)
            .map_err(|_| Error::Corrupt("rid column"))?;
    }
    // a hidden document takes a place in the collected order at most once each: collect past
    // them from the start, then cut the page from what stays
    let collect = want.saturating_add(skip).saturating_add(hidden.len());
    // the collector's buffers (Tantivy keeps twice the limit while it collects one segment,
    // the limit per collected segment, and twice the limit again to merge them) and the page
    let mut charge = budget.reserve(0)?;
    let entries = collect.saturating_mul(searcher.segment_readers().len().saturating_add(4));
    crate::kbx_dir::charge(&mut charge, entries.saturating_mul(size_of::<Collected>()))?;
    let mut page: Vec<TextHit> = crate::kbx_dir::charged_vec(&mut charge, want.min(collect))?;
    let order = TopDocs::with_limit(collect).tweak_score(|segment: &SegmentReader| {
        // the same readers as above: opened there, this cannot fail; `None` stays `None`
        let rid = segment.fast_fields().i64(RID).ok();
        move |doc: DocId, score: Score| (score, Reverse(rid.as_ref().and_then(|c| c.first(doc))))
    });
    let statistics = SharedIdf {
        searcher,
        content: fields.content,
    };
    budget.check()?;
    let collected = searcher.search_with_statistics_provider(
        query,
        &Budgeted {
            inner: order,
            budget,
        },
        &statistics,
    );
    budget.check()?;
    let collected: Vec<Collected> = collected?;
    for ((score, Reverse(rid)), _) in collected
        .into_iter()
        .filter(|(_, address)| hidden.binary_search(address).is_err())
        .skip(skip)
        .take(want)
    {
        page.push(hit(rid, score)?);
    }
    Ok(page)
}

/// `inner` collecting one document at a time and checking `budget` on entering each segment and
/// every [`DOC_BATCH`] documents, so a cancelled or late query stops inside one large segment
/// (C8, PC-17). Tantivy sees an internal error; [`top`] reports the budget's.
struct Budgeted<'b, C> {
    inner: C,
    budget: &'b QueryBudget,
}

impl<C: Collector> Collector for Budgeted<'_, C> {
    type Fruit = C::Fruit;
    type Child = C::Child;

    fn for_segment(
        &self,
        ord: SegmentOrdinal,
        segment: &SegmentReader,
    ) -> tantivy::Result<C::Child> {
        self.inner.for_segment(ord, segment)
    }

    fn requires_scoring(&self) -> bool {
        self.inner.requires_scoring()
    }

    fn merge_fruits(
        &self,
        fruits: Vec<<C::Child as SegmentCollector>::Fruit>,
    ) -> tantivy::Result<C::Fruit> {
        self.inner.merge_fruits(fruits)
    }

    fn collect_segment(
        &self,
        weight: &dyn Weight,
        ord: SegmentOrdinal,
        segment: &SegmentReader,
    ) -> tantivy::Result<<C::Child as SegmentCollector>::Fruit> {
        #[cfg(test)]
        if ord == CANCEL_AT_SEGMENT.get() {
            self.budget.cancel();
        }
        // Before the segment's collector and scorer exist: a segment without matches would
        // otherwise never reach the loop's check.
        if self.budget.check().is_err() {
            return Err(TantivyError::InternalError("query budget exceeded".into()));
        }
        let mut child = self.for_segment(ord, segment)?;
        let alive = segment.alive_bitset();
        let mut scorer = weight.scorer(segment, 1.0)?;
        #[cfg(test)]
        SEGMENTS_SCORED.set(SEGMENTS_SCORED.get() + 1);
        let mut doc = scorer.doc();
        let mut seen: u32 = 0;
        while doc != TERMINATED {
            if seen.is_multiple_of(DOC_BATCH) && self.budget.check().is_err() {
                return Err(TantivyError::InternalError("query budget exceeded".into()));
            }
            seen = seen.wrapping_add(1);
            #[cfg(test)]
            {
                DOCS_COLLECTED.set(DOCS_COLLECTED.get() + 1);
                if DOCS_COLLECTED.get() == CANCEL_AT_DOC.get() {
                    self.budget.cancel();
                }
            }
            if alive.is_none_or(|a| a.is_alive(doc)) {
                child.collect(doc, scorer.score());
            }
            doc = scorer.advance();
        }
        Ok(child.harvest())
    }
}

/// One collected document: its sort key and its address.
type Collected = ((Score, Reverse<Option<i64>>), DocAddress);

/// A hit: the `rid` from its segment's fast column (a document without one is
/// [`Error::Corrupt`]) and its score (TXT-05: nothing else).
fn hit(rid: Option<i64>, score: Score) -> Result<TextHit> {
    Ok(TextHit {
        rid: rid.ok_or(Error::Corrupt("rid"))?,
        score: f64::from(score),
    })
}

/// Run `q` against `searcher` without the documents of `hidden` (sorted: a catalog snapshot's
/// documents that a newer tombstone hides, spec 11 T7): they never take a place in the order
/// or a page. Lexical: the AND expression first, widened to OR when it holds fewer than
/// `sufficient` hits in all; the decision is made on the unpaged result (the strict collection
/// reaches at least `sufficient` hits from the start when they exist), so every page of one
/// query comes from one expression and a continuation never repeats a hit. The
/// collector and the page are charged on `budget` while they are built; the page returned is
/// the caller's to charge.
pub(crate) fn run_hiding(
    fields: &Fields,
    weights: &Weights,
    searcher: &Searcher,
    q: &TextQuery<'_>,
    hidden: &[DocAddress],
    budget: &QueryBudget,
) -> Result<Searched> {
    if q.limit == 0 {
        return Ok(Searched::Hits {
            hits: vec![],
            exhausted: false,
        });
    }
    let empty = Searched::Hits {
        hits: vec![],
        exhausted: true,
    };
    let found = match q.mode {
        MatchMode::Lexical => {
            let ops = operands(q.text);
            let identifier = classify(q.text) == QueryClass::Identifier;
            let Some(strict) = lexical(
                searcher,
                fields,
                weights,
                &ops,
                Occur::Must,
                identifier,
                &q.filter,
                budget,
            )?
            else {
                return Ok(empty);
            };
            // the strict result is read from the start through this page and at least
            // `sufficient` rows, so the widening decision is the unpaged one for every page
            let through = q.skip.saturating_add(q.limit).saturating_add(1);
            let strict_hits = top(
                searcher,
                fields,
                strict.as_ref(),
                0,
                through.max(q.sufficient),
                hidden,
                budget,
            )?;
            if strict_hits.len() >= q.sufficient {
                strict_hits.into_iter().skip(q.skip).collect()
            } else {
                match lexical(
                    searcher,
                    fields,
                    weights,
                    &ops,
                    Occur::Should,
                    identifier,
                    &q.filter,
                    budget,
                )? {
                    Some(widened) => top(
                        searcher,
                        fields,
                        widened.as_ref(),
                        q.skip,
                        q.limit + 1,
                        hidden,
                        budget,
                    )?,
                    None => strict_hits.into_iter().skip(q.skip).collect(),
                }
            }
        }
        MatchMode::Exact => {
            let name = tokens(searcher.index(), fields.name, q.text.trim())?;
            let Some(term) = name.first().filter(|s| !s.is_empty()) else {
                return Ok(empty);
            };
            let mut all = filters(fields, &q.filter);
            all.push((
                Occur::Must,
                Box::new(ConstScoreQuery::new(raw_term(fields.name, term), 1.0)),
            ));
            top(
                searcher,
                fields,
                &BooleanQuery::new(all),
                q.skip,
                q.limit.saturating_add(1),
                hidden,
                budget,
            )?
        }
        MatchMode::Fuzzy => {
            let Some(query) = fuzzy(searcher, fields, q.text, &q.filter)? else {
                return Ok(empty);
            };
            top(
                searcher,
                fields,
                query.as_ref(),
                q.skip,
                q.limit + 1,
                hidden,
                budget,
            )?
        }
    };
    let exhausted = found.len() <= q.limit;
    Ok(Searched::Hits {
        hits: found.into_iter().take(q.limit).collect(),
        exhausted,
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)] // test code: failures are the assertion
mod tests {
    use super::{Operand, Weights, operands, run_hiding};
    use crate::analyzers::register;
    use crate::schema::{ACTIVE, Fields, schema};
    use kaban_core::query_budget::{BudgetExceeded, Limit, QueryBudget};
    use kaban_core::text_index::{MatchMode, Searched, SeedFilter, TextQuery};
    use kaban_core::{RecallQuery, config::Recall};
    use tantivy::{Index, TantivyDocument};

    /// An empty in-memory index with the adapter's schema, analyzers and default weights.
    fn raw_index() -> (Index, Fields, Weights) {
        let (schema, fields) = schema();
        let index = Index::create_in_ram(schema);
        register(&index);
        let ontology = kaban_core::shipped::resolved().unwrap();
        let weights = Weights::of(&ontology, &Recall::default());
        (index, fields, weights)
    }

    /// An active `Fact` of revision 1 in `ws` with `text`.
    fn doc(fields: &Fields, rid: i64, ws: &str, text: &str) -> TantivyDocument {
        let mut d = TantivyDocument::default();
        d.add_text(fields.id, format!("id-{rid}"));
        d.add_i64(fields.rid, rid);
        d.add_i64(fields.revision, 1);
        d.add_text(fields.kind, "Fact");
        d.add_text(fields.workspace, ws);
        d.add_text(fields.lifecycle, ACTIVE);
        d.add_text(fields.content[0], text);
        d
    }

    /// The `(rid, score)` page `skip..skip + limit` of the lexical `q` on a fresh searcher,
    /// with its `exhausted` flag.
    fn page(
        index: &Index,
        fields: &Fields,
        weights: &Weights,
        q: &RecallQuery,
        sufficient: usize,
        skip: usize,
        limit: usize,
    ) -> (Vec<(i64, f64)>, bool) {
        let searcher = index.reader().unwrap().searcher();
        match run_hiding(
            fields,
            weights,
            &searcher,
            &TextQuery {
                text: &q.query,
                mode: MatchMode::Lexical,
                filter: SeedFilter::of(q),
                limit,
                sufficient,
                skip,
            },
            &[],
            &QueryBudget::new(u64::MAX, None),
        )
        .unwrap()
        {
            Searched::Hits { hits, exhausted } => (
                hits.into_iter()
                    .map(|h| (h.rid, h.score))
                    .collect::<Vec<_>>(),
                exhausted,
            ),
            Searched::Unavailable => panic!("built"),
        }
    }

    /// The operand parse is `fts_expr`'s: phrases kept whole, one-character tokens dropped,
    /// the prefix marker on the last token of its word only.
    #[test]
    fn operands_mirror_fts_expr() {
        let op = |words: &str, prefix, quoted| Operand {
            quoted,
            words: words.into(),
            prefix,
        };
        assert_eq!(
            operands(r#"a "two words" foo/bar_baz* x"#),
            vec![op("two words", false, true), op("foo/bar_baz", true, false)]
        );
        assert_eq!(operands("  "), vec![]);
        let long = "quokka ".repeat(5_000);
        assert_eq!(operands(&long).len(), super::MAX_OPERANDS);
    }

    /// Determinism across segments and a merge (SS-08): identical texts score the same, so
    /// the order among them is the `rid` order, whatever the segment a document lives in and
    /// whatever its document address; after merging the segments into one the page is the same.
    /// Two commits put the lower rid in the later segment, where an address tie-break would
    /// list it last.
    #[test]
    fn equal_scores_order_by_rid_across_segments_and_after_a_merge() {
        let (index, fields, weights) = raw_index();
        let mut writer = index.writer_with_num_threads(1, 32 << 20).unwrap();
        for rid in [7, 9] {
            writer
                .add_document(doc(&fields, rid, "default", "quokka wombat crossing"))
                .unwrap();
        }
        writer.commit().unwrap();
        for rid in [2, 5] {
            writer
                .add_document(doc(&fields, rid, "default", "quokka wombat crossing"))
                .unwrap();
        }
        writer.commit().unwrap();
        let reader = index.reader().unwrap();
        assert_eq!(reader.searcher().segment_readers().len(), 2);
        let q = RecallQuery {
            query: "quokka".into(),
            ..Default::default()
        };
        let page = |skip: usize, limit: usize| page(&index, &fields, &weights, &q, 1, skip, limit);
        let before = page(0, 10);
        assert_eq!(
            before.0.iter().map(|(rid, _)| *rid).collect::<Vec<_>>(),
            [2, 5, 7, 9]
        );
        assert!(before.1);
        assert_eq!(
            page(1, 2),
            (before.0[1..3].to_vec(), false),
            "a continuation"
        );
        let segments = index.searchable_segment_ids().unwrap();
        writer.merge(&segments).wait().unwrap();
        assert_eq!(index.searchable_segment_ids().unwrap().len(), 1);
        assert_eq!(
            page(0, 10),
            before,
            "the same order and scores after the merge"
        );
    }

    /// A prefix expands to every lexeme under it (SS-08 prefix functionality; T1 review
    /// t1-1): sixty lexemes share `quok`, fifty of them in another workspace and first in
    /// dictionary order, five of the wanted workspace's ten in the same segment and five in a
    /// second one. Tantivy's default expansion stops at fifty terms per segment, so the wanted
    /// rows past the cut vanished (the filtered-out workspace consumed the budget) and a merge
    /// changed the page. The page is the wanted ten before and after the merge, for the
    /// one-token prefix and the phrase prefix alike, and the other workspace's fifty are all
    /// found.
    #[test]
    fn a_prefix_matches_every_lexeme_under_it_whatever_the_segment_layout() {
        let (index, fields, weights) = raw_index();
        let mut writer = index.writer_with_num_threads(1, 32 << 20).unwrap();
        let text = |n: i64| format!("shore quok{n:02} crossing");
        for n in 0..50 {
            writer
                .add_document(doc(&fields, n, "other", &text(n)))
                .unwrap();
        }
        for n in 50..55 {
            writer
                .add_document(doc(&fields, n, "wanted", &text(n)))
                .unwrap();
        }
        writer.commit().unwrap();
        for n in 55..60 {
            writer
                .add_document(doc(&fields, n, "wanted", &text(n)))
                .unwrap();
        }
        writer.commit().unwrap();
        assert_eq!(index.searchable_segment_ids().unwrap().len(), 2);
        let wanted: Vec<i64> = (50..60).collect();
        let in_ws = |text: &str, ws: &str| RecallQuery {
            query: text.into(),
            workspace_id: Some(ws.into()),
            ..Default::default()
        };
        let rids = |q: &RecallQuery, limit: usize| -> Vec<i64> {
            page(&index, &fields, &weights, q, 10, 0, limit)
                .0
                .into_iter()
                .map(|(rid, _)| rid)
                .collect()
        };
        let both = || {
            (
                rids(&in_ws("quok*", "wanted"), 10),
                rids(&in_ws("shore_quok*", "wanted"), 10),
            )
        };
        let before = both();
        assert_eq!(before.0, wanted, "one-token prefix over two segments");
        assert_eq!(before.1, wanted, "phrase prefix over two segments");
        assert_eq!(rids(&in_ws("quok*", "other"), 100).len(), 50);
        let segments = index.searchable_segment_ids().unwrap();
        writer.merge(&segments).wait().unwrap();
        assert_eq!(index.searchable_segment_ids().unwrap().len(), 1);
        assert_eq!(both(), before, "the same page after the merge");
        assert_eq!(rids(&in_ws("quok*", "other"), 100).len(), 50);
    }

    /// PC-17 (T7 end review M2): a prefix's dictionary scan checks the budget every batch of
    /// terms, so a search cancelled before it runs returns the cancellation having visited at
    /// most one batch of the dictionary.
    #[test]
    fn a_cancelled_prefix_search_visits_at_most_one_batch_of_dictionary_terms() {
        // Arrange: 5,000 terms under one prefix; the budget is cancelled before the search
        let (index, fields, weights) = raw_index();
        let mut writer = index.writer_with_num_threads(1, 32 << 20).unwrap();
        for n in 0..5_000 {
            writer
                .add_document(doc(&fields, n, "default", &format!("quok{n:05}")))
                .unwrap();
        }
        writer.commit().unwrap();
        let searcher = index.reader().unwrap().searcher();
        let budget = QueryBudget::new(u64::MAX, None);
        budget.cancel();
        let q = RecallQuery {
            query: "quok*".into(),
            ..Default::default()
        };
        super::TERMS_VISITED.set(0);

        // Act
        let outcome = run_hiding(
            &fields,
            &weights,
            &searcher,
            &TextQuery {
                text: &q.query,
                mode: MatchMode::Lexical,
                filter: SeedFilter::of(&q),
                limit: 10,
                sufficient: 10,
                skip: 0,
            },
            &[],
            &budget,
        );

        // Assert
        assert!(
            matches!(
                outcome,
                Err(crate::Error::Budget(BudgetExceeded {
                    limit: Limit::Cancelled,
                    ..
                }))
            ),
            "expected the budget's cancellation, got {outcome:?}"
        );
        let visited = super::TERMS_VISITED.get();
        assert!(
            visited <= u64::from(super::TERM_BATCH),
            "dictionary terms visited after the cancellation: {visited}"
        );
    }

    /// C8 (T14 midpoint M3): collection checks the budget every batch of documents, so a query
    /// cancelled while one large segment is collected stops within that batch.
    #[test]
    fn a_search_cancelled_during_collection_stops_within_one_batch_of_documents() {
        // Arrange: 5,000 matches in one segment; the budget is cancelled at the tenth
        let (index, fields, weights) = raw_index();
        let mut writer = index.writer_with_num_threads(1, 32 << 20).unwrap();
        for n in 0..5_000 {
            writer
                .add_document(doc(&fields, n, "default", "quokka"))
                .unwrap();
        }
        writer.commit().unwrap();
        let searcher = index.reader().unwrap().searcher();
        assert_eq!(searcher.segment_readers().len(), 1);
        let budget = QueryBudget::new(u64::MAX, None);
        super::DOCS_COLLECTED.set(0);
        super::CANCEL_AT_DOC.set(10);

        // Act
        let outcome = run_hiding(
            &fields,
            &weights,
            &searcher,
            &TextQuery {
                text: "quokka",
                mode: MatchMode::Lexical,
                filter: SeedFilter::of(&RecallQuery::default()),
                limit: 10,
                sufficient: 10,
                skip: 0,
            },
            &[],
            &budget,
        );
        super::CANCEL_AT_DOC.set(u64::MAX);

        // Assert
        assert!(
            matches!(
                outcome,
                Err(crate::Error::Budget(BudgetExceeded {
                    limit: Limit::Cancelled,
                    ..
                }))
            ),
            "expected the budget's cancellation, got {outcome:?}"
        );
        let collected = super::DOCS_COLLECTED.get();
        assert!(
            collected <= u64::from(super::DOC_BATCH),
            "documents collected after the cancellation: {collected}"
        );
    }

    /// C8: collection checks the budget on entering each segment, before its scorer is built,
    /// so a query cancelled between segments stops there even when no later segment matches.
    #[test]
    fn a_search_cancelled_between_segments_builds_no_further_scorer() {
        // Arrange: three segments, one match in the first; cancelled entering the second
        let (index, fields, weights) = raw_index();
        let mut writer = index.writer_with_num_threads(1, 32 << 20).unwrap();
        for (n, text) in ["quokka", "wombat", "wombat"].into_iter().enumerate() {
            writer
                .add_document(doc(&fields, i64::try_from(n).unwrap(), "default", text))
                .unwrap();
            writer.commit().unwrap();
        }
        let searcher = index.reader().unwrap().searcher();
        assert_eq!(searcher.segment_readers().len(), 3);
        let budget = QueryBudget::new(u64::MAX, None);
        super::SEGMENTS_SCORED.set(0);
        super::CANCEL_AT_SEGMENT.set(1);

        // Act
        let outcome = run_hiding(
            &fields,
            &weights,
            &searcher,
            &TextQuery {
                text: "quokka",
                mode: MatchMode::Lexical,
                filter: SeedFilter::of(&RecallQuery::default()),
                limit: 10,
                sufficient: 1,
                skip: 0,
            },
            &[],
            &budget,
        );
        super::CANCEL_AT_SEGMENT.set(u32::MAX);

        // Assert
        assert!(
            matches!(
                outcome,
                Err(crate::Error::Budget(BudgetExceeded {
                    limit: Limit::Cancelled,
                    ..
                }))
            ),
            "expected the budget's cancellation, got {outcome:?}"
        );
        assert_eq!(super::SEGMENTS_SCORED.get(), 1, "segments scored");
    }
}

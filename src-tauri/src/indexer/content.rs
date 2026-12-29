use crate::query::ast::RangeOp;
use crate::query::parser::NEAR_MAX_DISTANCE;
use parking_lot::{Mutex, RwLock};
use std::collections::{HashMap, HashSet, VecDeque};
use std::fs;
use std::io::Read;
use std::ops::Bound;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::SystemTime;
use tantivy::collector::{DocSetCollector, TopDocs};
use tantivy::fieldnorm::FieldNormReader;
use tantivy::postings::{Postings, SegmentPostings};
use tantivy::query::{
    AllQuery, Bm25Weight, BooleanQuery, EmptyQuery, EmptyScorer, EnableScoring, Explanation, Occur,
    PhraseQuery, Query, QueryClone, QueryParser, RangeQuery, RegexQuery, Scorer, TermQuery, Weight,
};
use tantivy::schema::*;
use tantivy::tokenizer::NgramTokenizer;
use tantivy::{
    DocId, DocSet, Index, IndexReader, IndexWriter, ReloadPolicy, Score, SeekDangerResult,
    SegmentReader, TERMINATED, TantivyDocument, Term, doc,
};

/// Wraps an exact query used as a `MustNot` clause so its scorer exposes a
/// safe `seek_danger`. Tantivy 0.27's `PhraseScorer::seek_danger` asserts that
/// the target is not before the current doc, while `Exclude` probes with the
/// first underlying doc (which may precede the phrase's first match). Routing
/// probes through the normal `seek` keeps phrase exclusions panic-free without
/// changing which documents match.
#[derive(Debug)]
struct SafeExclusionQuery {
    inner: Box<dyn Query>,
}

impl Clone for SafeExclusionQuery {
    fn clone(&self) -> Self {
        Self {
            inner: self.inner.box_clone(),
        }
    }
}

impl Query for SafeExclusionQuery {
    fn weight(&self, enable_scoring: EnableScoring<'_>) -> tantivy::Result<Box<dyn Weight>> {
        Ok(Box::new(SafeExclusionWeight {
            inner: self.inner.weight(enable_scoring)?,
        }))
    }

    fn query_terms<'a>(&'a self, visitor: &mut dyn FnMut(&'a Term, bool)) {
        self.inner.query_terms(visitor);
    }
}

struct SafeExclusionWeight {
    inner: Box<dyn Weight>,
}

impl Weight for SafeExclusionWeight {
    fn scorer(&self, reader: &SegmentReader, boost: Score) -> tantivy::Result<Box<dyn Scorer>> {
        Ok(Box::new(SafeExclusionScorer {
            inner: self.inner.scorer(reader, boost)?,
        }))
    }

    fn explain(&self, reader: &SegmentReader, doc: DocId) -> tantivy::Result<Explanation> {
        self.inner.explain(reader, doc)
    }

    fn count(&self, reader: &SegmentReader) -> tantivy::Result<u32> {
        self.inner.count(reader)
    }
}

struct SafeExclusionScorer {
    inner: Box<dyn Scorer>,
}

impl DocSet for SafeExclusionScorer {
    fn advance(&mut self) -> DocId {
        self.inner.advance()
    }

    fn seek(&mut self, target: DocId) -> DocId {
        let doc = self.inner.doc();
        if doc == TERMINATED || doc >= target {
            doc
        } else {
            self.inner.seek(target)
        }
    }

    fn seek_danger(&mut self, target: DocId) -> SeekDangerResult {
        if target >= TERMINATED {
            return SeekDangerResult::SeekLowerBound(target);
        }
        let doc = self.inner.doc();
        if doc == target {
            SeekDangerResult::Found
        } else if doc < target {
            let next = self.inner.seek(target);
            if next == target {
                SeekDangerResult::Found
            } else {
                SeekDangerResult::SeekLowerBound(next)
            }
        } else {
            SeekDangerResult::SeekLowerBound(doc)
        }
    }

    fn doc(&self) -> DocId {
        self.inner.doc()
    }

    fn size_hint(&self) -> u32 {
        self.inner.size_hint()
    }
}

impl Scorer for SafeExclusionScorer {
    fn score(&mut self) -> Score {
        self.inner.score()
    }
}

/// Exact span-proximity query over a single position-indexed field.
///
/// Each operand is a non-empty sequence of `(term, rel_pos)` pairs that must
/// appear at exact relative positions `[start + rel_pos]` (preserving gaps left
/// by token filters such as `RemoveLongFilter`). Consecutive operands
/// `operands[i]` and `operands[i + 1]` must match at distinct spans separated
/// by at most `distances[i]` intervening tokens, regardless of which operand
/// appears first in the document.
#[derive(Clone, Debug)]
struct ProximityQuery {
    field: Field,
    /// Deduplicated terms across all operands in first-seen order.
    unique_terms: Vec<Term>,
    /// Each operand as `(unique_term_idx, rel_pos)` pairs (each non-empty,
    /// with `operand[0].1 == 0`).
    operands: Vec<Vec<(usize, u32)>>,
    /// Max intervening tokens between `operands[i]` and `operands[i + 1]`.
    distances: Vec<u32>,
}

impl ProximityQuery {
    fn new(field: Field, operand_tokens: &[Vec<(String, u32)>], distances: Vec<u32>) -> Self {
        debug_assert!(operand_tokens.len() >= 2);
        debug_assert_eq!(distances.len() + 1, operand_tokens.len());

        let mut term_indices: HashMap<&str, usize> = HashMap::new();
        let mut unique_terms: Vec<Term> = Vec::new();
        let mut operands: Vec<Vec<(usize, u32)>> = Vec::with_capacity(operand_tokens.len());

        for tokens in operand_tokens {
            debug_assert!(!tokens.is_empty());
            let mut op = Vec::with_capacity(tokens.len());
            for (token, rel_pos) in tokens {
                let idx = match term_indices.get(token.as_str()).copied() {
                    Some(existing) => existing,
                    None => {
                        let next = unique_terms.len();
                        unique_terms.push(Term::from_field_text(field, token));
                        term_indices.insert(token.as_str(), next);
                        next
                    }
                };
                op.push((idx, *rel_pos));
            }
            operands.push(op);
        }

        Self {
            field,
            unique_terms,
            operands,
            distances,
        }
    }
}

impl Query for ProximityQuery {
    fn weight(&self, enable_scoring: EnableScoring<'_>) -> tantivy::Result<Box<dyn Weight>> {
        let schema = enable_scoring.schema();
        let field_entry = schema.get_field_entry(self.field);
        let has_positions = field_entry
            .field_type()
            .get_index_record_option()
            .map(IndexRecordOption::has_positions)
            .unwrap_or(false);
        if !has_positions {
            let field_name = field_entry.name();
            return Err(tantivy::TantivyError::SchemaError(format!(
                "Applied proximity query on field {field_name:?}, which does not have positions indexed"
            )));
        }

        let bm25_weight = match enable_scoring {
            EnableScoring::Enabled {
                statistics_provider,
                ..
            } => {
                let mut scoring_terms: Vec<Term> = self
                    .operands
                    .iter()
                    .flatten()
                    .map(|&(idx, _)| self.unique_terms[idx].clone())
                    .collect();
                scoring_terms.sort();
                Some(Bm25Weight::for_terms(statistics_provider, &scoring_terms)?)
            }
            EnableScoring::Disabled { .. } => None,
        };

        Ok(Box::new(ProximityWeight {
            field: self.field,
            unique_terms: self.unique_terms.clone(),
            operands: self.operands.clone(),
            distances: self.distances.clone(),
            bm25_weight,
        }))
    }

    fn query_terms<'a>(&'a self, visitor: &mut dyn FnMut(&'a Term, bool)) {
        for term in &self.unique_terms {
            visitor(term, true);
        }
    }
}

struct ProximityWeight {
    field: Field,
    unique_terms: Vec<Term>,
    operands: Vec<Vec<(usize, u32)>>,
    distances: Vec<u32>,
    bm25_weight: Option<Bm25Weight>,
}

impl ProximityWeight {
    fn fieldnorm_reader(&self, reader: &SegmentReader) -> tantivy::Result<FieldNormReader> {
        if self.bm25_weight.is_some()
            && let Some(fieldnorm_reader) = reader.fieldnorms_readers().get_field(self.field)?
        {
            return Ok(fieldnorm_reader);
        }
        Ok(FieldNormReader::constant(reader.max_doc(), 1))
    }

    fn build_scorer(
        &self,
        reader: &SegmentReader,
        boost: Score,
    ) -> tantivy::Result<Option<ProximityScorer>> {
        let inverted_index = reader.inverted_index(self.field)?;
        let mut postings = Vec::with_capacity(self.unique_terms.len());
        for term in &self.unique_terms {
            let Some(segment_postings) =
                inverted_index.read_postings(term, IndexRecordOption::WithFreqsAndPositions)?
            else {
                return Ok(None);
            };
            postings.push(segment_postings);
        }

        let mut driver_order: Vec<usize> = (0..postings.len()).collect();
        driver_order.sort_by_key(|&idx| postings[idx].cost());

        let bm25_weight = self
            .bm25_weight
            .as_ref()
            .map(|weight| weight.boost_by(boost));
        let fieldnorm_reader = self.fieldnorm_reader(reader)?;
        let num_terms = postings.len();
        let max_operand_len = self.operands.iter().map(Vec::len).max().unwrap_or(1);

        let start_candidate = postings.iter().map(DocSet::doc).max().unwrap_or(TERMINATED);

        let mut scorer = ProximityScorer {
            postings,
            driver_order,
            operands: self.operands.clone(),
            distances: self.distances.clone(),
            pos_bufs: vec![Vec::new(); num_terms],
            cur_spans: Vec::new(),
            next_spans: Vec::new(),
            scratch_spans: Vec::new(),
            cursors_buf: vec![0; max_operand_len.saturating_sub(1)],
            fieldnorm_reader,
            bm25_weight,
            current_doc: 0,
            match_count: 0,
        };
        scorer.find_next_match(start_candidate);
        Ok(Some(scorer))
    }
}

impl Weight for ProximityWeight {
    fn scorer(&self, reader: &SegmentReader, boost: Score) -> tantivy::Result<Box<dyn Scorer>> {
        if let Some(scorer) = self.build_scorer(reader, boost)? {
            Ok(Box::new(scorer))
        } else {
            Ok(Box::new(EmptyScorer))
        }
    }

    fn explain(&self, reader: &SegmentReader, doc: DocId) -> tantivy::Result<Explanation> {
        let Some(mut scorer) = self.build_scorer(reader, 1.0)? else {
            return Err(tantivy::TantivyError::InvalidArgument(format!(
                "Document #{doc} does not match"
            )));
        };
        if scorer.seek(doc) != doc {
            return Err(tantivy::TantivyError::InvalidArgument(format!(
                "Document #{doc} does not match"
            )));
        }
        let fieldnorm_id = scorer.fieldnorm_reader.fieldnorm_id(doc);
        let mut explanation = Explanation::new("Proximity Scorer", scorer.score());
        if let Some(bm25) = scorer.bm25_weight.as_ref() {
            explanation.add_detail(bm25.explain(fieldnorm_id, scorer.match_count));
        }
        Ok(explanation)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct SpanCount {
    span: (u32, u32),
    count: u32,
}

struct ProximityScorer {
    postings: Vec<SegmentPostings>,
    driver_order: Vec<usize>,
    operands: Vec<Vec<(usize, u32)>>,
    distances: Vec<u32>,
    pos_bufs: Vec<Vec<u32>>,
    cur_spans: Vec<SpanCount>,
    next_spans: Vec<(u32, u32)>,
    scratch_spans: Vec<SpanCount>,
    cursors_buf: Vec<usize>,
    fieldnorm_reader: FieldNormReader,
    bm25_weight: Option<Bm25Weight>,
    current_doc: DocId,
    match_count: u32,
}

impl ProximityScorer {
    fn find_next_match(&mut self, mut candidate: DocId) -> DocId {
        loop {
            let doc = seek_postings_intersection(&mut self.postings, &self.driver_order, candidate);
            if doc == TERMINATED {
                self.current_doc = TERMINATED;
                self.match_count = 0;
                return TERMINATED;
            }
            let count = self.eval_current_doc();
            if count > 0 {
                self.current_doc = doc;
                self.match_count = count;
                return doc;
            }
            candidate = doc.saturating_add(1);
        }
    }

    fn eval_current_doc(&mut self) -> u32 {
        for (posting, buf) in self.postings.iter_mut().zip(self.pos_bufs.iter_mut()) {
            posting.positions(buf);
        }
        collect_operand_spans(
            &self.operands[0],
            &self.pos_bufs,
            &mut self.cursors_buf,
            &mut self.next_spans,
        );
        if self.next_spans.is_empty() {
            return 0;
        }
        self.cur_spans.clear();
        self.cur_spans.extend(
            self.next_spans
                .iter()
                .map(|&span| SpanCount { span, count: 1 }),
        );
        for (step, &max_gap) in self.distances.iter().enumerate() {
            collect_operand_spans(
                &self.operands[step + 1],
                &self.pos_bufs,
                &mut self.cursors_buf,
                &mut self.next_spans,
            );
            if self.next_spans.is_empty() {
                return 0;
            }
            count_reachable_spans(
                &self.cur_spans,
                &self.next_spans,
                max_gap,
                &mut self.scratch_spans,
            );
            if self.scratch_spans.is_empty() {
                return 0;
            }
            std::mem::swap(&mut self.cur_spans, &mut self.scratch_spans);
        }
        self.cur_spans
            .iter()
            .fold(0u32, |acc, item| acc.saturating_add(item.count))
    }
}

impl DocSet for ProximityScorer {
    fn advance(&mut self) -> DocId {
        if self.current_doc == TERMINATED {
            return TERMINATED;
        }
        self.find_next_match(self.current_doc.saturating_add(1))
    }

    fn seek(&mut self, target: DocId) -> DocId {
        if self.current_doc == TERMINATED || self.current_doc >= target {
            return self.current_doc;
        }
        self.find_next_match(target)
    }

    fn doc(&self) -> DocId {
        self.current_doc
    }

    fn size_hint(&self) -> u32 {
        self.driver_order
            .first()
            .map(|&idx| self.postings[idx].size_hint())
            .unwrap_or(0)
    }
}

impl Scorer for ProximityScorer {
    fn score(&mut self) -> Score {
        if let Some(bm25) = self.bm25_weight.as_ref() {
            let fieldnorm_id = self.fieldnorm_reader.fieldnorm_id(self.current_doc);
            bm25.score(fieldnorm_id, self.match_count)
        } else {
            1.0
        }
    }
}

fn seek_postings_intersection(
    postings: &mut [SegmentPostings],
    driver_order: &[usize],
    mut candidate: DocId,
) -> DocId {
    'outer: loop {
        if candidate >= TERMINATED {
            return TERMINATED;
        }
        for &idx in driver_order {
            let posting = &mut postings[idx];
            let doc = posting.doc();
            let next = if doc < candidate {
                posting.seek(candidate)
            } else {
                doc
            };
            if next >= TERMINATED {
                return TERMINATED;
            }
            if next > candidate {
                candidate = next;
                continue 'outer;
            }
        }
        return candidate;
    }
}

/// Finds all exact token spans `[start, start + last_rel_pos]` for one operand
/// in the current document, honoring relative token offsets preserved from the
/// field analyzer.
fn collect_operand_spans(
    operand: &[(usize, u32)],
    pos_bufs: &[Vec<u32>],
    cursors: &mut [usize],
    out: &mut Vec<(u32, u32)>,
) {
    out.clear();
    if operand.len() == 1 {
        for &pos in &pos_bufs[operand[0].0] {
            out.push((pos, pos));
        }
        return;
    }
    let first = &pos_bufs[operand[0].0];
    let needed = operand.len() - 1;
    for cursor in cursors.iter_mut().take(needed) {
        *cursor = 0;
    }
    let last_rel_pos = operand.last().expect("non-empty operand").1;
    'outer: for &start in first {
        for (idx, &(term_idx, rel_pos)) in operand[1..].iter().enumerate() {
            let Some(target) = start.checked_add(rel_pos) else {
                break 'outer;
            };
            let positions = &pos_bufs[term_idx];
            let cursor = &mut cursors[idx];
            while *cursor < positions.len() && positions[*cursor] < target {
                *cursor += 1;
            }
            if *cursor >= positions.len() {
                break 'outer;
            }
            if positions[*cursor] != target {
                continue 'outer;
            }
        }
        out.push((start, start + last_rel_pos));
    }
}

/// True when two distinct spans `a` and `b` have at most `max_gap` intervening
/// tokens between them (in either order). Identical spans never match so
/// `alpha near[n] alpha` requires two separate occurrences.
#[cfg(test)]
fn spans_within_gap(a: (u32, u32), b: (u32, u32), max_gap: u32) -> bool {
    if a == b {
        return false;
    }
    let gap = if a.1 < b.0 {
        b.0 - a.1 - 1
    } else if b.1 < a.0 {
        a.0 - b.1 - 1
    } else {
        0
    };
    gap <= max_gap
}

/// Computes, for each span `b` in `next`, the saturated count of matching chains
/// ending at `b` by summing `prev[i].count` over all `prev[i]` within `max_gap`
/// intervening tokens of `b` (excluding exact self-spans `prev[i].span == b`).
///
/// Both inputs must be sorted by start position and fixed-width within each
/// slice. Because `gap(a, b) <= max_gap` is equivalent to
/// `a.1 + (max_gap + 1) >= b.0 && a.0 <= b.1 + (max_gap + 1)`, the matching
/// indices form a monotone sliding window `[lo, hi)` in `prev`, running in
/// `O(|prev| + |next|)` time. Accumulating the window sum in `u128` keeps
/// window eviction and self-span subtraction exact even when individual counts
/// saturate at `u32::MAX`.
fn count_reachable_spans(
    prev: &[SpanCount],
    next: &[(u32, u32)],
    max_gap: u32,
    out: &mut Vec<SpanCount>,
) {
    out.clear();
    let mut lo = 0usize;
    let mut hi = 0usize;
    let mut eq = 0usize;
    let mut window_sum: u128 = 0;
    let gap_plus_one = u64::from(max_gap) + 1;

    for &b in next {
        let b_start = u64::from(b.0);
        let b_end = u64::from(b.1);
        while hi < prev.len() && u64::from(prev[hi].span.0) <= b_end + gap_plus_one {
            window_sum += u128::from(prev[hi].count);
            hi += 1;
        }
        while lo < hi && u64::from(prev[lo].span.1) + gap_plus_one < b_start {
            window_sum -= u128::from(prev[lo].count);
            lo += 1;
        }
        if lo == hi {
            continue;
        }
        eq = eq.max(lo);
        while eq < hi && prev[eq].span < b {
            eq += 1;
        }
        let mut reachable = window_sum;
        let mut k = eq;
        while k < hi && prev[k].span == b {
            reachable -= u128::from(prev[k].count);
            k += 1;
        }
        if reachable > 0 {
            out.push(SpanCount {
                span: b,
                count: reachable.min(u128::from(u32::MAX)) as u32,
            });
        }
    }
}

/// Converts a size predicate into Tantivy term bounds over the `size` fast
/// field.
fn size_range_terms(field: Field, range: RangeOp) -> (Bound<Term>, Bound<Term>) {
    match range {
        RangeOp::Lt(value) => (
            Bound::Unbounded,
            Bound::Excluded(Term::from_field_u64(field, value)),
        ),
        RangeOp::Lte(value) => (
            Bound::Unbounded,
            Bound::Included(Term::from_field_u64(field, value)),
        ),
        RangeOp::Gt(value) => (
            Bound::Excluded(Term::from_field_u64(field, value)),
            Bound::Unbounded,
        ),
        RangeOp::Gte(value) => (
            Bound::Included(Term::from_field_u64(field, value)),
            Bound::Unbounded,
        ),
        RangeOp::Between(low, high) => (
            Bound::Included(Term::from_field_u64(field, low)),
            Bound::Included(Term::from_field_u64(field, high)),
        ),
    }
}

/// Canonicalizes OCR/lookalike characters for the folded trigram tier.
///
/// Spaces and punctuation are preserved, so folding never joins two words.
/// The mapping is intentionally lossy in one direction: `rn → m`, `vv → w`,
/// and `cl → d` make the longer spelling match the shorter query.
pub fn fold(text: &str) -> String {
    let lower = text.to_lowercase();
    let chars: Vec<char> = lower.chars().collect();
    let mut out = String::with_capacity(lower.len());
    let mut index = 0;
    while index < chars.len() {
        match chars[index] {
            'r' if chars.get(index + 1) == Some(&'n') => {
                out.push('m');
                index += 2;
                continue;
            }
            'v' if chars.get(index + 1) == Some(&'v') => {
                out.push('w');
                index += 2;
                continue;
            }
            'c' if chars.get(index + 1) == Some(&'l') => {
                out.push('d');
                index += 2;
                continue;
            }
            '0' => out.push('o'),
            '1' | 'l' | '|' => out.push('i'),
            '5' | '$' => out.push('s'),
            '8' => out.push('b'),
            other => out.push(other),
        }
        index += 1;
    }
    out
}

/// Verifies a folded candidate against the original text.
///
/// Every query term of three or more characters must occur exactly, or within
/// the OCR budget: one misread for 4–7 characters, two for 8+. Shorter terms
/// must match exactly.
pub fn verify_folded(raw: &str, query: &str) -> bool {
    let lower = raw.to_lowercase();
    let terms: Vec<&str> = query
        .split(|ch: char| !ch.is_alphanumeric())
        .filter(|term| term.chars().count() >= 3)
        .collect();
    if terms.is_empty() {
        return false;
    }
    terms.iter().all(|term| term_matches(&lower, term))
}

fn term_matches(raw_lower: &str, term: &str) -> bool {
    let term_lower = term.to_lowercase();
    let folded_term = fold(&term_lower);
    if raw_lower.contains(&term_lower) {
        return true;
    }
    let budget = match folded_term.chars().count() {
        4..=7 => 1,
        8.. => 2,
        _ => 0,
    };
    if budget == 0 {
        // The two-character to one-character folds are exact mappings, so a
        // one-character folded term still has to match a whole folded word.
        return raw_lower
            .split(|ch: char| !ch.is_alphanumeric())
            .filter(|word| !word.is_empty())
            .any(|word| fold(word) == folded_term);
    }
    let needle: Vec<char> = folded_term.chars().collect();
    raw_lower
        .split(|ch: char| !ch.is_alphanumeric())
        .filter(|word| !word.is_empty())
        .filter(|word| {
            let folded_word = fold(word);
            folded_word.chars().count().abs_diff(needle.len()) <= budget
        })
        .any(|word| {
            let folded_word = fold(word);
            let hay: Vec<char> = folded_word.chars().collect();
            edit_distance_within(&needle, &hay.iter().collect::<String>(), budget)
        })
}

fn edit_distance_within(needle: &[char], haystack: &str, budget: usize) -> bool {
    let hay: Vec<char> = haystack.chars().collect();
    if needle.len().abs_diff(hay.len()) > budget {
        return false;
    }
    let mut previous: Vec<usize> = (0..=hay.len()).collect();
    for (i, needle_char) in needle.iter().enumerate() {
        let mut current = vec![i + 1; hay.len() + 1];
        let mut row_min = current[0];
        for (j, hay_char) in hay.iter().enumerate() {
            let substitution = previous[j] + usize::from(needle_char != hay_char);
            current[j + 1] = (previous[j + 1] + 1).min(current[j] + 1).min(substitution);
            row_min = row_min.min(current[j + 1]);
        }
        if row_min > budget {
            return false;
        }
        previous = current;
    }
    previous[hay.len()] <= budget
}

/// Returns true when `text` contains a `near[x]` proximity operator.
pub fn contains_near(text: &str) -> bool {
    text.split_whitespace().any(parse_near_distance_opt)
}

fn parse_near_distance_opt(tok: &str) -> bool {
    parse_near_distance(tok).is_some()
}

fn parse_near_distance(tok: &str) -> Option<u32> {
    let lower = tok.to_ascii_lowercase();
    let rest = lower.strip_prefix("near")?;
    let rest = rest.trim();
    let inner = rest.strip_prefix('[')?;
    let digits: String = inner.chars().take_while(|c| c.is_ascii_digit()).collect();
    if digits.is_empty() {
        return None;
    }
    let after = inner[digits.len()..].trim();
    if after != "]" {
        return None;
    }
    digits.parse().ok()
}

/// Parsed unit from a raw `near[n]` group string.
#[derive(Debug, Clone, PartialEq, Eq)]
struct NearUnit {
    text: String,
    quoted: bool,
}

/// Structured segment produced when splitting a raw string containing `near[n]`.
#[derive(Debug, Clone, PartialEq, Eq)]
enum NearSegment {
    Plain(String),
    Phrase(String),
    Proximity {
        operands: Vec<String>,
        distances: Vec<u32>,
    },
}

/// Splits a raw proximity expression into operands, keeping a double-quoted
/// phrase as one unit even though it contains whitespace.
fn near_units(input: &str) -> Vec<NearUnit> {
    let tokens: Vec<&str> = input.split_whitespace().collect();
    let mut units = Vec::new();
    let mut i = 0;
    while i < tokens.len() {
        let token = tokens[i];
        if let Some(inner) = token.strip_prefix('"') {
            if let Some(stripped) = inner.strip_suffix('"') {
                units.push(NearUnit {
                    text: stripped.to_string(),
                    quoted: true,
                });
                i += 1;
                continue;
            }
            let mut end = i + 1;
            while end < tokens.len() && !tokens[end].ends_with('"') {
                end += 1;
            }
            if end < tokens.len() {
                let joined = tokens[i..=end].join(" ");
                let stripped = joined
                    .strip_prefix('"')
                    .and_then(|s| s.strip_suffix('"'))
                    .unwrap_or(&joined);
                units.push(NearUnit {
                    text: stripped.to_string(),
                    quoted: true,
                });
                i = end + 1;
                continue;
            }
        }
        units.push(NearUnit {
            text: token.to_string(),
            quoted: false,
        });
        i += 1;
    }
    units
}

/// Parses a raw string that may contain `near[n]` operators into plain/phrase
/// segments and exact-operand proximity chains.
///
/// A `near[d]` operator is never emitted as a term: when it cannot bind an
/// operand on both sides (leading, trailing typo, doubled `a near[2] near[3] b`,
/// where the last distance wins to match the query parser) it is dropped.
fn parse_near_segments(input: &str) -> Vec<NearSegment> {
    let units = near_units(input);
    let mut out = Vec::new();
    let mut i = 0;
    while i < units.len() {
        if !units[i].quoted && parse_near_distance(&units[i].text).is_some() {
            i += 1;
            continue;
        }
        let first_quoted = units[i].quoted;
        let mut operands: Vec<String> = vec![units[i].text.clone()];
        let mut distances: Vec<u32> = Vec::new();
        let mut j = i + 1;
        loop {
            let mut last_op: Option<u32> = None;
            while j < units.len()
                && !units[j].quoted
                && let Some(d) = parse_near_distance(&units[j].text)
            {
                last_op = Some(d.min(NEAR_MAX_DISTANCE));
                j += 1;
            }
            let Some(d) = last_op else {
                break;
            };
            if j >= units.len() {
                break;
            }
            operands.push(units[j].text.clone());
            distances.push(d);
            j += 1;
        }
        i = j;
        if operands.len() >= 2 {
            out.push(NearSegment::Proximity {
                operands,
                distances,
            });
        } else if let Some(text) = operands.pop() {
            if first_quoted {
                out.push(NearSegment::Phrase(text));
            } else {
                out.push(NearSegment::Plain(text));
            }
        }
    }
    out
}

pub struct SnippetCache {
    capacity: usize,
    map: HashMap<PathBuf, (String, String)>, // (original, lowercase)
    order: VecDeque<PathBuf>,
}

impl SnippetCache {
    pub fn new(capacity: usize) -> Self {
        Self {
            capacity,
            map: HashMap::new(),
            order: VecDeque::new(),
        }
    }

    pub fn get_or_read(&mut self, path: &Path) -> Option<(&str, &str)> {
        if self.map.contains_key(path) {
            if let Some(pos) = self.order.iter().position(|p| p == path) {
                self.order.remove(pos);
            }
            self.order.push_back(path.to_path_buf());
            return self
                .map
                .get(path)
                .map(|(orig, lower)| (orig.as_str(), lower.as_str()));
        }

        let content = read_text_content(path, 32_000)?;
        let lower = content.to_lowercase();
        if self.map.len() >= self.capacity
            && let Some(oldest) = self.order.pop_front()
        {
            self.map.remove(&oldest);
        }
        self.order.push_back(path.to_path_buf());
        self.map.insert(path.to_path_buf(), (content, lower));
        self.map
            .get(path)
            .map(|(orig, lower)| (orig.as_str(), lower.as_str()))
    }
}

pub struct ContentIndex {
    index: Index,
    reader: IndexReader,
    /// `None` for read-only handles (CLI/MCP): Tantivy takes an exclusive lock
    /// while a writer exists, so a second process can only open the reader.
    writer: Option<Arc<RwLock<IndexWriter>>>,
    pub path_field: Field,
    pub filename_field: Field,
    pub content_field: Field,
    /// Folded text indexed with a 3-gram tokenizer. `None` for a read-only
    /// handle opened on the pre-K5 schema.
    pub content_folded_field: Option<Field>,
    /// Original text used to verify folded candidates. Stored but not indexed.
    pub content_raw_field: Option<Field>,
    pub modified_field: Field,
    /// Exact extension (lowercase) for filter pushdown. `None` on a legacy
    /// read-only handle.
    pub ext_field: Option<Field>,
    /// File size in bytes for range pushdown. `None` on a legacy handle.
    pub size_field: Option<Field>,
    /// True when this construction migrated an older schema and the caller
    /// must force a full content re-extraction.
    pub rebuilt: bool,
    /// Reason recorded when an index was rebuilt during migration.
    pub rebuild_reason: Option<String>,
    snippet_cache: Mutex<SnippetCache>,
}

#[derive(Debug, Clone)]
pub struct ContentMatch {
    pub path: PathBuf,
    pub filename: String,
    pub snippet: Option<String>,
    pub score: f32,
    pub modified: u64,
}

/// Which text field a BM25 group should be scoped to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FieldKind {
    /// Search both `filename` and `content`.
    Any,
    /// Search only `filename`.
    Name,
    /// Search only `content`.
    Content,
}

/// Query shape for one required clause in a content search.
#[derive(Debug, Clone)]
pub enum ContentGroupKind<'a> {
    /// Free-text terms (may include inline `near[n]` operators).
    Plain(&'a str),
    /// Require the analyzed tokens to appear adjacently and in order.
    Phrase(&'a str),
    /// Exact span-proximity chain: each operand must match as an exact
    /// contiguous token sequence, and consecutive operands must appear within
    /// `distances[i]` intervening tokens of each other in the same field.
    Proximity {
        operands: Vec<&'a str>,
        distances: Vec<u32>,
    },
    /// Unsatisfiable clause (e.g. a `near[n]` pair spanning disjoint fields).
    Empty,
}

/// One required clause in a content search.
#[derive(Debug, Clone)]
pub struct ContentGroup<'a> {
    pub kind: FieldKind,
    pub query: ContentGroupKind<'a>,
}

impl<'a> ContentGroup<'a> {
    pub fn plain(kind: FieldKind, text: &'a str) -> Self {
        Self {
            kind,
            query: ContentGroupKind::Plain(text),
        }
    }

    pub fn phrase(kind: FieldKind, text: &'a str) -> Self {
        Self {
            kind,
            query: ContentGroupKind::Phrase(text),
        }
    }

    pub fn proximity(kind: FieldKind, operands: Vec<&'a str>, distances: Vec<u32>) -> Self {
        Self {
            kind,
            query: ContentGroupKind::Proximity {
                operands,
                distances,
            },
        }
    }

    pub fn empty() -> Self {
        Self {
            kind: FieldKind::Any,
            query: ContentGroupKind::Empty,
        }
    }

    /// Appends the plain text operands carried by this group (without quotes
    /// or `near[n]` operator tokens) for snippet extraction and scoring bonuses.
    pub fn push_terms(&self, out: &mut Vec<&'a str>) {
        match &self.query {
            ContentGroupKind::Plain(text) | ContentGroupKind::Phrase(text) => {
                if !text.is_empty() {
                    out.push(text);
                }
            }
            ContentGroupKind::Proximity { operands, .. } => {
                for &op in operands {
                    if !op.is_empty() {
                        out.push(op);
                    }
                }
            }
            ContentGroupKind::Empty => {}
        }
    }
}

/// Filters pushed into the Tantivy query before top-k collection.
///
/// Only positive clauses are represented. Type/lang/name/path and negations
/// remain metadata post-filters; pushing a positive ext/size is always safe
/// because every surviving result must satisfy it too.
#[derive(Debug, Clone, Default)]
pub struct ContentFilters {
    pub ext: Option<String>,
    pub size: Option<crate::query::ast::RangeOp>,
    /// ASCII substrings the path must contain, ignoring case. `/` also matches
    /// `\` on Windows.
    pub path_contains: Vec<String>,
}

impl ContentFilters {
    pub fn is_empty(&self) -> bool {
        self.ext.is_none() && self.size.is_none() && self.path_contains.is_empty()
    }
}

/// Result of a grouped BM25 search that may also include regex clauses.
#[derive(Debug, Clone, Default)]
pub struct ContentSearchOutcome {
    pub matches: Vec<ContentMatch>,
    /// Actionable messages for ignored/invalid regex patterns.
    pub hints: Vec<String>,
}

/// Upper bound on user-supplied regex patterns to avoid pathological cases.
pub const MAX_REGEX_PATTERN_LEN: usize = 1024;

/// Version marker for the content index schema.
/// v1: K5 schema (content_folded + content_raw)
/// v2: K15 schema (CJK-aware "kensaku" tokenizer on filename and content)
/// v3: ext/size fields for filter pushdown (K12/B4)
/// v4: trigram field stores term frequencies only, not positions (#129).
///     Nothing queries positions: folded search builds boolean term queries,
///     and no phrase query exists. Positions were roughly the largest single
///     contributor to index size per file.
pub const CONTENT_SCHEMA_VERSION: u32 = 4;

/// Records the schema version the schema version this index was written with.
///
/// This used to swallow its error. A failed write leaves the marker at version
/// 0, so the next launch reads a stale schema, rebuilds the whole index, and
/// re-extracts every file on every single start, silently.
fn write_schema_marker(path: &std::path::Path) {
    if let Err(error) = fs::write(path, CONTENT_SCHEMA_VERSION.to_string()) {
        log::error!(
            "[Kensaku] could not record the content schema version at {}: {}",
            path.display(),
            error
        );
    }
}

pub const SCHEMA_MARKER_FILE: &str = "content.schema";

/// How often opening the index writer is retried before giving up. Tantivy
/// allows exactly one writer per index directory, and on Windows the previous
/// writer's lock can outlive the handle for a few milliseconds: an index
/// rebuild drops the old `IndexWriter` and reopens the directory right away,
/// and the OCR job hit `LockBusy` there (`schema_v3_index_rebuilds_once_then_stays_put`).
/// Twenty attempts at 100 ms is two seconds, which only costs time when the
/// lock really is held by another process.
const WRITER_OPEN_ATTEMPTS: u32 = 20;
const WRITER_OPEN_BACKOFF: std::time::Duration = std::time::Duration::from_millis(100);

/// Opens the single Tantivy writer for `index`, waiting out a transient
/// `LockBusy`. Any other failure (permissions, corruption, a lock we cannot
/// see) is reported immediately instead of being retried.
fn open_content_writer(index: &Index) -> Result<IndexWriter, String> {
    // A desktop daemon should not reserve a large indexing arena. Tantivy
    // requires ~15 MB per writer thread; one thread with a 16 MB arena keeps
    // the resident footprint small. Indexing is I/O-bound for a personal
    // corpus and extraction, not document insertion, is the real cost.
    let mut attempt = 1;
    loop {
        match index.writer_with_num_threads(1, 16_000_000) {
            Ok(writer) => return Ok(writer),
            Err(tantivy::TantivyError::LockFailure(
                tantivy::directory::error::LockError::LockBusy,
                _,
            )) if attempt < WRITER_OPEN_ATTEMPTS => {
                std::thread::sleep(WRITER_OPEN_BACKOFF);
                attempt += 1;
            }
            Err(error) => return Err(error.to_string()),
        }
    }
}

impl ContentIndex {
    pub fn new(index_dir: &Path) -> Result<Self, String> {
        fs::create_dir_all(index_dir).map_err(|e| e.to_string())?;

        let mut schema_builder = Schema::builder();
        let path_field = schema_builder.add_text_field("path", STRING | STORED);
        let kensaku_indexing = TextFieldIndexing::default()
            .set_tokenizer("kensaku")
            .set_index_option(IndexRecordOption::WithFreqsAndPositions);
        let filename_options = TextOptions::default()
            .set_indexing_options(kensaku_indexing.clone())
            .set_stored();
        let filename_field = schema_builder.add_text_field("filename", filename_options);
        let content_options = TextOptions::default().set_indexing_options(kensaku_indexing);
        let content_field = schema_builder.add_text_field("content", content_options);
        // Frequencies only: folded search queries individual trigram terms
        // through boolean term queries and verifies candidates against the
        // stored raw text, so positions are never read. See schema v4.
        let folded_indexing = TextFieldIndexing::default()
            .set_tokenizer("trigram")
            .set_index_option(IndexRecordOption::WithFreqs);
        let folded_field = schema_builder.add_text_field(
            "content_folded",
            TextOptions::default().set_indexing_options(folded_indexing),
        );
        let raw_field = schema_builder.add_text_field("content_raw", STORED);
        let modified_field = schema_builder.add_u64_field("modified", STORED | FAST);
        // K12/B4: exact extension and byte size, indexed/fast so ext/size
        // filters can narrow the Tantivy query before top-k collection.
        let ext_field = schema_builder.add_text_field("ext", STRING);
        let size_field = schema_builder.add_u64_field("size", FAST);
        let schema = schema_builder.build();

        let mut rebuilt = false;
        let mut rebuild_reason = None;
        let marker_path = index_dir.join(SCHEMA_MARKER_FILE);
        let index = if index_dir.join("meta.json").exists() {
            let existing = Index::open_in_dir(index_dir).map_err(|e| e.to_string())?;
            let existing_schema = existing.schema();
            let has_fields = existing_schema.get_field("content_folded").is_ok()
                && existing_schema.get_field("content_raw").is_ok();
            let has_pushdown = existing_schema.get_field("ext").is_ok()
                && existing_schema.get_field("size").is_ok();
            let marker_version: u32 = fs::read_to_string(&marker_path)
                .ok()
                .and_then(|s| s.trim().parse().ok())
                .unwrap_or(0);
            let compatible = has_fields && has_pushdown && marker_version >= CONTENT_SCHEMA_VERSION;
            if compatible {
                existing
            } else {
                let reason = if !has_fields {
                    "Pre-K5 schema missing content_folded/content_raw fields"
                } else if marker_version < 2 {
                    "K15 CJK tokenizer migration (schema v1 -> v2)"
                } else if !has_pushdown {
                    "K12 filter pushdown migration (schema v2 -> v3)"
                } else if marker_version < 4 {
                    "trigram posting format change (schema v3 -> v4, #129)"
                } else {
                    "Content schema marker is stale"
                };
                rebuild_reason = Some(reason.to_string());
                log::info!("[Kensaku] Content index rebuild required: {}", reason);
                // Tantivy schemas are immutable. Preserve the old derived index
                // beside the live one and rebuild into the live path; the
                // caller marks every file for content re-extraction.
                drop(existing);
                let stamp = SystemTime::now()
                    .duration_since(SystemTime::UNIX_EPOCH)
                    .map(|duration| duration.as_secs())
                    .unwrap_or(0);
                let backup = index_dir.with_file_name(format!("index.legacy-{stamp}"));
                fs::rename(index_dir, &backup).map_err(|e| {
                    format!(
                        "Failed to move legacy content index to {}: {}",
                        backup.display(),
                        e
                    )
                })?;
                fs::create_dir_all(index_dir).map_err(|e| e.to_string())?;
                rebuilt = true;
                let new_index =
                    Index::create_in_dir(index_dir, schema.clone()).map_err(|e| e.to_string())?;
                write_schema_marker(&marker_path);
                new_index
            }
        } else {
            let new_index =
                Index::create_in_dir(index_dir, schema.clone()).map_err(|e| e.to_string())?;
            write_schema_marker(&marker_path);
            new_index
        };
        index
            .tokenizers()
            .register("kensaku", crate::indexer::tokenizer::kensaku_analyzer());
        index.tokenizers().register(
            "trigram",
            NgramTokenizer::new(3, 3, false).map_err(|e| e.to_string())?,
        );

        let writer = open_content_writer(&index)?;

        let reader = index
            .reader_builder()
            .reload_policy(ReloadPolicy::OnCommitWithDelay)
            .try_into()
            .map_err(|e| e.to_string())?;

        Ok(Self {
            index,
            reader,
            writer: Some(Arc::new(RwLock::new(writer))),
            path_field,
            filename_field,
            content_field,
            content_folded_field: Some(folded_field),
            content_raw_field: Some(raw_field),
            modified_field,
            ext_field: Some(ext_field),
            size_field: Some(size_field),
            rebuilt,
            rebuild_reason,
            snippet_cache: Mutex::new(SnippetCache::new(32)),
        })
    }

    /// Opens an existing index for searching only.
    ///
    /// Tantivy allows a writer in the GUI process and readers in other
    /// processes at the same time, so the CLI/MCP surface uses this to read the
    /// live index without taking the exclusive writer lock.
    pub fn open_read_only(index_dir: &Path) -> Result<Self, String> {
        if !index_dir.join("meta.json").exists() {
            return Err(format!("No content index at {}", index_dir.display()));
        }

        let index = Index::open_in_dir(index_dir).map_err(|e| e.to_string())?;
        let schema = index.schema();
        let path_field = schema
            .get_field("path")
            .map_err(|e| format!("Content index is missing the 'path' field: {}", e))?;
        let filename_field = schema
            .get_field("filename")
            .map_err(|e| format!("Content index is missing the 'filename' field: {}", e))?;
        let content_field = schema
            .get_field("content")
            .map_err(|e| format!("Content index is missing the 'content' field: {}", e))?;
        let content_folded_field = schema.get_field("content_folded").ok();
        let content_raw_field = schema.get_field("content_raw").ok();
        let ext_field = schema.get_field("ext").ok();
        let size_field = schema.get_field("size").ok();
        let modified_field = schema
            .get_field("modified")
            .map_err(|e| format!("Content index is missing the 'modified' field: {}", e))?;

        // Read-only handles need the kensaku and trigram tokenizers for query parsing.
        index
            .tokenizers()
            .register("kensaku", crate::indexer::tokenizer::kensaku_analyzer());
        index.tokenizers().register(
            "trigram",
            NgramTokenizer::new(3, 3, false).map_err(|e| e.to_string())?,
        );

        let reader = index
            .reader_builder()
            .reload_policy(ReloadPolicy::OnCommitWithDelay)
            .try_into()
            .map_err(|e| e.to_string())?;

        Ok(Self {
            index,
            reader,
            writer: None,
            path_field,
            filename_field,
            content_field,
            content_folded_field,
            content_raw_field,
            modified_field,
            ext_field,
            size_field,
            rebuilt: false,
            rebuild_reason: None,
            snippet_cache: Mutex::new(SnippetCache::new(32)),
        })
    }

    /// True when this handle can mutate the index.
    pub fn is_writable(&self) -> bool {
        self.writer.is_some()
    }

    /// Deletes every document in the index and commits.
    ///
    /// Used by the in-process rebuild (`IndexerManager::rebuild_all`) when the
    /// index directory itself could not be deleted because another handle
    /// still had it mapped (Windows): purging logically is equivalent, and
    /// Tantivy reclaims the space at the next segment merge.
    pub fn truncate(&mut self) -> Result<(), String> {
        {
            let mut writer = self.writer()?.write();
            writer.delete_all_documents().map_err(|e| e.to_string())?;
            writer.commit().map_err(|e| e.to_string())?;
        }
        // Cached snippets belong to the deleted documents.
        self.snippet_cache = Mutex::new(SnippetCache::new(32));
        Ok(())
    }

    fn writer(&self) -> Result<&Arc<RwLock<IndexWriter>>, String> {
        self.writer
            .as_ref()
            .ok_or_else(|| "index is read-only".to_string())
    }

    /// Number of documents visible to the reader (including deleted-but-not-
    /// yet-merged documents, which is what Tantivy reports).
    pub fn num_docs(&self) -> u64 {
        self.reader.searcher().num_docs()
    }

    pub fn add_or_update(
        &self,
        path: &Path,
        filename: &str,
        content: &str,
        modified: u64,
        size: u64,
        extension: Option<&str>,
    ) -> Result<(), String> {
        let path_str = path.to_string_lossy().to_string();
        let term = Term::from_field_text(self.path_field, &path_str);

        let writer = self.writer()?.write();
        writer.delete_term(term);

        let mut doc = doc!(
            self.path_field => path_str,
            self.filename_field => filename.to_string(),
            self.content_field => content.to_string(),
            self.modified_field => modified,
        );
        if let Some(field) = self.content_folded_field {
            doc.add_text(field, fold(content));
        }
        if let Some(field) = self.content_raw_field {
            doc.add_text(field, content);
        }
        if let Some(field) = self.ext_field
            && let Some(extension) = extension
        {
            doc.add_text(field, extension.to_ascii_lowercase());
        }
        if let Some(field) = self.size_field {
            doc.add_u64(field, size);
        }
        writer.add_document(doc).map_err(|e| e.to_string())?;
        Ok(())
    }

    pub fn remove(&self, path: &Path) -> Result<(), String> {
        let path_str = path.to_string_lossy().to_string();
        let term = Term::from_field_text(self.path_field, &path_str);
        let writer = self.writer()?.write();
        writer.delete_term(term);
        Ok(())
    }

    /// Queues deletion of many documents before the next commit.
    ///
    /// Used by the crawl to drop documents for files that disappeared from
    /// disk. Unlike [`Self::purge_stale`] this never scans the whole index.
    pub fn remove_many(&self, paths: &[PathBuf]) -> Result<(), String> {
        if paths.is_empty() {
            return Ok(());
        }
        let writer = self.writer()?.write();
        for path in paths {
            let path_str = path.to_string_lossy();
            let term = Term::from_field_text(self.path_field, &path_str);
            writer.delete_term(term);
        }
        Ok(())
    }

    /// Deletes every indexed document whose path is not present in
    /// `valid_paths`, except documents under `preserved_roots`.
    ///
    /// This is used after a full crawl to remove documents that belong to
    /// files deleted while the application was not running (or to watched
    /// directories removed from the configuration). `preserved_roots` are
    /// configured roots that were unavailable during the crawl (unplugged
    /// drive, unmounted share); their documents are kept so a transient outage
    /// cannot wipe the index. Returns the number of documents purged.
    pub fn purge_stale(
        &self,
        valid_paths: &HashSet<PathBuf>,
        preserved_roots: &[PathBuf],
    ) -> Result<usize, String> {
        // Read-only handles must fail before doing the (expensive) scan.
        self.writer()?;

        // Documents store `to_string_lossy()` paths, so compare in the same
        // representation to avoid purging valid non-UTF-8 paths.
        let valid_lossy: HashSet<String> = valid_paths
            .iter()
            .map(|path| path.to_string_lossy().into_owned())
            .collect();

        let searcher = self.reader.searcher();
        let doc_addresses = searcher
            .search(&AllQuery, &DocSetCollector)
            .map_err(|e| format!("Failed to scan content index: {}", e))?;

        let mut stale_paths: Vec<String> = Vec::new();
        for doc_address in doc_addresses {
            let Ok(doc) = searcher.doc::<TantivyDocument>(doc_address) else {
                continue;
            };
            let Some(path_str) = doc.get_first(self.path_field).and_then(|f| f.as_str()) else {
                continue;
            };
            if valid_lossy.contains(path_str) {
                continue;
            }
            let path = Path::new(path_str);
            if preserved_roots.iter().any(|root| path.starts_with(root)) {
                continue;
            }
            stale_paths.push(path_str.to_string());
        }

        if stale_paths.is_empty() {
            return Ok(0);
        }

        {
            let writer = self.writer()?.write();
            for path_str in &stale_paths {
                let term = Term::from_field_text(self.path_field, path_str);
                writer.delete_term(term);
            }
        }

        self.commit()?;
        Ok(stale_paths.len())
    }

    pub fn commit(&self) -> Result<(), String> {
        let mut writer = self.writer()?.write();
        writer.commit().map_err(|e| e.to_string())?;
        self.reader.reload().map_err(|e| e.to_string())?;
        Ok(())
    }

    pub fn search(
        &self,
        query_str: &str,
        limit: usize,
        path_prefix: Option<&str>,
    ) -> Vec<ContentMatch> {
        self.search_groups(&[(FieldKind::Any, query_str)], limit, path_prefix)
    }

    /// Field-aware BM25 search. Each group is ANDed with the others; within a
    /// group multi-word input narrows (conjunction by default).
    pub fn search_groups(
        &self,
        groups: &[(FieldKind, &str)],
        limit: usize,
        path_prefix: Option<&str>,
    ) -> Vec<ContentMatch> {
        self.search_groups_with_regex(groups, &[], limit, path_prefix)
            .matches
    }

    /// Like [`Self::search_groups`], plus optional `re:` patterns.
    ///
    /// Regex clauses are `Should` clauses and are only added when a pattern was
    /// explicitly supplied by the caller (the query parser only sets the regex
    /// flag for `re:` tokens). Plain term groups and regex clauses are combined
    /// so that at least one of them must match.
    pub fn search_groups_with_regex(
        &self,
        groups: &[(FieldKind, &str)],
        regex_patterns: &[&str],
        limit: usize,
        path_prefix: Option<&str>,
    ) -> ContentSearchOutcome {
        self.search_groups_filtered(
            groups,
            regex_patterns,
            limit,
            path_prefix,
            &ContentFilters::default(),
        )
    }

    /// Like [`Self::search_groups_with_regex`], over typed content groups.
    pub fn search_groups_with_regex_query(
        &self,
        groups: &[ContentGroup<'_>],
        regex_patterns: &[&str],
        limit: usize,
        path_prefix: Option<&str>,
    ) -> ContentSearchOutcome {
        self.search_groups_filtered_query(
            groups,
            regex_patterns,
            limit,
            path_prefix,
            &ContentFilters::default(),
        )
    }

    /// Like [`Self::search_groups_with_regex`], with positive ext/size filters
    /// pushed into the Tantivy query before top-k collection.
    pub fn search_groups_filtered(
        &self,
        groups: &[(FieldKind, &str)],
        regex_patterns: &[&str],
        limit: usize,
        path_prefix: Option<&str>,
        filters: &ContentFilters,
    ) -> ContentSearchOutcome {
        let groups: Vec<ContentGroup<'_>> = groups
            .iter()
            .map(|&(kind, text)| ContentGroup::plain(kind, text))
            .collect();
        self.search_groups_filtered_query(&groups, regex_patterns, limit, path_prefix, filters)
    }

    /// Content search over groups that may require strict phrase adjacency.
    pub fn search_groups_filtered_query(
        &self,
        groups: &[ContentGroup<'_>],
        regex_patterns: &[&str],
        limit: usize,
        path_prefix: Option<&str>,
        filters: &ContentFilters,
    ) -> ContentSearchOutcome {
        let mut hints = Vec::new();

        let mut regex_clauses: Vec<(Occur, Box<dyn Query>)> = Vec::new();
        for &pattern in regex_patterns {
            if pattern.is_empty() {
                continue;
            }
            if pattern.chars().count() > MAX_REGEX_PATTERN_LEN {
                hints.push(format!(
                    "Regex pattern too long (max {} characters); ignored",
                    MAX_REGEX_PATTERN_LEN
                ));
                continue;
            }

            let mut field_queries: Vec<RegexQuery> = Vec::new();
            let mut failed = false;
            for field in [self.content_field, self.filename_field] {
                match RegexQuery::from_pattern(pattern, field) {
                    Ok(query) => field_queries.push(query),
                    Err(err) => {
                        hints.push(format!("Invalid regex '{}': {}", pattern, err));
                        failed = true;
                        break;
                    }
                }
            }
            if !failed {
                for query in field_queries {
                    regex_clauses.push((Occur::Should, Box::new(query)));
                }
            }
        }

        let plain_query = self.parse_content_groups(groups);
        let regex_query: Option<Box<dyn Query>> = if regex_clauses.is_empty() {
            None
        } else {
            Some(Box::new(BooleanQuery::new(regex_clauses)))
        };

        let query: Option<Box<dyn Query>> = match (plain_query, regex_query) {
            (None, None) => None,
            (Some(plain), None) => Some(plain),
            (None, Some(regex)) => Some(regex),
            (Some(plain), Some(regex)) => Some(Box::new(BooleanQuery::new(vec![
                (Occur::Should, plain),
                (Occur::Should, regex),
            ]))),
        };

        let matches = match query {
            Some(q) => self.run_query(q.as_ref(), limit, path_prefix, filters),
            None => Vec::new(),
        };

        ContentSearchOutcome { matches, hints }
    }

    /// Parses field-scoped content groups into one conjunction query.
    fn parse_content_groups(&self, groups: &[ContentGroup<'_>]) -> Option<Box<dyn Query>> {
        let mut plain_clauses: Vec<(Occur, Box<dyn Query>)> = Vec::new();
        for group in groups {
            match &group.query {
                ContentGroupKind::Empty => {
                    plain_clauses.push((Occur::Must, Box::new(EmptyQuery)));
                }
                ContentGroupKind::Phrase(text) => {
                    if let Some(clause) = self.parse_single_clause(group.kind, text, true) {
                        plain_clauses.push((Occur::Must, clause));
                    }
                }
                ContentGroupKind::Proximity {
                    operands,
                    distances,
                } => {
                    if let Some(clause) =
                        self.build_proximity_query(group.kind, operands, distances)
                    {
                        plain_clauses.push((Occur::Must, clause));
                    }
                }
                ContentGroupKind::Plain(text) => {
                    if contains_near(text) {
                        for segment in parse_near_segments(text) {
                            let clause = match segment {
                                NearSegment::Plain(seg) => {
                                    self.parse_single_clause(group.kind, &seg, false)
                                }
                                NearSegment::Phrase(seg) => {
                                    self.parse_single_clause(group.kind, &seg, true)
                                }
                                NearSegment::Proximity {
                                    operands,
                                    distances,
                                } => {
                                    let refs: Vec<&str> =
                                        operands.iter().map(String::as_str).collect();
                                    self.build_proximity_query(group.kind, &refs, &distances)
                                }
                            };
                            if let Some(q) = clause {
                                plain_clauses.push((Occur::Must, q));
                            }
                        }
                    } else if let Some(clause) = self.parse_single_clause(group.kind, text, false) {
                        plain_clauses.push((Occur::Must, clause));
                    }
                }
            }
        }
        if plain_clauses.is_empty() {
            None
        } else {
            Some(Box::new(BooleanQuery::new(plain_clauses)))
        }
    }

    fn fields_for_kind(&self, kind: FieldKind) -> Vec<Field> {
        match kind {
            FieldKind::Any => vec![self.filename_field, self.content_field],
            FieldKind::Name => vec![self.filename_field],
            FieldKind::Content => vec![self.content_field],
        }
    }

    fn parse_single_clause(
        &self,
        kind: FieldKind,
        text: &str,
        phrase: bool,
    ) -> Option<Box<dyn Query>> {
        let sanitized = if phrase {
            // Quoting the already-sanitized text makes QueryParser emit a
            // PhraseQuery (or a single-term query) for each target field,
            // so every token must appear adjacently and in order.
            let cleaned = sanitize_query_text(text);
            let cleaned = cleaned.trim();
            if cleaned.is_empty() {
                return None;
            }
            format!("\"{cleaned}\"")
        } else {
            sanitize_query_text(text)
        };
        if sanitized.trim().is_empty() {
            return None;
        }
        let mut parser = QueryParser::for_index(&self.index, self.fields_for_kind(kind));
        parser.set_conjunction_by_default();
        // `sanitize_query_text` removes every parser metacharacter, so this
        // should always succeed; skip the group if it somehow does not.
        parser.parse_query(&sanitized).ok()
    }

    fn build_proximity_query(
        &self,
        kind: FieldKind,
        operands: &[&str],
        distances: &[u32],
    ) -> Option<Box<dyn Query>> {
        let mut field_clauses: Vec<(Occur, Box<dyn Query>)> = Vec::new();
        for field in self.fields_for_kind(kind) {
            if let Some(q) = self.build_field_proximity_query(field, operands, distances) {
                field_clauses.push((Occur::Should, q));
            }
        }
        match field_clauses.len() {
            0 => None,
            1 => Some(field_clauses.pop().expect("one clause").1),
            _ => Some(Box::new(BooleanQuery::new(field_clauses))),
        }
    }

    fn build_field_proximity_query(
        &self,
        field: Field,
        operands: &[&str],
        distances: &[u32],
    ) -> Option<Box<dyn Query>> {
        let mut analyzer = self.index.tokenizer_for_field(field).ok()?;
        let mut non_empty_operands: Vec<Vec<(String, u32)>> = Vec::new();
        let mut effective_distances: Vec<u32> = Vec::new();
        let mut pending_distance: Option<u32> = None;

        for (idx, operand) in operands.iter().enumerate() {
            let mut tokens: Vec<(String, u32)> = Vec::new();
            let mut first_pos: Option<usize> = None;
            let mut stream = analyzer.token_stream(operand);
            while stream.advance() {
                let token = stream.token();
                let origin = *first_pos.get_or_insert(token.position);
                let rel_pos = (token.position - origin) as u32;
                tokens.push((token.text.clone(), rel_pos));
            }
            if !tokens.is_empty() {
                if !non_empty_operands.is_empty() {
                    let d = pending_distance.take().unwrap_or(0).min(NEAR_MAX_DISTANCE);
                    effective_distances.push(d);
                }
                non_empty_operands.push(tokens);
                pending_distance = None;
            }
            if idx < distances.len() {
                let d = distances[idx].min(NEAR_MAX_DISTANCE);
                pending_distance = Some(match pending_distance {
                    Some(prev) => prev.saturating_add(d).min(NEAR_MAX_DISTANCE),
                    None => d,
                });
            }
        }

        match non_empty_operands.len() {
            0 => None,
            1 => {
                let tokens = non_empty_operands.pop().expect("one operand");
                if tokens.len() == 1 {
                    Some(Box::new(TermQuery::new(
                        Term::from_field_text(field, &tokens[0].0),
                        IndexRecordOption::WithFreqs,
                    )))
                } else {
                    let terms_with_offset = tokens
                        .into_iter()
                        .map(|(t, rel_pos)| (rel_pos as usize, Term::from_field_text(field, &t)))
                        .collect();
                    Some(Box::new(PhraseQuery::new_with_offset(terms_with_offset)))
                }
            }
            _ => Some(Box::new(ProximityQuery::new(
                field,
                &non_empty_operands,
                effective_distances,
            ))),
        }
    }

    /// Folded trigram search for look-alikes and spelling variants.
    ///
    /// Candidates are retrieved from the 3-gram field, then verified against
    /// the stored raw text with a length-dependent edit budget. This rejects
    /// mass false positives from broad trigrams.
    pub fn search_folded(
        &self,
        query: &str,
        limit: usize,
        path_prefix: Option<&str>,
    ) -> Vec<ContentMatch> {
        self.search_folded_filtered(query, limit, path_prefix, &ContentFilters::default())
    }

    /// Folded search with positive ext/size filters pushed down.
    pub fn search_folded_filtered(
        &self,
        query: &str,
        limit: usize,
        path_prefix: Option<&str>,
        filters: &ContentFilters,
    ) -> Vec<ContentMatch> {
        self.search_folded_filtered_excluding(query, &[], &[], limit, path_prefix, filters)
    }

    /// Folded search that skips documents already matched exactly by
    /// `exclude_groups` and enforces exact `required_groups` (for example
    /// `name:` constraints in a mixed field query).
    ///
    /// Ranked results mix a small number of folded hits into a full exact
    /// result set, so returning exact documents again would waste the bounded
    /// slot and hide the spelling variant that prompted the search (#281).
    /// Exact membership is checked with the parsed query's own semantics
    /// (including phrase literals such as `main.rs`) via each candidate's
    /// explanation, avoiding a `PhraseScorer` inside a `MustNot` clause.
    pub fn search_folded_filtered_excluding(
        &self,
        query: &str,
        exclude_groups: &[ContentGroup<'_>],
        required_groups: &[ContentGroup<'_>],
        limit: usize,
        path_prefix: Option<&str>,
        filters: &ContentFilters,
    ) -> Vec<ContentMatch> {
        let (Some(folded_field), Some(raw_field)) =
            (self.content_folded_field, self.content_raw_field)
        else {
            return Vec::new();
        };
        if limit == 0 {
            return Vec::new();
        }

        let folded = fold(query);
        let mut term_groups: Vec<(Occur, Box<dyn Query>)> = Vec::new();
        for term in folded.split(|ch: char| !ch.is_alphanumeric()) {
            let chars: Vec<char> = term.chars().collect();
            if chars.len() < 3 {
                continue;
            }
            let mut grams: Vec<(Occur, Box<dyn Query>)> = Vec::new();
            let mut seen = HashSet::new();
            for window in chars.windows(3) {
                let gram: String = window.iter().collect();
                if !seen.insert(gram.clone()) {
                    continue;
                }
                grams.push((
                    Occur::Should,
                    Box::new(TermQuery::new(
                        Term::from_field_text(folded_field, &gram),
                        IndexRecordOption::WithFreqs,
                    )),
                ));
            }
            if !grams.is_empty() {
                term_groups.push((Occur::Must, Box::new(BooleanQuery::new(grams))));
            }
        }
        if term_groups.is_empty() {
            return Vec::new();
        }

        let folded_query: Box<dyn Query> = Box::new(BooleanQuery::new(term_groups));
        let mut clauses: Vec<(Occur, Box<dyn Query>)> = vec![(Occur::Must, folded_query)];
        if let Some(required) = self.parse_content_groups(required_groups) {
            clauses.push((Occur::Must, required));
        }
        if let Some(exact) = self.parse_content_groups(exclude_groups) {
            clauses.push((
                Occur::MustNot,
                Box::new(SafeExclusionQuery { inner: exact }),
            ));
        }
        let boolean_query: Box<dyn Query> = Box::new(BooleanQuery::new(clauses));
        let effective_query = self.effective_query(boolean_query, path_prefix, filters);

        let searcher = self.reader.searcher();
        let collector = TopDocs::with_limit(limit.saturating_mul(2).max(1)).order_by_score();
        let Ok(top_docs) = searcher.search(effective_query.as_ref(), &collector) else {
            return Vec::new();
        };

        let mut results = Vec::new();
        for (score, address) in top_docs {
            let Ok(document) = searcher.doc::<TantivyDocument>(address) else {
                continue;
            };
            let path_str = document
                .get_first(self.path_field)
                .and_then(|field| field.as_str())
                .unwrap_or("")
                .to_string();
            if path_str.is_empty() {
                continue;
            }
            if let Some(prefix) = path_prefix
                && !path_str.starts_with(prefix)
            {
                continue;
            }
            let raw = document
                .get_first(raw_field)
                .and_then(|field| field.as_str())
                .unwrap_or("");
            if !verify_folded(raw, query) {
                continue;
            }
            let filename = document
                .get_first(self.filename_field)
                .and_then(|field| field.as_str())
                .unwrap_or("")
                .to_string();
            let modified = document
                .get_first(self.modified_field)
                .and_then(|field| field.as_u64())
                .unwrap_or(0);
            results.push(ContentMatch {
                path: PathBuf::from(path_str),
                filename,
                snippet: None,
                score,
                modified,
            });
            if results.len() >= limit {
                break;
            }
        }
        results
    }

    /// Combines a base query with the pushed-down scope and ext/size filters.
    fn effective_query(
        &self,
        base: Box<dyn Query>,
        path_prefix: Option<&str>,
        filters: &ContentFilters,
    ) -> Box<dyn Query> {
        let mut clauses: Vec<(Occur, Box<dyn Query>)> = vec![(Occur::Must, base)];
        if let Some(prefix) = path_prefix.filter(|prefix| !prefix.is_empty()) {
            let pattern = format!("(?s)^{}.*", regex::escape(prefix));
            if let Ok(path_query) = RegexQuery::from_pattern(&pattern, self.path_field) {
                clauses.push((Occur::Must, Box::new(path_query)));
            }
        }
        clauses.extend(self.pushdown_clauses(filters));
        if clauses.len() == 1 {
            clauses.pop().expect("one clause").1
        } else {
            Box::new(BooleanQuery::new(clauses))
        }
    }

    /// Builds `Must` clauses for the filters that have a stored field.
    fn pushdown_clauses(&self, filters: &ContentFilters) -> Vec<(Occur, Box<dyn Query>)> {
        let mut clauses = Vec::new();
        if let (Some(field), Some(ext)) = (self.ext_field, filters.ext.as_deref()) {
            let ext = ext.trim().trim_start_matches('.').to_ascii_lowercase();
            if !ext.is_empty() {
                clauses.push((
                    Occur::Must,
                    Box::new(TermQuery::new(
                        Term::from_field_text(field, &ext),
                        IndexRecordOption::Basic,
                    )) as Box<dyn Query>,
                ));
            }
        }
        if let (Some(field), Some(range)) = (self.size_field, filters.size) {
            let (lower, upper) = size_range_terms(field, range);
            clauses.push((
                Occur::Must,
                Box::new(RangeQuery::new(lower, upper)) as Box<dyn Query>,
            ));
        }
        for part in &filters.path_contains {
            let mut escaped = regex::escape(part);
            if cfg!(windows) {
                escaped = escaped.replace('/', r"[/\\]");
            }
            if let Ok(query) =
                RegexQuery::from_pattern(&format!("(?is).*{escaped}.*"), self.path_field)
            {
                clauses.push((Occur::Must, Box::new(query) as Box<dyn Query>));
            }
        }
        clauses
    }

    fn run_query(
        &self,
        query: &dyn Query,
        limit: usize,
        path_prefix: Option<&str>,
        filters: &ContentFilters,
    ) -> Vec<ContentMatch> {
        if limit == 0 {
            return Vec::new();
        }

        let searcher = self.reader.searcher();
        let collector = TopDocs::with_limit(limit).order_by_score();

        // Push the scope and ext/size filters down into the Tantivy query:
        // only documents that can survive are scored at all.
        let effective_query = self.effective_query(query.box_clone(), path_prefix, filters);

        let top_docs = match searcher.search(effective_query.as_ref(), &collector) {
            Ok(docs) => docs,
            Err(_) => return Vec::new(),
        };

        let mut results = Vec::new();

        for (score, doc_address) in top_docs {
            if let Ok(retrieved_doc) = searcher.doc::<TantivyDocument>(doc_address) {
                let path_str = retrieved_doc
                    .get_first(self.path_field)
                    .and_then(|f| f.as_str())
                    .unwrap_or("")
                    .to_string();

                // Apply path prefix filter (pushed from scope)
                if let Some(prefix) = path_prefix
                    && !path_str.starts_with(prefix)
                {
                    continue;
                }

                let filename = retrieved_doc
                    .get_first(self.filename_field)
                    .and_then(|f| f.as_str())
                    .unwrap_or("")
                    .to_string();

                let modified = retrieved_doc
                    .get_first(self.modified_field)
                    .and_then(|f| f.as_u64())
                    .unwrap_or(0);

                if !path_str.is_empty() {
                    let path = PathBuf::from(&path_str);
                    results.push(ContentMatch {
                        path,
                        filename,
                        snippet: None,
                        score,
                        modified,
                    });
                }
            }
        }

        results
    }

    /// Returns the stored original text for one path, when the schema has it.
    /// Used by the idle screenshot-burst backfill; never runs extraction.
    pub fn get_stored_text(&self, path: &Path) -> Option<String> {
        let field = self.content_raw_field?;
        let searcher = self.reader.searcher();
        let term = Term::from_field_text(self.path_field, &path.to_string_lossy());
        let query = TermQuery::new(term, IndexRecordOption::Basic);
        let top_docs = searcher
            .search(&query, &TopDocs::with_limit(1).order_by_score())
            .ok()?;
        let (_, address) = top_docs.first()?;
        let document = searcher.doc::<TantivyDocument>(*address).ok()?;
        document
            .get_first(field)
            .and_then(|value| value.as_str())
            .map(str::to_string)
    }

    pub fn get_snippet(&self, path: &Path, query: &str) -> Option<String> {
        let mut cache = self.snippet_cache.lock();
        let (content, content_lower) = cache.get_or_read(path)?;
        Self::extract_snippet_from_text_cached(content, content_lower, query)
    }

    /// Cheap, extraction-free snippet for query-time callers.
    ///
    /// Plain text/code/config files are read directly (at most 64 KB). Every
    /// other format (PDF, Office, RTF, images, ...) is served only from the
    /// extraction cache, so this never runs lopdf, unzip or tesseract on the
    /// query path. A cold cache yields `None`; the UI fetches snippets
    /// asynchronously via the `get_snippets` command instead.
    pub fn get_snippet_fast(&self, path: &Path, query: &str) -> Option<String> {
        snippet_for_path(path, query)
    }

    pub fn extract_snippet_from_text_cached(
        content: &str,
        content_lower: &str,
        query: &str,
    ) -> Option<String> {
        let query_lower = query.to_lowercase();
        let terms: Vec<&str> = query_lower.split_whitespace().collect();
        if terms.is_empty() {
            return None;
        }

        let mut first_match_idx = None;

        for term in &terms {
            if let Some(pos) = content_lower.find(term) {
                first_match_idx = match first_match_idx {
                    Some(cur) => Some(std::cmp::min(cur, pos)),
                    None => Some(pos),
                };
            }
        }

        let match_idx = first_match_idx?;
        let start = match_idx.saturating_sub(40);
        let end = std::cmp::min(content.len(), match_idx + 80);

        let mut safe_start = start;
        while !content.is_char_boundary(safe_start) && safe_start > 0 {
            safe_start -= 1;
        }

        let mut safe_end = end;
        while !content.is_char_boundary(safe_end) && safe_end < content.len() {
            safe_end += 1;
        }

        let slice = &content[safe_start..safe_end];
        let cleaned = slice.replace(['\n', '\r'], " ").trim().to_string();

        let prefix = if safe_start > 0 { "..." } else { "" };
        let suffix = if safe_end < content.len() { "..." } else { "" };

        Some(format!("{}{}{}", prefix, cleaned, suffix))
    }

    pub fn extract_snippet_from_text(content: &str, query: &str) -> Option<String> {
        Self::extract_snippet_from_text_cached(content, &content.to_lowercase(), query)
    }
}

/// Bytes read when producing a snippet straight from a text file.
const SNIPPET_READ_LIMIT: u64 = 64 * 1024;

/// True when the extension is plain text, code or configuration.
///
/// Deliberately excludes PDF, Office/OpenDocument, eBook, RTF and image
/// formats: those need an extractor (or OCR) and must never be read as a text
/// file on the query path.
pub fn is_plain_text_extension(ext_opt: Option<&str>) -> bool {
    let ext = match ext_opt {
        Some(ext) => ext.to_ascii_lowercase(),
        None => return false,
    };

    static PLAIN_TEXT_EXTENSIONS: &[&str] = &[
        // Plain text / markup
        "txt",
        "md",
        "markdown",
        "rst",
        "tex",
        "log",
        "diff",
        "patch",
        // Code
        "rs",
        "ts",
        "tsx",
        "js",
        "jsx",
        "mjs",
        "cjs",
        "py",
        "go",
        "c",
        "cpp",
        "cc",
        "cxx",
        "h",
        "hpp",
        "java",
        "kt",
        "kts",
        "rb",
        "php",
        "swift",
        "r",
        "lua",
        "vim",
        "sh",
        "bash",
        "zsh",
        "fish",
        "sql",
        // Web
        "html",
        "htm",
        "css",
        "scss",
        "sass",
        "vue",
        "svelte",
        "astro",
        "graphql",
        "proto",
        // Config
        "json",
        "toml",
        "yaml",
        "yml",
        "xml",
        "ini",
        "cfg",
        "conf",
        "env",
        "dockerfile",
    ];

    PLAIN_TEXT_EXTENSIONS.contains(&ext.as_str())
}

/// Longest row snippet returned. Longer rows are cut and end with "...".
const ROW_SNIPPET_BYTES: usize = 200;

/// True for CSV and TSV files, which get row-aligned snippets.
pub fn is_delimited_extension(ext_opt: Option<&str>) -> bool {
    matches!(
        ext_opt.map(str::to_ascii_lowercase).as_deref(),
        Some("csv" | "tsv")
    )
}

/// Snippet for a delimited file: the first row that contains a query term.
/// Each row is one line, so the snippet never splits a row.
fn delimited_row_snippet<'a>(
    mut rows: impl Iterator<Item = &'a str>,
    query: &str,
) -> Option<String> {
    let query_lower = query.to_lowercase();
    let terms: Vec<&str> = query_lower.split_whitespace().collect();
    if terms.is_empty() {
        return None;
    }
    let row = rows.find(|row| {
        let lower = row.to_lowercase();
        terms.iter().any(|term| lower.contains(*term))
    })?;
    if row.len() <= ROW_SNIPPET_BYTES {
        return Some(row.to_string());
    }
    let clipped = crate::indexer::extract::delimited::clip_to_char_boundary(row, ROW_SNIPPET_BYTES);
    Some(format!("{clipped}..."))
}

/// Builds a snippet without extracting anything.
///
/// Plain text is read directly; everything else only reads the extraction
/// cache. See [`ContentIndex::get_snippet_fast`].
pub fn snippet_for_path(path: &Path, query: &str) -> Option<String> {
    if crate::indexer::extract::markdown::is_markdown(path) {
        let text = crate::indexer::extract::text::extract_text(path, SNIPPET_READ_LIMIT as usize)?;
        return ContentIndex::extract_snippet_from_text(&text, query);
    }
    if is_delimited_extension(path.extension().and_then(|ext| ext.to_str())) {
        let file = fs::File::open(path).ok()?;
        let truncated = file.metadata().ok()?.len() > SNIPPET_READ_LIMIT;
        let mut buffer = Vec::with_capacity(SNIPPET_READ_LIMIT as usize);
        file.take(SNIPPET_READ_LIMIT)
            .read_to_end(&mut buffer)
            .ok()?;
        let hint = crate::indexer::extract::delimited::hint_for_path(path);
        let rows = crate::indexer::extract::delimited::row_blocks(&buffer, truncated, hint);
        return delimited_row_snippet(rows.iter().map(String::as_str), query);
    }

    if is_plain_text_extension(path.extension().and_then(|ext| ext.to_str())) {
        let file = fs::File::open(path).ok()?;
        let mut buffer = Vec::with_capacity(SNIPPET_READ_LIMIT as usize);
        file.take(SNIPPET_READ_LIMIT)
            .read_to_end(&mut buffer)
            .ok()?;
        let text = String::from_utf8_lossy(&buffer);
        return ContentIndex::extract_snippet_from_text(&text, query);
    }

    let document = crate::indexer::extract::cached_document(path)?;
    if document.text.is_empty() {
        return None;
    }
    ContentIndex::extract_snippet_from_text(&document.text, query)
}

pub fn is_indexable_extension(ext_opt: Option<&str>) -> bool {
    let ext = match ext_opt {
        Some(e) => e.to_lowercase(),
        None => return false,
    };

    static TEXT_EXTENSIONS: &[&str] = &[
        // Plain text and code
        "txt",
        "md",
        "markdown",
        "rs",
        "ts",
        "tsx",
        "js",
        "jsx",
        "py",
        "go",
        "json",
        "toml",
        "yaml",
        "yml",
        "xml",
        "html",
        "htm",
        "css",
        "scss",
        "c",
        "cpp",
        "cc",
        "cxx",
        "h",
        "hpp",
        "java",
        "kt",
        "sh",
        "bash",
        "zsh",
        "fish",
        "env",
        "cfg",
        "ini",
        "conf",
        "log",
        "csv",
        "tsv",
        "parquet",
        "sql",
        "rb",
        "php",
        "swift",
        "r",
        "lua",
        "vim",
        "vue",
        "svelte",
        "astro",
        "dockerfile",
        "diff",
        "patch",
        "tex",
        "graphql",
        "proto",
        // Documents & Office (PR 5)
        "pdf",
        "doc",
        "docx",
        "ppt",
        "pptx",
        "xls",
        "xlsx",
        "epub",
        "odt",
        "ods",
        "odp",
        "rtf",
        "eml",
        "msg",
        "pages",
        "key",
        "numbers",
        "png",
        "jpg",
        "jpeg",
        "gif",
        "bmp",
        "webp",
        "tiff",
        "tif",
    ];
    TEXT_EXTENSIONS.contains(&ext.as_str())
}

pub fn is_indexable_file_name(name: &str) -> bool {
    let lower = name.to_lowercase();
    matches!(
        lower.as_str(),
        "dockerfile"
            | "makefile"
            | "justfile"
            | "cargo.toml"
            | "package.json"
            | ".gitignore"
            | ".env"
            | ".editorconfig"
    )
}

pub fn read_text_content(path: &Path, max_bytes: u64) -> Option<String> {
    crate::indexer::extract::extract_document(path, max_bytes).map(|doc| doc.text)
}

/// [`read_text_content`] plus whether the read was incomplete and should be
/// retried (timeout, busy, or OCR that could not run yet).
pub fn read_text_content_checked(path: &Path, max_bytes: u64) -> (Option<String>, bool) {
    let (document, retry) = crate::indexer::extract::extract_document_checked(path, max_bytes);
    (document.map(|doc| doc.text), retry)
}

/// Defuses QueryParser metacharacters in user-supplied text.
///
/// Replacing them with spaces preserves the surrounding words while ensuring
/// raw `:`, quotes, `-`, boolean operators, etc. can never abort parsing.
pub fn sanitize_query_text(text: &str) -> String {
    text.replace(
        [
            ':', '^', '[', ']', '{', '}', '~', '*', '?', '\\', '(', ')', '"', '-', '+', '!', '&',
            '|', '/',
        ],
        " ",
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    struct TempIndex {
        index: Option<ContentIndex>,
        dir: PathBuf,
    }

    impl Drop for TempIndex {
        fn drop(&mut self) {
            self.index.take();
            let _ = fs::remove_dir_all(&self.dir);
        }
    }

    fn temp_index(tag: &str) -> TempIndex {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "kensaku-content-test-{}-{}-{}",
            tag,
            std::process::id(),
            nanos
        ));
        let index = ContentIndex::new(&dir).expect("create content index");
        TempIndex {
            index: Some(index),
            dir,
        }
    }

    #[test]
    fn contains_near_detects_proximity_operator() {
        assert!(contains_near("mouse NEAR[5] button"));
        assert!(contains_near("a near[1] b"));
        assert!(!contains_near("mouse button"));
        assert!(!contains_near("neighborhood"));
        assert!(!contains_near("near"));
        assert!(!contains_near("near[]"));
        assert!(!contains_near("near[abc]"));
    }

    #[test]
    fn parse_near_segments_builds_chains_and_drops_orphans() {
        assert_eq!(
            parse_near_segments("mouse near[5] button"),
            vec![NearSegment::Proximity {
                operands: vec!["mouse".to_string(), "button".to_string()],
                distances: vec![5],
            }]
        );
        // Chains preserve per-hop distances instead of collapsing into one slop.
        assert_eq!(
            parse_near_segments("mouse near[3] button near[2] click"),
            vec![NearSegment::Proximity {
                operands: vec![
                    "mouse".to_string(),
                    "button".to_string(),
                    "click".to_string()
                ],
                distances: vec![3, 2],
            }]
        );
        // Consecutive operators: only the last distance binds.
        assert_eq!(
            parse_near_segments("mouse near[5] near[2] button"),
            vec![NearSegment::Proximity {
                operands: vec!["mouse".to_string(), "button".to_string()],
                distances: vec![2],
            }]
        );
        // Dangling/leading operators are dropped, never emitted as terms.
        assert_eq!(
            parse_near_segments("mouse near[5]"),
            vec![NearSegment::Plain("mouse".to_string())]
        );
        assert_eq!(
            parse_near_segments("near[5] mouse"),
            vec![NearSegment::Plain("mouse".to_string())]
        );
        // Per-hop distance is clamped to the documented maximum.
        assert_eq!(
            parse_near_segments("a near[500] b"),
            vec![NearSegment::Proximity {
                operands: vec!["a".to_string(), "b".to_string()],
                distances: vec![NEAR_MAX_DISTANCE],
            }]
        );
    }

    #[test]
    fn parse_near_segments_keeps_quoted_units_bound() {
        assert_eq!(
            parse_near_segments("\"alpha beta\" near[3] gamma"),
            vec![NearSegment::Proximity {
                operands: vec!["alpha beta".to_string(), "gamma".to_string()],
                distances: vec![3],
            }]
        );
        assert_eq!(
            parse_near_segments("\"301-785-402-0\" near[2] gamma"),
            vec![NearSegment::Proximity {
                operands: vec!["301-785-402-0".to_string(), "gamma".to_string()],
                distances: vec![2],
            }]
        );
        assert_eq!(
            parse_near_segments("\"near[3]\" near[2] gamma"),
            vec![NearSegment::Proximity {
                operands: vec!["near[3]".to_string(), "gamma".to_string()],
                distances: vec![2],
            }]
        );
        assert_eq!(
            parse_near_segments("\"alpha beta\" near[3]"),
            vec![NearSegment::Phrase("alpha beta".to_string())]
        );
    }

    #[test]
    fn near_operator_limits_results_to_word_distance() {
        let temp = temp_index("near");
        let index = temp.index.as_ref().unwrap();
        add(
            index,
            "/tmp/kensaku/n/doc.txt",
            "doc.txt",
            "quick brown fox jumps over the lazy dog",
        );
        index.commit().unwrap();

        // "quick" -> "lazy" spans 6 words, i.e. slop 5 for a two-term phrase.
        let hits = index.search("quick near[5] lazy", 10, None);
        assert!(
            hits.iter().any(|m| m.path.ends_with("doc.txt")),
            "near[5] must match a 6-word gap"
        );
        assert!(
            index.search("quick near[1] lazy", 10, None).is_empty(),
            "near[1] must reject a 6-word gap"
        );
        assert!(
            index.search("quick near[4] lazy", 10, None).is_empty(),
            "near[4] must reject a 5-intervening-word gap"
        );
    }

    #[test]
    fn near_operator_with_quoted_phrase_enforces_exact_phrase_at_proximity_site() {
        let temp = temp_index("near-quoted-exact");
        let index = temp.index.as_ref().unwrap();
        add(
            index,
            "/tmp/kensaku/nq/good.txt",
            "good.txt",
            "alpha beta one two three gamma",
        );
        add(
            index,
            "/tmp/kensaku/nq/false_pos.txt",
            "false_pos.txt",
            "alpha beta foo bar baz qux quux alpha x beta gamma",
        );
        add(
            index,
            "/tmp/kensaku/nq/cjk_ok.txt",
            "cjk_ok.txt",
            "東京 one two rust",
        );
        add(
            index,
            "/tmp/kensaku/nq/cjk_far.txt",
            "cjk_far.txt",
            "東京 one two three rust",
        );
        index.commit().unwrap();

        let hits: Vec<String> = index
            .search("\"alpha beta\" near[3] gamma", 10, None)
            .into_iter()
            .map(|m| m.filename)
            .collect();
        assert_eq!(hits, vec!["good.txt"]);

        let cjk_hits: Vec<String> = index
            .search("\"東京\" near[2] rust", 10, None)
            .into_iter()
            .map(|m| m.filename)
            .collect();
        assert_eq!(cjk_hits, vec!["cjk_ok.txt"]);

        // Quoted literal "near[3]" next to a real near[2] operator
        add(
            index,
            "/tmp/kensaku/nq/literal_near_ok.txt",
            "literal_near_ok.txt",
            "near 3 x gamma",
        );
        add(
            index,
            "/tmp/kensaku/nq/literal_near_bad.txt",
            "literal_near_bad.txt",
            "near 3 foo bar baz qux near x 3 gamma",
        );
        index.commit().unwrap();

        let literal_hits: Vec<String> = index
            .search("\"near[3]\" near[2] gamma", 10, None)
            .into_iter()
            .map(|m| m.filename)
            .collect();
        assert_eq!(literal_hits, vec!["literal_near_ok.txt"]);
    }

    #[test]
    fn proximity_query_seek_and_explain_across_multiple_docs() {
        let temp = temp_index("near-seek-explain");
        let index = temp.index.as_ref().unwrap();
        // Interleave non-matching, partial-matching, and matching docs so
        // Tantivy exercises `seek()` across doc IDs with a filter pushdown.
        let docs = [
            (
                "d0.txt",
                "alpha beta foo bar baz qux alpha x beta gamma",
                "txt",
            ),
            ("d1.txt", "alpha beta one gamma", "md"),
            ("d2.txt", "unrelated content only", "txt"),
            ("d3.txt", "alpha beta one two gamma", "txt"),
            ("d4.txt", "gamma alpha beta", "txt"),
        ];
        for (name, body, ext) in docs {
            let path = format!("/tmp/kensaku/nse/{name}");
            index
                .add_or_update(
                    Path::new(&path),
                    name,
                    body,
                    0,
                    body.len() as u64,
                    Some(ext),
                )
                .unwrap();
        }
        index.commit().unwrap();

        let filters = ContentFilters {
            ext: Some("txt".to_string()),
            ..Default::default()
        };
        let groups = [ContentGroup::proximity(
            FieldKind::Content,
            vec!["alpha beta", "gamma"],
            vec![2],
        )];
        let outcome = index.search_groups_filtered_query(&groups, &[], 10, None, &filters);
        let mut names: Vec<String> = outcome.matches.into_iter().map(|m| m.filename).collect();
        names.sort();
        assert_eq!(names, vec!["d3.txt", "d4.txt"]);

        // Verify `explain()` succeeds for a matching doc and errors for a miss.
        let searcher = index.reader.searcher();
        let query = index
            .parse_content_groups(&groups)
            .expect("proximity query");
        let mut explained_hits = 0usize;
        let mut explained_misses = 0usize;
        for (segment_ord, seg_reader) in searcher.segment_readers().iter().enumerate() {
            for doc_id in 0..seg_reader.max_doc() {
                let addr = tantivy::DocAddress::new(segment_ord as u32, doc_id);
                if query.explain(&searcher, addr).is_ok() {
                    explained_hits += 1;
                } else {
                    explained_misses += 1;
                }
            }
        }
        assert_eq!(explained_hits, 3); // d1, d3, d4 (without ext filter)
        assert_eq!(explained_misses, 2); // d0, d2
    }

    #[test]
    fn proximity_preserves_token_offsets_across_dropped_long_tokens() {
        let temp = temp_index("near-long-token-offset");
        let index = temp.index.as_ref().unwrap();
        let long_tok = "a".repeat(45);
        add(
            index,
            "/tmp/kensaku/nlt/with_long.txt",
            "with_long.txt",
            &format!("alpha {long_tok} beta one two gamma"),
        );
        add(
            index,
            "/tmp/kensaku/nlt/without_long.txt",
            "without_long.txt",
            "alpha beta one two gamma",
        );
        index.commit().unwrap();

        let phrase = format!("alpha {long_tok} beta");
        let query = format!("\"{phrase}\" near[2] gamma");
        let hits: Vec<String> = index
            .search(&query, 10, None)
            .into_iter()
            .map(|m| m.filename)
            .collect();
        assert_eq!(hits, vec!["with_long.txt"]);

        // Single-operand fallback (when the other operand has no tokens) must
        // preserve the same relative offsets via PhraseQuery::new_with_offset.
        let fallback_groups = [ContentGroup::proximity(
            FieldKind::Content,
            vec![phrase.as_str(), "---"],
            vec![2],
        )];
        let fallback_hits: Vec<String> = index
            .search_groups_with_regex_query(&fallback_groups, &[], 10, None)
            .matches
            .into_iter()
            .map(|m| m.filename)
            .collect();
        assert_eq!(fallback_hits, vec!["with_long.txt"]);
    }

    #[test]
    fn proximity_match_count_and_bm25_score_are_symmetric_under_operand_reversal() {
        let temp = temp_index("near-symmetric");
        let index = temp.index.as_ref().unwrap();
        // Equal-length docs (3 tokens each) so BM25 fieldnorm is identical.
        add(
            index,
            "/tmp/kensaku/nsym/aba.txt",
            "aba.txt",
            "alpha beta alpha",
        );
        add(
            index,
            "/tmp/kensaku/nsym/bab.txt",
            "bab.txt",
            "beta alpha beta",
        );
        add(
            index,
            "/tmp/kensaku/nsym/single.txt",
            "single.txt",
            "alpha beta filler",
        );
        // 3-operand asymmetric chain doc:
        // a at [0, 2], b at [1], c at [3, 5] -> with a near[0] b near[2] c:
        // a@0->b@1 (gap 0), a@2->b@1 (gap 0); b@1->c@3 (gap 1 <= 2), b@1->c@5 (gap 3 > 2).
        // Total valid chains = 2 (0->1->3 and 2->1->3).
        // Also test a near[1] b near[1] c vs c near[1] b near[1] a on a doc with
        // different multiplicities at each end:
        // "a a b c" -> a:[0,1], b:[2], c:[3] -> both a@0 (gap 1) and a@1 (gap 0) reach b@2,
        // and b@2 reaches c@3 (gap 0) => 2 chains in both directions.
        add(
            index,
            "/tmp/kensaku/nsym/chain3.txt",
            "chain3.txt",
            "a a b c filler a b x c c",
        );
        add(
            index,
            "/tmp/kensaku/nsym/chain3_uneq.txt",
            "chain3_uneq.txt",
            "a b a x c",
        );
        // Self-proximity docs
        add(
            index,
            "/tmp/kensaku/nsym/self_one.txt",
            "self_one.txt",
            "solo",
        );
        add(
            index,
            "/tmp/kensaku/nsym/self_two.txt",
            "self_two.txt",
            "solo mid solo",
        );
        add(
            index,
            "/tmp/kensaku/nsym/self_far.txt",
            "self_far.txt",
            "solo x y solo",
        );
        index.commit().unwrap();

        let match_counts_by_name = |operands: &[&str], distances: &[u32]| -> HashMap<String, u32> {
            let searcher = index.reader.searcher();
            let op_tokens: Vec<Vec<(String, u32)>> = operands
                .iter()
                .map(|op| {
                    op.split_whitespace()
                        .enumerate()
                        .map(|(i, t)| (t.to_string(), i as u32))
                        .collect()
                })
                .collect();
            let query = ProximityQuery::new(index.content_field, &op_tokens, distances.to_vec());
            let weight = ProximityWeight {
                field: query.field,
                unique_terms: query.unique_terms.clone(),
                operands: query.operands.clone(),
                distances: query.distances.clone(),
                bm25_weight: None,
            };
            let mut counts = HashMap::new();
            for (seg_ord, seg_reader) in searcher.segment_readers().iter().enumerate() {
                if let Some(mut scorer) = weight.build_scorer(seg_reader, 1.0).unwrap() {
                    while scorer.doc() != TERMINATED {
                        let doc_addr = tantivy::DocAddress::new(seg_ord as u32, scorer.doc());
                        let doc: TantivyDocument = searcher.doc(doc_addr).unwrap();
                        let name = doc
                            .get_first(index.filename_field)
                            .and_then(|v| v.as_str())
                            .unwrap()
                            .to_string();
                        counts.insert(name, scorer.match_count);
                        scorer.advance();
                    }
                }
            }
            counts
        };

        let ab_counts = match_counts_by_name(&["alpha", "beta"], &[0]);
        let ba_counts = match_counts_by_name(&["beta", "alpha"], &[0]);
        assert_eq!(ab_counts, ba_counts);
        assert_eq!(ab_counts["aba.txt"], 2);
        assert_eq!(ab_counts["bab.txt"], 2);
        assert_eq!(ab_counts["single.txt"], 1);

        let scores_by_name = |query: &str| -> HashMap<String, f32> {
            index
                .search(query, 10, None)
                .into_iter()
                .map(|m| (m.filename, m.score))
                .collect()
        };

        let ab = scores_by_name("alpha near[0] beta");
        let ba = scores_by_name("beta near[0] alpha");
        assert_eq!(ab.len(), 3);
        assert_eq!(ba.len(), 3);
        assert_eq!(
            ab["aba.txt"], ba["aba.txt"],
            "aba.txt score must be identical for alpha near[0] beta vs beta near[0] alpha"
        );
        assert_eq!(
            ab["bab.txt"], ba["bab.txt"],
            "bab.txt score must be identical for alpha near[0] beta vs beta near[0] alpha"
        );
        assert_eq!(
            ab["aba.txt"], ab["bab.txt"],
            "alpha beta alpha and beta alpha beta both have 2 adjacent pairs and equal length"
        );
        assert!(
            ab["aba.txt"] > ab["single.txt"],
            "2-pair docs must outrank 1-pair doc of equal length"
        );

        // 3-operand chain reversal with both equal and unequal distances.
        // chain3_uneq.txt ("a b a x c") has gap 2 between b@1 and c@4, so it
        // matches a near[0] b near[2] c (count 2) but not a near[1] b near[1] c.
        let fwd_eq_counts = match_counts_by_name(&["a", "b", "c"], &[1, 1]);
        let rev_eq_counts = match_counts_by_name(&["c", "b", "a"], &[1, 1]);
        assert_eq!(fwd_eq_counts, rev_eq_counts);
        assert_eq!(fwd_eq_counts.len(), 1);
        assert_eq!(fwd_eq_counts["chain3.txt"], 3);

        let fwd_eq = scores_by_name("a near[1] b near[1] c");
        let rev_eq = scores_by_name("c near[1] b near[1] a");
        assert_eq!(fwd_eq.len(), 1);
        assert_eq!(fwd_eq["chain3.txt"], rev_eq["chain3.txt"]);

        // Under a near[0] b near[2] c on "a a b c filler a b x c c":
        // valid chains are (1,2,3), (5,6,3), (5,6,8), (5,6,9) => 4.
        let fwd_uneq_counts = match_counts_by_name(&["a", "b", "c"], &[0, 2]);
        let rev_uneq_counts = match_counts_by_name(&["c", "b", "a"], &[2, 0]);
        assert_eq!(fwd_uneq_counts, rev_uneq_counts);
        assert_eq!(fwd_uneq_counts["chain3.txt"], 4);
        assert_eq!(fwd_uneq_counts["chain3_uneq.txt"], 2);

        let fwd_uneq = scores_by_name("a near[0] b near[2] c");
        let rev_uneq = scores_by_name("c near[2] b near[0] a");
        assert_eq!(fwd_uneq.len(), 2);
        assert_eq!(fwd_uneq["chain3.txt"], rev_uneq["chain3.txt"]);
        assert_eq!(fwd_uneq["chain3_uneq.txt"], rev_uneq["chain3_uneq.txt"]);

        // Identical-operand self-proximity excludes a == b.
        let self_counts = match_counts_by_name(&["solo", "solo"], &[1]);
        assert_eq!(self_counts.len(), 1);
        assert_eq!(self_counts["self_two.txt"], 2);
        let self_hits: Vec<String> = index
            .search("solo near[1] solo", 10, None)
            .into_iter()
            .map(|m| m.filename)
            .collect();
        assert_eq!(self_hits, vec!["self_two.txt"]);
    }

    #[test]
    fn count_reachable_spans_matches_bruteforce_and_saturates_u32() {
        let brute_force =
            |prev: &[SpanCount], next: &[(u32, u32)], max_gap: u32| -> Vec<SpanCount> {
                let mut out = Vec::new();
                for &b in next {
                    let mut sum: u128 = 0;
                    for p in prev {
                        if spans_within_gap(p.span, b, max_gap) {
                            sum += u128::from(p.count);
                        }
                    }
                    if sum > 0 {
                        out.push(SpanCount {
                            span: b,
                            count: sum.min(u128::from(u32::MAX)) as u32,
                        });
                    }
                }
                out
            };

        let cases = [
            // Adjacent, sparse gaps (lo == hi), and overlapping multi-token spans
            (
                vec![
                    SpanCount {
                        span: (0, 1),
                        count: 2,
                    },
                    SpanCount {
                        span: (2, 3),
                        count: 3,
                    },
                    SpanCount {
                        span: (10, 11),
                        count: 5,
                    },
                ],
                vec![(1, 1), (5, 5), (9, 9), (11, 11), (20, 20)],
                1,
            ),
            // Identical spans excluded (a == b)
            (
                vec![
                    SpanCount {
                        span: (0, 0),
                        count: 4,
                    },
                    SpanCount {
                        span: (1, 1),
                        count: 7,
                    },
                    SpanCount {
                        span: (2, 2),
                        count: 9,
                    },
                    SpanCount {
                        span: (6, 6),
                        count: 11,
                    },
                ],
                vec![(0, 0), (1, 1), (2, 2), (6, 6)],
                1,
            ),
            // Exact u32::MAX saturation with subsequent window eviction and self-exclusion:
            // Naive saturating_add/saturating_sub in u32 would undercount after eviction.
            (
                vec![
                    SpanCount {
                        span: (0, 0),
                        count: u32::MAX,
                    },
                    SpanCount {
                        span: (1, 1),
                        count: u32::MAX,
                    },
                    SpanCount {
                        span: (2, 2),
                        count: 10,
                    },
                    SpanCount {
                        span: (4, 4),
                        count: 5,
                    },
                ],
                vec![(0, 0), (1, 1), (2, 2), (3, 3), (4, 4)],
                1,
            ),
            // max_gap == u32::MAX overflow safety
            (
                vec![
                    SpanCount {
                        span: (0, 0),
                        count: 3,
                    },
                    SpanCount {
                        span: (u32::MAX - 1, u32::MAX - 1),
                        count: 4,
                    },
                ],
                vec![(0, 0), (u32::MAX, u32::MAX)],
                u32::MAX,
            ),
        ];

        let mut got = Vec::new();
        for (prev, next, max_gap) in cases {
            let expected = brute_force(&prev, &next, max_gap);
            count_reachable_spans(&prev, &next, max_gap, &mut got);
            assert_eq!(got, expected, "mismatch for max_gap={max_gap}");
        }
    }

    #[test]
    fn fold_maps_lookalikes_without_crossing_spaces() {
        assert_eq!(fold("0RDER"), "order");
        assert_eq!(fold("nutsmp"), "nutsmp");
        assert_eq!(fold("rnodern vvater clock"), "modem water dock");
        assert_eq!(fold("a rn"), "a m");
        assert_eq!(fold("email"), "emaii");
        assert_eq!(fold("internally"), "intemaiiy");
        assert_eq!(fold("5$8"), "ssb");
    }

    fn dir_size(path: &Path) -> u64 {
        let mut total = 0;
        let Ok(entries) = fs::read_dir(path) else {
            return 0;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                total += dir_size(&path);
            } else if let Ok(meta) = entry.metadata() {
                total += meta.len();
            }
        }
        total
    }

    #[test]
    fn records_folded_index_size_growth() {
        let nanos = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "kensaku-content-size-{}-{}",
            std::process::id(),
            nanos
        ));
        let old_dir = root.join("old");
        let new_dir = root.join("new");
        fs::create_dir_all(&old_dir).unwrap();
        fs::create_dir_all(&new_dir).unwrap();

        let mut old_schema = Schema::builder();
        old_schema.add_text_field("path", STRING | STORED);
        old_schema.add_text_field("filename", TEXT | STORED);
        old_schema.add_text_field("content", TEXT);
        old_schema.add_u64_field("modified", STORED | FAST);
        let old_index = Index::create_in_dir(&old_dir, old_schema.build()).unwrap();
        let mut old_writer = old_index.writer(50_000_000).unwrap();
        let old_schema = old_index.schema();
        let old_path = old_schema.get_field("path").unwrap();
        let old_name = old_schema.get_field("filename").unwrap();
        let old_content = old_schema.get_field("content").unwrap();
        let old_modified = old_schema.get_field("modified").unwrap();

        let mut new_schema_builder = Schema::builder();
        let new_path = new_schema_builder.add_text_field("path", STRING | STORED);
        let new_name = new_schema_builder.add_text_field("filename", TEXT | STORED);
        let new_content = new_schema_builder.add_text_field("content", TEXT);
        let folded_indexing = TextFieldIndexing::default()
            .set_tokenizer("trigram")
            .set_index_option(IndexRecordOption::WithFreqs);
        let new_folded = new_schema_builder.add_text_field(
            "content_folded",
            TextOptions::default().set_indexing_options(folded_indexing),
        );
        let new_raw = new_schema_builder.add_text_field("content_raw", STORED);
        let new_modified = new_schema_builder.add_u64_field("modified", STORED | FAST);
        let new_index = Index::create_in_dir(&new_dir, new_schema_builder.build()).unwrap();
        new_index
            .tokenizers()
            .register("trigram", NgramTokenizer::new(3, 3, false).unwrap());
        let mut new_writer = new_index.writer(50_000_000).unwrap();

        let body = "alpha beta gamma delta epsilon zeta eta theta iota kappa lambda mu \
                    order invoice screenshot receipt research notes";
        let text: String = (0..60).map(|_| body).collect::<Vec<_>>().join(" ");
        for i in 0..100 {
            let path = format!("/tmp/kensaku/size/doc-{i}.txt");
            old_writer
                .add_document(doc!(
                    old_path => path.clone(),
                    old_name => format!("doc-{i}.txt"),
                    old_content => text.clone(),
                    old_modified => i as u64,
                ))
                .unwrap();
            new_writer
                .add_document(doc!(
                    new_path => path,
                    new_name => format!("doc-{i}.txt"),
                    new_content => text.clone(),
                    new_folded => fold(&text),
                    new_raw => text.clone(),
                    new_modified => i as u64,
                ))
                .unwrap();
        }
        old_writer.commit().unwrap();
        new_writer.commit().unwrap();
        drop(old_writer);
        drop(new_writer);
        drop(old_index);
        drop(new_index);

        let old_bytes = dir_size(&old_dir);
        let new_bytes = dir_size(&new_dir);
        println!(
            "K5 folded index: 100 docs x {} B raw, old={} B new={} B growth={:.2}x",
            text.len(),
            old_bytes,
            new_bytes,
            new_bytes as f64 / old_bytes.max(1) as f64
        );
        assert!(new_bytes > old_bytes);
        let _ = fs::remove_dir_all(&root);
    }

    fn add(index: &ContentIndex, path: &str, filename: &str, content: &str) {
        index
            .add_or_update(
                Path::new(path),
                filename,
                content,
                0,
                0,
                Path::new(path).extension().and_then(|ext| ext.to_str()),
            )
            .expect("add document");
    }

    #[test]
    #[ignore = "reports folded p50/p95; run with --ignored --nocapture"]
    fn folded_query_latency() {
        let temp = temp_index("folded-latency");
        let index = temp.index.as_ref().unwrap();
        for i in 0..500 {
            let body = format!(
                "invoice invoice number {i} customer order receipt screenshot \
                 alpha beta gamma delta epsilon zeta eta theta iota kappa"
            );
            add(
                index,
                &format!("/tmp/kensaku/latency/doc-{i}.txt"),
                &format!("doc-{i}.txt"),
                &body,
            );
        }
        index.commit().unwrap();

        let mut samples = Vec::with_capacity(200);
        for _ in 0..200 {
            let start = std::time::Instant::now();
            let hits = index.search_folded("invoice", 50, None);
            std::hint::black_box(hits);
            samples.push(start.elapsed().as_micros() as u64);
        }
        samples.sort_unstable();
        println!(
            "K5 folded query latency over 500 docs: p50={}µs p95={}µs",
            samples[samples.len() / 2],
            samples[samples.len() * 95 / 100]
        );
    }

    #[test]
    fn verify_folded_accepts_lookalike_mappings() {
        assert!(verify_folded("the clerk signed it", "the derk signed it"));
        assert!(verify_folded("vvindow", "window"));
        assert!(verify_folded("rnment", "mment"));
        assert!(verify_folded("5tr", "str"));
        assert!(verify_folded("8ig", "big"));
        assert!(verify_folded("f1le", "fiie"));
        assert!(verify_folded("0rder", "order"));
        assert!(!verify_folded("internally consistent", "email"));
    }

    #[test]
    fn folded_search_handles_cjk_and_skips_short_terms() {
        let temp = temp_index("folded-cjk");
        let index = temp.index.as_ref().unwrap();
        add(
            index,
            "/tmp/kensaku/cjk/paper.txt",
            "paper.txt",
            "東京大学の研究成果",
        );
        index.commit().unwrap();

        let hit = index.search_folded("東京大", 10, None);
        assert_eq!(hit.len(), 1);
        // Terms under three characters are left to the exact/bounded fallback.
        assert!(index.search_folded("東京", 10, None).is_empty());
    }

    #[test]
    fn old_schema_is_backed_up_and_rebuilt() {
        let nanos = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "kensaku-content-migrate-{}-{}",
            std::process::id(),
            nanos
        ));
        let index_dir = root.join("index");
        fs::create_dir_all(&index_dir).unwrap();

        let mut schema_builder = Schema::builder();
        schema_builder.add_text_field("path", STRING | STORED);
        schema_builder.add_text_field("filename", TEXT | STORED);
        schema_builder.add_text_field("content", TEXT);
        schema_builder.add_u64_field("modified", STORED | FAST);
        let old_index =
            Index::create_in_dir(&index_dir, schema_builder.build()).expect("old index");
        drop(old_index);

        let index = ContentIndex::new(&index_dir).expect("migrate index");
        assert!(index.rebuilt);
        assert!(index.content_folded_field.is_some());
        assert!(index.content_raw_field.is_some());
        assert!(
            fs::read_dir(&root).unwrap().flatten().any(|entry| entry
                .file_name()
                .to_string_lossy()
                .starts_with("index.legacy-")),
            "old derived index should be preserved beside the new one"
        );

        index
            .add_or_update(
                Path::new("/tmp/kensaku/migrated/note.txt"),
                "note.txt",
                "Visit donutsmp.net",
                0,
                0,
                Some("txt"),
            )
            .unwrap();
        index.commit().unwrap();
        assert_eq!(index.search_folded("nutsmp", 10, None).len(), 1);

        drop(index);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn schema_v3_index_rebuilds_once_then_stays_put() {
        // The upgrade this release makes: an index written at schema 3 must be
        // rebuilt into the positionless trigram format, and must not be rebuilt
        // again on the next launch. A rebuild on every launch is the exact
        // failure mode reported earlier, so it is pinned here.
        let nanos = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "kensaku-content-v4-{}-{}",
            std::process::id(),
            nanos
        ));
        let index_dir = root.join("index");

        let fresh = ContentIndex::new(&index_dir).expect("fresh index");
        drop(fresh);

        // Pretend this directory was written by the previous release.
        fs::write(index_dir.join(SCHEMA_MARKER_FILE), "3").unwrap();

        let migrated = ContentIndex::new(&index_dir).expect("migrate v3 index");
        assert!(migrated.rebuilt, "a schema 3 index must be rebuilt");
        assert_eq!(
            migrated.rebuild_reason.as_deref(),
            Some("trigram posting format change (schema v3 -> v4, #129)")
        );
        migrated
            .add_or_update(
                Path::new("/tmp/kensaku/v4/note.txt"),
                "note.txt",
                "Visit donutsmp.net",
                0,
                0,
                Some("txt"),
            )
            .unwrap();
        migrated.commit().unwrap();
        assert_eq!(
            migrated.search_folded("nutsmp", 10, None).len(),
            1,
            "folded search must keep working on the rebuilt index"
        );
        drop(migrated);

        let reopened = ContentIndex::new(&index_dir).expect("reopen v4 index");
        assert!(
            !reopened.rebuilt,
            "a schema 4 index must not rebuild on launch"
        );
        drop(reopened);

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn opening_a_busy_writer_lock_is_retried() {
        // Windows keeps a just-dropped writer's lock file busy for a moment,
        // which made the rebuild path fail with `LockBusy` in OCR CI. The
        // reopen has to wait the lock out instead of surfacing an error.
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let index_dir = std::env::temp_dir().join(format!(
            "kensaku-content-busy-lock-{}-{}",
            std::process::id(),
            nanos
        ));

        let initial = ContentIndex::new(&index_dir).expect("fresh index");
        drop(initial);

        let index = Index::open_in_dir(&index_dir).expect("open index directory");
        let held: IndexWriter = index
            .writer_with_num_threads(1, 16_000_000)
            .expect("hold the only writer");
        let releaser = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(350));
            drop(held);
        });

        let reopened = ContentIndex::new(&index_dir).expect("reopen waits for the busy lock");
        releaser.join().unwrap();
        reopened
            .add_or_update(
                Path::new("/tmp/kensaku/busy/note.txt"),
                "note.txt",
                "the lock cleared",
                0,
                0,
                Some("txt"),
            )
            .unwrap();
        reopened.commit().unwrap();
        drop(reopened);

        let _ = fs::remove_dir_all(&index_dir);
    }

    #[test]
    fn folded_search_finds_trigram_substrings_and_lookalikes() {
        let temp = temp_index("folded");
        let index = temp.index.as_ref().unwrap();
        add(
            index,
            "/tmp/kensaku/f/donuts.txt",
            "donuts.txt",
            "Visit donutsmp.net for details",
        );
        add(
            index,
            "/tmp/kensaku/f/order.txt",
            "order.txt",
            "ORDER-12345 shipped",
        );
        add(
            index,
            "/tmp/kensaku/f/unrelated.txt",
            "unrelated.txt",
            "nothing relevant here",
        );
        index.commit().unwrap();

        // Exact BM25 cannot match an interior substring of a token.
        assert!(index.search("nutsmp", 10, None).is_empty());
        let substring = index.search_folded("nutsmp", 10, None);
        assert_eq!(substring.len(), 1);
        assert!(substring[0].path.ends_with("donuts.txt"));

        // 0/o lookalike is folded; verification allows one misread.
        assert!(index.search("0RDER", 10, None).is_empty());
        let lookalike = index.search_folded("0RDER", 10, None);
        assert_eq!(lookalike.len(), 1);
        assert!(lookalike[0].path.ends_with("order.txt"));
    }

    #[test]
    fn folded_search_rejects_broad_ngram_false_positives() {
        let temp = temp_index("folded-reject");
        let index = temp.index.as_ref().unwrap();
        add(
            index,
            "/tmp/kensaku/f/clock.txt",
            "clock.txt",
            "the clock tower",
        );
        add(
            index,
            "/tmp/kensaku/f/email.txt",
            "email.txt",
            "internally consistent",
        );
        index.commit().unwrap();

        // d/cl folding makes "clock" fold to "dock", so the folded tier
        // accepts it. "email" still has no folded match in "internally".
        let dock = index.search_folded("dock", 10, None);
        assert_eq!(dock.len(), 1);
        assert!(dock[0].path.ends_with("clock.txt"));
        assert!(index.search_folded("email", 10, None).is_empty());
        assert!(verify_folded("the order shipped", "0RDER"));
        assert!(verify_folded("donutsmp.net", "nutsmp"));
        assert!(!verify_folded("internally consistent", "email"));
        assert!(verify_folded("the clock tower", "dock"));
    }

    #[test]
    fn field_scoped_groups_only_hit_their_field() {
        let temp = temp_index("groups");
        let index = temp.index.as_ref().unwrap();
        add(
            index,
            "/tmp/kensaku/a/alpha.rs",
            "alpha.rs",
            "unique content zebra",
        );
        add(
            index,
            "/tmp/kensaku/a/beta.rs",
            "beta.rs",
            "unique content alpha",
        );
        index.commit().unwrap();

        let by_name = index.search_groups(&[(FieldKind::Name, "alpha")], 10, None);
        assert_eq!(by_name.len(), 1);
        assert_eq!(by_name[0].filename, "alpha.rs");

        let by_content = index.search_groups(&[(FieldKind::Content, "alpha")], 10, None);
        assert_eq!(by_content.len(), 1);
        assert_eq!(by_content[0].filename, "beta.rs");

        let any = index.search_groups(&[(FieldKind::Any, "alpha")], 10, None);
        assert_eq!(any.len(), 2);
    }

    #[test]
    fn regex_clauses_match_both_fields_and_invalid_patterns_hint() {
        let temp = temp_index("regex");
        let index = temp.index.as_ref().unwrap();
        add(
            index,
            "/tmp/kensaku/r/one.rs",
            "one.rs",
            "the zebra lives here",
        );
        add(index, "/tmp/kensaku/r/two.rs", "two.rs", "nothing to see");
        index.commit().unwrap();

        let by_content = index.search_groups_with_regex(&[], &[".*zebra.*"], 10, None);
        assert!(by_content.hints.is_empty());
        assert_eq!(by_content.matches.len(), 1);
        assert_eq!(by_content.matches[0].filename, "one.rs");

        let by_filename = index.search_groups_with_regex(&[], &[".*two.*"], 10, None);
        assert_eq!(by_filename.matches.len(), 1);
        assert_eq!(by_filename.matches[0].filename, "two.rs");

        let invalid = index.search_groups_with_regex(&[], &["[unterminated"], 10, None);
        assert!(invalid.matches.is_empty());
        assert_eq!(invalid.hints.len(), 1);
        assert!(invalid.hints[0].contains("Invalid regex"));

        let too_long = "a".repeat(MAX_REGEX_PATTERN_LEN + 1);
        let capped = index.search_groups_with_regex(&[], &[too_long.as_str()], 10, None);
        assert!(capped.matches.is_empty());
        assert!(capped.hints.iter().any(|h| h.contains("too long")));
    }

    #[test]
    fn read_only_handle_sees_committed_documents_while_writer_is_open() {
        let temp = temp_index("read-only");
        let writer_index = temp.index.as_ref().unwrap();
        add(
            writer_index,
            "/tmp/kensaku/ro/hello.txt",
            "hello.txt",
            "read only needle content",
        );
        writer_index.commit().unwrap();

        // The writer (and its exclusive Tantivy lock) is still alive here.
        let reader = ContentIndex::open_read_only(&temp.dir).expect("open read-only");
        assert!(!reader.is_writable());
        assert!(reader.num_docs() >= 1);

        let matches = reader.search_groups(&[(FieldKind::Content, "needle")], 10, None);
        assert_eq!(matches.len(), 1);
        assert_eq!(matches[0].filename, "hello.txt");

        // Mutations are rejected instead of touching the shared index.
        let err = reader
            .add_or_update(
                Path::new("/tmp/kensaku/ro/other.txt"),
                "other.txt",
                "x",
                0,
                0,
                Some("txt"),
            )
            .unwrap_err();
        assert_eq!(err, "index is read-only");
        assert_eq!(reader.commit().unwrap_err(), "index is read-only");
        assert_eq!(
            reader.purge_stale(&HashSet::new(), &[]).unwrap_err(),
            "index is read-only"
        );
    }

    #[test]
    fn fast_snippet_reads_text_and_never_extracts_documents() {
        let temp = temp_index("fast-snippet");
        let index = temp.index.as_ref().unwrap();
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();

        let text_path = std::env::temp_dir().join(format!(
            "kensaku-fast-snippet-{}-{}.txt",
            std::process::id(),
            nanos
        ));
        fs::write(&text_path, "alpha line\nbeta needle line\nomega line\n").unwrap();
        let snippet = index
            .get_snippet_fast(&text_path, "needle")
            .expect("text snippet");
        assert!(snippet.contains("needle"), "got: {snippet}");
        let _ = fs::remove_file(&text_path);

        // A document format with a cold extraction cache returns `None`
        // immediately instead of running the PDF extractor at query time.
        let pdf_path = std::env::temp_dir().join(format!(
            "kensaku-fast-snippet-{}-{}.pdf",
            std::process::id(),
            nanos
        ));
        fs::write(&pdf_path, b"%PDF-1.4\nnot a real document\n").unwrap();
        let started = std::time::Instant::now();
        assert!(index.get_snippet_fast(&pdf_path, "needle").is_none());
        assert!(
            started.elapsed() < std::time::Duration::from_millis(50),
            "cold document snippet took {:?}",
            started.elapsed()
        );
        let _ = fs::remove_file(&pdf_path);
    }

    #[test]
    fn markdown_content_search_uses_cleaned_text() {
        let temp = temp_index("markdown");
        let index = temp.index.as_ref().unwrap();
        let text = crate::indexer::extract::markdown::strip(include_str!(
            "../../tests/fixtures/markdown/note.md"
        ));
        add(index, "/synthetic/note.md", "note.md", &text);
        index.commit().unwrap();
        for query in ["Searchable", "Alternate", "answer", "Project", "Diagram"] {
            assert_eq!(index.search(query, 10, None).len(), 1, "{query}");
        }
        for query in ["https", "png"] {
            assert!(index.search(query, 10, None).is_empty(), "{query}");
        }
    }

    #[test]
    fn markdown_snippets_share_indexed_text_cleanup() {
        let nanos = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "kensaku-markdown-snippet-{}-{nanos}.md",
            std::process::id()
        ));
        let source = include_bytes!("../../tests/fixtures/markdown/note.md");
        fs::write(&path, source).unwrap();
        let text =
            crate::indexer::extract::text::extract_text(&path, 64 * 1024).expect("Markdown text");
        for query in ["Searchable", "Project", "answer", "Diagram"] {
            let snippet = snippet_for_path(&path, query).expect("Markdown snippet");
            assert_eq!(
                Some(snippet.clone()),
                ContentIndex::extract_snippet_from_text(&text, query)
            );
            assert!(!snippet.contains("https://example.com"));
            assert!(!snippet.contains("images/diagram.png"));
            assert!(!snippet.contains("```"));
        }
        let _ = fs::remove_file(path);
    }

    #[test]
    fn csv_snippet_returns_the_matching_row() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "kensaku-csv-snippet-{}-{nanos}.csv",
            std::process::id()
        ));
        std::fs::write(
            &path,
            "name,city,note\nAda,London,first programmer\nGrace,New York,admiral\n",
        )
        .unwrap();
        let snippet = snippet_for_path(&path, "london");
        let _ = std::fs::remove_file(&path);
        assert_eq!(
            snippet.as_deref(),
            Some("name = \"Ada\", city = \"London\", note = \"first programmer\"")
        );
    }

    #[test]
    fn plain_text_extensions_exclude_documents_and_images() {
        assert!(is_plain_text_extension(Some("txt")));
        assert!(is_plain_text_extension(Some("RS")));
        assert!(is_plain_text_extension(Some("json")));
        for excluded in [
            "pdf", "doc", "docx", "ppt", "pptx", "xls", "xlsx", "epub", "odt", "ods", "odp", "rtf",
            "png", "jpg", "jpeg", "gif", "webp", "tiff", "heic",
        ] {
            assert!(
                !is_plain_text_extension(Some(excluded)),
                "{excluded} must not be treated as plain text"
            );
        }
        assert!(!is_plain_text_extension(None));
    }

    #[test]
    fn open_read_only_requires_an_existing_index() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "kensaku-content-missing-{}-{}",
            std::process::id(),
            nanos
        ));
        let err = match ContentIndex::open_read_only(&dir) {
            Ok(_) => panic!("read-only open should fail without an index"),
            Err(err) => err,
        };
        assert!(err.contains("No content index"), "unexpected error: {err}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn cjk_search_exact_and_substring() {
        let temp = temp_index("cjk-search");
        let index = temp.index.as_ref().unwrap();

        add(
            index,
            "/tmp/kensaku/cjk/report.pdf",
            "最終報告書.pdf",
            "東京大学の研究発表と2026年度予算",
        );
        add(
            index,
            "/tmp/kensaku/cjk/weather.txt",
            "weather.txt",
            "東京都の天気予報は晴れです",
        );
        add(
            index,
            "/tmp/kensaku/cjk/readme.md",
            "README最終.md",
            "Project documentation in English",
        );
        add(
            index,
            "/tmp/kensaku/cjk/comp.ts",
            "组件.ts",
            "export const button = 1;",
        );
        index.commit().unwrap();

        // CJK filename exact and substring
        let hits = index.search("最終報告書", 10, None);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].filename, "最終報告書.pdf");

        let hits = index.search("報告", 10, None);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].filename, "最終報告書.pdf");

        // Single-character CJK query
        let hits = index.search("最", 10, None);
        assert_eq!(hits.len(), 2);
        let names: Vec<&str> = hits.iter().map(|h| h.filename.as_str()).collect();
        assert!(names.contains(&"最終報告書.pdf"));
        assert!(names.contains(&"README最終.md"));

        // CJK content word and substring
        let hits = index.search("東京", 10, None);
        assert_eq!(hits.len(), 2);

        let hits = index.search("予報", 10, None);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].filename, "weather.txt");

        // Mixed-script queries
        let hits = index.search("README最終", 10, None);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].filename, "README最終.md");

        let hits = index.search("README", 10, None);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].filename, "README最終.md");

        let hits = index.search("组件", 10, None);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].filename, "组件.ts");

        // Scoped searches
        let hits = index.search_groups(&[(FieldKind::Name, "報告")], 10, None);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].filename, "最終報告書.pdf");

        let hits = index.search_groups(&[(FieldKind::Content, "報告")], 10, None);
        assert!(hits.is_empty());

        let hits = index.search_groups(&[(FieldKind::Content, "晴れ")], 10, None);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].filename, "weather.txt");
    }

    #[test]
    fn schema_v2_without_pushdown_fields_triggers_rebuild() {
        let nanos = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "kensaku-pushdown-migrate-{}-{}",
            std::process::id(),
            nanos
        ));
        let index_dir = root.join("index");
        fs::create_dir_all(&index_dir).unwrap();

        let mut schema_builder = Schema::builder();
        schema_builder.add_text_field("path", STRING | STORED);
        schema_builder.add_text_field("filename", TEXT | STORED);
        schema_builder.add_text_field("content", TEXT);
        let folded_indexing = TextFieldIndexing::default()
            .set_tokenizer("trigram")
            .set_index_option(IndexRecordOption::WithFreqsAndPositions);
        schema_builder.add_text_field(
            "content_folded",
            TextOptions::default().set_indexing_options(folded_indexing),
        );
        schema_builder.add_text_field("content_raw", STORED);
        schema_builder.add_u64_field("modified", STORED | FAST);
        let v2_index = Index::create_in_dir(&index_dir, schema_builder.build()).unwrap();
        drop(v2_index);
        fs::write(index_dir.join(SCHEMA_MARKER_FILE), "2").unwrap();

        let migrated = ContentIndex::new(&index_dir).expect("migrate to v3");
        assert!(migrated.rebuilt);
        assert_eq!(
            migrated.rebuild_reason.as_deref(),
            Some("K12 filter pushdown migration (schema v2 -> v3)")
        );
        let marker = fs::read_to_string(index_dir.join(SCHEMA_MARKER_FILE)).unwrap();
        assert_eq!(marker.trim(), CONTENT_SCHEMA_VERSION.to_string());
        assert!(migrated.ext_field.is_some());
        assert!(migrated.size_field.is_some());
        drop(migrated);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn schema_v1_without_marker_triggers_rebuild() {
        let nanos = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "kensaku-cjk-migrate-{}-{}",
            std::process::id(),
            nanos
        ));
        let index_dir = root.join("index");
        fs::create_dir_all(&index_dir).unwrap();

        // Create a legacy K5 index with content_folded and content_raw, but WITHOUT content.schema
        let mut schema_builder = Schema::builder();
        schema_builder.add_text_field("path", STRING | STORED);
        schema_builder.add_text_field("filename", TEXT | STORED);
        schema_builder.add_text_field("content", TEXT);
        let folded_indexing = TextFieldIndexing::default()
            .set_tokenizer("trigram")
            .set_index_option(IndexRecordOption::WithFreqsAndPositions);
        schema_builder.add_text_field(
            "content_folded",
            TextOptions::default().set_indexing_options(folded_indexing),
        );
        schema_builder.add_text_field("content_raw", STORED);
        schema_builder.add_u64_field("modified", STORED | FAST);
        let v1_index = Index::create_in_dir(&index_dir, schema_builder.build()).unwrap();
        v1_index
            .tokenizers()
            .register("trigram", NgramTokenizer::new(3, 3, false).unwrap());
        drop(v1_index);

        // First open: missing content.schema triggers rebuild
        let migrated = ContentIndex::new(&index_dir).expect("migrate to v2");
        assert!(migrated.rebuilt);
        assert_eq!(
            migrated.rebuild_reason.as_deref(),
            Some("K15 CJK tokenizer migration (schema v1 -> v2)")
        );
        assert!(index_dir.join(SCHEMA_MARKER_FILE).exists());
        let marker = fs::read_to_string(index_dir.join(SCHEMA_MARKER_FILE)).unwrap();
        assert_eq!(marker.trim(), CONTENT_SCHEMA_VERSION.to_string());
        drop(migrated);
        std::thread::sleep(std::time::Duration::from_millis(20));

        // Second open: marker exists, no rebuild triggered
        let second_open = ContentIndex::new(&index_dir).expect("open already-migrated index");
        assert!(!second_open.rebuilt);
        assert!(second_open.rebuild_reason.is_none());
        drop(second_open);

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn cjk_index_size_growth_is_measured() {
        let nanos = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root =
            std::env::temp_dir().join(format!("kensaku-cjk-size-{}-{}", std::process::id(), nanos));
        let old_dir = root.join("old");
        let new_dir = root.join("new");
        fs::create_dir_all(&old_dir).unwrap();
        fs::create_dir_all(&new_dir).unwrap();

        // Old schema: SimpleTokenizer on filename and content
        let mut old_builder = Schema::builder();
        let old_path = old_builder.add_text_field("path", STRING | STORED);
        let old_filename = old_builder.add_text_field("filename", TEXT | STORED);
        let old_content = old_builder.add_text_field("content", TEXT);
        let old_modified = old_builder.add_u64_field("modified", STORED | FAST);
        let old_index = Index::create_in_dir(&old_dir, old_builder.build()).unwrap();
        let mut old_writer = old_index.writer(16_000_000).unwrap();

        // New schema: ContentIndex with kensaku tokenizer
        let new_index = ContentIndex::new(&new_dir).unwrap();

        let cjk_sample_titles = [
            "最終報告書.pdf",
            "東京都天気予報.txt",
            "研究成果発表資料.docx",
            "年度予算概算要求書.xlsx",
            "システム設計仕様書.md",
        ];
        let cjk_sample_body = "東京大学情報理工学系研究科の研究チームは2026年度予算案に基づき人工知能検索エンジンの評価を実施した。日本語および中国語韓国語の形態素解析と文字分割の正確性を検証する。";

        for i in 0..50 {
            let title = cjk_sample_titles[i % cjk_sample_titles.len()];
            let path_str = format!("/cjk/doc_{i}/{title}");
            let path = PathBuf::from(&path_str);
            old_writer
                .add_document(doc!(
                    old_path => path_str,
                    old_filename => title.to_string(),
                    old_content => cjk_sample_body.to_string(),
                    old_modified => i as u64,
                ))
                .unwrap();

            new_index
                .add_or_update(&path, title, cjk_sample_body, i as u64, 0, Some("txt"))
                .unwrap();
        }
        old_writer.commit().unwrap();
        new_index.commit().unwrap();

        drop(old_writer);
        drop(old_index);
        drop(new_index);

        let old_bytes = dir_size(&old_dir);
        let new_bytes = dir_size(&new_dir);
        let ratio = new_bytes as f64 / old_bytes.max(1) as f64;
        println!(
            "K15 CJK index size: 50 docs x ~100 CJK chars: simple={} B, kensaku(cjk+folded)={} B, ratio={:.2}x",
            old_bytes, new_bytes, ratio
        );
        assert!(new_bytes > 0);
        let _ = fs::remove_dir_all(&root);
    }
    #[test]
    fn ext_and_size_filters_are_pushed_into_the_query() {
        let temp = temp_index("pushdown");
        let index = temp.index.as_ref().unwrap();
        for (name, size) in [
            ("small.pdf", 10u64),
            ("big.pdf", 5_000_000),
            ("note.md", 10),
        ] {
            let path = format!("/tmp/kensaku/pushdown/{}", name);
            index
                .add_or_update(
                    Path::new(&path),
                    name,
                    "needle invoice",
                    0,
                    size,
                    Path::new(&path).extension().and_then(|ext| ext.to_str()),
                )
                .unwrap();
        }
        index.commit().unwrap();

        let all = index.search_groups_filtered(
            &[(FieldKind::Content, "needle")],
            &[],
            10,
            None,
            &ContentFilters::default(),
        );
        assert_eq!(all.matches.len(), 3);

        let pdf = ContentFilters {
            ext: Some("pdf".to_string()),
            ..Default::default()
        };
        assert_eq!(
            index
                .search_groups_filtered(&[(FieldKind::Content, "needle")], &[], 10, None, &pdf,)
                .matches
                .len(),
            2
        );

        let small_pdf = ContentFilters {
            ext: Some("PDF".to_string()),
            size: Some(RangeOp::Lt(100)),
            ..Default::default()
        };
        let hits = index.search_groups_filtered(
            &[(FieldKind::Content, "needle")],
            &[],
            10,
            None,
            &small_pdf,
        );
        assert_eq!(hits.matches.len(), 1);
        assert!(hits.matches[0].path.ends_with("small.pdf"));

        let folded = index.search_folded_filtered(
            "needle",
            10,
            None,
            &ContentFilters {
                ext: Some("pdf".to_string()),
                ..Default::default()
            },
        );
        assert_eq!(folded.len(), 2, "folded tier must honor pushdown too");
    }
}

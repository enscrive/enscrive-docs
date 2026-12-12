//! Pure-Rust Okapi BM25 local search index with fail-closed Trust Sphere
//! isolation and snippet highlighting.
//!
//! Used by `enscrive-docs serve` and `watch` as an automatic zero-key offline
//! fallback whenever no upstream Enscrive API key is configured or when the
//! upstream search API is unreachable.
//!
//! Scoring parameters:
//! - Okapi BM25 `k1 = 1.2`, `b = 0.75`
//! - Smooth non-negative IDF: `ln(1 + (N - df + 0.5) / (df + 0.5))`
//! - Multi-field boosts: `title = 3.0`, `headings = 2.0`, `body = 1.0`
//!
//! Trust Sphere enforcement is **fail-closed** at two independent boundaries:
//! 1. [`Bm25Index::build`] refuses to index any document with a `sphere_error`
//!    or a `sphere` disallowed by the active [`SphereFilter`] (preventing both
//!    document leakage and corpus-wide IDF side-channel leakage).
//! 2. [`Bm25Index::search`] re-validates every candidate against the query's
//!    [`SphereFilter`] before returning hits.

use crate::markdown::split_frontmatter;
use crate::sphere::{Sphere, SphereFilter};
use pulldown_cmark::{Event, HeadingLevel, Options, Parser, Tag, TagEnd};
use std::collections::{BTreeSet, HashMap, HashSet};

/// Standard Okapi BM25 term-frequency saturation parameter.
pub const BM25_K1: f64 = 1.2;

/// Standard Okapi BM25 field-length normalization parameter.
pub const BM25_B: f64 = 0.75;

/// Relevance multiplier for matches in the document title.
pub const TITLE_BOOST: f64 = 3.0;

/// Relevance multiplier for matches in markdown headings (`h1`–`h6`).
pub const HEADING_BOOST: f64 = 2.0;

/// Relevance multiplier for matches in document body prose.
pub const BODY_BOOST: f64 = 1.0;

/// Target character length for extracted search snippets.
const SNIPPET_MAX_CHARS: usize = 240;

/// Input document handed to [`Bm25Index::build`].
#[derive(Debug, Clone)]
pub struct Bm25DocumentInput {
    pub doc_id: String,
    pub slug: String,
    pub corpus_name: String,
    pub title: String,
    pub description: Option<String>,
    pub sphere: Sphere,
    pub sphere_error: Option<String>,
    pub markdown: String,
}

/// A single ranked hit from [`Bm25Index::search`].
#[derive(Debug, Clone, PartialEq)]
pub struct Bm25Hit {
    pub doc_id: String,
    pub slug: String,
    pub corpus_name: String,
    pub title: String,
    pub sphere: Sphere,
    pub score: f32,
    /// Clean plain-text excerpt centered around matched query terms.
    pub snippet: String,
    /// HTML-escaped excerpt with matched terms wrapped in `<mark>...</mark>`.
    pub highlighted_snippet: String,
    /// Unmarked matched passage (without leading/trailing ellipsis) suitable
    /// for constructing `#:~:text=` browser Text Fragment URLs.
    pub raw_passage: String,
}

/// Result envelope returned by [`Bm25Index::search`].
#[derive(Debug, Clone, Default)]
pub struct Bm25SearchResult {
    pub hits: Vec<Bm25Hit>,
    /// Total number of matching documents before applying `limit`.
    pub total_candidates: u32,
}

#[derive(Debug, Clone, Default)]
struct IndexedField {
    term_freqs: HashMap<String, u32>,
    len: usize,
}

impl IndexedField {
    fn from_text(text: &str) -> Self {
        let tokens = tokenize_with_spans(text);
        let len = tokens.len();
        let mut term_freqs: HashMap<String, u32> = HashMap::new();
        for (term, _, _) in tokens {
            *term_freqs.entry(term).or_insert(0) += 1;
        }
        Self { term_freqs, len }
    }
}

#[derive(Debug, Clone)]
struct IndexedDoc {
    doc_id: String,
    slug: String,
    corpus_name: String,
    title: String,
    sphere: Sphere,
    title_field: IndexedField,
    headings_field: IndexedField,
    body_field: IndexedField,
    /// Whitespace-normalized body + description prose for snippet extraction.
    snippet_text: String,
    /// Whitespace-normalized headings text used when a query matches only headings.
    headings_plain: String,
}

/// In-memory pure-Rust BM25 inverted index.
#[derive(Debug, Clone, Default)]
pub struct Bm25Index {
    docs: Vec<IndexedDoc>,
    doc_freq: HashMap<String, usize>,
    postings: HashMap<String, Vec<usize>>,
    avg_title_len: f64,
    avg_headings_len: f64,
    avg_body_len: f64,
}

impl Bm25Index {
    /// Build a BM25 index over `inputs`, strictly excluding any document that
    /// fails closed under `sphere_filter` or carries malformed/unknown sphere
    /// frontmatter.
    pub fn build<I>(inputs: I, sphere_filter: &SphereFilter) -> Self
    where
        I: IntoIterator<Item = Bm25DocumentInput>,
    {
        let mut docs = Vec::new();
        let mut doc_freq: HashMap<String, usize> = HashMap::new();
        let mut postings: HashMap<String, Vec<usize>> = HashMap::new();

        let mut total_title_len = 0usize;
        let mut non_empty_titles = 0usize;
        let mut total_headings_len = 0usize;
        let mut non_empty_headings = 0usize;
        let mut total_body_len = 0usize;
        let mut non_empty_bodies = 0usize;

        for input in inputs {
            // Fail-closed Layer 1: reject caller-flagged sphere errors or disallowed spheres.
            if input.sphere_error.is_some() || !sphere_filter.allows(input.sphere) {
                continue;
            }

            // Fail-closed Layer 2: re-parse YAML frontmatter directly from raw
            // markdown so a misclassified input can never smuggle a restricted
            // document into a lower-trust index.
            let (parsed_fm, body_md) = split_frontmatter(&input.markdown);
            if parsed_fm.sphere_error.is_some() || !sphere_filter.allows(parsed_fm.sphere) {
                continue;
            }
            let effective_sphere = input.sphere.max(parsed_fm.sphere);
            if !sphere_filter.allows(effective_sphere) {
                continue;
            }

            let extracted =
                extract_markdown_fields(&body_md, &input.title, input.description.as_deref());

            let title_field = IndexedField::from_text(&input.title);
            let headings_field = IndexedField::from_text(&extracted.headings_plain);
            let body_field = IndexedField::from_text(&extracted.body_plain);

            if title_field.len > 0 {
                total_title_len += title_field.len;
                non_empty_titles += 1;
            }
            if headings_field.len > 0 {
                total_headings_len += headings_field.len;
                non_empty_headings += 1;
            }
            if body_field.len > 0 {
                total_body_len += body_field.len;
                non_empty_bodies += 1;
            }

            let doc_idx = docs.len();
            let mut unique_terms: HashSet<&str> = HashSet::new();
            for term in title_field
                .term_freqs
                .keys()
                .chain(headings_field.term_freqs.keys())
                .chain(body_field.term_freqs.keys())
            {
                unique_terms.insert(term.as_str());
            }
            for term in unique_terms {
                *doc_freq.entry(term.to_string()).or_insert(0) += 1;
                postings.entry(term.to_string()).or_default().push(doc_idx);
            }

            docs.push(IndexedDoc {
                doc_id: input.doc_id,
                slug: input.slug,
                corpus_name: input.corpus_name,
                title: input.title,
                sphere: effective_sphere,
                title_field,
                headings_field,
                body_field,
                snippet_text: extracted.body_plain,
                headings_plain: extracted.headings_plain,
            });
        }

        let avg_title_len = average_or_one(total_title_len, non_empty_titles);
        let avg_headings_len = average_or_one(total_headings_len, non_empty_headings);
        let avg_body_len = average_or_one(total_body_len, non_empty_bodies);

        Self {
            docs,
            doc_freq,
            postings,
            avg_title_len,
            avg_headings_len,
            avg_body_len,
        }
    }

    /// Number of documents indexed.
    pub fn len(&self) -> usize {
        self.docs.len()
    }

    /// `true` when the index contains no documents.
    pub fn is_empty(&self) -> bool {
        self.docs.is_empty()
    }

    /// Execute a fail-closed, sphere-scoped BM25 query against the index.
    pub fn search(
        &self,
        query: &str,
        sphere_filter: &SphereFilter,
        corpus_filter: Option<&str>,
        limit: usize,
    ) -> Bm25SearchResult {
        if self.docs.is_empty() {
            return Bm25SearchResult::default();
        }

        let mut query_terms: Vec<String> = Vec::new();
        let mut seen_terms: HashSet<String> = HashSet::new();
        for (term, _, _) in tokenize_with_spans(query) {
            if seen_terms.insert(term.clone()) {
                query_terms.push(term);
            }
        }
        if query_terms.is_empty() {
            return Bm25SearchResult::default();
        }

        let mut candidates: BTreeSet<usize> = BTreeSet::new();
        for term in &query_terms {
            if let Some(doc_indices) = self.postings.get(term) {
                candidates.extend(doc_indices.iter().copied());
            }
        }
        if candidates.is_empty() {
            return Bm25SearchResult::default();
        }

        let corpus_filter = corpus_filter.map(str::trim).filter(|c| !c.is_empty());
        let n = self.docs.len() as f64;
        let mut scored: Vec<(usize, f64)> = Vec::with_capacity(candidates.len());

        for doc_idx in candidates {
            let doc = &self.docs[doc_idx];
            // Query-time fail-closed sphere enforcement (defense in depth).
            if !sphere_filter.allows(doc.sphere) {
                continue;
            }
            if let Some(target_corpus) = corpus_filter
                && doc.corpus_name != target_corpus
            {
                continue;
            }

            let mut score = 0.0_f64;
            for term in &query_terms {
                let df = match self.doc_freq.get(term) {
                    Some(&df) if df > 0 => df as f64,
                    _ => continue,
                };
                let idf = bm25_idf(n, df);
                score += TITLE_BOOST * field_bm25(&doc.title_field, term, self.avg_title_len, idf);
                score += HEADING_BOOST
                    * field_bm25(&doc.headings_field, term, self.avg_headings_len, idf);
                score += BODY_BOOST * field_bm25(&doc.body_field, term, self.avg_body_len, idf);
            }

            if score > 0.0 {
                scored.push((doc_idx, score));
            }
        }

        scored.sort_by(|(a_idx, a_score), (b_idx, b_score)| {
            b_score
                .total_cmp(a_score)
                .then_with(|| self.docs[*a_idx].doc_id.cmp(&self.docs[*b_idx].doc_id))
                .then_with(|| self.docs[*a_idx].slug.cmp(&self.docs[*b_idx].slug))
        });

        let total_candidates = u32::try_from(scored.len()).unwrap_or(u32::MAX);
        if limit == 0 {
            return Bm25SearchResult {
                hits: Vec::new(),
                total_candidates,
            };
        }

        let query_set: HashSet<&str> = query_terms.iter().map(String::as_str).collect();
        let hits = scored
            .into_iter()
            .take(limit)
            .map(|(doc_idx, score)| {
                let doc = &self.docs[doc_idx];
                let snippet = extract_snippet(doc, &query_set, SNIPPET_MAX_CHARS);
                Bm25Hit {
                    doc_id: doc.doc_id.clone(),
                    slug: doc.slug.clone(),
                    corpus_name: doc.corpus_name.clone(),
                    title: doc.title.clone(),
                    sphere: doc.sphere,
                    score: score as f32,
                    snippet: snippet.plain,
                    highlighted_snippet: snippet.highlighted,
                    raw_passage: snippet.raw_passage,
                }
            })
            .collect();

        Bm25SearchResult {
            hits,
            total_candidates,
        }
    }
}

fn average_or_one(total: usize, count: usize) -> f64 {
    if count == 0 {
        1.0
    } else {
        (total as f64 / count as f64).max(1.0)
    }
}

/// Non-negative Okapi BM25+ / Lucene IDF formula:
/// `ln(1 + (N - df + 0.5) / (df + 0.5))`.
/// Always strictly positive even for single-document or small local corpora.
fn bm25_idf(n: f64, df: f64) -> f64 {
    (1.0 + (n - df + 0.5) / (df + 0.5)).ln()
}

fn field_bm25(field: &IndexedField, term: &str, avg_dl: f64, idf: f64) -> f64 {
    let tf = match field.term_freqs.get(term) {
        Some(&count) if count > 0 => f64::from(count),
        _ => return 0.0,
    };
    let dl = field.len as f64;
    let norm = 1.0 - BM25_B + BM25_B * (dl / avg_dl.max(1.0));
    idf * (tf * (BM25_K1 + 1.0)) / (tf + BM25_K1 * norm)
}

/// Split `text` into lowercase alphanumeric tokens together with their exact
/// UTF-8 byte ranges `(start, end)` in `text`.
fn tokenize_with_spans(text: &str) -> Vec<(String, usize, usize)> {
    let mut tokens = Vec::new();
    let mut start: Option<usize> = None;
    for (idx, ch) in text.char_indices() {
        if ch.is_alphanumeric() {
            if start.is_none() {
                start = Some(idx);
            }
        } else if let Some(s) = start.take() {
            tokens.push((text[s..idx].to_lowercase(), s, idx));
        }
    }
    if let Some(s) = start {
        tokens.push((text[s..].to_lowercase(), s, text.len()));
    }
    tokens
}

struct ExtractedFields {
    headings_plain: String,
    body_plain: String,
}

/// Extract clean headings text and body prose from frontmatter-stripped
/// markdown using `pulldown_cmark` so markdown sigils and URLs do not pollute
/// BM25 term statistics or snippets.
fn extract_markdown_fields(
    body_md: &str,
    title: &str,
    description: Option<&str>,
) -> ExtractedFields {
    let mut options = Options::empty();
    options.insert(Options::ENABLE_TABLES);
    options.insert(Options::ENABLE_FOOTNOTES);
    options.insert(Options::ENABLE_STRIKETHROUGH);
    options.insert(Options::ENABLE_TASKLISTS);
    options.insert(Options::ENABLE_HEADING_ATTRIBUTES);

    let normalized_title = normalize_whitespace(title).to_lowercase();
    let mut skipped_leading_h1 = false;

    let mut headings: Vec<String> = Vec::new();
    let mut body = String::new();
    if let Some(desc) = description.map(str::trim).filter(|d| !d.is_empty()) {
        body.push_str(desc);
        body.push('\n');
    }

    let mut active_heading: Option<(HeadingLevel, String)> = None;
    let parser = Parser::new_ext(body_md, options);
    for event in parser {
        match event {
            Event::Start(Tag::Heading { level, .. }) => {
                active_heading = Some((level, String::new()));
            }
            Event::End(TagEnd::Heading(_)) => {
                if let Some((level, raw_heading)) = active_heading.take() {
                    let cleaned = normalize_whitespace(&raw_heading);
                    if !cleaned.is_empty() {
                        // Avoid double-counting the leading H1 when it is identical to the page title.
                        if level == HeadingLevel::H1
                            && !skipped_leading_h1
                            && cleaned.to_lowercase() == normalized_title
                        {
                            skipped_leading_h1 = true;
                        } else {
                            headings.push(cleaned);
                        }
                    }
                }
            }
            Event::Text(t) | Event::Code(t) => {
                if let Some((_, ref mut buf)) = active_heading {
                    buf.push_str(&t);
                } else {
                    body.push_str(&t);
                }
            }
            Event::SoftBreak | Event::HardBreak => {
                if let Some((_, ref mut buf)) = active_heading {
                    buf.push(' ');
                } else {
                    body.push(' ');
                }
            }
            Event::End(
                TagEnd::Paragraph
                | TagEnd::Item
                | TagEnd::BlockQuote(_)
                | TagEnd::CodeBlock
                | TagEnd::TableRow,
            ) if active_heading.is_none() && !body.ends_with('\n') && !body.is_empty() => {
                body.push('\n');
            }
            Event::End(TagEnd::TableCell)
                if active_heading.is_none() && !body.ends_with(' ') && !body.ends_with('\n') =>
            {
                body.push(' ');
            }
            _ => {}
        }
    }

    if let Some((_, raw_heading)) = active_heading {
        let cleaned = normalize_whitespace(&raw_heading);
        if !cleaned.is_empty() {
            headings.push(cleaned);
        }
    }

    ExtractedFields {
        headings_plain: headings.join(" · "),
        body_plain: normalize_whitespace(&body),
    }
}

fn normalize_whitespace(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

struct SnippetOutput {
    plain: String,
    highlighted: String,
    raw_passage: String,
}

fn extract_snippet(doc: &IndexedDoc, query_set: &HashSet<&str>, max_chars: usize) -> SnippetOutput {
    let body_has_match = has_any_token_match(&doc.snippet_text, query_set);
    let headings_has_match = !body_has_match && has_any_token_match(&doc.headings_plain, query_set);

    let fallback_owned: String;
    let source: &str = if body_has_match {
        &doc.snippet_text
    } else if headings_has_match {
        &doc.headings_plain
    } else if !doc.snippet_text.is_empty() {
        fallback_owned = format!("{}: {}", doc.title, doc.snippet_text);
        &fallback_owned
    } else if !doc.headings_plain.is_empty() {
        fallback_owned = format!("{}: {}", doc.title, doc.headings_plain);
        &fallback_owned
    } else {
        &doc.title
    };

    if source.is_empty() {
        return SnippetOutput {
            plain: String::new(),
            highlighted: String::new(),
            raw_passage: String::new(),
        };
    }

    let mut char_byte_offsets: Vec<usize> = source.char_indices().map(|(b, _)| b).collect();
    char_byte_offsets.push(source.len());
    let total_chars = char_byte_offsets.len() - 1;

    let tokens = tokenize_with_spans(source);
    let matched_char_spans: Vec<(usize, usize, &str)> = tokens
        .iter()
        .filter(|(tok, _, _)| query_set.contains(tok.as_str()))
        .filter_map(|(tok, s, e)| {
            let cs = char_byte_offsets.binary_search(s).ok()?;
            let ce = char_byte_offsets.binary_search(e).ok()?;
            Some((cs, ce, tok.as_str()))
        })
        .collect();

    let (mut c_start, mut c_end) = if total_chars <= max_chars {
        (0, total_chars)
    } else if matched_char_spans.is_empty() {
        (0, max_chars)
    } else {
        let mut best_window = (0usize, max_chars);
        let mut best_rank = (0usize, 0usize); // (distinct_terms, total_matches)

        for &(m_start, _, _) in &matched_char_spans {
            let mut cand_start = m_start.saturating_sub(max_chars / 4);
            let mut cand_end = (cand_start + max_chars).min(total_chars);
            if cand_end == total_chars {
                cand_start = total_chars.saturating_sub(max_chars);
                cand_end = total_chars;
            }

            let mut distinct: HashSet<&str> = HashSet::new();
            let mut total_hits = 0usize;
            for &(ms, me, term) in &matched_char_spans {
                if ms >= cand_start && me <= cand_end {
                    distinct.insert(term);
                    total_hits += 1;
                }
            }
            let rank = (distinct.len(), total_hits);
            if rank > best_rank {
                best_rank = rank;
                best_window = (cand_start, cand_end);
            }
        }
        best_window
    };

    // Snap window boundaries onto whitespace so words are not sliced mid-token.
    if c_start > 0 {
        let first_match_in_window = matched_char_spans
            .iter()
            .find(|&&(ms, _, _)| ms >= c_start && ms < c_end)
            .map(|&(ms, _, _)| ms);
        let byte_start = char_byte_offsets[c_start];
        let byte_end = char_byte_offsets[c_end];
        if let Some(rel_space) = source[byte_start..byte_end].find(' ') {
            let snapped_byte = byte_start + rel_space + 1;
            if let Ok(snapped_char) = char_byte_offsets.binary_search(&snapped_byte)
                && first_match_in_window.is_none_or(|fm| snapped_char <= fm)
                && snapped_char < c_end
            {
                c_start = snapped_char;
            }
        }
    }

    if c_end < total_chars {
        let last_match_end_in_window = matched_char_spans
            .iter()
            .rev()
            .find(|&&(_, me, _)| me > c_start && me <= c_end)
            .map(|&(_, me, _)| me);
        let byte_start = char_byte_offsets[c_start];
        let byte_end = char_byte_offsets[c_end];
        if let Some(rel_space) = source[byte_start..byte_end].rfind(' ') {
            let snapped_byte = byte_start + rel_space;
            if let Ok(snapped_char) = char_byte_offsets.binary_search(&snapped_byte)
                && snapped_char > c_start + 16
                && last_match_end_in_window.is_none_or(|lm| snapped_char >= lm)
            {
                c_end = snapped_char;
            }
        }
    }

    let win_start = char_byte_offsets[c_start];
    let win_end = char_byte_offsets[c_end];
    let raw_passage = source[win_start..win_end].trim().to_string();
    let has_prefix = win_start > 0;
    let has_suffix = win_end < source.len();

    let plain = wrap_ellipsis(&raw_passage, has_prefix, has_suffix);
    let highlighted_inner = highlight_passage(&raw_passage, query_set);
    let highlighted = wrap_ellipsis(&highlighted_inner, has_prefix, has_suffix);

    SnippetOutput {
        plain,
        highlighted,
        raw_passage,
    }
}

fn has_any_token_match(text: &str, query_set: &HashSet<&str>) -> bool {
    tokenize_with_spans(text)
        .iter()
        .any(|(tok, _, _)| query_set.contains(tok.as_str()))
}

fn wrap_ellipsis(text: &str, has_prefix: bool, has_suffix: bool) -> String {
    match (has_prefix, has_suffix) {
        (false, false) => text.to_string(),
        (true, false) => format!("… {text}"),
        (false, true) => format!("{text} …"),
        (true, true) => format!("… {text} …"),
    }
}

/// HTML-escape `passage` and wrap any token matching `query_set` in
/// `<mark>...</mark>`, preserving the original text casing.
fn highlight_passage(passage: &str, query_set: &HashSet<&str>) -> String {
    let mut out = String::with_capacity(passage.len() + 32);
    let mut cursor = 0usize;
    for (lower, start, end) in tokenize_with_spans(passage) {
        if start > cursor {
            push_html_escaped(&mut out, &passage[cursor..start]);
        }
        if query_set.contains(lower.as_str()) {
            out.push_str("<mark>");
            push_html_escaped(&mut out, &passage[start..end]);
            out.push_str("</mark>");
        } else {
            push_html_escaped(&mut out, &passage[start..end]);
        }
        cursor = end;
    }
    if cursor < passage.len() {
        push_html_escaped(&mut out, &passage[cursor..]);
    }
    out
}

fn push_html_escaped(out: &mut String, text: &str) {
    for ch in text.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(ch),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn doc(
        doc_id: &str,
        title: &str,
        sphere: Sphere,
        corpus_name: &str,
        markdown: &str,
    ) -> Bm25DocumentInput {
        Bm25DocumentInput {
            doc_id: doc_id.to_string(),
            slug: doc_id.trim_end_matches(".md").to_string(),
            corpus_name: corpus_name.to_string(),
            title: title.to_string(),
            description: None,
            sphere,
            sphere_error: None,
            markdown: markdown.to_string(),
        }
    }

    #[test]
    fn title_match_outranks_heading_and_body_match() {
        let filter = SphereFilter::public_only();
        let index = Bm25Index::build(
            [
                doc(
                    "body-only.md",
                    "General Operations Guide",
                    Sphere::Public,
                    "guides",
                    "# General Operations Guide\n\nConfigure telemetry pipelines and telemetry telemetry metrics here.",
                ),
                doc(
                    "heading-match.md",
                    "Observability Primer",
                    Sphere::Public,
                    "guides",
                    "# Observability Primer\n\n## Telemetry Export\n\nStandard logging overview without extra detail.",
                ),
                doc(
                    "title-match.md",
                    "Telemetry Architecture",
                    Sphere::Public,
                    "guides",
                    "# Telemetry Architecture\n\nHigh-level design notes for local diagnostics.",
                ),
            ],
            &filter,
        );

        let res = index.search("telemetry", &filter, None, 10);
        assert_eq!(res.total_candidates, 3);
        let ids: Vec<&str> = res.hits.iter().map(|h| h.doc_id.as_str()).collect();
        assert_eq!(
            ids,
            vec!["title-match.md", "heading-match.md", "body-only.md"]
        );
        assert!(res.hits[0].score > res.hits[1].score);
        assert!(res.hits[1].score > res.hits[2].score);
    }

    #[test]
    fn multi_term_bm25_ranks_all_term_and_rare_term_matches_higher() {
        let filter = SphereFilter::public_only();
        let index = Bm25Index::build(
            [
                doc(
                    "both-terms.md",
                    "Search Guide",
                    Sphere::Public,
                    "guides",
                    "# Search Guide\n\nConfigure offline retrieval with bm25 scoring for local docs.",
                ),
                doc(
                    "common-only.md",
                    "Setup Guide",
                    Sphere::Public,
                    "guides",
                    "# Setup Guide\n\nConfigure local configuration for local development.",
                ),
                doc(
                    "rare-only.md",
                    "Algorithm Notes",
                    Sphere::Public,
                    "guides",
                    "# Algorithm Notes\n\nUses bm25 term weighting for fast ranking.",
                ),
                doc(
                    "filler-1.md",
                    "FAQ",
                    Sphere::Public,
                    "guides",
                    "# FAQ\n\nCommon local workflow questions answered.",
                ),
                doc(
                    "filler-2.md",
                    "Changelog",
                    Sphere::Public,
                    "guides",
                    "# Changelog\n\nUpdated local CLI defaults.",
                ),
            ],
            &filter,
        );

        let res = index.search("local bm25", &filter, None, 10);
        assert_eq!(res.hits[0].doc_id, "both-terms.md");
        // Rare term "bm25" (df=2) should outrank common term "local" (df=4).
        let rare_pos = res
            .hits
            .iter()
            .position(|h| h.doc_id == "rare-only.md")
            .unwrap();
        let common_pos = res
            .hits
            .iter()
            .position(|h| h.doc_id == "common-only.md")
            .unwrap();
        assert!(
            rare_pos < common_pos,
            "rare term match should outrank common term match: {:?}",
            res.hits
                .iter()
                .map(|h| (&h.doc_id, h.score))
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn fail_closed_trust_sphere_isolation_at_build_and_query_time() {
        let docs = vec![
            doc(
                "public.md",
                "Public Docs",
                Sphere::Public,
                "guides",
                "---\nsphere: public\n---\n# Public Docs\n\nShared keyword quantum appears in public docs.",
            ),
            doc(
                "internal.md",
                "Internal Dev Secrets",
                Sphere::InternalDev,
                "guides",
                "---\nsphere: internal-dev\n---\n# Internal Dev Secrets\n\nShared keyword quantum and internalonlytoken.",
            ),
            doc(
                "enclave.md",
                "Operator Enclave Vault",
                Sphere::OperatorEnclave,
                "guides",
                "---\nsphere: operator-enclave\n---\n# Operator Enclave Vault\n\nShared keyword quantum and enclaveonlytoken.",
            ),
            doc(
                "spoofed-sphere.md",
                "Spoofed Public Claim",
                Sphere::Public, // caller mistakenly labels as Public, frontmatter says operator-enclave
                "guides",
                "---\nsphere: operator-enclave\n---\n# Spoofed\n\nSecret spoofedtoken must never leak.",
            ),
            doc(
                "unknown-sphere.md",
                "Unknown Sphere",
                Sphere::Public,
                "guides",
                "---\nsphere: top-secret\n---\n# Unknown\n\nUnknown unknowntoken must fail closed.",
            ),
            doc(
                "malformed-fm.md",
                "Malformed Frontmatter",
                Sphere::Public,
                "guides",
                "---\nsphere: [unclosed\n---\n# Malformed\n\nMalformed malformedtoken must fail closed.",
            ),
        ];

        // 1. Public-only build: only `public.md` is indexed at all.
        let public_filter = SphereFilter::public_only();
        let public_index = Bm25Index::build(docs.clone(), &public_filter);
        assert_eq!(public_index.len(), 1);
        assert_eq!(
            public_index
                .search("quantum", &public_filter, None, 10)
                .hits
                .iter()
                .map(|h| h.doc_id.as_str())
                .collect::<Vec<_>>(),
            vec!["public.md"]
        );
        assert!(
            public_index
                .search("internalonlytoken", &public_filter, None, 10)
                .hits
                .is_empty()
        );
        assert!(
            public_index
                .search("enclaveonlytoken", &public_filter, None, 10)
                .hits
                .is_empty()
        );
        assert!(
            public_index
                .search("spoofedtoken", &public_filter, None, 10)
                .hits
                .is_empty()
        );
        assert!(
            public_index
                .search("unknowntoken", &public_filter, None, 10)
                .hits
                .is_empty()
        );
        assert!(
            public_index
                .search("malformedtoken", &public_filter, None, 10)
                .hits
                .is_empty()
        );

        // 2. Enclave build indexes public + internal + enclave + spoofed (as enclave),
        //    still rejects unknown/malformed frontmatter.
        let enclave_filter = SphereFilter::for_sphere(Sphere::OperatorEnclave);
        let enclave_index = Bm25Index::build(docs, &enclave_filter);
        assert_eq!(enclave_index.len(), 4);
        assert!(
            enclave_index
                .search("unknowntoken", &enclave_filter, None, 10)
                .hits
                .is_empty()
        );
        assert!(
            enclave_index
                .search("malformedtoken", &enclave_filter, None, 10)
                .hits
                .is_empty()
        );

        // 3. Query-time enforcement: querying the enclave index with a public or
        //    internal-dev filter MUST still drop higher-sphere documents.
        let queried_public = enclave_index.search("quantum", &public_filter, None, 10);
        assert_eq!(
            queried_public
                .hits
                .iter()
                .map(|h| h.doc_id.as_str())
                .collect::<Vec<_>>(),
            vec!["public.md"]
        );
        assert!(
            enclave_index
                .search("spoofedtoken", &public_filter, None, 10)
                .hits
                .is_empty()
        );

        let internal_filter = SphereFilter::for_sphere(Sphere::InternalDev);
        let queried_internal = enclave_index.search("quantum", &internal_filter, None, 10);
        let internal_ids: BTreeSet<&str> = queried_internal
            .hits
            .iter()
            .map(|h| h.doc_id.as_str())
            .collect();
        assert_eq!(internal_ids, BTreeSet::from(["public.md", "internal.md"]));
        assert!(
            enclave_index
                .search("enclaveonlytoken", &internal_filter, None, 10)
                .hits
                .is_empty()
        );
    }

    #[test]
    fn snippet_highlighting_escapes_html_preserves_unicode_and_strips_frontmatter() {
        let filter = SphereFilter::public_only();
        let long_prefix = "Introduction sentence with plenty of filler words to push the matched passage beyond the leading window boundary. ".repeat(4);
        let markdown = format!(
            "---\ntitle: Security & Encoding\nsphere: public\norder: 10\n---\n# Security & Encoding\n\n{long_prefix}Always escape `<script>alert(1)</script>` & keep Résumé Café BM25 snippets clean — zero XSS!"
        );
        let index = Bm25Index::build(
            [doc(
                "security.md",
                "Security & Encoding",
                Sphere::Public,
                "guides",
                &markdown,
            )],
            &filter,
        );

        // Frontmatter keys ("order", "sphere") must not leak into indexed body.
        assert!(index.search("sphere", &filter, None, 10).hits.is_empty());

        let res = index.search("bm25 xss", &filter, None, 10);
        assert_eq!(res.hits.len(), 1);
        let hit = &res.hits[0];
        assert!(hit.snippet.contains("BM25"), "snippet: {}", hit.snippet);
        assert!(
            hit.snippet.starts_with("… "),
            "expected leading ellipsis: {}",
            hit.snippet
        );
        assert!(
            hit.highlighted_snippet.contains("<mark>BM25</mark>"),
            "highlighted: {}",
            hit.highlighted_snippet
        );
        assert!(
            hit.highlighted_snippet.contains("<mark>XSS</mark>"),
            "highlighted: {}",
            hit.highlighted_snippet
        );
        assert!(
            !hit.highlighted_snippet.contains("<script>"),
            "raw script tag leaked: {}",
            hit.highlighted_snippet
        );
        assert!(
            hit.highlighted_snippet.contains("&lt;script&gt;"),
            "inline code angle brackets must be HTML-escaped: {}",
            hit.highlighted_snippet
        );
        assert!(
            hit.highlighted_snippet.contains("&amp;"),
            "ampersand must be HTML-escaped: {}",
            hit.highlighted_snippet
        );
        assert!(
            !hit.raw_passage.starts_with('…') && !hit.raw_passage.ends_with('…'),
            "raw passage should not carry ellipsis: {}",
            hit.raw_passage
        );
    }

    #[test]
    fn bm25_formula_matches_k1_1_2_and_b_0_75() {
        // Two single-field docs (titles distinct from query) so only body BM25 contributes.
        let filter = SphereFilter::public_only();
        let index = Bm25Index::build(
            [
                doc(
                    "short.md",
                    "Alpha",
                    Sphere::Public,
                    "guides",
                    "rust guide", // body len = 2, tf("rust") = 1
                ),
                doc(
                    "long.md",
                    "Beta",
                    Sphere::Public,
                    "guides",
                    "rust guide with many extra filler words here", // body len = 8, tf("rust") = 1
                ),
            ],
            &filter,
        );

        // N = 2, df("rust") = 2, avg_body_len = 5.0
        let expected_idf = (1.0_f64 + (2.0 - 2.0 + 0.5) / (2.0 + 0.5)).ln();
        let norm_short = 1.0 - BM25_B + BM25_B * (2.0 / 5.0);
        let expected_short =
            (expected_idf * (1.0 * (BM25_K1 + 1.0)) / (1.0 + BM25_K1 * norm_short)) as f32;
        let norm_long = 1.0 - BM25_B + BM25_B * (8.0 / 5.0);
        let expected_long =
            (expected_idf * (1.0 * (BM25_K1 + 1.0)) / (1.0 + BM25_K1 * norm_long)) as f32;

        let res = index.search("rust", &filter, None, 10);
        assert_eq!(res.hits.len(), 2);
        assert_eq!(res.hits[0].doc_id, "short.md");
        assert_eq!(res.hits[1].doc_id, "long.md");
        assert!(
            (res.hits[0].score - expected_short).abs() < 1e-5,
            "got {}, expected {}",
            res.hits[0].score,
            expected_short
        );
        assert!(
            (res.hits[1].score - expected_long).abs() < 1e-5,
            "got {}, expected {}",
            res.hits[1].score,
            expected_long
        );
    }

    #[test]
    fn corpus_filter_and_limit_and_empty_queries_behave_cleanly() {
        let filter = SphereFilter::public_only();
        let index = Bm25Index::build(
            [
                doc(
                    "a.md",
                    "Alpha",
                    Sphere::Public,
                    "guides",
                    "# Alpha\n\nRust search guide.",
                ),
                doc(
                    "b.md",
                    "Beta",
                    Sphere::Public,
                    "api",
                    "# Beta\n\nRust API endpoint.",
                ),
            ],
            &filter,
        );

        assert_eq!(index.search("rust", &filter, None, 10).hits.len(), 2);
        let guides_only = index.search("rust", &filter, Some("guides"), 10);
        assert_eq!(guides_only.hits.len(), 1);
        assert_eq!(guides_only.hits[0].doc_id, "a.md");

        let limited = index.search("rust", &filter, None, 1);
        assert_eq!(limited.hits.len(), 1);
        assert_eq!(limited.total_candidates, 2);

        let zero_limit = index.search("rust", &filter, None, 0);
        assert!(zero_limit.hits.is_empty());
        assert_eq!(zero_limit.total_candidates, 2);

        assert!(
            index
                .search("   --- ???  ", &filter, None, 10)
                .hits
                .is_empty()
        );
        assert!(
            index
                .search("rust", &filter, Some("missing-corpus"), 10)
                .hits
                .is_empty()
        );
    }
}

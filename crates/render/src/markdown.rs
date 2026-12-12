//! Markdown -> HTML pipeline. Mirrors the pattern used by the existing
//! Enscrive developer-portal docs renderer (pulldown-cmark + ammonia).

use crate::sphere::Sphere;
use gray_matter::engine::YAML;
use gray_matter::{Matter, Pod};
use pulldown_cmark::{CowStr, Event, HeadingLevel, Options, Parser, Tag, TagEnd, html};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};

/// Output of rendering a single markdown document.
pub struct RenderedMarkdown {
    pub html: String,
    pub frontmatter: Frontmatter,
    pub anchors: Vec<HeadingAnchor>,
    /// Plain text of the document's first `# heading` if present. Stripped
    /// from `html` so callers can render the title once (template-driven)
    /// without it being duplicated by the markdown body.
    pub leading_h1: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq, Eq)]
pub struct Frontmatter {
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub order: Option<i32>,
    #[serde(default)]
    pub draft: Option<bool>,
    /// Trust visibility sphere (`public` | `internal-dev` | `operator-enclave`).
    /// Backwards-compatible: docs without `sphere` default to `Sphere::Public`.
    #[serde(default)]
    pub sphere: Sphere,
    /// Optional RBAC capabilities required to view this document
    /// (e.g. `["docs:read", "ops:enclave"]`).
    #[serde(default)]
    pub required_capabilities: Vec<String>,
    /// Fail-closed guard populated when frontmatter YAML is malformed or
    /// declares an unrecognized `sphere` / invalid capability field.
    /// Any document with `sphere_error.is_some()` is rejected by all sphere filters.
    #[serde(skip)]
    pub sphere_error: Option<String>,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct HeadingAnchor {
    pub level: u32,
    pub text: String,
    pub slug: String,
}

/// Parse only the YAML frontmatter of a markdown document without running the
/// HTML renderer. Enforces fail-closed parsing for `sphere` and
/// `required_capabilities`.
pub fn parse_frontmatter(raw: &str) -> Frontmatter {
    split_frontmatter(raw).0
}

/// Split YAML frontmatter from body content, parsing each frontmatter field
/// individually so an invalid non-security field (such as `order`) can never
/// wipe out `sphere` or `required_capabilities` and fail open to `public`.
pub(crate) fn split_frontmatter(raw: &str) -> (Frontmatter, String) {
    let matter = Matter::<YAML>::new();
    let parsed = matter.parse(raw);
    let body = parsed.content;

    let has_non_comment_matter = parsed.matter.lines().any(|line| {
        let trimmed = line.trim();
        !trimmed.is_empty() && !trimmed.starts_with('#')
    });

    let frontmatter = match parsed.data {
        None | Some(Pod::Null) => {
            // Distinguish genuinely absent/empty/comment-only frontmatter from
            // malformed YAML frontmatter that gray_matter could not parse
            // (gray_matter yields None or Some(Pod::Null) while keeping parsed.matter).
            if has_non_comment_matter {
                Frontmatter {
                    sphere: Sphere::OperatorEnclave,
                    sphere_error: Some("malformed YAML frontmatter (fail-closed)".to_string()),
                    ..Default::default()
                }
            } else {
                Frontmatter::default()
            }
        }
        Some(Pod::Hash(map)) => extract_frontmatter_fields(&map),
        Some(_) => Frontmatter {
            sphere: Sphere::OperatorEnclave,
            sphere_error: Some("frontmatter root must be a YAML mapping (fail-closed)".to_string()),
            ..Default::default()
        },
    };

    (frontmatter, body)
}

fn extract_frontmatter_fields(map: &HashMap<String, Pod>) -> Frontmatter {
    let mut fm = Frontmatter::default();

    if let Some(Pod::String(s)) = map.get("title") {
        fm.title = Some(s.clone());
    }
    if let Some(Pod::String(s)) = map.get("description") {
        fm.description = Some(s.clone());
    }
    if let Some(Pod::Integer(i)) = map.get("order") {
        fm.order = i32::try_from(*i).ok();
    }
    if let Some(Pod::Boolean(b)) = map.get("draft") {
        fm.draft = Some(*b);
    }

    match map.get("sphere") {
        None | Some(Pod::Null) => {
            fm.sphere = Sphere::Public;
        }
        Some(Pod::String(raw_sphere)) => match Sphere::parse(raw_sphere) {
            Ok(sphere) => fm.sphere = sphere,
            Err(err) => {
                fm.sphere = Sphere::OperatorEnclave;
                fm.sphere_error = Some(err);
            }
        },
        Some(_) => {
            fm.sphere = Sphere::OperatorEnclave;
            fm.sphere_error = Some(
                "frontmatter `sphere` must be a string (public | internal-dev | operator-enclave)"
                    .to_string(),
            );
        }
    }

    match map.get("required_capabilities") {
        None | Some(Pod::Null) => {}
        Some(Pod::Array(items)) => {
            let mut caps = Vec::with_capacity(items.len());
            for item in items {
                match item {
                    Pod::String(s) => {
                        let trimmed = s.trim();
                        if !trimmed.is_empty() && !caps.iter().any(|existing| existing == trimmed) {
                            caps.push(trimmed.to_string());
                        }
                    }
                    _ => {
                        fm.sphere = Sphere::OperatorEnclave;
                        fm.sphere_error.get_or_insert_with(|| {
                            "frontmatter `required_capabilities` entries must be strings"
                                .to_string()
                        });
                    }
                }
            }
            fm.required_capabilities = caps;
        }
        Some(Pod::String(single)) => {
            let trimmed = single.trim();
            if !trimmed.is_empty() {
                fm.required_capabilities.push(trimmed.to_string());
            }
        }
        Some(_) => {
            fm.sphere = Sphere::OperatorEnclave;
            fm.sphere_error.get_or_insert_with(|| {
                "frontmatter `required_capabilities` must be a list of capability strings"
                    .to_string()
            });
        }
    }

    fm
}

/// Parse the frontmatter (if any), render the markdown body to sanitized
/// HTML with deterministic, collision-safe heading `id="..."` attributes,
/// and collect matching anchors for h2/h3/h4 headings (used to build a TOC).
pub fn render_markdown(raw: &str) -> RenderedMarkdown {
    let (frontmatter, body) = split_frontmatter(raw);

    let mut options = Options::empty();
    options.insert(Options::ENABLE_TABLES);
    options.insert(Options::ENABLE_FOOTNOTES);
    options.insert(Options::ENABLE_STRIKETHROUGH);
    options.insert(Options::ENABLE_TASKLISTS);
    options.insert(Options::ENABLE_HEADING_ATTRIBUTES);

    let parser = Parser::new_ext(&body, options);
    let (events, anchors) = rewrite_headings_and_collect_anchors(parser);

    let mut html_out = String::new();
    html::push_html(&mut html_out, events.into_iter());

    let sanitized = ammonia::Builder::default()
        .add_tags(["pre", "code"])
        .add_generic_attributes(["id", "class"])
        .clean(&html_out)
        .to_string();

    let (html, leading_h1) = strip_leading_h1(&sanitized);

    RenderedMarkdown {
        html,
        frontmatter,
        anchors,
        leading_h1,
    }
}

fn level_to_u32(level: HeadingLevel) -> u32 {
    match level {
        HeadingLevel::H1 => 1,
        HeadingLevel::H2 => 2,
        HeadingLevel::H3 => 3,
        HeadingLevel::H4 => 4,
        HeadingLevel::H5 => 5,
        HeadingLevel::H6 => 6,
    }
}

/// Allocate a deterministic, collision-safe slug against `used`.
/// First occurrence gets `base`; collisions get `base-2`, `base-3`, etc.,
/// skipping any slug already claimed by an earlier heading (for example,
/// `## Setup`, `## Setup 2`, `## Setup` → `setup`, `setup-2`, `setup-3`).
fn allocate_unique_slug(base: &str, used: &mut HashSet<String>) -> String {
    if used.insert(base.to_string()) {
        return base.to_string();
    }
    let mut suffix: usize = 2;
    loop {
        let candidate = format!("{base}-{suffix}");
        if used.insert(candidate.clone()) {
            return candidate;
        }
        suffix += 1;
    }
}

/// Single-pass pulldown-cmark event rewriter that injects collision-safe
/// `id="..."` attributes onto all rendered non-H1 headings (`h2`..`h6`) and
/// records matching [`HeadingAnchor`] entries for TOC levels (`h2`, `h3`, `h4`).
///
/// Running both in one pass guarantees every TOC `#slug` link matches an exact
/// `id="slug"` attribute in the rendered HTML.
fn rewrite_headings_and_collect_anchors<'a, I>(events: I) -> (Vec<Event<'a>>, Vec<HeadingAnchor>)
where
    I: Iterator<Item = Event<'a>>,
{
    let mut out = Vec::new();
    let mut anchors = Vec::new();
    let mut used_slugs: HashSet<String> = HashSet::new();

    let mut pending_heading: Option<(u32, Vec<Event<'a>>, String)> = None;

    for event in events {
        match event {
            Event::Start(Tag::Heading {
                level,
                id,
                classes,
                attrs,
            }) => {
                let lvl = level_to_u32(level);
                if lvl >= 2 {
                    pending_heading = Some((
                        lvl,
                        vec![Event::Start(Tag::Heading {
                            level,
                            id,
                            classes,
                            attrs,
                        })],
                        String::new(),
                    ));
                } else {
                    out.push(Event::Start(Tag::Heading {
                        level,
                        id,
                        classes,
                        attrs,
                    }));
                }
            }
            Event::End(TagEnd::Heading(level)) => {
                if let Some((lvl, mut heading_events, raw_text)) = pending_heading.take() {
                    let text = raw_text.trim().to_string();
                    if !text.is_empty() {
                        let explicit_base = match heading_events.first() {
                            Some(Event::Start(Tag::Heading {
                                id: Some(raw_id), ..
                            })) => {
                                let cleaned = slug::slugify(raw_id.as_ref());
                                (!cleaned.is_empty()).then_some(cleaned)
                            }
                            _ => None,
                        };
                        let base = explicit_base.unwrap_or_else(|| {
                            let s = slug::slugify(&text);
                            if s.is_empty() {
                                "section".to_string()
                            } else {
                                s
                            }
                        });
                        let unique_slug = allocate_unique_slug(&base, &mut used_slugs);

                        if let Some(Event::Start(Tag::Heading { id, .. })) =
                            heading_events.first_mut()
                        {
                            *id = Some(CowStr::from(unique_slug.clone()));
                        }

                        if matches!(lvl, 2..=4) {
                            anchors.push(HeadingAnchor {
                                level: lvl,
                                text,
                                slug: unique_slug,
                            });
                        }
                    }
                    heading_events.push(Event::End(TagEnd::Heading(level)));
                    out.extend(heading_events);
                } else {
                    out.push(Event::End(TagEnd::Heading(level)));
                }
            }
            other => {
                if let Some((_, ref mut heading_events, ref mut raw_text)) = pending_heading {
                    match &other {
                        Event::Text(t) | Event::Code(t) => raw_text.push_str(t),
                        Event::SoftBreak | Event::HardBreak => raw_text.push(' '),
                        _ => {}
                    }
                    heading_events.push(other);
                } else {
                    out.push(other);
                }
            }
        }
    }

    // Flush any unterminated heading defensively (cannot happen on valid pulldown-cmark streams).
    if let Some((_, heading_events, _)) = pending_heading {
        out.extend(heading_events);
    }

    (out, anchors)
}

/// Detect a leading `<h1>...</h1>` in rendered HTML, strip it, and return
/// its plain-text content. Skips leading whitespace; tolerates attributes
/// on the h1 (as long as the start tag is `<h1` followed by `>` or
/// whitespace). Returns the original html unchanged when no leading h1 is
/// present.
fn strip_leading_h1(html: &str) -> (String, Option<String>) {
    let trimmed = html.trim_start();
    let leading_ws = html.len() - trimmed.len();
    if !trimmed.starts_with("<h1") {
        return (html.to_string(), None);
    }
    let after_h1 = match trimmed.find('>') {
        Some(i) => &trimmed[i + 1..],
        None => return (html.to_string(), None),
    };
    let close_idx = match after_h1.find("</h1>") {
        Some(i) => i,
        None => return (html.to_string(), None),
    };
    let inner_html = &after_h1[..close_idx];
    let plain_text = strip_inline_tags(inner_html).trim().to_string();
    if plain_text.is_empty() {
        return (html.to_string(), None);
    }
    let after_close_offset =
        leading_ws + (trimmed.len() - after_h1.len()) + close_idx + "</h1>".len();
    let remainder = html[after_close_offset..].trim_start_matches('\n');
    (remainder.to_string(), Some(plain_text))
}

/// Plain-text extractor: drops everything between `<` and `>`. Adequate
/// for h1 inner content, which after ammonia sanitization only contains
/// well-formed inline tags.
fn strip_inline_tags(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut in_tag = false;
    for ch in s.chars() {
        match ch {
            '<' => in_tag = true,
            '>' => in_tag = false,
            c if !in_tag => out.push(c),
            _ => {}
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::templates::render_anchor_list;

    #[test]
    fn renders_basic_markdown() {
        let r = render_markdown("# Hello\n\nworld");
        assert_eq!(r.leading_h1.as_deref(), Some("Hello"));
        assert!(r.html.contains("<p>world</p>"));
    }

    #[test]
    fn parses_frontmatter() {
        let r = render_markdown("---\ntitle: Hi\norder: 5\n---\n# body\n");
        assert_eq!(r.frontmatter.title.as_deref(), Some("Hi"));
        assert_eq!(r.frontmatter.order, Some(5));
        assert_eq!(r.frontmatter.sphere, Sphere::Public);
        assert!(r.frontmatter.required_capabilities.is_empty());
        assert_eq!(r.frontmatter.sphere_error, None);
        assert_eq!(r.leading_h1.as_deref(), Some("body"));
    }

    #[test]
    fn collects_anchors_and_injects_matching_ids_for_h2_h3_h4() {
        let md = "\
# Title

## Section A

body

### Sub Detail

detail

#### Deep Option

deep

## Section B

more
";
        let r = render_markdown(md);
        assert_eq!(r.anchors.len(), 4);
        assert_eq!(r.anchors[0].slug, "section-a");
        assert_eq!(r.anchors[1].slug, "sub-detail");
        assert_eq!(r.anchors[2].slug, "deep-option");
        assert_eq!(r.anchors[3].slug, "section-b");

        let toc_html = render_anchor_list(&r.anchors);
        for anchor in &r.anchors {
            let expected_toc_href = format!("href=\"#{}\"", anchor.slug);
            let expected_heading_tag = format!("<h{} id=\"{}\">", anchor.level, anchor.slug);
            assert!(
                toc_html.contains(&expected_toc_href),
                "TOC missing {expected_toc_href}: {toc_html}"
            );
            assert!(
                r.html.contains(&expected_heading_tag),
                "HTML missing {expected_heading_tag}: {}",
                r.html
            );
        }
    }

    #[test]
    fn deduplicates_duplicate_headings_consistently_between_toc_and_html() {
        let md = "\
# Guide

## Setup

first

### Setup

second

## Setup

third

#### Setup

fourth
";
        let r = render_markdown(md);
        let slugs: Vec<&str> = r.anchors.iter().map(|a| a.slug.as_str()).collect();
        assert_eq!(slugs, vec!["setup", "setup-2", "setup-3", "setup-4"]);

        let toc_html = render_anchor_list(&r.anchors);
        for anchor in &r.anchors {
            assert!(
                toc_html.contains(&format!("href=\"#{}\"", anchor.slug)),
                "TOC link missing for {}: {toc_html}",
                anchor.slug
            );
            let expected = format!("<h{} id=\"{}\">", anchor.level, anchor.slug);
            assert_eq!(
                r.html.matches(&expected).count(),
                1,
                "expected exactly one {expected} in HTML: {}",
                r.html
            );
        }
    }

    #[test]
    fn avoids_collision_with_preexisting_numbered_heading_slug() {
        let md = "## API\n\n## API 2\n\n## API\n";
        let r = render_markdown(md);
        let slugs: Vec<&str> = r.anchors.iter().map(|a| a.slug.as_str()).collect();
        assert_eq!(slugs, vec!["api", "api-2", "api-3"]);
        assert!(r.html.contains("<h2 id=\"api\">API</h2>"));
        assert!(r.html.contains("<h2 id=\"api-2\">API 2</h2>"));
        assert!(r.html.contains("<h2 id=\"api-3\">API</h2>"));
    }

    #[test]
    fn heading_with_inline_code_emphasis_and_links_matches_toc_anchor() {
        let md = "\
## Using `enscrive-docs` with **Rust** & _Markdown_

### [Enscrive Docs](https://docs.enscrive.io) + `search`
";
        let r = render_markdown(md);
        assert_eq!(r.anchors.len(), 2);
        assert_eq!(r.anchors[0].slug, "using-enscrive-docs-with-rust-markdown");
        assert_eq!(r.anchors[1].slug, "enscrive-docs-search");

        for anchor in &r.anchors {
            let expected = format!("<h{} id=\"{}\">", anchor.level, anchor.slug);
            assert!(
                r.html.contains(&expected),
                "HTML missing {expected}: {}",
                r.html
            );
        }
        assert!(r.html.contains("<code>enscrive-docs</code>"));
        assert!(r.html.contains("<strong>Rust</strong>"));
    }

    #[test]
    fn explicit_heading_ids_and_symbol_only_headings_stay_unique() {
        let md = "\
## Intro {#custom-anchor}

## Repeat {#custom-anchor}

## ???

## !!!
";
        let r = render_markdown(md);
        let slugs: Vec<&str> = r.anchors.iter().map(|a| a.slug.as_str()).collect();
        assert_eq!(
            slugs,
            vec!["custom-anchor", "custom-anchor-2", "section", "section-2"]
        );
        for anchor in &r.anchors {
            assert!(r.html.contains(&format!("id=\"{}\"", anchor.slug)));
        }
    }

    #[test]
    fn sanitizes_dangerous_html() {
        let r = render_markdown("<script>alert(1)</script>\n\nok");
        assert!(!r.html.contains("<script"));
        assert!(r.html.contains("ok"));
    }

    #[test]
    fn strips_leading_h1_and_returns_text() {
        let r = render_markdown("# Title Here\n\nbody paragraph");
        assert_eq!(r.leading_h1.as_deref(), Some("Title Here"));
        assert!(
            !r.html.contains("<h1>"),
            "leading h1 not stripped: {}",
            r.html
        );
        assert!(r.html.contains("body paragraph"));
    }

    #[test]
    fn keeps_subsequent_h1s() {
        let md = "# First\n\nintro\n\n# Second";
        let r = render_markdown(md);
        assert_eq!(r.leading_h1.as_deref(), Some("First"));
        assert!(r.html.contains("Second"));
        // The second h1 should still render even though the first was stripped.
        assert!(r.html.contains("<h1>"), "subsequent h1 missing: {}", r.html);
    }

    #[test]
    fn no_leading_h1_returns_none() {
        let r = render_markdown("paragraph only, no heading");
        assert_eq!(r.leading_h1, None);
        assert!(r.html.contains("paragraph only"));
    }

    #[test]
    fn frontmatter_does_not_affect_h1_stripping() {
        let r = render_markdown("---\ntitle: Frontmatter Title\n---\n# Body Title\n\nbody");
        assert_eq!(r.frontmatter.title.as_deref(), Some("Frontmatter Title"));
        assert_eq!(r.leading_h1.as_deref(), Some("Body Title"));
        assert!(!r.html.contains("<h1>"));
    }

    #[test]
    fn parses_sphere_and_required_capabilities_frontmatter() {
        let md = "\
---
title: Enclave Runbook
sphere: operator-enclave
required_capabilities:
  - docs:read
  - ops:enclave
---
# Enclave Runbook

Restricted procedures.
";
        let r = render_markdown(md);
        assert_eq!(r.frontmatter.sphere, Sphere::OperatorEnclave);
        assert_eq!(
            r.frontmatter.required_capabilities,
            vec!["docs:read".to_string(), "ops:enclave".to_string()]
        );
        assert_eq!(r.frontmatter.sphere_error, None);

        let inline = "\
---
title: Internal Dev Notes
sphere: internal-dev
required_capabilities: [\"docs:read\", \"dev:internal\"]
---
body
";
        let fm = parse_frontmatter(inline);
        assert_eq!(fm.sphere, Sphere::InternalDev);
        assert_eq!(
            fm.required_capabilities,
            vec!["docs:read".to_string(), "dev:internal".to_string()]
        );
        assert_eq!(fm.sphere_error, None);
    }

    #[test]
    fn unknown_sphere_or_malformed_frontmatter_fails_closed() {
        let unknown = "---\ntitle: Secret\nsphere: top-secret\n---\nsecret body";
        let fm = parse_frontmatter(unknown);
        assert!(fm.sphere_error.is_some());
        assert_ne!(fm.sphere, Sphere::Public);

        let malformed = "---\nsphere: [unclosed\n---\nsecret body";
        let fm_bad = parse_frontmatter(malformed);
        assert!(fm_bad.sphere_error.is_some());
        assert_ne!(fm_bad.sphere, Sphere::Public);
    }

    #[test]
    fn bad_order_field_does_not_clobber_sphere_to_public() {
        let md = "---\ntitle: Ops\norder: not-a-number\nsphere: operator-enclave\n---\nbody";
        let fm = parse_frontmatter(md);
        assert_eq!(fm.title.as_deref(), Some("Ops"));
        assert_eq!(fm.order, None);
        assert_eq!(fm.sphere, Sphere::OperatorEnclave);
        assert_eq!(fm.sphere_error, None);
    }
}

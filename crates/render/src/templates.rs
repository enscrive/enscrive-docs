//! Askama template wiring. The `.html` template files live in
//! `crates/render/templates/` and are compiled into this crate at build
//! time, so the binary ships with no template files on disk.

use crate::page::PageMeta;
use crate::sphere::Sphere;
use askama::Template;
use serde::Serialize;

#[derive(Debug, Clone, Serialize)]
pub struct NavItem {
    pub title: String,
    pub url: String,
    pub current: bool,
    pub sphere: Sphere,
    pub required_capabilities: Vec<String>,
}

impl NavItem {
    pub fn sphere_slug(&self) -> &'static str {
        self.sphere.as_str()
    }

    pub fn sphere_label(&self) -> &'static str {
        self.sphere.label()
    }
}

/// Header link back to the embedding application. Populated from the
/// `[return_to]` block in enscrive-docs.toml.
#[derive(Debug, Clone, Serialize)]
pub struct ReturnLink {
    pub url: String,
    pub label: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct PageContext {
    pub site_title: String,
    pub site_description: String,
    pub base_path: String,
    pub asset_base: String,
    pub theme_css_path: String,
    pub theme_variables: String,
    pub custom_css: String,
    pub page_title: String,
    pub page_description: String,
    pub page_html: String,
    pub page_anchors_html: String,
    pub page_sphere: Sphere,
    pub page_required_capabilities: Vec<String>,
    pub portal_sphere: Sphere,
    /// When true (internal-dev or operator-enclave portals), always render
    /// trust demark badges on the header, page bar, and index list.
    pub show_sphere_metadata: bool,
    pub nav: Vec<NavItem>,
    pub return_link: Option<ReturnLink>,
    /// Inject the dev-mode SSE reload listener. Only set true under
    /// `enscrive-docs watch`; production `serve` leaves this false.
    pub watch_mode: bool,
}

impl PageContext {
    pub fn sphere_slug(&self) -> &'static str {
        self.page_sphere.as_str()
    }

    pub fn sphere_label(&self) -> &'static str {
        self.page_sphere.label()
    }

    pub fn portal_sphere_slug(&self) -> &'static str {
        self.portal_sphere.as_str()
    }

    pub fn portal_sphere_label(&self) -> &'static str {
        self.portal_sphere.label()
    }

    /// Show the visible trust demark bar on internal/operator portals, on any
    /// non-public page, or whenever `required_capabilities` is declared.
    pub fn should_render_trust_bar(&self) -> bool {
        self.show_sphere_metadata
            || self.page_sphere != Sphere::Public
            || !self.page_required_capabilities.is_empty()
    }

    /// HTML-escaped capability badges (templates compile with `escape = "none"`).
    pub fn escaped_capabilities(&self) -> Vec<String> {
        self.page_required_capabilities
            .iter()
            .map(|c| escape_html(c))
            .collect()
    }

    /// Comma-separated, HTML-escaped capabilities for `<meta>` and `data-*` attributes.
    pub fn escaped_capabilities_csv(&self) -> String {
        self.page_required_capabilities
            .iter()
            .map(|c| escape_html(c))
            .collect::<Vec<_>>()
            .join(",")
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct IndexContext {
    pub site_title: String,
    pub site_description: String,
    pub base_path: String,
    pub asset_base: String,
    pub theme_css_path: String,
    pub theme_variables: String,
    pub custom_css: String,
    pub portal_sphere: Sphere,
    pub show_sphere_metadata: bool,
    pub nav: Vec<NavItem>,
    pub return_link: Option<ReturnLink>,
    pub watch_mode: bool,
}

impl IndexContext {
    pub fn portal_sphere_slug(&self) -> &'static str {
        self.portal_sphere.as_str()
    }

    pub fn portal_sphere_label(&self) -> &'static str {
        self.portal_sphere.label()
    }
}

#[derive(Template)]
#[template(path = "page.html", escape = "none")]
struct PageTemplate<'a> {
    ctx: &'a PageContext,
}

#[derive(Template)]
#[template(path = "index.html", escape = "none")]
struct IndexTemplate<'a> {
    ctx: &'a IndexContext,
}

pub fn render_page(ctx: &PageContext) -> Result<String, askama::Error> {
    PageTemplate { ctx }.render()
}

pub fn render_index(ctx: &IndexContext) -> Result<String, askama::Error> {
    IndexTemplate { ctx }.render()
}

/// Build a nav-sidebar entry list from page metadata. Sorted by frontmatter
/// `order` (ascending) then by title; ties broken by slug.
pub fn build_nav(pages: &[PageMeta], base_path: &str, current_slug: Option<&str>) -> Vec<NavItem> {
    let mut sorted: Vec<&PageMeta> = pages.iter().collect();
    sorted.sort_by(|a, b| {
        a.order
            .cmp(&b.order)
            .then_with(|| a.title.cmp(&b.title))
            .then_with(|| a.slug.cmp(&b.slug))
    });
    sorted
        .into_iter()
        .map(|m| NavItem {
            title: m.title.clone(),
            url: m.url(base_path),
            current: current_slug == Some(m.slug.as_str()),
            sphere: m.sphere,
            required_capabilities: m.required_capabilities.clone(),
        })
        .collect()
}

/// Render a simple table-of-contents `<ul>` for h2/h3/h4 anchors.
pub fn render_anchor_list(anchors: &[crate::markdown::HeadingAnchor]) -> String {
    if anchors.is_empty() {
        return String::new();
    }
    let mut out = String::from("<ul class=\"toc\">");
    for a in anchors {
        out.push_str(&format!(
            "<li class=\"toc-l{lvl}\"><a href=\"#{slug}\">{text}</a></li>",
            lvl = a.level,
            slug = ammonia::clean(&a.slug),
            text = ammonia::clean(&a.text),
        ));
    }
    out.push_str("</ul>");
    out
}

fn escape_html(raw: &str) -> String {
    let mut escaped = String::with_capacity(raw.len());
    for ch in raw.chars() {
        match ch {
            '&' => escaped.push_str("&amp;"),
            '<' => escaped.push_str("&lt;"),
            '>' => escaped.push_str("&gt;"),
            '"' => escaped.push_str("&quot;"),
            '\'' => escaped.push_str("&#39;"),
            other => escaped.push(other),
        }
    }
    escaped
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::markdown::render_markdown;

    fn base_index_ctx(return_link: Option<ReturnLink>) -> IndexContext {
        IndexContext {
            site_title: "Docs".into(),
            site_description: "Description".into(),
            base_path: "".into(),
            asset_base: "/_assets".into(),
            theme_css_path: "themes/neutral/style.css".into(),
            theme_variables: String::new(),
            custom_css: String::new(),
            portal_sphere: Sphere::Public,
            show_sphere_metadata: false,
            nav: vec![],
            return_link,
            watch_mode: false,
        }
    }

    fn base_page_ctx() -> PageContext {
        PageContext {
            site_title: "Docs".into(),
            site_description: "Description".into(),
            base_path: "".into(),
            asset_base: "/_assets".into(),
            theme_css_path: "themes/neutral/style.css".into(),
            theme_variables: String::new(),
            custom_css: String::new(),
            page_title: "Page".into(),
            page_description: "Page desc".into(),
            page_html: "<p>hello</p>".into(),
            page_anchors_html: String::new(),
            page_sphere: Sphere::Public,
            page_required_capabilities: vec![],
            portal_sphere: Sphere::Public,
            show_sphere_metadata: false,
            nav: vec![],
            return_link: None,
            watch_mode: false,
        }
    }

    #[test]
    fn index_renders_return_link_when_present() {
        let ctx = base_index_ctx(Some(ReturnLink {
            url: "https://app.example.com".into(),
            label: "Back to MyApp".into(),
        }));
        let html = render_index(&ctx).expect("render");
        assert!(
            html.contains("ed-return-link"),
            "link class missing: {html}"
        );
        assert!(
            html.contains("https://app.example.com"),
            "href missing: {html}"
        );
        assert!(html.contains("Back to MyApp"), "label missing: {html}");
    }

    #[test]
    fn index_omits_return_link_when_absent() {
        let html = render_index(&base_index_ctx(None)).expect("render");
        assert!(
            !html.contains("ed-return-link"),
            "link unexpectedly rendered"
        );
    }

    #[test]
    fn rendered_page_matches_every_toc_href_to_an_exact_heading_id() {
        let md = "\
# Enscrive Architecture

## Overview

Intro text.

### Storage

First storage section.

#### Storage

Nested storage section.

## Overview

Second overview section.
";
        let rendered = render_markdown(md);
        let anchors_html = render_anchor_list(&rendered.anchors);

        let mut ctx = base_page_ctx();
        ctx.page_title = rendered.leading_h1.unwrap_or_else(|| "Doc".into());
        ctx.page_html = rendered.html;
        ctx.page_anchors_html = anchors_html;

        let full_html = render_page(&ctx).expect("render page");
        assert_eq!(rendered.anchors.len(), 4);
        for anchor in &rendered.anchors {
            let href = format!("href=\"#{}\"", anchor.slug);
            let id_attr = format!("<h{} id=\"{}\">", anchor.level, anchor.slug);
            assert!(
                full_html.contains(&href),
                "rendered page missing TOC {href}: {full_html}"
            );
            assert!(
                full_html.contains(&id_attr),
                "rendered page missing heading {id_attr}: {full_html}"
            );
        }
    }

    #[test]
    fn internal_and_enclave_pages_preserve_sphere_badges_and_capabilities() {
        let mut ctx = base_page_ctx();
        ctx.page_title = "Enclave Runbook".into();
        ctx.page_sphere = Sphere::OperatorEnclave;
        ctx.page_required_capabilities = vec!["docs:read".into(), "ops:enclave".into()];
        ctx.portal_sphere = Sphere::OperatorEnclave;
        ctx.show_sphere_metadata = true;

        let html = render_page(&ctx).expect("render page");
        assert!(html.contains("<meta name=\"enscrive:sphere\" content=\"operator-enclave\">"));
        assert!(html.contains(
            "<meta name=\"enscrive:required-capabilities\" content=\"docs:read,ops:enclave\">"
        ));
        assert!(html.contains("data-sphere=\"operator-enclave\""));
        assert!(html.contains("data-required-capabilities=\"docs:read,ops:enclave\""));
        assert!(html.contains("ed-sphere-operator-enclave"));
        assert!(html.contains("Operator Enclave"));
        assert!(html.contains("data-capability=\"docs:read\""));
        assert!(html.contains("data-capability=\"ops:enclave\""));
    }

    #[test]
    fn capabilities_are_html_escaped_in_rendered_page() {
        let mut ctx = base_page_ctx();
        ctx.page_sphere = Sphere::InternalDev;
        ctx.page_required_capabilities = vec!["ops:\"<script>alert(1)</script>".into()];
        ctx.portal_sphere = Sphere::InternalDev;
        ctx.show_sphere_metadata = true;

        let html = render_page(&ctx).expect("render page");
        assert!(
            !html.contains("<script>alert(1)</script>"),
            "unescaped capability leaked script tag: {html}"
        );
        assert!(html.contains("&lt;script&gt;alert(1)&lt;/script&gt;"));
    }

    #[test]
    fn public_portal_keeps_plain_public_pages_clean_of_trust_bar() {
        let ctx = base_page_ctx();
        let html = render_page(&ctx).expect("render page");
        assert!(html.contains("<meta name=\"enscrive:sphere\" content=\"public\">"));
        assert!(!html.contains("ed-trust-bar"));
    }
}

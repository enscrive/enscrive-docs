//! Markdown rendering, theming, and embedded asset access for enscrive-docs.
//!
//! This crate is consumed by the CLI binary's `serve` subcommand and can be
//! embedded directly by other Rust applications that want to render markdown
//! docs without the CLI.

pub mod assets;
pub mod markdown;
pub mod page;
pub mod sphere;
pub mod templates;
pub mod theme;

pub use assets::{EmbeddedAssets, embedded_asset};
pub use markdown::{
    Frontmatter, HeadingAnchor, RenderedMarkdown, parse_frontmatter, render_markdown,
};
pub use page::{Page, PageMeta};
pub use sphere::{Sphere, SphereFilter};
pub use templates::{
    IndexContext, NavItem, PageContext, ReturnLink, build_nav, render_anchor_list, render_index,
    render_page,
};
pub use theme::{Theme, ThemeVariant};

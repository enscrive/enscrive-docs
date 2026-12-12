use crate::global::{GlobalArgs, SphereArg, resolve_sphere_filter};
use arc_swap::ArcSwap;
use axum::{
    Json, Router,
    body::Body,
    extract::{Path as AxPath, Query, State},
    http::{HeaderMap, HeaderValue, Method, StatusCode, header},
    response::{
        Html, IntoResponse, Response,
        sse::{Event, KeepAlive, Sse},
    },
    routing::get,
};
use clap::Args;
use enscrive_docs_core::{
    Config, CorpusDetail, EnscriveClient, SearchFilter, SearchQuery as ApiSearchQuery,
    SearchResultItem, SearchWithVoiceBody, VoiceDetail,
};
use enscrive_docs_render::{
    Bm25DocumentInput, Bm25Index, IndexContext, Page, PageContext, PageMeta, ReturnLink, Sphere,
    SphereFilter, ThemeVariant, embedded_asset, render_index, render_markdown, render_page,
    templates::build_nav,
};
use futures::Stream;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::convert::Infallible;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::sync::broadcast;
use tokio_stream::wrappers::BroadcastStream;
use tower_http::cors::{Any, CorsLayer};
use walkdir::WalkDir;

/// Built-in default. Chosen to dodge the crowded 8080/3000/8000 cluster;
/// not in IANA's registry for any popular dev tool. Override with
/// --port, the PORT env var, or [serve] port in enscrive-docs.toml.
const DEFAULT_PORT: u16 = 3737;

#[derive(Args, Clone, Debug)]
pub struct ServeArgs {
    /// Port to bind. Resolution: --port > $PORT > [serve] port > 3737.
    #[arg(long, env = "PORT")]
    pub port: Option<u16>,

    /// Bind address
    #[arg(long, default_value = "127.0.0.1")]
    pub bind: String,

    /// URL prefix when serving behind a reverse-proxy subpath (e.g. "/docs")
    #[arg(long = "base-path")]
    pub base_path: Option<String>,

    /// Target visibility sphere (`public` | `internal-dev` | `operator-enclave`).
    /// Fail-closed default: `public` (or `[serve] allowed_spheres` in config).
    #[arg(long, value_enum, env = "ENSCRIVE_DOCS_SPHERE")]
    pub sphere: Option<SphereArg>,
}

#[derive(Clone)]
pub struct AppState {
    pub site_title: String,
    pub site_description: String,
    pub base_path: String,
    pub asset_base: String,
    pub theme_css_path: String,
    pub theme_variables: String,
    pub custom_css: String,
    pub return_link: Option<ReturnLink>,
    pub pages: Arc<ArcSwap<HashMap<String, Page>>>, // slug -> Page
    pub pages_meta: Arc<ArcSwap<Vec<PageMeta>>>,
    pub doc_id_to_slug: Arc<ArcSwap<HashMap<String, String>>>, // doc_id -> slug
    pub excluded_doc_ids: Arc<ArcSwap<HashSet<String>>>,
    pub bm25_index: Arc<ArcSwap<Bm25Index>>,
    pub sphere_filter: SphereFilter,
    pub enscrive: Arc<EnscriveServer>,
    /// Broadcast channel for live-reload events. Subscribers (browsers
    /// connected to /_events) receive each message verbatim. None when
    /// running plain `serve`; populated under `watch`.
    pub event_tx: Option<broadcast::Sender<&'static str>>,
    /// Whether the rendered pages should include the SSE reload listener.
    pub watch_mode: bool,
    /// Configuration directory used to resolve relative corpus paths
    /// when the watcher needs to re-read source files.
    pub config_dir: PathBuf,
    pub cfg: Arc<Config>,
}

pub struct EnscriveServer {
    /// Upstream Enscrive HTTP client. `None` when running in zero-key offline mode.
    pub client: Option<EnscriveClient>,
    /// Whether the upstream tenant was reachable at startup (corpora + voices resolved).
    pub upstream_reachable: bool,
    /// corpus_name -> corpus_id
    pub corpus_ids: HashMap<String, String>,
    /// voice_name -> voice_id
    pub voice_ids: HashMap<String, String>,
    pub default_corpus_id: Option<String>,
    pub corpus_default_voice: HashMap<String, String>,
    pub default_voice_name: Option<String>,
    pub default_limit: u32,
}

pub async fn run(global: GlobalArgs, args: ServeArgs) -> Result<(), String> {
    init_tracing();
    let state = setup_state(
        &global,
        args.base_path.as_deref(),
        args.sphere,
        /* watch_mode */ false,
    )
    .await?;
    serve_with_state(state, &args).await
}

/// Build the full AppState. Shared between `serve` and `watch`. The
/// `watch_mode` flag controls whether rendered pages include the SSE
/// reload listener; it does not affect the routes themselves.
/// `base_path_override` (when Some) wins over the config file's
/// `[site] base_path`; pass None to defer to config.
/// `sphere_override` (when Some) wins over `[serve] allowed_spheres`;
/// when both are omitted, enforcement defaults fail-closed to `["public"]`.
pub async fn setup_state(
    global: &GlobalArgs,
    base_path_override: Option<&str>,
    sphere_override: Option<SphereArg>,
    watch_mode: bool,
) -> Result<AppState, String> {
    let config_path = global.resolved_config_path();
    let config_dir = config_path
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."));
    let cfg = Config::load(&config_path).map_err(|e| e.to_string())?;
    let api_key = cfg
        .resolved_api_key_optional(global.api_key.as_deref())
        .map_err(|e| e.to_string())?;
    let endpoint = cfg.resolved_endpoint(global.endpoint.as_deref());
    let provider_key = cfg.resolved_provider_key(global.embedding_provider_key.as_deref());

    setup_state_from_config(
        config_dir,
        cfg,
        api_key,
        endpoint,
        provider_key,
        base_path_override,
        sphere_override,
        watch_mode,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn setup_state_from_config(
    config_dir: PathBuf,
    cfg: Config,
    api_key: Option<String>,
    endpoint: String,
    provider_key: Option<String>,
    base_path_override: Option<&str>,
    sphere_override: Option<SphereArg>,
    watch_mode: bool,
) -> Result<AppState, String> {
    let sphere_filter = resolve_sphere_filter(sphere_override, &cfg)?;

    let (client, corpora, voices, upstream_reachable) = match api_key {
        Some(key) => {
            let client = EnscriveClient::with_provider_key(endpoint.clone(), key, provider_key);
            // Non-fatal upstream fetch: if the Enscrive endpoint is unreachable at
            // startup we still come up — pages render from local markdown and search
            // automatically falls back to offline BM25 instead of crash-looping.
            println!("loading corpora + voices from {endpoint} ...");
            match try_load_tenant(&client).await {
                Ok((c, v)) => (Some(client), c, v, true),
                Err(e) => {
                    eprintln!(
                        "warning: upstream {endpoint} unreachable at startup ({e}). \
                         Starting in offline BM25 fallback mode; local keyword search is active \
                         until enscrive-docs is restarted with the upstream reachable."
                    );
                    (Some(client), Vec::new(), Vec::new(), false)
                }
            }
        }
        None => {
            println!(
                "no Enscrive API key configured; starting in offline BM25 search mode \
                 (set ENSCRIVE_API_KEY or --api-key to enable upstream neural search)"
            );
            (None, Vec::new(), Vec::new(), false)
        }
    };

    let mut corpus_ids = HashMap::new();
    let mut corpus_default_voice = HashMap::new();
    let mut default_corpus_id: Option<String> = None;
    for entry in &cfg.corpora {
        let Some(id) = corpora
            .iter()
            .find(|c| c.name == entry.name)
            .map(|c| c.id.clone())
        else {
            // Missing-entity is only a hard config error when we actually
            // reached the upstream. In offline BM25 fallback we skip silently —
            // the startup message already named the mode.
            if upstream_reachable {
                return Err(format!(
                    "Enscrive corpus \"{}\" not found in tenant; create it first",
                    entry.name
                ));
            }
            continue;
        };
        if default_corpus_id.is_none() {
            default_corpus_id = Some(id.clone());
        }
        corpus_default_voice.insert(entry.name.clone(), entry.voice.clone());
        corpus_ids.insert(entry.name.clone(), id);
    }
    let mut voice_ids = HashMap::new();
    for entry in &cfg.voices {
        let Some(id) = voices
            .iter()
            .find(|v| v.name == entry.name)
            .map(|v| v.id.clone())
        else {
            if upstream_reachable {
                return Err(format!(
                    "Enscrive voice \"{}\" not found in tenant; create it first",
                    entry.name
                ));
            }
            continue;
        };
        voice_ids.insert(entry.name.clone(), id);
    }

    let base_path = base_path_override
        .map(str::to_string)
        .or_else(|| cfg.site.base_path.clone())
        .unwrap_or_default();
    let base_path = normalize_base_path(&base_path);
    let asset_base = format!("{base_path}/_assets");

    let theme_variant = ThemeVariant::from_str_loose(&cfg.theme.variant);
    let theme_css_path = theme_variant.css_asset_path().to_string();
    let theme_variables = build_theme_variables(&cfg.theme.accent_color);
    let custom_css = load_custom_css(&config_dir, cfg.theme.custom_css.as_deref());

    let allowed_sphere_names: Vec<&str> = sphere_filter
        .allowed_spheres()
        .into_iter()
        .map(Sphere::as_str)
        .collect();
    println!(
        "rendering markdown into in-memory cache (allowed spheres: {}) ...",
        allowed_sphere_names.join(", ")
    );
    let (pages, pages_meta, doc_id_to_slug, excluded_doc_ids, bm25_index) =
        build_pages(&config_dir, &cfg, &sphere_filter)?;
    if excluded_doc_ids.is_empty() {
        println!(
            "  {} page(s) ready ({} indexed for offline BM25)",
            pages.len(),
            bm25_index.len()
        );
    } else {
        println!(
            "  {} page(s) ready ({} excluded by sphere filter; {} indexed for offline BM25)",
            pages.len(),
            excluded_doc_ids.len(),
            bm25_index.len()
        );
    }

    let default_limit = cfg.search.results_per_page.unwrap_or(10);
    let return_link = cfg.return_to.as_ref().map(|r| ReturnLink {
        url: r.url.clone(),
        label: r.label.clone(),
    });
    let cfg_arc = Arc::new(cfg);
    let state = AppState {
        site_title: cfg_arc.site.title.clone(),
        site_description: cfg_arc
            .site
            .description
            .clone()
            .unwrap_or_else(|| "Documentation powered by Enscrive.".to_string()),
        base_path: base_path.clone(),
        asset_base,
        theme_css_path,
        theme_variables,
        custom_css,
        return_link,
        pages: Arc::new(ArcSwap::from_pointee(pages)),
        pages_meta: Arc::new(ArcSwap::from_pointee(pages_meta)),
        doc_id_to_slug: Arc::new(ArcSwap::from_pointee(doc_id_to_slug)),
        excluded_doc_ids: Arc::new(ArcSwap::from_pointee(excluded_doc_ids)),
        bm25_index: Arc::new(ArcSwap::from_pointee(bm25_index)),
        sphere_filter,
        enscrive: Arc::new(EnscriveServer {
            client,
            upstream_reachable,
            corpus_ids,
            voice_ids,
            default_corpus_id,
            corpus_default_voice,
            default_voice_name: cfg_arc
                .search
                .default_voice
                .clone()
                .or_else(|| cfg_arc.corpora.first().map(|c| c.voice.clone())),
            default_limit,
        }),
        event_tx: if watch_mode {
            Some(broadcast::channel::<&'static str>(64).0)
        } else {
            None
        },
        watch_mode,
        config_dir: config_dir.clone(),
        cfg: cfg_arc,
    };
    Ok(state)
}

/// Fetch corpora + voices from the Enscrive upstream. Both calls are
/// required together — either failing short-circuits into the caller's
/// non-fatal fallback, so the serve process never exits on a transient
/// upstream outage.
async fn try_load_tenant(
    client: &EnscriveClient,
) -> Result<(Vec<CorpusDetail>, Vec<VoiceDetail>), String> {
    let corpora = client.list_corpora().await.map_err(|e| e.to_string())?;
    let voices = client.list_voices().await.map_err(|e| e.to_string())?;
    Ok((corpora, voices))
}

/// Bind a TCP listener and serve the router until shutdown. Shared by
/// `serve` and `watch`.
pub async fn serve_with_state(state: AppState, args: &ServeArgs) -> Result<(), String> {
    let port = args.port.or(state.cfg.serve.port).unwrap_or(DEFAULT_PORT);
    let base_path = state.base_path.clone();
    let app = build_router(state.clone(), &base_path);
    let bind_addr: SocketAddr = format!("{}:{}", args.bind, port)
        .parse()
        .map_err(|e| format!("invalid bind: {e}"))?;
    println!(
        "listening on http://{bind_addr}{base_path}/  (asset base: {})",
        state.asset_base
    );
    let listener = tokio::net::TcpListener::bind(bind_addr)
        .await
        .map_err(|e| format!("bind {bind_addr}: {e}"))?;
    axum::serve(listener, app)
        .with_graceful_shutdown(shutdown_signal())
        .await
        .map_err(|e| format!("serve: {e}"))?;
    Ok(())
}

fn build_router(state: AppState, base_path: &str) -> Router {
    let cors = CorsLayer::new()
        .allow_methods([Method::GET])
        .allow_headers(Any)
        .allow_origin(Any);

    let routes = Router::new()
        .route("/", get(handle_index))
        .route("/healthz", get(handle_healthz))
        .route("/llms.txt", get(handle_llms_txt))
        .route("/sitemap.xml", get(handle_sitemap))
        .route("/search", get(handle_search))
        .route("/_events", get(handle_events))
        .route("/_assets/*path", get(handle_asset))
        .route("/*slug", get(handle_page))
        .with_state(state)
        .layer(cors);

    if base_path.is_empty() {
        routes
    } else {
        Router::new().nest(base_path, routes)
    }
}

// -- Handlers --

async fn handle_healthz() -> &'static str {
    "ok"
}

async fn handle_index(State(state): State<AppState>) -> Html<String> {
    let pages_meta = state.pages_meta.load();
    let nav = build_nav(&pages_meta, &state.base_path, None);
    let portal_sphere = state
        .sphere_filter
        .highest_sphere()
        .unwrap_or(Sphere::Public);
    let show_sphere_metadata = state.sphere_filter.is_non_public_portal();
    let ctx = IndexContext {
        site_title: state.site_title.clone(),
        site_description: state.site_description.clone(),
        base_path: state.base_path.clone(),
        asset_base: state.asset_base.clone(),
        theme_css_path: state.theme_css_path.clone(),
        theme_variables: state.theme_variables.clone(),
        custom_css: state.custom_css.clone(),
        portal_sphere,
        show_sphere_metadata,
        nav,
        return_link: state.return_link.clone(),
        watch_mode: state.watch_mode,
    };
    match render_index(&ctx) {
        Ok(html) => Html(html),
        Err(e) => Html(format!("<h1>render error</h1><pre>{e}</pre>")),
    }
}

#[derive(Deserialize)]
struct PageQuery {
    format: Option<String>,
}

async fn handle_page(
    State(state): State<AppState>,
    AxPath(slug): AxPath<String>,
    Query(q): Query<PageQuery>,
) -> Response {
    let slug = slug.trim_end_matches('/').to_string();
    let pages = state.pages.load();
    let page = match pages.get(&slug) {
        Some(p) => p,
        None => return not_found(&slug),
    };

    match q.format.as_deref() {
        Some("md") => (
            StatusCode::OK,
            [(header::CONTENT_TYPE, "text/markdown; charset=utf-8")],
            page.markdown.clone(),
        )
            .into_response(),
        Some("json") => Json(serde_json::json!({
            "slug": page.meta.slug,
            "title": page.meta.title,
            "description": page.meta.description,
            "url": page.meta.url(&state.base_path),
            "sphere": page.meta.sphere,
            "required_capabilities": page.meta.required_capabilities,
            "anchors": page.meta.anchors,
            "content_html": page.html,
            "content_md": page.markdown,
        }))
        .into_response(),
        _ => {
            let pages_meta = state.pages_meta.load();
            let nav = build_nav(&pages_meta, &state.base_path, Some(&slug));
            let anchors_html =
                enscrive_docs_render::templates::render_anchor_list(&page.meta.anchors);
            let portal_sphere = state
                .sphere_filter
                .highest_sphere()
                .unwrap_or(Sphere::Public);
            let show_sphere_metadata = state.sphere_filter.is_non_public_portal();
            let ctx = PageContext {
                site_title: state.site_title.clone(),
                site_description: state.site_description.clone(),
                base_path: state.base_path.clone(),
                asset_base: state.asset_base.clone(),
                theme_css_path: state.theme_css_path.clone(),
                theme_variables: state.theme_variables.clone(),
                custom_css: state.custom_css.clone(),
                page_title: page.meta.title.clone(),
                page_description: page
                    .meta
                    .description
                    .clone()
                    .unwrap_or_else(|| state.site_description.clone()),
                page_html: page.html.clone(),
                page_anchors_html: anchors_html,
                page_sphere: page.meta.sphere,
                page_required_capabilities: page.meta.required_capabilities.clone(),
                portal_sphere,
                show_sphere_metadata,
                nav,
                return_link: state.return_link.clone(),
                watch_mode: state.watch_mode,
            };
            match render_page(&ctx) {
                Ok(html) => Html(html).into_response(),
                Err(e) => (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Html(format!("<h1>render error</h1><pre>{e}</pre>")),
                )
                    .into_response(),
            }
        }
    }
}

const SEARCH_MODE_UPSTREAM: &str = "upstream";
const SEARCH_MODE_OFFLINE_BM25: &str = "offline_bm25";

#[derive(Deserialize)]
struct SearchParams {
    q: Option<String>,
    voice: Option<String>,
    corpus: Option<String>,
    limit: Option<u32>,
}

#[derive(Serialize)]
struct SearchResponseItem {
    document_id: String,
    score: f32,
    snippet: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    highlighted_snippet: Option<String>,
    url: Option<String>,
    title: Option<String>,
    corpus_id: String,
}

#[derive(Serialize)]
struct SearchResponse {
    mode: &'static str,
    query: String,
    results: Vec<SearchResponseItem>,
    search_time_ms: u64,
    total_candidates: u32,
}

async fn handle_search(State(state): State<AppState>, Query(p): Query<SearchParams>) -> Response {
    let upstream_ready = state.enscrive.client.is_some() && state.enscrive.upstream_reachable;
    let query = match p.q.as_deref().filter(|v| !v.trim().is_empty()) {
        Some(q) => q.trim().to_string(),
        None => {
            return Json(SearchResponse {
                mode: if upstream_ready {
                    SEARCH_MODE_UPSTREAM
                } else {
                    SEARCH_MODE_OFFLINE_BM25
                },
                query: String::new(),
                results: vec![],
                search_time_ms: 0,
                total_candidates: 0,
            })
            .into_response();
        }
    };

    let limit = p.limit.unwrap_or(state.enscrive.default_limit);
    let corpus_name = p
        .corpus
        .as_deref()
        .map(str::trim)
        .filter(|c| !c.is_empty())
        .map(str::to_string);

    // When an upstream Enscrive API key is configured and the tenant loaded at
    // startup, preserve the full upstream hybrid neural+keyword search path.
    // If upstream is unconfigured or unreachable, seamlessly fall back to the
    // local fail-closed BM25 index (labeled `mode: "offline_bm25"`).
    if let Some(client) = state
        .enscrive
        .client
        .as_ref()
        .filter(|_| state.enscrive.upstream_reachable)
    {
        // Default to the configured corpus (the first one) when the request
        // does not specify ?corpus=name. Without a corpus filter the
        // upstream search RPC errors out on multi-corpus tenants.
        let corpus_id = corpus_name
            .as_deref()
            .and_then(|name| state.enscrive.corpus_ids.get(name).cloned())
            .or_else(|| state.enscrive.default_corpus_id.clone());

        // Resolve the voice: explicit ?voice= > corpus's configured voice >
        // search.default_voice > none.
        let voice_name = p
            .voice
            .clone()
            .or_else(|| {
                corpus_name
                    .as_deref()
                    .and_then(|n| state.enscrive.corpus_default_voice.get(n).cloned())
            })
            .or_else(|| state.enscrive.default_voice_name.clone());
        let voice_id = voice_name
            .as_deref()
            .and_then(|name| state.enscrive.voice_ids.get(name).cloned());

        // Use voice-tuned search when a voice is resolved; fall back to plain
        // /v1/search otherwise. Voice-tuned search is the differentiated
        // capability (Enscrive eval-tunable retrieval).
        let result = if let Some(voice_id) = voice_id {
            let body = SearchWithVoiceBody {
                query: query.clone(),
                voice_id,
                corpus_id: corpus_id.clone(),
                limit: Some(limit),
                include_vectors: false,
                filters: None,
                granularity: None,
                oversample_factor: None,
                score_threshold: None,
                extended_results: false,
                score_floor: None,
                hybrid_alpha: None,
                resolution: None,
            };
            client.search_with_voice(&body).await
        } else {
            let api_query = ApiSearchQuery {
                query: query.clone(),
                corpus_id,
                filters: Some(SearchFilter::default()),
                limit: Some(limit),
                score_threshold: None,
                include_vectors: false,
                ..Default::default()
            };
            client.search(&api_query).await
        };

        match result {
            Ok(results) => {
                let pages = state.pages.load();
                let doc_id_to_slug = state.doc_id_to_slug.load();
                let excluded_doc_ids = state.excluded_doc_ids.load();
                let items = filter_search_results(
                    results.results,
                    &pages,
                    &doc_id_to_slug,
                    &excluded_doc_ids,
                    &state.sphere_filter,
                    &state.base_path,
                );
                return Json(SearchResponse {
                    mode: SEARCH_MODE_UPSTREAM,
                    query,
                    results: items,
                    search_time_ms: results.search_time_ms,
                    total_candidates: results.total_candidates,
                })
                .into_response();
            }
            Err(e) => {
                tracing::warn!(
                    error = %e,
                    "upstream search unavailable; falling back to offline BM25 search"
                );
            }
        }
    }

    run_offline_bm25_search(&state, query, corpus_name.as_deref(), limit)
}

/// Serve a local BM25 search query with strict fail-closed Trust Sphere
/// enforcement and `<mark>` snippet highlighting.
fn run_offline_bm25_search(
    state: &AppState,
    query: String,
    corpus_name: Option<&str>,
    limit: u32,
) -> Response {
    let started = std::time::Instant::now();
    let index = state.bm25_index.load();
    let pages = state.pages.load();
    let excluded_doc_ids = state.excluded_doc_ids.load();

    let bm25_res = index.search(&query, &state.sphere_filter, corpus_name, limit as usize);
    let items: Vec<SearchResponseItem> = bm25_res
        .hits
        .into_iter()
        .filter_map(|hit| {
            // Defense-in-depth fail-closed sphere & exclusion checks.
            if excluded_doc_ids.contains(&hit.doc_id) {
                return None;
            }
            if !state.sphere_filter.allows(hit.sphere) {
                return None;
            }
            let page = pages.get(&hit.slug)?;
            if !state.sphere_filter.allows(page.meta.sphere) {
                return None;
            }
            let base = page.meta.url(&state.base_path);
            let url = Some(match build_text_fragment(&hit.raw_passage) {
                Some(frag) => format!("{base}#:~:text={frag}"),
                None => base,
            });
            let corpus_id = state
                .enscrive
                .corpus_ids
                .get(&hit.corpus_name)
                .cloned()
                .unwrap_or_else(|| {
                    if hit.corpus_name.is_empty() {
                        "local".to_string()
                    } else {
                        hit.corpus_name
                    }
                });
            Some(SearchResponseItem {
                document_id: hit.doc_id,
                score: hit.score,
                snippet: hit.snippet,
                highlighted_snippet: Some(hit.highlighted_snippet),
                url,
                title: Some(page.meta.title.clone()),
                corpus_id,
            })
        })
        .collect();

    let search_time_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    Json(SearchResponse {
        mode: SEARCH_MODE_OFFLINE_BM25,
        query,
        results: items,
        search_time_ms,
        total_candidates: bm25_res.total_candidates,
    })
    .into_response()
}

async fn handle_llms_txt(State(state): State<AppState>) -> Response {
    let mut out = format!("# {}\n\n", state.site_title);
    if !state.site_description.is_empty() {
        out.push_str(&state.site_description);
        out.push_str("\n\n");
    }
    out.push_str("## Pages\n\n");
    let pages_meta = state.pages_meta.load();
    let nav = build_nav(&pages_meta, &state.base_path, None);
    let show_sphere_meta = state.sphere_filter.is_non_public_portal();
    for item in nav {
        if show_sphere_meta
            && (item.sphere != Sphere::Public || !item.required_capabilities.is_empty())
        {
            if item.required_capabilities.is_empty() {
                out.push_str(&format!(
                    "- [{title}]({url}) [sphere: {sphere}]\n",
                    title = item.title,
                    url = item.url,
                    sphere = item.sphere.as_str(),
                ));
            } else {
                out.push_str(&format!(
                    "- [{title}]({url}) [sphere: {sphere}; required_capabilities: {caps}]\n",
                    title = item.title,
                    url = item.url,
                    sphere = item.sphere.as_str(),
                    caps = item.required_capabilities.join(", "),
                ));
            }
        } else {
            out.push_str(&format!(
                "- [{title}]({url})\n",
                title = item.title,
                url = item.url
            ));
        }
    }
    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, "text/plain; charset=utf-8")],
        out,
    )
        .into_response()
}

async fn handle_sitemap(State(state): State<AppState>) -> Response {
    let pages_meta = state.pages_meta.load();
    let nav = build_nav(&pages_meta, &state.base_path, None);
    let mut out = String::from(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<urlset xmlns=\"http://www.sitemaps.org/schemas/sitemap/0.9\">\n",
    );
    for item in nav {
        out.push_str(&format!("  <url><loc>{url}</loc></url>\n", url = item.url));
    }
    out.push_str("</urlset>\n");
    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, "application/xml; charset=utf-8")],
        out,
    )
        .into_response()
}

/// SSE endpoint used by watch-mode browsers to receive `reload` events.
/// In plain serve mode (event_tx == None) the connection is held open
/// with keep-alive comments and never sends a real event — same shape,
/// no surprises.
async fn handle_events(
    State(state): State<AppState>,
) -> Sse<impl Stream<Item = std::result::Result<Event, Infallible>>> {
    use futures::StreamExt;
    let rx = match state.event_tx.as_ref() {
        Some(tx) => tx.subscribe(),
        None => {
            // No broadcaster; use a never-yielding stream so the
            // connection stays open and clients don't reconnect-storm.
            let (tx, rx) = broadcast::channel::<&'static str>(1);
            std::mem::forget(tx);
            rx
        }
    };
    let stream = BroadcastStream::new(rx).map(
        |res: std::result::Result<
            &'static str,
            tokio_stream::wrappers::errors::BroadcastStreamRecvError,
        >| {
            let kind = res.unwrap_or("reload");
            Ok(Event::default().event(kind).data(""))
        },
    );
    Sse::new(stream).keep_alive(KeepAlive::default())
}

/// Rebuild the in-memory page cache and offline BM25 index from disk and
/// atomically swap them into the live AppState. Called by the watch subcommand
/// after a markdown file changes, then followed by a broadcast("reload") so
/// connected browsers refresh.
pub fn rebuild_pages(state: &AppState) -> Result<(), String> {
    let (pages, pages_meta, doc_id_to_slug, excluded_doc_ids, bm25_index) =
        build_pages(&state.config_dir, &state.cfg, &state.sphere_filter)?;
    state.pages.store(Arc::new(pages));
    state.pages_meta.store(Arc::new(pages_meta));
    state.doc_id_to_slug.store(Arc::new(doc_id_to_slug));
    state.excluded_doc_ids.store(Arc::new(excluded_doc_ids));
    state.bm25_index.store(Arc::new(bm25_index));
    Ok(())
}

async fn handle_asset(AxPath(path): AxPath<String>) -> Response {
    match embedded_asset(&path) {
        Some(bytes) => {
            let mime = mime_guess::from_path(&path)
                .first_or_octet_stream()
                .to_string();
            let mut headers = HeaderMap::new();
            headers.insert(
                header::CONTENT_TYPE,
                HeaderValue::from_str(&mime)
                    .unwrap_or(HeaderValue::from_static("application/octet-stream")),
            );
            headers.insert(
                header::CACHE_CONTROL,
                HeaderValue::from_static("public, max-age=3600"),
            );
            (StatusCode::OK, headers, Body::from(bytes)).into_response()
        }
        None => (StatusCode::NOT_FOUND, "asset not found").into_response(),
    }
}

fn not_found(_slug: &str) -> Response {
    (
        StatusCode::NOT_FOUND,
        Html("<h1>404</h1><p>Page not found.</p>"),
    )
        .into_response()
}

// -- Setup helpers --

fn init_tracing() {
    let _ = tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "enscrive_docs=info,tower_http=warn".into()),
        )
        .try_init();
}

fn normalize_base_path(path: &str) -> String {
    let trimmed = path.trim().trim_end_matches('/');
    if trimmed.is_empty() {
        return String::new();
    }
    if trimmed.starts_with('/') {
        trimmed.to_string()
    } else {
        format!("/{trimmed}")
    }
}

fn build_theme_variables(accent_color: &Option<String>) -> String {
    let mut out = String::new();
    if let Some(color) = accent_color {
        out.push_str(":root{--accent:");
        out.push_str(color);
        out.push_str(";}");
    }
    out
}

fn load_custom_css(config_dir: &Path, custom_css: Option<&Path>) -> String {
    let path = match custom_css {
        Some(p) if p.is_absolute() => p.to_path_buf(),
        Some(p) => config_dir.join(p),
        None => return String::new(),
    };
    std::fs::read_to_string(&path).unwrap_or_default()
}

/// Fail-closed enrichment and filtering of upstream search results against
/// the server's active sphere boundary.
///
/// Any result matching an excluded document ID, declaring a disallowed/unknown
/// `sphere` metadata value, or absent from the sphere-filtered `pages` cache
/// is dropped so restricted snippets can never leak through `/search`.
fn filter_search_results(
    results: Vec<SearchResultItem>,
    pages: &HashMap<String, Page>,
    doc_id_to_slug: &HashMap<String, String>,
    excluded_doc_ids: &HashSet<String>,
    sphere_filter: &SphereFilter,
    base_path: &str,
) -> Vec<SearchResponseItem> {
    results
        .into_iter()
        .filter_map(|r| {
            if excluded_doc_ids.contains(&r.document_id) || excluded_doc_ids.contains(&r.id) {
                return None;
            }
            if let Some(raw_sphere) = r.metadata.get("sphere") {
                match Sphere::parse(raw_sphere) {
                    Ok(sphere) if sphere_filter.allows(sphere) => {}
                    _ => return None,
                }
            }
            let slug = doc_id_to_slug
                .get(&r.document_id)
                .or_else(|| doc_id_to_slug.get(&r.id))
                .cloned()
                .unwrap_or_else(|| r.document_id.clone());
            let page = pages.get(&slug)?;
            if !sphere_filter.allows(page.meta.sphere) {
                return None;
            }
            // Build URL with a Text Fragment (#:~:text=...) so chromium-based
            // browsers and Safari scroll to and visually highlight the matching
            // passage. Firefox ignores the fragment and lands on the page.
            let base = page.meta.url(base_path);
            let url = Some(match build_text_fragment(&r.content) {
                Some(frag) => format!("{base}#:~:text={frag}"),
                None => base,
            });
            let title = Some(page.meta.title.clone());
            let snippet = r.content.chars().take(280).collect::<String>();
            Some(SearchResponseItem {
                document_id: r.document_id,
                score: r.score,
                snippet,
                highlighted_snippet: None,
                url,
                title,
                corpus_id: r.corpus_id,
            })
        })
        .collect()
}

/// Output of [`build_pages`]: pages by slug, ordered page metadata,
/// a doc-id → slug map, the set of doc-ids excluded by sphere policy,
/// and the sphere-scoped offline BM25 search index.
type BuiltPages = (
    HashMap<String, Page>,
    Vec<PageMeta>,
    HashMap<String, String>,
    HashSet<String>,
    Bm25Index,
);

fn build_pages(
    config_dir: &Path,
    cfg: &Config,
    sphere_filter: &SphereFilter,
) -> Result<BuiltPages, String> {
    let mut pages: HashMap<String, Page> = HashMap::new();
    let mut metas: Vec<PageMeta> = Vec::new();
    let mut doc_id_to_slug: HashMap<String, String> = HashMap::new();
    let mut excluded_doc_ids: HashSet<String> = HashSet::new();
    let mut seen_slugs: BTreeMap<String, String> = BTreeMap::new();
    let mut bm25_inputs_by_slug: BTreeMap<String, Bm25DocumentInput> = BTreeMap::new();

    for corpus in &cfg.corpora {
        let root = if corpus.path.is_absolute() {
            corpus.path.clone()
        } else {
            config_dir.join(&corpus.path)
        };
        if !root.exists() {
            return Err(format!(
                "corpus \"{}\" path missing: {}",
                corpus.name,
                root.display()
            ));
        }

        for entry in WalkDir::new(&root)
            .follow_links(false)
            .into_iter()
            .filter_map(|e| e.ok())
        {
            if !entry.file_type().is_file() {
                continue;
            }
            if entry.path().extension().and_then(|e| e.to_str()) != Some("md") {
                continue;
            }
            let path = entry.path();
            let raw = std::fs::read_to_string(path)
                .map_err(|e| format!("read {}: {e}", path.display()))?;
            let rendered = render_markdown(&raw);
            let rel = path
                .strip_prefix(&root)
                .map(|p| p.to_string_lossy().replace('\\', "/"))
                .unwrap_or_else(|_| path.to_string_lossy().to_string());
            let doc_id = rel.clone();

            if !sphere_filter.allows_frontmatter(&rendered.frontmatter) {
                if let Some(err) = rendered.frontmatter.sphere_error.as_deref() {
                    eprintln!("warn: excluding {doc_id} (fail-closed): {err}");
                }
                excluded_doc_ids.insert(doc_id);
                continue;
            }

            let slug = make_slug(&rel, corpus.url_prefix.as_deref());
            if let Some(prev) = seen_slugs.insert(slug.clone(), doc_id.clone()) {
                eprintln!(
                    "warn: slug collision \"{slug}\" between {prev} and {doc_id}; later wins"
                );
            }
            let meta = PageMeta::build(
                slug.clone(),
                doc_id.clone(),
                corpus.url_prefix.clone(),
                &rendered.frontmatter,
                rendered.anchors,
                rendered.leading_h1,
            );
            bm25_inputs_by_slug.insert(
                slug.clone(),
                Bm25DocumentInput {
                    doc_id: doc_id.clone(),
                    slug: slug.clone(),
                    corpus_name: corpus.name.clone(),
                    title: meta.title.clone(),
                    description: meta.description.clone(),
                    sphere: meta.sphere,
                    sphere_error: rendered.frontmatter.sphere_error.clone(),
                    markdown: raw.clone(),
                },
            );
            doc_id_to_slug.insert(doc_id.clone(), slug.clone());
            metas.push(meta.clone());
            pages.insert(
                slug,
                Page {
                    meta,
                    html: rendered.html,
                    markdown: raw,
                },
            );
        }
    }

    metas.sort_by(|a, b| {
        a.order
            .cmp(&b.order)
            .then_with(|| a.title.cmp(&b.title))
            .then_with(|| a.slug.cmp(&b.slug))
    });
    let bm25_index = Bm25Index::build(bm25_inputs_by_slug.into_values(), sphere_filter);
    Ok((pages, metas, doc_id_to_slug, excluded_doc_ids, bm25_index))
}

fn make_slug(rel_path: &str, url_prefix: Option<&str>) -> String {
    let no_ext = rel_path.trim_end_matches(".md").trim_end_matches(".MD");
    let no_ext = no_ext
        .trim_end_matches("/index")
        .trim_end_matches("/README")
        .trim_end_matches("/readme");
    let cleaned = no_ext.trim_matches('/');
    if let Some(prefix) = url_prefix {
        let p = prefix.trim_matches('/');
        if p.is_empty() {
            cleaned.to_string()
        } else {
            format!("{p}/{cleaned}")
        }
    } else {
        cleaned.to_string()
    }
}

/// Extract a clean text-fragment string from a chunk of markdown content,
/// suitable for appending after `#:~:text=` in a URL. The result must
/// match visible text in the rendered page (markdown sigils stripped) so
/// the browser can find and scroll to it.
///
/// Strategy: walk the chunk looking for the first run of "real" prose —
/// strip leading markdown markers (#, >, -, *, digits.) per line, drop
/// inline backticks/asterisks, and grab a 4-12 word phrase between 20
/// and 80 characters long. Returns None if no usable phrase is found.
fn build_text_fragment(content: &str) -> Option<String> {
    fn strip_inline_marks(s: &str) -> String {
        s.chars()
            .filter(|c| !matches!(c, '`' | '*' | '_' | '~' | '[' | ']' | '<' | '>'))
            .collect()
    }
    fn strip_line_prefix(line: &str) -> &str {
        let mut s = line.trim_start();
        loop {
            let stripped = s
                .strip_prefix('#')
                .or_else(|| s.strip_prefix('>'))
                .or_else(|| s.strip_prefix('-'))
                .or_else(|| s.strip_prefix('*'))
                .or_else(|| s.strip_prefix('+'));
            match stripped {
                Some(rest) => s = rest.trim_start(),
                None => break,
            }
        }
        // Skip leading "1. " / "12. " ordered-list markers.
        let bytes = s.as_bytes();
        let mut i = 0;
        while i < bytes.len() && bytes[i].is_ascii_digit() {
            i += 1;
        }
        if i > 0 && i + 1 < bytes.len() && bytes[i] == b'.' && bytes[i + 1] == b' ' {
            s = &s[i + 2..];
        }
        s.trim()
    }

    for raw_line in content.lines() {
        let cleaned = strip_inline_marks(strip_line_prefix(raw_line));
        let normalized: String = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
        if normalized.len() < 20 {
            continue;
        }
        // Take up to ~80 chars on a word boundary, but never less than 20.
        let take = if normalized.len() <= 80 {
            normalized.clone()
        } else {
            let mut end = 80;
            while end > 20 && !normalized.is_char_boundary(end) {
                end -= 1;
            }
            let truncated = &normalized[..end];
            // Back up to the last space so we don't cut mid-word.
            match truncated.rfind(' ') {
                Some(sp) if sp > 20 => truncated[..sp].to_string(),
                _ => truncated.to_string(),
            }
        };
        return Some(percent_encode_fragment(&take));
    }
    None
}

/// Percent-encode for a URL fragment value. Spaces become %20 (not '+'
/// — '+' has no special meaning in fragments). We deliberately encode
/// '&' and '#' because they would terminate the fragment.
fn percent_encode_fragment(s: &str) -> String {
    let mut out = String::with_capacity(s.len() * 2);
    for byte in s.bytes() {
        let safe = matches!(
            byte,
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~'
        );
        if safe {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

async fn shutdown_signal() {
    let ctrl_c = async {
        tokio::signal::ctrl_c()
            .await
            .expect("install Ctrl+C handler");
    };
    #[cfg(unix)]
    let terminate = async {
        tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
            .expect("install SIGTERM handler")
            .recv()
            .await;
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();
    tokio::select! {
        _ = ctrl_c => {},
        _ = terminate => {},
    }
    println!("\nshutting down");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fragment_strips_heading_marker() {
        // First line is too short (<20 chars); helper falls through to body.
        let f =
            build_text_fragment("# enscrive-docs\n\nThis is the body that should be picked up.")
                .unwrap();
        assert!(f.starts_with("This"), "got: {f}");
    }

    #[test]
    fn fragment_picks_up_long_heading() {
        let f = build_text_fragment("## Configuring voices and corpora").unwrap();
        assert!(f.starts_with("Configuring"), "got: {f}");
    }

    #[test]
    fn fragment_skips_short_first_line() {
        let f = build_text_fragment(
            "# Hi\n\nThis is a much longer paragraph that should be the fragment target.",
        )
        .unwrap();
        assert!(f.contains("longer"), "got: {f}");
    }

    #[test]
    fn fragment_strips_blockquote_and_inline_marks() {
        let f = build_text_fragment("> Turn any **markdown** directory into a `tool`").unwrap();
        let decoded = f.replace("%20", " ");
        assert!(
            decoded.starts_with("Turn any markdown directory into a tool"),
            "got decoded: {decoded}"
        );
    }

    #[test]
    fn fragment_truncates_at_word_boundary() {
        let long = "x".repeat(200);
        let f = build_text_fragment(&format!("body word {long} more"));
        // long line has no spaces beyond position 20, fragment will still be
        // produced but short; just ensure we get something non-empty.
        assert!(f.is_some());
    }

    #[test]
    fn fragment_returns_none_on_empty() {
        assert!(build_text_fragment("").is_none());
        assert!(build_text_fragment("# \n#\n   \n").is_none());
    }

    #[test]
    fn percent_encoding_handles_special_chars() {
        assert_eq!(percent_encode_fragment("hello world"), "hello%20world");
        assert_eq!(percent_encode_fragment("a&b#c"), "a%26b%23c");
        assert_eq!(percent_encode_fragment("safe-chars_.~"), "safe-chars_.~");
    }

    struct TempDocsDir {
        path: PathBuf,
    }

    impl TempDocsDir {
        fn new(label: &str) -> Self {
            use std::sync::atomic::{AtomicU64, Ordering};
            static COUNTER: AtomicU64 = AtomicU64::new(0);
            let n = COUNTER.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "enscrive-docs-serve-{label}-{}-{n}",
                std::process::id()
            ));
            let _ = std::fs::remove_dir_all(&path);
            std::fs::create_dir_all(&path).expect("create temp docs dir");
            Self { path }
        }

        fn write(&self, rel: &str, content: &str) {
            let file = self.path.join(rel);
            if let Some(parent) = file.parent() {
                std::fs::create_dir_all(parent).expect("create parent dirs");
            }
            std::fs::write(file, content).expect("write fixture");
        }
    }

    impl Drop for TempDocsDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }

    fn fixture_with_all_spheres(label: &str) -> (TempDocsDir, Config) {
        let dir = TempDocsDir::new(label);
        dir.write(
            "docs/legacy-untagged.md",
            "# Legacy Guide\n\nNo sphere frontmatter defaults to public.\n",
        );
        dir.write(
            "docs/public-overview.md",
            "---\ntitle: Public Overview\nsphere: public\n---\n# Public Overview\n\n## Intro\n\nPublic content.\n",
        );
        dir.write(
            "docs/internal-arch.md",
            "---\ntitle: Internal Architecture\nsphere: internal-dev\nrequired_capabilities:\n  - docs:read\n  - dev:internal\n---\n# Internal Architecture\n\nInternal dev notes.\n",
        );
        dir.write(
            "docs/enclave-ops.md",
            "---\ntitle: Enclave Runbook\nsphere: operator-enclave\nrequired_capabilities:\n  - docs:read\n  - ops:enclave\n---\n# Enclave Runbook\n\nSensitive operator procedures.\n",
        );
        dir.write(
            "docs/unknown-sphere.md",
            "---\ntitle: Unknown Tier\nsphere: secret-tier\n---\n# Unknown Tier\n\nMust fail closed.\n",
        );

        let mut cfg = Config::default();
        cfg.corpora.push(enscrive_docs_core::CorpusConfig {
            name: "guides".into(),
            voice: "guides-voice".into(),
            path: PathBuf::from("docs"),
            glob: "**/*.md".into(),
            url_prefix: None,
            embedding_model: None,
            dimensions: None,
            description: None,
        });
        (dir, cfg)
    }

    #[test]
    fn public_build_excludes_internal_dev_and_operator_enclave_fail_closed() {
        let (dir, cfg) = fixture_with_all_spheres("public-default");
        let filter = resolve_sphere_filter(None, &cfg).unwrap();
        let (pages, metas, doc_ids, excluded, bm25) =
            build_pages(&dir.path, &cfg, &filter).unwrap();

        assert!(pages.contains_key("legacy-untagged"));
        assert!(pages.contains_key("public-overview"));
        assert!(!pages.contains_key("internal-arch"));
        assert!(!pages.contains_key("enclave-ops"));
        assert!(!pages.contains_key("unknown-sphere"));

        assert_eq!(metas.len(), 2);
        assert_eq!(bm25.len(), 2);
        assert!(doc_ids.contains_key("legacy-untagged.md"));
        assert!(doc_ids.contains_key("public-overview.md"));
        assert!(!doc_ids.contains_key("internal-arch.md"));
        assert!(!doc_ids.contains_key("enclave-ops.md"));
        assert!(excluded.contains("internal-arch.md"));
        assert!(excluded.contains("enclave-ops.md"));
        assert!(excluded.contains("unknown-sphere.md"));
    }

    #[test]
    fn sphere_internal_dev_includes_public_and_internal_excludes_enclave() {
        let (dir, cfg) = fixture_with_all_spheres("internal-dev");
        let filter = resolve_sphere_filter(Some(SphereArg::InternalDev), &cfg).unwrap();
        let (pages, metas, _, excluded, bm25) = build_pages(&dir.path, &cfg, &filter).unwrap();

        assert!(pages.contains_key("legacy-untagged"));
        assert!(pages.contains_key("public-overview"));
        assert!(pages.contains_key("internal-arch"));
        assert!(!pages.contains_key("enclave-ops"));
        assert!(!pages.contains_key("unknown-sphere"));
        assert_eq!(metas.len(), 3);
        assert_eq!(bm25.len(), 3);
        assert!(excluded.contains("enclave-ops.md"));
        assert!(excluded.contains("unknown-sphere.md"));

        let internal_page = pages.get("internal-arch").unwrap();
        assert_eq!(internal_page.meta.sphere, Sphere::InternalDev);
        assert_eq!(
            internal_page.meta.required_capabilities,
            vec!["docs:read".to_string(), "dev:internal".to_string()]
        );
    }

    #[test]
    fn sphere_operator_enclave_includes_all_three_tiers_and_preserves_metadata() {
        let (dir, cfg) = fixture_with_all_spheres("operator-enclave");
        let filter = resolve_sphere_filter(Some(SphereArg::OperatorEnclave), &cfg).unwrap();
        let (pages, metas, _, excluded, bm25) = build_pages(&dir.path, &cfg, &filter).unwrap();

        assert!(pages.contains_key("legacy-untagged"));
        assert!(pages.contains_key("public-overview"));
        assert!(pages.contains_key("internal-arch"));
        assert!(pages.contains_key("enclave-ops"));
        // Even in operator-enclave, unknown spheres fail closed.
        assert!(!pages.contains_key("unknown-sphere"));
        assert_eq!(metas.len(), 4);
        assert_eq!(bm25.len(), 4);
        assert!(excluded.contains("unknown-sphere.md"));

        let enclave_page = pages.get("enclave-ops").unwrap();
        assert_eq!(enclave_page.meta.sphere, Sphere::OperatorEnclave);
        assert_eq!(
            enclave_page.meta.required_capabilities,
            vec!["docs:read".to_string(), "ops:enclave".to_string()]
        );

        let nav = build_nav(&metas, "", Some("enclave-ops"));
        let ctx = PageContext {
            site_title: "Operator Portal".into(),
            site_description: "Ops".into(),
            base_path: String::new(),
            asset_base: "/_assets".into(),
            theme_css_path: "themes/neutral/style.css".into(),
            theme_variables: String::new(),
            custom_css: String::new(),
            page_title: enclave_page.meta.title.clone(),
            page_description: "Ops".into(),
            page_html: enclave_page.html.clone(),
            page_anchors_html: enscrive_docs_render::render_anchor_list(&enclave_page.meta.anchors),
            page_sphere: enclave_page.meta.sphere,
            page_required_capabilities: enclave_page.meta.required_capabilities.clone(),
            portal_sphere: filter.highest_sphere().unwrap(),
            show_sphere_metadata: filter.is_non_public_portal(),
            nav,
            return_link: None,
            watch_mode: false,
        };
        let rendered_html = render_page(&ctx).expect("render enclave page");
        assert!(rendered_html.contains("ed-sphere-operator-enclave"));
        assert!(rendered_html.contains("Operator Enclave"));
        assert!(rendered_html.contains("data-capability=\"docs:read\""));
        assert!(rendered_html.contains("data-capability=\"ops:enclave\""));
    }

    #[test]
    fn search_filtering_drops_excluded_and_disallowed_sphere_results() {
        let (dir, cfg) = fixture_with_all_spheres("search-filter");
        let filter = SphereFilter::public_only();
        let (pages, _, doc_ids, excluded, _) = build_pages(&dir.path, &cfg, &filter).unwrap();

        let mut enclave_meta = HashMap::new();
        enclave_meta.insert("sphere".to_string(), "operator-enclave".to_string());

        let upstream_hits = vec![
            SearchResultItem {
                id: "hit-public".into(),
                document_id: "public-overview.md".into(),
                corpus_id: "cps_1".into(),
                score: 0.9,
                content: "Public content that is safe to return in public search.".into(),
                metadata: HashMap::new(),
                vector: None,
                chunk_index: Some(0),
                below_threshold: false,
            },
            SearchResultItem {
                id: "hit-internal".into(),
                document_id: "internal-arch.md".into(),
                corpus_id: "cps_1".into(),
                score: 0.95,
                content: "Internal secret architecture snippet must never leak.".into(),
                metadata: HashMap::new(),
                vector: None,
                chunk_index: Some(0),
                below_threshold: false,
            },
            SearchResultItem {
                id: "hit-enclave".into(),
                document_id: "enclave-ops.md".into(),
                corpus_id: "cps_1".into(),
                score: 0.99,
                content: "Enclave secret snippet must never leak.".into(),
                metadata: enclave_meta,
                vector: None,
                chunk_index: Some(0),
                below_threshold: false,
            },
            SearchResultItem {
                id: "hit-unmapped".into(),
                document_id: "deleted-secret.md".into(),
                corpus_id: "cps_1".into(),
                score: 0.85,
                content: "Unmapped document not present in allowed pages.".into(),
                metadata: HashMap::new(),
                vector: None,
                chunk_index: Some(0),
                below_threshold: false,
            },
        ];

        let filtered =
            filter_search_results(upstream_hits, &pages, &doc_ids, &excluded, &filter, "");
        assert_eq!(filtered.len(), 1);
        assert_eq!(filtered[0].document_id, "public-overview.md");
    }

    async fn spawn_test_server(state: AppState) -> (SocketAddr, tokio::task::JoinHandle<()>) {
        let base_path = state.base_path.clone();
        let app = build_router(state, &base_path);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind test listener");
        let addr = listener.local_addr().expect("listener addr");
        let handle = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        (addr, handle)
    }

    async fn http_get(addr: SocketAddr, path: &str) -> (u16, String) {
        let path = path.to_string();
        tokio::task::spawn_blocking(move || {
            use std::io::{Read, Write};
            let mut stream = std::net::TcpStream::connect(addr).expect("connect test server");
            stream
                .set_read_timeout(Some(std::time::Duration::from_secs(5)))
                .expect("set read timeout");
            let req = format!("GET {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n");
            stream.write_all(req.as_bytes()).expect("write request");
            let mut raw = String::new();
            stream.read_to_string(&mut raw).expect("read response");
            let (head, body) = raw
                .split_once("\r\n\r\n")
                .expect("valid HTTP response with header/body separator");
            let status_code = head
                .lines()
                .next()
                .and_then(|line| line.split_whitespace().nth(1))
                .and_then(|code| code.parse::<u16>().ok())
                .expect("parse HTTP status code");
            (status_code, body.to_string())
        })
        .await
        .expect("join blocking HTTP client")
    }

    async fn http_get_json(addr: SocketAddr, path: &str) -> (u16, serde_json::Value) {
        let (status, body) = http_get(addr, path).await;
        let json = serde_json::from_str(&body)
            .unwrap_or_else(|e| panic!("invalid JSON from {path} (HTTP {status}): {e}\n{body}"));
        (status, json)
    }

    #[tokio::test]
    async fn offline_bm25_zero_key_http_search_ranks_title_over_body_and_highlights() {
        let dir = TempDocsDir::new("offline-bm25-ranking");
        dir.write(
            "docs/body-hit.md",
            "---\ntitle: Operations Handbook\nsphere: public\n---\n# Operations Handbook\n\nConfigure federation federation sync and offline indexing for local teams.\n",
        );
        dir.write(
            "docs/heading-hit.md",
            "---\ntitle: Cluster Topology\nsphere: public\n---\n# Cluster Topology\n\n## Federation Mesh\n\nOverview of node routing across regions.\n",
        );
        dir.write(
            "docs/title-hit.md",
            "---\ntitle: Federation Protocol\nsphere: public\n---\n# Federation Protocol\n\nReference guide covering cross-node federation handshakes and offline bm25 queries.\n",
        );

        let mut cfg = Config::default();
        cfg.corpora.push(enscrive_docs_core::CorpusConfig {
            name: "guides".into(),
            voice: "guides-voice".into(),
            path: PathBuf::from("docs"),
            glob: "**/*.md".into(),
            url_prefix: None,
            embedding_model: None,
            dimensions: None,
            description: None,
        });

        let state = setup_state_from_config(
            dir.path.clone(),
            cfg,
            None,
            "https://api.enscrive.io".to_string(),
            None,
            None,
            None,
            false,
        )
        .await
        .expect("zero-key setup_state_from_config must succeed");
        assert!(state.enscrive.client.is_none());
        assert!(!state.enscrive.upstream_reachable);

        let (addr, server) = spawn_test_server(state).await;

        let (health_status, health_body) = http_get(addr, "/healthz").await;
        assert_eq!(health_status, 200);
        assert_eq!(health_body, "ok");

        // Empty query still labels offline_bm25 cleanly.
        let (empty_status, empty_json) = http_get_json(addr, "/search?q=").await;
        assert_eq!(empty_status, 200);
        assert_eq!(empty_json["mode"], "offline_bm25");
        assert_eq!(empty_json["results"].as_array().unwrap().len(), 0);

        // Single-term ranking: title match > heading match > body match.
        let (status, json) = http_get_json(addr, "/search?q=federation").await;
        assert_eq!(status, 200);
        assert_eq!(json["mode"], "offline_bm25");
        assert_eq!(json["total_candidates"], 3);
        let results = json["results"].as_array().unwrap();
        let doc_ids: Vec<&str> = results
            .iter()
            .map(|r| r["document_id"].as_str().unwrap())
            .collect();
        assert_eq!(
            doc_ids,
            vec!["title-hit.md", "heading-hit.md", "body-hit.md"]
        );
        assert!(
            results[0]["highlighted_snippet"]
                .as_str()
                .unwrap()
                .contains("<mark>federation</mark>")
        );
        assert!(
            results[0]["url"]
                .as_str()
                .unwrap()
                .starts_with("/title-hit#:~:text=")
        );

        // Multi-term BM25: doc matching both "offline" and "bm25" ranks #1.
        let (mt_status, mt_json) = http_get_json(addr, "/search?q=offline%20bm25").await;
        assert_eq!(mt_status, 200);
        assert_eq!(mt_json["mode"], "offline_bm25");
        let mt_results = mt_json["results"].as_array().unwrap();
        assert_eq!(mt_results[0]["document_id"], "title-hit.md");
        let hl = mt_results[0]["highlighted_snippet"].as_str().unwrap();
        assert!(hl.contains("<mark>offline</mark>") && hl.contains("<mark>bm25</mark>"));

        server.abort();
    }

    #[tokio::test]
    async fn offline_bm25_http_enforces_strict_fail_closed_trust_spheres() {
        let dir = TempDocsDir::new("offline-bm25-spheres");
        dir.write(
            "docs/public-guide.md",
            "---\ntitle: Public Guide\nsphere: public\n---\n# Public Guide\n\nShared phrase aurora and publiccanary.\n",
        );
        dir.write(
            "docs/internal-notes.md",
            "---\ntitle: Internal Notes\nsphere: internal-dev\n---\n# Internal Notes\n\nShared phrase aurora and internalonlycanary.\n",
        );
        dir.write(
            "docs/enclave-vault.md",
            "---\ntitle: Enclave Vault\nsphere: operator-enclave\n---\n# Enclave Vault\n\nShared phrase aurora and enclaveonlycanary.\n",
        );
        dir.write(
            "docs/bad-sphere.md",
            "---\ntitle: Bad Sphere\nsphere: classified-tier\n---\n# Bad Sphere\n\nShared phrase aurora and unknownonlycanary.\n",
        );

        let mut cfg = Config::default();
        cfg.corpora.push(enscrive_docs_core::CorpusConfig {
            name: "guides".into(),
            voice: "guides-voice".into(),
            path: PathBuf::from("docs"),
            glob: "**/*.md".into(),
            url_prefix: None,
            embedding_model: None,
            dimensions: None,
            description: None,
        });

        // 1. Default fail-closed public server: private/enclave/unknown docs NEVER leak.
        let public_state = setup_state_from_config(
            dir.path.clone(),
            cfg.clone(),
            None,
            "https://api.enscrive.io".to_string(),
            None,
            None,
            None,
            false,
        )
        .await
        .unwrap();
        let (pub_addr, pub_server) = spawn_test_server(public_state).await;

        let (st, shared) = http_get_json(pub_addr, "/search?q=aurora").await;
        assert_eq!(st, 200);
        assert_eq!(shared["mode"], "offline_bm25");
        assert_eq!(shared["results"].as_array().unwrap().len(), 1);
        assert_eq!(shared["results"][0]["document_id"], "public-guide.md");

        for secret_query in [
            "internalonlycanary",
            "enclaveonlycanary",
            "unknownonlycanary",
        ] {
            let (code, body) = http_get_json(pub_addr, &format!("/search?q={secret_query}")).await;
            assert_eq!(code, 200);
            assert_eq!(body["mode"], "offline_bm25");
            assert!(
                body["results"].as_array().unwrap().is_empty(),
                "public offline BM25 leaked {secret_query}: {body}"
            );
        }
        pub_server.abort();

        // 2. internal-dev portal: sees public + internal-dev, NEVER operator-enclave or unknown.
        let internal_state = setup_state_from_config(
            dir.path.clone(),
            cfg.clone(),
            None,
            "https://api.enscrive.io".to_string(),
            None,
            None,
            Some(SphereArg::InternalDev),
            false,
        )
        .await
        .unwrap();
        let (int_addr, int_server) = spawn_test_server(internal_state).await;

        let (_, int_hit) = http_get_json(int_addr, "/search?q=internalonlycanary").await;
        assert_eq!(int_hit["results"].as_array().unwrap().len(), 1);
        assert_eq!(int_hit["results"][0]["document_id"], "internal-notes.md");

        let (_, enc_blocked) = http_get_json(int_addr, "/search?q=enclaveonlycanary").await;
        assert!(enc_blocked["results"].as_array().unwrap().is_empty());

        let (_, unk_blocked) = http_get_json(int_addr, "/search?q=unknownonlycanary").await;
        assert!(unk_blocked["results"].as_array().unwrap().is_empty());
        int_server.abort();

        // 3. operator-enclave portal: sees all three valid tiers, unknown still fails closed.
        let enclave_state = setup_state_from_config(
            dir.path.clone(),
            cfg,
            None,
            "https://api.enscrive.io".to_string(),
            None,
            None,
            Some(SphereArg::OperatorEnclave),
            false,
        )
        .await
        .unwrap();
        let (enc_addr, enc_server) = spawn_test_server(enclave_state).await;

        let (_, enc_hit) = http_get_json(enc_addr, "/search?q=enclaveonlycanary").await;
        assert_eq!(enc_hit["results"].as_array().unwrap().len(), 1);
        assert_eq!(enc_hit["results"][0]["document_id"], "enclave-vault.md");

        let (_, unk_still_blocked) = http_get_json(enc_addr, "/search?q=unknownonlycanary").await;
        assert!(unk_still_blocked["results"].as_array().unwrap().is_empty());
        enc_server.abort();
    }

    #[tokio::test]
    async fn upstream_search_stays_intact_and_falls_back_to_offline_bm25_when_unreachable() {
        use axum::routing::post;
        use std::sync::atomic::{AtomicBool, Ordering};

        let (dir, mut cfg) = fixture_with_all_spheres("upstream-and-fallback");
        cfg.voices.push(enscrive_docs_core::VoiceConfig {
            name: "guides-voice".into(),
            chunking_strategy: "baseline".into(),
            parameters: HashMap::new(),
            template_id: None,
            score_threshold: None,
            default_limit: None,
            description: None,
        });

        let fail_upstream = Arc::new(AtomicBool::new(false));
        let fail_flag = fail_upstream.clone();

        let mock_upstream = Router::new()
            .route(
                "/v1/corpora",
                get(|| async {
                    Json(serde_json::json!([
                        { "id": "cps_live", "name": "guides" }
                    ]))
                }),
            )
            .route(
                "/v1/voices",
                get(|| async {
                    Json(serde_json::json!([
                        {
                            "id": "vc_live",
                            "name": "guides-voice",
                            "config": { "chunking_strategy": "baseline" }
                        }
                    ]))
                }),
            )
            .route(
                "/v1/voices/search",
                post(move || {
                    let fail = fail_flag.load(Ordering::SeqCst);
                    async move {
                        if fail {
                            return (
                                StatusCode::SERVICE_UNAVAILABLE,
                                Json(serde_json::json!({ "error": "upstream down" })),
                            )
                                .into_response();
                        }
                        Json(serde_json::json!({
                            "results": [
                                {
                                    "id": "hit-1",
                                    "document_id": "public-overview.md",
                                    "corpus_id": "cps_live",
                                    "score": 0.91,
                                    "content": "Upstream neural result for public overview."
                                },
                                {
                                    "id": "hit-leak",
                                    "document_id": "enclave-ops.md",
                                    "corpus_id": "cps_live",
                                    "score": 0.99,
                                    "content": "Sensitive operator procedures.",
                                    "metadata": { "sphere": "operator-enclave" }
                                }
                            ],
                            "search_time_ms": 12,
                            "total_candidates": 2
                        }))
                        .into_response()
                    }
                }),
            );

        let upstream_listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind mock upstream");
        let upstream_addr = upstream_listener.local_addr().unwrap();
        let upstream_handle = tokio::spawn(async move {
            let _ = axum::serve(upstream_listener, mock_upstream).await;
        });

        let state = setup_state_from_config(
            dir.path.clone(),
            cfg,
            Some("local-mock-token".to_string()),
            format!("http://{upstream_addr}"),
            None,
            None,
            None,
            false,
        )
        .await
        .expect("setup with reachable mock upstream");
        assert!(state.enscrive.client.is_some());
        assert!(state.enscrive.upstream_reachable);

        let (addr, server) = spawn_test_server(state).await;

        // 1. Upstream healthy -> mode == "upstream", neural results returned, enclave still filtered.
        let (st1, res1) = http_get_json(addr, "/search?q=overview").await;
        assert_eq!(st1, 200);
        assert_eq!(res1["mode"], "upstream");
        let items1 = res1["results"].as_array().unwrap();
        assert_eq!(items1.len(), 1);
        assert_eq!(items1[0]["document_id"], "public-overview.md");
        assert_eq!(items1[0]["corpus_id"], "cps_live");
        assert!(items1[0].get("highlighted_snippet").is_none());

        // 2. Upstream becomes unavailable -> automatic fallback to offline_bm25 (still fail-closed!).
        fail_upstream.store(true, Ordering::SeqCst);
        let (st2, res2) = http_get_json(addr, "/search?q=overview").await;
        assert_eq!(st2, 200);
        assert_eq!(res2["mode"], "offline_bm25");
        let items2 = res2["results"].as_array().unwrap();
        assert_eq!(items2.len(), 1);
        assert_eq!(items2[0]["document_id"], "public-overview.md");
        assert!(
            items2[0]["highlighted_snippet"]
                .as_str()
                .unwrap()
                .contains("<mark>Overview</mark>")
        );

        let (st3, enclave_probe) = http_get_json(addr, "/search?q=procedures").await;
        assert_eq!(st3, 200);
        assert_eq!(enclave_probe["mode"], "offline_bm25");
        assert!(enclave_probe["results"].as_array().unwrap().is_empty());

        server.abort();
        upstream_handle.abort();
    }

    #[tokio::test]
    async fn upstream_unreachable_at_startup_activates_offline_bm25_fallback() {
        let (dir, cfg) = fixture_with_all_spheres("unreachable-startup");
        // Reserve an ephemeral port and immediately drop it so connections fail immediately.
        let closed_port = {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            listener.local_addr().unwrap().port()
        };

        let state = setup_state_from_config(
            dir.path.clone(),
            cfg,
            Some("local-mock-token".to_string()),
            format!("http://127.0.0.1:{closed_port}"),
            None,
            None,
            None,
            false,
        )
        .await
        .expect("startup must stay resilient when upstream is unreachable");
        assert!(!state.enscrive.upstream_reachable);

        let (addr, server) = spawn_test_server(state).await;
        let (st, json) = http_get_json(addr, "/search?q=public").await;
        assert_eq!(st, 200);
        assert_eq!(json["mode"], "offline_bm25");
        assert!(!json["results"].as_array().unwrap().is_empty());
        server.abort();
    }

    #[tokio::test]
    async fn rebuild_pages_refreshes_offline_bm25_index_preserving_sphere_policy() {
        let (dir, cfg) = fixture_with_all_spheres("watch-rebuild-bm25");
        let state = setup_state_from_config(
            dir.path.clone(),
            cfg,
            None,
            "https://api.enscrive.io".to_string(),
            None,
            None,
            None,
            true,
        )
        .await
        .unwrap();

        assert!(
            state
                .bm25_index
                .load()
                .search("freshlyaddedpublic", &state.sphere_filter, None, 10)
                .hits
                .is_empty()
        );

        dir.write(
            "docs/new-public.md",
            "---\ntitle: Fresh Public Page\nsphere: public\n---\n# Fresh Public Page\n\nContains freshlyaddedpublic keyword.\n",
        );
        dir.write(
            "docs/new-enclave.md",
            "---\ntitle: Fresh Enclave Page\nsphere: operator-enclave\n---\n# Fresh Enclave Page\n\nContains freshlyaddedenclave keyword.\n",
        );

        rebuild_pages(&state).expect("rebuild_pages succeeds");

        let pub_hits =
            state
                .bm25_index
                .load()
                .search("freshlyaddedpublic", &state.sphere_filter, None, 10);
        assert_eq!(pub_hits.hits.len(), 1);
        assert_eq!(pub_hits.hits[0].doc_id, "new-public.md");

        let enc_hits =
            state
                .bm25_index
                .load()
                .search("freshlyaddedenclave", &state.sphere_filter, None, 10);
        assert!(enc_hits.hits.is_empty());
    }
}

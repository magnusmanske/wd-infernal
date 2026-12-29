use crate::initial_search::InitialSearch;
use crate::isbn::ISBN2wiki;
use crate::person::Person;

use crate::{crosscats::CrossCats, location::Location};
use axum::extract::Query;
use axum::http::header::{CACHE_CONTROL, HeaderValue};
use axum::middleware;
use axum::routing::post;
use axum::{
    Json, Router,
    extract::Path,
    http::StatusCode,
    response::{Html, IntoResponse},
    routing::get,
};
use serde::Deserialize;
use serde_json::json;
use std::collections::VecDeque;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::Mutex;
use tower_http::set_header::SetResponseHeaderLayer;
use utoipa::OpenApi;
use utoipa_swagger_ui::SwaggerUi;
use wikibase_rest_api::Patch;
use wikimisc::entity_id::ItemId;
use wikimisc::{escape, server};

/// Hard upper bound on how long any single request may take before the
/// connection is released with a 408.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(60);

/// The port to listen on unless `WD_INFERNAL_PORT` says otherwise.
const DEFAULT_PORT: u16 = 8000;

/// Outgoing-call endpoints allow at most this many requests per window, per
/// process.
const RATE_LIMIT_MAX_REQUESTS: usize = 10;
/// Sliding window for [`RATE_LIMIT_MAX_REQUESTS`].
const RATE_LIMIT_WINDOW: Duration = Duration::from_secs(1);

#[derive(Deserialize)]
struct Format {
    format: Option<String>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub struct Server;

/// A simple sliding-window rate limiter middleware.
/// Limits to `max_requests` per `window` duration, with burst = `max_requests`.
#[derive(Clone, Debug)]
struct RateLimiter {
    state: Arc<Mutex<VecDeque<Instant>>>,
    max_requests: usize,
    window: Duration,
}

impl RateLimiter {
    fn new(max_requests: usize, window: Duration) -> Self {
        Self {
            state: Arc::new(Mutex::new(VecDeque::new())),
            max_requests,
            window,
        }
    }

    /// Records a request and returns `false` if it exceeds the limit.
    /// Rejects rather than waits: making callers wait for a slot lets a burst
    /// pile up an unbounded backlog of open connections.
    async fn check(&self) -> bool {
        let mut state = self.state.lock().await;
        let now = Instant::now();
        let cutoff = now - self.window;
        while state.front().is_some_and(|t| *t <= cutoff) {
            state.pop_front();
        }
        if state.len() >= self.max_requests {
            return false;
        }
        state.push_back(now);
        true
    }
}

async fn rate_limit_middleware(
    axum::extract::State(limiter): axum::extract::State<RateLimiter>,
    req: axum::extract::Request,
    next: middleware::Next,
) -> impl IntoResponse {
    if !limiter.check().await {
        let route = crate::metrics::route_label(&req);
        wikimisc::metrics::counter!("wd_infernal_rate_limited_total", "route" => route)
            .increment(1);
        return StatusCode::TOO_MANY_REQUESTS.into_response();
    }
    next.run(req).await
}

fn items2table(items: &[String]) -> String {
    let rows = items
        .iter()
        .enumerate()
        .map(|(num, q)| {
            let q = escape::html(q);
            let q = q.as_ref();
            format!(
                "<tr><th>{}</th><td><a q='{q}'>{q}</a></td><td><tt>{q}</tt></td><td class='desc' data-q='{q}'><div class='wd-desc'></div><div class='autodesc text-muted small font-italic'></div></td><td class='birth' data-q='{q}'></td><td class='death' data-q='{q}'></td></tr>",
                num + 1
            )
        })
        .collect::<Vec<String>>()
        .join("\n");
    format!(
        "<table class='table table-striped'><thead><th>#</th><th>Label</th><th>Item</th><th>Description</th><th>Born</th><th>Died</th></thead><tbody>{rows}</tbody></table>"
    )
}

/// The HTML page for an `initial_search` with the result `items`.
fn search_results_page(query: &str, items: &[String]) -> String {
    // Escapes quotes too: the query goes into an attribute value.
    let escaped_query = escape::html(query);
    let form = format!(
        "<form id='search-form' class='mb-3'>\
            <div class='input-group'>\
                <input type='text' id='search-input' class='form-control' value=\"{escaped_query}\" placeholder='Search name'>\
                <div class='input-group-append'>\
                    <button type='submit' class='btn btn-primary'>Search</button>\
                </div>\
            </div>\
        </form>"
    );
    let body = if items.is_empty() {
        format!(
            "<div class='alert alert-warning' role='alert'>No results found for <strong>{escaped_query}</strong>.</div>"
        )
    } else {
        let table = items2table(items);
        format!("<div class='row'>{table}</div>")
    };
    let html = format!("<h1>Results</h1>{form}{body}");
    include_str!("../static/result.html").replace("%%RESULT%%", &html)
}

/// Liveness check, used by Kubernetes to restart a hung server.
///
/// Deliberately does not touch the database: the probe times out after 1s,
/// and a restart cannot fix a slow or unreachable replica anyway.
#[utoipa::path(
    get,
    path = "/healthz",
    responses((status = 200, description = "Server is responsive"))
)]
async fn healthz() -> StatusCode {
    StatusCode::OK
}

/// Root endpoint returning the main HTML page
#[utoipa::path(
    get,
    path = "/",
    responses((status = 200, description = "Main page HTML"))
)]
async fn root() -> impl IntoResponse {
    let ret = include_str!("../static/root.html");
    Html(ret)
}

/// Search for Wikidata items by name
#[utoipa::path(
    get,
    path = "/initial_search/{query}",
    params(("query" = String, Path, description = "Search query"), ("format" = Option<String>, Query, description = "Response format (html or json)")),
    responses((status = 200, description = "Search results"))
)]
async fn initial_search(
    Path(query): Path<String>,
    params: Query<Format>,
) -> Result<impl IntoResponse, StatusCode> {
    tracing::info!("initial_search: {query}");
    let ret = InitialSearch::run(&query).await.map_err(|e| {
        tracing::error!("initial_search failed: {e}");
        StatusCode::INTERNAL_SERVER_ERROR
    })?;
    match params.format.as_deref() {
        Some("html") => Ok(Html(search_results_page(&query, &ret)).into_response()),
        _ => Ok(Json(ret).into_response()),
    }
}

/// Determine gender from a given name
#[utoipa::path(
    get,
    path = "/name_gender/{name}",
    responses((status = 200, description = "Gender information"))
)]
async fn name_gender(Path(name): Path<String>) -> Result<impl IntoResponse, StatusCode> {
    tracing::info!("name_gender: {name}");
    let statements = Person::name_gender(&name).await?;
    Ok(Json(statements))
}

/// Get administrative territorial entity (P131) for a coordinate
#[utoipa::path(
    get,
    path = "/P131/{latitude}/{longitude}",
    responses((status = 200, description = "P131 statements"))
)]
async fn p131(
    Path((latitude, longitude)): Path<(f64, f64)>,
) -> Result<impl IntoResponse, StatusCode> {
    tracing::info!("p131: {latitude}, {longitude}");
    let statements = Location::p131(latitude, longitude).await?;
    Ok(Json(statements))
}

/// Convert Wikipedia article titles between language editions
#[utoipa::path(
    post,
    path = "/change_wiki/{from}/{to}",
    responses((status = 200, description = "Converted titles"))
)]
async fn change_wiki(
    Path((from, to)): Path<(String, String)>,
    Json(payload): Json<serde_json::Value>,
) -> Result<impl IntoResponse, StatusCode> {
    tracing::info!("change_wiki: {from} -> {to}");
    let full_titles: Vec<String> = payload
        .as_array()
        .ok_or(StatusCode::BAD_REQUEST)?
        .iter()
        .filter_map(|v| v.as_str().map(str::to_string))
        .collect();
    let cw = crate::change_wiki::ChangeWiki::new(&from, full_titles);
    let results = cw.convert(&to).await.map_err(|e| {
        tracing::error!("change_wiki conversion failed: {e}");
        StatusCode::INTERNAL_SERVER_ERROR
    })?;
    Ok(Json(results))
}

/// Cross-reference categories between Wikidata and Wikipedia
#[utoipa::path(
    get,
    path = "/cross_categories/{category_item}/{language}/{depth}",
    responses((status = 200, description = "Cross-category results"))
)]
async fn cross_cats(
    Path((category_item, language, depth)): Path<(String, String, u32)>,
) -> Result<impl IntoResponse, StatusCode> {
    tracing::info!("cross_cats: {category_item} lang={language} depth={depth}");
    let results = CrossCats::cross_cats(&category_item, depth, &language).await?;
    Ok(Json(results))
}

/// Look up a book by ISBN and generate a Wikidata item
#[utoipa::path(
    get,
    path = "/isbn/isbn/{isbn}",
    responses((
        status = 200,
        description = "Generated Wikidata item, and `existing_items`: Wikidata items that \
            sources say already represent this edition, to check before creating a new one"
    ))
)]
async fn isbn_isbn(Path(isbn): Path<String>) -> Result<impl IntoResponse, StatusCode> {
    tracing::info!("isbn_isbn: {isbn}");
    let mut isbn2wiki = ISBN2wiki::new(&isbn).ok_or_else(|| {
        tracing::warn!("isbn_isbn: invalid ISBN {isbn}");
        StatusCode::NOT_FOUND
    })?;
    isbn2wiki.retrieve().await.map_err(|e| {
        tracing::warn!("isbn_isbn retrieve failed for {isbn}: {e}");
        StatusCode::BAD_GATEWAY
    })?;
    let ret = isbn2wiki.generate_item().map_err(|e| {
        tracing::error!("isbn_isbn generate_item failed for {isbn}: {e}");
        StatusCode::INTERNAL_SERVER_ERROR
    })?;
    let ret = json!({"item": ret, "existing_items": isbn2wiki.existing_items()});
    Ok(Json(ret))
}

/// Look up an existing Wikidata item by ISBN and generate a patch
#[utoipa::path(
    get,
    path = "/isbn/item/{item}",
    responses((status = 200, description = "Patch for the Wikidata item"))
)]
async fn isbn_item(Path(item): Path<String>) -> Result<impl IntoResponse, StatusCode> {
    tracing::info!("isbn_item: {item}");
    if item.parse::<ItemId>().is_err() {
        tracing::warn!("isbn_item: invalid item {item}");
        return Err(StatusCode::NOT_FOUND);
    }
    let Some(isbn2wiki) = isbn_data_for_item(&item).await? else {
        return Ok(Json(vec![])); // Nothing to patch
    };
    let patch = isbn2wiki.generate_patch(&item).map_err(|e| {
        tracing::error!("isbn_item generate_patch failed for {item}: {e}");
        StatusCode::INTERNAL_SERVER_ERROR
    })?;
    Ok(Json(patch.patch().to_owned()))
}

/// The item's ISBN data from all sources; `Ok(None)` if the item has no ISBN,
/// or an error if loading the item or querying sources failed.
async fn isbn_data_for_item(item: &str) -> Result<Option<ISBN2wiki>, StatusCode> {
    let Some(mut isbn2wiki) = ISBN2wiki::new_from_item(item).await.map_err(|e| {
        tracing::warn!("isbn_item: cannot load item {item}: {e}");
        StatusCode::BAD_GATEWAY
    })?
    else {
        tracing::info!("isbn_item: no ISBN loaded from {item}");
        return Ok(None);
    };
    isbn2wiki.retrieve().await.map_err(|e| {
        tracing::warn!("isbn_item retrieve failed for {item}: {e}");
        StatusCode::BAD_GATEWAY
    })?;
    Ok(Some(isbn2wiki))
}

/// Search VIAF for names and return matching Wikidata items
#[utoipa::path(
    get,
    path = "/viaf_search/{query}",
    responses((status = 200, description = "VIAF search results"))
)]
async fn viaf_search(Path(query): Path<String>) -> Result<impl IntoResponse, StatusCode> {
    tracing::info!("viaf_search: {query}");
    let results = crate::viaf::search_viaf_for_local_names(&query)
        .await
        .map_err(|e| {
            tracing::warn!("viaf_search failed for {query}: {e}");
            StatusCode::BAD_GATEWAY
        })?;
    Ok(Json(results))
}

/// Find potential references for a Wikidata item
#[utoipa::path(
    get,
    path = "/referee/{item}",
    responses((status = 200, description = "Potential references"))
)]
async fn referee(Path(item): Path<String>) -> Result<impl IntoResponse, StatusCode> {
    tracing::info!("referee: {item}");
    let Ok(item) = item.trim().to_uppercase().parse::<ItemId>() else {
        tracing::warn!("referee: invalid item {item}");
        return Err(StatusCode::NOT_FOUND);
    };
    let referee = crate::referee::REFEREE.get().ok_or_else(|| {
        tracing::error!("referee not initialized");
        StatusCode::INTERNAL_SERVER_ERROR
    })?;
    let results = referee
        .get_potential_references(&item.to_string())
        .await
        .map_err(|e| {
            tracing::warn!("referee get_potential_references failed for {item}: {e}");
            StatusCode::BAD_GATEWAY
        })?;
    Ok(Json(results))
}

/// Get the country for a location item in a given year
#[utoipa::path(
    get,
    path = "/country_year/{item}/{year}",
    responses((status = 200, description = "Country statements"))
)]
async fn country_year(
    Path((item, year)): Path<(String, i32)>,
) -> Result<impl IntoResponse, StatusCode> {
    tracing::info!("country_year: {item} year={year}");
    let statements = Location::country_for_location_and_date(&item, year).await?;
    Ok(Json(statements))
}

/// Get the country for a location item in a given year with a specific property
#[utoipa::path(
    get,
    path = "/country_year/{item}/{year}/{property}",
    responses((status = 200, description = "Country statements with custom property"))
)]
async fn country_year_property(
    Path((item, year, property)): Path<(String, i32, String)>,
) -> Result<impl IntoResponse, StatusCode> {
    tracing::info!("country_year_property: {item} year={year} prop={property}");
    let property = property.to_uppercase();
    let mut statements = Location::country_for_location_and_date(&item, year).await?;
    for statement in &mut statements {
        statement.set_property(&property);
    }
    Ok(Json(statements))
}

impl Server {
    #![allow(clippy::print_stdout)]
    // False positive: the reported complexity comes from `.await`/`?` desugaring,
    // and does not drop even when the body is reduced to `Ok(())`.
    #[allow(clippy::cognitive_complexity)]
    pub async fn start() -> anyhow::Result<()> {
        // Errors only, unless `RUST_LOG` says otherwise.
        wikimisc::logging::Logging::new()
            .default_filter("error")
            .init();
        crate::metrics::start_telemetry();

        // Most endpoints work without the databases, e.g. locally.
        if let Err(e) = crate::database::check() {
            tracing::error!("{e:#}");
        }

        // Initialize the shared Referee (fetches siteinfo from Wikidata) before accepting requests.
        tracing::info!("initializing Referee...");
        crate::referee::init_referee().await?;
        tracing::info!("Referee initialized");

        let app = Self::router();

        let addr = Self::get_server_address();
        tracing::debug!("listening on {addr}");
        println!("listening on http://{addr}");
        let listener = tokio::net::TcpListener::bind(addr).await?;
        tracing::info!("startup complete");
        // Drains requests in flight on SIGTERM, then sends the final telemetry push.
        server::serve(listener, app).await?;
        Ok(())
    }

    fn router() -> Router {
        let rate_limit = RateLimiter::new(RATE_LIMIT_MAX_REQUESTS, RATE_LIMIT_WINDOW);

        let rate_limited_cached = Self::cached(
            Router::new()
                .route("/referee/{item}", get(referee))
                .route("/isbn/item/{item}", get(isbn_item))
                .route("/isbn/isbn/{isbn}", get(isbn_isbn))
                .route("/viaf_search/{query}", get(viaf_search)),
        )
        .layer(middleware::from_fn_with_state(
            rate_limit,
            rate_limit_middleware,
        ));

        let cached = Self::cached(
            Router::new()
                .route("/initial_search/{query}", get(initial_search))
                .route("/name_gender/{name}", get(name_gender))
                .route(
                    "/cross_categories/{category_item}/{language}/{depth}",
                    get(cross_cats),
                ),
        );

        let routes = Router::new()
            .merge(SwaggerUi::new("/swagger-ui").url("/openapi.json", ApiDoc::openapi()))
            .route("/", get(root))
            .route("/healthz", get(healthz))
            .route("/metrics", get(crate::metrics::metrics_handler))
            .route("/P131/{latitude}/{longitude}", get(p131))
            .route("/country_year/{item}/{year}", get(country_year))
            .route("/change_wiki/{from}/{to}", post(change_wiki))
            .route(
                "/country_year/{item}/{year}/{property}",
                get(country_year_property),
            )
            .merge(rate_limited_cached)
            .merge(cached);
        Self::add_middleware(routes)
    }

    fn cached(routes: Router) -> Router {
        routes.layer(SetResponseHeaderLayer::overriding(
            CACHE_CONTROL,
            HeaderValue::from_static("public, max-age=300"),
        ))
    }

    /// Wraps `routes` in the middleware every request passes through.
    fn add_middleware(routes: Router) -> Router {
        // Backstop: no request may occupy a connection indefinitely.
        let routes = server::timeout(routes, REQUEST_TIMEOUT, StatusCode::REQUEST_TIMEOUT);
        // Tracing, compression, and a panicking handler becomes a 500 rather
        // than a dropped connection.
        let routes = server::standard_layers(routes)
            // Outside the timeout and the panic catcher, so timed-out and
            // panicked requests are counted too.
            .layer(middleware::from_fn(crate::metrics::middleware));
        // Only traffic from Wikimedia sites (over https) and Toolforge.
        server::cors_wikimedia(
            routes,
            server::WikimediaCors {
                credentials: false,
                allow_localhost: false,
            },
        )
    }

    /// `WD_INFERNAL_ADDRESS` (default: all interfaces) and `WD_INFERNAL_PORT`.
    fn get_server_address() -> SocketAddr {
        server::listen_addr("WD_INFERNAL", DEFAULT_PORT)
    }
}

#[derive(OpenApi)]
#[openapi(
    paths(
        root,
        healthz,
        p131,
        name_gender,
        country_year,
        country_year_property,
        referee,
        viaf_search,
        isbn_item,
        isbn_isbn,
        initial_search,
        change_wiki,
        cross_cats,
        crate::metrics::metrics_handler,
    ),
    components(schemas()),
    info(title = "Wikidata Infernal API", version = "0.1.0")
)]
struct ApiDoc;

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::Ordering;

    /// The `Access-Control-Allow-Origin` the router answers a preflight
    /// request from `origin` with, if any.
    async fn preflight_allowed_origin(origin: &str) -> Option<String> {
        use axum::body::Body;
        use axum::http::{Method, Request, header};
        use tower::ServiceExt;

        let request = Request::builder()
            .method(Method::OPTIONS)
            .uri("/healthz")
            .header(header::ORIGIN, origin)
            .header(header::ACCESS_CONTROL_REQUEST_METHOD, "POST")
            .header(
                header::ACCESS_CONTROL_REQUEST_HEADERS,
                "content-type,api-user-agent",
            )
            .body(Body::empty())
            .unwrap();
        let response = Server::router().oneshot(request).await.unwrap();
        response
            .headers()
            .get(header::ACCESS_CONTROL_ALLOW_ORIGIN)
            .map(|value| value.to_str().unwrap().to_string())
    }

    #[tokio::test]
    async fn test_cors_accepts_wikimedia_and_toolforge() {
        for origin in [
            "https://www.wikidata.org",
            "https://wikidata.org",
            "https://en.wikipedia.org",
            "https://test.wikidata.org",
            "https://wd-infernal.toolforge.org",
            "https://commons.wikimedia.org",
        ] {
            assert_eq!(
                preflight_allowed_origin(origin).await.as_deref(),
                Some(origin),
                "{origin} should be allowed"
            );
        }
    }

    #[tokio::test]
    async fn test_cors_rejects_others() {
        for origin in [
            "https://evil.com",
            "https://wikidata.org.evil.com",
            "https://notwikipedia.org",
            "https://wikipedia.org.co",
            "http://en.wikipedia.org",
            "http://localhost:8000",
        ] {
            assert_eq!(
                preflight_allowed_origin(origin).await,
                None,
                "{origin} should be rejected"
            );
        }
    }

    // Upstream failures give an empty array, but malformed input stays a 404.
    // These return before any network access.
    fn status<T>(result: Result<T, StatusCode>) -> StatusCode {
        result.map(|_| ()).unwrap_err()
    }

    #[tokio::test]
    async fn test_array_endpoints_reject_invalid_items() {
        for item in ["foo", "Q", "Q0", "P31", "Q1/../x"] {
            assert_eq!(
                status(isbn_item(Path(item.into())).await),
                StatusCode::NOT_FOUND
            );
            assert_eq!(
                status(referee(Path(item.into())).await),
                StatusCode::NOT_FOUND
            );
        }
    }

    #[test]
    fn test_router_builds() {
        // axum validates route paths when they are added, panicking on invalid
        // or conflicting ones (e.g. pre-0.8 `/:param` syntax).
        let _ = Server::router();
    }

    #[test]
    fn test_items2table_empty_slice() {
        let html = items2table(&[]);
        // Must still produce a valid table shell
        assert!(html.contains("<table"), "should contain opening table tag");
        assert!(html.contains("<tbody></tbody>"), "tbody should be empty");
    }

    #[test]
    fn test_items2table_single_item() {
        let html = items2table(&["Q42".to_string()]);
        // Row number starts at 1
        assert!(html.contains("<th>1</th>"), "first row number should be 1");
        // The item ID appears as the q= attribute value
        assert!(
            html.contains("q='Q42'"),
            "item ID should appear as q= attribute"
        );
        // The item ID appears as link text
        assert!(html.contains(">Q42<"), "item ID should appear as link text");
        // The item ID appears inside <tt> for the raw ID column
        assert!(
            html.contains("<tt>Q42</tt>"),
            "item ID should appear in <tt>"
        );
    }

    #[test]
    fn test_items2table_multiple_items_numbered_correctly() {
        let items: Vec<String> = ["Q1", "Q2", "Q3"].iter().map(|s| s.to_string()).collect();
        let html = items2table(&items);
        assert!(
            html.contains("<th>1</th>"),
            "first row should be numbered 1"
        );
        assert!(
            html.contains("<th>2</th>"),
            "second row should be numbered 2"
        );
        assert!(
            html.contains("<th>3</th>"),
            "third row should be numbered 3"
        );
        assert!(
            !html.contains("<th>4</th>"),
            "should not have a fourth row number"
        );
    }

    #[test]
    fn test_items2table_escapes_items() {
        let html = items2table(&["Q1'><script>".to_string()]);
        assert!(!html.contains("<script>"), "{html}");
        assert!(html.contains("&lt;script&gt;"), "{html}");
    }

    #[test]
    fn test_items2table_all_items_present() {
        let items: Vec<String> = ["Q10", "Q20"].iter().map(|s| s.to_string()).collect();
        let html = items2table(&items);
        assert!(html.contains("Q10"), "Q10 should be present");
        assert!(html.contains("Q20"), "Q20 should be present");
    }

    #[test]
    fn test_items2table_table_structure() {
        let html = items2table(&["Q1".to_string()]);
        // Must have a striped Bootstrap table class
        assert!(
            html.contains("table-striped"),
            "table should have table-striped class"
        );
        // Must have thead with the six column headers
        assert!(html.contains("<thead>"), "should have thead");
        assert!(html.contains("Label"), "should have Label header");
        assert!(html.contains("Item"), "should have Item header");
        assert!(
            html.contains("Description"),
            "should have Description header"
        );
        assert!(html.contains("Born"), "should have Born header");
        assert!(html.contains("Died"), "should have Died header");
        // Must have tbody
        assert!(html.contains("<tbody>"), "should have tbody");
    }

    #[test]
    fn test_items2table_rows_separated_by_newlines() {
        let items: Vec<String> = ["Q1", "Q2"].iter().map(|s| s.to_string()).collect();
        let html = items2table(&items);
        // The two <tr> blocks must be joined by a newline (from .join("\n"))
        assert!(
            html.contains("</tr>\n<tr>"),
            "rows should be separated by newlines"
        );
    }

    #[tokio::test]
    async fn test_panicking_handler_returns_500_and_is_counted() {
        async fn boom() -> &'static str {
            panic!("deliberate test panic");
        }
        let app = Server::add_middleware(Router::new().route("/boom", get(boom)));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/boom", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await });

        let errors_before = crate::metrics::ERROR_RESPONSES.load(Ordering::Relaxed);
        for _ in 0..2 {
            // The second round checks the server survived the first panic.
            let status = reqwest::get(&url).await.unwrap().status();
            assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
        }
        assert!(crate::metrics::ERROR_RESPONSES.load(Ordering::Relaxed) >= errors_before + 2);
    }

    #[test]
    fn test_get_server_address_matches_env_or_default() {
        let expected_ip: std::net::IpAddr = std::env::var("WD_INFERNAL_ADDRESS")
            .ok()
            .and_then(|v| v.trim().parse().ok())
            .unwrap_or([0, 0, 0, 0].into());
        let expected_port: u16 = std::env::var("WD_INFERNAL_PORT")
            .ok()
            .and_then(|v| v.trim().parse().ok())
            .unwrap_or(8000);
        assert_eq!(
            Server::get_server_address(),
            SocketAddr::new(expected_ip, expected_port),
            "all interfaces and port 8000, unless WD_INFERNAL_ADDRESS/WD_INFERNAL_PORT say otherwise"
        );
    }

    #[test]
    fn test_search_results_page_escapes_query() {
        let query = "\"><script>alert(1)</script>'";
        for items in [vec![], vec!["Q42".to_string()]] {
            let html = search_results_page(query, &items);
            assert!(!html.contains("<script>alert"), "{html}");
            assert!(!html.contains("value=\"\">"), "{html}");
            assert!(html.contains("value=\"&quot;&gt;&lt;script&gt;"), "{html}");
        }
        assert!(search_results_page(query, &[]).contains("No results found"));
        assert!(search_results_page(query, &["Q42".to_string()]).contains("<tt>Q42</tt>"));
    }

    #[tokio::test]
    async fn test_rate_limiter_allows_limit_then_rejects() {
        let limiter = RateLimiter::new(2, Duration::from_millis(20));
        assert!(limiter.check().await);
        assert!(limiter.check().await);
        assert!(
            !limiter.check().await,
            "third request within the window is limited"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(limiter.check().await, "window has elapsed");
    }

    #[tokio::test]
    async fn test_rate_limiter_zero_limit_rejects_all() {
        let limiter = RateLimiter::new(0, RATE_LIMIT_WINDOW);
        assert!(!limiter.check().await);
    }

    #[tokio::test]
    async fn test_rate_limit_middleware_returns_429_after_limit() {
        use axum::body::Body;
        use axum::http::Request;
        use tower::ServiceExt;

        async fn ok() -> &'static str {
            "ok"
        }
        let app = Router::new()
            .route("/", get(ok))
            .layer(middleware::from_fn_with_state(
                RateLimiter::new(1, RATE_LIMIT_WINDOW),
                rate_limit_middleware,
            ));
        let request = || Request::builder().uri("/").body(Body::empty()).unwrap();
        assert_eq!(
            app.clone().oneshot(request()).await.unwrap().status(),
            StatusCode::OK
        );
        assert_eq!(
            app.clone().oneshot(request()).await.unwrap().status(),
            StatusCode::TOO_MANY_REQUESTS
        );
    }
}

pub mod auth;
pub mod canonical;
pub mod capabilities;
pub mod channel_rules;
pub mod domain;
pub mod errors;
pub mod evaluations;
pub mod fetcher;
pub mod gateway;
pub mod gateway_eval {
    pub use crate::evaluations::*;
    pub use crate::gateway::*;
}
pub mod ingest;
pub mod migrations;
pub mod policy_health;
pub mod resources;
pub mod rp_sync;
pub mod scans;
pub mod sources;
pub mod store;
pub mod upstream;
pub mod validation;

pub const OPENAPI_SPEC: &str = include_str!("../../docs/openapi.json");

use crate::auth::{
    authenticate, authorize, bootstrap, issue_token, login, revoke_token, source_identity,
    AuthContext,
};
use crate::canonical::now_iso;
use crate::capabilities::{
    execute_capability, find_capability_by_route, mcp_handle, route_matches,
};
use crate::channel_rules::{
    channel_headers, is_removed, non_empty_str, rp_channels, str_field,
};
use crate::domain::{day_key, url_host_with_port, url_origin};
use crate::errors::{public_value, Problem};
use crate::evaluations::{
    eval_prepare, eval_result, eval_work, op_drain, scheduler_tick,
};
use crate::fetcher::{Fetcher, ReqwestFetcher};
use crate::gateway::op_recover;
use crate::ingest::{
    bookmark_browser_jobs, bookmark_claim, bookmark_finish, bookmark_ingest, bookmark_outcome,
    has_bookmark_work, ingest_accounts, ingest_hub_credentials, ingest_hub_inventory,
    ingest_rp_calls, reconcile_web_accounts,
};
use crate::migrations::run_startup_migrations;
use crate::policy_health::checkin_execution_policy;
use crate::resources::{
    call_report, public_channel, reconcile_account_state, save_credential, update_resource,
    CallReportQuery, Snapshot,
};
use crate::store::Store;
use crate::upstream::{distribution_acknowledge, distribution_claim, distribution_tick};
use crate::validation::{
    access_schema, account_event_schema, bookmark_claim_schema, bookmark_inventory_schema,
    bookmark_outcome_schema, bookmark_result_schema, connector_receipt_schema,
    hub_credentials_schema, hub_inventory_schema, ingest_schema, legacy_rp_saved_schema,
    prepare_schema, rp_archive_schema, rp_call_v1_schema, rp_call_v2_schema,
    rp_credential_schema, rp_inventory_schema, rp_resolve_schema, rp_save_schema, s_any_str,
    s_strict_obj, task_catalog_schema, task_result_schema, FieldSpec,
};
use axum::body::{Body, Bytes};
use axum::extract::{DefaultBodyLimit, Extension, Path as AxumPath, State};
use axum::http::{header, HeaderMap, HeaderValue, Method, Request, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use axum::routing::{any, get, post};
use axum::{Json, Router};
use chrono::Utc;
use rusqlite::{params, OptionalExtension};
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::future::Future;
use std::io::{Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering as AtomicOrdering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::Duration;
use tower::{Layer, Service};

pub struct AppOptions {
    pub dir: PathBuf,
    pub dist_dir: Option<PathBuf>,
    pub fetcher: Option<Arc<dyn Fetcher>>,
    pub allow_gateway_writes: bool,
    pub worker: bool,
}

pub struct AppState {
    pub store: Arc<Mutex<Store>>,
    pub fetcher: Arc<dyn Fetcher>,
    pub allow_gateway_writes: bool,
    pub worker: bool,
    pub dist_dir: PathBuf,
    pub drain_running: AtomicBool,
    pub drain_closed: AtomicBool,
    pub dist_running: AtomicBool,
    pub dist_last_tick_ms: AtomicI64,
    pub sched_last_minute: AtomicI64,
    pub in_flight_api: AtomicI64,
    pub render_sem: tokio::sync::Semaphore,
    pub preparing_runs: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
}

#[derive(Clone)]
pub struct ReqSessionInfo {
    pub has_session_cookie: bool,
    pub cookie_value: Option<String>,
}

pub struct AppHandle {
    pub state: Arc<AppState>,
    pub service: SecurityService<Router>,
    worker_task: Mutex<Option<tokio::task::JoinHandle<()>>>,
}

impl AppHandle {
    pub async fn drain(&self) {
        op_drain(
            &self.state.store,
            &self.state.fetcher,
            self.state.allow_gateway_writes,
            &self.state.drain_running,
            &self.state.drain_closed,
        )
        .await;
    }

    pub async fn shutdown(&self) {
        let handle_opt = self.worker_task.lock().unwrap().take();
        if let Some(h) = handle_opt {
            h.abort();
            let _ = h.await;
        }
        self.state.drain_closed.store(true, AtomicOrdering::SeqCst);
        while self.state.drain_running.load(AtomicOrdering::SeqCst)
            || self.state.dist_running.load(AtomicOrdering::SeqCst)
        {
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    }

    pub async fn inject(&self, req: Request<Body>) -> Response {
        use tower::ServiceExt;
        self.service
            .clone()
            .oneshot(req)
            .await
            .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
    }
}

fn resolve_default_dist() -> PathBuf {
    if let Ok(env_d) = std::env::var("DIST_DIR") {
        if !env_d.is_empty() {
            return PathBuf::from(env_d);
        }
    }
    let local = PathBuf::from("./dist");
    if local.exists() {
        return local;
    }
    let parent = PathBuf::from("../dist");
    if parent.exists() {
        return parent;
    }
    local
}

pub fn create_app(opts: AppOptions) -> Result<AppHandle, Problem> {
    let mut store = Store::open(&opts.dir)?;
    bootstrap(&mut store, &opts.dir)?;
    run_startup_migrations(&mut store)?;
    reconcile_account_state(&mut store, &[])?;
    reconcile_web_accounts(&mut store)?;
    op_recover(&mut store)?;
    store.release_memory();

    let fetcher = opts
        .fetcher
        .unwrap_or_else(|| Arc::new(ReqwestFetcher::new()));
    let dist_dir = opts.dist_dir.unwrap_or_else(resolve_default_dist);
    let store_arc = Arc::new(Mutex::new(store));

    let state = Arc::new(AppState {
        store: store_arc,
        fetcher,
        allow_gateway_writes: opts.allow_gateway_writes,
        worker: opts.worker,
        dist_dir,
        drain_running: AtomicBool::new(false),
        drain_closed: AtomicBool::new(false),
        dist_running: AtomicBool::new(false),
        dist_last_tick_ms: AtomicI64::new(0),
        sched_last_minute: AtomicI64::new(-1),
        in_flight_api: AtomicI64::new(0),
        render_sem: tokio::sync::Semaphore::new(1),
        preparing_runs: Mutex::new(HashMap::new()),
    });

    let router = Router::new()
        .route("/", get(web_index))
        .route("/favicon.svg", get(web_favicon))
        .route("/assets/{name}", get(web_asset))
        .route("/api/health", get(api_health))
        .route("/openapi.json", get(api_openapi))
        .route("/mcp", post(api_mcp_post).get(api_mcp_get))
        .route(
            "/api/v1/session",
            post(api_session_login).delete(api_session_logout),
        )
        .route("/api/v1/ingest", post(api_v1_ingest))
        .route("/api/v1/calls", get(api_v1_calls))
        .route("/api/v1/rp/connections", get(api_v1_rp_connections))
        .route("/api/v1/rp/{id}/config", get(api_v1_rp_config))
        .route("/api/v1/rp/calls", post(api_v1_rp_calls))
        .route("/api/v1/rp/{id}/saved", post(api_v1_rp_saved))
        .route("/api/v2/{*subpath}", any(api_v2_dispatch))
        .layer(DefaultBodyLimit::max(16 * 1024 * 1024))
        .with_state(Arc::clone(&state));

    let service = SecurityLayer {
        state: Arc::clone(&state),
    }
    .layer(router);

    let worker_handle = if opts.worker {
        let st = Arc::clone(&state);
        Some(tokio::spawn(async move {
            let mut interval = tokio::time::interval(Duration::from_secs(1));
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                interval.tick().await;
                if st.drain_closed.load(AtomicOrdering::SeqCst) {
                    break;
                }
                {
                    let mut store = st.store.lock().unwrap();
                    if let Err(e) = scheduler_tick(
                        &mut store,
                        st.allow_gateway_writes,
                        &st.sched_last_minute,
                    ) {
                        eprintln!("{}", e.formatted_message());
                    }
                }
                let st_dist = Arc::clone(&st);
                tokio::spawn(async move {
                    if let Err(e) = distribution_tick(
                        &st_dist.store,
                        st_dist.fetcher.as_ref(),
                        st_dist.allow_gateway_writes,
                        &st_dist.dist_running,
                        &st_dist.dist_last_tick_ms,
                    )
                    .await
                    {
                        eprintln!("{}", e.formatted_message());
                    }
                });
                let st_drain = Arc::clone(&st);
                tokio::spawn(async move {
                    op_drain(
                        &st_drain.store,
                        &st_drain.fetcher,
                        st_drain.allow_gateway_writes,
                        &st_drain.drain_running,
                        &st_drain.drain_closed,
                    )
                    .await;
                });
            }
        }))
    } else {
        None
    };

    Ok(AppHandle {
        state,
        service,
        worker_task: Mutex::new(worker_handle),
    })
}

// --- Outer HTTP Security Layer (http-security.mjs) ---

#[derive(Clone)]
pub struct SecurityLayer {
    pub state: Arc<AppState>,
}

impl<S> Layer<S> for SecurityLayer {
    type Service = SecurityService<S>;

    fn layer(&self, inner: S) -> Self::Service {
        SecurityService {
            inner,
            state: Arc::clone(&self.state),
        }
    }
}

#[derive(Clone)]
pub struct SecurityService<S> {
    inner: S,
    state: Arc<AppState>,
}

fn decode_uri_path(raw_path: &str) -> Option<String> {
    if !raw_path.contains('%') {
        return None;
    }
    let bytes = raw_path.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(h1), Some(h2)) = (
                (bytes[i + 1] as char).to_digit(16),
                (bytes[i + 2] as char).to_digit(16),
            ) {
                let decoded = ((h1 << 4) | h2) as u8;
                // Keep '%2F' and NUL encoded so path segment boundaries cannot be forged.
                if decoded != b'/' && decoded != 0 {
                    out.push(decoded);
                    i += 3;
                    continue;
                }
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8(out).ok()
}

fn extract_cookie(headers: &HeaderMap, name: &str) -> Option<String> {
    for val in headers.get_all(header::COOKIE) {
        let Ok(s) = val.to_str() else {
            continue;
        };
        for part in s.split(';') {
            let trimmed = part.trim();
            if let Some((k, v)) = trimmed.split_once('=') {
                if k.trim() == name {
                    return Some(v.trim().to_string());
                }
            }
        }
    }
    None
}

fn same_host(origin: &str, host_hdr: Option<&str>) -> bool {
    let Some(host) = host_hdr.filter(|s| !s.is_empty()) else {
        return false;
    };
    let Some(orig_host) = url_host_with_port(origin) else {
        return false;
    };
    orig_host.eq_ignore_ascii_case(host)
}

fn attach_cors(resp: &mut Response, allow_origin: Option<&str>) {
    let Some(orig) = allow_origin else {
        return;
    };
    let Ok(orig_val) = HeaderValue::from_str(orig) else {
        return;
    };
    let h = resp.headers_mut();
    h.insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, orig_val);
    h.insert(header::VARY, HeaderValue::from_static("Origin"));
    h.insert(
        header::ACCESS_CONTROL_ALLOW_HEADERS,
        HeaderValue::from_static("Authorization,Content-Type,MCP-Protocol-Version"),
    );
    h.insert(
        header::ACCESS_CONTROL_ALLOW_METHODS,
        HeaderValue::from_static("GET,POST,PATCH,PUT,DELETE,OPTIONS"),
    );
}

impl<S> Service<Request<Body>> for SecurityService<S>
where
    S: Service<Request<Body>, Response = Response> + Clone + Send + 'static,
    S::Future: Send + 'static,
{
    type Response = Response;
    type Error = S::Error;
    type Future = Pin<Box<dyn Future<Output = Result<Self::Response, Self::Error>> + Send>>;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.inner.poll_ready(cx)
    }

    fn call(&mut self, mut req: Request<Body>) -> Self::Future {
        if let Some(decoded_path) = decode_uri_path(req.uri().path()) {
            let new_pq = match req.uri().query() {
                Some(q) => format!("{decoded_path}?{q}"),
                None => decoded_path,
            };
            if let Ok(parsed_uri) = new_pq.parse::<Uri>() {
                *req.uri_mut() = parsed_uri;
            }
        }

        let origin_opt = req
            .headers()
            .get(header::ORIGIN)
            .and_then(|v| v.to_str().ok())
            .map(String::from);
        let host_opt = req
            .headers()
            .get(header::HOST)
            .and_then(|v| v.to_str().ok())
            .map(String::from);

        let cors_origin: Option<String> = origin_opt.as_deref().and_then(|orig| {
            if orig.starts_with("chrome-extension://") || orig.starts_with("moz-extension://") {
                return Some(orig.to_string());
            }
            let store = self.state.store.lock().unwrap();
            let allowed = store
                .setting("sources")
                .and_then(|v| v.as_array().cloned())
                .unwrap_or_default()
                .iter()
                .any(|s| {
                    str_field(s, "kind") == Some("sillytavern")
                        && non_empty_str(s, "url")
                            .and_then(url_origin)
                            .as_deref()
                            == Some(orig)
                });
            if allowed {
                Some(orig.to_string())
            } else {
                None
            }
        });

        if req.method() == Method::OPTIONS {
            let mut resp = StatusCode::NO_CONTENT.into_response();
            attach_cors(&mut resp, cors_origin.as_deref());
            return Box::pin(async move { Ok(resp) });
        }

        let path = req.uri().path().to_string();
        let method = req.method().clone();
        let cookie_val = extract_cookie(req.headers(), "arc_session");
        req.extensions_mut().insert(ReqSessionInfo {
            has_session_cookie: cookie_val.as_deref().is_some_and(|s| !s.is_empty()),
            cookie_value: cookie_val.clone(),
        });

        let is_public_api = path == "/api/health"
            || (matches!(path.as_str(), "/api/v1/session" | "/api/v2/session")
                && method == Method::POST);
        let needs_auth = !is_public_api
            && (path.starts_with("/api/") || path == "/mcp" || path.starts_with("/mcp/"));

        if needs_auth {
            let bearer = req
                .headers()
                .get(header::AUTHORIZATION)
                .and_then(|v| v.to_str().ok())
                .map(|s| s.strip_prefix("Bearer ").unwrap_or(s).to_string())
                .filter(|s| !s.is_empty());
            let raw_tok = bearer.as_deref().or(cookie_val.as_deref());
            let auth_res = {
                let store = self.state.store.lock().unwrap();
                authenticate(&store, raw_tok)
            };
            let auth = match auth_res {
                Ok(a) => a,
                Err(prob) => {
                    let mut resp = prob.into_response();
                    attach_cors(&mut resp, cors_origin.as_deref());
                    return Box::pin(async move { Ok(resp) });
                }
            };

            let foreign = origin_opt
                .as_deref()
                .is_some_and(|orig| !same_host(orig, host_opt.as_deref()));
            if foreign && bearer.is_none() && !matches!(method, Method::GET | Method::HEAD) {
                let mut resp = Problem::new(403, "管理会话来源不一致").into_response();
                attach_cors(&mut resp, cors_origin.as_deref());
                return Box::pin(async move { Ok(resp) });
            }
            if foreign && (path == "/mcp" || path.starts_with("/mcp/")) {
                let mut resp = Problem::new(403, "MCP 请求来源不一致").into_response();
                attach_cors(&mut resp, cors_origin.as_deref());
                return Box::pin(async move { Ok(resp) });
            }
            req.extensions_mut().insert(auth);
        }

        let is_api_req =
            path.starts_with("/api/") || path == "/mcp" || path.starts_with("/mcp/");
        let content_len = req
            .headers()
            .get(header::CONTENT_LENGTH)
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.parse::<usize>().ok())
            .unwrap_or(0);

        struct ApiMemGuard {
            state: Option<Arc<AppState>>,
            large_req: bool,
        }
        impl Drop for ApiMemGuard {
            fn drop(&mut self) {
                if let Some(st) = self.state.take() {
                    let prev = st.in_flight_api.fetch_sub(1, AtomicOrdering::SeqCst);
                    if prev <= 1 || self.large_req {
                        #[cfg(target_os = "linux")]
                        if let Ok(rt) = tokio::runtime::Handle::try_current() {
                            let st_cl = Arc::clone(&st);
                            let force_trim = self.large_req;
                            rt.spawn(async move {
                                tokio::task::yield_now().await;
                                if force_trim
                                    || st_cl.in_flight_api.load(AtomicOrdering::SeqCst) == 0
                                {
                                    if let Ok(s) = st_cl.store.try_lock() {
                                        s.release_memory();
                                    }
                                    unsafe {
                                        libc::malloc_trim(0);
                                    }
                                }
                            });
                        } else {
                            if let Ok(s) = st.store.try_lock() {
                                s.release_memory();
                            }
                            unsafe {
                                libc::malloc_trim(0);
                            }
                        }
                    }
                }
            }
        }

        let guard = if is_api_req {
            self.state.in_flight_api.fetch_add(1, AtomicOrdering::SeqCst);
            ApiMemGuard {
                state: Some(Arc::clone(&self.state)),
                large_req: content_len > 64 * 1024,
            }
        } else {
            ApiMemGuard {
                state: None,
                large_req: false,
            }
        };

        let fut = self.inner.call(req);
        Box::pin(async move {
            let _guard = guard;
            let mut resp = fut.await?;
            attach_cors(&mut resp, cors_origin.as_deref());
            Ok(resp)
        })
    }
}

// --- Static Web Handlers (web.mjs) ---

async fn serve_static_file(path: PathBuf, content_type: &'static str, immutable: bool) -> Response {
    match std::fs::read(&path) {
        Ok(bytes) => {
            let cc = if immutable {
                "public, max-age=31536000, immutable"
            } else {
                "no-cache"
            };
            (
                StatusCode::OK,
                [
                    (header::CONTENT_TYPE, content_type),
                    (header::CACHE_CONTROL, cc),
                ],
                bytes,
            )
                .into_response()
        }
        Err(_) => (
            StatusCode::NOT_FOUND,
            Json(json!({ "message": "页面尚未构建，请先运行 npm run build" })),
        )
            .into_response(),
    }
}

async fn web_index(State(state): State<Arc<AppState>>) -> Response {
    serve_static_file(
        state.dist_dir.join("index.html"),
        "text/html; charset=utf-8",
        false,
    )
    .await
}

async fn web_favicon(State(state): State<Arc<AppState>>) -> Response {
    serve_static_file(
        state.dist_dir.join("favicon.svg"),
        "image/svg+xml",
        false,
    )
    .await
}

async fn web_asset(
    State(state): State<Arc<AppState>>,
    AxumPath(name): AxumPath<String>,
) -> Response {
    let valid_basename = Path::new(&name)
        .file_name()
        .and_then(|s| s.to_str())
        .is_some_and(|b| b == name)
        && !name.contains('/')
        && !name.contains('\\');
    if !valid_basename {
        return StatusCode::NOT_FOUND.into_response();
    }
    let ctype = if name.ends_with(".js") {
        "text/javascript; charset=utf-8"
    } else if name.ends_with(".css") {
        "text/css; charset=utf-8"
    } else {
        "application/octet-stream"
    };
    serve_static_file(state.dist_dir.join("assets").join(&name), ctype, true).await
}

// --- Core & Session & MCP Handlers ---

fn parse_json_body(bytes: &Bytes) -> Result<Value, Problem> {
    if bytes.is_empty() {
        return Ok(json!({}));
    }
    serde_json::from_slice(bytes).map_err(|_| Problem::new(400, "参数不正确：JSON 格式无效"))
}

fn parse_query_map(uri: &Uri) -> Map<String, Value> {
    let mut m = Map::new();
    if let Some(q) = uri.query() {
        for (k, v) in url::form_urlencoded::parse(q.as_bytes()) {
            m.insert(k.into_owned(), Value::String(v.into_owned()));
        }
    }
    m
}

async fn api_health(State(state): State<Arc<AppState>>) -> Json<Value> {
    Json(json!({
        "status": "ok",
        "version": "2.0.0",
        "gatewayWrites": state.allow_gateway_writes,
        "worker": state.worker,
    }))
}

async fn api_openapi() -> Response {
    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, "application/json; charset=utf-8")],
        OPENAPI_SPEC,
    )
        .into_response()
}

async fn api_session_login(
    State(state): State<Arc<AppState>>,
    body: Bytes,
) -> Result<Response, Problem> {
    let val = parse_json_body(&body)?;
    let parsed = s_strict_obj(vec![FieldSpec::req("password", s_any_str())]).parse(&val)?;
    let pw = str_field(&parsed, "password").unwrap_or("");
    let token = {
        let mut store = state.store.lock().unwrap();
        login(&mut store, pw)?
    };
    let cookie = format!("arc_session={token}; Max-Age=28800; Path=/; HttpOnly; SameSite=Strict");
    Ok((
        StatusCode::OK,
        [(header::SET_COOKIE, cookie)],
        Json(json!({ "authenticated": true })),
    )
        .into_response())
}

async fn api_session_logout(
    State(state): State<Arc<AppState>>,
    Extension(sess): Extension<ReqSessionInfo>,
) -> Response {
    if let Some(ref tok) = sess.cookie_value {
        let mut store = state.store.lock().unwrap();
        revoke_token(&mut store, tok);
    }
    (
        StatusCode::OK,
        [(
            header::SET_COOKIE,
            "arc_session=; Max-Age=0; Path=/; Expires=Thu, 01 Jan 1970 00:00:00 GMT",
        )],
        Json(json!({ "authenticated": false })),
    )
        .into_response()
}

async fn api_mcp_get() -> Response {
    (
        StatusCode::METHOD_NOT_ALLOWED,
        [(header::ALLOW, "POST")],
        Json(json!({ "message": "无状态 MCP 使用 POST" })),
    )
        .into_response()
}

async fn api_mcp_post(
    State(state): State<Arc<AppState>>,
    Extension(auth): Extension<AuthContext>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, Problem> {
    let parsed = serde_json::from_slice::<Value>(&body)
        .map_err(|_| Problem::new(400, "参数不正确：JSON 格式无效"))?;
    let proto_ver = headers
        .get("mcp-protocol-version")
        .and_then(|v| v.to_str().ok());
    let accept = headers.get(header::ACCEPT).and_then(|v| v.to_str().ok());
    let (code, payload_opt) = mcp_handle(
        &auth,
        proto_ver,
        accept,
        &parsed,
        &state.store,
        &state.fetcher,
        state.allow_gateway_writes,
    )
    .await?;
    let status = StatusCode::from_u16(code).unwrap_or(StatusCode::OK);
    match payload_opt {
        Some(v) => Ok((status, Json(v)).into_response()),
        None => Ok(status.into_response()),
    }
}

// --- Legacy v1 Handlers (legacy.mjs & app.mjs) ---

async fn api_v1_ingest(
    State(state): State<Arc<AppState>>,
    Extension(auth): Extension<AuthContext>,
    body: Bytes,
) -> Result<Json<Value>, Problem> {
    let raw = parse_json_body(&body)?;
    let parsed = ingest_schema().parse(&raw)?;
    let source = if auth.role == "admin" {
        non_empty_str(&parsed, "source")
            .unwrap_or("all-api-hub")
            .to_string()
    } else {
        source_identity(&auth, "ingest")?
    };
    let events = parsed
        .get("events")
        .and_then(Value::as_array)
        .ok_or_else(|| Problem::new(400, "缺少来源和事件"))?;
    let mut store = state.store.lock().unwrap();
    Ok(Json(ingest_accounts(&mut store, &source, events)?))
}

async fn api_v1_calls(
    State(state): State<Arc<AppState>>,
    Extension(auth): Extension<AuthContext>,
    uri: Uri,
) -> Result<Json<Value>, Problem> {
    authorize(&auth, false)?;
    let qm = parse_query_map(&uri);
    let parse_opt_i64 = |k: &str| -> Result<Option<i64>, Problem> {
        match qm.get(k).and_then(Value::as_str).filter(|s| !s.is_empty()) {
            Some(s) => s
                .parse::<i64>()
                .map(Some)
                .map_err(|_| Problem::new(400, "参数不正确")),
            None => Ok(None),
        }
    };
    let q = CallReportQuery {
        days: parse_opt_i64("days")?,
        channel_id: qm.get("channelId").and_then(Value::as_str).map(String::from),
        model: qm.get("model").and_then(Value::as_str).map(String::from),
        application: qm
            .get("application")
            .and_then(Value::as_str)
            .map(String::from),
        source: qm.get("source").and_then(Value::as_str).map(String::from),
        origin: qm.get("origin").and_then(Value::as_str).map(String::from),
        result: qm.get("result").and_then(Value::as_str).map(String::from),
        group_by: qm.get("groupBy").and_then(Value::as_str).map(String::from),
        page: parse_opt_i64("page")?,
        limit: parse_opt_i64("limit")?,
    };
    let store = state.store.lock().unwrap();
    Ok(Json(call_report(&store, &q)?))
}

async fn api_v1_rp_connections(
    State(state): State<Arc<AppState>>,
    Extension(auth): Extension<AuthContext>,
) -> Result<Json<Value>, Problem> {
    let store = state.store.lock().unwrap();
    let list = rp_channels(&store, &auth)?;
    let snap = Snapshot::load(&store);
    let out: Vec<Value> = list
        .into_iter()
        .filter(|c| !is_removed(c))
        .map(|c| public_channel(&store, &c, Some(&snap)))
        .collect();
    Ok(Json(Value::Array(out)))
}

async fn api_v1_rp_config(
    State(state): State<Arc<AppState>>,
    Extension(auth): Extension<AuthContext>,
    AxumPath(id): AxumPath<String>,
) -> Result<Response, Problem> {
    let store = state.store.lock().unwrap();
    let c = rp_channels(&store, &auth)?
        .into_iter()
        .find(|c| str_field(c, "id") == Some(id.as_str()))
        .ok_or_else(|| Problem::new(403, "RP 连接未授权"))?;
    let key = match non_empty_str(&c, "credentialId") {
        Some(cid) => store.reveal(cid)?,
        None => None,
    };
    let hdrs = channel_headers(&store, &c);
    let mut view = public_channel(&store, &c, None)
        .as_object()
        .cloned()
        .unwrap_or_default();
    view.insert(
        "key".to_string(),
        key.map(Value::String).unwrap_or(Value::Null),
    );
    view.insert("headers".to_string(), Value::Array(hdrs));
    Ok((
        StatusCode::OK,
        [(header::CACHE_CONTROL, "no-store")],
        Json(Value::Object(view)),
    )
        .into_response())
}

async fn api_v1_rp_calls(
    State(state): State<Arc<AppState>>,
    Extension(auth): Extension<AuthContext>,
    body: Bytes,
) -> Result<Json<Value>, Problem> {
    let raw = parse_json_body(&body)?;
    let parsed = rp_call_v1_schema().parse(&raw)?;
    let mut store = state.store.lock().unwrap();
    Ok(Json(ingest_rp_calls(&mut store, &auth, &parsed)?))
}

async fn api_v1_rp_saved(
    State(state): State<Arc<AppState>>,
    Extension(auth): Extension<AuthContext>,
    AxumPath(id): AxumPath<String>,
    body: Bytes,
) -> Result<Json<Value>, Problem> {
    let raw = parse_json_body(&body)?;
    let p = legacy_rp_saved_schema().parse(&raw)?;
    let mut store = state.store.lock().unwrap();
    let old = rp_channels(&store, &auth)?
        .into_iter()
        .find(|c| str_field(c, "id") == Some(id.as_str()))
        .ok_or_else(|| Problem::new(403, "RP 连接未授权"))?;

    let ev_id = format!("sillytavern:{}", str_field(&p, "eventId").unwrap_or(""));
    let delivered: Option<String> = store
        .db
        .prepare_cached("SELECT data FROM events WHERE id=?")
        .map_err(Problem::internal)?
        .query_row(params![ev_id], |r| r.get(0))
        .optional()
        .map_err(Problem::internal)?;
    if let Some(dstr) = delivered {
        let val: Value = serde_json::from_str(&dstr).map_err(Problem::internal)?;
        return Ok(Json(val));
    }

    let old_ver = old.get("version").and_then(Value::as_i64).unwrap_or(1);
    let exp_ver = p.get("expectedVersion").and_then(Value::as_i64).unwrap_or(0);
    let patch = p.get("patch").cloned().unwrap_or_else(|| json!({}));
    if old_ver != exp_ver {
        let mut cm = old.as_object().cloned().unwrap_or_default();
        cm.insert("apply".to_string(), json!("conflict"));
        cm.insert("external".to_string(), patch.clone());
        cm.insert(
            "applyMsg".to_string(),
            json!("酒馆已保存的连接与中心版本冲突"),
        );
        store.put("channel", Value::Object(cm))?;
        return Err(Problem::with_details(
            409,
            "酒馆已保存内容保留，请选择两侧配置",
            json!({
                "current": public_channel(&store, &old, None),
                "external": patch,
            }),
        ));
    }

    let res = store.transaction(|store| {
        let patch_map = patch.as_object().cloned().unwrap_or_default();
        update_resource(store, "channel", &id, exp_ver, &patch_map)?;
        if let Some(cred) = non_empty_str(&p, "credential") {
            let cur_v = store
                .require("channel", &id)?
                .get("version")
                .and_then(Value::as_i64)
                .unwrap_or(1);
            save_credential(store, &id, cur_v, cred)?;
        }
        let saved = store.require("channel", &id)?;
        let saved_ver = saved.get("version").and_then(Value::as_i64).unwrap_or(1);
        let mut tavern = Map::new();
        tavern.insert(
            "profileId".to_string(),
            p.get("profileId").cloned().unwrap_or(Value::Null),
        );
        tavern.insert(
            "device".to_string(),
            p.get("device").cloned().unwrap_or(Value::Null),
        );
        if let Some(cur) = p.get("current") {
            tavern.insert("current".to_string(), cur.clone());
        }
        tavern.insert("lastSavedAt".to_string(), json!(now_iso()));

        let mut cm = saved.as_object().cloned().unwrap_or_default();
        cm.insert("apply".to_string(), json!("synced"));
        cm.insert("tavern".to_string(), Value::Object(tavern));
        store.put("channel", Value::Object(cm))?;
        store.set_setting("received:sillytavern", &json!(now_iso()))?;

        let latest_c = store.require("channel", &id)?;
        let result = json!({
            "acceptedVersion": saved_ver,
            "current": public_channel(store, &latest_c, None),
        });
        let now_dt = Utc::now();
        let now_s = now_iso();
        let bdate = day_key(now_dt, "Asia/Shanghai");
        let acct_id = str_field(&old, "accountId").unwrap_or("");
        let enc = serde_json::to_string(&result).map_err(Problem::internal)?;
        store
            .db
            .prepare_cached("INSERT INTO events VALUES(?,?,?,?,?)")
            .map_err(Problem::internal)?
            .execute(params![ev_id, acct_id, now_s, bdate, enc])
            .map_err(Problem::internal)?;
        Ok(result)
    })?;
    Ok(Json(res))
}

// --- Unified /api/v2/* Dispatcher (app.mjs + capabilities.mjs + rp-sync.mjs) ---

fn bookmark_browser_source(auth: &AuthContext) -> Result<String, Problem> {
    if auth.role != "connector" || auth.scope_str("target") != Some("chrome-bookmarks") {
        return Err(Problem::new(403, "需要书签执行凭据"));
    }
    Ok(auth.scope_str("sourceId").unwrap_or("").to_string())
}

fn no_store_json(val: Value) -> Response {
    (
        StatusCode::OK,
        [(header::CACHE_CONTROL, "no-store")],
        Json(val),
    )
        .into_response()
}

async fn api_v2_dispatch(
    State(state): State<Arc<AppState>>,
    AxumPath(raw_sub): AxumPath<String>,
    req: Request<Body>,
) -> Result<Response, Problem> {
    let method = req.method().clone();
    let uri = req.uri().clone();
    let sub = format!("/{}", raw_sub.trim_start_matches('/'));
    let m_str = method.as_str();

    // POST /api/v2/session is unauthenticated; extract body directly.
    if sub == "/session" && method == Method::POST {
        let body = axum::body::to_bytes(req.into_body(), 16 * 1024 * 1024)
            .await
            .map_err(|_| Problem::new(400, "请求体过大或读取失败"))?;
        return api_session_login(State(state), body).await;
    }

    let sess = req
        .extensions()
        .get::<ReqSessionInfo>()
        .cloned()
        .unwrap_or(ReqSessionInfo {
            has_session_cookie: false,
            cookie_value: None,
        });

    if sub == "/session" && method == Method::DELETE {
        return Ok(api_session_logout(State(state), Extension(sess)).await);
    }

    let auth = req
        .extensions()
        .get::<AuthContext>()
        .cloned()
        .ok_or_else(|| Problem::new(401, "请登录或提供有效访问凭据"))?;

    let body = axum::body::to_bytes(req.into_body(), 16 * 1024 * 1024)
        .await
        .map_err(|_| Problem::new(400, "请求体过大或读取失败"))?;

    // 1. Direct /api/v2 routes from app.mjs & registerRp
    match (m_str, sub.as_str()) {
        ("GET", "/session") => {
            authorize(&auth, false)?;
            return Ok(Json(json!({ "authenticated": true })).into_response());
        }
        ("POST", "/access") => {
            if auth.role != "admin" {
                return Err(Problem::new(403, "只有管理员可创建接入凭据"));
            }
            let input = access_schema().parse(&parse_json_body(&body)?)?;
            let role = str_field(&input, "role").unwrap_or("");
            let src_id = non_empty_str(&input, "sourceId");
            if matches!(role, "ingest" | "cron" | "rp" | "connector") && src_id.is_none() {
                return Err(Problem::new(400, "请绑定来源标识"));
            }
            let target = non_empty_str(&input, "target");
            let cids = input
                .get("channelIds")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let has_rp_pair = non_empty_str(&input, "rpInstanceId").is_some()
                && non_empty_str(&input, "rpUserId").is_some();
            if (role == "rp" || (role == "connector" && target == Some("sillytavern")))
                && cids.is_empty()
                && !has_rp_pair
            {
                return Err(Problem::new(400, "酒馆凭据必须绑定具体 RP 连接"));
            }
            if role == "connector" && target.is_none() {
                return Err(Problem::new(400, "执行凭据必须绑定目标"));
            }
            let mut scope = Map::new();
            if let Some(t) = input.get("target") {
                scope.insert("target".to_string(), t.clone());
            }
            if let Some(s) = input.get("sourceId") {
                scope.insert("sourceId".to_string(), s.clone());
            }
            scope.insert("channelIds".to_string(), Value::Array(cids));
            if let Some(ri) = input.get("rpInstanceId") {
                scope.insert("rpInstanceId".to_string(), ri.clone());
            }
            if let Some(ru) = input.get("rpUserId") {
                scope.insert("rpUserId".to_string(), ru.clone());
            }
            let rp_reg = role == "rp"
                && input
                    .get("rpRegistration")
                    .and_then(Value::as_bool)
                    == Some(true);
            scope.insert("rpRegistration".to_string(), json!(rp_reg));

            let mut store = state.store.lock().unwrap();
            let token = issue_token(&mut store, role, &Value::Object(scope), None)?;
            return Ok(Json(json!({ "token": token })).into_response());
        }
        ("GET", "/connector/jobs") => {
            let mut store = state.store.lock().unwrap();
            let res = if auth.scope_str("rpInstanceId").is_some() {
                rp_sync::claim(&mut store, &auth)?
            } else {
                distribution_claim(&mut store, &auth)?
            };
            return Ok(no_store_json(res));
        }
        ("POST", "/connector/receipts") => {
            let parsed = connector_receipt_schema().parse(&parse_json_body(&body)?)?;
            let mut store = state.store.lock().unwrap();
            let res = if auth.scope_str("rpInstanceId").is_some() {
                rp_sync::receipt(&mut store, &auth, &parsed)?
            } else {
                distribution_acknowledge(&mut store, &auth, &parsed)?
            };
            return Ok(Json(res).into_response());
        }
        ("GET", "/ingest/checkin-policy") => {
            let src = source_identity(&auth, "ingest")?;
            let store = state.store.lock().unwrap();
            return Ok(no_store_json(checkin_execution_policy(&store, &src)));
        }
        ("POST", "/ingest/inventory") => {
            let src = source_identity(&auth, "ingest")?;
            let parsed = hub_inventory_schema().parse(&parse_json_body(&body)?)?;
            let mut store = state.store.lock().unwrap();
            return Ok(Json(ingest_hub_inventory(&mut store, &src, &parsed)?).into_response());
        }
        ("POST", "/ingest/credentials") => {
            let src = source_identity(&auth, "ingest")?;
            let parsed = hub_credentials_schema().parse(&parse_json_body(&body)?)?;
            let mut store = state.store.lock().unwrap();
            return Ok(Json(ingest_hub_credentials(&mut store, &src, &parsed)?).into_response());
        }
        ("POST", "/ingest/events") => {
            let raw = parse_json_body(&body)?;
            let source = if auth.role == "admin" {
                non_empty_str(&raw, "source").map(String::from)
            } else {
                Some(source_identity(&auth, "ingest")?)
            };
            let Some(src) = source else {
                return Err(Problem::new(400, "缺少来源和事件"));
            };
            let Some(events_arr) = raw.get("events").and_then(Value::as_array) else {
                return Err(Problem::new(400, "缺少来源和事件"));
            };
            let ev_schema = account_event_schema();
            let mut normalized = Vec::with_capacity(events_arr.len());
            for e in events_arr {
                let unwrapped = if let Some(pl) = e.get("payload").and_then(Value::as_object) {
                    let mut m = pl.clone();
                    if let Some(eid) = e.get("eventId") {
                        m.insert("eventId".to_string(), eid.clone());
                    }
                    if let Some(oa) = e.get("occurredAt") {
                        m.insert("occurredAt".to_string(), oa.clone());
                    }
                    if let Some(kd) = e.get("kind") {
                        m.insert("kind".to_string(), kd.clone());
                    }
                    Value::Object(m)
                } else {
                    e.clone()
                };
                normalized.push(ev_schema.parse(&unwrapped)?);
            }
            let mut store = state.store.lock().unwrap();
            return Ok(Json(ingest_accounts(&mut store, &src, &normalized)?).into_response());
        }
        ("POST", "/ingest/bookmarks") => {
            let src = bookmark_browser_source(&auth)?;
            let parsed = bookmark_inventory_schema().parse(&parse_json_body(&body)?)?;
            let mut store = state.store.lock().unwrap();
            return Ok(Json(bookmark_ingest(&mut store, &src, &parsed)?).into_response());
        }
        ("GET", "/bookmark-imports/browser-jobs") => {
            let _ = bookmark_browser_source(&auth)?;
            let store = state.store.lock().unwrap();
            return Ok(Json(bookmark_browser_jobs(&store)).into_response());
        }
        ("GET", "/cron/bookmark-imports/available") => {
            let _ = source_identity(&auth, "cron")?;
            let store = state.store.lock().unwrap();
            let avail = has_bookmark_work(&store, Utc::now().timestamp_millis());
            return Ok(Json(json!({ "available": avail })).into_response());
        }
        ("POST", "/bookmark-imports/claim") => {
            let src = source_identity(&auth, "cron")?;
            let parsed = bookmark_claim_schema().parse(&parse_json_body(&body)?)?;
            let run_id = str_field(&parsed, "runId").unwrap_or("");
            let limit = parsed.get("limit").and_then(Value::as_u64).unwrap_or(3) as usize;
            let mut store = state.store.lock().unwrap();
            return Ok(Json(bookmark_claim(&mut store, &src, run_id, limit)?).into_response());
        }
        ("POST", "/cron/tasks") => {
            let src = source_identity(&auth, "cron")?;
            let parsed = task_catalog_schema().parse(&parse_json_body(&body)?)?;
            let tasks = parsed
                .get("tasks")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let mut store = state.store.lock().unwrap();
            let obs_at = now_iso();
            for task in &tasks {
                let tid = str_field(task, "id").unwrap_or("");
                let full_id = format!("{src}:{tid}");
                let mut tm = store
                    .get("task", &full_id)
                    .and_then(|v| v.as_object().cloned())
                    .unwrap_or_default();
                if let Some(in_m) = task.as_object() {
                    for (k, v) in in_m {
                        tm.insert(k.clone(), v.clone());
                    }
                }
                tm.insert("id".to_string(), json!(full_id));
                tm.insert("externalId".to_string(), json!(tid));
                tm.insert("source".to_string(), json!(src));
                tm.insert("observedAt".to_string(), json!(obs_at));
                store.put("task", Value::Object(tm))?;
            }
            store.set_setting(&format!("received:{src}"), &json!(now_iso()))?;
            return Ok(Json(json!({ "saved": tasks.len() })).into_response());
        }
        ("GET", "/cron/verification-jobs") => {
            let src = source_identity(&auth, "cron")?;
            let store = state.store.lock().unwrap();
            return Ok(Json(eval_work(&store, &src)?).into_response());
        }
        ("POST", "/cron/runs/prepare") => {
            let src = source_identity(&auth, "cron")?;
            let parsed = prepare_schema().parse(&parse_json_body(&body)?)?;
            let res = eval_prepare(
                &state.store,
                state.fetcher.as_ref(),
                state.allow_gateway_writes,
                &state.preparing_runs,
                &parsed,
                &src,
            )
            .await?;
            return Ok(Json(res).into_response());
        }
        ("POST", "/ingest/task-results") => {
            let src = source_identity(&auth, "cron")?;
            let parsed = task_result_schema().parse(&parse_json_body(&body)?)?;
            let res = eval_result(&state.store, state.fetcher.as_ref(), &parsed, &src).await?;
            return Ok(Json(res).into_response());
        }
        ("GET", "/rp/identity") => {
            return Ok(Json(rp_sync::rp_identity(&auth)?).into_response());
        }
        ("POST", "/rp/inventory") => {
            let parsed = rp_inventory_schema().parse(&parse_json_body(&body)?)?;
            let mut store = state.store.lock().unwrap();
            return Ok(Json(rp_sync::inventory(&mut store, &auth, &parsed)?).into_response());
        }
        ("POST", "/rp/saves") => {
            let parsed = rp_save_schema().parse(&parse_json_body(&body)?)?;
            let mut store = state.store.lock().unwrap();
            return Ok(Json(rp_sync::save(&mut store, &auth, &parsed)?).into_response());
        }
        ("POST", "/rp/credentials") => {
            let parsed = rp_credential_schema().parse(&parse_json_body(&body)?)?;
            let mut store = state.store.lock().unwrap();
            return Ok(Json(rp_sync::credentials(&mut store, &auth, &parsed)?).into_response());
        }
        ("POST", "/rp/archive") => {
            let parsed = rp_archive_schema().parse(&parse_json_body(&body)?)?;
            let mut store = state.store.lock().unwrap();
            return Ok(Json(rp_sync::archive(&mut store, &auth, &parsed)?).into_response());
        }
        ("POST", "/rp/resolve") => {
            let parsed = rp_resolve_schema().parse(&parse_json_body(&body)?)?;
            if auth.role != "rp" {
                return Err(Problem::new(403, "需要酒馆冲突处理权限"));
            }
            let native_id = str_field(&parsed, "nativeConnectionId").unwrap_or("");
            if non_empty_str(&parsed, "resolve").is_none() {
                return Err(Problem::new(400, "请选择冲突处理方式"));
            }
            let mut store = state.store.lock().unwrap();
            let b = rp_sync::binding_by_native(&store, &auth, native_id)?;
            let bid = str_field(&b, "id").unwrap_or("");
            let mgr_auth = AuthContext {
                role: "manage".to_string(),
                scope: json!({}),
            };
            return Ok(Json(rp_sync::edit(&mut store, &mgr_auth, bid, &parsed)?).into_response());
        }
        ("POST", "/ingest/rp-calls") => {
            let parsed = rp_call_v2_schema().parse(&parse_json_body(&body)?)?;
            let mut store = state.store.lock().unwrap();
            return Ok(Json(rp_sync::calls(&mut store, &auth, &parsed)?).into_response());
        }
        _ => {}
    }

    // Parameterized direct /api/v2 routes
    if m_str == "POST" {
        if let Some(params) = route_matches("/channels/:id/credential/copy", &sub) {
            if auth.role != "admin" || !sess.has_session_cookie {
                return Err(Problem::new(403, "请登录管理页面后复制调用 key"));
            }
            let id = &params[0].1;
            let store = state.store.lock().unwrap();
            let ch = store.require("channel", id)?;
            let key = match non_empty_str(&ch, "credentialId") {
                Some(cid) => store.reveal(cid)?,
                None => None,
            };
            let Some(k) = key.filter(|s| !s.is_empty()) else {
                return Err(Problem::new(404, "该渠道尚未保存调用 key"));
            };
            return Ok(no_store_json(json!({ "key": k })));
        }
        if let Some(params) = route_matches("/bookmark-imports/:id/browser-result", &sub) {
            let _ = bookmark_browser_source(&auth)?;
            let id = &params[0].1;
            let parsed = bookmark_outcome_schema().parse(&parse_json_body(&body)?)?;
            let mut store = state.store.lock().unwrap();
            return Ok(Json(bookmark_outcome(&mut store, id, &parsed)?).into_response());
        }
        if let Some(params) = route_matches("/bookmark-imports/:id/result", &sub) {
            let src = source_identity(&auth, "cron")?;
            let id = &params[0].1;
            let parsed = bookmark_result_schema().parse(&parse_json_body(&body)?)?;
            let mut changes = parsed.as_object().cloned().unwrap_or_default();
            let run_id = changes
                .shift_remove("runId")
                .and_then(|v| v.as_str().map(String::from))
                .unwrap_or_default();
            let mut store = state.store.lock().unwrap();
            return Ok(
                Json(bookmark_finish(&mut store, id, &src, &run_id, &changes)?).into_response(),
            );
        }
    }
    if m_str == "GET" {
        if let Some(params) = route_matches("/cron/bookmark-imports/:id", &sub) {
            let src = source_identity(&auth, "cron")?;
            let id = &params[0].1;
            let store = state.store.lock().unwrap();
            let job = store.require("bookmark-import", id)?;
            if str_field(&job, "workerSource") != Some(src.as_str()) {
                return Err(Problem::new(403, "任务不属于本执行器"));
            }
            return Ok(Json(public_value(&job)).into_response());
        }
    }

    // 2. Capability routes (/api/v2 + cap.path)
    let lookup_method = if method == Method::HEAD { "GET" } else { m_str };
    if let Some(cap) = find_capability_by_route(lookup_method, &sub) {
        let mut merged = parse_query_map(&uri);
        if !body.is_empty() {
            let bval = parse_json_body(&body)?;
            let bmap = bval
                .as_object()
                .ok_or_else(|| Problem::new(400, "参数不正确：请求体需要对象"))?;
            for (k, v) in bmap {
                merged.insert(k.clone(), v.clone());
            }
        }
        if let Some(params) = route_matches(cap.path, &sub) {
            for (k, v) in params {
                merged.insert(k, Value::String(v));
            }
        }
        let is_async_cap =
            matches!(cap.id, "sync_preview" | "sync_resolve" | "resolve_channel");
        let permit = if is_async_cap {
            None
        } else {
            state.render_sem.acquire().await.ok()
        };
        let result = execute_capability(
            cap,
            &Value::Object(merged),
            &auth,
            &state.store,
            &state.fetcher,
            state.allow_gateway_writes,
        )
        .await?;
        let json_bytes = serde_json::to_vec(&result).map_err(Problem::internal)?;
        drop(result);
        drop(permit);
        let status = if cap.accepted {
            StatusCode::ACCEPTED
        } else {
            StatusCode::OK
        };
        return Ok((
            status,
            [(header::CONTENT_TYPE, "application/json")],
            json_bytes,
        )
            .into_response());
    }

    Err(Problem::new(404, "接口不存在"))
}

// --- Built-in Healthcheck CLI Helper ---

pub fn run_healthcheck_sync(url_opt: Option<&str>) -> bool {
    let default_url;
    let raw_url = match url_opt.filter(|s| !s.is_empty()) {
        Some(u) => u,
        None => {
            let port = std::env::var("PORT").unwrap_or_else(|_| "18323".to_string());
            default_url = format!("http://127.0.0.1:{port}/api/health");
            &default_url
        }
    };
    let Ok(parsed) = url::Url::parse(raw_url) else {
        return false;
    };
    if parsed.scheme() != "http" {
        return false;
    }
    let Some(host) = parsed.host_str() else {
        return false;
    };
    let port = parsed.port().unwrap_or(80);
    let path_q = match parsed.query() {
        Some(q) => format!("{}?{q}", parsed.path()),
        None => parsed.path().to_string(),
    };
    let Ok(mut addrs) = (host, port).to_socket_addrs() else {
        return false;
    };
    let Some(addr) = addrs.next() else {
        return false;
    };
    let Ok(mut stream) = TcpStream::connect_timeout(&addr, Duration::from_secs(3)) else {
        return false;
    };
    let _ = stream.set_read_timeout(Some(Duration::from_secs(3)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(3)));
    let req = format!(
        "GET {path_q} HTTP/1.1\r\nHost: {host}:{port}\r\nConnection: close\r\n\r\n"
    );
    if stream.write_all(req.as_bytes()).is_err() {
        return false;
    }
    let mut resp = String::new();
    if stream.read_to_string(&mut resp).is_err() {
        return false;
    }
    let mut lines = resp.lines();
    let Some(status_line) = lines.next() else {
        return false;
    };
    let is_200 = status_line.starts_with("HTTP/1.1 200") || status_line.starts_with("HTTP/1.0 200");
    is_200 && resp.contains("\"status\":\"ok\"")
}

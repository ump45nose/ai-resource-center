#![allow(dead_code)]

use ai_resource_center_server::auth::issue_token;
use ai_resource_center_server::fetcher::{FetchError, Fetcher, HttpRequest, HttpResponse};
use ai_resource_center_server::resources::{create_channel, ensure_site};
use ai_resource_center_server::{create_app, AppHandle, AppOptions};
use axum::body::Body;
use axum::http::{Request, StatusCode};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap};
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use uuid::Uuid;

#[derive(Debug, Clone)]
pub struct RecordedRequest {
    pub url: String,
    pub method: String,
    pub body: Option<Value>,
    pub headers: Vec<(String, String)>,
}

pub struct MockUpstream {
    pub requests: Mutex<Vec<RecordedRequest>>,
    pub remote: Mutex<BTreeMap<i64, Value>>,
    pub tokens: Mutex<Vec<Value>>,
    pub logs: Mutex<Vec<Value>>,
    pub sequence: Mutex<i64>,
}

impl MockUpstream {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            requests: Mutex::new(Vec::new()),
            remote: Mutex::new(BTreeMap::new()),
            tokens: Mutex::new(Vec::new()),
            logs: Mutex::new(Vec::new()),
            sequence: Mutex::new(100),
        })
    }

    fn next_seq(&self) -> i64 {
        let mut s = self.sequence.lock().unwrap();
        let cur = *s;
        *s += 1;
        cur
    }
}

fn json_resp(url: &str, data: Value) -> HttpResponse {
    let mut headers = HashMap::new();
    headers.insert("content-type".to_string(), "application/json".to_string());
    HttpResponse {
        status: 200,
        url: url.to_string(),
        headers,
        body: serde_json::to_string(&data).unwrap(),
    }
}

impl Fetcher for MockUpstream {
    fn fetch<'a>(
        &'a self,
        req: HttpRequest,
    ) -> Pin<Box<dyn Future<Output = Result<HttpResponse, FetchError>> + Send + 'a>> {
        Box::pin(async move {
            let parsed_body = req
                .body
                .as_deref()
                .and_then(|b| serde_json::from_str::<Value>(b).ok());
            self.requests.lock().unwrap().push(RecordedRequest {
                url: req.url.clone(),
                method: req.method.clone(),
                body: parsed_body.clone(),
                headers: req.headers.clone(),
            });

            let u = url::Url::parse(&req.url).map_err(|e| FetchError {
                is_timeout: false,
                message: e.to_string(),
            })?;
            let host = u.host_str().unwrap_or("");
            let path = u.path();
            let method = req.method.as_str();

            if host == "gateway.test" {
                if path == "/api/status" {
                    return Ok(json_resp(
                        &req.url,
                        json!({ "data": { "version": "fixture", "log_consume_enabled": true } }),
                    ));
                }
                if path == "/api/channel/" && method == "GET" {
                    let rem = self.remote.lock().unwrap();
                    let items: Vec<Value> = rem.values().cloned().collect();
                    let total = items.len();
                    return Ok(json_resp(
                        &req.url,
                        json!({ "data": { "items": items, "total": total } }),
                    ));
                }
                if path == "/api/channel/" && method == "POST" {
                    let id = self.next_seq();
                    let mut ch = parsed_body
                        .as_ref()
                        .and_then(|b| b.get("channel"))
                        .and_then(Value::as_object)
                        .cloned()
                        .unwrap_or_default();
                    ch.insert("id".to_string(), json!(id));
                    self.remote.lock().unwrap().insert(id, Value::Object(ch));
                    return Ok(json_resp(&req.url, json!({ "success": true })));
                }
                if path == "/api/channel/" && method == "PUT" {
                    if let Some(bm) = parsed_body.as_ref().and_then(Value::as_object) {
                        let id = bm.get("id").and_then(Value::as_i64).unwrap_or(0);
                        let mut rem = self.remote.lock().unwrap();
                        let mut cur = rem
                            .get(&id)
                            .and_then(Value::as_object)
                            .cloned()
                            .unwrap_or_default();
                        for (k, v) in bm {
                            cur.insert(k.clone(), v.clone());
                        }
                        rem.insert(id, Value::Object(cur));
                    }
                    return Ok(json_resp(&req.url, json!({ "success": true })));
                }
                if let Some(rest) = path.strip_prefix("/api/channel/") {
                    if let Some(id_str) = rest.strip_suffix("/status") {
                        if let Ok(id) = id_str.parse::<i64>() {
                            let st = parsed_body
                                .as_ref()
                                .and_then(|b| b.get("status"))
                                .cloned()
                                .unwrap_or(json!(1));
                            let mut rem = self.remote.lock().unwrap();
                            if let Some(Value::Object(m)) = rem.get_mut(&id) {
                                m.insert("status".to_string(), st);
                            }
                            return Ok(json_resp(&req.url, json!({ "success": true })));
                        }
                    } else if let Ok(id) = rest.parse::<i64>() {
                        let val = self
                            .remote
                            .lock()
                            .unwrap()
                            .get(&id)
                            .cloned()
                            .unwrap_or(Value::Null);
                        return Ok(json_resp(&req.url, json!({ "data": val })));
                    }
                }
                if path == "/api/log/" {
                    let logs = self.logs.lock().unwrap().clone();
                    let total = logs.len();
                    return Ok(json_resp(
                        &req.url,
                        json!({ "data": { "items": logs, "total": total } }),
                    ));
                }
                if path == "/api/token/" && method == "POST" {
                    let id = self.next_seq();
                    let mut tok = parsed_body
                        .as_ref()
                        .and_then(Value::as_object)
                        .cloned()
                        .unwrap_or_default();
                    tok.insert("id".to_string(), json!(id));
                    self.tokens.lock().unwrap().push(Value::Object(tok));
                    return Ok(json_resp(&req.url, json!({ "success": true })));
                }
                if path == "/api/token/search" {
                    let kw = u
                        .query_pairs()
                        .find(|(k, _)| k == "keyword")
                        .map(|(_, v)| v.into_owned())
                        .unwrap_or_default();
                    let matched: Vec<Value> = self
                        .tokens
                        .lock()
                        .unwrap()
                        .iter()
                        .filter(|t| t.get("name").and_then(Value::as_str) == Some(kw.as_str()))
                        .cloned()
                        .collect();
                    return Ok(json_resp(
                        &req.url,
                        json!({ "data": { "items": matched } }),
                    ));
                }
                if path.ends_with("/key") {
                    return Ok(json_resp(
                        &req.url,
                        json!({ "data": { "key": "fixture-inference-key" } }),
                    ));
                }
                if path.starts_with("/api/token/") && method == "DELETE" {
                    return Ok(json_resp(&req.url, json!({ "success": true })));
                }
            }

            if path == "/" {
                return Ok(HttpResponse {
                    status: 503,
                    url: req.url,
                    headers: HashMap::new(),
                    body: "closed website".to_string(),
                });
            }
            if path == "/v1/models" {
                return Ok(json_resp(
                    &req.url,
                    json!({ "data": [{ "id": "model-A" }, { "id": "model-B" }] }),
                ));
            }
            if path == "/api/pricing" {
                return Ok(json_resp(
                    &req.url,
                    json!({
                        "data": [
                            { "model_name": "model-A", "enable_groups": ["default"] },
                            { "model_name": "model-B", "enable_groups": ["default"] },
                        ]
                    }),
                ));
            }
            if path == "/api/perf-metrics/summary" {
                return Ok(json_resp(
                    &req.url,
                    json!({
                        "data": {
                            "models": [{
                                "model_name": "model-A",
                                "success_rate": 99,
                                "request_count": 100,
                                "recent_success_rates": [99, 99, 100],
                            }]
                        }
                    }),
                ));
            }
            if path == "/api/perf-metrics" {
                return Ok(json_resp(
                    &req.url,
                    json!({
                        "data": {
                            "groups": [{ "group": "default", "success_rate": 99, "request_count": 100 }]
                        }
                    }),
                ));
            }
            if path == "/v1/chat/completions" {
                return Ok(json_resp(
                    &req.url,
                    json!({
                        "id": "smoke-request",
                        "choices": [{ "message": { "content": "OK" } }],
                    }),
                ));
            }

            Err(FetchError {
                is_timeout: false,
                message: format!("Unexpected fixture request {method} {}", req.url),
            })
        })
    }
}

pub struct TestResponse {
    pub status: u16,
    pub headers: HashMap<String, String>,
    pub body: String,
}

impl TestResponse {
    pub fn json(&self) -> Value {
        serde_json::from_str(&self.body)
            .unwrap_or_else(|e| panic!("invalid JSON response ({}): {}", e, self.body))
    }
}

pub struct TestFixture {
    pub dir: PathBuf,
    pub dist_dir: PathBuf,
    pub app: AppHandle,
    pub net: Arc<MockUpstream>,
    pub token: String,
    pub site: Value,
    pub account: Value,
    pub channel: Value,
}

impl TestFixture {
    pub fn new() -> Self {
        let base = std::env::temp_dir().join(format!("arc-rust-test-{}", Uuid::new_v4()));
        let dir = base.join("data");
        let dist_dir = base.join("dist");
        std::fs::create_dir_all(dist_dir.join("assets")).unwrap();
        std::fs::write(dist_dir.join("index.html"), "<!doctype html><title>ARC</title>").unwrap();
        std::fs::write(dist_dir.join("favicon.svg"), "<svg></svg>").unwrap();
        std::fs::write(dist_dir.join("assets").join("app.js"), "console.log(1);").unwrap();

        let net = MockUpstream::new();
        let fetcher: Arc<dyn Fetcher> = net.clone();
        let app = create_app(AppOptions {
            dir: dir.clone(),
            dist_dir: Some(dist_dir.clone()),
            fetcher: Some(fetcher),
            allow_gateway_writes: true,
            worker: false,
        })
        .expect("create_app failed");

        let (token, site, account, channel) = {
            let mut store = app.state.store.lock().unwrap();
            let tok = issue_token(&mut store, "admin", &json!({}), None).unwrap();
            let site = ensure_site(
                &mut store,
                &json!({ "name": "Fixture", "url": "https://upstream.test" }),
                "manual",
            )
            .unwrap();
            let account = store
                .put(
                    "account",
                    json!({
                        "id": "account",
                        "siteId": site.get("id"),
                        "name": "Account",
                        "balance": 100,
                        "unit": "credits",
                        "quota": "long",
                        "benefit": {},
                    }),
                )
                .unwrap();
            let ch = create_channel(
                &mut store,
                &json!({
                    "siteId": site.get("id"),
                    "accountId": account.get("id"),
                    "name": "Channel",
                    "baseUrl": "https://upstream.test/v1",
                    "models": ["model-A"],
                    "enabled": true,
                }),
            )
            .unwrap();
            let cred_id = store.secret("sk-fixture-private", None).unwrap();
            let mut cm = ch.as_object().cloned().unwrap();
            cm.insert("credentialId".to_string(), json!(cred_id));
            let ch_saved = store.put("channel", Value::Object(cm)).unwrap();
            (tok, site, account, ch_saved)
        };

        Self {
            dir,
            dist_dir,
            app,
            net,
            token,
            site,
            account,
            channel,
        }
    }

    pub async fn call(
        &self,
        method: &str,
        url: &str,
        payload: Option<Value>,
        bearer: Option<&str>,
    ) -> TestResponse {
        let tok = bearer.unwrap_or(&self.token);
        let mut hdrs = Vec::new();
        if !tok.is_empty() {
            hdrs.push(("authorization", format!("Bearer {tok}")));
        }
        let body_str = payload.map(|p| {
            hdrs.push(("content-type", "application/json".to_string()));
            serde_json::to_string(&p).unwrap()
        });
        self.inject_raw(method, url, &hdrs, body_str).await
    }

    pub async fn inject_raw(
        &self,
        method: &str,
        url: &str,
        headers: &[(&str, String)],
        body: Option<String>,
    ) -> TestResponse {
        let mut builder = Request::builder().method(method).uri(url);
        for (k, v) in headers {
            builder = builder.header(*k, v.as_str());
        }
        let req_body = match body {
            Some(s) => Body::from(s),
            None => Body::empty(),
        };
        let resp = self.app.inject(builder.body(req_body).unwrap()).await;
        let status = StatusCode::as_u16(&resp.status());
        let mut out_headers = HashMap::new();
        for (k, v) in resp.headers() {
            if let Ok(s) = v.to_str() {
                out_headers.insert(k.as_str().to_ascii_lowercase(), s.to_string());
            }
        }
        let bytes = axum::body::to_bytes(resp.into_body(), 20 * 1024 * 1024)
            .await
            .unwrap_or_default();
        let body_text = String::from_utf8_lossy(&bytes).into_owned();
        TestResponse {
            status,
            headers: out_headers,
            body: body_text,
        }
    }
}

impl Drop for TestFixture {
    fn drop(&mut self) {
        if let Some(parent) = self.dir.parent() {
            let _ = std::fs::remove_dir_all(parent);
        }
    }
}

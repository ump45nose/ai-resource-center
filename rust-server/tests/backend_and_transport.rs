mod common;

use ai_resource_center_server::auth::{issue_token, AuthContext};
use ai_resource_center_server::capabilities::all_capabilities;
use ai_resource_center_server::channel_rules::smoke_supported;
use ai_resource_center_server::domain::{next_reset, window_open};
use ai_resource_center_server::gateway::op_recover;
use ai_resource_center_server::ingest::ingest_rp_calls;
use ai_resource_center_server::policy_health::{
    default_policies, maintenance_status, model_preference, policies,
};
use ai_resource_center_server::resources::{create_channel, eligible, ensure_site};
use ai_resource_center_server::scans::run_scan;
use ai_resource_center_server::sources::{list_sources, save_source, source_sync, update_source};
use chrono::{DateTime, Utc};
use common::TestFixture;
use serde_json::{json, Map, Value};

fn parse_dt(s: &str) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(s)
        .unwrap()
        .with_timezone(&Utc)
}

async fn session_cookie(f: &TestFixture) -> String {
    let pw = std::fs::read_to_string(f.dir.join("admin-password")).unwrap();
    let r = f
        .inject_raw(
            "POST",
            "/api/v2/session",
            &[("content-type", "application/json".to_string())],
            Some(serde_json::to_string(&json!({ "password": pw.trim() })).unwrap()),
        )
        .await;
    assert_eq!(r.status, 200, "{}", r.body);
    let set_cookie = r.headers.get("set-cookie").expect("missing set-cookie");
    set_cookie.split(';').next().unwrap().to_string()
}

#[tokio::test]
async fn auth_openapi_and_static_web_contracts() {
    let f = TestFixture::new();

    // Static web hosting & Cache-Control
    let idx = f.inject_raw("GET", "/", &[], None).await;
    assert_eq!(idx.status, 200);
    assert!(idx.body.contains("<!doctype html>"));
    assert_eq!(idx.headers.get("cache-control").map(String::as_str), Some("no-cache"));

    let fav = f.inject_raw("GET", "/favicon.svg", &[], None).await;
    assert_eq!(fav.status, 200);
    assert!(fav.headers.get("content-type").unwrap().contains("image/svg+xml"));

    let js = f.inject_raw("GET", "/assets/app.js", &[], None).await;
    assert_eq!(js.status, 200);
    assert!(js.headers.get("cache-control").unwrap().contains("immutable"));

    let health = f.inject_raw("GET", "/api/health", &[], None).await;
    assert_eq!(health.status, 200);
    assert_eq!(health.json()["status"], "ok");

    // Unauthenticated API gate + encoded paths
    for url in ["/api/v2/sites", "/%61pi/v2/sites", "/api/v2/%73ites", "/%61pi/v1/calls"] {
        let r = f.inject_raw("GET", url, &[], None).await;
        assert_eq!(r.status, 401, "{url}: {}", r.body);
    }
    let bad_login = f
        .inject_raw(
            "POST",
            "/api/v2/session?next=/",
            &[("content-type", "application/json".to_string())],
            Some(json!({ "password": "wrong" }).to_string()),
        )
        .await;
    assert_eq!(bad_login.status, 401);
    assert_eq!(bad_login.json()["message"], "登录凭据不正确");

    // Read-only role blocks writes
    let read_tok = {
        let mut store = f.app.state.store.lock().unwrap();
        issue_token(&mut store, "read", &json!({}), None).unwrap()
    };
    let site_id = f.site["id"].as_str().unwrap();
    let patch_res = f
        .call(
            "PATCH",
            &format!("/api/v2/sites/{site_id}"),
            Some(json!({ "version": 1, "changes": { "name": "Forbidden" } })),
            Some(&read_tok),
        )
        .await;
    assert_eq!(patch_res.status, 403);

    // OpenAPI 3.1.1 unique operationIds & capability parity
    let spec = f.inject_raw("GET", "/openapi.json", &[], None).await.json();
    assert_eq!(spec["openapi"], "3.1.1");
    assert_eq!(
        spec["paths"]["/api/v2/cron/tasks"]["get"]["operationId"],
        "resource_list_tasks"
    );
    assert_eq!(
        spec["paths"]["/api/v2/cron/tasks"]["post"]["operationId"],
        "api_v2_cron_tasks"
    );
    let mut op_ids = Vec::new();
    for methods in spec["paths"].as_object().unwrap().values() {
        for op in methods.as_object().unwrap().values() {
            op_ids.push(op["operationId"].as_str().unwrap().to_string());
        }
    }
    let unique_count = op_ids.iter().collect::<std::collections::HashSet<_>>().len();
    assert_eq!(unique_count, op_ids.len());
    for cap in all_capabilities() {
        assert!(op_ids.iter().any(|id| id == cap.name), "missing {}", cap.name);
    }

    let sites = f.call("GET", "/api/v2/sites", None, None).await;
    assert_eq!(sites.status, 200);
    assert_eq!(sites.json()["items"][0]["channels"][0]["purpose"], "general");
    assert!(!sites.body.contains("sk-fixture-private"));
}

#[tokio::test]
async fn origin_csrf_cors_mcp_and_validation_format() {
    let f = TestFixture::new();
    let cookie = session_cookie(&f).await;
    let site_id = f.site["id"].as_str().unwrap();

    for bad_origin in ["null", "not a url", "https://evil.test"] {
        let r = f
            .inject_raw(
                "PATCH",
                &format!("/api/v2/sites/{site_id}"),
                &[
                    ("cookie", cookie.clone()),
                    ("host", "arc.test".to_string()),
                    ("origin", bad_origin.to_string()),
                    ("content-type", "application/json".to_string()),
                ],
                Some(json!({ "version": 1, "changes": { "name": "Forged" } }).to_string()),
            )
            .await;
        assert_eq!(r.status, 403, "{bad_origin}: {}", r.body);
        assert_eq!(r.json()["message"], "管理会话来源不一致");
    }

    let ok_same = f
        .inject_raw(
            "PATCH",
            &format!("/api/v2/sites/{site_id}"),
            &[
                ("cookie", cookie.clone()),
                ("host", "arc.test".to_string()),
                ("origin", "https://arc.test".to_string()),
                ("content-type", "application/json".to_string()),
            ],
            Some(json!({ "version": 1, "changes": { "name": "Renamed" } }).to_string()),
        )
        .await;
    assert_eq!(ok_same.status, 200, "{}", ok_same.body);

    let read_tok = {
        let mut store = f.app.state.store.lock().unwrap();
        let mut srcs = store
            .setting("sources")
            .and_then(|v| v.as_array().cloned())
            .unwrap_or_default();
        srcs.extend([
            json!({ "id": "st-null", "kind": "sillytavern", "url": null }),
            json!({ "id": "st-bad", "kind": "sillytavern", "url": "not a url" }),
            json!({ "id": "st-opaque", "kind": "sillytavern", "url": "data:text/plain,x" }),
            json!({ "id": "st", "kind": "sillytavern", "url": "https://tavern.test/st/" }),
        ]);
        store.set_setting("sources", &Value::Array(srcs)).unwrap();
        issue_token(&mut store, "read", &json!({}), None).unwrap()
    };

    // MCP foreign origin 403 (including encoded /%6dcp)
    let list_tools = json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list", "params": {} });
    for url in ["/mcp", "/mcp?probe=1", "/%6dcp"] {
        let r = f
            .inject_raw(
                "POST",
                url,
                &[
                    ("accept", "application/json".to_string()),
                    ("content-type", "application/json".to_string()),
                    ("authorization", format!("Bearer {read_tok}")),
                    ("origin", "null".to_string()),
                ],
                Some(list_tools.to_string()),
            )
            .await;
        assert_eq!(r.status, 403, "{url}: {}", r.body);
        assert_eq!(r.json()["message"], "MCP 请求来源不一致");
    }

    // MCP GET 405, bad protocol version 400, large padded body 200, and tools/call
    let get_mcp = f
        .inject_raw(
            "GET",
            "/mcp",
            &[("authorization", format!("Bearer {read_tok}"))],
            None,
        )
        .await;
    assert_eq!(get_mcp.status, 405);

    let bad_ver = f
        .inject_raw(
            "POST",
            "/mcp",
            &[
                ("accept", "application/json".to_string()),
                ("content-type", "application/json".to_string()),
                ("authorization", format!("Bearer {read_tok}")),
                ("mcp-protocol-version", "1999-01-01".to_string()),
            ],
            Some(list_tools.to_string()),
        )
        .await;
    assert_eq!(bad_ver.status, 400);

    let padded = format!("{}{}", list_tools, " ".repeat(5 * 1024 * 1024));
    let ok_mcp = f
        .inject_raw(
            "POST",
            "/mcp",
            &[
                ("accept", "application/json".to_string()),
                ("content-type", "application/json".to_string()),
                ("authorization", format!("Bearer {read_tok}")),
                ("mcp-protocol-version", "2025-06-18".to_string()),
                ("host", "[::1".to_string()),
            ],
            Some(padded),
        )
        .await;
    assert_eq!(ok_mcp.status, 200);
    assert!(ok_mcp.json()["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .any(|t| t["name"] == "resource_history"));

    let call_mcp = f
        .inject_raw(
            "POST",
            "/mcp",
            &[
                ("accept", "application/json".to_string()),
                ("content-type", "application/json".to_string()),
                ("authorization", format!("Bearer {read_tok}")),
            ],
            Some(
                json!({
                    "jsonrpc": "2.0",
                    "id": 2,
                    "method": "tools/call",
                    "params": { "name": "resource_overview", "arguments": {} }
                })
                .to_string(),
            ),
        )
        .await;
    assert_eq!(call_mcp.status, 200, "{}", call_mcp.body);
    assert!(
        call_mcp.json()["result"]["structuredContent"]["result"]["daily"]["checkinSummary"]
            .is_object(),
        "call_mcp body: {}",
        call_mcp.body
    );

    // CORS preflight & response headers
    let preflight = f
        .inject_raw(
            "OPTIONS",
            "/api/v2/sites",
            &[("origin", "https://tavern.test".to_string())],
            None,
        )
        .await;
    assert_eq!(preflight.status, 204);
    assert_eq!(
        preflight.headers.get("access-control-allow-origin").map(String::as_str),
        Some("https://tavern.test")
    );
    let evil_cors = f
        .inject_raw(
            "GET",
            "/api/v2/sites",
            &[
                ("origin", "https://evil.test".to_string()),
                ("authorization", format!("Bearer {read_tok}")),
            ],
            None,
        )
        .await;
    assert_eq!(evil_cors.status, 200);
    assert!(!evil_cors.headers.contains_key("access-control-allow-origin"));

    // Single-line validation message + retired policy keys rejected
    let cid = f.channel["id"].as_str().unwrap();
    let cver = f.channel["version"].as_i64().unwrap();
    let bad_ch = f
        .call(
            "PATCH",
            &format!("/api/v2/channels/{cid}"),
            Some(json!({ "version": cver, "changes": { "management": { "manualOnly": true } } })),
            None,
        )
        .await;
    assert_eq!(bad_ch.status, 400);
    let msg = bad_ch.json()["message"].as_str().unwrap().to_string();
    assert!(msg.starts_with("参数不正确：changes.management："), "{msg}");
    assert!(!msg.contains("\"code\""));

    for retired in [json!({ "syncMinutes": 5 }), json!({ "callsMinutes": 5 })] {
        let r = f
            .call("PATCH", "/api/v2/policies", Some(json!({ "changes": retired })), None)
            .await;
        assert_eq!(r.status, 400);
    }
}

#[tokio::test]
async fn ingest_sources_scan_merge_and_transactions() {
    let f = TestFixture::new();

    // 1. Nested transactions join & roll back together
    {
        let mut store = f.app.state.store.lock().unwrap();
        let res = store.transaction(|s| {
            s.put("probe", json!({ "id": "outer" }))?;
            let _ = s.transaction(|s2| {
                s2.put("probe", json!({ "id": "inner" }))?;
                Err::<(), _>(ai_resource_center_server::errors::Problem::new(400, "swallowed"))
            });
            Ok(())
        });
        assert!(res.is_err());
        assert!(store.list("probe").is_empty());

        store
            .transaction(|s| {
                s.put("probe", json!({ "id": "outer" }))?;
                s.transaction(|s2| s2.put("probe", json!({ "id": "inner" })))?;
                Ok(())
            })
            .unwrap();
        assert_eq!(store.list("probe").len(), 2);
    }

    // 2. Legacy /api/v1/ingest dedupe & preserve manual daily quota
    let ingest_tok = {
        let mut store = f.app.state.store.lock().unwrap();
        issue_token(&mut store, "ingest", &json!({ "source": "all-api-hub" }), None).unwrap()
    };
    let ev = json!({
        "eventId": "checkin-1",
        "kind": "checkin",
        "accountId": "upstream-account",
        "name": "Login",
        "occurredAt": "2026-10-21T02:00:00.000Z",
        "site": { "name": "Fixture", "url": "https://upstream.test" },
        "balance": 20,
        "unit": "USD",
        "result": "成功",
    });
    for _ in 0..2 {
        let r = f
            .call("POST", "/api/v1/ingest", Some(json!({ "events": [ev] })), Some(&ingest_tok))
            .await;
        assert_eq!(r.status, 200);
        assert_eq!(r.json()["acknowledgedIds"], json!(["checkin-1"]));
    }
    let acct_id = {
        let mut store = f.app.state.store.lock().unwrap();
        let n: i64 = store
            .db
            .query_row("SELECT COUNT(*) FROM events", [], |r| r.get(0))
            .unwrap();
        assert_eq!(n, 1);
        let id = store.ref_get("all-api-hub", "account", "upstream-account").unwrap();
        let mut a = store.require("account", &id).unwrap();
        a["quota"] = json!("daily");
        a["benefit"] = json!({ "tz": "Asia/Shanghai", "resetAt": "00:00" });
        store.put("account", a).unwrap();
        id
    };
    let older = json!({
        "eventId": "older",
        "kind": "account",
        "accountId": "upstream-account",
        "name": "Login",
        "occurredAt": "2026-10-20T02:00:00.000Z",
        "site": { "name": "Fixture", "url": "https://upstream.test" },
        "balance": 1,
        "unit": "USD",
    });
    let r_old = f
        .call("POST", "/api/v1/ingest", Some(json!({ "events": [older] })), Some(&ingest_tok))
        .await;
    assert_eq!(r_old.status, 200);
    {
        let store = f.app.state.store.lock().unwrap();
        let a = store.require("account", &acct_id).unwrap();
        assert_eq!(a["balance"], json!(20));
        assert_eq!(a["quota"], json!("daily"));
    }

    // 3. Hub credential fingerprint reuse & rotation
    let inv_res = f
        .call(
            "POST",
            "/api/v2/ingest/inventory",
            Some(json!({
                "eventId": "inv-1",
                "occurredAt": "2026-11-06T01:00:00.000Z",
                "deviceId": "dev",
                "accounts": [{
                    "id": "hub-account",
                    "name": "Hub",
                    "site": { "name": "Hub", "url": "https://hub.test" },
                    "observedAt": "2026-11-06T01:00:00.000Z",
                    "balance": 1,
                    "unit": "USD",
                    "enabled": true,
                    "siteType": "new-api",
                    "checkin": { "enabled": false }
                }]
            })),
            Some(&ingest_tok),
        )
        .await;
    assert_eq!(inv_res.status, 200, "{}", inv_res.body);

    let deliver_cred = |eid: &str, ts: &str, key: &str| {
        json!({
            "eventId": eid,
            "occurredAt": ts,
            "accountId": "hub-account",
            "complete": true,
            "credentials": [{
                "id": "key",
                "name": "Key",
                "baseUrl": "https://hub.test/v1",
                "protocol": "OpenAI",
                "key": key,
                "enabled": true,
                "models": ["model-A"],
                "secretState": "present"
            }]
        })
    };
    assert_eq!(
        f.call("POST", "/api/v2/ingest/credentials", Some(deliver_cred("c1", "2026-11-06T02:00:00.000Z", "sk-hub-1")), Some(&ingest_tok)).await.status,
        200
    );
    let (first_cid, count_after_first) = {
        let store = f.app.state.store.lock().unwrap();
        let hid = store.ref_get("all-api-hub", "account", "hub-account").unwrap();
        let cid = store.require("account", &hid).unwrap()["hubKeys"][0]["credentialId"]
            .as_str()
            .unwrap()
            .to_string();
        let cnt: i64 = store.db.query_row("SELECT COUNT(*) FROM credentials", [], |r| r.get(0)).unwrap();
        (cid, cnt)
    };
    assert_eq!(
        f.call("POST", "/api/v2/ingest/credentials", Some(deliver_cred("c2", "2026-11-06T03:00:00.000Z", "sk-hub-1")), Some(&ingest_tok)).await.status,
        200
    );
    {
        let store = f.app.state.store.lock().unwrap();
        let cnt: i64 = store.db.query_row("SELECT COUNT(*) FROM credentials", [], |r| r.get(0)).unwrap();
        assert_eq!(cnt, count_after_first);
    }
    assert_eq!(
        f.call("POST", "/api/v2/ingest/credentials", Some(deliver_cred("c3", "2026-11-06T04:00:00.000Z", "sk-hub-2")), Some(&ingest_tok)).await.status,
        200
    );
    {
        let store = f.app.state.store.lock().unwrap();
        let hid = store.ref_get("all-api-hub", "account", "hub-account").unwrap();
        let rotated = store.require("account", &hid).unwrap()["hubKeys"][0]["credentialId"]
            .as_str()
            .unwrap()
            .to_string();
        assert_ne!(rotated, first_cid);
        assert_eq!(store.reveal(&rotated).unwrap().as_deref(), Some("sk-hub-2"));
    }

    // 4. Source preview, sync idempotency, 409 scope change, and preserved manual category
    let src_id = {
        let mut store = f.app.state.store.lock().unwrap();
        let mut dm = Map::new();
        dm.insert("name".to_string(), json!("Gateway"));
        dm.insert("kind".to_string(), json!("newapi"));
        dm.insert("url".to_string(), json!("https://gateway.test"));
        let s = save_source(&mut store, &dm, None, None).unwrap();
        let sid = s["id"].as_str().unwrap().to_string();
        let cid = store.secret("gateway-admin-secret", None).unwrap();
        let mut ch = Map::new();
        ch.insert("credentialId".to_string(), json!(cid));
        update_source(&mut store, &sid, &ch).unwrap();
        sid
    };
    f.net.remote.lock().unwrap().insert(
        5,
        json!({
            "id": 5,
            "name": "Imported",
            "base_url": "https://other.test",
            "models": "model-A",
            "type": 1,
            "status": 1,
            "group": "default"
        }),
    );
    let prev = f
        .call(
            "POST",
            &format!("/api/v2/sources/{src_id}/preview"),
            Some(json!({ "requestId": "prev-1" })),
            None,
        )
        .await;
    assert_eq!(prev.status, 202);
    f.app.drain().await;

    let sync_payload = json!({ "requestId": "sync-1", "scope": "all" });
    let s1 = f
        .call("POST", &format!("/api/v2/sources/{src_id}/sync"), Some(sync_payload.clone()), None)
        .await;
    assert_eq!(s1.status, 202);
    let s2 = f
        .call("POST", &format!("/api/v2/sources/{src_id}/sync"), Some(sync_payload), None)
        .await;
    assert_eq!(s2.json()["id"], s1.json()["id"]);
    let s_conflict = f
        .call(
            "POST",
            &format!("/api/v2/sources/{src_id}/sync"),
            Some(json!({ "requestId": "sync-1", "scope": "calls" })),
            None,
        )
        .await;
    assert_eq!(s_conflict.status, 409);
    f.app.drain().await;
    {
        let mut store = f.app.state.store.lock().unwrap();
        let imp_id = store.ref_get(&src_id, "channel", "5").unwrap();
        let mut imp = store.require("channel", &imp_id).unwrap();
        imp["category"] = json!("rp");
        imp["note"] = json!("manual note");
        store.put("channel", imp).unwrap();
    }
    source_sync(&f.app.state.store, f.app.state.fetcher.as_ref(), &src_id, "all", |_| {}, None)
        .await
        .unwrap();
    {
        let store = f.app.state.store.lock().unwrap();
        let imp_id = store.ref_get(&src_id, "channel", "5").unwrap();
        let imp = store.require("channel", &imp_id).unwrap();
        assert_eq!(imp["category"], "rp");
        assert_eq!(imp["note"], "manual note");
        assert!(!list_sources(&store)[0].is_null());
    }

    // 5. Scan no_probe shared credential protection & website http_error
    let (rp_ch, dup_ch) = {
        let mut store = f.app.state.store.lock().unwrap();
        let rp_site = ensure_site(
            &mut store,
            &json!({ "name": "RP", "url": "https://rp.test", "aliases": ["https://rp-api.test"] }),
            "manual",
        )
        .unwrap();
        store
            .put("account", json!({ "id": "rp-acct", "siteId": rp_site["id"], "name": "RP" }))
            .unwrap();
        let mut rp = create_channel(
            &mut store,
            &json!({
                "siteId": rp_site["id"],
                "accountId": "rp-acct",
                "name": "RP",
                "purpose": "rp",
                "tags": ["no_probe"],
                "baseUrl": "https://rp.test"
            }),
        )
        .unwrap();
        let shared1 = store.secret("shared-rp-key", None).unwrap();
        rp["credentialId"] = json!(shared1);
        let rp = store.put("channel", rp).unwrap();

        let shared2 = store.secret("shared-rp-key", None).unwrap();
        let mut dup = create_channel(
            &mut store,
            &json!({
                "siteId": rp_site["id"],
                "accountId": "rp-acct",
                "name": "Alias",
                "baseUrl": "https://rp-api.test"
            }),
        )
        .unwrap();
        dup["credentialId"] = json!(shared2);
        let dup = store.put("channel", dup).unwrap();
        (rp, dup)
    };
    let scan_req = f
        .call("POST", "/api/v2/scans", Some(json!({ "requestId": "scan-1" })), None)
        .await;
    assert_eq!(scan_req.status, 202);
    f.app.drain().await;
    let scan_op_id = scan_req.json()["id"].as_str().unwrap().to_string();
    {
        let store = f.app.state.store.lock().unwrap();
        let op = store.require("operation", &scan_op_id).unwrap();
        assert_eq!(op["state"], "succeeded");
        assert!(op["result"]["excluded"].as_array().unwrap().len() >= 2);
        assert!(!eligible(&store, &rp_ch, false));
        assert!(!eligible(&store, &dup_ch, false));
    }
    assert!(!f
        .net
        .requests
        .lock()
        .unwrap()
        .iter()
        .any(|r| r.url.contains("rp.test") || r.url.contains("rp-api.test")));
}

#[tokio::test]
async fn cron_prepare_apply_domain_windows_and_recovery() {
    let f = TestFixture::new();

    // Domain window_open, next_reset, model_preference, smoke_supported
    let day_w = vec![json!({ "start": "09:00", "end": "18:00" })];
    let night_w = vec![json!({ "start": "22:00", "end": "02:00" })];
    assert!(!window_open(Some(&day_w), "Asia/Shanghai", parse_dt("2026-11-06T08:59:00+08:00")));
    assert!(window_open(Some(&day_w), "Asia/Shanghai", parse_dt("2026-11-06T09:00:00+08:00")));
    assert!(!window_open(Some(&day_w), "UTC", parse_dt("2026-11-06T09:00:00+08:00")));
    assert!(window_open(Some(&night_w), "Asia/Shanghai", parse_dt("2026-11-06T01:59:00+08:00")));
    assert!(!window_open(Some(&night_w), "Asia/Shanghai", parse_dt("2026-11-06T02:00:00+08:00")));
    assert_eq!(
        next_reset("2026-10-21T15:59:00Z", "Asia/Shanghai", "00:00").unwrap(),
        "2026-10-21T16:00:00.000Z"
    );
    let def_p = default_policies();
    assert_eq!(model_preference("GPT-5.2", &def_p).unwrap().proposed_class, "strong");
    assert_eq!(model_preference("minimax-m3", &def_p).unwrap().proposed_class, "execution");
    assert!(model_preference("gpt-5-mini", &def_p).is_none());
    assert!(smoke_supported(&json!({ "protocol": "OpenAI" })));
    assert!(!smoke_supported(&json!({ "protocol": "Anthropic" })));

    // Closed window schedules nextCheckAt at window start & policies strip retired keys
    {
        let mut store = f.app.state.store.lock().unwrap();
        let mut p_with_old = def_p.clone();
        p_with_old["enabled"] = json!(true);
        p_with_old["syncMinutes"] = json!(10);
        p_with_old["callsMinutes"] = json!(1);
        store.set_setting("maintenancePolicy", &p_with_old).unwrap();
        let cleaned = policies(&store);
        assert!(cleaned.get("syncMinutes").is_none());
        assert!(cleaned.get("callsMinutes").is_none());

        let mut acct = store.require("account", "account").unwrap();
        acct["benefit"] = json!({
            "tz": "Asia/Shanghai",
            "windows": [{ "start": "22:00", "end": "02:00" }]
        });
        store.put("account", acct).unwrap();
        let ch = store.require("channel", f.channel["id"].as_str().unwrap()).unwrap();
        let st = maintenance_status(
            &store,
            &ch,
            None,
            parse_dt("2026-11-06T12:00:00+08:00").timestamp_millis(),
        );
        assert_eq!(st["waitingFor"], "窗口关闭");
        assert_eq!(st["nextCheckAt"], "2026-11-06T14:00:00.000Z");

        // Restore open window for cron prepare test
        let mut acct2 = store.require("account", "account").unwrap();
        acct2["benefit"] = json!({});
        store.put("account", acct2).unwrap();
    }

    // Mid-scan skipped target progress reaches [2, 2]
    let second_id = {
        let mut store = f.app.state.store.lock().unwrap();
        let s2 = ensure_site(&mut store, &json!({ "name": "Second", "url": "https://second.test" }), "manual").unwrap();
        store.put("account", json!({ "id": "second", "siteId": s2["id"], "name": "Second", "balance": 5 })).unwrap();
        let mut c2 = create_channel(
            &mut store,
            &json!({
                "siteId": s2["id"],
                "accountId": "second",
                "name": "Second",
                "baseUrl": "https://second.test/v1",
                "models": ["model-A"],
                "enabled": true
            }),
        )
        .unwrap();
        let sec = store.secret("sk-second-private", None).unwrap();
        c2["credentialId"] = json!(sec);
        let c2 = store.put("channel", c2).unwrap();
        c2["id"].as_str().unwrap().to_string()
    };
    let updates = std::sync::Arc::new(std::sync::Mutex::new(Vec::<(usize, usize)>::new()));
    let updates_cb = updates.clone();
    let store_ref = f.app.state.store.clone();
    run_scan(
        &f.app.state.store,
        &f.app.state.fetcher,
        &json!({}),
        move |chg| {
            let mut up = updates_cb.lock().unwrap();
            if up.is_empty() {
                let mut st = store_ref.lock().unwrap();
                let mut c2 = st.require("channel", &second_id).unwrap();
                c2["tags"] = json!(["no_probe"]);
                st.put("channel", c2).unwrap();
            }
            if let Some(res) = chg.get("result") {
                let comp = res["completed"].as_u64().unwrap_or(0) as usize;
                let tot = res["total"].as_u64().unwrap_or(0) as usize;
                up.push((comp, tot));
            }
        },
    )
    .await
    .unwrap();
    assert_eq!(*updates.lock().unwrap().last().unwrap(), (2, 2));

    // Legacy RP calls scope check & op_recover
    {
        let mut store = f.app.state.store.lock().unwrap();
        let res = ingest_rp_calls(
            &mut store,
            &AuthContext {
                role: "rp".to_string(),
                scope: json!({}),
            },
            &json!({
                "device": "fn:test",
                "events": [{
                    "eventId": "direct",
                    "baseUrl": "https://upstream.test/v1",
                    "protocol": "OpenAI",
                    "model": "model-A",
                    "occurredAt": "2026-11-06T01:00:00.000Z",
                    "origin": "live",
                    "result": "success"
                }]
            }),
        )
        .unwrap();
        assert_eq!(res["acknowledgedIds"], json!(["direct"]));

        store
            .put(
                "operation",
                json!({"id":"recover-test","kind":"scan","state":"running"}),
            )
            .unwrap();
        op_recover(&mut store).unwrap();
        assert_eq!(store.require("operation", "recover-test").unwrap()["state"], "queued");
    }

    // Cron prepare -> gateway token -> task-results -> New API apply with readback
    let cron_tok = {
        let mut store = f.app.state.store.lock().unwrap();
        let mut dm = Map::new();
        dm.insert("name".to_string(), json!("Gateway"));
        dm.insert("kind".to_string(), json!("newapi"));
        dm.insert("url".to_string(), json!("https://gateway.test"));
        let s = save_source(&mut store, &dm, None, None).unwrap();
        let sid = s["id"].as_str().unwrap().to_string();
        let cid = store.secret("gateway-admin", None).unwrap();
        let mut ch = Map::new();
        ch.insert("credentialId".to_string(), json!(cid));
        update_source(&mut store, &sid, &ch).unwrap();
        store
            .set_setting("maintenancePolicy", &json!({ "enabled": true, "autoApply": true }))
            .unwrap();
        let mut main_ch = store.require("channel", f.channel["id"].as_str().unwrap()).unwrap();
        main_ch["mode"] = json!("auto");
        store.put("channel", main_ch).unwrap();
        issue_token(&mut store, "cron", &json!({ "sourceId": "fn-cron" }), None).unwrap()
    };

    let cat = f
        .call(
            "POST",
            "/api/v2/cron/tasks",
            Some(json!({
                "tasks": [{
                    "id": "task-1",
                    "name": "Real scheduled task",
                    "enabled": true,
                    "supportsRunConfig": true,
                    "supportsResult": true
                }]
            })),
            Some(&cron_tok),
        )
        .await;
    assert_eq!(cat.status, 200);

    let main_cid = f.channel["id"].as_str().unwrap();
    let eval_res = f
        .call(
            "POST",
            "/api/v2/evaluations",
            Some(json!({
                "requestId": "eval-1",
                "channelId": main_cid,
                "modelId": "model-A",
                "taskRef": { "source": "fn-cron", "id": "task-1" }
            })),
            None,
        )
        .await;
    assert_eq!(eval_res.status, 202);
    f.app.drain().await;

    let prep = f
        .call(
            "POST",
            "/api/v2/cron/runs/prepare",
            Some(json!({ "taskId": "task-1", "runId": "run-1" })),
            Some(&cron_tok),
        )
        .await;
    assert_eq!(prep.status, 200, "{}", prep.body);
    let api_key = prep.json()["configuration"]["apiKey"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(api_key.ends_with("-100"));
    assert_eq!(prep.json()["configuration"]["allowFallback"], false);

    let receipt = json!({
        "runId": "run-1",
        "actualChannelId": main_cid,
        "actualModelId": "model-A",
        "result": "success",
        "acceptance": "passed",
        "capabilityClass": "strong",
        "occurredAt": Utc::now().to_rfc3339()
    });
    // Without gateway logs -> 409
    let unbacked = f
        .call("POST", "/api/v2/ingest/task-results", Some(receipt.clone()), Some(&cron_tok))
        .await;
    assert_eq!(unbacked.status, 409);

    let tok_id = f.net.tokens.lock().unwrap()[0]["id"].as_i64().unwrap();
    let staged_model = prep.json()["configuration"]["modelId"]
        .as_str()
        .unwrap()
        .to_string();
    f.net.logs.lock().unwrap().push(json!({
        "id": 1,
        "type": 2,
        "channel": 100,
        "token_id": tok_id,
        "model_name": staged_model,
        "created_at": Utc::now().timestamp(),
        "request_id": "fixture-cron-req",
        "other": "{}"
    }));

    let backed = f
        .call("POST", "/api/v2/ingest/task-results", Some(receipt), Some(&cron_tok))
        .await;
    assert_eq!(backed.status, 200, "{}", backed.body);
    f.app.drain().await;

    let store = f.app.state.store.lock().unwrap();
    let off = store
        .require("offering", &format!("{main_cid}:model-A"))
        .unwrap();
    assert_eq!(off["apply"]["state"], "synced");
    assert_eq!(off["capabilityClass"], "strong");
}

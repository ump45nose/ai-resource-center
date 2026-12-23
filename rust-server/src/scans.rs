use crate::canonical::{json_num, locale_numeric_cmp, ms_to_iso, now_iso, parse_iso_ms};
use crate::channel_rules::{
    archive_of, channel_headers, is_truthy, non_empty_str, probe_block, str_field, string_vec,
};
use crate::domain::{canonical_api, url_origin};
use crate::errors::Problem;
use crate::fetcher::{Fetcher, HttpRequest};
use crate::policy_health::{model_preference, observe_scan_health, policies, verified};
use crate::resources::eligible;
use crate::store::Store;
use crate::upstream;
use chrono::Utc;
use regex_lite::Regex;
use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex, OnceLock};

fn finite_val(v: Option<&Value>) -> Value {
    match v.and_then(Value::as_f64) {
        Some(f) if f.is_finite() => json_num(f),
        _ => Value::Null,
    }
}

pub async fn read_json(
    fetcher: &dyn Fetcher,
    url: &str,
    headers: &[(String, String)],
    timeout_ms: u64,
) -> Value {
    let observed_at = now_iso();
    let mut req_headers = vec![("Accept".to_string(), "application/json".to_string())];
    for (k, v) in headers {
        req_headers.push((k.clone(), v.clone()));
    }
    let resp = match fetcher
        .fetch(HttpRequest {
            url: url.to_string(),
            method: "GET".to_string(),
            headers: req_headers,
            body: None,
            follow_redirects: headers.is_empty(),
            timeout_ms,
        })
        .await
    {
        Ok(r) => r,
        Err(err) => {
            return json!({
                "url": url,
                "observedAt": observed_at,
                "status": if err.is_timeout { "timeout" } else { "network_error" },
                "message": err.message,
            });
        }
    };

    let mut record = Map::new();
    record.insert("url".to_string(), json!(url));
    record.insert(
        "resolvedUrl".to_string(),
        json!(if resp.url.is_empty() { url } else { &resp.url }),
    );
    record.insert("observedAt".to_string(), json!(observed_at));
    record.insert("httpStatus".to_string(), json!(resp.status));
    if let Some(ra) = resp.header("retry-after") {
        if !ra.is_empty() && ra.bytes().all(|b| b.is_ascii_digit()) {
            if let Ok(secs) = ra.parse::<i64>() {
                let retry_at = ms_to_iso(Utc::now().timestamp_millis() + secs * 1000);
                record.insert("retryAt".to_string(), json!(retry_at));
            }
        }
    }

    if !resp.is_ok() {
        let mut msg = String::new();
        if let Ok(err_json) = serde_json::from_str::<Value>(&resp.body) {
            let raw = err_json
                .get("error")
                .and_then(|e| non_empty_str(e, "message"))
                .or_else(|| non_empty_str(&err_json, "message"))
                .unwrap_or("");
            msg = raw.chars().take(200).collect();
        }
        let st = match resp.status {
            401 => "login_required",
            403 => "access_denied",
            404 => "unsupported",
            429 => "rate_limited",
            _ => "http_error",
        };
        record.insert("status".to_string(), json!(st));
        record.insert("message".to_string(), json!(msg));
        return Value::Object(record);
    }

    let Ok(data) = serde_json::from_str::<Value>(&resp.body) else {
        let st = if resp.body.trim_start().starts_with('<') {
            "html_response"
        } else {
            "invalid_response"
        };
        record.insert("status".to_string(), json!(st));
        return Value::Object(record);
    };

    if data.get("success") == Some(&Value::Bool(false)) || is_truthy(data.get("error")) {
        let raw_msg = data
            .get("error")
            .and_then(|e| non_empty_str(e, "message"))
            .or_else(|| non_empty_str(&data, "message"))
            .unwrap_or("接口返回错误");
        static AUTH_RE: OnceLock<Regex> = OnceLock::new();
        let re = AUTH_RE
            .get_or_init(|| Regex::new(r"(?i)登录|令牌|login|token|unauth").unwrap());
        let st = if re.is_match(raw_msg) {
            "login_required"
        } else {
            "api_error"
        };
        record.insert("status".to_string(), json!(st));
        record.insert(
            "message".to_string(),
            json!(raw_msg.chars().take(200).collect::<String>()),
        );
        return Value::Object(record);
    }

    record.insert("status".to_string(), json!("ok"));
    record.insert("data".to_string(), data);
    Value::Object(record)
}

pub fn catalog_models(payload: &Value) -> Option<Vec<Value>> {
    let arr = payload.get("data")?.as_array()?;
    if arr
        .iter()
        .any(|m| m.get("model_name").and_then(Value::as_str).is_none())
    {
        return None;
    }
    Some(
        arr.iter()
            .map(|m| {
                json!({
                    "name": m.get("model_name"),
                    "groups": m.get("enable_groups").filter(|v| v.is_array()).cloned().unwrap_or_else(|| json!([])),
                    "endpoints": m.get("supported_endpoint_types").filter(|v| v.is_array()).cloned().unwrap_or_else(|| json!([])),
                    "tags": m.get("tags").and_then(Value::as_str).unwrap_or(""),
                })
            })
            .collect(),
    )
}

pub fn metric_map(v: &Value) -> Map<String, Value> {
    let mut m = Map::new();
    m.insert("successRate".to_string(), finite_val(v.get("success_rate")));
    m.insert("latencyMs".to_string(), finite_val(v.get("avg_latency_ms")));
    m.insert("ttftMs".to_string(), finite_val(v.get("avg_ttft_ms")));
    m.insert("tps".to_string(), finite_val(v.get("avg_tps")));
    m.insert("samples".to_string(), finite_val(v.get("request_count")));
    m
}

pub fn summary_models(payload: &Value) -> Option<Vec<Value>> {
    let data = payload.get("data")?;
    let models = data.get("models")?.as_array()?;
    let win_start = finite_val(data.get("window_start"));
    let win_end = finite_val(data.get("window_end"));
    Some(
        models
            .iter()
            .map(|m| {
                let mut obj = Map::new();
                obj.insert(
                    "name".to_string(),
                    m.get("model_name").cloned().unwrap_or(Value::Null),
                );
                for (k, v) in metric_map(m) {
                    obj.insert(k, v);
                }
                let recent: Vec<Value> = if let Some(series) =
                    m.get("recent_success_series").and_then(Value::as_array)
                {
                    series
                        .iter()
                        .map(|p| {
                            json!({
                                "at": p.get("ts").cloned().unwrap_or(Value::Null),
                                "rate": finite_val(p.get("success_rate")),
                            })
                        })
                        .collect()
                } else {
                    m.get("recent_success_rates")
                        .and_then(Value::as_array)
                        .map(|arr| {
                            arr.iter()
                                .map(|r| {
                                    json!({
                                        "at": null,
                                        "rate": finite_val(Some(r)),
                                    })
                                })
                                .collect()
                        })
                        .unwrap_or_default()
                };
                obj.insert("recent".to_string(), Value::Array(recent));
                obj.insert("windowStart".to_string(), win_start.clone());
                obj.insert("windowEnd".to_string(), win_end.clone());
                Value::Object(obj)
            })
            .collect(),
    )
}

pub fn group_metrics(payload: &Value) -> Option<Vec<Value>> {
    let groups = payload.get("data")?.get("groups")?.as_array()?;
    Some(
        groups
            .iter()
            .map(|g| {
                let mut obj = Map::new();
                obj.insert(
                    "group".to_string(),
                    g.get("group").cloned().unwrap_or(Value::Null),
                );
                for (k, v) in metric_map(g) {
                    obj.insert(k, v);
                }
                let series: Vec<Value> = g
                    .get("series")
                    .and_then(Value::as_array)
                    .map(|arr| {
                        arr.iter()
                            .map(|p| {
                                let mut pm = Map::new();
                                pm.insert(
                                    "at".to_string(),
                                    p.get("ts").cloned().unwrap_or(Value::Null),
                                );
                                for (k, v) in metric_map(p) {
                                    pm.insert(k, v);
                                }
                                Value::Object(pm)
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                obj.insert("series".to_string(), Value::Array(series));
                Value::Object(obj)
            })
            .collect(),
    )
}

pub fn assessment(m: &Value, now_ms: i64) -> &'static str {
    let raw_pts = m
        .get("series")
        .and_then(Value::as_array)
        .or_else(|| m.get("recent").and_then(Value::as_array));
    let mut points: Vec<(Option<f64>, f64)> = Vec::new();
    if let Some(arr) = raw_pts {
        for p in arr {
            let rate = p
                .get("successRate")
                .and_then(Value::as_f64)
                .or_else(|| p.get("rate").and_then(Value::as_f64));
            if let Some(r) = rate {
                let at = p.get("at").and_then(Value::as_f64);
                points.push((at, r));
            }
        }
    }
    if let Some(&(Some(last_at), _)) = points.last() {
        if last_at != 0.0 && (now_ms as f64) / 1000.0 - last_at > 7200.0 {
            return "较久无记录";
        }
    }
    if points.len() >= 3 && points[points.len() - 3..].iter().all(|&(_, r)| r == 0.0) {
        return "近期连续失败";
    }
    let m_rate = m.get("successRate").and_then(Value::as_f64);
    if points.last().is_some_and(|&(_, r)| r == 0.0) || m_rate == Some(0.0) {
        return "最近失败";
    }
    let Some(sr) = m_rate else {
        return "无统计数据";
    };
    if points.len() < 3 {
        return "近期数据不足";
    }
    if sr >= 98.0 && points[points.len() - 3..].iter().all(|&(_, r)| r >= 98.0) {
        return "优先候选";
    }
    "表现波动"
}

#[derive(Clone)]
struct ScanTarget {
    url: String,
    name: String,
    site_ids: Vec<String>,
    channels: Vec<Value>,
}

async fn scan_site(
    store_mutex: &Mutex<Store>,
    fetcher: &dyn Fetcher,
    target: &ScanTarget,
    hours: i64,
    detail_limit: usize,
) -> Result<Value, Problem> {
    let mut endpoints: Vec<Value> = Vec::new();
    let base_url = url::Url::parse(&target.url).map_err(|_| Problem::new(400, "Invalid URL"))?;

    let get_endpoint = |path: &str| {
        let joined = base_url
            .join(path)
            .map(|u| u.to_string())
            .unwrap_or_else(|_| format!("{}{path}", target.url.trim_end_matches('/')));
        async move { read_json(fetcher, &joined, &[], 15_000).await }
    };

    let mut pricing = get_endpoint("/api/pricing").await;
    let mut summary = get_endpoint(&format!("/api/perf-metrics/summary?hours={hours}")).await;
    let catalog = if str_field(&pricing, "status") == Some("ok") {
        pricing.get("data").and_then(catalog_models)
    } else {
        None
    };
    let metrics = if str_field(&summary, "status") == Some("ok") {
        summary.get("data").and_then(summary_models)
    } else {
        None
    };
    if str_field(&pricing, "status") == Some("ok") && catalog.is_none() {
        if let Some(m) = pricing.as_object_mut() {
            m.insert("status".to_string(), json!("unsupported_format"));
        }
    }
    if str_field(&summary, "status") == Some("ok") && metrics.is_none() {
        if let Some(m) = summary.as_object_mut() {
            m.insert("status".to_string(), json!("unsupported_format"));
        }
    }
    endpoints.push(pricing);
    endpoints.push(summary);

    let mut channel_catalogs: Vec<Value> = Vec::new();
    for c in &target.channels {
        let cid = str_field(c, "id").unwrap_or("");
        let (blocked, revealed_key) = {
            let store = store_mutex.lock().unwrap();
            let cur_c = store.require("channel", cid)?;
            let blk = probe_block(&store, &cur_c, None).is_some();
            let rk = match non_empty_str(c, "credentialId") {
                Some(cr_id) if !blk => store.reveal(cr_id)?,
                _ => None,
            };
            (blk, rk)
        };
        if blocked {
            continue;
        }
        if non_empty_str(c, "credentialId").is_none() {
            channel_catalogs.push(json!({
                "channelId": cid,
                "status": "missing_key",
                "models": [],
            }));
            continue;
        }
        let proto = str_field(c, "protocol").unwrap_or("OpenAI");
        let base = canonical_api(str_field(c, "baseUrl").unwrap_or(""), proto)
            .map_err(|e| Problem::new(400, e))?;
        if !matches!(proto, "OpenAI" | "OpenAI Responses" | "Anthropic") {
            channel_catalogs.push(json!({
                "channelId": cid,
                "status": "unsupported_protocol",
                "models": [],
            }));
            continue;
        }
        let key = revealed_key.unwrap_or_default();
        let mut hdrs: Vec<(String, String)> = Vec::new();
        if let Some(arr) = c.get("headers").and_then(Value::as_array) {
            for h in arr {
                if let (Some(n), Some(v)) = (str_field(h, "name"), str_field(h, "value")) {
                    hdrs.push((n.to_string(), v.to_string()));
                }
            }
        }
        if str_field(c, "authType") == Some("api_key") {
            hdrs.push(("x-api-key".to_string(), key.clone()));
        } else {
            hdrs.push(("Authorization".to_string(), format!("Bearer {key}")));
        }

        let r = read_json(fetcher, &format!("{base}/v1/models"), &hdrs, 15_000).await;
        let rows_opt = r
            .get("data")
            .and_then(|d| d.get("data"))
            .and_then(Value::as_array);
        let names: Option<Vec<String>> = rows_opt.and_then(|arr| {
            let mut v = Vec::with_capacity(arr.len());
            for m in arr {
                v.push(m.get("id")?.as_str()?.to_string());
            }
            Some(v)
        });

        let r_status = str_field(&r, "status").unwrap_or("http_error");
        let final_status = if r_status == "ok" && names.is_none() {
            "unsupported_format"
        } else {
            r_status
        };
        let mut cat_obj = r.as_object().cloned().unwrap_or_default();
        cat_obj.shift_remove("data");
        cat_obj.insert("channelId".to_string(), json!(cid));
        cat_obj.insert(
            "connectionVersion".to_string(),
            json!(c.get("connectionVersion").and_then(Value::as_i64).unwrap_or(1)),
        );
        if let Some(msg) = cat_obj.get("message").and_then(Value::as_str) {
            let clean = if !key.is_empty() {
                msg.replace(&key, "[redacted]")
            } else {
                msg.to_string()
            };
            cat_obj.insert("message".to_string(), json!(clean));
        }
        cat_obj.insert("status".to_string(), json!(final_status));
        cat_obj.insert(
            "models".to_string(),
            json!(names.unwrap_or_default()),
        );
        channel_catalogs.push(Value::Object(cat_obj));
    }

    let listed: HashSet<String> = match &catalog {
        None => channel_catalogs
            .iter()
            .flat_map(|c| string_vec(c.get("models")))
            .collect(),
        Some(cat) => cat
            .iter()
            .filter_map(|m| non_empty_str(m, "name").map(String::from))
            .collect(),
    };

    let mut groups: Vec<Value> = Vec::new();
    if let Some(ref met_list) = metrics {
        let mut sorted = met_list.clone();
        sorted.sort_by(|a, b| {
            let sb = b.get("successRate").and_then(Value::as_f64).unwrap_or(-1.0);
            let sa = a.get("successRate").and_then(Value::as_f64).unwrap_or(-1.0);
            sb.partial_cmp(&sa).unwrap_or(std::cmp::Ordering::Equal)
        });
        for m in sorted.into_iter().take(detail_limit) {
            let Some(m_name) = non_empty_str(&m, "name").map(String::from) else {
                continue;
            };
            if !listed.contains(&m_name) {
                continue;
            }
            let qs = url::form_urlencoded::Serializer::new(String::new())
                .append_pair("model", &m_name)
                .append_pair("hours", &hours.to_string())
                .finish();
            let mut r = get_endpoint(&format!("/api/perf-metrics?{qs}")).await;
            let rows = if str_field(&r, "status") == Some("ok") {
                r.get("data").and_then(group_metrics)
            } else {
                None
            };
            if str_field(&r, "status") == Some("ok") && rows.is_none() {
                if let Some(rm) = r.as_object_mut() {
                    rm.insert("status".to_string(), json!("unsupported_format"));
                }
            }
            let obs_at = r.get("observedAt").cloned().unwrap_or(Value::Null);
            endpoints.push(r);
            if let Some(g_rows) = rows {
                for g in g_rows {
                    let mut gm = g.as_object().cloned().unwrap_or_default();
                    gm.insert("model".to_string(), json!(m_name));
                    gm.insert("observedAt".to_string(), obs_at.clone());
                    groups.push(Value::Object(gm));
                }
            }
        }
    }

    let clean_channels: Vec<Value> = target
        .channels
        .iter()
        .map(|c| {
            let mut cm = c.as_object().cloned().unwrap_or_default();
            cm.shift_remove("credentialId");
            cm.shift_remove("headers");
            Value::Object(cm)
        })
        .collect();
    let clean_endpoints: Vec<Value> = endpoints
        .into_iter()
        .map(|e| {
            let mut em = e.as_object().cloned().unwrap_or_default();
            em.shift_remove("data");
            Value::Object(em)
        })
        .collect();

    let (cov_listed, cov_with_stats, cov_not_listed) = match &catalog {
        None => (Value::Null, Value::Null, Value::Null),
        Some(cat) => {
            let mets = metrics.as_deref().unwrap_or(&[]);
            let ws = mets
                .iter()
                .filter(|m| non_empty_str(m, "name").is_some_and(|n| listed.contains(n)))
                .count();
            let snl = mets
                .iter()
                .filter(|m| non_empty_str(m, "name").is_none_or(|n| !listed.contains(n)))
                .count();
            (json!(cat.len()), json!(ws), json!(snl))
        }
    };

    Ok(json!({
        "url": target.url,
        "name": target.name,
        "scannedAt": now_iso(),
        "channels": clean_channels,
        "catalog": catalog,
        "metrics": metrics,
        "groups": groups,
        "channelCatalogs": channel_catalogs,
        "endpoints": clean_endpoints,
        "coverage": {
            "listed": cov_listed,
            "withStats": cov_with_stats,
            "statsNotListed": cov_not_listed,
        },
    }))
}

pub fn persist_scan(store: &mut Store, result: &Value, site_ids: &[String]) -> Result<(), Problem> {
    let now_ms = Utc::now().timestamp_millis();
    store.transaction(|store| {
        let mut ms_obj = result.as_object().cloned().unwrap_or_default();
        if let Some(u) = result.get("url") {
            ms_obj.insert("id".to_string(), u.clone());
        }
        store.put("modelScan", Value::Object(ms_obj))?;

        for sid in site_ids {
            let site = store.require("site", sid)?;
            let ver = site.get("version").cloned().unwrap_or(json!(1));
            let mut sm = site.as_object().cloned().unwrap_or_default();
            sm.insert(
                "websiteObservation".to_string(),
                result.get("website").cloned().unwrap_or(Value::Null),
            );
            sm.insert("version".to_string(), ver);
            store.put("site", Value::Object(sm))?;
        }

        let policy = policies(store);
        let scanned_at = result.get("scannedAt").cloned().unwrap_or_else(|| json!(now_iso()));
        let catalogs = result
            .get("channelCatalogs")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let metrics_arr = result.get("metrics").and_then(Value::as_array);
        let groups_arr = result
            .get("groups")
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or(&[]);

        for catalog in catalogs {
            let cid = str_field(&catalog, "channelId").unwrap_or("");
            let c = store.require("channel", cid)?;
            let cat_conn = catalog
                .get("connectionVersion")
                .and_then(Value::as_i64)
                .unwrap_or(1);
            let c_conn = c.get("connectionVersion").and_then(Value::as_i64).unwrap_or(1);
            if !eligible(store, &c, true) || cat_conn != c_conn {
                continue;
            }
            let cat_status = str_field(&catalog, "status").unwrap_or("");
            let cred_state = match cat_status {
                "ok" => "present",
                "login_required" => "authentication_failed",
                other => other,
            };
            let retry_at = if cat_status == "rate_limited" {
                catalog
                    .get("retryAt")
                    .filter(|v| !v.is_null())
                    .cloned()
                    .unwrap_or(Value::Null)
            } else {
                Value::Null
            };
            let mut cm = c.as_object().cloned().unwrap_or_default();
            cm.insert("lastScanAt".to_string(), scanned_at.clone());
            cm.insert(
                "catalogObservation".to_string(),
                json!({
                    "status": cat_status,
                    "at": scanned_at,
                    "connectionVersion": c_conn,
                }),
            );
            cm.insert("retryAt".to_string(), retry_at);
            cm.insert("credentialState".to_string(), json!(cred_state));
            store.put("channel", Value::Object(cm))?;

            if cat_status != "ok" {
                continue;
            }
            let listed_vec = string_vec(catalog.get("models"));
            let listed_set: HashSet<&str> = listed_vec.iter().map(String::as_str).collect();

            for o in store.list("offering") {
                if str_field(&o, "channelId") == Some(cid)
                    && non_empty_str(&o, "modelId").is_some_and(|mid| !listed_set.contains(mid))
                {
                    let over = o.get("version").and_then(Value::as_i64).unwrap_or(1);
                    let mut om = o.as_object().cloned().unwrap_or_default();
                    om.insert(
                        "catalog".to_string(),
                        json!({
                            "present": false,
                            "observedAt": scanned_at,
                        }),
                    );
                    om.insert("version".to_string(), json!(over + 1));
                    store.put("offering", Value::Object(om))?;
                }
            }

            let mut seen_models = HashSet::new();
            for model_id in &listed_vec {
                if !seen_models.insert(model_id.as_str()) {
                    continue;
                }
                let oid = format!("{cid}:{model_id}");
                let old = store.get("offering", &oid);
                let old_ver = old
                    .as_ref()
                    .and_then(|o| o.get("version").and_then(Value::as_i64));
                let cap_class = old
                    .as_ref()
                    .and_then(|o| non_empty_str(o, "capabilityClass"))
                    .unwrap_or("unclassified")
                    .to_string();
                let met = metrics_arr.and_then(|arr| {
                    arr.iter()
                        .find(|m| str_field(m, "name") == Some(model_id.as_str()))
                });
                let grps: Vec<Value> = groups_arr
                    .iter()
                    .filter(|g| str_field(g, "model") == Some(model_id.as_str()))
                    .cloned()
                    .collect();
                let proposed = model_preference(model_id, &policy)
                    .map(|p| p.proposed_class)
                    .unwrap_or_else(|| "unclassified".to_string());
                let cand = match met {
                    Some(m) => assessment(m, now_ms),
                    None => "无统计数据",
                };

                let mut om = old
                    .and_then(|o| o.as_object().cloned())
                    .unwrap_or_default();
                om.insert("id".to_string(), json!(oid));
                om.insert("channelId".to_string(), json!(cid));
                om.insert("modelId".to_string(), json!(model_id));
                om.insert("capabilityClass".to_string(), json!(cap_class));
                om.insert(
                    "catalog".to_string(),
                    json!({
                        "present": true,
                        "observedAt": scanned_at,
                        "connectionVersion": c_conn,
                    }),
                );
                om.insert("proposedClass".to_string(), json!(proposed));
                om.insert(
                    "stationMetrics".to_string(),
                    met.cloned().unwrap_or(Value::Null),
                );
                om.insert("stationGroups".to_string(), Value::Array(grps));
                om.insert("candidate".to_string(), json!(cand));
                om.insert("version".to_string(), json!(old_ver.map(|v| v + 1).unwrap_or(1)));
                store.put("offering", Value::Object(om))?;
            }
        }
        Ok(())
    })?;

    observe_scan_health(store, result)?;
    upstream::distribution_reconcile(store, None)?;
    Ok(())
}

pub async fn run_scan<F>(
    store_mutex: &Arc<Mutex<Store>>,
    fetcher: &Arc<dyn Fetcher>,
    input: &Value,
    progress: F,
) -> Result<Value, Problem>
where
    F: Fn(Map<String, Value>) + Send + Sync + 'static,
{
    let req_cids: HashSet<String> = string_vec(input.get("channelIds")).into_iter().collect();
    let req_sids: HashSet<String> = string_vec(input.get("siteIds")).into_iter().collect();

    let (targets_vec, excluded, concurrency, detail_limit) = {
        let mut store = store_mutex.lock().unwrap();
        let policy = policies(&store);
        let conc = policy
            .get("scanConcurrency")
            .and_then(Value::as_u64)
            .unwrap_or(5)
            .max(1) as usize;
        let max_cand = policy
            .get("maxCandidates")
            .and_then(Value::as_u64)
            .unwrap_or(5) as usize;
        let sites = store.list("site");
        let channels: Vec<Value> = store
            .list("channel")
            .into_iter()
            .filter(|c| {
                let cid = str_field(c, "id").unwrap_or("");
                let sid = str_field(c, "siteId").unwrap_or("");
                (req_cids.is_empty() || req_cids.contains(cid))
                    && (req_sids.is_empty() || req_sids.contains(sid))
            })
            .collect();

        let mut ready = Vec::new();
        let mut ready_ids = HashSet::new();
        for c in &channels {
            if eligible(&store, c, true) {
                let mut maint = c
                    .get("maintenance")
                    .and_then(Value::as_object)
                    .cloned()
                    .unwrap_or_default();
                maint.insert("lastScanAttemptAt".to_string(), json!(now_iso()));
                let mut cm = c.as_object().cloned().unwrap_or_default();
                cm.insert("maintenance".to_string(), Value::Object(maint));
                let saved = store.put("channel", Value::Object(cm))?;
                if let Some(id) = non_empty_str(&saved, "id") {
                    ready_ids.insert(id.to_string());
                }
                ready.push(saved);
            }
        }

        let excluded: Vec<Value> = channels
            .iter()
            .filter(|c| non_empty_str(c, "id").is_none_or(|id| !ready_ids.contains(id)))
            .map(|c| {
                let rsn = probe_block(&store, c, Some(&channels)).unwrap_or("此渠道不参加主动验证");
                json!({
                    "channelId": c.get("id"),
                    "reason": rsn,
                })
            })
            .collect();

        let mut target_order: Vec<String> = Vec::new();
        let mut target_map: HashMap<String, ScanTarget> = HashMap::new();
        for c in ready {
            let sid = str_field(&c, "siteId").unwrap_or("").to_string();
            let site = sites.iter().find(|s| str_field(s, "id") == Some(sid.as_str()));
            let raw_u = site
                .and_then(|s| non_empty_str(s, "url"))
                .or_else(|| non_empty_str(&c, "baseUrl"))
                .unwrap_or("");
            let orig = url_origin(raw_u).ok_or_else(|| Problem::new(400, "Invalid URL"))?;
            let entry = target_map.entry(orig.clone()).or_insert_with(|| {
                target_order.push(orig.clone());
                let name = site
                    .and_then(|s| non_empty_str(s, "name"))
                    .or_else(|| non_empty_str(&c, "name"))
                    .unwrap_or("")
                    .to_string();
                ScanTarget {
                    url: orig,
                    name,
                    site_ids: Vec::new(),
                    channels: Vec::new(),
                }
            });
            if !entry.site_ids.contains(&sid) {
                entry.site_ids.push(sid);
            }
            let hdrs = channel_headers(&store, &c);
            let auth_type = non_empty_str(&c, "authType").unwrap_or("bearer").to_string();
            let mut cm = c.as_object().cloned().unwrap_or_default();
            cm.insert("authType".to_string(), json!(auth_type));
            cm.insert("headers".to_string(), Value::Array(hdrs));
            entry.channels.push(Value::Object(cm));
        }

        let targets_vec: Vec<ScanTarget> = target_order
            .into_iter()
            .filter_map(|k| target_map.remove(&k))
            .collect();
        (targets_vec, excluded, conc, max_cand)
    };

    let total = targets_vec.len();
    let progress = Arc::new(progress);
    {
        let mut init = Map::new();
        init.insert("stage".to_string(), json!("读取模型目录与站方指标"));
        init.insert(
            "result".to_string(),
            json!({
                "completed": 0,
                "total": total,
                "excluded": excluded,
            }),
        );
        progress(init);
    }

    if total == 0 {
        return Ok(json!({
            "sites": [],
            "excluded": excluded,
        }));
    }

    let queue = Arc::new(Mutex::new(VecDeque::from(targets_vec)));
    let results = Arc::new(Mutex::new(Vec::<Value>::new()));
    let completed = Arc::new(Mutex::new(0usize));
    let excluded_arc = Arc::new(excluded);

    let worker_count = concurrency.min(total);
    let mut handles = Vec::with_capacity(worker_count);
    for _ in 0..worker_count {
        let q = Arc::clone(&queue);
        let res_vec = Arc::clone(&results);
        let comp = Arc::clone(&completed);
        let excl = Arc::clone(&excluded_arc);
        let prog = Arc::clone(&progress);
        let st_mtx = Arc::clone(store_mutex);
        let ft = Arc::clone(fetcher);

        handles.push(tokio::spawn(async move {
            loop {
                let Some(mut target) = q.lock().unwrap().pop_front() else {
                    break;
                };
                {
                    let store = st_mtx.lock().unwrap();
                    target.channels.retain(|c| {
                        let cid = str_field(c, "id").unwrap_or("");
                        store
                            .get("channel", cid)
                            .is_some_and(|fresh_c| eligible(&store, &fresh_c, true))
                    });
                }
                if target.channels.is_empty() {
                    let cur_sites = res_vec.lock().unwrap().clone();
                    let cur_comp = {
                        let mut c = comp.lock().unwrap();
                        *c += 1;
                        *c
                    };
                    let mut m = Map::new();
                    m.insert(
                        "result".to_string(),
                        json!({
                            "completed": cur_comp,
                            "total": total,
                            "excluded": *excl,
                            "sites": cur_sites,
                        }),
                    );
                    prog(m);
                    continue;
                }

                let website = match ft
                    .fetch(HttpRequest {
                        url: target.url.clone(),
                        method: "GET".to_string(),
                        headers: Vec::new(),
                        body: None,
                        follow_redirects: true,
                        timeout_ms: 15_000,
                    })
                    .await
                {
                    Ok(r) => json!({
                        "observedAt": now_iso(),
                        "status": if r.is_ok() { "reachable" } else { "http_error" },
                        "httpStatus": r.status,
                    }),
                    Err(_) => json!({
                        "observedAt": now_iso(),
                        "status": "unreachable",
                    }),
                };

                let mut site_res = scan_site(&st_mtx, ft.as_ref(), &target, 24, detail_limit).await?;
                if let Some(m) = site_res.as_object_mut() {
                    m.insert("website".to_string(), website);
                }
                {
                    let mut store = st_mtx.lock().unwrap();
                    persist_scan(&mut store, &site_res, &target.site_ids)?;
                }
                let cur_sites = {
                    let mut rv = res_vec.lock().unwrap();
                    rv.push(site_res);
                    rv.clone()
                };
                let cur_comp = {
                    let mut c = comp.lock().unwrap();
                    *c += 1;
                    *c
                };
                let mut m = Map::new();
                m.insert(
                    "result".to_string(),
                    json!({
                        "completed": cur_comp,
                        "total": total,
                        "excluded": *excl,
                        "sites": cur_sites,
                    }),
                );
                prog(m);
            }
            Ok::<(), Problem>(())
        }));
    }

    for h in handles {
        h.await.map_err(Problem::internal)??;
    }

    let final_sites = results.lock().unwrap().clone();
    Ok(json!({
        "sites": final_sites,
        "excluded": *excluded_arc,
    }))
}

pub fn scan_candidates(store: &Store, channel_id: &str) -> Result<Vec<Value>, Problem> {
    let c = store.require("channel", channel_id)?;
    if !eligible(store, &c, false) {
        return Err(Problem::new(400, "该资源不参加主动文字验证"));
    }
    let p = policies(store);
    let now_ms = Utc::now().timestamp_millis();
    let p_samples = p.get("samples").and_then(Value::as_i64).unwrap_or(5);
    let p_warn = p.get("warn").and_then(Value::as_f64).unwrap_or(80.0);
    let new_models_ms =
        (p.get("newModelsHours").and_then(Value::as_f64).unwrap_or(24.0) * 3_600_000.0) as i64;
    let maint_ms =
        (p.get("maintenanceHours").and_then(Value::as_f64).unwrap_or(6.0) * 3_600_000.0) as i64;
    let max_cand = p.get("maxCandidates").and_then(Value::as_u64).unwrap_or(5) as usize;
    let c_conn = c.get("connectionVersion").and_then(Value::as_i64).unwrap_or(1);
    let c_unstable = archive_of(&c, None).iter().any(|r| r == "unstable");
    let c_models: HashSet<String> = string_vec(c.get("models")).into_iter().collect();

    let is_weak = |o: &Value| -> bool {
        let Some(g) = o.get("grade") else {
            return false;
        };
        let s = g.get("samples").and_then(Value::as_i64).unwrap_or(0);
        let sr = g.get("successRate").and_then(Value::as_f64);
        s >= p_samples && sr.is_some_and(|r| r < p_warn)
    };

    let mut list: Vec<Value> = store
        .list("offering")
        .into_iter()
        .filter(|o| {
            if str_field(o, "channelId") != Some(channel_id) {
                return false;
            }
            let Some(cat) = o.get("catalog") else {
                return false;
            };
            if cat.get("present").and_then(Value::as_bool) != Some(true)
                || cat.get("connectionVersion").and_then(Value::as_i64).unwrap_or(1) != c_conn
            {
                return false;
            }
            let mid = str_field(o, "modelId").unwrap_or("");
            if model_preference(mid, &p).is_none() {
                return false;
            }
            let sr_zero = o
                .get("stationMetrics")
                .and_then(|sm| sm.get("successRate"))
                .and_then(Value::as_f64)
                == Some(0.0);
            let bad_cand = matches!(str_field(o, "candidate"), Some("最近失败" | "近期连续失败"));
            if sr_zero || bad_cand {
                return false;
            }
            let weak = is_weak(o);
            let ver_at_ms = o
                .get("verification")
                .and_then(|v| non_empty_str(v, "at"))
                .and_then(parse_iso_ms);
            let need_verify = !verified(o, &c)
                || weak
                || ver_at_ms.is_none_or(|ms| now_ms - ms >= new_models_ms);
            if !need_verify {
                return false;
            }
            let Some(v_ms) = ver_at_ms else {
                return true;
            };
            let v_conn = o
                .get("verification")
                .and_then(|v| v.get("connectionVersion"))
                .and_then(Value::as_i64)
                .unwrap_or(1);
            if v_conn != c_conn {
                return true;
            }
            let v_ok = o
                .get("verification")
                .and_then(|v| str_field(v, "result"))
                == Some("success");
            let interval = if v_ok && !c_unstable && !weak {
                new_models_ms
            } else {
                maint_ms
            };
            now_ms - v_ms >= interval
        })
        .collect();

    list.sort_by(|a, b| {
        let srb = b
            .get("stationMetrics")
            .and_then(|sm| sm.get("successRate"))
            .and_then(Value::as_f64)
            .unwrap_or(-1.0);
        let sra = a
            .get("stationMetrics")
            .and_then(|sm| sm.get("successRate"))
            .and_then(Value::as_f64)
            .unwrap_or(-1.0);
        if let Some(ord) = srb.partial_cmp(&sra) {
            if ord != std::cmp::Ordering::Equal {
                return ord;
            }
        }
        let ma = str_field(a, "modelId").unwrap_or("");
        let mb = str_field(b, "modelId").unwrap_or("");
        let ra = model_preference(ma, &p).map(|x| x.rank).unwrap_or(usize::MAX);
        let rb = model_preference(mb, &p).map(|x| x.rank).unwrap_or(usize::MAX);
        ra.cmp(&rb)
            .then_with(|| c_models.contains(mb).cmp(&c_models.contains(ma)))
            .then_with(|| locale_numeric_cmp(mb, ma))
    });
    list.truncate(max_cand);
    Ok(list)
}

use crate::canonical::{deep_equal, ms_to_iso, now_iso};
use crate::channel_rules::{is_truthy, non_empty_str, str_field, string_vec};
use crate::domain::{error_type, url_hostname, url_origin};
use crate::errors::{public_value, redact_error_text, Problem};
use crate::fetcher::{Fetcher, HttpRequest};
use crate::ingest::{hub_sync_state, record_call, CallFields};
use crate::policy_health::reconcile_call_health;
use crate::resources::{create_channel, ensure_site};
use crate::store::Store;
use crate::upstream;
use chrono::Utc;
use regex_lite::Regex;
use rusqlite::{params, OptionalExtension};
use serde_json::{json, Map, Value};
use std::collections::HashSet;
use std::sync::{Mutex, OnceLock};
use uuid::Uuid;

pub fn val_id_str(v: Option<&Value>) -> String {
    match v {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Number(n)) => n.to_string(),
        _ => String::new(),
    }
}

pub fn configuration_version(s: &Value) -> Value {
    let mut m = s.as_object().cloned().unwrap_or_default();
    if let Some(ver_str) = m.get("version").and_then(Value::as_str).map(String::from) {
        m.insert("platformVersion".to_string(), Value::String(ver_str));
        m.insert("version".to_string(), json!(1));
    } else {
        let ver = m.get("version").and_then(Value::as_i64).unwrap_or(1);
        m.insert("version".to_string(), json!(ver));
    }
    Value::Object(m)
}

fn protocol_for(ty: i64) -> String {
    match ty {
        1 | 25 | 43 | 60 | 62 | 63 => "OpenAI".to_string(),
        14 => "Anthropic".to_string(),
        24 => "Gemini".to_string(),
        other => format!("New API 类型 {other}"),
    }
}

fn default_base(ty: i64) -> Option<&'static str> {
    match ty {
        1 => Some("https://api.openai.com"),
        14 => Some("https://api.anthropic.com"),
        24 => Some("https://generativelanguage.googleapis.com"),
        25 => Some("https://api.moonshot.cn"),
        43 => Some("https://api.deepseek.com"),
        _ => None,
    }
}

fn is_internal_url(url: Option<&str>) -> bool {
    let Some(u) = url.filter(|s| !s.is_empty()) else {
        return false;
    };
    let Some(host) = url_hostname(u) else {
        return false;
    };
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| {
        Regex::new(r"^(localhost$|127\.|10\.|192\.168\.|172\.(1[6-9]|2\d|3[01])\.|cpa$|new-api$)")
            .unwrap()
    });
    re.is_match(&host)
}

fn header_names(val: Option<&Value>) -> Vec<String> {
    match val {
        Some(Value::String(s)) if !s.is_empty() => serde_json::from_str::<Value>(s)
            .ok()
            .and_then(|v| v.as_object().map(|m| m.keys().cloned().collect()))
            .unwrap_or_default(),
        Some(Value::Object(m)) => m.keys().cloned().collect(),
        _ => Vec::new(),
    }
}

pub fn list_sources(store: &Store) -> Vec<Value> {
    let rows = store
        .setting("sources")
        .and_then(|v| v.as_array().cloned())
        .unwrap_or_default();
    rows.into_iter()
        .filter(|s| str_field(s, "kind") != Some("cpa"))
        .map(|s| {
            let cv = configuration_version(&s);
            let id = str_field(&cv, "id").unwrap_or("").to_string();
            let cred_status = if non_empty_str(&cv, "credentialId").is_some() {
                "present"
            } else {
                "missing"
            };
            let received_at = store
                .setting(&format!("received:{id}"))
                .unwrap_or(Value::Null);
            let mut m = public_value(&cv).as_object().cloned().unwrap_or_default();
            m.insert("credentialStatus".to_string(), json!(cred_status));
            m.insert("receivedAt".to_string(), received_at);
            if str_field(&cv, "kind") == Some("all-api-hub") {
                m.insert("hubSync".to_string(), hub_sync_state(store, &id));
            }
            Value::Object(m)
        })
        .collect()
}

pub fn get_source(store: &Store, id: &str) -> Result<Value, Problem> {
    let rows = store
        .setting("sources")
        .and_then(|v| v.as_array().cloned())
        .unwrap_or_default();
    rows.into_iter()
        .find(|s| str_field(s, "id") == Some(id))
        .map(|s| configuration_version(&s))
        .ok_or_else(|| Problem::new(404, "来源不存在"))
}

pub fn save_source(
    store: &mut Store,
    data: &Map<String, Value>,
    id: Option<&str>,
    version: Option<i64>,
) -> Result<Value, Problem> {
    let rows = store
        .setting("sources")
        .and_then(|v| v.as_array().cloned())
        .unwrap_or_default();
    let old = match id {
        Some(sid) => Some(get_source(store, sid)?),
        None => None,
    };
    if let Some(ref o) = old {
        let old_ver = o.get("version").and_then(Value::as_i64).unwrap_or(1);
        if Some(old_ver) != version {
            return Err(Problem::version_conflict("来源已更新", old_ver));
        }
    }

    let mut source = Map::new();
    source.insert("enabled".to_string(), json!(true));
    source.insert("syncEnabled".to_string(), json!(false));
    source.insert("inventoryMinutes".to_string(), json!(10));
    source.insert("callsMinutes".to_string(), json!(1));
    if let Some(ref o) = old {
        if let Some(om) = o.as_object() {
            for (k, v) in om {
                source.insert(k.clone(), v.clone());
            }
        }
    }
    for (k, v) in data {
        source.insert(k.clone(), v.clone());
    }
    let next_id = old
        .as_ref()
        .and_then(|o| non_empty_str(o, "id").map(String::from))
        .unwrap_or_else(|| Uuid::new_v4().to_string());
    let next_ver = old
        .as_ref()
        .and_then(|o| o.get("version").and_then(Value::as_i64))
        .map(|v| v + 1)
        .unwrap_or(1);
    source.insert("id".to_string(), json!(next_id));
    source.insert("version".to_string(), json!(next_ver));

    let kind = source
        .get("kind")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    if kind == "cpa" {
        return Err(Problem::new(400, "CPA 本版不接入"));
    }

    if let (Some(old_u), Some(new_u)) = (
        old.as_ref().and_then(|o| non_empty_str(o, "url")),
        data.get("url").and_then(Value::as_str).filter(|s| !s.is_empty()),
    ) {
        if url_origin(old_u) != url_origin(new_u) {
            source.insert("credentialId".to_string(), Value::Null);
            source.insert("syncEnabled".to_string(), json!(false));
            source.insert("cursor".to_string(), Value::Null);
            source.insert("lastInventoryAt".to_string(), Value::Null);
            source.insert("lastCallsAt".to_string(), Value::Null);
        }
    }

    let sync_en = source
        .get("syncEnabled")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let has_last_inv = old
        .as_ref()
        .and_then(|o| non_empty_str(o, "lastInventoryAt"))
        .is_some();
    if sync_en && !has_last_inv {
        return Err(Problem::new(
            409,
            "请先预览并完成首次同步，再开启自动同步",
        ));
    }
    let has_url = source
        .get("url")
        .and_then(Value::as_str)
        .is_some_and(|s| !s.is_empty());
    if matches!(kind.as_str(), "newapi" | "sillytavern") && !has_url {
        return Err(Problem::new(400, "该来源需要服务地址"));
    }
    if !source.contains_key("url") {
        source.insert("url".to_string(), Value::Null);
    }

    let mut next_rows: Vec<Value> = rows
        .into_iter()
        .filter(|s| str_field(s, "id") != Some(next_id.as_str()))
        .collect();
    next_rows.push(Value::Object(source));
    store.set_setting("sources", &Value::Array(next_rows))?;

    list_sources(store)
        .into_iter()
        .find(|s| str_field(s, "id") == Some(next_id.as_str()))
        .ok_or_else(|| Problem::internal("来源保存后读取失败"))
}

pub fn update_source(store: &mut Store, id: &str, changes: &Map<String, Value>) -> Result<(), Problem> {
    let rows = store
        .setting("sources")
        .and_then(|v| v.as_array().cloned())
        .unwrap_or_default();
    let updated: Vec<Value> = rows
        .into_iter()
        .map(|s| {
            if str_field(&s, "id") == Some(id) {
                let mut m = s.as_object().cloned().unwrap_or_default();
                for (k, v) in changes {
                    m.insert(k.clone(), v.clone());
                }
                Value::Object(m)
            } else {
                s
            }
        })
        .collect();
    store.set_setting("sources", &Value::Array(updated))?;
    Ok(())
}

pub async fn source_request(
    store_mutex: &Mutex<Store>,
    fetcher: &dyn Fetcher,
    source: &Value,
    path: &str,
    method: &str,
    body: Option<&Value>,
) -> Result<Value, Problem> {
    if str_field(source, "kind") == Some("cpa") {
        return Err(Problem::new(409, "CPA 本版不接入"));
    }
    let key = if let Some(cid) = non_empty_str(source, "credentialId") {
        let store = store_mutex.lock().unwrap();
        store.reveal(cid)?
    } else {
        None
    };
    let base = str_field(source, "url").unwrap_or("").trim_end_matches('/');
    let url = format!("{base}{path}");
    let source_name = str_field(source, "name").unwrap_or("来源");

    let mut headers = vec![
        ("Accept".to_string(), "application/json".to_string()),
        ("Content-Type".to_string(), "application/json".to_string()),
    ];
    if let Some(ref k) = key {
        headers.push(("Authorization".to_string(), format!("Bearer {k}")));
    }
    if let Some(uid) = source.get("userId").and_then(Value::as_i64) {
        headers.push(("New-Api-User".to_string(), uid.to_string()));
    }
    let body_str = match body {
        Some(b) => Some(serde_json::to_string(b).map_err(Problem::internal)?),
        None => None,
    };

    let resp = fetcher
        .fetch(HttpRequest {
            url,
            method: method.to_string(),
            headers,
            body: body_str,
            follow_redirects: false,
            timeout_ms: 20_000,
        })
        .await
        .map_err(|e| Problem::new(502, redact_error_text(&e.message)))?;

    if !resp.is_ok() {
        return Err(Problem::with_code(
            502,
            format!("{source_name} HTTP {}", resp.status),
            Some(json!({ "httpStatus": resp.status })),
            "source_http_error",
        ));
    }

    let data: Value = serde_json::from_str(&resp.body)
        .map_err(|_| Problem::new(502, format!("{source_name} 返回非 JSON 内容")))?;
    if data.get("success") == Some(&Value::Bool(false)) || is_truthy(data.get("error")) {
        let mut msg = non_empty_str(&data, "message")
            .or_else(|| data.get("error").and_then(|e| non_empty_str(e, "message")))
            .unwrap_or("来源接口未完成操作")
            .to_string();
        if let Some(ref k) = key {
            if !k.is_empty() {
                msg = msg.replace(k, "[凭据已隐藏]");
            }
        }
        let clean = redact_error_text(&msg);
        return Err(Problem::with_code(
            502,
            format!("{source_name}：{clean}"),
            None,
            "source_api_error",
        ));
    }
    Ok(data.get("data").cloned().unwrap_or(data))
}

pub async fn source_configure_channel(
    store_mutex: &Mutex<Store>,
    fetcher: &dyn Fetcher,
    source: &Value,
    data: &Value,
) -> Result<Option<Value>, Problem> {
    let mut changes = data.as_object().cloned().unwrap_or_default();
    for strip in [
        "status",
        "channel_info",
        "created_time",
        "test_time",
        "response_time",
        "balance",
        "balance_updated_time",
        "used_quota",
    ] {
        changes.shift_remove(strip);
    }
    if changes.keys().all(|k| k == "id") {
        return Ok(None);
    }
    let res = source_request(
        store_mutex,
        fetcher,
        source,
        "/api/channel/",
        "PUT",
        Some(&Value::Object(changes)),
    )
    .await?;
    Ok(Some(res))
}

pub async fn source_pages(
    store_mutex: &Mutex<Store>,
    fetcher: &dyn Fetcher,
    source: &Value,
    path: &str,
    query: &[(&str, String)],
) -> Result<Vec<Value>, Problem> {
    let mut rows = Vec::new();
    for p in 1..=1000 {
        let qs = {
            let mut ser = url::form_urlencoded::Serializer::new(String::new());
            for (k, v) in query {
                ser.append_pair(k, v);
            }
            ser.append_pair("p", &p.to_string());
            ser.append_pair("page_size", "100");
            ser.finish()
        };
        let data = source_request(
            store_mutex,
            fetcher,
            source,
            &format!("{path}?{qs}"),
            "GET",
            None,
        )
        .await?;
        let items = data
            .get("items")
            .unwrap_or(&data)
            .as_array()
            .ok_or_else(|| Problem::new(502, "来源分页格式不兼容"))?;
        let count = items.len();
        rows.extend(items.iter().cloned());
        let total_done = data
            .get("total")
            .and_then(Value::as_u64)
            .is_some_and(|tot| rows.len() as u64 >= tot);
        if count < 100 || total_done {
            return Ok(rows);
        }
    }
    Err(Problem::new(502, "来源分页未结束，请缩小同步范围"))
}

pub async fn find_by_tag(
    store_mutex: &Mutex<Store>,
    fetcher: &dyn Fetcher,
    source: &Value,
    tag: &str,
) -> Result<Option<Value>, Problem> {
    let list = source_pages(store_mutex, fetcher, source, "/api/channel/", &[]).await?;
    Ok(list.into_iter().find(|r| str_field(r, "tag") == Some(tag)))
}

pub fn find_channel(store: &Store, source_id: &str, external_id: &str) -> Option<Value> {
    let id = store.ref_get(source_id, "channel", external_id).or_else(|| {
        store.list("channel").into_iter().find_map(|c| {
            let gw = c.get("gateway")?;
            if str_field(gw, "sourceId") == Some(source_id)
                && val_id_str(gw.get("channelId")) == external_id
            {
                non_empty_str(&c, "id").map(String::from)
            } else {
                None
            }
        })
    })?;
    store.get("channel", &id)
}

fn managed_browser_image(
    store: &Store,
    source_id: &str,
    external_id: &str,
    base_url: Option<&str>,
) -> bool {
    let Some(bu) = base_url else {
        return false;
    };
    let Some(c) = find_channel(store, source_id, external_id) else {
        return false;
    };
    let Some(adapter) = c.get("browserImageAdapter") else {
        return false;
    };
    matches!(str_field(adapter, "provider"), Some("oaichat" | "wanzij"))
        && str_field(adapter, "baseUrl") == Some(bu)
        && str_field(&c, "baseUrl") == Some(bu)
        && c.get("gateway")
            .is_some_and(|gw| str_field(gw, "sourceId") == Some(source_id) && val_id_str(gw.get("channelId")) == external_id)
}

fn import_channel(store: &mut Store, source: &Value, mut row: Value) -> Result<Value, Problem> {
    let source_id = str_field(source, "id").unwrap_or("");
    let ext_id = str_field(&row, "externalId").unwrap_or("").to_string();
    let row_name = row.get("name").cloned().unwrap_or(Value::Null);
    let row_bu = non_empty_str(&row, "baseUrl").map(String::from);

    if row.get("internal").and_then(Value::as_bool) == Some(true)
        && managed_browser_image(store, source_id, &ext_id, row_bu.as_deref())
    {
        if let Some(rm) = row.as_object_mut() {
            rm.insert("internal".to_string(), json!(false));
        }
    }

    if let Some(offering) = store.list("offering").into_iter().find(|o| {
        o.get("gateway").is_some_and(|gw| {
            str_field(gw, "sourceId") == Some(source_id)
                && val_id_str(gw.get("channelId")) == ext_id
        })
    }) {
        return Ok(json!({
            "id": offering.get("channelId"),
            "name": row_name,
            "result": "managed_model_observed",
            "modelId": offering.get("modelId"),
        }));
    }

    let old = find_channel(store, source_id, &ext_id);
    let is_internal = row.get("internal").and_then(Value::as_bool) == Some(true);
    if is_internal || row_bu.is_none() {
        if let Some(old_c) = old {
            if is_internal {
                let mut obs = row.as_object().cloned().unwrap_or_default();
                obs.insert("observedAt".to_string(), json!(now_iso()));
                obs.insert("present".to_string(), json!(true));
                let mut cm = old_c.as_object().cloned().unwrap_or_default();
                cm.insert("internal".to_string(), json!(true));
                cm.insert("sourceObservation".to_string(), Value::Object(obs));
                store.put("channel", Value::Object(cm))?;
            }
        }
        return Ok(json!({
            "externalId": ext_id,
            "name": row_name,
            "result": "excluded",
            "reason": if is_internal { "内部订阅转发" } else { "来源未提供可识别的上游地址" },
        }));
    }

    let mut observed = row.as_object().cloned().unwrap_or_default();
    observed.insert("observedAt".to_string(), json!(now_iso()));
    observed.insert("present".to_string(), json!(true));

    if let Some(old_c) = old {
        let old_id = str_field(&old_c, "id").unwrap_or("").to_string();
        let prev_obs = old_c.get("sourceObservation");
        let mut changed_fields = Vec::new();
        if let Some(rm) = row.as_object() {
            for (k, rv) in rm {
                let eq = prev_obs
                    .and_then(|p| p.get(k))
                    .is_some_and(|pv| deep_equal(pv, rv));
                if !eq {
                    changed_fields.push(k.clone());
                }
            }
        }
        let mut cm = old_c.as_object().cloned().unwrap_or_default();
        cm.insert("sourceObservation".to_string(), Value::Object(observed));
        cm.insert("internal".to_string(), json!(false));
        store.put("channel", Value::Object(cm))?;
        store.ref_set(source_id, "channel", &ext_id, &old_id)?;
        return Ok(json!({
            "id": old_id,
            "name": row_name,
            "result": if changed_fields.is_empty() { "unchanged" } else { "updated" },
            "fields": changed_fields,
        }));
    }

    let bu = row_bu.unwrap_or_default();
    let site_orig = url_origin(&bu).ok_or_else(|| Problem::new(400, "Invalid URL"))?;
    let site = ensure_site(
        store,
        &json!({ "name": row_name, "url": site_orig }),
        source_id,
    )?;
    if is_truthy(site.get("curation")) {
        return Ok(json!({
            "externalId": ext_id,
            "name": row_name,
            "result": "unlinked",
            "reason": "终版已有站点，仅记录来源配置，不新增渠道",
        }));
    }
    let site_id = str_field(&site, "id").unwrap_or("").to_string();
    let account_ref = format!("gateway:{ext_id}");
    let account_id = match store.ref_get(source_id, "account", &account_ref) {
        Some(aid) => aid,
        None => {
            let aid = Uuid::new_v4().to_string();
            store.put(
                "account",
                json!({
                    "id": aid,
                    "siteId": site_id,
                    "name": "网关连接 · 账号待关联",
                    "balance": null,
                    "unit": "待确认",
                    "quota": "long",
                    "benefit": {},
                    "source": source_id,
                    "unlinked": true,
                }),
            )?;
            store.ref_set(source_id, "account", &account_ref, &aid)?;
            aid
        }
    };

    let c = create_channel(
        store,
        &json!({
            "siteId": site_id,
            "accountId": account_id,
            "name": row_name,
            "baseUrl": bu,
            "models": row.get("models"),
            "protocol": row.get("protocol"),
            "enabled": row.get("enabled"),
            "gateway": row.get("gateway"),
            "group": row.get("group"),
            "priority": row.get("priority"),
            "weight": row.get("weight"),
            "bindings": ["New API"],
            "sourceObservation": Value::Object(observed),
        }),
    )?;
    let cid = str_field(&c, "id").unwrap_or("").to_string();
    store.ref_set(source_id, "channel", &ext_id, &cid)?;
    Ok(json!({
        "id": cid,
        "name": row_name,
        "result": "created",
    }))
}

pub async fn source_inventory(
    store_mutex: &Mutex<Store>,
    fetcher: &dyn Fetcher,
    source: &Value,
) -> Result<Vec<Value>, Problem> {
    let kind = str_field(source, "kind").unwrap_or("");
    if kind != "newapi" {
        return Err(Problem::new(
            400,
            if kind == "cpa" {
                "CPA 本版不接入"
            } else {
                "此来源由客户端上报，不提供服务器拉取"
            },
        ));
    }
    let source_id = str_field(source, "id").unwrap_or("").to_string();
    let started_at = Utc::now().timestamp_millis();
    let channels = source_pages(store_mutex, fetcher, source, "/api/channel/", &[]).await?;

    let mut store = store_mutex.lock().unwrap();
    upstream::distribution_observe_newapi(&mut store, &source_id, &channels, started_at)?;

    let out = channels
        .into_iter()
        .map(|x| {
            let ty = x.get("type").and_then(Value::as_i64).unwrap_or(1);
            let base_url = non_empty_str(&x, "base_url")
                .map(String::from)
                .or_else(|| default_base(ty).map(String::from));
            let ext_id = val_id_str(x.get("id"));
            let models: Vec<String> = str_field(&x, "models")
                .unwrap_or("")
                .split(',')
                .filter(|s| !s.is_empty())
                .map(String::from)
                .collect();
            let status = x.get("status").and_then(Value::as_i64).unwrap_or(0);
            let internal = is_internal_url(base_url.as_deref())
                && !managed_browser_image(&store, &source_id, &ext_id, base_url.as_deref());
            json!({
                "externalId": ext_id,
                "name": x.get("name"),
                "baseUrl": base_url,
                "nativeType": x.get("type"),
                "models": models,
                "protocol": protocol_for(ty),
                "enabled": status == 1,
                "status": x.get("status"),
                "gateway": { "sourceId": source_id, "channelId": x.get("id") },
                "group": x.get("group"),
                "priority": x.get("priority").and_then(Value::as_i64).unwrap_or(0),
                "weight": x.get("weight").and_then(Value::as_i64).unwrap_or(100),
                "modelMapping": str_field(&x, "model_mapping").unwrap_or(""),
                "headerNames": header_names(x.get("header_override")),
                "hasCompatibilitySettings": is_truthy(x.get("setting")),
                "internal": internal,
            })
        })
        .collect();
    Ok(out)
}

pub async fn source_preview(
    store_mutex: &Mutex<Store>,
    fetcher: &dyn Fetcher,
    id: &str,
) -> Result<Value, Problem> {
    let source = {
        let store = store_mutex.lock().unwrap();
        get_source(&store, id)?
    };
    let rows = source_inventory(store_mutex, fetcher, &source).await?;
    let mut store = store_mutex.lock().unwrap();
    let preview = store.put(
        "sourcePreview",
        json!({
            "id": Uuid::new_v4().to_string(),
            "sourceId": id,
            "sourceVersion": source.get("version"),
            "rows": rows,
            "at": now_iso(),
        }),
    )?;
    let items: Vec<Value> = rows
        .iter()
        .map(|row| {
            let ext_id = str_field(row, "externalId").unwrap_or("");
            let c = find_channel(&store, id, ext_id);
            let is_excl = row.get("internal").and_then(Value::as_bool) == Some(true)
                || non_empty_str(row, "baseUrl").is_none();
            let res = if is_excl {
                "excluded"
            } else if c.is_some() {
                "linked"
            } else {
                "new"
            };
            let mut m = row.as_object().cloned().unwrap_or_default();
            m.insert(
                "existingChannelId".to_string(),
                c.and_then(|ch| ch.get("id").cloned()).unwrap_or(Value::Null),
            );
            m.insert("result".to_string(), json!(res));
            Value::Object(m)
        })
        .collect();
    Ok(json!({
        "previewId": preview.get("id"),
        "sourceId": id,
        "items": items,
        "total": rows.len(),
    }))
}

pub async fn source_check(
    store_mutex: &Mutex<Store>,
    fetcher: &dyn Fetcher,
    id: &str,
) -> Result<Value, Problem> {
    let (source, received) = {
        let store = store_mutex.lock().unwrap();
        let s = get_source(&store, id)?;
        let r = store.setting(&format!("received:{id}")).unwrap_or(Value::Null);
        (s, r)
    };
    let kind = str_field(&source, "kind").unwrap_or("");
    if kind == "cpa" {
        return Err(Problem::new(409, "CPA 本版不接入"));
    }
    if kind != "newapi" {
        return Ok(json!({
            "sourceId": id,
            "connected": null,
            "mode": "push",
            "receivedAt": received,
            "reason": "此来源由客户端上报",
        }));
    }
    let res: Result<(Value, Vec<Value>), Problem> = async {
        let status = source_request(store_mutex, fetcher, &source, "/api/status", "GET", None).await?;
        let rows = source_inventory(store_mutex, fetcher, &source).await?;
        Ok((status, rows))
    }
    .await;

    match res {
        Ok((status, rows)) => {
            let checked_at = now_iso();
            let mut ch = Map::new();
            ch.insert("checkedAt".to_string(), json!(checked_at));
            ch.insert("authorizationError".to_string(), Value::Null);
            ch.insert(
                "platformVersion".to_string(),
                status.get("version").cloned().unwrap_or(Value::Null),
            );
            ch.insert(
                "logConsumeEnabled".to_string(),
                status
                    .get("log_consume_enabled")
                    .cloned()
                    .unwrap_or(Value::Null),
            );
            let mut store = store_mutex.lock().unwrap();
            update_source(&mut store, id, &ch)?;
            Ok(json!({
                "sourceId": id,
                "connected": true,
                "version": status.get("version"),
                "channels": rows.len(),
                "capabilities": ["inventory", "calls"],
                "checkedAt": checked_at,
            }))
        }
        Err(err) => {
            let mut ch = Map::new();
            ch.insert(
                "authorizationError".to_string(),
                json!(err.formatted_message()),
            );
            let mut store = store_mutex.lock().unwrap();
            let _ = update_source(&mut store, id, &ch);
            Err(err)
        }
    }
}

pub async fn source_calls(
    store_mutex: &Mutex<Store>,
    fetcher: &dyn Fetcher,
    source: &Value,
) -> Result<Value, Problem> {
    let source_id = str_field(source, "id").unwrap_or("").to_string();
    let end = Utc::now().timestamp();
    let since = if source.get("callsAdapterVersion").and_then(Value::as_i64) == Some(2) {
        source
            .get("cursor")
            .and_then(Value::as_i64)
            .filter(|&c| c > 0)
            .unwrap_or(end - 7 * 86400)
    } else {
        end - 7 * 86400
    };
    let rows = source_pages(
        store_mutex,
        fetcher,
        source,
        "/api/log/",
        &[
            ("start_timestamp", since.to_string()),
            ("end_timestamp", end.to_string()),
        ],
    )
    .await?;

    let mut store = store_mutex.lock().unwrap();
    let channels: Vec<Value> = store
        .list("channel")
        .into_iter()
        .filter(|c| {
            c.get("gateway")
                .and_then(|gw| str_field(gw, "sourceId"))
                == Some(source_id.as_str())
        })
        .collect();
    let excluded_ids: HashSet<String> = string_vec(source.get("excludedChannelIds"))
        .into_iter()
        .collect();

    let mut calls = 0i64;
    let mut added = 0i64;
    let mut unmatched = 0i64;

    static DEPRECATED_RE: OnceLock<Regex> = OnceLock::new();
    static BANNED_RE: OnceLock<Regex> = OnceLock::new();
    let dep_re = DEPRECATED_RE.get_or_init(|| Regex::new(r"旧接口.*停用|接口已停用").unwrap());
    let ban_re = BANNED_RE.get_or_init(|| Regex::new(r"(?i)封禁|未注册|account.*banned").unwrap());

    store.transaction(|store| {
        let offerings = store.list("offering");
        let identities = store.list("identity");
        for x in rows {
            let x_type = x.get("type").and_then(Value::as_i64).unwrap_or(0);
            if x_type != 2 && x_type != 5 {
                continue;
            }
            let up_val = x.get("channel").or_else(|| x.get("channel_id"));
            let up_str = val_id_str(up_val);
            if excluded_ids.contains(&up_str) {
                continue;
            }
            let offering = offerings.iter().find(|o| {
                o.get("gateway").is_some_and(|gw| {
                    str_field(gw, "sourceId") == Some(source_id.as_str())
                        && val_id_str(gw.get("channelId")) == up_str
                })
            });
            let c_opt: Option<Value> = match offering {
                Some(o) => non_empty_str(o, "channelId").and_then(|cid| store.get("channel", cid)),
                None => channels
                    .iter()
                    .find(|c| {
                        c.get("gateway")
                            .is_some_and(|gw| val_id_str(gw.get("channelId")) == up_str)
                    })
                    .cloned(),
            };
            if c_opt
                .as_ref()
                .is_some_and(|c| c.get("internal").and_then(Value::as_bool) == Some(true))
            {
                continue;
            }
            if c_opt.is_none() {
                unmatched += 1;
            }
            let other: Value = match x.get("other") {
                Some(Value::String(s)) => serde_json::from_str(s).unwrap_or_else(|_| json!({})),
                Some(v @ Value::Object(_)) => v.clone(),
                _ => json!({}),
            };
            let stream = match other.get("stream_status") {
                Some(Value::String(s)) => Some(s.clone()),
                Some(Value::Object(m)) => m.get("status").and_then(Value::as_str).map(String::from),
                _ => None,
            };
            let failure = x_type == 5
                || stream.as_deref().is_some_and(|st| {
                    matches!(st, "disconnected" | "failed" | "incomplete" | "error")
                });
            let req_path = str_field(&other, "request_path").unwrap_or("");
            let media_pending = c_opt.as_ref().is_some_and(|c| {
                string_vec(c.get("capabilities"))
                    .iter()
                    .any(|v| v == "image" || v == "video")
                    && !matches!(
                        req_path,
                        "/v1/images/generations"
                            | "/v1/images/edits"
                            | "/v1/chat/completions"
                            | "/v1/responses"
                    )
            });

            let x_id = val_id_str(x.get("id"));
            let existed: Option<i64> = store
                .db
                .prepare_cached("SELECT 1 FROM calls WHERE source=? AND source_id=?")
                .map_err(Problem::internal)?
                .query_row(params![source_id, x_id], |r| r.get(0))
                .optional()
                .map_err(Problem::internal)?;
            if existed.is_none() {
                added += 1;
            }

            let content = str_field(&x, "content").unwrap_or("");
            let status_code = other
                .get("status_code")
                .and_then(Value::as_u64)
                .unwrap_or(0) as u16;
            let err_ty = if failure {
                Some(error_type(content, status_code).to_string())
            } else {
                None
            };
            let summary = if failure && (status_code == 410 || dep_re.is_match(content)) {
                Some("接口已停用".to_string())
            } else if failure && ban_re.is_match(content) {
                Some("账号封禁".to_string())
            } else {
                None
            };

            let token_id_str = val_id_str(x.get("token_id"));
            let origin = identities
                .iter()
                .find(|ident| {
                    str_field(ident, "sourceId") == Some(source_id.as_str())
                        && val_id_str(ident.get("tokenId")) == token_id_str
                })
                .and_then(|ident| non_empty_str(ident, "origin"))
                .unwrap_or("live")
                .to_string();

            let created_sec = x.get("created_at").and_then(Value::as_i64).unwrap_or(0);
            let occ_iso = ms_to_iso(created_sec * 1000);
            let model_name = offering
                .and_then(|o| non_empty_str(o, "modelId"))
                .or_else(|| non_empty_str(&x, "model_name"))
                .unwrap_or("");
            let res_str = if media_pending {
                "pending"
            } else if failure {
                "failure"
            } else {
                "success"
            };
            let use_time = x.get("use_time").and_then(Value::as_f64).unwrap_or(0.0);

            record_call(
                store,
                &source_id,
                &x_id,
                c_opt.as_ref().and_then(|c| non_empty_str(c, "id")),
                model_name,
                &occ_iso,
                res_str,
                &CallFields {
                    error_type: err_ty,
                    summary,
                    upstream_channel: if up_str.is_empty() { None } else { Some(up_str) },
                    latency_ms: if use_time > 0.0 {
                        Some(use_time * 1000.0)
                    } else {
                        None
                    },
                    ttft_ms: other.get("frt").and_then(Value::as_f64),
                    request_id: non_empty_str(&x, "request_id").map(String::from),
                    token_id: if token_id_str.is_empty() {
                        None
                    } else {
                        Some(token_id_str)
                    },
                    origin: Some(origin),
                    stream_status: stream,
                    is_stream: x
                        .get("is_stream")
                        .and_then(|v| v.as_bool().map(i64::from).or_else(|| v.as_i64())),
                    input_tokens: x.get("prompt_tokens").and_then(Value::as_i64),
                    output_tokens: x.get("completion_tokens").and_then(Value::as_i64),
                    group: non_empty_str(&x, "group").map(String::from),
                    ..Default::default()
                },
            )?;
            calls += 1;
        }

        let mut ch = Map::new();
        ch.insert("cursor".to_string(), json!(end - 60));
        ch.insert("callsAdapterVersion".to_string(), json!(2));
        ch.insert("lastCallsAt".to_string(), json!(now_iso()));
        ch.insert("callsError".to_string(), Value::Null);
        ch.insert(
            "coverage".to_string(),
            json!("仅包含 New API 已记录调用；失败日志及流式终态可能不完整。历史导入单列，不与其他来源直接累计。"),
        );
        ch.insert("unmatched".to_string(), json!(unmatched));
        update_source(store, &source_id, &ch)?;
        Ok(())
    })?;

    let ch_ids: Vec<String> = channels
        .iter()
        .filter_map(|c| non_empty_str(c, "id").map(String::from))
        .collect();
    reconcile_call_health(&mut store, &ch_ids)?;
    upstream::distribution_reconcile(&mut store, None)?;

    Ok(json!({
        "calls": calls,
        "added": added,
        "unmatched": unmatched,
    }))
}

pub async fn source_sync<F>(
    store_mutex: &Mutex<Store>,
    fetcher: &dyn Fetcher,
    id: &str,
    scope: &str,
    mut progress: F,
    preview_id: Option<&str>,
) -> Result<Value, Problem>
where
    F: FnMut(Map<String, Value>),
{
    let (source, received) = {
        let store = store_mutex.lock().unwrap();
        let s = get_source(&store, id)?;
        let r = store.setting(&format!("received:{id}")).unwrap_or(Value::Null);
        (s, r)
    };
    let kind = str_field(&source, "kind").unwrap_or("");
    if kind == "cpa" {
        return Err(Problem::new(409, "CPA 本版不接入"));
    }
    if source.get("enabled").and_then(Value::as_bool) == Some(false) {
        return Err(Problem::new(409, "来源已暂停"));
    }
    if kind != "newapi" {
        return Ok(json!({
            "mode": "push",
            "receivedAt": received,
            "reason": "此来源由客户端上报",
        }));
    }

    let mut channels_res: Vec<Value> = Vec::new();
    let mut calls_cnt = 0i64;
    let mut added_cnt: Option<i64> = None;
    let mut unmatched_cnt = 0i64;
    let mut errors: Vec<Value> = Vec::new();

    if scope != "calls" {
        let inv_res: Result<Vec<Value>, Problem> = async {
            if let Some(pid) = preview_id {
                let store = store_mutex.lock().unwrap();
                let preview = store.require("sourcePreview", pid)?;
                if str_field(&preview, "sourceId") != Some(id)
                    || preview.get("sourceVersion") != source.get("version")
                {
                    return Err(Problem::with_code(
                        409,
                        "接入设置已变化，请重新预览",
                        None,
                        "scope_changed",
                    ));
                }
                Ok(preview
                    .get("rows")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default())
            } else {
                source_inventory(store_mutex, fetcher, &source).await
            }
        }
        .await;

        match inv_res {
            Ok(rows) => {
                let tx_res = {
                    let mut store = store_mutex.lock().unwrap();
                    store.transaction(|store| {
                        let mut ch_out = Vec::with_capacity(rows.len());
                        for row in &rows {
                            ch_out.push(import_channel(store, &source, row.clone())?);
                        }
                        let ids: HashSet<String> = rows
                            .iter()
                            .filter_map(|r| non_empty_str(r, "externalId").map(String::from))
                            .collect();
                        for c in store.list("channel") {
                            let gw_match = c.get("gateway").is_some_and(|gw| {
                                str_field(gw, "sourceId") == Some(id)
                                    && !ids.contains(&val_id_str(gw.get("channelId")))
                            });
                            if gw_match {
                                let was_absent = c
                                    .get("sourceObservation")
                                    .and_then(|so| so.get("present"))
                                    .and_then(Value::as_bool)
                                    == Some(false);
                                let mut obs = c
                                    .get("sourceObservation")
                                    .and_then(Value::as_object)
                                    .cloned()
                                    .unwrap_or_default();
                                obs.insert("present".to_string(), json!(false));
                                obs.insert("observedAt".to_string(), json!(now_iso()));
                                let mut cm = c.as_object().cloned().unwrap_or_default();
                                cm.insert("sourceObservation".to_string(), Value::Object(obs));
                                store.put("channel", Value::Object(cm))?;
                                if !was_absent {
                                    ch_out.push(json!({
                                        "id": c.get("id"),
                                        "name": c.get("name"),
                                        "result": "absent",
                                        "reason": "来源已不再提供，保留历史和人工状态",
                                    }));
                                }
                            }
                        }
                        let excl: Vec<String> = rows
                            .iter()
                            .filter(|r| {
                                r.get("internal").and_then(Value::as_bool) == Some(true)
                                    || non_empty_str(r, "baseUrl").is_none()
                            })
                            .filter_map(|r| non_empty_str(r, "externalId").map(String::from))
                            .collect();
                        let mut ch = Map::new();
                        ch.insert("lastInventoryAt".to_string(), json!(now_iso()));
                        ch.insert("inventoryError".to_string(), Value::Null);
                        ch.insert("excludedChannelIds".to_string(), json!(excl));
                        update_source(store, id, &ch)?;
                        Ok(ch_out)
                    })
                };
                match tx_res {
                    Ok(ch_out) => {
                        channels_res = ch_out;
                        let mut prog = Map::new();
                        prog.insert("stage".to_string(), json!("渠道资料已同步"));
                        prog.insert(
                            "result".to_string(),
                            json!({
                                "channels": channels_res,
                                "calls": calls_cnt,
                                "unmatched": unmatched_cnt,
                                "errors": errors,
                            }),
                        );
                        progress(prog);
                    }
                    Err(e) => {
                        if e.code == "scope_changed" {
                            return Err(e);
                        }
                        let msg = e.formatted_message();
                        errors.push(json!({ "scope": "inventory", "message": msg }));
                        let mut ch = Map::new();
                        ch.insert("inventoryError".to_string(), json!(msg));
                        ch.insert("inventoryAttemptAt".to_string(), json!(now_iso()));
                        let mut store = store_mutex.lock().unwrap();
                        let _ = update_source(&mut store, id, &ch);
                    }
                }
            }
            Err(e) => {
                if e.code == "scope_changed" {
                    return Err(e);
                }
                let msg = e.formatted_message();
                errors.push(json!({ "scope": "inventory", "message": msg }));
                let mut ch = Map::new();
                ch.insert("inventoryError".to_string(), json!(msg));
                ch.insert("inventoryAttemptAt".to_string(), json!(now_iso()));
                let mut store = store_mutex.lock().unwrap();
                let _ = update_source(&mut store, id, &ch);
            }
        }
    }

    if scope != "inventory" {
        let cur_src = {
            let store = store_mutex.lock().unwrap();
            get_source(&store, id)?
        };
        match source_calls(store_mutex, fetcher, &cur_src).await {
            Ok(c_res) => {
                calls_cnt = c_res.get("calls").and_then(Value::as_i64).unwrap_or(0);
                added_cnt = c_res.get("added").and_then(Value::as_i64);
                unmatched_cnt = c_res.get("unmatched").and_then(Value::as_i64).unwrap_or(0);
            }
            Err(e) => {
                let msg = e.formatted_message();
                errors.push(json!({ "scope": "calls", "message": msg }));
                let mut ch = Map::new();
                ch.insert("callsError".to_string(), json!(msg));
                ch.insert("callsAttemptAt".to_string(), json!(now_iso()));
                let mut store = store_mutex.lock().unwrap();
                let _ = update_source(&mut store, id, &ch);
            }
        }
    }

    let mut results_map = Map::new();
    results_map.insert("channels".to_string(), Value::Array(channels_res));
    results_map.insert("calls".to_string(), json!(calls_cnt));
    if let Some(add) = added_cnt {
        results_map.insert("added".to_string(), json!(add));
    }
    results_map.insert("unmatched".to_string(), json!(unmatched_cnt));
    results_map.insert("errors".to_string(), Value::Array(errors.clone()));
    let results = Value::Object(results_map);

    let err_msgs: Vec<String> = errors
        .iter()
        .filter_map(|e| non_empty_str(e, "message").map(String::from))
        .collect();
    {
        let mut ch = Map::new();
        ch.insert("lastAttempt".to_string(), json!(now_iso()));
        if errors.is_empty() {
            ch.insert("last".to_string(), json!(now_iso()));
            ch.insert("error".to_string(), Value::Null);
        } else {
            ch.insert("error".to_string(), json!(err_msgs.join("；")));
        }
        ch.insert("lastChanges".to_string(), results.clone());
        let mut store = store_mutex.lock().unwrap();
        update_source(&mut store, id, &ch)?;
    }

    if !errors.is_empty() {
        return Err(Problem::with_code(
            502,
            err_msgs.join("；"),
            Some(json!({ "partialResult": results })),
            "source_sync_partial",
        ));
    }
    Ok(results)
}

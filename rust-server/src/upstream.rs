use crate::auth::AuthContext;
use crate::canonical::{digest, locale_cmp, ms_to_iso, now_iso, parse_iso_ms, same};
use crate::channel_rules::{
    archive_label, archive_of, channel_headers, channel_type, gateway_block, header_override,
    is_internal, is_removed, is_truthy, non_empty_str, passthrough_setting, str_field, string_vec,
    tag_label, tags_of, usage_label, usage_of,
};
use crate::domain::{canonical_api, url_origin};
use crate::errors::{public_value, redact_error_text, without_secrets, Problem};
use crate::fetcher::{Fetcher, HttpRequest};
use crate::gateway_eval::{gw_grade, gw_target, gw_writable, maint_pilot_applied};
use crate::policy_health::{auto_managed, entitlement, policies, routable_models, verified};
use crate::resources::{bookmark_plan, site_detail, update_resource, Snapshot};
use crate::sources::{
    find_by_tag, get_source, source_configure_channel, source_pages, source_request, val_id_str,
};
use crate::store::Store;
use chrono::Utc;
use regex_lite::Regex;
use rusqlite::params;
use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering as AtomicOrdering};
use std::sync::{Mutex, OnceLock};
use uuid::Uuid;

pub const TARGET_IDS: &[(&str, &str)] = &[
    ("newapi", "New API"),
    ("all-api-hub", "All API Hub"),
    ("sillytavern", "酒馆插件"),
    ("notion", "Notion"),
    ("chrome-bookmarks", "Chrome 书签"),
];

pub fn target_name(id: &str) -> Option<&'static str> {
    TARGET_IDS
        .iter()
        .find(|&&(k, _)| k == id)
        .map(|&(_, name)| name)
}

// --- NotionMirror (notion-mirror.mjs) ---

fn notion_rich_text(value: &str) -> Value {
    if value.is_empty() {
        json!({ "rich_text": [] })
    } else {
        let truncated: String = value.chars().take(1900).collect();
        json!({
            "rich_text": [{ "text": { "content": truncated } }]
        })
    }
}

const NOTION_SCHEMA: &[(&str, &str)] = &[
    ("中心标识", "rich_text"),
    ("网站", "url"),
    ("签到入口", "url"),
    ("用途", "rich_text"),
    ("限制", "rich_text"),
    ("归档原因", "rich_text"),
    ("已生效模型", "rich_text"),
    ("余额与签到", "rich_text"),
];

async fn notion_request(
    store_mutex: &Mutex<Store>,
    fetcher: &dyn Fetcher,
    config: &Value,
    path: &str,
    method: &str,
    body: Option<&Value>,
) -> Result<Value, Problem> {
    let cid = non_empty_str(config, "credentialId")
        .ok_or_else(|| Problem::new(409, "请先保存 Notion 集成凭据"))?;
    let key = {
        let store = store_mutex.lock().unwrap();
        store
            .reveal(cid)?
            .ok_or_else(|| Problem::new(409, "请先保存 Notion 集成凭据"))?
    };
    let body_str = match body {
        Some(b) => Some(serde_json::to_string(b).map_err(Problem::internal)?),
        None => None,
    };
    let resp = fetcher
        .fetch(HttpRequest {
            url: format!("https://api.notion.com/v1{path}"),
            method: method.to_string(),
            headers: vec![
                ("Authorization".to_string(), format!("Bearer {key}")),
                ("Notion-Version".to_string(), "2025-09-03".to_string()),
                ("Content-Type".to_string(), "application/json".to_string()),
            ],
            body: body_str,
            follow_redirects: false,
            timeout_ms: 20_000,
        })
        .await
        .map_err(|e| Problem::new(502, redact_error_text(&e.message)))?;
    if !resp.is_ok() {
        return Err(Problem::new(502, format!("Notion HTTP {}", resp.status)));
    }
    serde_json::from_str(&resp.body).map_err(|_| Problem::new(502, "Notion 返回非 JSON 内容"))
}

async fn notion_inspect(
    store_mutex: &Mutex<Store>,
    fetcher: &dyn Fetcher,
    config: &Value,
) -> Result<(String, String), Problem> {
    let mut ds_id = non_empty_str(config, "dataSourceId").map(String::from);
    if ds_id.is_none() {
        let db_id = non_empty_str(config, "databaseId")
            .ok_or_else(|| Problem::new(409, "请选择原有 API 清单的数据库或数据源标识"))?;
        let db = notion_request(
            store_mutex,
            fetcher,
            config,
            &format!("/databases/{db_id}"),
            "GET",
            None,
        )
        .await?;
        let arr = db
            .get("data_sources")
            .and_then(Value::as_array)
            .filter(|a| a.len() == 1)
            .ok_or_else(|| {
                Problem::new(409, "数据库包含多个数据源，请指定需要同步的数据源标识")
            })?;
        ds_id = non_empty_str(&arr[0], "id").map(String::from);
    }
    let data_source_id =
        ds_id.ok_or_else(|| Problem::new(409, "请选择原有 API 清单的数据库或数据源标识"))?;
    let ds = notion_request(
        store_mutex,
        fetcher,
        config,
        &format!("/data_sources/{data_source_id}"),
        "GET",
        None,
    )
    .await?;
    let props = ds
        .get("properties")
        .and_then(Value::as_object)
        .ok_or_else(|| Problem::new(409, "Notion 清单缺少标题字段"))?;
    let title_prop = props
        .iter()
        .find(|(_, v)| str_field(v, "type") == Some("title"))
        .map(|(k, _)| k.clone())
        .ok_or_else(|| Problem::new(409, "Notion 清单缺少标题字段"))?;
    for &(name, expected_ty) in NOTION_SCHEMA {
        if let Some(existing) = props.get(name) {
            if str_field(existing, "type") != Some(expected_ty) {
                return Err(Problem::new(409, format!("Notion 字段类型不匹配：{name}")));
            }
        }
    }
    Ok((data_source_id, title_prop))
}

pub fn notion_project(site: &Value) -> Value {
    let cs = site
        .get("channels")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let mut usages: Vec<&str> = Vec::new();
    let mut tags: Vec<&str> = Vec::new();
    let mut archives: Vec<&str> = Vec::new();
    let mut models: Vec<String> = Vec::new();

    for c in cs {
        let u_lbl = usage_label(str_field(c, "usage").unwrap_or("general"));
        if !usages.contains(&u_lbl) {
            usages.push(u_lbl);
        }
        for t in string_vec(c.get("tags")) {
            if let Some(tl) = tag_label(&t) {
                if !tags.contains(&tl) {
                    tags.push(tl);
                }
            }
        }
        for r in string_vec(c.get("archiveReasons")) {
            if let Some(al) = archive_label(&r) {
                if !archives.contains(&al) {
                    archives.push(al);
                }
            }
        }
        let en = c.get("enabled").and_then(Value::as_bool) == Some(true);
        let no_arch = c
            .get("archiveReasons")
            .and_then(Value::as_array)
            .is_none_or(Vec::is_empty);
        let no_pend = c
            .get("recovery")
            .and_then(|r| r.get("pending"))
            .and_then(Value::as_bool)
            != Some(true);
        let mgmt_st = c
            .get("management")
            .and_then(|m| str_field(m, "state"))
            .unwrap_or("");
        let rt_ok = c.get("runtimeEnabled").and_then(Value::as_bool) != Some(false);
        if en
            && no_arch
            && no_pend
            && !matches!(mgmt_st, "paused" | "closed" | "maintenance")
            && rt_ok
        {
            for m in string_vec(c.get("models")) {
                if !models.contains(&m) {
                    models.push(m);
                }
            }
        }
    }

    let accts = site
        .get("accounts")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let summary = accts
        .iter()
        .map(|a| {
            let name = str_field(a, "name").unwrap_or("");
            let bal_part = match a.get("balance") {
                None | Some(Value::Null) => "余额未知".to_string(),
                Some(b) => {
                    let b_str = match b {
                        Value::String(s) => s.clone(),
                        other => other.to_string(),
                    };
                    format!("{b_str} {}", str_field(a, "unit").unwrap_or(""))
                }
            };
            let chk_part = a
                .get("checkins")
                .and_then(Value::as_array)
                .and_then(|arr| arr.first())
                .and_then(|c| non_empty_str(c, "result"))
                .unwrap_or("尚无签到记录");
            format!("{name}：{bal_part}；{chk_part}")
        })
        .collect::<Vec<_>>()
        .join("\n");

    json!({
        "siteId": site.get("id"),
        "title": site.get("name"),
        "url": site.get("websiteUrl"),
        "aliases": site.get("aliases").filter(|v| v.is_array()).cloned().unwrap_or_else(|| json!([])),
        "checkinUrl": site.get("checkinUrl").filter(|v| !v.is_null()).cloned().unwrap_or(Value::Null),
        "usages": usages.join("、"),
        "tags": tags.join("、"),
        "archives": archives.join("、"),
        "models": models.join("、"),
        "summary": summary,
    })
}

async fn notion_pages(
    store_mutex: &Mutex<Store>,
    fetcher: &dyn Fetcher,
    config: &Value,
    data_source_id: &str,
) -> Result<Vec<Value>, Problem> {
    let mut pages = Vec::new();
    let mut cursor: Option<String> = None;
    loop {
        let mut body = Map::new();
        body.insert("page_size".to_string(), json!(100));
        if let Some(ref c) = cursor {
            body.insert("start_cursor".to_string(), json!(c));
        }
        let page = notion_request(
            store_mutex,
            fetcher,
            config,
            &format!("/data_sources/{data_source_id}/query"),
            "POST",
            Some(&Value::Object(body)),
        )
        .await?;
        if let Some(arr) = page.get("results").and_then(Value::as_array) {
            pages.extend(arr.iter().cloned());
        }
        if page.get("has_more").and_then(Value::as_bool) == Some(true) {
            cursor = non_empty_str(&page, "next_cursor").map(String::from);
            if cursor.is_none() {
                break;
            }
        } else {
            break;
        }
    }
    Ok(pages)
}

fn notion_match_page(pages: &[Value], p: &Value) -> Result<Option<Value>, Problem> {
    static CHECKIN_RE: OnceLock<Regex> = OnceLock::new();
    let chk_re = CHECKIN_RE.get_or_init(|| Regex::new(r"(?i)签到|check.?in").unwrap());
    let mut candidate_origins: Vec<String> = Vec::new();
    if let Some(u) = non_empty_str(p, "url").and_then(url_origin) {
        candidate_origins.push(u);
    }
    for alias in string_vec(p.get("aliases")) {
        if let Some(u) = url_origin(&alias) {
            candidate_origins.push(u);
        }
    }

    let matches: Vec<&Value> = pages
        .iter()
        .filter(|page| {
            let Some(props) = page.get("properties").and_then(Value::as_object) else {
                return false;
            };
            props.iter().any(|(name, prop)| {
                str_field(prop, "type") == Some("url")
                    && !chk_re.is_match(name)
                    && non_empty_str(prop, "url")
                        .and_then(url_origin)
                        .is_some_and(|orig| candidate_origins.contains(&orig))
            })
        })
        .collect();

    if matches.len() > 1 {
        let title = str_field(p, "title").unwrap_or("");
        return Err(Problem::new(
            409,
            format!("Notion 中 {title} 对应多个网址条目，请先确认保留哪条"),
        ));
    }
    Ok(matches.first().copied().cloned())
}

async fn notion_apply(
    store_mutex: &Mutex<Store>,
    fetcher: &dyn Fetcher,
    config: &Value,
    j: &Value,
) -> Result<Value, Problem> {
    let (data_source_id, title_property) = notion_inspect(store_mutex, fetcher, config).await?;
    let ds = notion_request(
        store_mutex,
        fetcher,
        config,
        &format!("/data_sources/{data_source_id}"),
        "GET",
        None,
    )
    .await?;
    let existing_props = ds.get("properties").and_then(Value::as_object);
    let mut missing = Map::new();
    for &(name, ty) in NOTION_SCHEMA {
        if existing_props.is_none_or(|m| !m.contains_key(name)) {
            let mut def = Map::new();
            def.insert(ty.to_string(), json!({}));
            missing.insert(name.to_string(), Value::Object(def));
        }
    }
    if !missing.is_empty() {
        notion_request(
            store_mutex,
            fetcher,
            config,
            &format!("/data_sources/{data_source_id}"),
            "PATCH",
            Some(&json!({ "properties": missing })),
        )
        .await?;
    }

    let subject = str_field(j, "subject").unwrap_or("");
    let p = j.get("payload").cloned().unwrap_or_else(|| json!({}));
    let mut remote_id = {
        let store = store_mutex.lock().unwrap();
        store
            .get("targetLink", &format!("notion:{subject}"))
            .and_then(|l| non_empty_str(&l, "remoteId").map(String::from))
    };
    if remote_id.is_none() {
        let result = notion_request(
            store_mutex,
            fetcher,
            config,
            &format!("/data_sources/{data_source_id}/query"),
            "POST",
            Some(&json!({
                "filter": { "property": "中心标识", "rich_text": { "equals": subject } }
            })),
        )
        .await?;
        let arr = result
            .get("results")
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        if arr.len() > 1 {
            return Err(Problem::new(409, "Notion 中同一中心标识存在多行，请先确认"));
        }
        remote_id = arr.first().and_then(|r| non_empty_str(r, "id")).map(String::from);
    }

    let title_str: String = str_field(&p, "title").unwrap_or("").chars().take(1900).collect();
    let mut props = Map::new();
    props.insert(
        title_property,
        json!({ "title": [{ "text": { "content": title_str } }] }),
    );
    props.insert("中心标识".to_string(), notion_rich_text(subject));
    props.insert(
        "网站".to_string(),
        json!({ "url": p.get("url").cloned().unwrap_or(Value::Null) }),
    );
    props.insert(
        "签到入口".to_string(),
        json!({ "url": p.get("checkinUrl").cloned().unwrap_or(Value::Null) }),
    );
    props.insert(
        "用途".to_string(),
        notion_rich_text(str_field(&p, "usages").unwrap_or("")),
    );
    props.insert(
        "限制".to_string(),
        notion_rich_text(str_field(&p, "tags").unwrap_or("")),
    );
    props.insert(
        "归档原因".to_string(),
        notion_rich_text(str_field(&p, "archives").unwrap_or("")),
    );
    props.insert(
        "已生效模型".to_string(),
        notion_rich_text(str_field(&p, "models").unwrap_or("")),
    );
    props.insert(
        "余额与签到".to_string(),
        notion_rich_text(str_field(&p, "summary").unwrap_or("")),
    );

    let page = match remote_id {
        Some(rid) => {
            notion_request(
                store_mutex,
                fetcher,
                config,
                &format!("/pages/{rid}"),
                "PATCH",
                Some(&json!({ "properties": props })),
            )
            .await?
        }
        None => {
            notion_request(
                store_mutex,
                fetcher,
                config,
                "/pages",
                "POST",
                Some(&json!({
                    "parent": { "type": "data_source_id", "data_source_id": data_source_id },
                    "properties": props,
                })),
            )
            .await?
        }
    };
    let page_id = str_field(&page, "id").unwrap_or("");
    let read = notion_request(
        store_mutex,
        fetcher,
        config,
        &format!("/pages/{page_id}"),
        "GET",
        None,
    )
    .await?;
    let readback_id: String = read
        .get("properties")
        .and_then(|pr| pr.get("中心标识"))
        .and_then(| prop| prop.get("rich_text"))
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .map(|r| {
                    non_empty_str(r, "plain_text")
                        .or_else(|| r.get("text").and_then(|t| str_field(t, "content")))
                        .unwrap_or("")
                })
                .collect::<Vec<_>>()
                .join("")
        })
        .unwrap_or_default();
    if readback_id != subject {
        return Err(Problem::new(502, "Notion 回读未确认"));
    }
    Ok(json!({
        "remoteId": page_id,
        "snapshot": p,
    }))
}

// --- Distribution (distribution.mjs) ---

const HUB_OPTIONAL: &[&str] = &["automaticExecutionEnabled", "disabled"];

fn hub_owns_field(payload: Option<&Value>, field: &str) -> bool {
    !HUB_OPTIONAL.contains(&field)
        || payload
            .and_then(|p| p.get(field))
            .is_some_and(|v| !v.is_null())
}

fn hub_reported<'a>(snapshot: &'a Value, payload: Option<&'a Value>, field: &str) -> Option<&'a Value> {
    let has_in_snap = if HUB_OPTIONAL.contains(&field) {
        snapshot.get(field).is_some_and(|v| !v.is_null())
    } else {
        snapshot
            .as_object()
            .is_some_and(|m| m.contains_key(field))
    };
    if has_in_snap {
        snapshot.get(field)
    } else {
        payload.and_then(|p| p.get(field))
    }
}

fn hub_configuration(observation: &Value, previous: Option<&Value>) -> Value {
    let mut m = previous
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    m.insert(
        "name".to_string(),
        observation.get("siteName").cloned().unwrap_or(Value::Null),
    );
    m.insert(
        "disabled".to_string(),
        json!(observation.get("enabled").and_then(Value::as_bool) == Some(false)),
    );
    if let Some(chk) = observation.get("checkin").and_then(Value::as_object) {
        if let Some(en) = chk.get("enabled") {
            m.insert("automaticExecutionEnabled".to_string(), en.clone());
        } else {
            m.shift_remove("automaticExecutionEnabled");
        }
        if let Some(cu) = chk.get("customUrl") {
            m.insert("checkinUrl".to_string(), cu.clone());
        }
    } else {
        m.shift_remove("automaticExecutionEnabled");
    }
    Value::Object(m)
}

const IMAGE_ALIAS_RULES_VERSION: i64 = 1;

fn image_family_regex(alias: &str) -> &'static Regex {
    static GPT_RE: OnceLock<Regex> = OnceLock::new();
    static GEMINI_RE: OnceLock<Regex> = OnceLock::new();
    static GROK_RE: OnceLock<Regex> = OnceLock::new();
    match alias {
        "gpt" => GPT_RE.get_or_init(|| Regex::new(r"(?i)^gpt-image(?:[-.]|$)").unwrap()),
        "gemini" => {
            GEMINI_RE.get_or_init(|| Regex::new(r"(?i)^gemini-.*(?:^|[-.])image(?:[-.]|$)").unwrap())
        }
        _ => GROK_RE.get_or_init(|| Regex::new(r"(?i)^grok-imagine-image(?:[-.]|$)").unwrap()),
    }
}

fn extract_numbers(name: &str) -> Vec<u64> {
    static NUM_RE: OnceLock<Regex> = OnceLock::new();
    let re = NUM_RE.get_or_init(|| Regex::new(r"\d+").unwrap());
    re.find_iter(name)
        .filter_map(|m| m.as_str().parse::<u64>().ok())
        .collect()
}

pub fn image_aliases(models: &[String]) -> Map<String, Value> {
    let mut out = Map::new();
    for alias in ["gpt", "gemini", "grok"] {
        if models.iter().any(|m| m == alias) {
            continue;
        }
        let re = image_family_regex(alias);
        let mut candidates: Vec<&String> = models.iter().filter(|m| re.is_match(m)).collect();
        if candidates.is_empty() {
            continue;
        }
        candidates.sort_by(|a, b| {
            let av = extract_numbers(a);
            let bv = extract_numbers(b);
            let max_len = av.len().max(bv.len());
            for i in 0..max_len {
                let ai = av.get(i).copied().unwrap_or(0);
                let bi = bv.get(i).copied().unwrap_or(0);
                if bi != ai {
                    return bi.cmp(&ai);
                }
            }
            a.len().cmp(&b.len()).then_with(|| locale_cmp(a, b))
        });
        out.insert(alias.to_string(), Value::String(candidates[0].clone()));
    }
    out
}

pub fn owned_remote(r: &Value) -> Value {
    let mut models: Vec<&str> = str_field(r, "models")
        .unwrap_or("")
        .split(',')
        .filter(|s| !s.is_empty())
        .collect();
    models.sort_unstable();
    let prio = r
        .get("priority")
        .and_then(Value::as_i64)
        .filter(|&n| n != 0)
        .unwrap_or(0);
    let weight = match r.get("weight") {
        None | Some(Value::Null) => 100,
        Some(v) => v.as_i64().unwrap_or(100),
    };
    json!({
        "name": r.get("name").cloned().unwrap_or(Value::Null),
        "base_url": str_field(r, "base_url").unwrap_or(""),
        "models": models.join(","),
        "status": r.get("status").cloned().unwrap_or(Value::Null),
        "type": r.get("type").cloned().unwrap_or(Value::Null),
        "header_override": str_field(r, "header_override").unwrap_or(""),
        "setting": str_field(r, "setting").unwrap_or(""),
        "model_mapping": str_field(r, "model_mapping").unwrap_or(""),
        "priority": prio,
        "weight": weight,
    })
}

fn is_active_channel(c: &Value) -> bool {
    c.get("enabled").and_then(Value::as_bool) == Some(true)
        && archive_of(c, None).is_empty()
        && !is_removed(c)
        && !matches!(
            c.get("management").and_then(|m| str_field(m, "state")),
            Some("paused" | "maintenance" | "closed")
        )
        && c.get("management")
            .and_then(|m| m.get("prohibited"))
            .and_then(Value::as_bool)
            != Some(true)
}

fn is_bootstrap_channel(c: &Value) -> bool {
    c.get("onboarding")
        .and_then(|o| str_field(o, "target"))
        == Some("newapi")
        && string_vec(c.get("models")).is_empty()
        && gateway_block(c).is_none()
        && archive_of(c, None).is_empty()
        && !is_removed(c)
        && !matches!(
            c.get("management").and_then(|m| str_field(m, "state")),
            Some("paused" | "closed" | "maintenance")
        )
        && c.get("management")
            .and_then(|m| m.get("prohibited"))
            .and_then(Value::as_bool)
            != Some(true)
}

pub fn distribution_config(store: &Store, id: &str) -> Result<Value, Problem> {
    let Some(name) = target_name(id) else {
        return Err(Problem::new(404, "同步目标不存在"));
    };
    let mut m = Map::new();
    m.insert("id".to_string(), json!(id));
    m.insert("name".to_string(), json!(name));
    m.insert("enabled".to_string(), json!(false));
    m.insert("version".to_string(), json!(1));
    if let Some(Value::Object(saved)) = store.setting(&format!("target:{id}")) {
        for (k, v) in saved {
            m.insert(k, v);
        }
    }
    Ok(Value::Object(m))
}

pub fn distribution_hub_eligibility(store: &Store, a: &Value) -> Value {
    let source = distribution_config(store, "all-api-hub")
        .ok()
        .and_then(|c| non_empty_str(&c, "sourceId").map(String::from))
        .unwrap_or_else(|| "all-api-hub".to_string());
    if is_truthy(a.get("mergedInto")) {
        return json!({ "state": "not_applicable", "reason": "账号已合并" });
    }
    if a.get("sourceObservation").is_some_and(|so| {
        str_field(so, "source") == Some(source.as_str())
            && so.get("present").and_then(Value::as_bool) != Some(false)
    }) {
        return json!({
            "state": "linked",
            "reason": "已关联插件账号，继续同步余额与签到观察",
        });
    }
    if str_field(a, "hubIntegration") == Some("none")
        || a.get("checkinEnabled").and_then(Value::as_bool) == Some(false)
    {
        return json!({
            "state": "not_applicable",
            "reason": "无需签到且未关联插件账号",
        });
    }
    json!({
        "state": "needs_link",
        "reason": "需要在插件完成登录关联",
    })
}

fn target_source(store: &Store, t: &Value) -> Result<Value, Problem> {
    match non_empty_str(t, "sourceId") {
        Some(sid) => get_source(store, sid),
        None => gw_target(store),
    }
}

fn channel_routing(
    store: &Store,
    c: &Value,
    preloaded_offerings: Option<&[Value]>,
) -> Result<Value, Problem> {
    let acct = non_empty_str(c, "accountId").and_then(|aid| store.get("account", aid));
    let rights = entitlement(acct.as_ref(), Utc::now());
    let p = policies(store);
    let avail = rights
        .get("available")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let daily = rights
        .get("daily")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let reasons = rights
        .get("reasons")
        .cloned()
        .unwrap_or_else(|| json!([]));

    let mut priority_val = Value::Null;
    let mut weight_val = Value::Null;

    let auto_apply = p.get("autoApply").and_then(Value::as_bool) == Some(true);
    let p_samples = p.get("samples").and_then(Value::as_i64).unwrap_or(5);
    let r_models = routable_models(store, c);
    if auto_apply && auto_managed(store, c) && !r_models.is_empty() {
        let cid = str_field(c, "id").unwrap_or("");
        let owned_offs;
        let all_offerings: &[Value] = match preloaded_offerings {
            Some(s) => s,
            None => {
                owned_offs = store.list("offering");
                &owned_offs
            }
        };
        let mut matched_offs = Vec::with_capacity(r_models.len());
        let mut all_found = true;
        for model in &r_models {
            if let Some(o) = all_offerings.iter().find(|o| {
                str_field(o, "channelId") == Some(cid)
                    && str_field(o, "modelId") == Some(model.as_str())
            }) {
                matched_offs.push(o.clone());
            } else {
                all_found = false;
                break;
            }
        }
        if all_found {
            let mut grades = Vec::with_capacity(matched_offs.len());
            for o in &matched_offs {
                let g = match o.get("grade").filter(|v| v.is_object()) {
                    Some(existing_g) => existing_g.clone(),
                    None => gw_grade(store, o)?,
                };
                let tier = str_field(&g, "tier").unwrap_or("observing");
                let prio = if tier == "backup" {
                    0
                } else if daily {
                    if tier == "preferred" { 400 } else { 300 }
                } else if tier == "preferred" {
                    200
                } else {
                    100
                };
                let samples = g.get("samples").and_then(Value::as_i64).unwrap_or(0);
                let weight = g.get("weight").and_then(Value::as_i64).unwrap_or(100);
                grades.push((samples, prio, weight));
            }
            if grades.iter().all(|&(s, _, _)| s >= p_samples) {
                if let Some(min_p) = grades.iter().map(|&(_, pr, _)| pr).min() {
                    priority_val = json!(min_p);
                }
                let w = if usage_of(c) == "general" {
                    let sum: i64 = grades.iter().map(|&(_, _, wt)| wt).sum();
                    ((sum as f64) / (grades.len() as f64)).round() as i64
                } else {
                    100
                };
                weight_val = json!(w);
            }
        }
    }

    Ok(json!({
        "available": avail,
        "reasons": reasons,
        "priority": priority_val,
        "weight": weight_val,
    }))
}

pub fn distribution_entries(store: &Store, id: &str) -> Result<Vec<(String, Value)>, Problem> {
    if id == "chrome-bookmarks" {
        let mut plan = bookmark_plan(store)?;
        if let Some(m) = plan.as_object_mut() {
            m.shift_remove("generatedAt");
        }
        return Ok(vec![("bookmarks".to_string(), plan)]);
    }

    let sites: Vec<Value> = store
        .list("site")
        .into_iter()
        .filter(|s| {
            s.get("removed").and_then(Value::as_bool) != Some(true)
                && !is_truthy(s.get("mergedInto"))
        })
        .collect();

    if id == "notion" {
        let snap = Snapshot::load(store);
        let mut out = Vec::with_capacity(sites.len());
        for s in &sites {
            let sid = str_field(s, "id").unwrap_or("");
            let detail = site_detail(store, sid, Some(&snap))?;
            out.push((sid.to_string(), notion_project(&detail)));
        }
        return Ok(out);
    }

    if id == "all-api-hub" {
        let cfg = distribution_config(store, id)?;
        let expected_src = non_empty_str(&cfg, "sourceId").unwrap_or("all-api-hub");
        let site_by_id: HashMap<&str, &Value> = sites
            .iter()
            .filter_map(|s| non_empty_str(s, "id").map(|sid| (sid, s)))
            .collect();
        let mut out = Vec::new();
        for a in store.list("account") {
            if is_truthy(a.get("mergedInto")) {
                continue;
            }
            let sid = str_field(&a, "siteId").unwrap_or("");
            let Some(&s) = site_by_id.get(sid) else {
                continue;
            };
            let elig = distribution_hub_eligibility(store, &a);
            if str_field(&elig, "state") == Some("not_applicable") {
                continue;
            }
            let aid = str_field(&a, "id").unwrap_or("").to_string();
            let ext_id = a
                .get("sourceObservation")
                .filter(|so| str_field(so, "source") == Some(expected_src))
                .and_then(|so| so.get("externalId"))
                .cloned()
                .unwrap_or(Value::Null);
            let has_chk_acct = non_empty_str(&a, "checkinAccountId").is_some();
            let chk_archived = a
                .get("checkinArchive")
                .and_then(|ca| ca.get("active"))
                .and_then(Value::as_bool)
                == Some(true);
            let auto_exec = if has_chk_acct || chk_archived {
                json!(false)
            } else {
                a.get("checkinEnabled").cloned().unwrap_or(Value::Null)
            };
            let disabled = match a.get("enabled") {
                None | Some(Value::Null) => Value::Null,
                Some(Value::Bool(b)) => json!(!b),
                _ => Value::Null,
            };
            out.push((
                aid.clone(),
                json!({
                    "centerAccountId": aid,
                    "externalId": ext_id,
                    "siteId": sid,
                    "name": s.get("name"),
                    "url": s.get("url"),
                    "checkinUrl": s.get("checkinUrl").filter(|v| !v.is_null()).cloned().unwrap_or(Value::Null),
                    "automaticExecutionEnabled": auto_exec,
                    "disabled": disabled,
                }),
            ));
        }
        return Ok(out);
    }

    let channels: Vec<Value> = store
        .list("channel")
        .into_iter()
        .filter(|c| {
            c.get("sourceOnly").and_then(Value::as_bool) != Some(true)
                && !is_truthy(c.get("mergedInto"))
                && !is_internal(c)
        })
        .collect();

    let newapi_src_id: Option<String> = if id == "newapi" {
        let cfg = distribution_config(store, id)?;
        target_source(store, &cfg)
            .ok()
            .and_then(|s| non_empty_str(&s, "id").map(String::from))
    } else {
        None
    };

    let preloaded_offerings = if id == "newapi" {
        Some(store.list("offering"))
    } else {
        None
    };
    let mut out = Vec::new();
    for c in channels {
        let cid = str_field(&c, "id").unwrap_or("").to_string();
        let link = store.get("targetLink", &format!("{id}:{cid}"));
        let usage = usage_of(&c);
        let keep_first = if id == "sillytavern" {
            usage == "rp" || link.is_some()
        } else {
            usage != "rp" || is_truthy(c.get("gateway")) || link.is_some()
        };
        if !keep_first {
            continue;
        }
        if id == "newapi" {
            let has_remote_link = link
                .as_ref()
                .and_then(|l| l.get("remoteId"))
                .is_some_and(|v| !v.is_null());
            let same_gw_src = match (
                c.get("gateway").and_then(|g| str_field(g, "sourceId")),
                newapi_src_id.as_deref(),
            ) {
                (Some(gs), Some(ts)) => gs == ts,
                _ => false,
            };
            // When target source is missing (e.g. before New API source is configured),
            // target_source() errors in Node if reached! Wait: check short-circuit order in JS:
            // `id !== "newapi" || active(c) || bootstrapChannel(c) || !!link?.remoteId || c.gateway?.sourceId === this.source(this.config(id)).id`
            if !is_active_channel(&c) && !is_bootstrap_channel(&c) && !has_remote_link {
                if newapi_src_id.is_none() {
                    let cfg = distribution_config(store, id)?;
                    let _ = target_source(store, &cfg)?;
                }
                if !same_gw_src {
                    continue;
                }
            }
        }

        let proto = str_field(&c, "protocol").unwrap_or("OpenAI");
        let raw_bu = str_field(&c, "baseUrl").unwrap_or("");
        let base_url = if id == "newapi" {
            canonical_api(raw_bu, proto).map_err(|e| Problem::new(400, e))?
        } else {
            raw_bu.to_string()
        };
        let models = if id == "newapi" {
            routable_models(store, &c)
        } else {
            string_vec(c.get("models"))
        };
        let aliases = if id == "newapi" {
            image_aliases(&models)
        } else {
            Map::new()
        };
        let enabled = is_active_channel(&c)
            && if id == "newapi" {
                usage != "rp"
                    && c.get("gatewayAllowed").and_then(Value::as_bool) != Some(false)
                    && !models.is_empty()
            } else {
                usage == "rp"
            };
        let fp = non_empty_str(&c, "credentialId").and_then(|cr| store.fingerprint_of(cr));
        let routing = if id == "newapi" {
            channel_routing(store, &c, preloaded_offerings.as_deref())?
        } else {
            Value::Null
        };

        let mut payload = Map::new();
        payload.insert("channelId".to_string(), json!(cid));
        payload.insert(
            "siteId".to_string(),
            c.get("siteId").cloned().unwrap_or(Value::Null),
        );
        payload.insert(
            "accountId".to_string(),
            c.get("accountId").cloned().unwrap_or(Value::Null),
        );
        payload.insert(
            "name".to_string(),
            c.get("name").cloned().unwrap_or(Value::Null),
        );
        payload.insert("baseUrl".to_string(), json!(base_url));
        payload.insert(
            "protocol".to_string(),
            c.get("protocol").cloned().unwrap_or_else(|| json!("OpenAI")),
        );
        payload.insert("models".to_string(), json!(models));
        if id == "newapi" && !aliases.is_empty() {
            payload.insert("imageAliases".to_string(), Value::Object(aliases));
            payload.insert(
                "imageAliasRulesVersion".to_string(),
                json!(IMAGE_ALIAS_RULES_VERSION),
            );
        }
        payload.insert("usage".to_string(), json!(usage));
        payload.insert("tags".to_string(), json!(tags_of(&c)));
        payload.insert("enabled".to_string(), json!(enabled));
        payload.insert(
            "order".to_string(),
            json!(c.get("order").and_then(Value::as_i64).unwrap_or(0)),
        );
        payload.insert(
            "credentialId".to_string(),
            non_empty_str(&c, "credentialId")
                .map(|s| Value::String(s.to_string()))
                .unwrap_or(Value::Null),
        );
        payload.insert(
            "credentialHeadersId".to_string(),
            non_empty_str(&c, "credentialHeadersId")
                .map(|s| Value::String(s.to_string()))
                .unwrap_or(Value::Null),
        );
        payload.insert(
            "nativeCredentialRef".to_string(),
            c.get("nativeCredentialRef")
                .filter(|v| !v.is_null())
                .cloned()
                .unwrap_or(Value::Null),
        );
        payload.insert(
            "credentialFingerprint".to_string(),
            fp.map(Value::String).unwrap_or(Value::Null),
        );
        payload.insert("routing".to_string(), routing);
        payload.insert(
            "connectionVersion".to_string(),
            json!(c.get("connectionVersion").and_then(Value::as_i64).unwrap_or(1)),
        );
        payload.insert(
            "headerValues".to_string(),
            Value::Array(channel_headers(store, &c)),
        );
        out.push((cid, Value::Object(payload)));
    }
    Ok(out)
}

pub fn distribution_managed_entries(
    store: &Store,
    id: &str,
) -> Result<Vec<(String, Value)>, Problem> {
    let t = distribution_config(store, id)?;
    let baseline: HashSet<String> = string_vec(t.get("baselineSubjects")).into_iter().collect();
    let managed: HashSet<String> = string_vec(t.get("managedSubjects")).into_iter().collect();
    Ok(distribution_entries(store, id)?
        .into_iter()
        .filter(|(subj, _)| !baseline.contains(subj) || managed.contains(subj))
        .collect())
}

pub fn distribution_current_jobs(store: &Store, id: &str) -> Vec<Value> {
    let Ok(cfg) = distribution_config(store, id) else {
        return Vec::new();
    };
    let deliveries = store.list("delivery");
    let enabled = cfg.get("enabled").and_then(Value::as_bool) == Some(true);
    if !enabled && !deliveries.iter().any(|j| str_field(j, "target") == Some(id)) {
        return Vec::new();
    }
    let Ok(entries) = distribution_managed_entries(store, id) else {
        return Vec::new();
    };
    let rev_map: HashMap<String, String> = entries
        .into_iter()
        .map(|(subj, payload)| (subj, digest(&payload)))
        .collect();

    let mut order: Vec<String> = Vec::new();
    let mut by_subj: HashMap<String, Value> = HashMap::new();
    for j in deliveries {
        if str_field(&j, "target") != Some(id)
            || str_field(&j, "state") == Some("superseded")
        {
            continue;
        }
        let subj = str_field(&j, "subject").unwrap_or("").to_string();
        let rev = str_field(&j, "revision").unwrap_or("");
        if rev_map.get(&subj).map(String::as_str) == Some(rev) {
            if !by_subj.contains_key(&subj) {
                order.push(subj.clone());
            }
            by_subj.insert(subj, j);
        }
    }
    order
        .into_iter()
        .filter_map(|k| by_subj.remove(&k))
        .collect()
}

pub fn distribution_list(store: &Store) -> Result<Vec<Value>, Problem> {
    let mut out = Vec::with_capacity(TARGET_IDS.len());
    for &(id, _) in TARGET_IDS {
        let t = distribution_config(store, id)?;
        let jobs = distribution_current_jobs(store, id);
        let not_applicable = if id == "all-api-hub" {
            store
                .list("account")
                .into_iter()
                .filter(|a| {
                    !is_truthy(a.get("mergedInto"))
                        && non_empty_str(a, "siteId")
                            .and_then(|sid| store.get("site", sid))
                            .and_then(|s| s.get("removed").and_then(Value::as_bool))
                            != Some(true)
                        && str_field(&distribution_hub_eligibility(store, a), "state")
                            == Some("not_applicable")
                })
                .count()
        } else {
            0
        };

        let mut counts = Map::new();
        for st in ["pending", "running", "applied", "failed", "conflict", "waiting"] {
            let cnt = jobs
                .iter()
                .filter(|j| str_field(j, "state") == Some(st))
                .count();
            counts.insert(st.to_string(), json!(cnt));
        }
        counts.insert("not_applicable".to_string(), json!(not_applicable));

        let last_applied = jobs
            .iter()
            .filter(|j| str_field(j, "state") == Some("applied"))
            .filter_map(|j| non_empty_str(j, "appliedAt").map(String::from))
            .max();
        let cred_status = if non_empty_str(&t, "credentialId").is_some() {
            "present"
        } else {
            "missing"
        };
        let mut tm = public_value(&t).as_object().cloned().unwrap_or_default();
        tm.insert("credentialStatus".to_string(), json!(cred_status));
        tm.insert("counts".to_string(), Value::Object(counts));
        tm.insert(
            "lastAppliedAt".to_string(),
            last_applied.map(Value::String).unwrap_or(Value::Null),
        );
        out.push(Value::Object(tm));
    }
    Ok(out)
}

pub fn distribution_save(
    store: &mut Store,
    id: &str,
    version: i64,
    changes: &Map<String, Value>,
) -> Result<Value, Problem> {
    let t = distribution_config(store, id)?;
    let t_ver = t.get("version").and_then(Value::as_i64).unwrap_or(1);
    if t_ver != version {
        return Err(Problem::version_conflict("同步设置已改变", t_ver));
    }
    if changes.get("enabled").and_then(Value::as_bool) == Some(true)
        && non_empty_str(&t, "adoptedAt").is_none()
    {
        return Err(Problem::new(409, "请先预览并确认首次接管"));
    }
    let changed_dest = ["sourceId", "databaseId", "dataSourceId", "rootId"]
        .iter()
        .any(|k| {
            changes.contains_key(*k) && changes.get(*k) != t.get(*k)
        });

    let mut next = t.as_object().cloned().unwrap_or_default();
    for (k, v) in changes {
        next.insert(k.clone(), v.clone());
    }
    next.insert("version".to_string(), json!(version + 1));
    if changed_dest {
        next.insert("enabled".to_string(), json!(false));
        next.insert("adoptedAt".to_string(), Value::Null);
    }

    store.transaction(|store| {
        if changed_dest {
            for link in store.list("targetLink") {
                if str_field(&link, "target") == Some(id) {
                    let lid = str_field(&link, "id").unwrap_or("").to_string();
                    let mut hist = link.as_object().cloned().unwrap_or_default();
                    hist.insert("id".to_string(), json!(Uuid::new_v4().to_string()));
                    hist.insert("previousId".to_string(), json!(lid));
                    store.put("targetLinkHistory", Value::Object(hist))?;
                    store
                        .db
                        .execute(
                            "DELETE FROM entities WHERE kind='targetLink' AND id=?",
                            params![lid],
                        )
                        .map_err(Problem::internal)?;
                }
            }
            for j in store.list("delivery") {
                if str_field(&j, "target") == Some(id)
                    && str_field(&j, "state") != Some("applied")
                {
                    let mut jm = j.as_object().cloned().unwrap_or_default();
                    jm.insert("state".to_string(), json!("superseded"));
                    store.put("delivery", Value::Object(jm))?;
                }
            }
        }
        store.set_setting(&format!("target:{id}"), &Value::Object(next))?;
        Ok(())
    })?;

    distribution_list(store)?
        .into_iter()
        .find(|x| str_field(x, "id") == Some(id))
        .ok_or_else(|| Problem::internal("同步目标保存后读取失败"))
}

pub fn distribution_credential(
    store: &mut Store,
    id: &str,
    version: i64,
    value: &str,
) -> Result<Value, Problem> {
    let t = distribution_config(store, id)?;
    let t_ver = t.get("version").and_then(Value::as_i64).unwrap_or(1);
    if t_ver != version {
        return Err(Problem::version_conflict("同步设置已改变", t_ver));
    }
    let cid = store.secret(value, non_empty_str(&t, "credentialId"))?;
    let mut next = t.as_object().cloned().unwrap_or_default();
    next.insert("credentialId".to_string(), json!(cid));
    next.insert("version".to_string(), json!(version + 1));
    store.set_setting(&format!("target:{id}"), &Value::Object(next))?;

    distribution_list(store)?
        .into_iter()
        .find(|x| str_field(x, "id") == Some(id))
        .ok_or_else(|| Problem::internal("同步目标保存后读取失败"))
}

fn distribution_revision(store: &Store, id: &str) -> Result<String, Problem> {
    let cfg = distribution_config(store, id)?;
    let dest = if id == "newapi" {
        let src = target_source(store, &cfg)?;
        let mut dm = Map::new();
        for k in ["id", "url", "userId", "version", "credentialId"] {
            if let Some(v) = src.get(k) {
                dm.insert(k.to_string(), v.clone());
            }
        }
        Value::Object(dm)
    } else {
        Value::Null
    };
    let entries_val: Vec<Value> = distribution_entries(store, id)?
        .into_iter()
        .map(|(subject, payload)| json!({ "subject": subject, "payload": payload }))
        .collect();
    Ok(digest(&json!({
        "destination": dest,
        "config": cfg.get("version"),
        "entries": entries_val,
    })))
}

pub async fn distribution_preview(
    store_mutex: &Mutex<Store>,
    fetcher: &dyn Fetcher,
    id: &str,
) -> Result<Value, Problem> {
    let (mut t, entries, newapi_src) = {
        let store = store_mutex.lock().unwrap();
        let cfg = distribution_config(&store, id)?;
        let ents = distribution_entries(&store, id)?;
        let src = if id == "newapi" {
            Some(target_source(&store, &cfg)?)
        } else {
            None
        };
        (cfg, ents, src)
    };

    let remotes = if let Some(ref src) = newapi_src {
        source_pages(store_mutex, fetcher, src, "/api/channel/", &[]).await?
    } else {
        Vec::new()
    };

    let notion_pages_list = if id == "notion" {
        let (ds_id, title_prop) = notion_inspect(store_mutex, fetcher, &t).await?;
        if let Some(tm) = t.as_object_mut() {
            tm.insert("dataSourceId".to_string(), json!(ds_id));
            tm.insert("titleProperty".to_string(), json!(title_prop));
        }
        notion_pages(store_mutex, fetcher, &t, &ds_id).await?
    } else {
        Vec::new()
    };

    let mut store = store_mutex.lock().unwrap();
    let newapi_sid = newapi_src
        .as_ref()
        .and_then(|s| non_empty_str(s, "id"))
        .unwrap_or("");
    let mut rows = Vec::with_capacity(entries.len());

    for (subject, payload) in &entries {
        let link = store.get("targetLink", &format!("{id}:{subject}"));
        let c = if id == "newapi" {
            store.get("channel", subject)
        } else {
            None
        };
        let remote = if id == "newapi" {
            let link_rem = link.as_ref().and_then(|l| l.get("remoteId")).filter(|v| !v.is_null());
            let expected_id = match link_rem {
                Some(v) => val_id_str(Some(v)),
                None => c
                    .as_ref()
                    .and_then(|ch| ch.get("gateway"))
                    .filter(|gw| str_field(gw, "sourceId") == Some(newapi_sid))
                    .map(|gw| val_id_str(gw.get("channelId")))
                    .unwrap_or_default(),
            };
            let expected_tag = format!("arc-managed-{subject}");
            remotes.iter().find(|r| {
                (!expected_id.is_empty() && val_id_str(r.get("id")) == expected_id)
                    || str_field(r, "tag") == Some(expected_tag.as_str())
            })
        } else {
            None
        };

        let account = if id == "all-api-hub" {
            store.get("account", subject)
        } else {
            None
        };
        let initial = account
            .as_ref()
            .and_then(|a| a.get("sourceObservation"))
            .filter(|v| v.is_object())
            .map(|obs| hub_configuration(obs, None));

        let notion_page = if id == "notion"
            && link
                .as_ref()
                .and_then(|l| non_empty_str(l, "remoteId"))
                .is_none()
        {
            notion_match_page(&notion_pages_list, payload)?
        } else {
            None
        };

        let baseline: Value = if let Some(rem) = remote {
            owned_remote(rem)
        } else if let Some(snap) = link
            .as_ref()
            .and_then(|l| l.get("snapshot"))
            .filter(|v| !v.is_null())
        {
            snap.clone()
        } else {
            initial.unwrap_or(Value::Null)
        };

        let conflict = remote.is_some()
            && link
                .as_ref()
                .and_then(|l| l.get("snapshot"))
                .filter(|v| !v.is_null())
                .is_some_and(|ls| digest(&baseline) != digest(ls));

        let p_disabled = payload.get("enabled").and_then(Value::as_bool) == Some(false)
            || payload.get("disabled").and_then(Value::as_bool) == Some(true);
        let action = if id == "all-api-hub" && non_empty_str(payload, "externalId").is_none() {
            "waiting_login"
        } else if conflict {
            "conflict"
        } else if p_disabled {
            if id == "newapi"
                && (remote.is_none()
                    || remote.and_then(|r| r.get("status")).and_then(Value::as_i64) == Some(2))
            {
                "keep"
            } else {
                "disable"
            }
        } else if link.is_some()
            || remote.is_some()
            || notion_page.is_some()
            || (id == "all-api-hub" && non_empty_str(payload, "externalId").is_some())
        {
            "update"
        } else {
            "create"
        };

        let remote_id = remote
            .and_then(|r| r.get("id").cloned())
            .or_else(|| link.as_ref().and_then(|l| l.get("remoteId").cloned()))
            .or_else(|| notion_page.as_ref().and_then(|np| np.get("id").cloned()))
            .filter(|v| !v.is_null())
            .unwrap_or(Value::Null);

        let name = non_empty_str(payload, "name")
            .or_else(|| non_empty_str(payload, "title"))
            .unwrap_or("公益站书签");
        let mut desired_clean = payload.as_object().cloned().unwrap_or_default();
        desired_clean.shift_remove("headerValues");

        rows.push(json!({
            "subject": subject,
            "name": name,
            "action": action,
            "current": public_value(&baseline),
            "desired": public_value(&Value::Object(desired_clean)),
            "remoteId": remote_id,
            "baseline": baseline,
        }));
    }

    let rev = distribution_revision(&store, id)?;
    let mut dest = Map::new();
    if let Some(ds) = t.get("dataSourceId") {
        dest.insert("dataSourceId".to_string(), ds.clone());
    }
    if let Some(db) = t.get("databaseId") {
        dest.insert("databaseId".to_string(), db.clone());
    }
    let preview = store.put(
        "distributionPreview",
        json!({
            "id": Uuid::new_v4().to_string(),
            "target": id,
            "revision": rev,
            "configVersion": t.get("version"),
            "destination": Value::Object(dest),
            "rows": rows,
            "createdAt": now_iso(),
        }),
    )?;
    Ok(public_value(&json!({
        "previewId": preview.get("id"),
        "target": id,
        "rows": rows,
        "browserReadbackRequired": matches!(id, "all-api-hub" | "sillytavern" | "chrome-bookmarks"),
    })))
}

pub fn distribution_confirm(
    store: &mut Store,
    id: &str,
    preview_id: &str,
    subject_ids: Option<&[String]>,
) -> Result<Value, Problem> {
    let p = store.require("distributionPreview", preview_id)?;
    let t = distribution_config(store, id)?;
    if str_field(&p, "target") != Some(id) {
        return Err(Problem::new(400, "预览目标不一致"));
    }
    let p_rows = p
        .get("rows")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let all_row_subjects: Vec<String> = p_rows
        .iter()
        .filter_map(|r| non_empty_str(r, "subject").map(String::from))
        .collect();

    if non_empty_str(&p, "confirmedAt").is_some() {
        if let Some(sids) = subject_ids {
            let mut req_sorted = sids.to_vec();
            req_sorted.sort();
            let mut prev_sorted = if p.get("selectedSubjects").is_some() {
                string_vec(p.get("selectedSubjects"))
            } else {
                all_row_subjects
            };
            prev_sorted.sort();
            if req_sorted != prev_sorted {
                return Err(Problem::new(409, "已确认的预览不能扩大接管范围"));
            }
        }
        return distribution_list(store)?
            .into_iter()
            .find(|x| str_field(x, "id") == Some(id))
            .ok_or_else(|| Problem::internal("同步目标读取失败"));
    }

    let cur_rev = distribution_revision(store, id)?;
    if p.get("configVersion") != t.get("version") || str_field(&p, "revision") != Some(cur_rev.as_str()) {
        return Err(Problem::new(409, "预览后资料已变化，请重新预览"));
    }

    let selected: Vec<String> = match subject_ids {
        Some(s) => s.to_vec(),
        None => all_row_subjects.clone(),
    };
    let row_subj_set: HashSet<&str> = all_row_subjects.iter().map(String::as_str).collect();
    if selected.is_empty() || selected.iter().any(|s| !row_subj_set.contains(s.as_str())) {
        return Err(Problem::new(400, "请选择预览中的接管范围"));
    }
    let selected_set: HashSet<&str> = selected.iter().map(String::as_str).collect();

    store.transaction(|store| {
        for row in &p_rows {
            let subj = str_field(row, "subject").unwrap_or("");
            if !selected_set.contains(subj) {
                continue;
            }
            let lid = format!("{id}:{subj}");
            let mut lm = store
                .get("targetLink", &lid)
                .and_then(|l| l.as_object().cloned())
                .unwrap_or_default();
            let desired = row.get("desired").cloned().unwrap_or_else(|| json!({}));
            lm.insert("id".to_string(), json!(lid));
            lm.insert("target".to_string(), json!(id));
            lm.insert("subject".to_string(), json!(subj));
            lm.insert(
                "remoteId".to_string(),
                row.get("remoteId").cloned().unwrap_or(Value::Null),
            );
            lm.insert(
                "snapshot".to_string(),
                row.get("baseline").cloned().unwrap_or(Value::Null),
            );
            lm.insert(
                "approvedModels".to_string(),
                desired
                    .get("models")
                    .filter(|v| v.is_array())
                    .cloned()
                    .unwrap_or_else(|| json!([])),
            );
            if let Some(cv) = desired.get("connectionVersion") {
                lm.insert("approvedConnectionVersion".to_string(), cv.clone());
            }
            lm.insert(
                "state".to_string(),
                json!(if str_field(row, "action") == Some("conflict") {
                    "conflict"
                } else {
                    "adopted"
                }),
            );
            store.put("targetLink", Value::Object(lm))?;
        }

        let mut next_t = t.as_object().cloned().unwrap_or_default();
        if let Some(dest) = p.get("destination").and_then(Value::as_object) {
            for (k, v) in dest {
                if is_truthy(Some(v)) {
                    next_t.insert(k.clone(), v.clone());
                }
            }
        }
        next_t.insert("enabled".to_string(), json!(true));
        let adopted_at = non_empty_str(&t, "adoptedAt")
            .map(String::from)
            .unwrap_or_else(now_iso);
        next_t.insert("adoptedAt".to_string(), json!(adopted_at));

        let mut managed = string_vec(t.get("managedSubjects"));
        for s in &selected {
            if !managed.contains(s) {
                managed.push(s.clone());
            }
        }
        let mut baseline = string_vec(t.get("baselineSubjects"));
        for s in &all_row_subjects {
            if !baseline.contains(s) {
                baseline.push(s.clone());
            }
        }
        let t_ver = t.get("version").and_then(Value::as_i64).unwrap_or(1);
        next_t.insert("managedSubjects".to_string(), json!(managed));
        next_t.insert("baselineSubjects".to_string(), json!(baseline));
        next_t.insert("version".to_string(), json!(t_ver + 1));
        store.set_setting(&format!("target:{id}"), &Value::Object(next_t))?;

        let mut pm = p.as_object().cloned().unwrap_or_default();
        pm.insert("selectedSubjects".to_string(), json!(selected));
        pm.insert("confirmedAt".to_string(), json!(now_iso()));
        store.put("distributionPreview", Value::Object(pm))?;

        distribution_reconcile(store, Some(id))?;
        distribution_list(store)?
            .into_iter()
            .find(|x| str_field(x, "id") == Some(id))
            .ok_or_else(|| Problem::internal("同步目标确认后读取失败"))
    })
}

fn observe_configuration(
    store: &mut Store,
    link: &Value,
    actual: &Value,
    observed_at: &str,
) -> Result<(), Problem> {
    let obs_ms = parse_iso_ms(observed_at).unwrap_or(0);
    let prev_ms = non_empty_str(link, "observedAt")
        .and_then(parse_iso_ms)
        .unwrap_or(0);
    if obs_ms <= prev_ms {
        return Ok(());
    }
    let l_target = str_field(link, "target").unwrap_or("");
    let l_subj = str_field(link, "subject").unwrap_or("");
    let job = store
        .list("delivery")
        .into_iter()
        .rfind(|j| {
            str_field(j, "target") == Some(l_target)
                && str_field(j, "subject") == Some(l_subj)
                && str_field(j, "state") != Some("superseded")
        });

    let changed = link
        .get("snapshot")
        .filter(|v| !v.is_null())
        .is_some_and(|snap| {
            if l_target == "all-api-hub" {
                let job_payload = job.as_ref().and_then(|j| j.get("payload"));
                actual
                    .as_object()
                    .is_some_and(|am| {
                        am.iter().any(|(field, act_val)| {
                            hub_owns_field(job_payload, field)
                                && match hub_reported(snap, job_payload, field) {
                                    Some(rep_val) => !same(act_val, rep_val),
                                    None => !act_val.is_null(),
                                }
                        })
                    })
            } else {
                digest(actual) != digest(snap)
            }
        });

    let conflict = changed
        && job
            .as_ref()
            .is_some_and(|j| str_field(j, "state") == Some("applied"));

    let mut lm = link.as_object().cloned().unwrap_or_default();
    lm.insert("observedSnapshot".to_string(), actual.clone());
    lm.insert("observedAt".to_string(), json!(observed_at));
    if conflict || str_field(link, "state") == Some("conflict") {
        lm.insert("state".to_string(), json!("conflict"));
        lm.insert("conflictSnapshot".to_string(), actual.clone());
    }
    store.put("targetLink", Value::Object(lm))?;

    if conflict {
        if let Some(j) = job {
            let tname = target_name(l_target).unwrap_or(l_target);
            let mut jm = j.as_object().cloned().unwrap_or_default();
            jm.insert("state".to_string(), json!("conflict"));
            jm.insert(
                "reason".to_string(),
                json!(format!("{tname} 配置已改变，请处理同步差异")),
            );
            store.put("delivery", Value::Object(jm))?;
        }
    }
    Ok(())
}

pub fn distribution_observe_newapi(
    store: &mut Store,
    source_id: &str,
    channels: &[Value],
    started_at_ms: i64,
) -> Result<(), Problem> {
    let target = distribution_config(store, "newapi")?;
    if target.get("enabled").and_then(Value::as_bool) != Some(true) {
        return Ok(());
    }
    let Ok(t_src) = target_source(store, &target) else {
        return Ok(());
    };
    if str_field(&t_src, "id") != Some(source_id) {
        return Ok(());
    }
    for link in store.list("targetLink") {
        if str_field(&link, "target") != Some("newapi") {
            continue;
        }
        let rem_id = val_id_str(link.get("remoteId"));
        if rem_id.is_empty() {
            continue;
        }
        let applied_ms = non_empty_str(&link, "appliedAt")
            .and_then(parse_iso_ms)
            .unwrap_or(0);
        if applied_ms > started_at_ms {
            continue;
        }
        if let Some(remote) = channels.iter().find(|c| val_id_str(c.get("id")) == rem_id) {
            observe_configuration(store, &link, &owned_remote(remote), &now_iso())?;
        }
    }
    Ok(())
}

fn observe_hub(store: &mut Store, target: &Value) -> Result<(), Problem> {
    let expected_src = non_empty_str(target, "sourceId").unwrap_or("all-api-hub");
    for link in store.list("targetLink") {
        if str_field(&link, "target") != Some("all-api-hub") {
            continue;
        }
        let subj = str_field(&link, "subject").unwrap_or("");
        let Some(a) = store.get("account", subj) else {
            continue;
        };
        let Some(observed) = a.get("sourceObservation").filter(|v| v.is_object()) else {
            continue;
        };
        if non_empty_str(observed, "siteName").is_none()
            || str_field(observed, "source") != Some(expected_src)
            || observed.get("externalId") != link.get("remoteId")
        {
            continue;
        }
        let obs_at = str_field(observed, "observedAt").unwrap_or("");
        let obs_ms = parse_iso_ms(obs_at).unwrap_or(0);
        let app_ms = non_empty_str(&link, "appliedAt")
            .and_then(parse_iso_ms)
            .unwrap_or(0);
        if obs_ms <= app_ms {
            continue;
        }
        let actual = hub_configuration(observed, link.get("snapshot"));
        observe_configuration(store, &link, &actual, obs_at)?;
    }
    Ok(())
}

pub fn distribution_reconcile(store: &mut Store, only: Option<&str>) -> Result<(), Problem> {
    let now_ms = Utc::now().timestamp_millis();
    for &(id, _) in TARGET_IDS {
        if let Some(o) = only {
            if o != id {
                continue;
            }
        }
        let target = distribution_config(store, id)?;
        if target.get("enabled").and_then(Value::as_bool) != Some(true) {
            continue;
        }
        if id == "all-api-hub" {
            observe_hub(store, &target)?;
        }
        let entries = distribution_managed_entries(store, id)?;
        let subjects: HashSet<&str> = entries.iter().map(|(s, _)| s.as_str()).collect();

        for j in store.list("delivery") {
            if str_field(&j, "target") == Some(id)
                && str_field(&j, "state") != Some("superseded")
                && non_empty_str(&j, "subject").is_none_or(|s| !subjects.contains(s))
            {
                let mut jm = j.as_object().cloned().unwrap_or_default();
                jm.insert("state".to_string(), json!("superseded"));
                jm.insert("supersededAt".to_string(), json!(now_iso()));
                jm.insert(
                    "reason".to_string(),
                    json!("配置已合并、移除或不再需要分发；保留历史"),
                );
                store.put("delivery", Value::Object(jm))?;
            }
        }

        let baseline: HashSet<String> = string_vec(target.get("baselineSubjects"))
            .into_iter()
            .collect();
        let managed: HashSet<String> = string_vec(target.get("managedSubjects"))
            .into_iter()
            .collect();

        for (subj, payload) in &entries {
            if baseline.contains(subj) && !managed.contains(subj) {
                continue;
            }
            let rev = digest(payload);
            let link = store.get("targetLink", &format!("{id}:{subj}"));
            let jobs: Vec<Value> = store
                .list("delivery")
                .into_iter()
                .filter(|j| {
                    str_field(j, "target") == Some(id)
                        && str_field(j, "subject") == Some(subj.as_str())
                })
                .collect();
            let latest = jobs
                .iter()
                .rfind(|j| str_field(j, "state") != Some("superseded"))
                .cloned();
            let latest_id = latest
                .as_ref()
                .and_then(|l| non_empty_str(l, "id"))
                .map(String::from);

            for j in &jobs {
                if str_field(j, "state") == Some("conflict")
                    && non_empty_str(j, "id") != latest_id.as_deref()
                {
                    let mut jm = j.as_object().cloned().unwrap_or_default();
                    jm.insert("state".to_string(), json!("superseded"));
                    if let Some(ref lid) = latest_id {
                        jm.insert("supersededBy".to_string(), json!(lid));
                    }
                    store.put("delivery", Value::Object(jm))?;
                }
            }

            if latest
                .as_ref()
                .and_then(|l| str_field(l, "revision"))
                == Some(rev.as_str())
            {
                continue;
            }

            for j in &jobs {
                let st = str_field(j, "state").unwrap_or("");
                let expired_running = st == "running"
                    && non_empty_str(j, "leaseUntil")
                        .and_then(parse_iso_ms)
                        .unwrap_or(0)
                        <= now_ms;
                if matches!(st, "pending" | "waiting" | "failed" | "conflict") || expired_running {
                    let mut jm = j.as_object().cloned().unwrap_or_default();
                    jm.insert("state".to_string(), json!("superseded"));
                    store.put("delivery", Value::Object(jm))?;
                }
            }

            let init_state = if link
                .as_ref()
                .and_then(|l| str_field(l, "state"))
                == Some("conflict")
            {
                "conflict"
            } else {
                "pending"
            };
            store.put(
                "delivery",
                json!({
                    "id": Uuid::new_v4().to_string(),
                    "target": id,
                    "subject": subj,
                    "revision": rev,
                    "payload": payload,
                    "state": init_state,
                    "createdAt": now_iso(),
                    "attempts": 0,
                }),
            )?;
        }
    }
    Ok(())
}

pub fn distribution_runtime_enabled(store: &Store, c: &Value) -> Option<bool> {
    if usage_of(c) == "rp" {
        return None;
    }
    let cid = str_field(c, "id").unwrap_or("");
    if let Some(link) = store.get("targetLink", &format!("newapi:{cid}")) {
        if let Some(obs_snap) = link.get("observedSnapshot").filter(|v| !v.is_null()) {
            let obs_ms = non_empty_str(&link, "observedAt")
                .and_then(parse_iso_ms)
                .unwrap_or(0);
            let app_ms = non_empty_str(&link, "appliedAt")
                .and_then(parse_iso_ms)
                .unwrap_or(0);
            if obs_ms >= app_ms {
                return Some(obs_snap.get("status").and_then(Value::as_i64) == Some(1));
            }
        }
        if let Some(snap) = link.get("snapshot").filter(|v| !v.is_null()) {
            if non_empty_str(&link, "appliedAt").is_some()
                || non_empty_str(&link, "configuredAt").is_some()
            {
                return Some(snap.get("status").and_then(Value::as_i64) == Some(1));
            }
        }
    }

    let obs = c.get("sourceObservation")?;
    let obs_gw = obs.get("gateway")?;
    let c_gw = c.get("gateway")?;
    let gw_sid = non_empty_str(c_gw, "sourceId")?;
    if str_field(obs_gw, "sourceId") == Some(gw_sid)
        && val_id_str(obs_gw.get("channelId")) == val_id_str(c_gw.get("channelId"))
    {
        let is_newapi_src = store
            .setting("sources")
            .and_then(|v| v.as_array().cloned())
            .unwrap_or_default()
            .iter()
            .any(|s| str_field(s, "id") == Some(gw_sid) && str_field(s, "kind") == Some("newapi"));
        if is_newapi_src {
            return Some(
                obs.get("present").and_then(Value::as_bool) != Some(false)
                    && obs.get("enabled").and_then(Value::as_bool) == Some(true),
            );
        }
    }
    None
}

pub fn distribution_diff(store: &Store, id: &str) -> Result<Value, Problem> {
    let j = store.require("delivery", id)?;
    let target = str_field(&j, "target").unwrap_or("");
    let subj = str_field(&j, "subject").unwrap_or("");
    let link = store.get("targetLink", &format!("{target}:{subj}"));
    let p = j.get("payload").cloned().unwrap_or_else(|| json!({}));

    let desired_fields: Vec<(&str, Value)> = if target == "newapi" {
        let models = string_vec(p.get("models")).join(",");
        let st = if p.get("enabled").and_then(Value::as_bool) == Some(true) {
            1
        } else {
            2
        };
        vec![
            ("name", p.get("name").cloned().unwrap_or(Value::Null)),
            ("base_url", p.get("baseUrl").cloned().unwrap_or(Value::Null)),
            ("models", json!(models)),
            ("status", json!(st)),
        ]
    } else if target == "all-api-hub" {
        vec![
            ("name", p.get("name").cloned().unwrap_or(Value::Null)),
            ("checkinUrl", p.get("checkinUrl").cloned().unwrap_or(Value::Null)),
            (
                "automaticExecutionEnabled",
                p.get("automaticExecutionEnabled").cloned().unwrap_or(Value::Null),
            ),
            ("disabled", p.get("disabled").cloned().unwrap_or(Value::Null)),
        ]
    } else {
        ["name", "baseUrl", "protocol", "models", "enabled", "order"]
            .into_iter()
            .map(|k| (k, p.get(k).cloned().unwrap_or(Value::Null)))
            .collect()
    };

    let raw_actual = link
        .as_ref()
        .and_then(|l| {
            l.get("conflictSnapshot")
                .filter(|v| !v.is_null())
                .or_else(|| l.get("snapshot").filter(|v| !v.is_null()))
        })
        .cloned()
        .unwrap_or_else(|| json!({}));
    let actual = public_value(&raw_actual);

    let mut changes = Vec::new();
    for (field, des_val) in desired_fields {
        if target == "all-api-hub" && !hub_owns_field(Some(&p), field) {
            continue;
        }
        let act_opt = actual.get(field);
        let is_eq = match act_opt {
            Some(av) => same(&des_val, av),
            None => false,
        };
        if !is_eq {
            changes.push(json!({
                "field": field,
                "center": des_val,
                "target": act_opt.cloned().unwrap_or(Value::Null),
            }));
        }
    }
    Ok(json!({
        "id": id,
        "changes": changes,
    }))
}

pub fn distribution_jobs(
    store: &Store,
    target_filter: Option<&str>,
    subject_filter: Option<&str>,
) -> Result<Vec<Value>, Problem> {
    let mut jobs: Vec<Value> = Vec::new();
    for &(id, _) in TARGET_IDS {
        if target_filter.is_some_and(|tf| tf != id) {
            continue;
        }
        jobs.extend(distribution_current_jobs(store, id));
    }
    jobs.retain(|j| {
        subject_filter.is_none_or(|sf| str_field(j, "subject") == Some(sf))
    });
    jobs.sort_by(|a, b| {
        let ca = str_field(a, "createdAt").unwrap_or("");
        let cb = str_field(b, "createdAt").unwrap_or("");
        locale_cmp(cb, ca)
    });

    let mut result: Vec<Value> = jobs
        .into_iter()
        .map(|j| {
            let mut jm = j.as_object().cloned().unwrap_or_default();
            jm.shift_remove("payload");
            jm.shift_remove("receipt");
            public_value(&Value::Object(jm))
        })
        .collect();

    if target_filter.is_none_or(|tf| tf == "all-api-hub") {
        for a in store.list("account") {
            let aid = str_field(&a, "accountId").or_else(|| str_field(&a, "id")).unwrap_or("");
            if is_truthy(a.get("mergedInto"))
                || subject_filter.is_some_and(|sf| sf != aid)
            {
                continue;
            }
            if non_empty_str(&a, "siteId")
                .and_then(|sid| store.get("site", sid))
                .and_then(|s| s.get("removed").and_then(Value::as_bool))
                == Some(true)
            {
                continue;
            }
            let status = distribution_hub_eligibility(store, &a);
            if str_field(&status, "state") == Some("not_applicable") {
                let mut row = Map::new();
                row.insert("id".to_string(), json!(format!("not-applicable:{aid}")));
                row.insert("subject".to_string(), json!(aid));
                row.insert("target".to_string(), json!("all-api-hub"));
                if let Some(sm) = status.as_object() {
                    for (k, v) in sm {
                        row.insert(k.clone(), v.clone());
                    }
                }
                result.push(Value::Object(row));
            }
        }
    }

    if subject_filter.is_none() && result.len() > 200 {
        result.truncate(200);
    }
    Ok(result)
}

pub fn distribution_channel_status(store: &Store, channel_id: &str) -> Vec<Value> {
    let mut out = Vec::new();
    for target in ["newapi", "sillytavern"] {
        for j in distribution_current_jobs(store, target) {
            if str_field(&j, "subject") == Some(channel_id) {
                let mut jm = j.as_object().cloned().unwrap_or_default();
                jm.shift_remove("payload");
                jm.shift_remove("receipt");
                out.push(public_value(&Value::Object(jm)));
            }
        }
    }
    out
}

pub fn distribution_retry(store: &mut Store, id: &str) -> Result<Value, Problem> {
    let j = store.require("delivery", id)?;
    let st = str_field(&j, "state").unwrap_or("");
    if st == "applied" || st == "superseded" {
        return Err(Problem::new(409, "该任务不需要重试"));
    }
    if st == "conflict" {
        return Err(Problem::new(409, "请先选择采用目标或恢复中心配置"));
    }
    let mut jm = j.as_object().cloned().unwrap_or_default();
    jm.insert("state".to_string(), json!("pending"));
    jm.insert("retryAt".to_string(), Value::Null);
    jm.insert("reason".to_string(), Value::Null);
    jm.insert("leaseUntil".to_string(), Value::Null);
    store.put("delivery", Value::Object(jm))
}

pub async fn distribution_resolve(
    store_mutex: &Mutex<Store>,
    fetcher: &dyn Fetcher,
    id: &str,
    choice: &str,
) -> Result<Value, Problem> {
    let (j, link, newapi_fetch_info) = {
        let store = store_mutex.lock().unwrap();
        let j = store.require("delivery", id)?;
        let target = str_field(&j, "target").unwrap_or("");
        let subj = str_field(&j, "subject").unwrap_or("");
        let link = store.require("targetLink", &format!("{target}:{subj}"))?;
        let entries = distribution_entries(&store, target)?;
        if let Some((_, cur_payload)) = entries.into_iter().find(|(s, _)| s == subj) {
            if digest(&cur_payload) != str_field(&j, "revision").unwrap_or("") {
                return Err(Problem::new(409, "中心配置已变化，请读取最新同步任务"));
            }
        }
        if str_field(&j, "state") != Some("conflict") {
            return Err(Problem::new(409, "此任务没有待处理冲突"));
        }
        let info = if choice == "target" && target == "newapi" {
            let cfg = distribution_config(&store, "newapi")?;
            let src = target_source(&store, &cfg)?;
            let rem_id = val_id_str(link.get("remoteId"));
            Some((src, rem_id))
        } else {
            None
        };
        (j, link, info)
    };

    if choice == "target" {
        let remote: Value = if let Some((src, rem_id)) = newapi_fetch_info {
            let raw = source_request(
                store_mutex,
                fetcher,
                &src,
                &format!("/api/channel/{rem_id}"),
                "GET",
                None,
            )
            .await?;
            owned_remote(&raw)
        } else {
            link.get("conflictSnapshot")
                .filter(|v| !v.is_null())
                .cloned()
                .ok_or_else(|| Problem::new(409, "请让目标重新回报当前配置"))?
        };

        let mut store = store_mutex.lock().unwrap();
        store.transaction(|store| {
            let target = str_field(&j, "target").unwrap_or("");
            let subj = str_field(&j, "subject").unwrap_or("");

            let mut lm1 = link.as_object().cloned().unwrap_or_default();
            lm1.insert("snapshot".to_string(), remote.clone());
            lm1.insert("state".to_string(), json!("adopted"));
            lm1.insert("conflictSnapshot".to_string(), Value::Null);
            store.put("targetLink", Value::Object(lm1))?;

            if target == "newapi" {
                let c = store.require("channel", subj)?;
                let c_ver = c.get("version").and_then(Value::as_i64).unwrap_or(1);
                let models: Vec<Value> = str_field(&remote, "models")
                    .unwrap_or("")
                    .split(',')
                    .filter(|s| !s.is_empty())
                    .map(|s| Value::String(s.to_string()))
                    .collect();
                let mut ch = Map::new();
                ch.insert(
                    "name".to_string(),
                    remote.get("name").cloned().unwrap_or(Value::Null),
                );
                ch.insert(
                    "baseUrl".to_string(),
                    remote.get("base_url").cloned().unwrap_or(Value::Null),
                );
                ch.insert("models".to_string(), Value::Array(models));
                ch.insert(
                    "enabled".to_string(),
                    json!(remote.get("status").and_then(Value::as_i64) == Some(1)),
                );
                update_resource(store, "channel", subj, c_ver, &ch)?;
            } else if target == "all-api-hub" {
                let a = store.require("account", subj)?;
                let sid = str_field(&a, "siteId").unwrap_or("").to_string();
                let s = store.require("site", &sid)?;
                let s_ver = s.get("version").and_then(Value::as_i64).unwrap_or(1);
                let mut s_ch = Map::new();
                s_ch.insert(
                    "name".to_string(),
                    remote.get("name").cloned().unwrap_or(Value::Null),
                );
                s_ch.insert(
                    "checkinUrl".to_string(),
                    remote
                        .get("checkinUrl")
                        .filter(|v| !v.is_null() && v.as_str() != Some(""))
                        .cloned()
                        .unwrap_or(Value::Null),
                );
                update_resource(store, "site", &sid, s_ver, &s_ch)?;

                let auto_exec = remote.get("automaticExecutionEnabled").filter(|v| !v.is_null());
                let dis = remote.get("disabled").filter(|v| !v.is_null());
                if auto_exec.is_some() || dis.is_some() {
                    let a_ver = a.get("version").and_then(Value::as_i64).unwrap_or(1);
                    let mut a_ch = Map::new();
                    if let Some(ae) = auto_exec {
                        a_ch.insert("checkinEnabled".to_string(), ae.clone());
                    }
                    if let Some(Value::Bool(d)) = dis {
                        a_ch.insert("enabled".to_string(), json!(!d));
                    }
                    update_resource(store, "account", subj, a_ver, &a_ch)?;
                }
            } else if target == "sillytavern" {
                let c = store.require("channel", subj)?;
                let c_ver = c.get("version").and_then(Value::as_i64).unwrap_or(1);
                let mut ch = Map::new();
                for k in ["name", "baseUrl", "protocol", "models", "order", "enabled"] {
                    if let Some(v) = remote.get(k) {
                        ch.insert(k.to_string(), v.clone());
                    }
                }
                update_resource(store, "channel", subj, c_ver, &ch)?;
            } else {
                return Err(Problem::new(400, "镜像不支持反向采用配置"));
            }

            let mut lm2 = link.as_object().cloned().unwrap_or_default();
            lm2.insert("snapshot".to_string(), remote);
            lm2.insert("state".to_string(), json!("applied"));
            lm2.insert("conflictSnapshot".to_string(), Value::Null);
            store.put("targetLink", Value::Object(lm2))?;

            let mut jm = j.as_object().cloned().unwrap_or_default();
            jm.insert("state".to_string(), json!("superseded"));
            store.put("delivery", Value::Object(jm))?;

            distribution_reconcile(store, Some(target))?;
            Ok(())
        })?;
    } else {
        let mut store = store_mutex.lock().unwrap();
        let snap = link
            .get("conflictSnapshot")
            .filter(|v| !v.is_null())
            .or_else(|| link.get("snapshot"))
            .cloned()
            .unwrap_or(Value::Null);
        let mut lm = link.as_object().cloned().unwrap_or_default();
        lm.insert("snapshot".to_string(), snap);
        lm.insert("state".to_string(), json!("adopted"));
        lm.insert("conflictSnapshot".to_string(), Value::Null);
        store.put("targetLink", Value::Object(lm))?;

        let mut jm = j.as_object().cloned().unwrap_or_default();
        jm.insert("state".to_string(), json!("pending"));
        jm.insert("force".to_string(), json!(true));
        jm.insert("retryAt".to_string(), Value::Null);
        store.put("delivery", Value::Object(jm))?;
    }
    Ok(json!({ "resolved": true }))
}

pub fn distribution_finish(store: &mut Store, id: &str, result: &Value) -> Result<Value, Problem> {
    let j = store.require("delivery", id)?;
    let target = str_field(&j, "target").unwrap_or("").to_string();
    let subj = str_field(&j, "subject").unwrap_or("").to_string();
    let link_id = format!("{target}:{subj}");
    let link = store.get("targetLink", &link_id).unwrap_or_else(|| {
        json!({
            "id": link_id,
            "target": target,
            "subject": subj,
        })
    });
    let state = non_empty_str(result, "state").unwrap_or("applied");

    if target == "newapi" && state == "applied" {
        let p_models: HashSet<String> = j
            .get("payload")
            .map(|p| string_vec(p.get("models")))
            .unwrap_or_default()
            .into_iter()
            .collect();
        for o in store.list("offering") {
            if str_field(&o, "channelId") == Some(subj.as_str())
                && non_empty_str(&o, "modelId").is_some_and(|m| p_models.contains(m))
                && matches!(
                    o.get("apply").and_then(|a| str_field(a, "state")),
                    Some("pending_sync" | "distributed")
                )
            {
                let mut om = o.as_object().cloned().unwrap_or_default();
                om.insert(
                    "apply".to_string(),
                    json!({
                        "state": "distributed",
                        "at": now_iso(),
                        "remoteId": result.get("remoteId"),
                    }),
                );
                store.put("offering", Value::Object(om))?;
            }
        }
    }

    let now_str = now_iso();
    let retry_at = if state == "waiting" {
        Value::String(ms_to_iso(Utc::now().timestamp_millis() + 3_600_000))
    } else {
        Value::Null
    };
    let mut jm = j.as_object().cloned().unwrap_or_default();
    jm.insert("state".to_string(), json!(state));
    jm.insert(
        "reason".to_string(),
        non_empty_str(result, "reason")
            .map(|s| Value::String(s.to_string()))
            .unwrap_or(Value::Null),
    );
    jm.insert(
        "appliedAt".to_string(),
        if state == "applied" {
            Value::String(now_str.clone())
        } else {
            Value::Null
        },
    );
    jm.insert("leaseUntil".to_string(), Value::Null);
    jm.insert("receipt".to_string(), result.clone());
    jm.insert("retryAt".to_string(), retry_at);
    let saved_j = store.put("delivery", Value::Object(jm))?;

    let mut lm = link.as_object().cloned().unwrap_or_default();
    lm.insert("state".to_string(), json!(state));
    if let Some(rid) = result.get("remoteId").filter(|v| !v.is_null()) {
        lm.insert("remoteId".to_string(), rid.clone());
    }
    if state == "applied" {
        lm.insert(
            "snapshot".to_string(),
            result.get("snapshot").cloned().unwrap_or(Value::Null),
        );
        if let Some(rev) = j.get("revision") {
            lm.insert("appliedRevision".to_string(), rev.clone());
        }
        lm.insert("appliedAt".to_string(), json!(now_str));
    } else if state == "waiting"
        && result.get("remoteId").is_some_and(|v| !v.is_null())
        && result.get("snapshot").is_some_and(|v| !v.is_null())
    {
        lm.insert(
            "snapshot".to_string(),
            result.get("snapshot").cloned().unwrap_or(Value::Null),
        );
        lm.insert("configuredAt".to_string(), json!(now_str));
    } else if state == "conflict" {
        lm.insert(
            "conflictSnapshot".to_string(),
            result.get("snapshot").cloned().unwrap_or(Value::Null),
        );
    }
    store.put("targetLink", Value::Object(lm))?;

    if state == "applied" {
        maint_pilot_applied(store, &saved_j)?;
    }

    Ok(json!({
        "acknowledged": true,
        "id": id,
        "state": state,
    }))
}

pub async fn distribution_apply_newapi(
    store_mutex: &Mutex<Store>,
    fetcher: &dyn Fetcher,
    allow_gateway_writes: bool,
    j: &Value,
) -> Result<Value, Problem> {
    gw_writable(allow_gateway_writes)?;
    let j_id = str_field(j, "id").unwrap_or("");
    let subj = str_field(j, "subject").unwrap_or("");
    let j_rev = str_field(j, "revision").unwrap_or("");

    let (source, p, c, link, bootstrap, should_enable) = {
        let store = store_mutex.lock().unwrap();
        let entries = distribution_entries(&store, "newapi")?;
        if let Some((_, cur_payload)) = entries.into_iter().find(|(s, _)| s == subj) {
            if digest(&cur_payload) != j_rev {
                return Ok(json!({ "state": "superseded", "reason": "中心配置已更新" }));
            }
        }
        let t = distribution_config(&store, "newapi")?;
        let source = target_source(&store, &t)?;
        let p = j.get("payload").cloned().unwrap_or_else(|| json!({}));
        let c = store.require("channel", subj)?;
        let link = store.get("targetLink", &format!("newapi:{subj}"));
        let bootstrap = is_bootstrap_channel(&c);
        let p_en = p.get("enabled").and_then(Value::as_bool) == Some(true);
        let r_avail = p
            .get("routing")
            .and_then(|r| r.get("available"))
            .and_then(Value::as_bool)
            != Some(false);
        let should_enable = p_en && r_avail && !bootstrap;

        if tags_of(&c).iter().any(|tg| tg == "client_restricted")
            && c.get("nativePassthrough").and_then(Value::as_bool) != Some(true)
            && should_enable
        {
            return Err(Problem::new(409, "等待指定客户端验证 New API 透传"));
        }
        let p_models = string_vec(p.get("models"));
        if should_enable && (non_empty_str(&p, "credentialId").is_none() || p_models.is_empty()) {
            return Err(Problem::new(409, "等待补 key 或选定模型"));
        }
        if bootstrap && non_empty_str(&p, "credentialId").is_none() {
            return Err(Problem::new(409, "等待补 key"));
        }

        let p_conn = p.get("connectionVersion").and_then(Value::as_i64).unwrap_or(1);
        let approved_conn = link
            .as_ref()
            .and_then(|l| l.get("approvedConnectionVersion"))
            .and_then(Value::as_i64);
        let approved_models: HashSet<String> = link
            .as_ref()
            .map(|l| string_vec(l.get("approvedModels")))
            .unwrap_or_default()
            .into_iter()
            .collect();
        let offerings = store.list("offering");
        let unverified: Vec<String> = p_models
            .into_iter()
            .filter(|m| {
                let is_approved = approved_conn == Some(p_conn) && approved_models.contains(m);
                let is_ver = offerings.iter().any(|o| {
                    str_field(o, "channelId") == Some(subj)
                        && str_field(o, "modelId") == Some(m.as_str())
                        && verified(o, &c)
                });
                !is_approved && !is_ver
            })
            .collect();
        if should_enable && !unverified.is_empty() {
            return Err(Problem::new(
                409,
                format!("等待模型任务验证：{}", unverified.join("、")),
            ));
        }
        (source, p, c, link, bootstrap, should_enable)
    };

    let tag = format!("arc-managed-{subj}");
    let mut remote: Option<Value> = match link.as_ref().and_then(|l| l.get("remoteId")).filter(|v| !v.is_null()) {
        Some(rid) => {
            let rid_str = val_id_str(Some(rid));
            Some(
                source_request(
                    store_mutex,
                    fetcher,
                    &source,
                    &format!("/api/channel/{rid_str}"),
                    "GET",
                    None,
                )
                .await?,
            )
        }
        None => find_by_tag(store_mutex, fetcher, &source, &tag).await?,
    };

    let p_en = p.get("enabled").and_then(Value::as_bool) == Some(true);
    if remote.is_none() && !should_enable && !bootstrap {
        if p_en {
            let rsn = p
                .get("routing")
                .map(|r| string_vec(r.get("reasons")).join("、"))
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "权益尚不可用".to_string());
            return Err(Problem::new(409, rsn));
        }
        return Ok(json!({ "remoteId": null, "snapshot": null }));
    }

    let mut mapping: Map<String, Value> = Map::new();
    if let Some(mm_str) = remote.as_ref().and_then(|r| non_empty_str(r, "model_mapping")) {
        match serde_json::from_str::<Value>(mm_str) {
            Ok(Value::Object(m)) => mapping = m,
            _ => {
                return Err(Problem::new(
                    409,
                    "New API 模型映射格式无效，无法同步生图别名",
                ))
            }
        }
    }

    let prev_models: HashSet<String> = link
        .as_ref()
        .and_then(|l| l.get("snapshot"))
        .and_then(|s| str_field(s, "models"))
        .unwrap_or("")
        .split(',')
        .filter(|s| !s.is_empty())
        .map(String::from)
        .collect();
    let p_models = string_vec(p.get("models"));
    for alias in ["gpt", "gemini", "grok"] {
        if prev_models.contains(alias) && !p_models.iter().any(|m| m == alias) {
            mapping.shift_remove(alias);
        }
    }
    let p_img_aliases = p.get("imageAliases").and_then(Value::as_object);
    if let Some(ia) = p_img_aliases {
        for (k, v) in ia {
            mapping.insert(k.clone(), v.clone());
        }
    }

    let mut all_models = p_models.clone();
    if let Some(ia) = p_img_aliases {
        for k in ia.keys() {
            if !all_models.contains(k) {
                all_models.push(k.clone());
            }
        }
    }
    let models_joined = all_models.join(",");
    let mapping_str = if mapping.is_empty() {
        String::new()
    } else {
        serde_json::to_string(&Value::Object(mapping)).unwrap_or_default()
    };

    let p_hdr_vals = p
        .get("headerValues")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let hdr_override = if str_field(&c, "headersManagedBy") == Some("manual")
        || non_empty_str(&c, "credentialHeadersId").is_some()
        || !p_hdr_vals.is_empty()
    {
        header_override(&p_hdr_vals)
    } else {
        remote
            .as_ref()
            .and_then(|r| str_field(r, "header_override"))
            .unwrap_or("")
            .to_string()
    };

    let desired_status = if should_enable { 1i64 } else { 2i64 };
    let ch_ty = channel_type(str_field(&p, "protocol"), remote.as_ref());

    let mut desired = Map::new();
    desired.insert(
        "name".to_string(),
        p.get("name").cloned().unwrap_or(Value::Null),
    );
    desired.insert(
        "base_url".to_string(),
        p.get("baseUrl").cloned().unwrap_or_else(|| json!("")),
    );
    desired.insert("models".to_string(), json!(models_joined));
    desired.insert("model_mapping".to_string(), json!(mapping_str));
    desired.insert("status".to_string(), json!(desired_status));
    if let Some(rt) = p.get("routing") {
        if let Some(pr) = rt.get("priority").filter(|v| !v.is_null()) {
            desired.insert("priority".to_string(), pr.clone());
            if let Some(wt) = rt.get("weight").filter(|v| !v.is_null()) {
                desired.insert("weight".to_string(), wt.clone());
            }
        }
    }
    desired.insert("auto_ban".to_string(), json!(0));
    desired.insert("header_override".to_string(), json!(hdr_override));
    desired.insert("type".to_string(), json!(ch_ty));

    let write_map: Map<String, Value> = if should_enable || bootstrap {
        desired.clone()
    } else {
        let mut wm = Map::new();
        wm.insert("status".to_string(), json!(2));
        let has_alias_change = p_img_aliases.is_some_and(|m| !m.is_empty())
            || ["gpt", "gemini", "grok"]
                .iter()
                .any(|a| prev_models.contains(*a));
        if has_alias_change {
            wm.insert("models".to_string(), json!(models_joined));
            wm.insert("model_mapping".to_string(), json!(mapping_str));
        }
        wm
    };

    if let Some(ref rem) = remote {
        if let Some(link_snap) = link
            .as_ref()
            .and_then(|l| l.get("snapshot"))
            .filter(|v| !v.is_null())
        {
            let j_force = j.get("force").and_then(Value::as_bool) == Some(true);
            let rem_owned = owned_remote(rem);
            let rem_dig = digest(&rem_owned);
            let exp_match = j
                .get("expectedSnapshot")
                .filter(|v| !v.is_null())
                .is_some_and(|es| rem_dig == digest(es));
            if !j_force && rem_dig != digest(link_snap) && !exp_match {
                let mut store = store_mutex.lock().unwrap();
                let mut lm = link
                    .as_ref()
                    .and_then(|l| l.as_object().cloned())
                    .unwrap_or_default();
                if let Some(rid) = rem.get("id") {
                    lm.insert("remoteId".to_string(), rid.clone());
                }
                lm.insert("conflictSnapshot".to_string(), rem_owned);
                lm.insert("state".to_string(), json!("conflict"));
                store.put("targetLink", Value::Object(lm))?;
                return Err(Problem::with_code(
                    409,
                    "New API 托管字段已被外部修改",
                    None,
                    "target_conflict",
                ));
            }
        }
    }

    {
        let mut merged_for_exp = remote
            .as_ref()
            .and_then(|r| r.as_object().cloned())
            .unwrap_or_default();
        for (k, v) in &write_map {
            merged_for_exp.insert(k.clone(), v.clone());
        }
        let exp_snap = owned_remote(&Value::Object(merged_for_exp));
        let mut store = store_mutex.lock().unwrap();
        let cur_j = store.require("delivery", j_id)?;
        let mut jm = cur_j.as_object().cloned().unwrap_or_default();
        jm.insert("expectedSnapshot".to_string(), exp_snap);
        store.put("delivery", Value::Object(jm))?;
    }

    let val_str_cmp = |v: Option<&Value>| -> String {
        match v {
            None | Some(Value::Null) => String::new(),
            Some(Value::String(s)) => s.clone(),
            Some(other) => other.to_string(),
        }
    };

    if let Some(ref rem) = remote {
        let needs_put = write_map.iter().any(|(k, v)| {
            k != "auto_ban" && val_str_cmp(rem.get(k)) != val_str_cmp(Some(v))
        });
        if needs_put {
            let mut put_body = write_map.clone();
            if let Some(rid) = rem.get("id") {
                put_body.insert("id".to_string(), rid.clone());
            }
            source_configure_channel(store_mutex, fetcher, &source, &Value::Object(put_body))
                .await?;
        }
        if rem.get("status").and_then(Value::as_i64) != Some(desired_status) {
            let rid_str = val_id_str(rem.get("id"));
            source_request(
                store_mutex,
                fetcher,
                &source,
                &format!("/api/channel/{rid_str}/status"),
                "POST",
                Some(&json!({ "status": desired_status })),
            )
            .await?;
        }
    } else {
        let revealed_key = {
            let mut store = store_mutex.lock().unwrap();
            let cur_j = store.require("delivery", j_id)?;
            if cur_j.get("creationPending").and_then(Value::as_bool) == Some(true) {
                return Err(Problem::new(
                    409,
                    "上次创建尚未确认，按稳定标识继续回读，避免重复渠道",
                ));
            }
            let mut jm = cur_j.as_object().cloned().unwrap_or_default();
            jm.insert("creationPending".to_string(), json!(true));
            store.put("delivery", Value::Object(jm))?;
            match non_empty_str(&p, "credentialId") {
                Some(cid) => store.reveal(cid)?,
                None => None,
            }
        };

        let mut ch_body = Map::new();
        ch_body.insert("priority".to_string(), json!(0));
        ch_body.insert("weight".to_string(), json!(100));
        for (k, v) in &desired {
            ch_body.insert(k.clone(), v.clone());
        }
        ch_body.insert(
            "key".to_string(),
            revealed_key.map(Value::String).unwrap_or(Value::Null),
        );
        ch_body.insert("group".to_string(), json!("default"));
        ch_body.insert("tag".to_string(), json!(tag));
        if let Some(pt) = passthrough_setting(&c) {
            ch_body.insert("setting".to_string(), json!(pt));
        }
        source_request(
            store_mutex,
            fetcher,
            &source,
            "/api/channel/",
            "POST",
            Some(&json!({
                "mode": "single",
                "channel": Value::Object(ch_body),
            })),
        )
        .await?;
        remote = find_by_tag(store_mutex, fetcher, &source, &tag).await?;
        if remote.is_none() {
            return Err(Problem::new(502, "创建后尚未回读到渠道"));
        }
    }

    let rem = remote.unwrap();
    let rem_id_val = rem.get("id").cloned().unwrap_or(Value::Null);
    let rem_id_str = val_id_str(Some(&rem_id_val));

    if p_en
        && link.as_ref().and_then(|l| l.get("credentialFingerprint"))
            != p.get("credentialFingerprint")
    {
        if let Some(cid) = non_empty_str(&p, "credentialId") {
            let key_opt = {
                let store = store_mutex.lock().unwrap();
                store.reveal(cid)?
            };
            source_configure_channel(
                store_mutex,
                fetcher,
                &source,
                &json!({
                    "id": rem_id_val,
                    "key": key_opt,
                }),
            )
            .await?;
        }
    }

    let after = source_request(
        store_mutex,
        fetcher,
        &source,
        &format!("/api/channel/{rem_id_str}"),
        "GET",
        None,
    )
    .await?;
    let after_owned = owned_remote(&after);

    let readback_mismatch = write_map.iter().any(|(k, v)| {
        if k == "auto_ban" {
            return false;
        }
        let expected_str = if k == "models" {
            let mut parts: Vec<&str> = v
                .as_str()
                .unwrap_or("")
                .split(',')
                .filter(|s| !s.is_empty())
                .collect();
            parts.sort_unstable();
            parts.join(",")
        } else {
            val_str_cmp(Some(v))
        };
        expected_str != val_str_cmp(after_owned.get(k))
    });
    if readback_mismatch {
        return Err(Problem::new(502, "New API 写入后回读不一致"));
    }

    {
        let mut store = store_mutex.lock().unwrap();
        let mut lm = link
            .as_ref()
            .and_then(|l| l.as_object().cloned())
            .unwrap_or_default();
        lm.insert("id".to_string(), json!(format!("newapi:{subj}")));
        lm.insert("target".to_string(), json!("newapi"));
        lm.insert("subject".to_string(), json!(subj));
        lm.insert(
            "credentialFingerprint".to_string(),
            p.get("credentialFingerprint").cloned().unwrap_or(Value::Null),
        );
        store.put("targetLink", Value::Object(lm))?;

        let cur_c = store.require("channel", subj)?;
        let mut cm = cur_c.as_object().cloned().unwrap_or_default();
        cm.insert(
            "gateway".to_string(),
            json!({
                "sourceId": source.get("id"),
                "channelId": after.get("id"),
            }),
        );
        cm.insert("apply".to_string(), json!("synced"));
        store.put("channel", Value::Object(cm))?;

        let p_models_set: HashSet<String> = string_vec(p.get("models")).into_iter().collect();
        for o in store.list("offering") {
            if str_field(&o, "channelId") == Some(subj)
                && o.get("apply").and_then(|a| str_field(a, "state")) == Some("pending_sync")
                && non_empty_str(&o, "modelId").is_some_and(|m| p_models_set.contains(m))
            {
                let mut om = o.as_object().cloned().unwrap_or_default();
                om.insert(
                    "productionGateway".to_string(),
                    json!({
                        "sourceId": source.get("id"),
                        "channelId": after.get("id"),
                    }),
                );
                om.insert(
                    "apply".to_string(),
                    json!({
                        "state": "distributed",
                        "at": now_iso(),
                    }),
                );
                store.put("offering", Value::Object(om))?;
            }
        }
    }

    if bootstrap {
        Ok(json!({
            "remoteId": after.get("id"),
            "snapshot": after_owned,
            "state": "waiting",
            "reason": "New API 已建档，等待选定模型",
        }))
    } else {
        let rsn = if !should_enable && p_en {
            p.get("routing")
                .map(|r| string_vec(r.get("reasons")).join("、"))
                .filter(|s| !s.is_empty())
                .map(Value::String)
                .unwrap_or(Value::Null)
        } else {
            Value::Null
        };
        Ok(json!({
            "remoteId": after.get("id"),
            "snapshot": after_owned,
            "reason": rsn,
        }))
    }
}

pub async fn distribution_tick(
    store_mutex: &Mutex<Store>,
    fetcher: &dyn Fetcher,
    allow_gateway_writes: bool,
    running: &AtomicBool,
    last_tick_ms: &AtomicI64,
) -> Result<(), Problem> {
    if running
        .compare_exchange(false, true, AtomicOrdering::SeqCst, AtomicOrdering::SeqCst)
        .is_err()
    {
        return Ok(());
    }
    struct Guard<'a>(&'a AtomicBool);
    impl Drop for Guard<'_> {
        fn drop(&mut self) {
            self.0.store(false, AtomicOrdering::SeqCst);
        }
    }
    let _guard = Guard(running);

    let now_ms = Utc::now().timestamp_millis();
    let prev_ms = last_tick_ms.load(AtomicOrdering::SeqCst);
    if prev_ms > 0 && now_ms - prev_ms < 5_000 {
        return Ok(());
    }
    last_tick_ms.store(now_ms, AtomicOrdering::SeqCst);

    let picked = {
        let mut store = store_mutex.lock().unwrap();
        distribution_reconcile(&mut store, None)?;
        let candidate = store.list("delivery").into_iter().find(|j| {
            let st = str_field(j, "state").unwrap_or("");
            let tgt = str_field(j, "target").unwrap_or("");
            if !matches!(st, "pending" | "failed" | "waiting" | "running")
                || !matches!(tgt, "newapi" | "notion")
            {
                return false;
            }
            let enabled = distribution_config(&store, tgt)
                .map(|c| c.get("enabled").and_then(Value::as_bool) == Some(true))
                .unwrap_or(false);
            if !enabled {
                return false;
            }
            let retry_ok = non_empty_str(j, "retryAt")
                .and_then(parse_iso_ms)
                .is_none_or(|ms| ms <= now_ms);
            let lease_ok = non_empty_str(j, "leaseUntil")
                .and_then(parse_iso_ms)
                .is_none_or(|ms| ms <= now_ms);
            retry_ok && lease_ok
        });
        let Some(j) = candidate else {
            return Ok(());
        };
        let attempts = j.get("attempts").and_then(Value::as_i64).unwrap_or(0);
        let mut jm = j.as_object().cloned().unwrap_or_default();
        jm.insert("state".to_string(), json!("running"));
        jm.insert("leaseUntil".to_string(), json!(ms_to_iso(now_ms + 120_000)));
        jm.insert("attempts".to_string(), json!(attempts + 1));
        let running_j = store.put("delivery", Value::Object(jm))?;
        let notion_cfg = if str_field(&running_j, "target") == Some("notion") {
            Some(distribution_config(&store, "notion")?)
        } else {
            None
        };
        (running_j, attempts, notion_cfg)
    };

    let (running_j, prev_attempts, notion_cfg) = picked;
    let j_id = str_field(&running_j, "id").unwrap_or("").to_string();
    let res = if let Some(ncfg) = notion_cfg {
        notion_apply(store_mutex, fetcher, &ncfg, &running_j).await
    } else {
        distribution_apply_newapi(store_mutex, fetcher, allow_gateway_writes, &running_j).await
    };

    let mut store = store_mutex.lock().unwrap();
    match res {
        Ok(val) => {
            distribution_finish(&mut store, &j_id, &val)?;
        }
        Err(e) => {
            let state = if e.code == "target_conflict" {
                "conflict"
            } else if e.status == 409 {
                "waiting"
            } else {
                "failed"
            };
            let exp = prev_attempts.clamp(0, 6) as u32;
            let backoff_sec = (60i64 * (1i64 << exp)).min(3600);
            let retry_at = ms_to_iso(Utc::now().timestamp_millis() + backoff_sec * 1000);
            let cur_j = store.require("delivery", &j_id)?;
            let mut jm = cur_j.as_object().cloned().unwrap_or_default();
            jm.insert("state".to_string(), json!(state));
            jm.insert("reason".to_string(), json!(e.formatted_message()));
            jm.insert("retryAt".to_string(), json!(retry_at));
            jm.insert("leaseUntil".to_string(), Value::Null);
            store.put("delivery", Value::Object(jm))?;
        }
    }
    Ok(())
}

pub fn distribution_claim(store: &mut Store, auth: &AuthContext) -> Result<Value, Problem> {
    let target = auth.scope_str("target").unwrap_or("");
    if auth.role != "connector"
        || !matches!(target, "all-api-hub" | "chrome-bookmarks" | "sillytavern")
    {
        return Err(Problem::new(403, "需要绑定目标的独立执行凭据"));
    }
    let t = distribution_config(store, target)?;
    let expected_src = non_empty_str(&t, "sourceId").unwrap_or(if target == "chrome-bookmarks" {
        "all-api-hub"
    } else {
        target
    });
    if auth.scope_str("sourceId") != Some(expected_src) {
        return Err(Problem::new(403, "执行凭据与目标不匹配"));
    }
    if t.get("enabled").and_then(Value::as_bool) != Some(true) {
        return Ok(json!({ "items": [] }));
    }
    distribution_reconcile(store, Some(target))?;

    let now_ms = Utc::now().timestamp_millis();
    let allowed_cids: HashSet<String> = auth.scope_channel_ids().into_iter().collect();
    let all_deliveries = store.list("delivery");
    let jobs: Vec<Value> = all_deliveries
        .iter()
        .filter(|j| {
            str_field(j, "target") == Some(target)
                && matches!(
                    str_field(j, "state"),
                    Some("pending" | "failed" | "waiting" | "running")
                )
                && non_empty_str(j, "retryAt")
                    .and_then(parse_iso_ms)
                    .is_none_or(|ms| ms <= now_ms)
                && non_empty_str(j, "leaseUntil")
                    .and_then(parse_iso_ms)
                    .is_none_or(|ms| ms <= now_ms)
                && (allowed_cids.is_empty()
                    || non_empty_str(j, "subject").is_some_and(|s| allowed_cids.contains(s)))
        })
        .take(20)
        .cloned()
        .collect();

    let mut items = Vec::new();
    for j in jobs {
        let j_id = str_field(&j, "id").unwrap_or("").to_string();
        let subj = str_field(&j, "subject").unwrap_or("").to_string();
        let lease = Uuid::new_v4().to_string();
        let mut jm = j.as_object().cloned().unwrap_or_default();
        jm.insert("state".to_string(), json!("running"));
        jm.insert("lease".to_string(), json!(lease));
        jm.insert("leaseUntil".to_string(), json!(ms_to_iso(now_ms + 120_000)));
        store.put("delivery", Value::Object(jm))?;

        let link = store.get("targetLink", &format!("{target}:{subj}"));
        let raw_p = j.get("payload").cloned().unwrap_or_else(|| json!({}));
        let mut p_clean = raw_p.as_object().cloned().unwrap_or_default();
        p_clean.shift_remove("headerValues");
        let mut payload = public_value(&Value::Object(p_clean))
            .as_object()
            .cloned()
            .unwrap_or_default();

        if target == "sillytavern" {
            let cred = match non_empty_str(&raw_p, "credentialId") {
                Some(cid) => store.reveal(cid)?,
                None => None,
            };
            payload.insert(
                "credential".to_string(),
                cred.map(Value::String).unwrap_or(Value::Null),
            );
            payload.insert(
                "headers".to_string(),
                raw_p
                    .get("headerValues")
                    .cloned()
                    .unwrap_or_else(|| json!([])),
            );
            payload.insert("switchCurrent".to_string(), json!(false));
            payload.insert(
                "nativeCredentialReference".to_string(),
                raw_p
                    .get("nativeCredentialRef")
                    .cloned()
                    .unwrap_or(Value::Null),
            );

            let old_newapi = store.get("targetLink", &format!("newapi:{subj}"));
            let p_en = raw_p.get("enabled").and_then(Value::as_bool) == Some(true);
            let has_old_rem = old_newapi
                .as_ref()
                .and_then(|l| l.get("remoteId"))
                .is_some_and(|v| !v.is_null());
            if p_en && has_old_rem {
                let pending_disable = all_deliveries.iter().any(|d| {
                    str_field(d, "target") == Some("newapi")
                        && str_field(d, "subject") == Some(subj.as_str())
                        && !matches!(str_field(d, "state"), Some("applied" | "superseded"))
                });
                if pending_disable {
                    let cur_j = store.require("delivery", &j_id)?;
                    let mut wait_jm = cur_j.as_object().cloned().unwrap_or_default();
                    wait_jm.insert("state".to_string(), json!("waiting"));
                    wait_jm.insert("leaseUntil".to_string(), Value::Null);
                    wait_jm.insert("retryAt".to_string(), json!(ms_to_iso(now_ms + 60_000)));
                    wait_jm.insert("reason".to_string(), json!("等待停用 New API 入口"));
                    store.put("delivery", Value::Object(wait_jm))?;
                    continue;
                }
            }
        }

        let expected = link
            .as_ref()
            .and_then(|l| l.get("snapshot"))
            .map(public_value)
            .unwrap_or(Value::Null);
        let root_id = non_empty_str(&t, "rootId")
            .map(|s| Value::String(s.to_string()))
            .unwrap_or(Value::Null);

        items.push(json!({
            "id": j_id,
            "lease": lease,
            "subject": subj,
            "revision": j.get("revision"),
            "payload": Value::Object(payload),
            "expected": expected,
            "force": j.get("force").and_then(Value::as_bool) == Some(true),
            "rootId": root_id,
        }));
    }
    Ok(json!({ "items": items }))
}

pub fn distribution_acknowledge(
    store: &mut Store,
    auth: &AuthContext,
    input: &Value,
) -> Result<Value, Problem> {
    let j_id = str_field(input, "id").unwrap_or("");
    let j = store.require("delivery", j_id)?;
    let target = str_field(&j, "target").unwrap_or("");
    let subj = str_field(&j, "subject").unwrap_or("");
    let t = distribution_config(store, target)?;
    let expected_src = non_empty_str(&t, "sourceId").unwrap_or(if target == "chrome-bookmarks" {
        "all-api-hub"
    } else {
        target
    });
    let allowed_cids = auth.scope_channel_ids();
    if auth.role != "connector"
        || auth.scope_str("target") != Some(target)
        || auth.scope_str("sourceId") != Some(expected_src)
        || (!allowed_cids.is_empty() && !allowed_cids.iter().any(|c| c == subj))
    {
        return Err(Problem::new(403, "无权回执该任务"));
    }

    let j_state = str_field(&j, "state").unwrap_or("");
    let j_lease = str_field(&j, "lease");
    let in_lease = str_field(input, "lease");
    if matches!(j_state, "applied" | "waiting" | "failed" | "conflict") && j_lease == in_lease {
        return Ok(json!({
            "acknowledged": true,
            "id": j_id,
            "state": j_state,
        }));
    }
    if in_lease != j_lease || j_state != "running" {
        return Err(Problem::new(409, "任务租约已变化，请重新领取"));
    }

    let mut fin = input.as_object().cloned().unwrap_or_default();
    if let Some(rsn) = non_empty_str(input, "reason") {
        fin.insert("reason".to_string(), json!(redact_error_text(rsn)));
    }
    if let Some(snap) = input.get("snapshot") {
        fin.insert("snapshot".to_string(), without_secrets(snap));
    }
    distribution_finish(store, j_id, &Value::Object(fin))
}

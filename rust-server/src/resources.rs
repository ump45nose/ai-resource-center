use crate::canonical::{json_num, locale_cmp, now_iso, parse_iso_ms, sha256_hex};
use crate::channel_rules::{
    applications_of, archive_label, archive_of, capabilities_of, gateway_block, is_internal,
    is_removed, is_truthy, legacy_tags, non_empty_str, probe_block, str_field, string_vec,
    tags_of, task_block, usage_of, validate_tags, ARCHIVE_ENTRIES, USAGE_ENTRIES,
};
use crate::domain::{canonical_api, day_key, normalize_url, valid_business_date};
use crate::errors::{public_value, Problem};
use crate::policy_health::{
    archive_depleted_accounts, automatic_checkin, confirmed_checkin, entitlement,
    link_checkin_accounts, maintenance_status, verified,
};
use crate::store::Store;
use crate::upstream;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use chrono::{DateTime, Duration, SecondsFormat, Utc};
use regex_lite::Regex;
use rusqlite::params;
use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet};
use std::sync::OnceLock;
use uuid::Uuid;

pub fn paginate(rows: Vec<Value>, cursor: Option<&str>, limit: Option<i64>) -> Result<Value, Problem> {
    let offset: i64 = cursor
        .unwrap_or("0")
        .parse()
        .map_err(|_| Problem::new(400, "分页参数不合法"))?;
    let size = limit.unwrap_or(50);
    if offset < 0 || !(1..=200).contains(&size) {
        return Err(Problem::new(400, "分页参数不合法"));
    }
    let start = (offset as usize).min(rows.len());
    let end = (start + size as usize).min(rows.len());
    let items = rows[start..end].to_vec();
    let next_cursor = if (offset as usize) + (size as usize) < rows.len() {
        Value::String((offset + size).to_string())
    } else {
        Value::Null
    };
    Ok(json!({
        "items": items,
        "nextCursor": next_cursor,
    }))
}

pub fn eligible(store: &Store, c: &Value, media: bool) -> bool {
    probe_block(store, c, None).is_none()
        && (media || capabilities_of(c).iter().any(|cap| cap == "text"))
}

fn purpose_of(c: &Value) -> &str {
    non_empty_str(c, "category").unwrap_or("general")
}

#[derive(Clone)]
pub struct CompactScan {
    pub scanned_at: String,
    pub website_status: Option<String>,
    pub metric_count: usize,
    pub catalogs: HashMap<String, (String, Vec<String>)>,
}

pub struct Snapshot {
    pub sites: Vec<Value>,
    pub accounts: Vec<Value>,
    pub channels: Vec<Value>,
    pub offerings: Vec<Value>,
    pub evaluations: Vec<Value>,
    pub scans: Vec<CompactScan>,
    pub call_stats: HashMap<String, Value>,
    pub sync_jobs_by_channel: HashMap<String, Vec<Value>>,
}

impl Snapshot {
    pub fn load(store: &Store) -> Self {
        let sites = store.list("site");
        let accounts = store.list("account");
        let channels = store.list("channel");
        let offerings = store.list("offering");
        let evaluations = store.list("evaluation");

        // Stream modelScan rows into compact summaries instead of retaining 690 KB of raw metrics/endpoints.
        let mut scans = Vec::new();
        if let Ok(mut stmt) = store
            .db
            .prepare_cached("SELECT data FROM entities WHERE kind='modelScan' ORDER BY rowid")
        {
            if let Ok(rows) = stmt.query_map([], |r| r.get::<_, String>(0)) {
                for data_str in rows.flatten() {
                    if let Ok(val) = serde_json::from_str::<Value>(&data_str) {
                        let scanned_at = str_field(&val, "scannedAt").unwrap_or("").to_string();
                        let website_status = val
                            .get("website")
                            .and_then(|w| non_empty_str(w, "status"))
                            .map(String::from);
                        let metric_count = val
                            .get("metrics")
                            .and_then(Value::as_array)
                            .map(Vec::len)
                            .unwrap_or(0);
                        let mut catalogs = HashMap::new();
                        if let Some(arr) = val.get("channelCatalogs").and_then(Value::as_array) {
                            for item in arr {
                                if let Some(cid) = non_empty_str(item, "channelId") {
                                    let st = str_field(item, "status").unwrap_or("").to_string();
                                    let models = string_vec(item.get("models"));
                                    catalogs.insert(cid.to_string(), (st, models));
                                }
                            }
                        }
                        scans.push(CompactScan {
                            scanned_at,
                            website_status,
                            metric_count,
                            catalogs,
                        });
                    }
                }
            }
        }
        scans.sort_by(|a, b| b.scanned_at.cmp(&a.scanned_at));

        let mut call_stats = HashMap::new();
        if let Ok(mut stmt) = store.db.prepare_cached(
            "SELECT channel_id, count(*) total, sum(result='success') success, sum(result='failure') failure, max(occurred_at) lastAt FROM calls WHERE channel_id!='' GROUP BY channel_id",
        ) {
            if let Ok(rows) = stmt.query_map([], |r| {
                let cid: String = r.get(0)?;
                let total: i64 = r.get(1)?;
                let success: Option<i64> = r.get(2)?;
                let failure: Option<i64> = r.get(3)?;
                let last_at: Option<String> = r.get(4)?;
                Ok((
                    cid,
                    json!({
                        "total": total,
                        "success": success,
                        "failure": failure,
                        "lastAt": last_at,
                    }),
                ))
            }) {
                for (cid, stat) in rows.flatten() {
                    call_stats.insert(cid, stat);
                }
            }
        }

        let mut sync_jobs_by_channel: HashMap<String, Vec<Value>> = HashMap::new();
        for target in ["newapi", "sillytavern"] {
            for j in upstream::distribution_current_jobs(store, target) {
                if let Some(subj) = non_empty_str(&j, "subject") {
                    let mut cleaned = j.as_object().cloned().unwrap_or_default();
                    cleaned.shift_remove("payload");
                    cleaned.shift_remove("receipt");
                    sync_jobs_by_channel
                        .entry(subj.to_string())
                        .or_default()
                        .push(public_value(&Value::Object(cleaned)));
                }
            }
        }

        Self {
            sites,
            accounts,
            channels,
            offerings,
            evaluations,
            scans,
            call_stats,
            sync_jobs_by_channel,
        }
    }
}

pub fn scan_observation(c: &Value, snap: &Snapshot) -> Value {
    let cid = str_field(c, "id").unwrap_or("");
    for s in &snap.scans {
        if let Some((status, models)) = s.catalogs.get(cid) {
            return json!({
                "scannedAt": s.scanned_at,
                "catalogStatus": status,
                "catalogModels": models,
                "websiteStatus": s.website_status,
                "metricCount": s.metric_count,
            });
        }
    }
    Value::Null
}

pub fn historical_evaluations(
    store: &Store,
    channel_id: Option<&str>,
    model_id: Option<&str>,
    snap: Option<&Snapshot>,
) -> Vec<Value> {
    let owned;
    let list: &[Value] = match snap {
        Some(s) => &s.evaluations,
        None => {
            owned = store.list("evaluation");
            &owned
        }
    };
    list.iter()
        .filter(|e| {
            channel_id.is_none_or(|cid| str_field(e, "channelId") == Some(cid))
                && model_id.is_none_or(|mid| str_field(e, "model") == Some(mid))
        })
        .map(|e| {
            let mut m = Map::new();
            if let Some(v) = e.get("id") {
                m.insert("id".to_string(), v.clone());
            }
            if let Some(v) = e.get("channelId") {
                m.insert("channelId".to_string(), v.clone());
            }
            if let Some(v) = e.get("model") {
                m.insert("modelId".to_string(), v.clone());
            }
            if let Some(v) = e.get("client") {
                m.insert("client".to_string(), v.clone());
            }
            if let Some(v) = e.get("state") {
                m.insert("state".to_string(), v.clone());
            }
            if let Some(v) = e.get("startedAt").filter(|v| !v.is_null()).or_else(|| e.get("preparedAt"))
            {
                m.insert("startedAt".to_string(), v.clone());
            }
            if let Some(v) = e.get("endedAt") {
                m.insert("endedAt".to_string(), v.clone());
            }
            if let Some(v) = e.get("rating") {
                m.insert("rating".to_string(), v.clone());
            }
            if let Some(v) = e.get("records") {
                m.insert("records".to_string(), v.clone());
            }
            if let Some(pa) = e.get("piAudit").filter(|v| v.is_object()) {
                let mut pm = Map::new();
                for k in ["rounds", "complete", "svg", "seconds", "visualReviewed"] {
                    if let Some(v) = pa.get(k) {
                        pm.insert(k.to_string(), v.clone());
                    }
                }
                m.insert("piAudit".to_string(), Value::Object(pm));
            }
            if let Some(im) = e.get("image").filter(|v| v.is_object()) {
                let mut im_map = Map::new();
                for k in ["file", "width", "height"] {
                    if let Some(v) = im.get(k) {
                        im_map.insert(k.to_string(), v.clone());
                    }
                }
                m.insert("image".to_string(), Value::Object(im_map));
            }
            m.insert("origin".to_string(), json!("legacy"));
            m.insert("countsTowardCurrentGrade".to_string(), json!(false));
            Value::Object(m)
        })
        .collect()
}

fn known_models(c: &Value, scan: &Value, offerings: &[Value]) -> Vec<String> {
    let mut out = Vec::new();
    let mut push = |s: String| {
        if !out.contains(&s) {
            out.push(s);
        }
    };
    for m in string_vec(c.get("models")) {
        push(m);
    }
    if let Some(hub) = c.get("hubObservation") {
        if hub.get("present").and_then(Value::as_bool) != Some(false) {
            for m in string_vec(hub.get("models")) {
                push(m);
            }
        }
    }
    if let Some(src) = c.get("sourceObservation") {
        if src.get("present").and_then(Value::as_bool) != Some(false) {
            for m in string_vec(src.get("models")) {
                push(m);
            }
        }
    }
    if str_field(scan, "catalogStatus") == Some("ok") {
        for m in string_vec(scan.get("catalogModels")) {
            push(m);
        }
    }
    for o in offerings {
        if let Some(mid) = non_empty_str(o, "modelId") {
            push(mid.to_string());
        }
    }
    out
}

fn active_models(view: &Value) -> Vec<String> {
    let enabled = view.get("enabled").and_then(Value::as_bool).unwrap_or(false);
    let runtime_enabled = view.get("runtimeEnabled");
    if !enabled || runtime_enabled.and_then(Value::as_bool) == Some(false) {
        return Vec::new();
    }
    if view
        .get("synchronization")
        .and_then(Value::as_array)
        .is_some_and(|arr| {
            arr.iter().any(|s| {
                str_field(s, "target") == Some("newapi")
                    && str_field(s, "state") != Some("applied")
            })
        })
    {
        return Vec::new();
    }
    if view
        .get("archiveReasons")
        .and_then(Value::as_array)
        .is_some_and(|a| !a.is_empty())
    {
        return Vec::new();
    }
    if view
        .get("recovery")
        .and_then(|r| r.get("pending"))
        .and_then(Value::as_bool)
        == Some(true)
    {
        return Vec::new();
    }
    let mgmt_state = view
        .get("management")
        .and_then(|m| str_field(m, "state"))
        .unwrap_or("");
    if matches!(mgmt_state, "paused" | "closed" | "maintenance" | "removed") {
        return Vec::new();
    }
    if view
        .get("management")
        .and_then(|m| m.get("prohibited"))
        .and_then(Value::as_bool)
        == Some(true)
    {
        return Vec::new();
    }
    if str_field(view, "credentialStatus") == Some("missing") {
        return Vec::new();
    }
    let usage = str_field(view, "usage").unwrap_or("general");
    let rt_is_null = runtime_enabled.is_none_or(Value::is_null);
    let src_obs = view.get("sourceObservation");
    if usage != "rp"
        && rt_is_null
        && (src_obs
            .and_then(|s| s.get("present"))
            .and_then(Value::as_bool)
            == Some(false)
            || src_obs
                .and_then(|s| s.get("enabled"))
                .and_then(Value::as_bool)
                == Some(false))
    {
        return Vec::new();
    }

    let rt_true = runtime_enabled.and_then(Value::as_bool) == Some(true);
    let src_models: Option<HashSet<String>> = src_obs
        .filter(|s| !s.is_null())
        .map(|s| string_vec(s.get("models")).into_iter().collect());

    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for id in string_vec(view.get("models")) {
        if !seen.insert(id.clone()) {
            continue;
        }
        let ok = usage == "rp"
            || rt_true
            || match &src_models {
                None => true,
                Some(set) => set.contains(&id),
            };
        if ok {
            out.push(id);
        }
    }
    out
}

pub fn public_channel(store: &Store, c: &Value, snap: Option<&Snapshot>) -> Value {
    let owned_snap;
    let data = match snap {
        Some(s) => s,
        None => {
            owned_snap = Snapshot::load(store);
            &owned_snap
        }
    };
    let cid = str_field(c, "id").unwrap_or("");
    let site_id = str_field(c, "siteId").unwrap_or("");
    let blocked = probe_block(store, c, Some(&data.channels));
    let site_ref = data
        .sites
        .iter()
        .find(|s| str_field(s, "id") == Some(site_id));
    let archive_reasons = archive_of(c, site_ref);
    let mut recovery = maintenance_status(store, c, Some(blocked), Utc::now().timestamp_millis());
    if let Some(rm) = recovery.as_object_mut() {
        let pend = rm.get("pending").and_then(Value::as_bool).unwrap_or(false)
            || !archive_reasons.is_empty();
        rm.insert("pending".to_string(), json!(pend));
        let cur_reason = rm.get("reason").and_then(Value::as_str).unwrap_or("");
        if cur_reason.is_empty() && !archive_reasons.is_empty() {
            let joined = archive_reasons
                .iter()
                .filter_map(|r| archive_label(r))
                .collect::<Vec<_>>()
                .join("、");
            rm.insert("reason".to_string(), Value::String(joined));
        }
    }

    let stats = data.call_stats.get(cid).cloned().unwrap_or_else(|| {
        json!({
            "total": 0,
            "success": null,
            "failure": null,
            "lastAt": null,
        })
    });
    let verification: Vec<Value> = data
        .offerings
        .iter()
        .filter(|o| str_field(o, "channelId") == Some(cid))
        .map(public_value)
        .collect();
    let scan = scan_observation(c, data);
    let sync_status = data
        .sync_jobs_by_channel
        .get(cid)
        .cloned()
        .unwrap_or_default();
    let runtime_en = upstream::distribution_runtime_enabled(store, c);

    let cred_status = if str_field(c, "accessMode") == Some("web") {
        "not_required"
    } else if non_empty_str(c, "credentialId").is_some() {
        "present"
    } else if is_truthy(c.get("nativeCredentialRef")) {
        "native_only"
    } else if c
        .get("gateway")
        .is_some_and(|gw| !gw.is_null() && str_field(gw, "sourceId") != Some("cpa"))
    {
        "gateway_only"
    } else {
        "missing"
    };

    let mut view_map = match public_value(c) {
        Value::Object(m) => m,
        _ => Map::new(),
    };
    view_map.shift_remove("piAudit");
    view_map.shift_remove("nativeAudit");
    view_map.shift_remove("imageAudit");
    view_map.shift_remove("videoAudit");

    view_map.insert("synchronization".to_string(), Value::Array(sync_status));
    view_map.insert(
        "runtimeEnabled".to_string(),
        runtime_en.map(Value::Bool).unwrap_or(Value::Null),
    );
    view_map.insert("purpose".to_string(), json!(purpose_of(c)));
    view_map.insert("usage".to_string(), json!(usage_of(c)));
    view_map.insert("archiveReasons".to_string(), json!(archive_reasons));
    view_map.insert(
        "gatewayBlockedReason".to_string(),
        gateway_block(c)
            .map(|s| Value::String(s.to_string()))
            .unwrap_or(Value::Null),
    );
    view_map.insert("tags".to_string(), json!(tags_of(c)));
    view_map.insert("capabilities".to_string(), json!(capabilities_of(c)));
    view_map.insert("applications".to_string(), json!(applications_of(c)));
    view_map.insert("probeAllowed".to_string(), json!(blocked.is_none()));
    view_map.insert(
        "probeBlockedReason".to_string(),
        blocked
            .map(|s| Value::String(s.to_string()))
            .unwrap_or(Value::Null),
    );
    view_map.insert("recovery".to_string(), recovery);
    view_map.insert("credentialStatus".to_string(), json!(cred_status));
    view_map.insert(
        "credentialCheckState".to_string(),
        non_empty_str(c, "credentialState")
            .map(|s| Value::String(s.to_string()))
            .unwrap_or(Value::Null),
    );
    view_map.insert(
        "modelAvailability".to_string(),
        Value::Array(verification.clone()),
    );
    view_map.insert(
        "historicalEvaluations".to_string(),
        Value::Array(historical_evaluations(store, Some(cid), None, Some(data))),
    );
    view_map.insert("calls".to_string(), stats);
    view_map.insert("scan".to_string(), scan.clone());

    let view_val = Value::Object(view_map);
    let km = known_models(c, &scan, &verification);
    let am = active_models(&view_val);
    let mut final_map = view_val.as_object().cloned().unwrap_or_default();
    final_map.insert("knownModels".to_string(), json!(km));
    final_map.insert("activeModels".to_string(), json!(am));
    Value::Object(final_map)
}

pub fn reconcile_account_state(store: &mut Store, account_ids: &[String]) -> Result<Value, Problem> {
    store.transaction(|store| {
        let linked = link_checkin_accounts(store)?;
        let archived = archive_depleted_accounts(store, account_ids)?;
        if !linked.is_empty() || !archived.is_empty() {
            upstream::distribution_reconcile(store, None)?;
        }
        Ok(json!({
            "linked": linked,
            "archived": archived,
        }))
    })
}

pub fn ensure_site(store: &mut Store, input: &Value, source: &str) -> Result<Value, Problem> {
    let raw_url = non_empty_str(input, "websiteUrl")
        .or_else(|| non_empty_str(input, "url"))
        .ok_or_else(|| Problem::new(400, "站点需要 HTTP(S) 地址"))?;
    let url = normalize_url(raw_url).map_err(|_| Problem::new(400, "站点需要 HTTP(S) 地址"))?;
    let parsed = url::Url::parse(&url).map_err(|_| Problem::new(400, "站点需要 HTTP(S) 地址"))?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(Problem::new(400, "站点需要 HTTP(S) 地址"));
    }
    let target_origin = crate::domain::url_origin(&url);

    let sites: Vec<Value> = store
        .list("site")
        .into_iter()
        .filter(|s| {
            !is_truthy(s.get("mergedInto"))
                && (source != "manual" || s.get("removed").and_then(Value::as_bool) != Some(true))
        })
        .collect();

    let site_urls = |s: &Value| -> Vec<String> {
        let mut v = Vec::new();
        if let Some(u) = non_empty_str(s, "url") {
            v.push(u.to_string());
        }
        v.extend(string_vec(s.get("aliases")));
        v
    };

    let mut matches: Vec<Value> = sites
        .iter()
        .filter(|s| {
            site_urls(s)
                .iter()
                .any(|u| normalize_url(u).ok().as_deref() == Some(url.as_str()))
        })
        .cloned()
        .collect();

    if matches.is_empty() {
        matches = sites
            .iter()
            .filter(|s| {
                site_urls(s).iter().any(|u| {
                    (u.starts_with("http:") || u.starts_with("https:"))
                        && crate::domain::url_origin(u) == target_origin
                })
            })
            .cloned()
            .collect();
    }

    if matches.len() > 1 {
        return Err(Problem::new(409, "站点存在多个关联，请确认归属"));
    }

    if let Some(old) = matches.into_iter().next() {
        let old_aliases = string_vec(old.get("aliases"));
        let mut aliases = old_aliases.clone();
        if str_field(&old, "url") != Some(url.as_str()) && !aliases.contains(&url) {
            aliases.push(url.clone());
        }
        let old_sources = string_vec(old.get("sources"));
        let mut sources = old_sources.clone();
        if !sources.iter().any(|s| s == source) {
            sources.push(source.to_string());
        }
        if aliases.len() == old_aliases.len() && sources.len() == old_sources.len() {
            return Ok(old);
        }
        let old_ver = old.get("version").and_then(Value::as_i64).unwrap_or(1);
        let mut map = old.as_object().cloned().unwrap_or_default();
        map.insert("aliases".to_string(), json!(aliases));
        map.insert("sources".to_string(), json!(sources));
        map.insert("version".to_string(), json!(old_ver + 1));
        return store.put("site", Value::Object(map));
    }

    let default_host = match parsed.port() {
        Some(p) => format!("{}:{}", parsed.host_str().unwrap_or(""), p),
        None => parsed.host_str().unwrap_or("").to_string(),
    };
    let name = non_empty_str(input, "name").unwrap_or(&default_host);
    let mut new_site = Map::new();
    new_site.insert("id".to_string(), json!(Uuid::new_v4().to_string()));
    new_site.insert("name".to_string(), json!(name));
    new_site.insert("url".to_string(), json!(url));
    if let Some(chk) = input.get("checkinUrl") {
        new_site.insert("checkinUrl".to_string(), chk.clone());
    }
    new_site.insert(
        "aliases".to_string(),
        input
            .get("aliases")
            .filter(|v| v.is_array())
            .cloned()
            .unwrap_or_else(|| json!([])),
    );
    new_site.insert("sources".to_string(), json!([source]));
    new_site.insert(
        "pinned".to_string(),
        json!(input.get("pinned").and_then(Value::as_bool).unwrap_or(false)),
    );
    if let Some(note) = input.get("note") {
        new_site.insert("note".to_string(), note.clone());
    }
    store.put("site", Value::Object(new_site))
}

pub fn create_channel(store: &mut Store, input: &Value) -> Result<Value, Problem> {
    let site_id = non_empty_str(input, "siteId").unwrap_or("");
    let account_id = non_empty_str(input, "accountId").unwrap_or("");
    store.require("site", site_id)?;
    let account = store.require("account", account_id)?;
    if str_field(&account, "siteId") != Some(site_id) {
        return Err(Problem::new(400, "账号不属于该站点"));
    }

    let category = if let Some(u) = non_empty_str(input, "usage") {
        match u {
            "rp" => "rp",
            "image" | "video" => "media",
            _ => "general",
        }
    } else {
        non_empty_str(input, "purpose").unwrap_or("general")
    };

    let protocol = non_empty_str(input, "protocol").unwrap_or("OpenAI");
    let raw_base = non_empty_str(input, "baseUrl")
        .ok_or_else(|| Problem::new(400, "缺少调用地址"))?;
    let base_url =
        canonical_api(raw_base, protocol).map_err(|e| Problem::new(400, e))?;

    let mut probe_obj = input.as_object().cloned().unwrap_or_default();
    if !probe_obj.contains_key("category") {
        probe_obj.insert("category".to_string(), json!(category));
    }
    let probe_val = Value::Object(probe_obj);

    let raw_tags = match input.get("tags").and_then(Value::as_array) {
        Some(arr) => arr
            .iter()
            .filter_map(|v| v.as_str().map(String::from))
            .collect(),
        None => legacy_tags(&probe_val),
    };
    let tags = validate_tags(&raw_tags)?;
    let usage = usage_of(&probe_val);
    let caps = match input.get("capabilities").and_then(Value::as_array) {
        Some(arr) => arr
            .iter()
            .filter_map(|v| v.as_str().map(String::from))
            .collect(),
        None => capabilities_of(&probe_val),
    };

    let mut m = Map::new();
    m.insert("id".to_string(), json!(Uuid::new_v4().to_string()));
    m.insert("category".to_string(), json!(category));
    m.insert("curation".to_string(), json!({ "authority": "center" }));
    m.insert("protocol".to_string(), json!("OpenAI"));
    m.insert("authType".to_string(), json!("bearer"));
    m.insert("models".to_string(), json!([]));
    m.insert("headers".to_string(), json!([]));
    m.insert("bindings".to_string(), json!([]));
    m.insert("enabled".to_string(), json!(false));
    m.insert("mode".to_string(), json!("manual"));
    m.insert("priority".to_string(), json!(0));
    m.insert("weight".to_string(), json!(100));
    if let Some(in_map) = input.as_object() {
        for (k, v) in in_map {
            m.insert(k.clone(), v.clone());
        }
    }
    m.insert("baseUrl".to_string(), json!(base_url));
    m.insert("tags".to_string(), json!(tags));
    m.insert("usage".to_string(), json!(usage));
    m.insert("capabilities".to_string(), json!(caps));

    store.put("channel", Value::Object(m))
}

pub fn update_resource(
    store: &mut Store,
    kind: &str,
    id: &str,
    version: i64,
    raw_changes: &Map<String, Value>,
) -> Result<Value, Problem> {
    let saved = store.transaction(|store| {
        let old = store.require(kind, id)?;
        let old_ver = old.get("version").and_then(Value::as_i64).unwrap_or(1);
        if old_ver != version {
            return Err(Problem::version_conflict(
                "资料已被修改，请读取最新版本",
                old_ver,
            ));
        }
        let mut changes = raw_changes.clone();
        if matches!(kind, "site" | "channel") {
            let mut cur = old
                .get("curation")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            cur.insert("authority".to_string(), json!("center"));
            cur.insert("updatedAt".to_string(), json!(now_iso()));
            changes.insert("curation".to_string(), Value::Object(cur));
        }
        if kind == "account" {
            if let Some(Value::Object(b_patch)) = changes.get("benefit").cloned() {
                let mut merged_b = old
                    .get("benefit")
                    .and_then(Value::as_object)
                    .cloned()
                    .unwrap_or_default();
                for (k, v) in b_patch {
                    merged_b.insert(k, v);
                }
                changes.insert("benefit".to_string(), Value::Object(merged_b));
            }
            if let Some(exec_id) = non_empty_str(&old, "checkinAccountId") {
                if let Some(chk_en) = changes.get("checkinEnabled").cloned() {
                    let executor = store.require("account", exec_id)?;
                    let exec_ver = executor.get("version").and_then(Value::as_i64).unwrap_or(1);
                    let mut exec_ch = Map::new();
                    exec_ch.insert("checkinEnabled".to_string(), chk_en);
                    store.update("account", exec_id, exec_ver, &exec_ch)?;
                }
            }
        }
        if kind == "channel" {
            if let Some(Value::Object(m_patch)) = changes.get("management").cloned() {
                let mut merged_m = old
                    .get("management")
                    .and_then(Value::as_object)
                    .cloned()
                    .unwrap_or_default();
                for (k, v) in m_patch {
                    merged_m.insert(k, v);
                }
                changes.insert("management".to_string(), Value::Object(merged_m));
            }
            if changes.contains_key("headers") {
                changes.insert("headersManagedBy".to_string(), json!("manual"));
            }
            if let Some(t_val) = changes.get("tags").cloned() {
                let validated = validate_tags(&string_vec(Some(&t_val)))?;
                changes.insert("tags".to_string(), json!(validated));
                let mut hist = old
                    .get("tagHistory")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                hist.push(json!({
                    "tags": validated,
                    "source": "人工修改",
                    "at": now_iso(),
                }));
                changes.insert("tagHistory".to_string(), Value::Array(hist));
            }
            let next_acct_id = changes
                .get("accountId")
                .and_then(Value::as_str)
                .or_else(|| non_empty_str(&old, "accountId"))
                .unwrap_or("")
                .to_string();
            let account = store.require("account", &next_acct_id)?;

            let old_acct_id = non_empty_str(&old, "accountId").unwrap_or("");
            if changes
                .get("accountId")
                .and_then(Value::as_str)
                .is_some_and(|aid| !aid.is_empty() && aid != old_acct_id)
            {
                if let Some(old_cred) = non_empty_str(&old, "credentialId") {
                    let old_acct = store.require("account", old_acct_id)?;
                    let mut managed = old_acct
                        .get("managedCredentials")
                        .and_then(Value::as_array)
                        .cloned()
                        .unwrap_or_default();
                    managed.push(json!({
                        "id": Uuid::new_v4().to_string(),
                        "name": old.get("name"),
                        "credentialId": old_cred,
                    }));
                    let mut am = old_acct.as_object().cloned().unwrap_or_default();
                    am.insert("managedCredentials".to_string(), Value::Array(managed));
                    store.put("account", Value::Object(am))?;
                }
                let old_conn = old.get("connectionVersion").and_then(Value::as_i64).unwrap_or(1);
                changes.insert("credentialId".to_string(), Value::Null);
                changes.insert("nativeCredentialRef".to_string(), Value::Null);
                changes.insert("credentialHeadersId".to_string(), Value::Null);
                changes.insert("credentialState".to_string(), json!("missing_key"));
                changes.insert("connectionVersion".to_string(), json!(old_conn + 1));
            }

            let target_site_id = changes
                .get("siteId")
                .and_then(Value::as_str)
                .or_else(|| non_empty_str(&old, "siteId"))
                .unwrap_or("");
            if str_field(&account, "siteId") != Some(target_site_id) {
                return Err(Problem::new(400, "渠道账号不属于目标站点"));
            }

            let effective_proto = changes
                .get("protocol")
                .and_then(Value::as_str)
                .or_else(|| non_empty_str(&old, "protocol"))
                .unwrap_or("OpenAI")
                .to_string();
            if let Some(bu) = changes.get("baseUrl").and_then(Value::as_str).map(String::from) {
                let norm_bu = canonical_api(&bu, &effective_proto)
                    .map_err(|e| Problem::new(400, e))?;
                changes.insert("baseUrl".to_string(), json!(norm_bu));
            }

            let conn_changed = ["baseUrl", "protocol", "headers"].iter().any(|k| {
                let Some(new_v) = changes.get(*k) else {
                    return false;
                };
                let empty_arr = json!([]);
                let old_v = old.get(*k).unwrap_or_else(|| {
                    if *k == "headers" {
                        &empty_arr
                    } else {
                        &Value::Null
                    }
                });
                new_v != old_v
            });
            if conn_changed {
                let old_conn = old.get("connectionVersion").and_then(Value::as_i64).unwrap_or(1);
                changes.insert("connectionVersion".to_string(), json!(old_conn + 1));
                changes.insert("connectionChangedAt".to_string(), json!(now_iso()));
                for o in store.list("offering") {
                    if str_field(&o, "channelId") == Some(id) {
                        let mut om = o.as_object().cloned().unwrap_or_default();
                        om.insert("verification".to_string(), Value::Null);
                        store.put("offering", Value::Object(om))?;
                    }
                }
            }
        }

        if kind == "site" {
            if let Some(wu) = changes
                .shift_remove("websiteUrl")
                .and_then(|v| v.as_str().map(String::from))
            {
                let norm = normalize_url(&wu).map_err(|e| Problem::new(400, e))?;
                changes.insert("url".to_string(), json!(norm));
            }
        }

        if kind == "channel" {
            if let Some(purp) = changes
                .shift_remove("purpose")
                .and_then(|v| v.as_str().map(String::from))
            {
                changes.insert("category".to_string(), json!(purp));
                if !changes.contains_key("usage") {
                    let mut tmp = old.as_object().cloned().unwrap_or_default();
                    tmp.shift_remove("usage");
                    tmp.insert("category".to_string(), json!(purp));
                    let u = usage_of(&Value::Object(tmp));
                    changes.insert("usage".to_string(), json!(u));
                }
                if !changes.contains_key("tags") {
                    let client_v = changes
                        .get("client")
                        .or_else(|| old.get("client"))
                        .cloned()
                        .unwrap_or(Value::Null);
                    let mut combined = tags_of(&old);
                    for lt in legacy_tags(&json!({ "category": purp, "client": client_v })) {
                        combined.push(lt);
                    }
                    changes.insert("tags".to_string(), json!(validate_tags(&combined)?));
                }
            }
            if let Some(u) = changes.get("usage").and_then(Value::as_str) {
                let cat = match u {
                    "rp" => "rp",
                    "image" | "video" => "media",
                    _ => "general",
                };
                changes.insert("category".to_string(), json!(cat));
            }
            if let Some(mode_val) = changes.get("mode").and_then(Value::as_str).map(String::from) {
                let mut mgmt = old
                    .get("management")
                    .and_then(Value::as_object)
                    .cloned()
                    .unwrap_or_default();
                if let Some(Value::Object(cur_m)) = changes.get("management") {
                    for (k, v) in cur_m {
                        mgmt.insert(k.clone(), v.clone());
                    }
                }
                mgmt.insert("manualOnly".to_string(), json!(mode_val == "manual"));
                changes.insert("management".to_string(), Value::Object(mgmt));
            }
        }

        let saved = store.update(kind, id, version, &changes)?;
        if kind == "account" && changes.get("checkinEnabled").and_then(Value::as_bool) == Some(false)
        {
            reconcile_account_state(store, &[id.to_string()])?;
        }
        upstream::distribution_reconcile(store, None)?;
        Ok(saved)
    })?;

    if kind == "channel" {
        Ok(public_channel(store, &saved, None))
    } else {
        Ok(public_value(&saved))
    }
}

pub fn save_credential(
    store: &mut Store,
    id: &str,
    version: i64,
    key: &str,
) -> Result<Value, Problem> {
    let saved = store.transaction(|store| {
        let c = store.require("channel", id)?;
        let c_ver = c.get("version").and_then(Value::as_i64).unwrap_or(1);
        if c_ver != version {
            return Err(Problem::version_conflict(
                "渠道已更新，请读取最新版本",
                c_ver,
            ));
        }
        let cred_id = store.secret(key, None)?;
        let acct_id = str_field(&c, "accountId").unwrap_or("");
        let a = store.require("account", acct_id)?;
        let mut managed = a
            .get("managedCredentials")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let today_cn = Utc::now().format("%Y/%-m/%-d").to_string();
        let cname = str_field(&c, "name").unwrap_or("");
        managed.push(json!({
            "id": Uuid::new_v4().to_string(),
            "name": format!("{cname} · {today_cn}"),
            "credentialId": cred_id,
            "createdAt": now_iso(),
        }));
        let mut am = a.as_object().cloned().unwrap_or_default();
        am.insert("managedCredentials".to_string(), Value::Array(managed));
        store.put("account", Value::Object(am))?;

        for o in store.list("offering") {
            if str_field(&o, "channelId") == Some(id) {
                let mut om = o.as_object().cloned().unwrap_or_default();
                om.insert("verification".to_string(), Value::Null);
                store.put("offering", Value::Object(om))?;
            }
        }
        let old_conn = c.get("connectionVersion").and_then(Value::as_i64).unwrap_or(1);
        let mut ch = Map::new();
        ch.insert("credentialId".to_string(), json!(cred_id));
        ch.insert("credentialState".to_string(), json!("present"));
        ch.insert("credentialChangedAt".to_string(), json!(now_iso()));
        ch.insert("connectionVersion".to_string(), json!(old_conn + 1));
        let saved = store.update("channel", id, version, &ch)?;
        upstream::distribution_reconcile(store, None)?;
        Ok(saved)
    })?;
    Ok(public_channel(store, &saved, None))
}

pub fn credential_choices(store: &Store, id: &str) -> Result<Vec<Value>, Problem> {
    let c = store.require("channel", id)?;
    let acct_id = str_field(&c, "accountId").unwrap_or("");
    let a = store.require("account", acct_id)?;

    let mut choices: Vec<Value> = Vec::new();
    let mut seen_creds: HashSet<String> = HashSet::new();
    let mut push_choice = |choice_id: String, name: String, cred_id: String| {
        if !cred_id.is_empty() && seen_creds.insert(cred_id.clone()) {
            choices.push(json!({
                "id": choice_id,
                "name": name,
                "credentialId": cred_id,
            }));
        }
    };

    if let Some(arr) = a.get("managedCredentials").and_then(Value::as_array) {
        for k in arr {
            if let (Some(kid), Some(cid)) =
                (non_empty_str(k, "id"), non_empty_str(k, "credentialId"))
            {
                let name = str_field(k, "name").unwrap_or("").to_string();
                push_choice(format!("saved:{kid}"), name, cid.to_string());
            }
        }
    }
    for x in store.list("channel") {
        if str_field(&x, "accountId") == Some(acct_id) {
            if let (Some(xid), Some(cid)) =
                (non_empty_str(&x, "id"), non_empty_str(&x, "credentialId"))
            {
                let name = str_field(&x, "name").unwrap_or("").to_string();
                push_choice(format!("channel:{xid}"), name, cid.to_string());
            }
        }
    }
    if let Some(arr) = a.get("hubKeys").and_then(Value::as_array) {
        for k in arr {
            if k.get("present").and_then(Value::as_bool) != Some(false) {
                if let Some(cid) = non_empty_str(k, "credentialId") {
                    let kid = non_empty_str(k, "id")
                        .or_else(|| non_empty_str(k, "externalId"))
                        .unwrap_or("");
                    let name = non_empty_str(k, "name")
                        .unwrap_or("插件调用 key")
                        .to_string();
                    push_choice(format!("hub:{kid}"), name, cid.to_string());
                }
            }
        }
    }
    Ok(choices)
}

pub fn select_credential(
    store: &mut Store,
    id: &str,
    version: i64,
    choice_id: &str,
) -> Result<Value, Problem> {
    let saved = store.transaction(|store| {
        let choices = credential_choices(store, id)?;
        let choice = choices
            .into_iter()
            .find(|x| str_field(x, "id") == Some(choice_id))
            .ok_or_else(|| Problem::new(400, "请选择该账号已经保存的调用 key"))?;
        let cred_id = str_field(&choice, "credentialId")
            .unwrap_or("")
            .to_string();
        let c = store.require("channel", id)?;
        let c_ver = c.get("version").and_then(Value::as_i64).unwrap_or(1);
        if c_ver != version {
            return Err(Problem::version_conflict("资料已更新，请重新读取", c_ver));
        }
        for o in store.list("offering") {
            if str_field(&o, "channelId") == Some(id) {
                let mut om = o.as_object().cloned().unwrap_or_default();
                om.insert("verification".to_string(), Value::Null);
                store.put("offering", Value::Object(om))?;
            }
        }
        let old_conn = c.get("connectionVersion").and_then(Value::as_i64).unwrap_or(1);
        let mut ch = Map::new();
        ch.insert("credentialId".to_string(), json!(cred_id));
        ch.insert("credentialState".to_string(), json!("present"));
        ch.insert("credentialChangedAt".to_string(), json!(now_iso()));
        ch.insert("connectionVersion".to_string(), json!(old_conn + 1));
        let saved = store.update("channel", id, version, &ch)?;
        upstream::distribution_reconcile(store, None)?;
        Ok(saved)
    })?;
    Ok(public_channel(store, &saved, None))
}

pub fn channel_lifecycle(
    store: &mut Store,
    id: &str,
    version: i64,
    action: &str,
    reason: Option<&str>,
    note: Option<&str>,
    recovery_enabled: Option<bool>,
) -> Result<Value, Problem> {
    let c = store.require("channel", id)?;
    let mut mgmt = c
        .get("management")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let mut rp = c
        .get("recoveryPolicy")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let mut ch = Map::new();

    match action {
        "archive" => {
            let r = reason.ok_or_else(|| Problem::new(400, "请选择归档原因"))?;
            mgmt.insert("state".to_string(), json!("maintenance"));
            rp.insert("enabled".to_string(), json!(recovery_enabled != Some(false)));
            ch.insert("archiveReason".to_string(), json!(r));
            ch.insert("availability".to_string(), json!(archive_label(r)));
            ch.insert("archiveNote".to_string(), json!(note.unwrap_or("")));
            ch.insert("archivedAt".to_string(), json!(now_iso()));
            ch.insert("enabled".to_string(), json!(false));
            ch.insert("management".to_string(), Value::Object(mgmt));
            ch.insert("recoveryPolicy".to_string(), Value::Object(rp));
        }
        "pause" => {
            mgmt.insert("state".to_string(), json!("paused"));
            ch.insert("enabled".to_string(), json!(false));
            ch.insert("management".to_string(), Value::Object(mgmt));
        }
        "remove" => {
            mgmt.insert("state".to_string(), json!("removed"));
            rp.insert("enabled".to_string(), json!(false));
            ch.insert("enabled".to_string(), json!(false));
            ch.insert("availability".to_string(), json!("已移除"));
            ch.insert("management".to_string(), Value::Object(mgmt));
            ch.insert("recoveryPolicy".to_string(), Value::Object(rp));
        }
        "review" => {
            if is_removed(&c) {
                return Err(Problem::new(409, "永久移除的渠道不能自动恢复"));
            }
            mgmt.insert("state".to_string(), json!("maintenance"));
            rp.insert("enabled".to_string(), json!(true));
            let mut maint = c
                .get("maintenance")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            maint.insert("lastScanAttemptAt".to_string(), Value::Null);
            maint.insert("validationScanAt".to_string(), Value::Null);
            ch.insert("enabled".to_string(), json!(false));
            ch.insert("management".to_string(), Value::Object(mgmt));
            ch.insert("recoveryPolicy".to_string(), Value::Object(rp));
            ch.insert("maintenance".to_string(), Value::Object(maint));
        }
        "resume" => {
            if mgmt.get("state").and_then(Value::as_str) != Some("paused") {
                return Err(Problem::new(409, "当前渠道不是人工暂停状态"));
            }
            let archived = !archive_of(&c, None).is_empty();
            mgmt.insert(
                "state".to_string(),
                json!(if archived { "maintenance" } else { "active" }),
            );
            ch.insert("enabled".to_string(), json!(!archived));
            ch.insert("management".to_string(), Value::Object(mgmt));
            if str_field(&c, "availability") == Some("人工暂停") {
                ch.insert("availability".to_string(), Value::Null);
            }
        }
        _ => return Err(Problem::new(400, "未知管理操作")),
    }
    update_resource(store, "channel", id, version, &ch)
}

pub fn site_detail(store: &Store, id: &str, snap: Option<&Snapshot>) -> Result<Value, Problem> {
    let owned_snap;
    let data = match snap {
        Some(s) => s,
        None => {
            owned_snap = Snapshot::load(store);
            &owned_snap
        }
    };
    let site = data
        .sites
        .iter()
        .find(|s| str_field(s, "id") == Some(id))
        .ok_or_else(|| Problem::new(404, "站点不存在"))?;

    let now = Utc::now();
    let accounts: Vec<Value> = data
        .accounts
        .iter()
        .filter(|a| {
            str_field(a, "siteId") == Some(id)
                && !is_truthy(a.get("mergedInto"))
                && str_field(a, "role") != Some("checkin")
        })
        .map(|a| {
            let rights = entitlement(Some(a), now);
            let executor = non_empty_str(a, "checkinAccountId")
                .and_then(|eid| data.accounts.iter().find(|x| str_field(x, "id") == Some(eid)))
                .unwrap_or(a);
            let exec_id = str_field(executor, "id").unwrap_or("");
            let checkins: Vec<Value> = store
                .db
                .prepare_cached(
                    "SELECT business_date,data FROM events WHERE account_id=? AND json_extract(data,'$.kind')='checkin' ORDER BY occurred_at DESC LIMIT 30",
                )
                .ok()
                .and_then(|mut st| {
                    st.query_map(params![exec_id], |r| {
                        let bdate: String = r.get(0)?;
                        let dstr: String = r.get(1)?;
                        Ok((bdate, dstr))
                    })
                    .ok()
                    .map(|rows| {
                        rows.flatten()
                            .filter_map(|(bdate, dstr)| {
                                let mut obj = serde_json::from_str::<Value>(&dstr)
                                    .ok()?
                                    .as_object()
                                    .cloned()?;
                                obj.insert("businessDate".to_string(), Value::String(bdate));
                                Some(Value::Object(obj))
                            })
                            .collect()
                    })
                })
                .unwrap_or_default();

            let mut am = match public_value(a) {
                Value::Object(m) => m,
                _ => Map::new(),
            };
            if str_field(&rights, "balanceBasis") == Some("fixed_daily") {
                if let Some(bal) = rights.get("balance") {
                    am.insert("balance".to_string(), bal.clone());
                }
            }
            let auto_chk = a.get("enabled").and_then(Value::as_bool) != Some(false)
                && automatic_checkin(store, a);
            am.insert("automaticCheckin".to_string(), json!(auto_chk));
            am.insert(
                "integration".to_string(),
                upstream::distribution_hub_eligibility(store, a),
            );
            am.insert("entitlement".to_string(), rights);
            am.insert("checkins".to_string(), Value::Array(checkins.clone()));
            if exec_id != str_field(a, "id").unwrap_or("") {
                let mut em = match public_value(executor) {
                    Value::Object(m) => m,
                    _ => Map::new(),
                };
                em.insert("entitlement".to_string(), entitlement(Some(executor), now));
                em.insert("checkins".to_string(), Value::Array(checkins));
                am.insert("checkinAccount".to_string(), Value::Object(em));
            }
            Value::Object(am)
        })
        .collect();

    let channels: Vec<Value> = data
        .channels
        .iter()
        .filter(|c| str_field(c, "siteId") == Some(id) && !is_removed(c) && !is_internal(c))
        .map(|c| public_channel(store, c, Some(data)))
        .collect();

    let mut sm = match public_value(site) {
        Value::Object(m) => m,
        _ => Map::new(),
    };
    sm.insert(
        "websiteUrl".to_string(),
        site.get("url").cloned().unwrap_or_else(|| json!("")),
    );
    sm.insert("accounts".to_string(), Value::Array(accounts));
    sm.insert("channels".to_string(), Value::Array(channels));
    Ok(Value::Object(sm))
}

#[derive(Default)]
pub struct SiteQuery {
    pub q: Option<String>,
    pub cursor: Option<String>,
    pub limit: Option<i64>,
    pub purpose: Option<String>,
    pub usage: Option<String>,
    pub archive_reason: Option<String>,
    pub status: Option<String>,
    pub tag: Option<String>,
    pub capability: Option<String>,
    pub application: Option<String>,
    pub recovery_state: Option<String>,
}

pub fn list_sites(store: &Store, query: &SiteQuery) -> Result<Value, Problem> {
    let q = query
        .q
        .as_deref()
        .unwrap_or("")
        .to_lowercase();
    let data = Snapshot::load(store);
    let mut rows: Vec<Value> = Vec::new();

    for raw_site in &data.sites {
        let Some(sid) = non_empty_str(raw_site, "id") else {
            continue;
        };
        if raw_site.get("removed").and_then(Value::as_bool) == Some(true)
            || raw_site.get("resourceExcluded").and_then(Value::as_bool) == Some(true)
        {
            continue;
        }
        let s = site_detail(store, sid, Some(&data))?;
        let channels = s
            .get("channels")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let accounts = s
            .get("accounts")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();

        if channels.is_empty() {
            if accounts.is_empty() {
                continue;
            }
            let any_active_acct = accounts.iter().any(|a| {
                let obs = a.get("sourceObservation");
                a.get("enabled").and_then(Value::as_bool) != Some(false)
                    && obs.and_then(|o| o.get("enabled")).and_then(Value::as_bool) != Some(false)
                    && obs.and_then(|o| o.get("present")).and_then(Value::as_bool) != Some(false)
            });
            if !any_active_acct {
                continue;
            }
            let has_historical_channel = data.channels.iter().any(|c| {
                str_field(c, "siteId") == Some(sid)
                    && c.get("sourceOnly").and_then(Value::as_bool) != Some(true)
                    && !is_truthy(c.get("mergedInto"))
            });
            if has_historical_channel {
                continue;
            }
        }

        if let Some(u) = &query.usage {
            if !channels.iter().any(|c| str_field(c, "usage") == Some(u.as_str())) {
                continue;
            }
        }
        if let Some(ar) = &query.archive_reason {
            if !channels
                .iter()
                .any(|c| string_vec(c.get("archiveReasons")).contains(ar))
            {
                continue;
            }
        }
        if let Some(tag_q) = &query.tag {
            let required_tags: Vec<&str> = tag_q.split(',').filter(|t| !t.is_empty()).collect();
            if !channels.iter().any(|c| {
                let ct = string_vec(c.get("tags"));
                required_tags.iter().all(|rt| ct.iter().any(|x| x == rt))
            }) {
                continue;
            }
        }
        if let Some(cap) = &query.capability {
            if !channels
                .iter()
                .any(|c| string_vec(c.get("capabilities")).contains(cap))
            {
                continue;
            }
        }
        if let Some(app) = &query.application {
            if !channels
                .iter()
                .any(|c| string_vec(c.get("applications")).contains(app))
            {
                continue;
            }
        }
        if let Some(rs) = &query.recovery_state {
            let matched = channels.iter().any(|c| {
                if rs == "pending" {
                    c.get("recovery")
                        .and_then(|r| r.get("pending"))
                        .and_then(Value::as_bool)
                        == Some(true)
                } else {
                    c.get("recovery").and_then(|r| str_field(r, "state")) == Some(rs.as_str())
                }
            });
            if !matched {
                continue;
            }
        }
        if let Some(purp) = &query.purpose {
            if !channels
                .iter()
                .any(|c| str_field(c, "purpose") == Some(purp.as_str()))
            {
                continue;
            }
        }
        if let Some(st) = &query.status {
            let matched = channels.iter().any(|c| {
                str_field(c, "availability") == Some(st.as_str())
                    || str_field(c, "lifecycle") == Some(st.as_str())
                    || str_field(c, "credentialStatus") == Some(st.as_str())
            });
            if !matched {
                continue;
            }
        }
        if !q.is_empty() {
            let hay = serde_json::to_string(&json!([
                s.get("name"),
                s.get("url"),
                s.get("aliases"),
                channels
                    .iter()
                    .map(|c| json!([c.get("name"), c.get("models")]))
                    .collect::<Vec<_>>(),
            ]))
            .unwrap_or_default()
            .to_lowercase();
            if !hay.contains(&q) {
                continue;
            }
        }
        rows.push(s);
    }

    rows.sort_by(|a, b| {
        let pa = i32::from(a.get("pinned").and_then(Value::as_bool).unwrap_or(false));
        let pb = i32::from(b.get("pinned").and_then(Value::as_bool).unwrap_or(false));
        pb.cmp(&pa).then_with(|| {
            locale_cmp(
                str_field(a, "name").unwrap_or(""),
                str_field(b, "name").unwrap_or(""),
            )
        })
    });

    paginate(rows, query.cursor.as_deref(), query.limit)
}

#[derive(Default)]
pub struct ModelQuery {
    pub q: Option<String>,
    pub cursor: Option<String>,
    pub limit: Option<i64>,
    pub purpose: Option<String>,
    pub tag: Option<String>,
    pub capability: Option<String>,
    pub application: Option<String>,
    pub availability: Option<String>,
    pub capability_class: Option<String>,
}

pub fn list_models(store: &Store, query: &ModelQuery) -> Result<Value, Problem> {
    let data = Snapshot::load(store);
    let excluded_sites: HashSet<&str> = data
        .sites
        .iter()
        .filter(|s| s.get("resourceExcluded").and_then(Value::as_bool) == Some(true))
        .filter_map(|s| non_empty_str(s, "id"))
        .collect();
    let accounts_by_id: HashMap<&str, Value> = data
        .accounts
        .iter()
        .filter_map(|a| non_empty_str(a, "id").map(|id| (id, public_value(a))))
        .collect();

    let mut rows = Vec::new();
    for c in &data.channels {
        if is_removed(c) || is_internal(c) {
            continue;
        }
        let sid = str_field(c, "siteId").unwrap_or("");
        if excluded_sites.contains(sid) {
            continue;
        }
        let cid = str_field(c, "id").unwrap_or("");
        let aid = str_field(c, "accountId").unwrap_or("");
        let view = public_channel(store, c, Some(&data));
        let active_set: HashSet<String> = string_vec(view.get("activeModels")).into_iter().collect();
        let avail_list = view
            .get("modelAvailability")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let configured_models: HashSet<String> = c
            .get("sourceObservation")
            .and_then(|s| s.get("models"))
            .or_else(|| c.get("models"))
            .map(|v| string_vec(Some(v)).into_iter().collect())
            .unwrap_or_default();

        for model_id in string_vec(view.get("knownModels")) {
            let off_opt = avail_list
                .iter()
                .find(|o| str_field(o, "modelId") == Some(model_id.as_str()));
            let cap_cls = off_opt
                .and_then(|o| non_empty_str(o, "capabilityClass"))
                .unwrap_or("unclassified")
                .to_string();

            let mut rm = Map::new();
            rm.insert("channelId".to_string(), json!(cid));
            rm.insert("siteId".to_string(), json!(sid));
            rm.insert(
                "name".to_string(),
                c.get("name").cloned().unwrap_or_else(|| json!("")),
            );
            rm.insert("modelId".to_string(), json!(model_id));
            rm.insert("purpose".to_string(), json!(purpose_of(c)));
            rm.insert("tags".to_string(), json!(tags_of(c)));
            rm.insert("capabilities".to_string(), json!(capabilities_of(c)));
            rm.insert("applications".to_string(), json!(applications_of(c)));
            rm.insert("capabilityClass".to_string(), json!(cap_cls));
            if let Some(Value::Object(om)) = off_opt {
                for (k, v) in om {
                    rm.insert(k.clone(), v.clone());
                }
            }
            rm.insert(
                "account".to_string(),
                accounts_by_id.get(aid).cloned().unwrap_or(Value::Null),
            );
            let gw_applied = off_opt
                .and_then(|o| o.get("apply"))
                .and_then(|ap| non_empty_str(ap, "state"))
                .or_else(|| non_empty_str(c, "apply"))
                .unwrap_or("pending");
            rm.insert("gatewayApplied".to_string(), json!(gw_applied));
            rm.insert(
                "historicalEvaluations".to_string(),
                Value::Array(historical_evaluations(
                    store,
                    Some(cid),
                    Some(&model_id),
                    Some(&data),
                )),
            );
            rm.insert(
                "configured".to_string(),
                json!(configured_models.contains(&model_id)),
            );
            rm.insert(
                "scan".to_string(),
                view.get("scan").cloned().unwrap_or(Value::Null),
            );
            rm.insert("active".to_string(), json!(active_set.contains(&model_id)));

            let item = Value::Object(rm);
            if let Some(q) = &query.q {
                if !model_id.to_lowercase().contains(&q.to_lowercase()) {
                    continue;
                }
            }
            if let Some(p) = &query.purpose {
                if str_field(&item, "purpose") != Some(p.as_str()) {
                    continue;
                }
            }
            if let Some(tq) = &query.tag {
                let itags = string_vec(item.get("tags"));
                if !tq
                    .split(',')
                    .filter(|s| !s.is_empty())
                    .all(|rt| itags.iter().any(|x| x == rt))
                {
                    continue;
                }
            }
            if let Some(cap) = &query.capability {
                if !string_vec(item.get("capabilities")).contains(cap) {
                    continue;
                }
            }
            if let Some(app) = &query.application {
                if !string_vec(item.get("applications")).contains(app) {
                    continue;
                }
            }
            if let Some(cc) = &query.capability_class {
                if str_field(&item, "capabilityClass") != Some(cc.as_str()) {
                    continue;
                }
            }
            if let Some(av) = &query.availability {
                if item
                    .get("verification")
                    .and_then(|v| str_field(v, "result"))
                    != Some(av.as_str())
                {
                    continue;
                }
            }
            rows.push(item);
        }
    }

    paginate(rows, query.cursor.as_deref(), query.limit)
}

pub fn list_attention(store: &Store) -> Vec<Value> {
    let mut rows = Vec::new();
    for c in store.list("channel") {
        if is_removed(&c) || is_internal(&c) {
            continue;
        }
        let sid = str_field(&c, "siteId").unwrap_or("");
        if store
            .get("site", sid)
            .and_then(|s| s.get("resourceExcluded").and_then(Value::as_bool))
            == Some(true)
        {
            continue;
        }
        let cid = str_field(&c, "id").unwrap_or("");
        let kind_opt = if non_empty_str(&c, "credentialId").is_none()
            && !is_truthy(c.get("gateway"))
            && !is_truthy(c.get("nativeCredentialRef"))
        {
            Some("missing_key")
        } else if str_field(&c, "credentialState") == Some("authentication_failed") {
            Some("authentication_failed")
        } else if str_field(&c, "credentialState") == Some("invalid") {
            Some("invalid_key")
        } else if str_field(&c, "apply") == Some("diff") {
            Some("configuration_conflict")
        } else {
            None
        };
        let Some(kind) = kind_opt else {
            continue;
        };
        let title = match kind {
            "configuration_conflict" => "配置存在差异",
            "authentication_failed" => "调用鉴权未通过，请检查 key 或客户端要求",
            _ => "需要补 key",
        };
        let action = match kind {
            "configuration_conflict" => "resolve_configuration",
            "authentication_failed" => "review_connection",
            _ => "update_credential",
        };
        let att_id = format!("{cid}:{kind}");
        let state = store
            .setting(&format!("attention:{att_id}"))
            .and_then(|v| non_empty_str(&v, "state").map(String::from))
            .unwrap_or_else(|| "open".to_string());
        rows.push(json!({
            "id": att_id,
            "siteId": sid,
            "channelId": cid,
            "kind": kind,
            "title": title,
            "action": action,
            "state": state,
        }));
    }
    rows
}

pub fn overview(store: &Store) -> Result<Value, Problem> {
    let now = Utc::now();
    let data = Snapshot::load(store);
    let excluded_sites: HashSet<&str> = data
        .sites
        .iter()
        .filter(|s| s.get("resourceExcluded").and_then(Value::as_bool) == Some(true))
        .filter_map(|s| non_empty_str(s, "id"))
        .collect();

    let channels: Vec<&Value> = data
        .channels
        .iter()
        .filter(|c| {
            !is_removed(c)
                && !is_internal(c)
                && !excluded_sites.contains(str_field(c, "siteId").unwrap_or(""))
        })
        .collect();

    let site_count = data
        .sites
        .iter()
        .filter(|s| {
            s.get("removed").and_then(Value::as_bool) != Some(true)
                && !is_truthy(s.get("mergedInto"))
                && s.get("resourceExcluded").and_then(Value::as_bool) != Some(true)
        })
        .count();

    let mut ch_counts = Map::new();
    for p in ["general", "media", "rp", "client"] {
        let cnt = channels.iter().filter(|c| purpose_of(c) == p).count();
        ch_counts.insert(p.to_string(), json!(cnt));
    }

    let daily_entitlements: Vec<Value> = data
        .accounts
        .iter()
        .filter_map(|a| {
            if is_truthy(a.get("mergedInto"))
                || a.get("enabled").and_then(Value::as_bool) == Some(false)
                || excluded_sites.contains(str_field(a, "siteId").unwrap_or(""))
            {
                return None;
            }
            let ent = entitlement(Some(a), now);
            if ent.get("daily").and_then(Value::as_bool) == Some(true) {
                let mut m = Map::new();
                m.insert(
                    "accountId".to_string(),
                    a.get("id").cloned().unwrap_or(Value::Null),
                );
                if let Some(em) = ent.as_object() {
                    for (k, v) in em {
                        m.insert(k.clone(), v.clone());
                    }
                }
                Some(Value::Object(m))
            } else {
                None
            }
        })
        .collect();

    let today_shanghai = day_key(now, "Asia/Shanghai");
    let checkins: Vec<Value> = store
        .db
        .prepare_cached(
            "SELECT account_id,data FROM events WHERE business_date=? ORDER BY occurred_at DESC",
        )
        .ok()
        .and_then(|mut st| {
            st.query_map(params![today_shanghai], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
            })
            .ok()
            .map(|rows| {
                rows.flatten()
                    .filter_map(|(aid, dstr)| {
                        let ev = serde_json::from_str::<Value>(&dstr).ok()?;
                        if str_field(&ev, "kind") != Some("checkin") {
                            return None;
                        }
                        let mut m = Map::new();
                        m.insert("accountId".to_string(), Value::String(aid));
                        if let Some(em) = ev.as_object() {
                            for (k, v) in em {
                                m.insert(k.clone(), v.clone());
                            }
                        }
                        Some(Value::Object(m))
                    })
                    .collect()
            })
        })
        .unwrap_or_default();

    let daily = daily_resources(store, &data, now)?;
    Ok(json!({
        "observedAt": now.to_rfc3339_opts(SecondsFormat::Millis, true),
        "sites": site_count,
        "channels": Value::Object(ch_counts),
        "dailyEntitlements": daily_entitlements,
        "checkins": checkins,
        "attention": list_attention(store),
        "daily": daily,
    }))
}

pub fn preview_changes(store: &mut Store, input: &Value) -> Result<Value, Problem> {
    let action = str_field(input, "action").unwrap_or("");
    if action == "purpose" && non_empty_str(input, "purpose").is_none() {
        return Err(Problem::new(400, "请选择用途"));
    }
    let mut ids = Vec::new();
    for id in string_vec(input.get("ids")) {
        if !ids.contains(&id) {
            ids.push(id);
        }
    }
    let kind = if action == "merge_sites" {
        "site"
    } else {
        "channel"
    };
    let target_id = non_empty_str(input, "targetId").map(String::from);
    if action == "merge_sites" {
        let Some(tid) = &target_id else {
            return Err(Problem::new(400, "请选择独立的合并目标站点"));
        };
        if ids.contains(tid) {
            return Err(Problem::new(400, "请选择独立的合并目标站点"));
        }
    }
    let mut targets = Vec::new();
    for id in &ids {
        targets.push(store.require(kind, id)?);
    }
    if let Some(tid) = &target_id {
        targets.push(store.require("site", tid)?);
    }
    let versions: Vec<Value> = targets
        .iter()
        .map(|x| {
            json!({
                "kind": kind,
                "id": x.get("id"),
                "version": x.get("version"),
            })
        })
        .collect();
    let affected: Vec<Value> = targets
        .iter()
        .map(|x| {
            json!({
                "id": x.get("id"),
                "name": x.get("name"),
                "version": x.get("version"),
            })
        })
        .collect();

    let mut stored_input = input.as_object().cloned().unwrap_or_default();
    stored_input.insert("ids".to_string(), json!(ids));
    let preview = store.put(
        "changePreview",
        json!({
            "id": Uuid::new_v4().to_string(),
            "input": Value::Object(stored_input),
            "versions": versions,
            "createdAt": now_iso(),
        }),
    )?;

    Ok(json!({
        "previewId": preview.get("id"),
        "action": action,
        "affected": affected,
        "accountsKeptSeparate": true,
    }))
}

pub fn apply_changes(
    store: &mut Store,
    preview_id: &str,
    request_id: &str,
) -> Result<Value, Problem> {
    store.transaction(|store| {
        let preview = store.require("changePreview", preview_id)?;
        if let Some(applied) = preview.get("applied").filter(|v| !v.is_null()) {
            return Ok(applied.clone());
        }
        if let Some(vers) = preview.get("versions").and_then(Value::as_array) {
            for x in vers {
                let k = str_field(x, "kind").unwrap_or("");
                let id = str_field(x, "id").unwrap_or("");
                let v = x.get("version").and_then(Value::as_i64).unwrap_or(0);
                let cur = store.require(k, id)?;
                if cur.get("version").and_then(Value::as_i64) != Some(v) {
                    return Err(Problem::with_code(
                        409,
                        "预览范围已改变，请重新预览",
                        None,
                        "scope_changed",
                    ));
                }
            }
        }
        let inp = preview.get("input").cloned().unwrap_or_else(|| json!({}));
        let action = str_field(&inp, "action").unwrap_or("");
        let ids = string_vec(inp.get("ids"));
        let id_set: HashSet<&str> = ids.iter().map(String::as_str).collect();

        if action == "merge_sites" {
            let target_id = str_field(&inp, "targetId").unwrap_or("");
            let target = store.require("site", target_id)?;
            let mut merged = Vec::new();
            for id in &ids {
                merged.push(store.require("site", id)?);
            }
            let mut aliases = string_vec(target.get("aliases"));
            let mut sources = string_vec(target.get("sources"));
            for s in &merged {
                if let Some(u) = non_empty_str(s, "url") {
                    if !aliases.iter().any(|x| x == u) {
                        aliases.push(u.to_string());
                    }
                }
                for al in string_vec(s.get("aliases")) {
                    if !aliases.contains(&al) {
                        aliases.push(al);
                    }
                }
                for src in string_vec(s.get("sources")) {
                    if !sources.contains(&src) {
                        sources.push(src);
                    }
                }
            }
            let t_ver = target.get("version").and_then(Value::as_i64).unwrap_or(1);
            let mut tm = target.as_object().cloned().unwrap_or_default();
            tm.insert("aliases".to_string(), json!(aliases));
            tm.insert("sources".to_string(), json!(sources));
            tm.insert("version".to_string(), json!(t_ver + 1));
            store.put("site", Value::Object(tm))?;

            for kind in ["account", "channel"] {
                for x in store.list(kind) {
                    if str_field(&x, "siteId").is_some_and(|sid| id_set.contains(sid)) {
                        let x_ver = x.get("version").and_then(Value::as_i64).unwrap_or(1);
                        let mut xm = x.as_object().cloned().unwrap_or_default();
                        xm.insert("siteId".to_string(), json!(target_id));
                        xm.insert("version".to_string(), json!(x_ver + 1));
                        store.put(kind, Value::Object(xm))?;
                    }
                }
            }
            for s in &merged {
                let sid = str_field(s, "id").unwrap_or("");
                let s_ver = s.get("version").and_then(Value::as_i64).unwrap_or(1);
                let mut sm = s.as_object().cloned().unwrap_or_default();
                sm.insert("removed".to_string(), json!(true));
                sm.insert("mergedInto".to_string(), json!(target_id));
                sm.insert("version".to_string(), json!(s_ver + 1));
                store.put("site", Value::Object(sm))?;
                store
                    .db
                    .execute(
                        "UPDATE refs SET id=? WHERE kind='site' AND id=?",
                        params![target_id, sid],
                    )
                    .map_err(Problem::internal)?;
            }
        } else {
            let category = str_field(&inp, "purpose").unwrap_or("");
            for id in &ids {
                let cur = store.require("channel", id)?;
                let ver = cur.get("version").and_then(Value::as_i64).unwrap_or(1);
                if action == "purpose" {
                    let mut ch = Map::new();
                    ch.insert("purpose".to_string(), json!(category));
                    update_resource(store, "channel", id, ver, &ch)?;
                } else {
                    channel_lifecycle(store, id, ver, action, None, None, None)?;
                }
            }
        }

        let applied = json!({
            "requestId": request_id,
            "previewId": preview_id,
            "affected": ids,
            "result": "applied",
        });
        let mut pm = preview.as_object().cloned().unwrap_or_default();
        pm.insert("applied".to_string(), applied.clone());
        store.put("changePreview", Value::Object(pm))?;
        store.action(
            preview_id,
            &json!({
                "result": "batch_applied",
                "action": action,
                "affected": ids,
            }),
        )?;
        Ok(applied)
    })
}

// --- bookmarks.mjs ---

pub fn bookmark_plan(store: &Store) -> Result<Value, Problem> {
    let mut sites = Vec::new();
    let mut cursor = Some("0".to_string());
    while let Some(cur) = cursor {
        let page = list_sites(
            store,
            &SiteQuery {
                cursor: Some(cur),
                limit: Some(200),
                ..Default::default()
            },
        )?;
        if let Some(items) = page.get("items").and_then(Value::as_array) {
            sites.extend(items.iter().cloned());
        }
        cursor = page
            .get("nextCursor")
            .and_then(Value::as_str)
            .map(String::from);
    }

    let mut folders = Vec::new();
    for (usage, name) in USAGE_ENTRIES {
        let items: Vec<Value> = sites
            .iter()
            .filter(|s| {
                let chs = s
                    .get("channels")
                    .and_then(Value::as_array)
                    .map(Vec::as_slice)
                    .unwrap_or(&[]);
                let accts = s
                    .get("accounts")
                    .and_then(Value::as_array)
                    .map(Vec::as_slice)
                    .unwrap_or(&[]);
                chs.iter().any(|c| {
                    str_field(c, "usage") == Some(*usage)
                        && c.get("archiveReasons")
                            .and_then(Value::as_array)
                            .is_none_or(Vec::is_empty)
                }) || (*usage == "general" && chs.is_empty() && !accts.is_empty())
            })
            .map(|s| {
                json!({
                    "siteId": s.get("id"),
                    "title": s.get("name"),
                    "url": s.get("websiteUrl"),
                })
            })
            .collect();
        folders.push(json!({
            "path": [*name],
            "items": items,
        }));
    }

    for (reason, name) in ARCHIVE_ENTRIES {
        let items: Vec<Value> = sites
            .iter()
            .filter(|s| {
                s.get("channels")
                    .and_then(Value::as_array)
                    .is_some_and(|chs| {
                        chs.iter().any(|c| {
                            string_vec(c.get("archiveReasons"))
                                .iter()
                                .any(|r| r == reason)
                        })
                    })
            })
            .map(|s| {
                json!({
                    "siteId": s.get("id"),
                    "title": s.get("name"),
                    "url": s.get("websiteUrl"),
                })
            })
            .collect();
        folders.push(json!({
            "path": ["归档", *name],
            "items": items,
        }));
    }

    let site_urls: Vec<Value> = sites
        .iter()
        .map(|s| {
            let mut urls = Vec::new();
            let mut push = |u: &str| {
                if !u.is_empty() && !urls.iter().any(|x| x == u) {
                    urls.push(u.to_string());
                }
            };
            if let Some(w) = non_empty_str(s, "websiteUrl") {
                push(w);
            }
            for al in string_vec(s.get("aliases")) {
                push(&al);
            }
            if let Some(chs) = s.get("channels").and_then(Value::as_array) {
                for c in chs {
                    if let Some(bu) = non_empty_str(c, "baseUrl") {
                        push(bu);
                    }
                }
            }
            json!({
                "id": s.get("id"),
                "urls": urls,
            })
        })
        .collect();

    Ok(json!({
        "schemaVersion": 3,
        "rootTitle": "公益站",
        "generatedAt": now_iso(),
        "folders": folders,
        "sites": site_urls,
    }))
}

// --- checkins.mjs ---

const CHECKIN_ZONE: &str = "Asia/Taipei";

fn checkin_rows(
    store: &Store,
    start: &str,
    end: &str,
    site_id: Option<&str>,
) -> Result<(Vec<Value>, Value), Problem> {
    if let Some(sid) = site_id {
        store.require("site", sid)?;
    }
    let accounts_list = store.list("account");
    let accounts: HashMap<String, Value> = accounts_list
        .iter()
        .filter_map(|a| non_empty_str(a, "id").map(|id| (id.to_string(), a.clone())))
        .collect();
    let resolve_canonical = |mut id: String| -> Option<Value> {
        let mut seen = HashSet::new();
        while let Some(merged) = accounts
            .get(&id)
            .and_then(|a| non_empty_str(a, "mergedInto"))
        {
            if !seen.insert(id.clone()) {
                break;
            }
            id = merged.to_string();
        }
        accounts.get(&id).cloned()
    };

    let mut beneficiaries: HashMap<String, Vec<Value>> = HashMap::new();
    for acct in accounts.values() {
        if !is_truthy(acct.get("mergedInto")) && str_field(acct, "role") != Some("checkin") {
            if let Some(chk_id) = non_empty_str(acct, "checkinAccountId") {
                if let Some(exec) = resolve_canonical(chk_id.to_string()) {
                    if let Some(eid) = non_empty_str(&exec, "id") {
                        beneficiaries
                            .entry(eid.to_string())
                            .or_default()
                            .push(acct.clone());
                    }
                }
            }
        }
    }

    let sites: HashMap<String, Value> = store
        .list("site")
        .into_iter()
        .filter_map(|s| {
            let id = non_empty_str(&s, "id")?.to_string();
            Some((id, s))
        })
        .collect();

    let mut groups: HashMap<String, Value> = HashMap::new();
    let mut unresolved = 0i64;

    let mut stmt = store
        .db
        .prepare_cached(
            "SELECT id,account_id,occurred_at,business_date,data FROM events WHERE business_date>=? AND business_date<=? AND json_extract(data,'$.kind')='checkin' ORDER BY occurred_at DESC,id DESC",
        )
        .map_err(Problem::internal)?;
    let event_rows = stmt
        .query_map(params![start, end], |r| {
            Ok((
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, String>(4)?,
            ))
        })
        .map_err(Problem::internal)?;

    for row in event_rows.flatten() {
        let (acct_id, occ_at, b_date, data_str) = row;
        let Some(executor) = resolve_canonical(acct_id) else {
            unresolved += 1;
            continue;
        };
        let exec_id = str_field(&executor, "id").unwrap_or("").to_string();
        let links = beneficiaries.get(&exec_id);
        let account = match links {
            Some(list) if list.len() == 1 => &list[0],
            Some(list) if list.len() > 1 => {
                unresolved += 1;
                continue;
            }
            _ => &executor,
        };
        let a_site_id = str_field(account, "siteId").unwrap_or("");
        let Some(site) = sites.get(a_site_id) else {
            unresolved += 1;
            continue;
        };
        if let Some(filter_sid) = site_id {
            if a_site_id != filter_sid {
                continue;
            }
        }
        let Ok(event) = serde_json::from_str::<Value>(&data_str) else {
            continue;
        };
        let ben_id = str_field(account, "id").unwrap_or("");
        if non_empty_str(account, "checkinAccountId").is_some()
            && exec_id == ben_id
            && str_field(&event, "reason") == Some("auto_checkin_disabled")
        {
            continue;
        }
        let key = format!("{b_date}:{ben_id}");
        let ev_res = non_empty_str(&event, "result").unwrap_or("待确认");
        let ev_reason = non_empty_str(&event, "reason");
        let not_req = ev_res == "无需签到" || ev_reason == Some("balance_threshold");
        let exec_archived = executor
            .get("checkinArchive")
            .and_then(|ca| ca.get("active"))
            .and_then(Value::as_bool)
            == Some(true);
        let non_app_reason = matches!(
            ev_reason,
            Some(
                "balance_threshold"
                    | "account_disabled"
                    | "auto_checkin_disabled"
                    | "center_archived"
                    | "no_provider"
                    | "no_selected_method"
            )
        );

        let entry = groups.entry(key.clone()).or_insert_with(|| {
            json!({
                "id": key,
                "accountId": ben_id,
                "executorAccountId": exec_id,
                "accountName": non_empty_str(account, "name").unwrap_or(ben_id),
                "siteId": a_site_id,
                "siteName": site.get("name"),
                "businessDate": b_date,
                "timezone": non_empty_str(&event, "timezone").unwrap_or(CHECKIN_ZONE),
                "occurredAt": occ_at,
                "latestResult": ev_res,
                "reason": ev_reason,
                "notRequired": not_req,
                "method": non_empty_str(&event, "method"),
                "confirmed": false,
                "confirmedAt": null,
                "applicable": !exec_archived && ev_res != "无需签到" && !non_app_reason,
                "rewardText": null,
                "reward": null,
            })
        });
        if confirmed_checkin(&event) {
            if let Some(m) = entry.as_object_mut() {
                m.insert("confirmed".to_string(), json!(true));
                if m.get("confirmedAt").is_none_or(Value::is_null) {
                    m.insert("confirmedAt".to_string(), json!(occ_at));
                }
                if m.get("rewardText").is_none_or(Value::is_null) {
                    if let Some(rw) = non_empty_str(&event, "reward") {
                        m.insert("rewardText".to_string(), json!(rw));
                    }
                }
            }
        }
    }

    let (first_date, last_date): (Option<String>, Option<String>) = store
        .db
        .query_row(
            "SELECT min(business_date), max(business_date) FROM events WHERE json_extract(data,'$.kind')='checkin'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap_or((None, None));

    let mut rows: Vec<Value> = groups.into_values().collect();
    rows.sort_by(|a, b| {
        let ba = str_field(a, "businessDate").unwrap_or("");
        let bb = str_field(b, "businessDate").unwrap_or("");
        let oa = str_field(a, "occurredAt").unwrap_or("");
        let ob = str_field(b, "occurredAt").unwrap_or("");
        let ia = str_field(a, "id").unwrap_or("");
        let ib = str_field(b, "id").unwrap_or("");
        bb.cmp(ba).then_with(|| ob.cmp(oa)).then_with(|| ia.cmp(ib))
    });

    let coverage = json!({
        "startDate": start,
        "endDate": end,
        "timezone": CHECKIN_ZONE,
        "firstRecordedDate": first_date,
        "lastRecordedDate": last_date,
        "complete": false,
        "unresolvedAccounts": unresolved,
        "basis": "仅包含来源已接收的签到记录；缺失日期不表示未签到或收益为零",
    });
    Ok((rows, coverage))
}

#[derive(Default)]
pub struct CheckinQuery {
    pub cursor: Option<String>,
    pub limit: Option<i64>,
    pub site_id: Option<String>,
    pub start_date: Option<String>,
    pub end_date: Option<String>,
}

pub fn list_checkins(store: &Store, query: &CheckinQuery) -> Result<Value, Problem> {
    let now = Utc::now();
    let today = day_key(now, CHECKIN_ZONE);
    let earliest = day_key(now - Duration::days(29), CHECKIN_ZONE);
    let start = query
        .start_date
        .as_deref()
        .filter(|s| !s.is_empty())
        .unwrap_or(&earliest);
    let end = query
        .end_date
        .as_deref()
        .filter(|s| !s.is_empty())
        .unwrap_or(&today);

    if !valid_business_date(start) || !valid_business_date(end) {
        return Err(Problem::new(400, "日期不合法"));
    }
    if start < earliest.as_str() || end > today.as_str() || start > end {
        return Err(Problem::new(400, "查询范围须在最近 30 个业务日内"));
    }

    let limit = query.limit.unwrap_or(50);
    if !(1..=200).contains(&limit) {
        return Err(Problem::new(400, "分页参数不合法"));
    }

    let (rows, coverage) = checkin_rows(store, start, end, query.site_id.as_deref())?;
    let scope = json!([
        {
            "start": start,
            "end": end,
            "timezone": CHECKIN_ZONE,
        },
        query.site_id,
    ]);
    let revision_full = sha256_hex(
        serde_json::to_string(&json!([scope, rows]))
            .unwrap_or_default()
            .as_bytes(),
    );
    let revision = &revision_full[..24];

    let mut offset: usize = 0;
    if let Some(cur_str) = query.cursor.as_deref().filter(|s| !s.is_empty()) {
        if cur_str.len() > 256 {
            return Err(Problem::new(400, "分页游标不合法"));
        }
        let decoded = URL_SAFE_NO_PAD
            .decode(cur_str.as_bytes())
            .map_err(|_| Problem::new(400, "分页游标不合法"))?;
        let parsed: Value =
            serde_json::from_slice(&decoded).map_err(|_| Problem::new(400, "分页游标不合法"))?;
        let cur_off = parsed
            .get("offset")
            .and_then(Value::as_i64)
            .filter(|&n| n >= 0)
            .ok_or_else(|| Problem::new(400, "分页游标不合法"))?;
        let cur_rev = str_field(&parsed, "revision").unwrap_or("");
        if cur_rev != revision {
            return Err(Problem::with_code(
                409,
                "记录已变化，请从首页重读",
                None,
                "cursor_expired",
            ));
        }
        offset = cur_off as usize;
    }

    let start_idx = offset.min(rows.len());
    let end_idx = (start_idx + limit as usize).min(rows.len());
    let items = rows[start_idx..end_idx].to_vec();
    let next_cursor = if offset + (limit as usize) < rows.len() {
        let token = serde_json::to_vec(&json!({
            "offset": offset + (limit as usize),
            "revision": revision,
        }))
        .unwrap_or_default();
        Value::String(URL_SAFE_NO_PAD.encode(token))
    } else {
        Value::Null
    };

    Ok(json!({
        "items": items,
        "nextCursor": next_cursor,
        "coverage": coverage,
    }))
}

pub fn daily_resources(
    store: &Store,
    data: &Snapshot,
    now: DateTime<Utc>,
) -> Result<Value, Problem> {
    let date = day_key(now, CHECKIN_ZONE);
    let (rows, coverage) = checkin_rows(store, &date, &date, None)?;

    let sites: HashMap<&str, &Value> = data
        .sites
        .iter()
        .filter(|s| {
            s.get("removed").and_then(Value::as_bool) != Some(true)
                && !is_truthy(s.get("mergedInto"))
                && s.get("resourceExcluded").and_then(Value::as_bool) != Some(true)
        })
        .filter_map(|s| non_empty_str(s, "id").map(|id| (id, s)))
        .collect();

    let accounts: Vec<&Value> = data
        .accounts
        .iter()
        .filter(|a| {
            !is_truthy(a.get("mergedInto"))
                && str_field(a, "role") != Some("checkin")
                && sites.contains_key(str_field(a, "siteId").unwrap_or(""))
        })
        .collect();

    let enabled_ids: HashSet<&str> = accounts
        .iter()
        .filter(|a| a.get("enabled").and_then(Value::as_bool) != Some(false))
        .filter_map(|a| non_empty_str(a, "id"))
        .collect();

    let not_required: HashSet<String> = rows
        .iter()
        .filter(|r| {
            let aid = str_field(r, "accountId").unwrap_or("");
            enabled_ids.contains(aid)
                && r.get("notRequired").and_then(Value::as_bool) == Some(true)
                && r.get("confirmed").and_then(Value::as_bool) != Some(true)
        })
        .filter_map(|r| non_empty_str(r, "accountId").map(String::from))
        .collect();

    let expected: Vec<&&Value> = accounts
        .iter()
        .filter(|a| {
            let aid = str_field(a, "id").unwrap_or("");
            a.get("enabled").and_then(Value::as_bool) != Some(false)
                && !not_required.contains(aid)
                && automatic_checkin(store, a)
        })
        .collect();

    let today_rows: Vec<Value> = rows
        .into_iter()
        .filter(|r| {
            let aid = str_field(r, "accountId").unwrap_or("");
            enabled_ids.contains(aid)
                && (r.get("applicable").and_then(Value::as_bool) == Some(true)
                    || r.get("confirmed").and_then(Value::as_bool) == Some(true))
        })
        .collect();

    let observed_ids: HashSet<&str> = today_rows
        .iter()
        .filter_map(|r| non_empty_str(r, "accountId"))
        .collect();

    let mut expected_union: HashSet<&str> = expected
        .iter()
        .filter_map(|a| non_empty_str(a, "id"))
        .collect();
    for id in &observed_ids {
        expected_union.insert(id);
    }

    let completed = today_rows
        .iter()
        .filter(|r| r.get("confirmed").and_then(Value::as_bool) == Some(true))
        .count();
    let is_fail_res = |s: &str| matches!(s, "失败" | "需登录" | "需人工操作" | "无法签到");
    let failed = today_rows
        .iter()
        .filter(|r| {
            r.get("confirmed").and_then(Value::as_bool) != Some(true)
                && is_fail_res(str_field(r, "latestResult").unwrap_or(""))
        })
        .count();
    let unconfirmed = today_rows
        .iter()
        .filter(|r| {
            r.get("confirmed").and_then(Value::as_bool) != Some(true)
                && !is_fail_res(str_field(r, "latestResult").unwrap_or(""))
        })
        .count();
    let not_observed = expected
        .iter()
        .filter(|a| !observed_ids.contains(str_field(a, "id").unwrap_or("")))
        .count();

    let interventions: Vec<Value> = today_rows
        .iter()
        .filter(|r| matches!(str_field(r, "latestResult"), Some("需登录" | "需人工操作")))
        .map(|r| {
            let lr = str_field(r, "latestResult").unwrap_or("");
            let aid = str_field(r, "accountId").unwrap_or("");
            let sname = str_field(r, "siteName").unwrap_or("");
            let aname = str_field(r, "accountName").unwrap_or("");
            let suffix = if lr == "需登录" { "login" } else { "human" };
            let kind = if lr == "需登录" {
                "checkin_login"
            } else {
                "checkin_human_required"
            };
            json!({
                "id": format!("checkin:{aid}:{date}:{suffix}"),
                "siteId": r.get("siteId"),
                "accountId": aid,
                "businessDate": date,
                "kind": kind,
                "title": format!("{sname} · {aname}：{lr}"),
                "state": "open",
                "action": "review_checkin",
            })
        })
        .collect();

    let channels: Vec<&Value> = data
        .channels
        .iter()
        .filter(|c| {
            !is_removed(c)
                && !is_internal(c)
                && !is_truthy(c.get("mergedInto"))
                && sites.contains_key(str_field(c, "siteId").unwrap_or(""))
        })
        .collect();
    let channel_by_id: HashMap<&str, &Value> = channels
        .iter()
        .filter_map(|c| non_empty_str(c, "id").map(|id| (id, *c)))
        .collect();
    let passed_count = data
        .offerings
        .iter()
        .filter(|o| {
            let cid = str_field(o, "channelId").unwrap_or("");
            channel_by_id.get(cid).is_some_and(|c| verified(o, c))
        })
        .count();
    let catalog_ok_count = channels
        .iter()
        .filter(|c| str_field(&scan_observation(c, data), "catalogStatus") == Some("ok"))
        .count();

    let account_summaries: Vec<Value> = accounts
        .iter()
        .map(|a| {
            let sid = str_field(a, "siteId").unwrap_or("");
            let sname = sites
                .get(sid)
                .and_then(|s| s.get("name"))
                .cloned()
                .unwrap_or(Value::Null);
            let en = a.get("enabled").and_then(Value::as_bool) != Some(false);
            json!({
                "id": a.get("id"),
                "siteId": sid,
                "siteName": sname,
                "name": a.get("name"),
                "enabled": en,
                "automaticCheckin": en && automatic_checkin(store, a),
                "entitlement": entitlement(Some(a), now),
            })
        })
        .collect();

    Ok(json!({
        "date": date,
        "timezone": CHECKIN_ZONE,
        "observedAt": now.to_rfc3339_opts(SecondsFormat::Millis, true),
        "checkinSummary": {
            "expected": expected_union.len(),
            "automaticExpected": expected.len(),
            "observed": today_rows.len(),
            "notRequired": not_required.len(),
            "completed": completed,
            "failed": failed,
            "unconfirmed": unconfirmed,
            "notObserved": not_observed,
            "items": today_rows,
        },
        "interventions": interventions,
        "accounts": account_summaries,
        "resourceSummary": {
            "sites": sites.len(),
            "registeredChannels": channels.len(),
            "catalogReadableChannels": catalog_ok_count,
            "verifiedModels": passed_count,
            "verificationBasis": "渠道与模型组合的已有任务验证结论，非实时可用性保证",
        },
        "coverage": coverage,
    }))
}

// --- history.mjs & calls.mjs ---

pub fn call_row_to_json(row: &rusqlite::Row<'_>) -> rusqlite::Result<Value> {
    let mut m = Map::new();
    let cols = [
        "source",
        "source_id",
        "channel_id",
        "model",
        "occurred_at",
        "result",
        "error_type",
        "latency",
        "ttft",
        "request_id",
        "token_id",
        "stream_status",
        "summary",
        "upstream_channel",
        "application",
        "input_tokens",
        "output_tokens",
        "is_stream",
        "group_name",
        "token_basis",
        "origin",
        "legacy_import",
    ];
    for (idx, col) in cols.iter().enumerate() {
        let val = match row.get_ref(idx)? {
            rusqlite::types::ValueRef::Null => Value::Null,
            rusqlite::types::ValueRef::Integer(i) => Value::Number(i.into()),
            rusqlite::types::ValueRef::Real(f) => json_num(f),
            rusqlite::types::ValueRef::Text(t) => {
                Value::String(String::from_utf8_lossy(t).into_owned())
            }
            rusqlite::types::ValueRef::Blob(b) => {
                Value::String(String::from_utf8_lossy(b).into_owned())
            }
        };
        m.insert((*col).to_string(), val);
    }
    Ok(Value::Object(m))
}

#[derive(Default)]
pub struct HistoryQuery {
    pub cursor: Option<String>,
    pub limit: Option<i64>,
    pub site_id: Option<String>,
    pub channel_id: Option<String>,
    pub model_id: Option<String>,
    pub from: Option<String>,
    pub to: Option<String>,
    pub kind: Option<String>,
}

pub fn query_history(store: &Store, q: &HistoryQuery) -> Result<Value, Problem> {
    let ids: Option<Vec<String>> = if let Some(cid) = q.channel_id.as_deref().filter(|s| !s.is_empty())
    {
        Some(vec![cid.to_string()])
    } else {
        q.site_id.as_deref().filter(|s| !s.is_empty()).map(|sid| {
            store
                .list("channel")
                .into_iter()
                .filter(|c| str_field(c, "siteId") == Some(sid))
                .filter_map(|c| non_empty_str(&c, "id").map(String::from))
                .collect()
        })
    };

    if q.kind.as_deref() == Some("operations") {
        if let Some(id_list) = &ids {
            if id_list.is_empty() {
                return paginate(Vec::new(), q.cursor.as_deref(), q.limit);
            }
            let id_set: HashSet<&str> = id_list.iter().map(String::as_str).collect();
            let mut matched = Vec::new();
            let mut stmt = store
                .db
                .prepare_cached("SELECT id,data,version FROM entities WHERE kind='operation' ORDER BY rowid")
                .map_err(Problem::internal)?;
            let rows = stmt
                .query_map([], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, i64>(2)?,
                    ))
                })
                .map_err(Problem::internal)?;
            for (oid, dstr, ver) in rows.flatten() {
                let val = Store::decode_entity(oid, &dstr, ver);
                let hit = val.get("input").is_some_and(|inp| {
                    non_empty_str(inp, "channelId").is_some_and(|c| id_set.contains(c))
                        || string_vec(inp.get("channelIds"))
                            .iter()
                            .any(|c| id_set.contains(c.as_str()))
                });
                if hit {
                    matched.push(val);
                }
            }
            return paginate(matched, q.cursor.as_deref(), q.limit);
        } else {
            let offset: i64 = q
                .cursor
                .as_deref()
                .unwrap_or("0")
                .parse()
                .map_err(|_| Problem::new(400, "分页参数不合法"))?;
            let size = q.limit.unwrap_or(50);
            if offset < 0 || !(1..=200).contains(&size) {
                return Err(Problem::new(400, "分页参数不合法"));
            }
            let fetch_limit = size + 1;
            let mut fetched = store.list_operations_where(
                "ORDER BY rowid LIMIT ? OFFSET ?",
                &[&fetch_limit, &offset],
            );
            let has_more = fetched.len() > size as usize;
            if has_more {
                fetched.truncate(size as usize);
            }
            let next_cursor = if has_more {
                Value::String((offset + size).to_string())
            } else {
                Value::Null
            };
            return Ok(json!({
                "items": fetched,
                "nextCursor": next_cursor,
            }));
        }
    }

    if q.kind.as_deref() == Some("changes") {
        if let Some(id_list) = &ids {
            if id_list.is_empty() {
                return paginate(Vec::new(), q.cursor.as_deref(), q.limit);
            }
        }
        let offset: i64 = q
            .cursor
            .as_deref()
            .unwrap_or("0")
            .parse()
            .map_err(|_| Problem::new(400, "分页参数不合法"))?;
        let size = q.limit.unwrap_or(50);
        if offset < 0 || !(1..=200).contains(&size) {
            return Err(Problem::new(400, "分页参数不合法"));
        }
        let mut sql = String::from("SELECT id,target,occurred_at,data FROM actions");
        let mut args: Vec<String> = Vec::new();
        if let Some(id_list) = &ids {
            let placeholders = vec!["?"; id_list.len()].join(",");
            sql.push_str(&format!(" WHERE target IN ({placeholders})"));
            args.extend(id_list.iter().cloned());
        }
        sql.push_str(&format!(
            " ORDER BY occurred_at DESC, rowid ASC LIMIT {} OFFSET {}",
            size + 1,
            offset
        ));
        let mut stmt = store.db.prepare(&sql).map_err(Problem::internal)?;
        let rows = stmt
            .query_map(rusqlite::params_from_iter(args.iter()), |r| {
                let id: String = r.get(0)?;
                let target: String = r.get(1)?;
                let occ: String = r.get(2)?;
                let dstr: String = r.get(3)?;
                let data = serde_json::from_str::<Value>(&dstr).unwrap_or(Value::Null);
                Ok(json!({
                    "id": id,
                    "target": target,
                    "occurred_at": occ,
                    "data": data,
                }))
            })
            .map_err(Problem::internal)?;
        let mut list: Vec<Value> = rows.flatten().collect();
        let has_more = list.len() > size as usize;
        if has_more {
            list.truncate(size as usize);
        }
        let next_cursor = if has_more {
            Value::String((offset + size).to_string())
        } else {
            Value::Null
        };
        return Ok(json!({
            "items": list,
            "nextCursor": next_cursor,
        }));
    }

    // Default: calls
    if let Some(id_list) = &ids {
        if id_list.is_empty() {
            let mut empty = paginate(Vec::new(), q.cursor.as_deref(), q.limit)?;
            if let Some(m) = empty.as_object_mut() {
                m.insert(
                    "coverage".to_string(),
                    json!("按来源保存；不同来源未确认关联的请求不能直接相加"),
                );
            }
            return Ok(empty);
        }
    }
    let offset: i64 = q
        .cursor
        .as_deref()
        .unwrap_or("0")
        .parse()
        .map_err(|_| Problem::new(400, "分页参数不合法"))?;
    let size = q.limit.unwrap_or(50);
    if offset < 0 || !(1..=200).contains(&size) {
        return Err(Problem::new(400, "分页参数不合法"));
    }
    let mut clauses: Vec<String> = Vec::new();
    let mut args: Vec<String> = Vec::new();
    if let Some(id_list) = &ids {
        let placeholders = vec!["?"; id_list.len()].join(",");
        clauses.push(format!("channel_id IN ({placeholders})"));
        args.extend(id_list.iter().cloned());
    }
    if let Some(mid) = q.model_id.as_deref().filter(|s| !s.is_empty()) {
        clauses.push("model=?".to_string());
        args.push(mid.to_string());
    }
    if let Some(fr) = q.from.as_deref().filter(|s| !s.is_empty()) {
        clauses.push("occurred_at>=?".to_string());
        args.push(fr.to_string());
    }
    if let Some(to) = q.to.as_deref().filter(|s| !s.is_empty()) {
        clauses.push("occurred_at<=?".to_string());
        args.push(to.to_string());
    }
    let where_part = if clauses.is_empty() {
        String::new()
    } else {
        format!("WHERE {}", clauses.join(" AND "))
    };
    let sql = format!(
        "SELECT source,source_id,channel_id,model,occurred_at,result,error_type,latency,ttft,request_id,token_id,stream_status,summary,upstream_channel,application,input_tokens,output_tokens,is_stream,group_name,token_basis,origin,legacy_import FROM calls {where_part} ORDER BY occurred_at DESC LIMIT {} OFFSET {}",
        size + 1,
        offset
    );
    let mut stmt = store.db.prepare(&sql).map_err(Problem::internal)?;
    let rows = stmt
        .query_map(rusqlite::params_from_iter(args.iter()), call_row_to_json)
        .map_err(Problem::internal)?;
    let mut list: Vec<Value> = rows.flatten().collect();
    let has_more = list.len() > size as usize;
    if has_more {
        list.truncate(size as usize);
    }
    let next_cursor = if has_more {
        Value::String((offset + size).to_string())
    } else {
        Value::Null
    };
    Ok(json!({
        "items": list,
        "nextCursor": next_cursor,
        "coverage": "按来源保存；不同来源未确认关联的请求不能直接相加",
    }))
}

#[derive(Default)]
pub struct CallReportQuery {
    pub days: Option<i64>,
    pub channel_id: Option<String>,
    pub model: Option<String>,
    pub application: Option<String>,
    pub source: Option<String>,
    pub origin: Option<String>,
    pub result: Option<String>,
    pub group_by: Option<String>,
    pub page: Option<i64>,
    pub limit: Option<i64>,
}

pub fn call_report(store: &Store, q: &CallReportQuery) -> Result<Value, Problem> {
    let days = q.days.unwrap_or(7);
    let origin = q.origin.as_deref().unwrap_or("live");
    let group_by = q.group_by.as_deref().unwrap_or("channel");
    let page = q.page.unwrap_or(1);
    let limit = q.limit.unwrap_or(30);

    if !(1..=90).contains(&days)
        || !matches!(origin, "live" | "history" | "all")
        || !matches!(group_by, "channel" | "model" | "application")
        || page < 1
        || !(1..=100).contains(&limit)
    {
        return Err(Problem::new(400, "参数不正确"));
    }
    if let Some(r) = &q.result {
        if !matches!(
            r.as_str(),
            "success" | "failure" | "pending" | "cancelled" | "unknown"
        ) {
            return Err(Problem::new(400, "参数不正确"));
        }
    }

    let now = Utc::now();
    let from_iso = (now - Duration::days(days)).to_rfc3339_opts(SecondsFormat::Millis, true);
    let to_iso = now.to_rfc3339_opts(SecondsFormat::Millis, true);

    let mut terms = vec!["occurred_at>=?".to_string(), "occurred_at<=?".to_string()];
    let mut args = vec![from_iso.clone(), to_iso];

    for (val_opt, col) in [
        (q.channel_id.as_deref(), "channel_id"),
        (q.model.as_deref(), "model"),
        (q.application.as_deref(), "application"),
        (q.source.as_deref(), "source"),
        (q.result.as_deref(), "result"),
    ] {
        if let Some(v) = val_opt {
            if v == "__unknown" {
                if col == "channel_id" {
                    terms.push("channel_id=''".to_string());
                } else {
                    terms.push(format!("{col} IS NULL"));
                }
            } else {
                terms.push(format!("{col}=?"));
                args.push(v.to_string());
            }
        }
    }
    if origin == "history" {
        terms.push("origin='history'".to_string());
    } else if origin == "live" {
        terms.push("(origin IS NULL OR origin!='history')".to_string());
    }
    let where_sql = terms.join(" AND ");

    let metrics_sql = "COUNT(*) AS total, SUM(result='success') AS success, SUM(result='failure') AS failure, \
        SUM(result='pending') AS pending, SUM(result='cancelled') AS cancelled, SUM(result='unknown') AS unknown, AVG(latency) AS latency, \
        AVG(CASE WHEN ttft>0 THEN ttft END) AS ttft, \
        SUM(CASE WHEN token_basis='local_estimate' THEN NULL ELSE input_tokens END) AS inputTokens, \
        SUM(CASE WHEN token_basis='local_estimate' THEN NULL ELSE output_tokens END) AS outputTokens, \
        SUM(CASE WHEN token_basis='local_estimate' THEN output_tokens END) AS estimatedOutputTokens, \
        SUM(stream_status='disconnected') AS disconnected";

    let read_metrics = |r: &rusqlite::Row<'_>, offset: usize| -> rusqlite::Result<Map<String, Value>> {
        let mut m = Map::new();
        m.insert("total".to_string(), json!(r.get::<_, i64>(offset)?));
        m.insert("success".to_string(), json!(r.get::<_, Option<i64>>(offset + 1)?));
        m.insert("failure".to_string(), json!(r.get::<_, Option<i64>>(offset + 2)?));
        m.insert("pending".to_string(), json!(r.get::<_, Option<i64>>(offset + 3)?));
        m.insert("cancelled".to_string(), json!(r.get::<_, Option<i64>>(offset + 4)?));
        m.insert("unknown".to_string(), json!(r.get::<_, Option<i64>>(offset + 5)?));
        m.insert(
            "latency".to_string(),
            r.get::<_, Option<f64>>(offset + 6)?
                .map(json_num)
                .unwrap_or(Value::Null),
        );
        m.insert(
            "ttft".to_string(),
            r.get::<_, Option<f64>>(offset + 7)?
                .map(json_num)
                .unwrap_or(Value::Null),
        );
        m.insert("inputTokens".to_string(), json!(r.get::<_, Option<i64>>(offset + 8)?));
        m.insert("outputTokens".to_string(), json!(r.get::<_, Option<i64>>(offset + 9)?));
        m.insert(
            "estimatedOutputTokens".to_string(),
            json!(r.get::<_, Option<i64>>(offset + 10)?),
        );
        m.insert("disconnected".to_string(), json!(r.get::<_, Option<i64>>(offset + 11)?));
        Ok(m)
    };

    let summary_sql = format!(
        "SELECT {metrics_sql}, SUM(channel_id='') AS unlinked, SUM(application IS NULL) AS unknownApplication FROM calls WHERE {where_sql}"
    );
    let summary = store
        .db
        .query_row(
            &summary_sql,
            rusqlite::params_from_iter(args.iter()),
            |r| {
                let mut m = read_metrics(r, 0)?;
                m.insert("unlinked".to_string(), json!(r.get::<_, Option<i64>>(12)?));
                m.insert(
                    "unknownApplication".to_string(),
                    json!(r.get::<_, Option<i64>>(13)?),
                );
                Ok(Value::Object(m))
            },
        )
        .map_err(Problem::internal)?;

    let column = match group_by {
        "model" => "model",
        "application" => "application",
        _ => "channel_id",
    };
    let names: HashMap<String, String> = store
        .list("channel")
        .into_iter()
        .filter_map(|c| {
            Some((
                non_empty_str(&c, "id")?.to_string(),
                str_field(&c, "name").unwrap_or("").to_string(),
            ))
        })
        .collect();

    let groups_sql = format!(
        "SELECT {column} AS name, {metrics_sql} FROM calls WHERE {where_sql} GROUP BY {column} ORDER BY total DESC LIMIT 500"
    );
    let mut g_stmt = store.db.prepare(&groups_sql).map_err(Problem::internal)?;
    let groups: Vec<Value> = g_stmt
        .query_map(rusqlite::params_from_iter(args.iter()), |r| {
            let name: Option<String> = r.get(0)?;
            let mut m = Map::new();
            m.insert("name".to_string(), json!(name));
            for (k, v) in read_metrics(r, 1)? {
                m.insert(k, v);
            }
            let label = if group_by == "channel" {
                name.as_deref()
                    .and_then(|id| names.get(id))
                    .cloned()
                    .unwrap_or_else(|| "待关联渠道".to_string())
            } else {
                name.filter(|s| !s.is_empty())
                    .unwrap_or_else(|| "未关联应用".to_string())
            };
            m.insert("label".to_string(), json!(label));
            Ok(Value::Object(m))
        })
        .map_err(Problem::internal)?
        .flatten()
        .collect();

    let items_sql = format!(
        "SELECT source,source_id,channel_id,model,occurred_at,result,error_type,latency,ttft,request_id,token_id,stream_status,summary,upstream_channel,application,input_tokens,output_tokens,is_stream,group_name,token_basis,origin,legacy_import FROM calls WHERE {where_sql} ORDER BY occurred_at DESC, source,source_id DESC LIMIT {} OFFSET {}",
        limit,
        (page - 1) * limit
    );
    let mut i_stmt = store.db.prepare(&items_sql).map_err(Problem::internal)?;
    let items: Vec<Value> = i_stmt
        .query_map(rusqlite::params_from_iter(args.iter()), |r| {
            let mut v = call_row_to_json(r)?;
            let cid = str_field(&v, "channel_id").unwrap_or("");
            let cname = names
                .get(cid)
                .cloned()
                .unwrap_or_else(|| "待关联渠道".to_string());
            if let Some(m) = v.as_object_mut() {
                m.insert("channelName".to_string(), json!(cname));
            }
            Ok(v)
        })
        .map_err(Problem::internal)?
        .flatten()
        .collect();

    let coverage: Vec<Value> = store
        .setting("sources")
        .and_then(|v| v.as_array().cloned())
        .unwrap_or_default()
        .into_iter()
        .filter(|s| matches!(str_field(s, "kind"), Some("newapi" | "cpa" | "sillytavern")))
        .map(|s| {
            let mut m = Map::new();
            for k in ["id", "name", "last", "error", "coverage"] {
                if let Some(val) = s.get(k) {
                    m.insert(k.to_string(), val.clone());
                }
            }
            Value::Object(m)
        })
        .collect();

    let models_opt: Vec<String> = store
        .db
        .prepare_cached("SELECT DISTINCT model FROM calls WHERE occurred_at>=? ORDER BY model LIMIT 500")
        .ok()
        .and_then(|mut st| {
            st.query_map(params![from_iso], |r| r.get::<_, String>(0))
                .ok()
                .map(|rows| rows.flatten().collect())
        })
        .unwrap_or_default();
    let apps_opt: Vec<String> = store
        .db
        .prepare_cached(
            "SELECT DISTINCT application FROM calls WHERE occurred_at>=? AND application IS NOT NULL ORDER BY application LIMIT 500",
        )
        .ok()
        .and_then(|mut st| {
            st.query_map(params![from_iso], |r| r.get::<_, String>(0))
                .ok()
                .map(|rows| rows.flatten().collect())
        })
        .unwrap_or_default();

    Ok(json!({
        "summary": summary,
        "groups": groups,
        "items": items,
        "page": page,
        "limit": limit,
        "coverage": coverage,
        "options": {
            "models": models_opt,
            "applications": apps_opt,
        },
    }))
}

// --- channel-pools.mjs ---

pub fn validate_pool(store: &Store, pool: &Value) -> Result<Value, Problem> {
    let scope = str_field(pool, "scope").unwrap_or("all_eligible");
    let raw_ids = string_vec(pool.get("channelIds"));
    if scope == "selected" && raw_ids.is_empty() {
        return Err(Problem::new(400, "指定渠道池至少选择一个渠道"));
    }
    let mut check_ids: HashSet<String> = raw_ids.iter().cloned().collect();
    if let Some(cp) = pool.get("channelPriorities").and_then(Value::as_object) {
        for k in cp.keys() {
            check_ids.insert(k.clone());
        }
    }
    for id in check_ids {
        store.require("channel", &id)?;
    }
    let mut deduped = Vec::new();
    for id in raw_ids {
        if !deduped.contains(&id) {
            deduped.push(id);
        }
    }
    let mut out = pool.as_object().cloned().unwrap_or_default();
    out.insert("channelIds".to_string(), json!(deduped));
    Ok(Value::Object(out))
}

pub fn pool_candidates(
    store: &Store,
    pool: &Value,
    task: &Value,
    excluded: &[String],
    now_ms: i64,
) -> Vec<Value> {
    if pool.get("enabled").and_then(Value::as_bool) == Some(false) {
        return Vec::new();
    }
    let offerings = store.list("offering");
    let channels = store.list("channel");
    let links: HashMap<String, Value> = store
        .list("targetLink")
        .into_iter()
        .filter(|x| str_field(x, "target") == Some("newapi"))
        .filter_map(|x| {
            let s = non_empty_str(&x, "subject")?.to_string();
            Some((s, x))
        })
        .collect();
    let excluded_set: HashSet<&str> = excluded.iter().map(String::as_str).collect();
    let required = string_vec(task.get("requiredCapabilities"));
    let scope = str_field(pool, "scope").unwrap_or("all_eligible");
    let selected_ids: HashSet<String> = string_vec(pool.get("channelIds")).into_iter().collect();
    let cooldown_ms = pool
        .get("cooldownMinutes")
        .and_then(Value::as_i64)
        .unwrap_or(30)
        * 60_000;
    let allow_unverified = pool
        .get("allowUnverified")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let now_dt = DateTime::from_timestamp_millis(now_ms).unwrap_or_else(Utc::now);

    static NON_CHAT_RE: OnceLock<Regex> = OnceLock::new();
    let non_chat_re = NON_CHAT_RE.get_or_init(|| {
        Regex::new(r"(?i)embedding|rerank|(?:^|[/_-])(?:tts|whisper|dall-e|gpt-image|flux|veo|sora)(?:$|[-_/.])")
            .unwrap()
    });

    let mut candidates = Vec::new();
    for c in &channels {
        let cid = str_field(c, "id").unwrap_or("");
        if scope == "selected" && !selected_ids.contains(cid) {
            continue;
        }
        let mgmt_state = c.get("management").and_then(|m| str_field(m, "state")).unwrap_or("");
        let avail = non_empty_str(c, "availability");
        if c.get("enabled").and_then(Value::as_bool) != Some(true)
            || non_empty_str(c, "credentialId").is_none()
            || !eligible(store, c, false)
            || gateway_block(c).is_some()
            || task_block(c, task).is_some()
            || non_empty_str(c, "protocol").unwrap_or("OpenAI") != "OpenAI"
            || matches!(mgmt_state, "paused" | "closed" | "removed")
            || (avail.is_some() && avail != Some("可用"))
        {
            continue;
        }
        let Some(account) = non_empty_str(c, "accountId").and_then(|aid| store.get("account", aid))
        else {
            continue;
        };
        let rights = entitlement(Some(&account), now_dt);
        if account.get("enabled").and_then(Value::as_bool) == Some(false)
            || is_truthy(account.get("mergedInto"))
            || rights.get("available").and_then(Value::as_bool) != Some(true)
            || rights.get("balanceCurrent").and_then(Value::as_bool) != Some(true)
        {
            continue;
        }
        let version = c.get("connectionVersion").and_then(Value::as_i64).unwrap_or(1);
        let known: Vec<&Value> = offerings
            .iter()
            .filter(|o| str_field(o, "channelId") == Some(cid))
            .collect();
        let channel_cooled = known.iter().any(|o| {
            let Some(pf) = o.get("poolFailure") else {
                return false;
            };
            matches!(str_field(pf, "errorType"), Some("key" | "account" | "quota"))
                && pf.get("connectionVersion").and_then(Value::as_i64) == Some(version)
                && non_empty_str(pf, "at")
                    .and_then(parse_iso_ms)
                    .is_some_and(|at| now_ms - at < cooldown_ms)
        });
        if channel_cooled {
            continue;
        }

        let mut models = Vec::new();
        for m in string_vec(c.get("models")) {
            if !models.contains(&m) {
                models.push(m);
            }
        }
        for o in &known {
            if o.get("catalog")
                .and_then(|cat| cat.get("present"))
                .and_then(Value::as_bool)
                == Some(true)
            {
                if let Some(m) = non_empty_str(o, "modelId") {
                    if !models.iter().any(|x| x == m) {
                        models.push(m.to_string());
                    }
                }
            }
        }

        for model_id in models {
            let oid = format!("{cid}:{model_id}");
            let fallback_o = json!({ "id": oid, "channelId": cid, "modelId": model_id });
            let o = known
                .iter()
                .copied()
                .find(|x| str_field(x, "modelId") == Some(model_id.as_str()))
                .unwrap_or(&fallback_o);
            if excluded_set.contains(oid.as_str())
                || o.get("catalog")
                    .and_then(|cat| cat.get("present"))
                    .and_then(Value::as_bool)
                    == Some(false)
                || non_chat_re.is_match(&model_id)
            {
                continue;
            }
            let proof = o
                .get("capabilityEvidence")
                .filter(|ce| ce.get("connectionVersion").and_then(Value::as_i64) == Some(version))
                .or_else(|| {
                    o.get("verification").filter(|v| {
                        str_field(v, "result") == Some("success")
                            && v.get("connectionVersion").and_then(Value::as_i64).unwrap_or(1)
                                == version
                    })
                });
            let mut caps_map = proof
                .and_then(|p| p.get("capabilities").or_else(|| p.get("acceptanceChecks")))
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            if let Some(recheck_ms) = proof
                .and_then(|p| non_empty_str(p, "recheckAfter"))
                .and_then(parse_iso_ms)
            {
                if now_ms >= recheck_ms {
                    caps_map.retain(|_, v| v.as_bool() != Some(false));
                }
            }
            if required
                .iter()
                .any(|name| caps_map.get(name).and_then(Value::as_bool) == Some(false))
            {
                continue;
            }
            let needs_validation = required
                .iter()
                .any(|name| caps_map.get(name).and_then(Value::as_bool) != Some(true));
            if needs_validation && !allow_unverified {
                continue;
            }
            if let Some(pf) = o.get("poolFailure") {
                if pf.get("connectionVersion").and_then(Value::as_i64) == Some(version)
                    && non_empty_str(pf, "at")
                        .and_then(parse_iso_ms)
                        .is_some_and(|at| now_ms - at < cooldown_ms)
                {
                    continue;
                }
            }
            let eff_prio = pool
                .get("channelPriorities")
                .and_then(|cp| cp.get(cid))
                .and_then(Value::as_i64)
                .or_else(|| {
                    links
                        .get(cid)
                        .and_then(|l| l.get("snapshot"))
                        .and_then(|s| s.get("priority"))
                        .and_then(Value::as_i64)
                })
                .or_else(|| {
                    c.get("sourceObservation")
                        .and_then(|s| s.get("priority"))
                        .and_then(Value::as_i64)
                })
                .or_else(|| c.get("priority").and_then(Value::as_i64))
                .or_else(|| {
                    o.get("applied")
                        .and_then(|a| a.get("priority"))
                        .and_then(Value::as_i64)
                })
                .unwrap_or(0);
            let mod_prio = pool
                .get("modelPriorities")
                .and_then(|mp| mp.get(&model_id))
                .and_then(Value::as_i64)
                .unwrap_or(0);

            candidates.push(json!({
                "channelId": cid,
                "modelId": model_id,
                "offeringId": oid,
                "channelName": c.get("name"),
                "priority": eff_prio,
                "modelPriority": mod_prio,
                "needsValidation": needs_validation,
                "daily": rights.get("daily"),
                "expiresAt": rights.get("expiresAt"),
                "lastSelectedAt": o.get("lastPoolSelectionAt").filter(|v| !v.is_null()).cloned().unwrap_or(Value::Null),
            }));
        }
    }

    candidates.sort_by(|a, b| {
        let pa = a.get("priority").and_then(Value::as_i64).unwrap_or(0);
        let pb = b.get("priority").and_then(Value::as_i64).unwrap_or(0);
        let mpa = a.get("modelPriority").and_then(Value::as_i64).unwrap_or(0);
        let mpb = b.get("modelPriority").and_then(Value::as_i64).unwrap_or(0);
        let da = i32::from(a.get("daily").and_then(Value::as_bool).unwrap_or(false));
        let db = i32::from(b.get("daily").and_then(Value::as_bool).unwrap_or(false));
        let ea = non_empty_str(a, "expiresAt")
            .and_then(parse_iso_ms)
            .unwrap_or(i64::MAX);
        let eb = non_empty_str(b, "expiresAt")
            .and_then(parse_iso_ms)
            .unwrap_or(i64::MAX);
        let la = non_empty_str(a, "lastSelectedAt")
            .and_then(parse_iso_ms)
            .unwrap_or(0);
        let lb = non_empty_str(b, "lastSelectedAt")
            .and_then(parse_iso_ms)
            .unwrap_or(0);
        let oa = str_field(a, "offeringId").unwrap_or("");
        let ob = str_field(b, "offeringId").unwrap_or("");
        pb.cmp(&pa)
            .then_with(|| mpb.cmp(&mpa))
            .then_with(|| db.cmp(&da))
            .then_with(|| ea.cmp(&eb))
            .then_with(|| la.cmp(&lb))
            .then_with(|| locale_cmp(oa, ob))
    });
    candidates
}

pub fn normalize_binding(store: &Store, input: &Value) -> Result<Value, Problem> {
    let enabled = input.get("enabled").and_then(Value::as_bool).unwrap_or(true);
    let val_only = input
        .get("validationOnly")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if let Some(pool_id) = non_empty_str(input, "poolId") {
        let pool = store.require("channelPool", pool_id)?;
        if enabled && pool.get("enabled").and_then(Value::as_bool) == Some(false) {
            return Err(Problem::new(409, "渠道池已停用"));
        }
        if val_only {
            return Err(Problem::new(
                400,
                "渠道池用于正常任务；单模型预览使用独立验证绑定",
            ));
        }
        let mut out = input.as_object().cloned().unwrap_or_default();
        out.shift_remove("channelId");
        out.shift_remove("modelId");
        out.shift_remove("discoverNewModels");
        out.insert("unavailable".to_string(), json!("skip"));
        return Ok(Value::Object(out));
    }
    if non_empty_str(input, "channelId").is_none() || non_empty_str(input, "modelId").is_none() {
        return Err(Problem::new(400, "请选择渠道池"));
    }
    if !val_only && enabled {
        return Err(Problem::new(
            400,
            "正常 cron 应绑定渠道池，请到渠道池与任务中配置",
        ));
    }
    Ok(input.clone())
}

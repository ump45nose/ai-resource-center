use crate::auth::AuthContext;
use crate::canonical::{now_iso, parse_iso_ms, sha256_hex};
use crate::channel_rules::{
    is_removed, is_truthy, non_empty_str, rp_channels, save_hub_key, str_field, string_vec,
};
use crate::domain::{canonical_api, day_key_iso, error_label, next_reset, url_origin};
use crate::errors::{public_value, Problem};
use crate::policy_health::{observe_checkin_health, reconcile_checkin_balances};
use crate::resources::{create_channel, ensure_site, reconcile_account_state};
use crate::store::Store;
use crate::upstream;
use chrono::Utc;
use rusqlite::{params, OptionalExtension};
use serde_json::{json, Map, Value};
use uuid::Uuid;

pub fn receipt<F>(
    store: &mut Store,
    source: &str,
    event_id: &str,
    action: F,
) -> Result<Value, Problem>
where
    F: FnOnce(&mut Store) -> Result<Value, Problem>,
{
    store.transaction(|store| {
        let existing: Option<String> = store
            .db
            .prepare_cached("SELECT data FROM receipts WHERE source=? AND event_id=?")
            .map_err(Problem::internal)?
            .query_row(params![source, event_id], |r| r.get(0))
            .optional()
            .map_err(Problem::internal)?;
        if let Some(dstr) = existing {
            return serde_json::from_str(&dstr).map_err(Problem::internal);
        }
        let result = action(store)?;
        let encoded = serde_json::to_string(&result).map_err(Problem::internal)?;
        store
            .db
            .prepare_cached("INSERT INTO receipts VALUES(?,?,?)")
            .map_err(Problem::internal)?
            .execute(params![source, event_id, encoded])
            .map_err(Problem::internal)?;
        Ok(result)
    })
}

#[derive(Default)]
pub struct CallFields {
    pub error_type: Option<String>,
    pub latency_ms: Option<f64>,
    pub ttft_ms: Option<f64>,
    pub request_id: Option<String>,
    pub token_id: Option<String>,
    pub stream_status: Option<String>,
    pub summary: Option<String>,
    pub upstream_channel: Option<String>,
    pub application: Option<String>,
    pub input_tokens: Option<i64>,
    pub output_tokens: Option<i64>,
    pub is_stream: Option<i64>,
    pub group: Option<String>,
    pub token_basis: Option<String>,
    pub origin: Option<String>,
}

#[allow(clippy::too_many_arguments)]
pub fn record_call(
    store: &mut Store,
    source: &str,
    id: &str,
    channel_id: Option<&str>,
    model_id: &str,
    occurred_at: &str,
    result: &str,
    fields: &CallFields,
) -> Result<(), Problem> {
    let origin = fields.origin.as_deref().unwrap_or("live");
    store
        .db
        .prepare_cached(
            "INSERT INTO calls(
                source,source_id,channel_id,model,occurred_at,result,error_type,latency,ttft,
                request_id,token_id,stream_status,summary,upstream_channel,application,
                input_tokens,output_tokens,is_stream,group_name,token_basis,origin,legacy_import
            ) VALUES(?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,0)
            ON CONFLICT(source,source_id) DO UPDATE SET
                channel_id=excluded.channel_id,model=excluded.model,occurred_at=excluded.occurred_at,
                result=excluded.result,error_type=excluded.error_type,latency=excluded.latency,
                ttft=excluded.ttft,request_id=excluded.request_id,token_id=excluded.token_id,
                stream_status=excluded.stream_status,summary=excluded.summary,
                upstream_channel=excluded.upstream_channel,application=excluded.application,
                input_tokens=excluded.input_tokens,output_tokens=excluded.output_tokens,
                is_stream=excluded.is_stream,group_name=excluded.group_name,
                token_basis=excluded.token_basis,origin=excluded.origin,legacy_import=excluded.legacy_import",
        )
        .map_err(Problem::internal)?
        .execute(params![
            source,
            id,
            channel_id.unwrap_or(""),
            model_id,
            occurred_at,
            result,
            fields.error_type,
            fields.latency_ms,
            fields.ttft_ms,
            fields.request_id,
            fields.token_id,
            fields.stream_status,
            fields.summary,
            fields.upstream_channel,
            fields.application,
            fields.input_tokens,
            fields.output_tokens,
            fields.is_stream,
            fields.group,
            fields.token_basis,
            origin,
        ])
        .map_err(Problem::internal)?;
    Ok(())
}

pub fn ingest_accounts(
    store: &mut Store,
    source: &str,
    events: &[Value],
) -> Result<Value, Problem> {
    let mut balances: Vec<String> = Vec::new();
    let result = store.transaction(|store| {
        let mut acknowledged_ids = Vec::new();
        for e in events {
            let ev_id_raw = str_field(e, "eventId").unwrap_or("");
            let full_event_id = format!("{source}:{ev_id_raw}");
            let exists: Option<String> = store
                .db
                .prepare_cached("SELECT id FROM events WHERE id=?")
                .map_err(Problem::internal)?
                .query_row(params![full_event_id], |r| r.get(0))
                .optional()
                .map_err(Problem::internal)?;
            if exists.is_some() {
                acknowledged_ids.push(Value::String(ev_id_raw.to_string()));
                continue;
            }
            let kind = str_field(e, "kind").unwrap_or("");
            if kind == "checkin" && non_empty_str(e, "result").is_none() {
                return Err(Problem::new(400, "签到事件缺少结果"));
            }
            let site_input = e.get("site").cloned().unwrap_or_else(|| json!({}));
            let site = ensure_site(store, &site_input, source)?;
            let site_id = str_field(&site, "id").unwrap_or("").to_string();

            let ext_acct_id = str_field(e, "accountId").unwrap_or("");
            let mapped_id = store.ref_get(source, "account", ext_acct_id);
            let old = mapped_id.as_deref().and_then(|id| store.get("account", id));

            let occ_at = str_field(e, "occurredAt").unwrap_or("");
            let fresh = match old.as_ref().and_then(|o| non_empty_str(o, "confirmedAt")).and_then(parse_iso_ms) {
                None => true,
                Some(old_ms) => parse_iso_ms(occ_at).is_some_and(|new_ms| new_ms >= old_ms),
            };

            let mut acct_map = match &old {
                Some(Value::Object(m)) => m.clone(),
                _ => {
                    let mut m = Map::new();
                    m.insert("id".to_string(), json!(Uuid::new_v4().to_string()));
                    m.insert("siteId".to_string(), json!(site_id));
                    m.insert(
                        "name".to_string(),
                        e.get("name").cloned().unwrap_or_else(|| json!("")),
                    );
                    m.insert("source".to_string(), json!(source));
                    m.insert("sourceId".to_string(), json!(ext_acct_id));
                    m.insert("balance".to_string(), Value::Null);
                    m.insert("quota".to_string(), json!("long"));
                    m.insert("benefit".to_string(), json!({}));
                    m
                }
            };
            let acct_id = acct_map
                .get("id")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();

            if fresh && e.as_object().is_some_and(|m| m.contains_key("balance")) {
                let bal_val = e.get("balance").cloned().unwrap_or(Value::Null);
                let old_conf = old.as_ref().and_then(|o| str_field(o, "confirmedAt"));
                if !bal_val.is_null() && Some(occ_at) != old_conf {
                    balances.push(acct_id.clone());
                }
                let unit = non_empty_str(e, "unit")
                    .map(String::from)
                    .or_else(|| {
                        acct_map
                            .get("unit")
                            .and_then(Value::as_str)
                            .filter(|s| !s.is_empty())
                            .map(String::from)
                    })
                    .unwrap_or_else(|| "待确认".to_string());
                acct_map.insert("balance".to_string(), bal_val);
                acct_map.insert("unit".to_string(), json!(unit));
                acct_map.insert("confirmedAt".to_string(), json!(occ_at));
                if let Some(em) = e.as_object() {
                    if let Some(db) = em.get("dailyBalance") {
                        acct_map.insert("dailyBalance".to_string(), db.clone());
                    }
                    if let Some(lb) = em.get("longBalance") {
                        acct_map.insert("longBalance".to_string(), lb.clone());
                    }
                }
                if acct_map.get("quota").and_then(Value::as_str) == Some("daily") {
                    if let Some(ben) = acct_map.get("benefit") {
                        if let (Some(tz), Some(reset_at)) =
                            (non_empty_str(ben, "tz"), non_empty_str(ben, "resetAt"))
                        {
                            let vu = next_reset(occ_at, tz, reset_at)
                                .map_err(|err| Problem::new(400, err))?;
                            acct_map.insert("validUntil".to_string(), json!(vu));
                        }
                    }
                }
            }

            let prev_obs = acct_map.get("observedAt").and_then(Value::as_str);
            if prev_obs.is_none_or(|p| p.is_empty() || occ_at >= p) {
                let st = non_empty_str(e, "status")
                    .map(String::from)
                    .or_else(|| {
                        acct_map
                            .get("status")
                            .and_then(Value::as_str)
                            .filter(|s| !s.is_empty())
                            .map(String::from)
                    })
                    .unwrap_or_else(|| "正常".to_string());
                acct_map.insert("observedAt".to_string(), json!(occ_at));
                acct_map.insert("status".to_string(), json!(st));
            }

            let next_ver = old
                .as_ref()
                .and_then(|o| o.get("version").and_then(Value::as_i64))
                .map(|v| v + 1)
                .unwrap_or(1);
            acct_map.insert("version".to_string(), json!(next_ver));
            store.put("account", Value::Object(acct_map.clone()))?;
            store.ref_set(source, "account", ext_acct_id, &acct_id)?;

            let tz = non_empty_str(e, "timezone")
                .or_else(|| acct_map.get("benefit").and_then(|b| non_empty_str(b, "tz")))
                .unwrap_or("Asia/Shanghai");
            let bdate = non_empty_str(e, "businessDate")
                .map(String::from)
                .unwrap_or_else(|| day_key_iso(occ_at, tz));

            let mut ev_data = e.as_object().cloned().unwrap_or_default();
            ev_data.insert("source".to_string(), json!(source));
            let ev_json = serde_json::to_string(&Value::Object(ev_data)).map_err(Problem::internal)?;
            store
                .db
                .prepare_cached("INSERT INTO events VALUES(?,?,?,?,?)")
                .map_err(Problem::internal)?
                .execute(params![full_event_id, acct_id, occ_at, bdate, ev_json])
                .map_err(Problem::internal)?;

            acknowledged_ids.push(Value::String(ev_id_raw.to_string()));
            if kind == "checkin" {
                observe_checkin_health(store, &acct_id, e, true)?;
            }
        }
        store.set_setting(&format!("received:{source}"), &json!(now_iso()))?;
        Ok(json!({ "acknowledgedIds": acknowledged_ids }))
    })?;

    let extra = reconcile_checkin_balances(store, &balances)?;
    balances.extend(extra);
    reconcile_account_state(store, &balances)?;
    Ok(result)
}

// --- hub-ingest.mjs ---

fn is_newer(at: &str, previous: Option<&str>) -> bool {
    let Some(prev_ms) = previous.and_then(parse_iso_ms) else {
        return true;
    };
    parse_iso_ms(at).is_some_and(|at_ms| at_ms >= prev_ms)
}

pub fn hub_sync_state(store: &Store, source: &str) -> Value {
    let accounts: Vec<Value> = store
        .list("account")
        .into_iter()
        .filter(|a| {
            let obs = a.get("sourceObservation");
            obs.and_then(|o| str_field(o, "source")) == Some(source)
                && obs.and_then(|o| o.get("present")).and_then(Value::as_bool) != Some(false)
                && !is_truthy(a.get("mergedInto"))
        })
        .collect();

    let keys: Vec<Value> = accounts
        .iter()
        .flat_map(|a| {
            a.get("hubKeys")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default()
        })
        .filter(|k| {
            str_field(k, "source") == Some(source)
                && k.get("present").and_then(Value::as_bool) != Some(false)
        })
        .collect();

    let mut m = store
        .setting(&format!("hubSync:{source}"))
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default();

    let acct_cnt = accounts
        .iter()
        .filter(|a| {
            a.get("sourceObservation")
                .and_then(|o| str_field(o, "siteType"))
                != Some("credential-profile")
        })
        .count();
    let prof_cnt = accounts
        .iter()
        .filter(|a| {
            a.get("sourceObservation")
                .and_then(|o| str_field(o, "siteType"))
                == Some("credential-profile")
        })
        .count();
    let bal_cnt = accounts
        .iter()
        .filter(|a| a.get("balance").is_some_and(|v| !v.is_null()))
        .count();
    let cred_cnt = keys
        .iter()
        .filter(|k| non_empty_str(k, "credentialId").is_some())
        .count();
    let miss_cnt = keys
        .iter()
        .filter(|k| non_empty_str(k, "credentialId").is_none())
        .count();
    let err_cnt = accounts
        .iter()
        .filter(|a| {
            a.get("keySync")
                .and_then(|ks| non_empty_str(ks, "error"))
                .is_some()
        })
        .count();
    let pend_cnt = accounts
        .iter()
        .filter(|a| {
            let obs = a.get("sourceObservation");
            obs.and_then(|o| o.get("enabled")).and_then(Value::as_bool) != Some(false)
                && !is_truthy(a.get("keySync"))
                && obs.and_then(|o| str_field(o, "siteType")) != Some("credential-profile")
        })
        .count();

    m.insert("accounts".to_string(), json!(acct_cnt));
    m.insert("profiles".to_string(), json!(prof_cnt));
    m.insert("balances".to_string(), json!(bal_cnt));
    m.insert("credentials".to_string(), json!(cred_cnt));
    m.insert("missingCredentials".to_string(), json!(miss_cnt));
    m.insert("keyReadErrors".to_string(), json!(err_cnt));
    m.insert("keyReadPending".to_string(), json!(pend_cnt));
    Value::Object(m)
}

fn new_hub_account(store: &Store, account: &Value, source: &str) -> bool {
    let Some(site_id) = non_empty_str(account, "siteId") else {
        return false;
    };
    let Some(site) = store.get("site", site_id) else {
        return false;
    };
    if site.get("removed").and_then(Value::as_bool) == Some(true)
        || is_truthy(site.get("mergedInto"))
        || site.get("resourceExcluded").and_then(Value::as_bool) == Some(true)
        || is_truthy(site.get("curation"))
    {
        return false;
    }
    let sources = string_vec(site.get("sources"));
    if sources.is_empty() || !sources.iter().all(|s| s == source) {
        return false;
    }
    if is_truthy(account.get("mergedInto"))
        || account.get("enabled").and_then(Value::as_bool) == Some(false)
    {
        return false;
    }
    let Some(obs) = account.get("sourceObservation") else {
        return false;
    };
    if str_field(obs, "source") != Some(source)
        || obs.get("present").and_then(Value::as_bool) == Some(false)
        || obs.get("enabled").and_then(Value::as_bool) == Some(false)
        || matches!(
            str_field(obs, "siteType"),
            Some("browser-recipe" | "credential-profile")
        )
    {
        return false;
    }
    if store.list("channel").iter().any(|c| {
        str_field(c, "siteId") == Some(site_id) && !is_truthy(c.get("mergedInto"))
    }) {
        return false;
    }
    let site_orig = non_empty_str(&site, "url").and_then(url_origin);
    if store
        .list("bookmark-import")
        .iter()
        .any(|j| non_empty_str(j, "origin").map(String::from) == site_orig)
    {
        return false;
    }
    true
}

fn provisioning_accounts(store: &Store, source: &str) -> Vec<String> {
    if !upstream::distribution_config(store, "newapi")
        .map(|c| c.get("enabled").and_then(Value::as_bool) == Some(true))
        .unwrap_or(false)
    {
        return Vec::new();
    }
    store
        .list("account")
        .into_iter()
        .filter(|a| {
            new_hub_account(store, a, source)
                && !a
                    .get("hubKeys")
                    .and_then(Value::as_array)
                    .is_some_and(|ks| {
                        ks.iter()
                            .any(|k| k.get("present").and_then(Value::as_bool) != Some(false))
                    })
        })
        .filter_map(|a| {
            a.get("sourceObservation")
                .and_then(|o| non_empty_str(o, "externalId"))
                .map(String::from)
        })
        .collect()
}

pub fn ingest_hub_inventory(
    store: &mut Store,
    source: &str,
    p: &Value,
) -> Result<Value, Problem> {
    let event_id = str_field(p, "eventId").unwrap_or("");
    let occurred_at = str_field(p, "occurredAt").unwrap_or("");
    let device_id = str_field(p, "deviceId").unwrap_or("");
    let accounts = p
        .get("accounts")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let removed_ids = string_vec(p.get("removedAccountIds"));

    let mut balances: Vec<String> = Vec::new();
    let mut res = receipt(store, source, event_id, |store| {
        let mut created = 0i64;
        let mut updated = 0i64;
        for row in &accounts {
            let row_id = str_field(row, "id").unwrap_or("");
            let mapped = store.ref_get(source, "account", row_id);
            let old = mapped.as_deref().and_then(|id| store.get("account", id));
            let row_site = row.get("site").cloned().unwrap_or_else(|| json!({}));
            let site = match &old {
                Some(o) => store.require("site", str_field(o, "siteId").unwrap_or(""))?,
                None => ensure_site(store, &row_site, source)?,
            };
            let site_id = str_field(&site, "id").unwrap_or("").to_string();
            if !is_truthy(site.get("curation"))
                && non_empty_str(&site, "checkinUrl").is_none()
                && non_empty_str(&row_site, "checkinUrl").is_some()
            {
                let mut sm = site.as_object().cloned().unwrap_or_default();
                sm.insert(
                    "checkinUrl".to_string(),
                    row_site.get("checkinUrl").cloned().unwrap_or(Value::Null),
                );
                store.put("site", Value::Object(sm))?;
            }

            let row_obs_at = str_field(row, "observedAt").unwrap_or("");
            let old_conf = old.as_ref().and_then(|o| non_empty_str(o, "confirmedAt"));
            let fresh = is_newer(row_obs_at, old_conf);

            let mut am = match &old {
                Some(Value::Object(m)) => m.clone(),
                _ => {
                    let mut m = Map::new();
                    m.insert("id".to_string(), json!(Uuid::new_v4().to_string()));
                    m.insert("siteId".to_string(), json!(site_id));
                    m.insert(
                        "name".to_string(),
                        row.get("name").cloned().unwrap_or_else(|| json!("")),
                    );
                    m.insert("source".to_string(), json!(source));
                    m.insert("sourceId".to_string(), json!(row_id));
                    m.insert("quota".to_string(), json!("long"));
                    m.insert("benefit".to_string(), json!({}));
                    m
                }
            };

            let row_bal = row.get("balance").cloned().unwrap_or(Value::Null);
            if fresh && !row_bal.is_null() {
                am.insert("balance".to_string(), row_bal.clone());
                am.insert(
                    "unit".to_string(),
                    row.get("unit").cloned().unwrap_or_else(|| json!("")),
                );
                am.insert("confirmedAt".to_string(), json!(row_obs_at));
                if let Some(rm) = row.as_object() {
                    if let Some(db) = rm.get("dailyBalance") {
                        am.insert("dailyBalance".to_string(), db.clone());
                    }
                    if let Some(lb) = rm.get("longBalance") {
                        am.insert("longBalance".to_string(), lb.clone());
                    }
                }
            } else if old.is_none() {
                am.insert("balance".to_string(), Value::Null);
                am.insert(
                    "unit".to_string(),
                    row.get("unit").cloned().unwrap_or_else(|| json!("")),
                );
            }

            let old_src_obs = old.as_ref().and_then(|o| o.get("sourceObservation"));
            let old_src_at = old_src_obs.and_then(|o| non_empty_str(o, "observedAt"));
            let next_src_obs = if !is_newer(occurred_at, old_src_at) {
                old_src_obs.cloned().unwrap_or(Value::Null)
            } else {
                let mut om = old_src_obs
                    .and_then(Value::as_object)
                    .cloned()
                    .unwrap_or_default();
                om.insert("source".to_string(), json!(source));
                om.insert("externalId".to_string(), json!(row_id));
                om.insert(
                    "name".to_string(),
                    row.get("name").cloned().unwrap_or(Value::Null),
                );
                om.insert(
                    "siteName".to_string(),
                    row_site.get("name").cloned().unwrap_or(Value::Null),
                );
                om.insert(
                    "siteUrl".to_string(),
                    row_site.get("url").cloned().unwrap_or(Value::Null),
                );
                om.insert(
                    "checkinUrl".to_string(),
                    row_site
                        .get("checkinUrl")
                        .filter(|v| !v.is_null())
                        .cloned()
                        .unwrap_or(Value::Null),
                );
                om.insert(
                    "siteType".to_string(),
                    row.get("siteType").cloned().unwrap_or(Value::Null),
                );
                om.insert(
                    "enabled".to_string(),
                    row.get("enabled").cloned().unwrap_or(json!(true)),
                );
                if let Some(h) = row.get("health") {
                    om.insert("health".to_string(), h.clone());
                }
                om.insert(
                    "checkin".to_string(),
                    row.get("checkin").cloned().unwrap_or(json!({})),
                );
                om.insert("observedAt".to_string(), json!(occurred_at));
                om.insert("deviceId".to_string(), json!(device_id));
                om.insert("present".to_string(), json!(true));
                Value::Object(om)
            };
            am.insert("sourceObservation".to_string(), next_src_obs);

            let current = store.put("account", Value::Object(am))?;
            let cur_id = str_field(&current, "id").unwrap_or("").to_string();
            store.ref_set(source, "account", row_id, &cur_id)?;
            if fresh && !row_bal.is_null() && Some(row_obs_at) != old_conf {
                balances.push(cur_id);
            }
            if old.is_some() {
                updated += 1;
            } else {
                created += 1;
            }
        }

        for ext_id in &removed_ids {
            if let Some(aid) = store.ref_get(source, "account", ext_id) {
                if let Some(a) = store.get("account", &aid) {
                    let prev_at = a
                        .get("sourceObservation")
                        .and_then(|o| non_empty_str(o, "observedAt"));
                    if prev_at.is_none() || is_newer(occurred_at, prev_at) {
                        let mut om = a
                            .get("sourceObservation")
                            .and_then(Value::as_object)
                            .cloned()
                            .unwrap_or_default();
                        om.insert("source".to_string(), json!(source));
                        om.insert("present".to_string(), json!(false));
                        om.insert("observedAt".to_string(), json!(occurred_at));
                        let mut am = a.as_object().cloned().unwrap_or_default();
                        am.insert("sourceObservation".to_string(), Value::Object(om));
                        store.put("account", Value::Object(am))?;
                    }
                }
            }
        }

        let now_str = now_iso();
        store.set_setting(&format!("received:{source}"), &json!(now_str))?;
        let mut hs = store
            .setting(&format!("hubSync:{source}"))
            .and_then(|v| v.as_object().cloned())
            .unwrap_or_default();
        hs.insert("lastInventoryAt".to_string(), json!(now_iso()));
        hs.insert("deviceId".to_string(), json!(device_id));
        store.set_setting(&format!("hubSync:{source}"), &Value::Object(hs))?;

        Ok(json!({
            "eventId": event_id,
            "created": created,
            "updated": updated,
            "removed": removed_ids.len(),
        }))
    })?;

    reconcile_account_state(store, &balances)?;
    let prov = provisioning_accounts(store, source);
    if let Some(m) = res.as_object_mut() {
        m.insert("keyProvisioningAccountIds".to_string(), json!(prov));
    }
    Ok(res)
}

pub fn ingest_hub_credentials(
    store: &mut Store,
    source: &str,
    p: &Value,
) -> Result<Value, Problem> {
    let event_id = str_field(p, "eventId").unwrap_or("");
    let occurred_at = str_field(p, "occurredAt").unwrap_or("");
    let p_account_id = str_field(p, "accountId").unwrap_or("");
    let complete = p.get("complete").and_then(Value::as_bool).unwrap_or(false);
    let err_opt = non_empty_str(p, "error");
    let creds = p
        .get("credentials")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();

    let mut balances: Vec<String> = Vec::new();
    let mut res = receipt(store, source, event_id, |store| {
        let mut account_id = store
            .ref_get(source, "account", p_account_id)
            .ok_or_else(|| Problem::new(409, "请先同步此账号清单"))?;
        let mut account = store.require("account", &account_id)?;
        let prev_ks_at = account
            .get("keySync")
            .and_then(|ks| non_empty_str(ks, "observedAt"));
        if !is_newer(occurred_at, prev_ks_at) {
            return Ok(json!({ "eventId": event_id, "stale": true }));
        }

        let mut accepted_ids = Vec::new();
        for row in &creds {
            let row_id = str_field(row, "id").unwrap_or("");
            let external_id = format!("{p_account_id}:{row_id}");
            let previous_key = account
                .get("hubKeys")
                .and_then(Value::as_array)
                .and_then(|arr| {
                    arr.iter()
                        .find(|k| {
                            str_field(k, "source") == Some(source)
                                && str_field(k, "externalId") == Some(external_id.as_str())
                        })
                        .cloned()
                });
            let raw_key = non_empty_str(row, "key");
            let fingerprint = raw_key.map(|k| sha256_hex(k.as_bytes()));
            let same_key = |store: &Store, obj: Option<&Value>| -> bool {
                let Some(fp) = fingerprint.as_deref() else {
                    return false;
                };
                let Some(cid) = obj.and_then(|o| non_empty_str(o, "credentialId")) else {
                    return false;
                };
                store.fingerprint_of(cid).as_deref() == Some(fp)
            };

            let credential_id: Option<String> = if let Some(k) = raw_key {
                if same_key(store, previous_key.as_ref()) {
                    previous_key
                        .as_ref()
                        .and_then(|pk| non_empty_str(pk, "credentialId"))
                        .map(String::from)
                } else {
                    Some(store.secret(k, None)?)
                }
            } else {
                previous_key
                    .as_ref()
                    .and_then(|pk| non_empty_str(pk, "credentialId"))
                    .map(String::from)
            };

            let prev_hcred = previous_key
                .as_ref()
                .and_then(|pk| non_empty_str(pk, "credentialHeadersId"))
                .map(String::from);
            let credential_headers_id: Option<String> = if let Some(hdrs) = row.get("headers") {
                if !hdrs.is_null() {
                    let s = serde_json::to_string(hdrs).map_err(Problem::internal)?;
                    Some(store.secret(&s, prev_hcred.as_deref())?)
                } else {
                    prev_hcred
                }
            } else {
                prev_hcred
            };

            let mapped_ch = store.ref_get(source, "channel", &external_id);
            let mut c_opt = mapped_ch
                .as_deref()
                .and_then(|cid| store.get("channel", cid));
            if let Some(merged_to) = c_opt.as_ref().and_then(|c| non_empty_str(c, "mergedInto")) {
                c_opt = Some(store.require("channel", merged_to)?);
            }
            if c_opt
                .as_ref()
                .is_some_and(|c| c.get("sourceOnly").and_then(Value::as_bool) == Some(true))
            {
                c_opt = None;
            }

            if c_opt.is_none() {
                let own: Vec<Value> = store
                    .list("channel")
                    .into_iter()
                    .filter(|x| {
                        str_field(x, "accountId") == Some(account_id.as_str())
                            && !is_truthy(x.get("mergedInto"))
                            && x.get("sourceOnly").and_then(Value::as_bool) != Some(true)
                    })
                    .collect();
                c_opt = own
                    .iter()
                    .find(|x| same_key(store, Some(x)))
                    .or_else(|| own.iter().find(|x| !is_removed(x)))
                    .or_else(|| own.first())
                    .cloned();
            }

            if c_opt.is_none() && fingerprint.is_some() {
                let acct_site_id = str_field(&account, "siteId").unwrap_or("").to_string();
                let found = store.list("channel").into_iter().find(|x| {
                    if str_field(x, "siteId") != Some(acct_site_id.as_str())
                        || is_truthy(x.get("mergedInto"))
                        || x.get("sourceOnly").and_then(Value::as_bool) == Some(true)
                        || !same_key(store, Some(x))
                    {
                        return false;
                    }
                    let x_acct = non_empty_str(x, "accountId").and_then(|aid| store.get("account", aid));
                    let x_ext = x_acct
                        .as_ref()
                        .and_then(|a| a.get("sourceObservation"))
                        .and_then(|o| non_empty_str(o, "externalId"));
                    x_ext.is_none() || x_ext == Some(p_account_id)
                });
                if let Some(found_c) = found {
                    let found_acct_id = str_field(&found_c, "accountId").unwrap_or("").to_string();
                    if found_acct_id != account_id {
                        let curated = store.require("account", &found_acct_id)?;
                        let acct_bal_ok = account.get("balance").is_some_and(|v| !v.is_null());
                        let acct_conf = str_field(&account, "confirmedAt").unwrap_or("");
                        let cur_conf = non_empty_str(&curated, "confirmedAt");
                        let take_bal = acct_bal_ok && is_newer(acct_conf, cur_conf);
                        if take_bal {
                            balances.push(found_acct_id.clone());
                        }
                        let mut cm = curated.as_object().cloned().unwrap_or_default();
                        if let Some(so) = account.get("sourceObservation") {
                            cm.insert("sourceObservation".to_string(), so.clone());
                        }
                        if take_bal {
                            if let Some(b) = account.get("balance") {
                                cm.insert("balance".to_string(), b.clone());
                            }
                            if let Some(u) = account.get("unit") {
                                cm.insert("unit".to_string(), u.clone());
                            }
                            cm.insert("confirmedAt".to_string(), json!(acct_conf));
                        }
                        let mut merged_keys = curated
                            .get("hubKeys")
                            .and_then(Value::as_array)
                            .cloned()
                            .unwrap_or_default();
                        if let Some(ak) = account.get("hubKeys").and_then(Value::as_array) {
                            merged_keys.extend(ak.iter().cloned());
                        }
                        cm.insert("hubKeys".to_string(), Value::Array(merged_keys));
                        store.put("account", Value::Object(cm))?;

                        let mut old_am = account.as_object().cloned().unwrap_or_default();
                        old_am.insert("mergedInto".to_string(), json!(found_acct_id));
                        store.put("account", Value::Object(old_am))?;

                        store
                            .db
                            .execute(
                                "UPDATE events SET account_id=? WHERE account_id=?",
                                params![found_acct_id, account_id],
                            )
                            .map_err(Problem::internal)?;
                        account_id = found_acct_id;
                        store.ref_set(source, "account", p_account_id, &account_id)?;
                        account = store.require("account", &account_id)?;
                    }
                    c_opt = Some(found_c);
                }
            }

            if c_opt.is_none()
                && credential_id.is_some()
                && creds.len() == 1
                && new_hub_account(store, &account, source)
            {
                let site_id = str_field(&account, "siteId").unwrap_or("");
                let site = store.require("site", site_id)?;
                let mut ch_in = json!({
                    "siteId": site_id,
                    "accountId": account_id,
                    "name": site.get("name"),
                    "baseUrl": row.get("baseUrl"),
                    "protocol": row.get("protocol"),
                    "source": source,
                    "enabled": false,
                    "credentialId": credential_id,
                    "credentialState": "present",
                    "onboarding": {
                        "source": source,
                        "target": "newapi",
                        "createdAt": occurred_at,
                    },
                });
                if let Some(hid) = &credential_headers_id {
                    if let Some(m) = ch_in.as_object_mut() {
                        m.insert("credentialHeadersId".to_string(), json!(hid));
                    }
                }
                c_opt = Some(create_channel(store, &ch_in)?);
            }

            let fact_id = previous_key
                .as_ref()
                .and_then(|pk| non_empty_str(pk, "id"))
                .map(String::from)
                .unwrap_or_else(|| Uuid::new_v4().to_string());
            let mut fact = Map::new();
            fact.insert("id".to_string(), json!(fact_id));
            fact.insert("source".to_string(), json!(source));
            fact.insert("externalId".to_string(), json!(external_id));
            fact.insert("accountExternalId".to_string(), json!(p_account_id));
            if let Some(c) = &c_opt {
                if let Some(cid) = c.get("id") {
                    fact.insert("channelId".to_string(), cid.clone());
                }
            }
            for k in [
                "name",
                "baseUrl",
                "protocol",
                "models",
                "allowedModelIds",
                "enabled",
                "secretState",
            ] {
                if let Some(v) = row.get(k) {
                    fact.insert(k.to_string(), v.clone());
                }
            }
            fact.insert("observedAt".to_string(), json!(occurred_at));
            fact.insert("present".to_string(), json!(true));
            if let Some(cid) = &credential_id {
                fact.insert("credentialId".to_string(), json!(cid));
            }
            if let Some(hid) = &credential_headers_id {
                fact.insert("credentialHeadersId".to_string(), json!(hid));
            }
            save_hub_key(store, &account_id, Value::Object(fact))?;
            account = store.require("account", &account_id)?;

            if let Some(c) = c_opt {
                let cid = str_field(&c, "id").unwrap_or("").to_string();
                let is_same = same_key(store, Some(&c));
                let cur_unmodified = !is_truthy(c.get("curation"))
                    || (c
                        .get("onboarding")
                        .and_then(|o| str_field(o, "source"))
                        == Some(source)
                        && c.get("curation")
                            .and_then(|cu| non_empty_str(cu, "updatedAt"))
                            .is_none());
                let prev_cred_match = previous_key
                    .as_ref()
                    .and_then(|pk| non_empty_str(pk, "credentialId"))
                    .is_some_and(|pk_cid| Some(pk_cid) == non_empty_str(&c, "credentialId"));
                let selected = cur_unmodified
                    && str_field(&c, "source") == Some(source)
                    && raw_key.is_some()
                    && (is_same
                        || (non_empty_str(&c, "credentialId").is_none() && creds.len() == 1)
                        || prev_cred_match);
                let changed = selected && !is_same;

                let mut cm = c.as_object().cloned().unwrap_or_default();
                if selected {
                    if let Some(cr_id) = &credential_id {
                        cm.insert("credentialId".to_string(), json!(cr_id));
                    }
                    if let Some(h_id) = &credential_headers_id {
                        cm.insert("credentialHeadersId".to_string(), json!(h_id));
                    }
                    let c_st = non_empty_str(&c, "credentialState");
                    if c_st.is_none() || c_st == Some("present") {
                        cm.insert("credentialState".to_string(), json!("present"));
                    }
                    cm.insert(
                        "hubObservation".to_string(),
                        json!({
                            "source": source,
                            "externalId": external_id,
                            "accountExternalId": p_account_id,
                            "name": row.get("name"),
                            "baseUrl": row.get("baseUrl"),
                            "protocol": row.get("protocol"),
                            "models": row.get("models"),
                            "allowedModelIds": row.get("allowedModelIds"),
                            "enabled": row.get("enabled"),
                            "secretState": row.get("secretState"),
                            "observedAt": occurred_at,
                            "present": true,
                        }),
                    );
                }
                if changed {
                    let old_conn = c.get("connectionVersion").and_then(Value::as_i64).unwrap_or(1);
                    cm.insert("connectionVersion".to_string(), json!(old_conn + 1));
                }
                store.put("channel", Value::Object(cm))?;
                if changed {
                    for o in store.list("offering") {
                        if str_field(&o, "channelId") == Some(cid.as_str()) {
                            let mut om = o.as_object().cloned().unwrap_or_default();
                            om.insert("verification".to_string(), Value::Null);
                            store.put("offering", Value::Object(om))?;
                        }
                    }
                }
                store.ref_set(source, "channel", &external_id, &cid)?;
            }
            accepted_ids.push(Value::String(row_id.to_string()));
        }

        account = store.require("account", &account_id)?;
        let hub_keys: Vec<Value> = account
            .get("hubKeys")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default()
            .into_iter()
            .map(|k| {
                let k_ext = str_field(&k, "externalId").unwrap_or("");
                let still_in_batch = creds.iter().any(|row| {
                    format!("{p_account_id}:{}", str_field(row, "id").unwrap_or("")) == k_ext
                });
                if complete
                    && str_field(&k, "source") == Some(source)
                    && str_field(&k, "accountExternalId") == Some(p_account_id)
                    && !still_in_batch
                {
                    let mut km = k.as_object().cloned().unwrap_or_default();
                    km.insert("present".to_string(), json!(false));
                    km.insert("observedAt".to_string(), json!(occurred_at));
                    Value::Object(km)
                } else {
                    k
                }
            })
            .collect();

        for ch in store.list("channel") {
            if str_field(&ch, "accountId") == Some(account_id.as_str())
                && ch
                    .get("hubObservation")
                    .and_then(|o| str_field(o, "source"))
                    == Some(source)
                && !is_truthy(ch.get("mergedInto"))
            {
                let ch_ext = ch
                    .get("hubObservation")
                    .and_then(|o| str_field(o, "externalId"))
                    .unwrap_or("");
                let matched_k = hub_keys.iter().find(|k| {
                    str_field(k, "source") == Some(source)
                        && str_field(k, "externalId") == Some(ch_ext)
                });
                let mut cm = ch.as_object().cloned().unwrap_or_default();
                if let Some(mk) = matched_k.filter(|k| {
                    non_empty_str(k, "credentialId") == non_empty_str(&ch, "credentialId")
                }) {
                    let mut ho = ch
                        .get("hubObservation")
                        .and_then(Value::as_object)
                        .cloned()
                        .unwrap_or_default();
                    if let Some(pr) = mk.get("present") {
                        ho.insert("present".to_string(), pr.clone());
                    }
                    if let Some(oa) = mk.get("observedAt") {
                        ho.insert("observedAt".to_string(), oa.clone());
                    }
                    cm.insert("hubObservation".to_string(), Value::Object(ho));
                } else {
                    cm.shift_remove("hubObservation");
                }
                store.put("channel", Value::Object(cm))?;
            }
        }

        let valid_count = hub_keys
            .iter()
            .filter(|k| {
                str_field(k, "source") == Some(source)
                    && k.get("present").and_then(Value::as_bool) != Some(false)
                    && non_empty_str(k, "credentialId").is_some()
            })
            .count();
        let mut am = account.as_object().cloned().unwrap_or_default();
        am.insert("hubKeys".to_string(), Value::Array(hub_keys));
        am.insert(
            "keySync".to_string(),
            json!({
                "observedAt": occurred_at,
                "complete": complete,
                "count": valid_count,
                "error": err_opt,
            }),
        );
        store.put("account", Value::Object(am))?;

        let now_str = now_iso();
        store.set_setting(&format!("received:{source}"), &json!(now_str))?;
        let mut hs = store
            .setting(&format!("hubSync:{source}"))
            .and_then(|v| v.as_object().cloned())
            .unwrap_or_default();
        hs.insert("lastCredentialsAt".to_string(), json!(now_iso()));
        store.set_setting(&format!("hubSync:{source}"), &Value::Object(hs))?;

        Ok(json!({
            "eventId": event_id,
            "acceptedIds": accepted_ids,
        }))
    })?;

    reconcile_account_state(store, &balances)?;
    upstream::distribution_reconcile(store, None)?;
    let prov = provisioning_accounts(store, source);
    if let Some(m) = res.as_object_mut() {
        m.insert("keyProvisioningAccountIds".to_string(), json!(prov));
    }
    Ok(res)
}

// --- rp-calls.mjs ---

pub fn ingest_rp_calls(
    store: &mut Store,
    auth: &AuthContext,
    body: &Value,
) -> Result<Value, Problem> {
    let allowed = rp_channels(store, auth)?;
    let device = str_field(body, "device").unwrap_or("");
    let events = body
        .get("events")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let source = auth.scope_str("sourceId").unwrap_or("sillytavern");
    let mut acknowledged_ids = Vec::new();

    store.transaction(|store| {
        for e in &events {
            let ev_id = str_field(e, "eventId").unwrap_or("");
            if let Some(req_cid) = non_empty_str(e, "channelId") {
                if !allowed.iter().any(|c| str_field(c, "id") == Some(req_cid)) {
                    return Err(Problem::new(403, "RP 连接未授权"));
                }
            }
            let mut matched_c: Option<Value> = non_empty_str(e, "channelId").and_then(|req_cid| {
                allowed
                    .iter()
                    .find(|c| str_field(c, "id") == Some(req_cid))
                    .cloned()
            });
            if matched_c.is_none() {
                if let Some(prof_id) = non_empty_str(e, "profileId") {
                    let stripped_dev = device.strip_prefix("fn:").unwrap_or(device);
                    let ref_key = format!("{stripped_dev}:{prof_id}");
                    if let Some(mapped) = store.ref_get(source, "channel", &ref_key) {
                        matched_c = allowed
                            .iter()
                            .find(|c| str_field(c, "id") == Some(mapped.as_str()))
                            .cloned();
                    }
                }
            }
            if matched_c.is_none() {
                if let Some(prof_id) = non_empty_str(e, "profileId") {
                    let candidates: Vec<&Value> = allowed
                        .iter()
                        .filter(|c| {
                            [c.get("nativeCredentialRef"), c.get("tavern")]
                                .into_iter()
                                .flatten()
                                .any(|r| {
                                    str_field(r, "device") == Some(device)
                                        && str_field(r, "profileId") == Some(prof_id)
                                })
                        })
                        .collect();
                    if candidates.len() == 1 {
                        matched_c = Some(candidates[0].clone());
                    }
                }
            }

            let origin = str_field(e, "origin").unwrap_or("live");
            if let Some(c) = &matched_c {
                if origin == "live" {
                    let e_bu = non_empty_str(e, "baseUrl");
                    let e_pr = non_empty_str(e, "protocol");
                    let c_bu = non_empty_str(c, "baseUrl").unwrap_or("");
                    let c_pr = non_empty_str(c, "protocol").unwrap_or("OpenAI");
                    let same_addr = match (e_bu, e_pr) {
                        (Some(eb), Some(ep)) if ep == c_pr => {
                            canonical_api(c_bu, c_pr).ok() == canonical_api(eb, ep).ok()
                        }
                        _ => false,
                    };
                    if !same_addr {
                        matched_c = None;
                    }
                }
            }
            if origin == "history"
                && non_empty_str(e, "profileId").is_none()
                && non_empty_str(e, "channelId").is_none()
            {
                matched_c = None;
            }
            let res = str_field(e, "result").unwrap_or("unknown");
            if origin == "history" && res != "unknown" {
                return Err(Problem::new(400, "历史保存结果必须保留终态未知"));
            }

            let call_id = format!("{device}:{ev_id}");
            let old_res: Option<String> = store
                .db
                .prepare_cached("SELECT result FROM calls WHERE source=? AND source_id=?")
                .map_err(Problem::internal)?
                .query_row(params![source, call_id], |r| r.get(0))
                .optional()
                .map_err(Problem::internal)?;
            if let Some(or) = old_res {
                if or != "pending" {
                    acknowledged_ids.push(Value::String(ev_id.to_string()));
                    continue;
                }
            }

            let summary = if origin == "history" {
                Some("历史保存结果；生成终态与原始站点未记录".to_string())
            } else if res == "unknown" {
                Some("未采集到明确生成终态".to_string())
            } else if res == "cancelled" {
                Some("用户或客户端取消".to_string())
            } else if res == "failure" {
                let st_prefix = e
                    .get("statusCode")
                    .and_then(Value::as_i64)
                    .map(|code| format!("HTTP {code} · "))
                    .unwrap_or_default();
                let lbl = error_label(non_empty_str(e, "errorType").unwrap_or("upstream"));
                Some(format!("{st_prefix}{lbl}"))
            } else {
                None
            };

            record_call(
                store,
                source,
                &call_id,
                matched_c.as_ref().and_then(|c| non_empty_str(c, "id")),
                str_field(e, "model").unwrap_or(""),
                str_field(e, "occurredAt").unwrap_or(""),
                res,
                &CallFields {
                    latency_ms: e.get("latency").and_then(Value::as_f64),
                    ttft_ms: e.get("ttft").and_then(Value::as_f64),
                    error_type: non_empty_str(e, "errorType").map(String::from),
                    application: Some(format!("酒馆 · {device}")),
                    upstream_channel: non_empty_str(e, "profileId").map(String::from),
                    request_id: Some(ev_id.to_string()),
                    is_stream: e.get("isStream").and_then(Value::as_bool).map(i64::from),
                    stream_status: non_empty_str(e, "streamStatus").map(String::from),
                    input_tokens: e.get("inputTokens").and_then(Value::as_i64),
                    output_tokens: e.get("outputTokens").and_then(Value::as_i64),
                    token_basis: non_empty_str(e, "tokenBasis").map(String::from),
                    origin: Some(origin.to_string()),
                    summary,
                    ..Default::default()
                },
            )?;
            acknowledged_ids.push(Value::String(ev_id.to_string()));
        }

        let now_str = now_iso();
        if events.iter().any(|e| str_field(e, "origin") == Some("live")) {
            store.set_setting("received:sillytavernCalls", &json!(now_str))?;
        }
        if events
            .iter()
            .any(|e| str_field(e, "origin") == Some("history"))
        {
            store.set_setting("received:sillytavernHistory", &json!(now_str))?;
        }
        let sources: Vec<Value> = store
            .setting("sources")
            .and_then(|v| v.as_array().cloned())
            .unwrap_or_default()
            .into_iter()
            .map(|s| {
                if str_field(&s, "id") == Some(source) {
                    let mut sm = s.as_object().cloned().unwrap_or_default();
                    sm.insert("last".to_string(), json!(now_str));
                    sm.insert("error".to_string(), Value::Null);
                    sm.insert(
                        "coverage".to_string(),
                        json!("真实请求由酒馆扩展采集；未收到终态保留待终态。历史留存不包含失败或可靠站点归属，本地 Token 估算单列"),
                    );
                    Value::Object(sm)
                } else {
                    s
                }
            })
            .collect();
        store.set_setting("sources", &Value::Array(sources))?;
        Ok(())
    })?;

    Ok(json!({ "acknowledgedIds": acknowledged_ids }))
}

// --- bookmark-imports.mjs ---

pub fn has_bookmark_work(store: &Store, now_ms: i64) -> bool {
    store.list("bookmark-import").into_iter().any(|j| {
        let st = str_field(&j, "state").unwrap_or("");
        if matches!(
            st,
            "needs_model" | "failed" | "waiting_login" | "waiting_security"
        ) {
            non_empty_str(&j, "nextAttemptAt")
                .and_then(parse_iso_ms)
                .is_none_or(|ms| ms <= now_ms)
        } else if st == "model_running" {
            non_empty_str(&j, "leaseUntil")
                .and_then(parse_iso_ms)
                .is_some_and(|ms| ms < now_ms)
        } else {
            false
        }
    })
}

pub fn reconcile_web_accounts(store: &mut Store) -> Result<(), Problem> {
    for job in store.list("bookmark-import") {
        if job
            .get("api")
            .and_then(|a| a.get("available"))
            .and_then(Value::as_bool)
            != Some(false)
        {
            continue;
        }
        let Some(cid) = non_empty_str(&job, "channelId") else {
            continue;
        };
        let Some(channel) = store.get("channel", cid) else {
            continue;
        };
        if non_empty_str(&channel, "credentialId").is_some()
            || channel
                .get("curation")
                .and_then(|cu| non_empty_str(cu, "updatedAt"))
                .is_some()
            || str_field(&channel, "accessMode") == Some("web")
        {
            continue;
        }
        let jid = str_field(&job, "id");
        if str_field(&channel, "bookmarkImportId") != jid
            && str_field(&channel, "source") != Some("chrome-bookmarks")
        {
            continue;
        }
        let ver = channel.get("version").and_then(Value::as_i64).unwrap_or(1);
        let mut cm = channel.as_object().cloned().unwrap_or_default();
        cm.insert("accessMode".to_string(), json!("web"));
        cm.insert("gatewayAllowed".to_string(), json!(false));
        cm.insert("version".to_string(), json!(ver + 1));
        store.put("channel", Value::Object(cm))?;
    }
    Ok(())
}

pub fn bookmark_ingest(store: &mut Store, source: &str, input: &Value) -> Result<Value, Problem> {
    let at = now_iso();
    let device_id = str_field(input, "deviceId").unwrap_or("");
    let items = input
        .get("items")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();

    for item in &items {
        let item_url = str_field(item, "url").unwrap_or("");
        let Some(origin) = url_origin(item_url) else {
            continue;
        };
        let bm_id = str_field(item, "bookmarkId").unwrap_or("");
        let usage = str_field(item, "usage").unwrap_or("rp");
        let ref_key = format!("{device_id}:{bm_id}");
        if let Some(old_id) = store.ref_get(source, "bookmark-import", &ref_key) {
            if let Some(old) = store.get("bookmark-import", &old_id) {
                if str_field(&old, "origin") == Some(origin.as_str())
                    && str_field(&old, "usage") == Some(usage)
                {
                    continue;
                }
            }
        }
        let site = store.list("site").into_iter().find(|s| {
            if is_truthy(s.get("mergedInto")) {
                return false;
            }
            let mut urls = Vec::new();
            if let Some(u) = non_empty_str(s, "url") {
                urls.push(u.to_string());
            }
            urls.extend(string_vec(s.get("aliases")));
            urls.iter()
                .any(|u| url_origin(u).as_deref() == Some(origin.as_str()))
        });
        let known = site.as_ref().is_some_and(|s| {
            let sid = str_field(s, "id").unwrap_or("");
            store
                .list("channel")
                .iter()
                .any(|c| str_field(c, "siteId") == Some(sid) && !is_truthy(c.get("mergedInto")))
        });
        let same = store.list("bookmark-import").into_iter().find(|j| {
            str_field(j, "origin") == Some(origin.as_str()) && str_field(j, "usage") == Some(usage)
        });
        let row = match same {
            Some(existing) => existing,
            None => {
                let site_removed_or_excl = site.as_ref().is_some_and(|s| {
                    s.get("removed").and_then(Value::as_bool) == Some(true)
                        || s.get("resourceExcluded").and_then(Value::as_bool) == Some(true)
                });
                let state = if known || site_removed_or_excl {
                    "existing"
                } else {
                    "pending_native"
                };
                let mut m = item.as_object().cloned().unwrap_or_default();
                m.insert("id".to_string(), json!(Uuid::new_v4().to_string()));
                m.insert("origin".to_string(), json!(origin));
                m.insert("source".to_string(), json!(source));
                m.insert("deviceId".to_string(), json!(device_id));
                m.insert("state".to_string(), json!(state));
                if let Some(s) = &site {
                    if let Some(sid) = s.get("id") {
                        m.insert("siteId".to_string(), sid.clone());
                    }
                }
                m.insert("createdAt".to_string(), json!(at));
                m.insert("updatedAt".to_string(), json!(at));
                m.insert("attempts".to_string(), json!(0));
                if known {
                    m.insert("reason".to_string(), json!("沿用中心已有整理结果"));
                }
                store.put("bookmark-import", Value::Object(m))?
            }
        };
        if let Some(rid) = non_empty_str(&row, "id") {
            store.ref_set(source, "bookmark-import", &ref_key, rid)?;
        }
    }

    store.set_setting(
        &format!("bookmarkDiscovery:{source}"),
        &json!({
            "at": at,
            "deviceId": device_id,
            "count": items.len(),
        }),
    )?;
    Ok(json!({
        "acknowledged": true,
        "count": items.len(),
    }))
}

pub fn bookmark_browser_jobs(store: &Store) -> Value {
    let items: Vec<Value> = store
        .list("bookmark-import")
        .into_iter()
        .filter(|j| {
            matches!(
                str_field(j, "state"),
                Some("pending_native" | "recipe_ready" | "waiting_sync")
            )
        })
        .map(|j| public_value(&j))
        .collect();
    json!({ "items": items })
}

pub fn bookmark_outcome(store: &mut Store, id: &str, input: &Value) -> Result<Value, Problem> {
    let job = store.require("bookmark-import", id)?;
    if matches!(str_field(&job, "state"), Some("imported" | "existing")) {
        return Ok(public_value(&job));
    }
    let mut changes = input.as_object().cloned().unwrap_or_default();
    changes.insert("updatedAt".to_string(), json!(now_iso()));
    let in_state = str_field(input, "state").unwrap_or("");
    let in_api_false = input
        .get("api")
        .and_then(|a| a.get("available"))
        .and_then(Value::as_bool)
        == Some(false);

    if in_state == "imported" {
        changes.insert(
            "reason".to_string(),
            json!(if in_api_false {
                "账号及签到规则已导入"
            } else {
                "原生账号和调用凭据已关联"
            }),
        );
        let acct_ext_id = non_empty_str(input, "accountExternalId")
            .ok_or_else(|| Problem::new(400, "缺少原生账号标识"))?;
        let account_opt = store
            .ref_get("all-api-hub", "account", acct_ext_id)
            .and_then(|aid| store.get("account", &aid));
        let Some(account) = account_opt else {
            changes.insert("state".to_string(), json!("waiting_sync"));
            let ver = job.get("version").and_then(Value::as_i64).unwrap_or(1);
            let mut jm = job.as_object().cloned().unwrap_or_default();
            for (k, v) in changes {
                jm.insert(k, v);
            }
            jm.insert("version".to_string(), json!(ver + 1));
            return store.put("bookmark-import", Value::Object(jm)).map(|v| public_value(&v));
        };

        let account_id = str_field(&account, "id").unwrap_or("").to_string();
        let site = store.require("site", str_field(&account, "siteId").unwrap_or(""))?;
        let site_id = str_field(&site, "id").unwrap_or("").to_string();

        if let Some(b) = job.get("recipe").and_then(|r| r.get("balance")) {
            if str_field(&account, "source") == Some("all-api-hub") {
                let tz = str_field(b, "timezone").unwrap_or("Asia/Shanghai");
                let reset_at = str_field(b, "resetAt").unwrap_or("00:00");
                let mut ben = account
                    .get("benefit")
                    .and_then(Value::as_object)
                    .cloned()
                    .unwrap_or_default();
                ben.insert("tz".to_string(), json!(tz));
                ben.insert("resetAt".to_string(), json!(reset_at));
                ben.insert("renewal".to_string(), json!("checkin"));
                let mut am = account.as_object().cloned().unwrap_or_default();
                am.insert("quota".to_string(), json!("daily"));
                am.insert("benefit".to_string(), Value::Object(ben));
                if let Some(conf_at) = non_empty_str(&account, "confirmedAt") {
                    if let Ok(vu) = next_reset(conf_at, tz, reset_at) {
                        am.insert("validUntil".to_string(), json!(vu));
                    }
                }
                store.put("account", Value::Object(am))?;
            }
        }

        let mut channel = store.list("channel").into_iter().find(|c| {
            str_field(c, "accountId") == Some(account_id.as_str()) && !is_truthy(c.get("mergedInto"))
        });
        let key = account
            .get("hubKeys")
            .and_then(Value::as_array)
            .and_then(|arr| {
                arr.iter()
                    .find(|k| {
                        k.get("present").and_then(Value::as_bool) != Some(false)
                            && non_empty_str(k, "credentialId").is_some()
                    })
                    .cloned()
            });

        if key.is_none() && !is_truthy(job.get("recipe")) {
            let ver = job.get("version").and_then(Value::as_i64).unwrap_or(1);
            let mut jm = job.as_object().cloned().unwrap_or_default();
            for (k, v) in changes {
                jm.insert(k, v);
            }
            jm.insert("state".to_string(), json!("waiting_sync"));
            jm.insert(
                "reason".to_string(),
                json!("原生账号已导入，等待调用 key 回传"),
            );
            jm.insert("version".to_string(), json!(ver + 1));
            return store.put("bookmark-import", Value::Object(jm)).map(|v| public_value(&v));
        }

        if let (Some(ch), Some(k)) = (&channel, &key) {
            let ch_id = str_field(ch, "id");
            let owns_bm = str_field(ch, "bookmarkImportId") == Some(id)
                || (str_field(&job, "channelId") == ch_id
                    && str_field(ch, "source") == Some("chrome-bookmarks"));
            if owns_bm && non_empty_str(ch, "credentialId").is_none() {
                let ver = ch.get("version").and_then(Value::as_i64).unwrap_or(1);
                let mut cm = ch.as_object().cloned().unwrap_or_default();
                if let Some(cid) = k.get("credentialId") {
                    cm.insert("credentialId".to_string(), cid.clone());
                }
                if let Some(pr) = k.get("protocol") {
                    cm.insert("protocol".to_string(), pr.clone());
                }
                cm.insert("credentialState".to_string(), json!("present"));
                cm.insert("version".to_string(), json!(ver + 1));
                channel = Some(store.put("channel", Value::Object(cm))?);
            }
        }

        let job_usage = str_field(&job, "usage").unwrap_or("rp");
        let final_channel = match channel {
            None => {
                let title = non_empty_str(&job, "title")
                    .or_else(|| non_empty_str(&site, "name"))
                    .unwrap_or("");
                let base_url = key
                    .as_ref()
                    .and_then(|k| non_empty_str(k, "baseUrl"))
                    .or_else(|| non_empty_str(&job, "origin"))
                    .unwrap_or("");
                let mut cin = json!({
                    "siteId": site_id,
                    "accountId": account_id,
                    "name": title,
                    "usage": job_usage,
                    "baseUrl": base_url,
                    "models": [],
                    "enabled": false,
                    "source": "chrome-bookmarks",
                    "bookmarkImportId": id,
                    "tags": if job_usage == "rp" { json!(["no_probe"]) } else { json!([]) },
                });
                if let Some(k) = &key {
                    if let Some(m) = cin.as_object_mut() {
                        if let Some(cid) = k.get("credentialId") {
                            m.insert("credentialId".to_string(), cid.clone());
                        }
                        if let Some(pr) = k.get("protocol") {
                            m.insert("protocol".to_string(), pr.clone());
                        }
                        m.insert("credentialState".to_string(), json!("present"));
                    }
                }
                create_channel(store, &cin)?
            }
            Some(ch) => {
                if str_field(&ch, "source") == Some("all-api-hub")
                    && !is_truthy(site.get("curation"))
                    && non_empty_str(&ch, "bookmarkImportId").is_none()
                {
                    let ver = ch.get("version").and_then(Value::as_i64).unwrap_or(1);
                    let mut tags = string_vec(ch.get("tags"));
                    if job_usage == "rp" && !tags.iter().any(|t| t == "no_probe") {
                        tags.push("no_probe".to_string());
                    }
                    let mut cm = ch.as_object().cloned().unwrap_or_default();
                    cm.insert("usage".to_string(), json!(job_usage));
                    cm.insert(
                        "category".to_string(),
                        json!(if job_usage == "rp" { "rp" } else { "media" }),
                    );
                    cm.insert(
                        "capabilities".to_string(),
                        json!(if job_usage == "rp" { ["text"] } else { ["image"] }),
                    );
                    cm.insert("tags".to_string(), json!(tags));
                    cm.insert("bookmarkImportId".to_string(), json!(id));
                    if let Some(k) = &key {
                        if let Some(cid) = k.get("credentialId") {
                            cm.insert("credentialId".to_string(), cid.clone());
                        }
                        if let Some(pr) = k.get("protocol") {
                            cm.insert("protocol".to_string(), pr.clone());
                        }
                        cm.insert("credentialState".to_string(), json!("present"));
                    }
                    cm.insert("version".to_string(), json!(ver + 1));
                    store.put("channel", Value::Object(cm))?
                } else {
                    ch
                }
            }
        };

        let job_api_false = job
            .get("api")
            .and_then(|a| a.get("available"))
            .and_then(Value::as_bool)
            == Some(false);
        let final_channel = if in_api_false || job_api_false {
            let ver = final_channel
                .get("version")
                .and_then(Value::as_i64)
                .unwrap_or(1);
            let mut cm = final_channel.as_object().cloned().unwrap_or_default();
            cm.insert("accessMode".to_string(), json!("web"));
            cm.insert("gatewayAllowed".to_string(), json!(false));
            cm.insert("version".to_string(), json!(ver + 1));
            store.put("channel", Value::Object(cm))?
        } else {
            final_channel
        };

        changes.insert("siteId".to_string(), json!(site_id));
        changes.insert("accountId".to_string(), json!(account_id));
        changes.insert(
            "channelId".to_string(),
            final_channel.get("id").cloned().unwrap_or(Value::Null),
        );
        upstream::distribution_reconcile(store, None)?;
    }

    let ver = job.get("version").and_then(Value::as_i64).unwrap_or(1);
    let mut jm = job.as_object().cloned().unwrap_or_default();
    for (k, v) in changes {
        jm.insert(k, v);
    }
    jm.insert("version".to_string(), json!(ver + 1));
    let saved = store.put("bookmark-import", Value::Object(jm))?;
    Ok(public_value(&saved))
}

pub fn bookmark_claim(
    store: &mut Store,
    source: &str,
    run_id: &str,
    limit: usize,
) -> Result<Value, Problem> {
    let mut items = Vec::new();
    let now_ms = Utc::now().timestamp_millis();
    for job in store.list("bookmark-import") {
        if items.len() >= limit {
            break;
        }
        let st = str_field(&job, "state").unwrap_or("");
        if st == "model_running" && str_field(&job, "runId") == Some(run_id) {
            items.push(public_value(&job));
            continue;
        }
        let due = non_empty_str(&job, "nextAttemptAt")
            .and_then(parse_iso_ms)
            .is_none_or(|ms| ms <= now_ms);
        let expired = st == "model_running"
            && non_empty_str(&job, "leaseUntil")
                .and_then(parse_iso_ms)
                .is_some_and(|ms| ms < now_ms);
        if (!due
            || !matches!(
                st,
                "needs_model" | "failed" | "waiting_login" | "waiting_security"
            ))
            && !expired
        {
            continue;
        }
        let attempts = job.get("attempts").and_then(Value::as_i64).unwrap_or(0) + 1;
        let lease_until = crate::canonical::ms_to_iso(now_ms + 30 * 60_000);
        let mut jm = job.as_object().cloned().unwrap_or_default();
        jm.insert("state".to_string(), json!("model_running"));
        jm.insert("runId".to_string(), json!(run_id));
        jm.insert("workerSource".to_string(), json!(source));
        jm.insert("attempts".to_string(), json!(attempts));
        jm.insert("updatedAt".to_string(), json!(now_iso()));
        jm.insert("leaseUntil".to_string(), json!(lease_until));
        let saved = store.put("bookmark-import", Value::Object(jm))?;
        items.push(public_value(&saved));
    }
    Ok(json!({ "items": items }))
}

pub fn bookmark_finish(
    store: &mut Store,
    id: &str,
    source: &str,
    run_id: &str,
    changes: &Map<String, Value>,
) -> Result<Value, Problem> {
    let job = store.require("bookmark-import", id)?;
    if str_field(&job, "workerSource") != Some(source)
        || str_field(&job, "runId") != Some(run_id)
    {
        return Err(Problem::new(409, "任务已由其他运行接管"));
    }
    let has_recipe = changes.get("recipe").is_some_and(|v| !v.is_null());
    if has_recipe && str_field(&job, "usage") != Some("image") {
        return Err(Problem::new(400, "酒馆连接不配置生图签到规则"));
    }
    let now_str = now_iso();
    let next_attempt = next_reset(&now_str, "Asia/Taipei", "00:00")
        .map_err(|e| Problem::new(400, e))?;
    let ver = job.get("version").and_then(Value::as_i64).unwrap_or(1);
    let mut jm = job.as_object().cloned().unwrap_or_default();
    for (k, v) in changes {
        jm.insert(k.clone(), v.clone());
    }
    if has_recipe {
        jm.insert("state".to_string(), json!("recipe_ready"));
    }
    jm.insert("nextAttemptAt".to_string(), json!(next_attempt));
    jm.insert("updatedAt".to_string(), json!(now_iso()));
    jm.insert("version".to_string(), json!(ver + 1));
    let saved = store.put("bookmark-import", Value::Object(jm))?;
    Ok(public_value(&saved))
}

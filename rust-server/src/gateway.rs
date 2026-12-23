use crate::canonical::{canonical, deep_equal, json_num, now_iso, sha256_hex};
use crate::channel_rules::{
    archive_of, channel_headers, channel_type, gateway_block, header_override, is_truthy,
    new_api_type, non_empty_str, passthrough_setting, str_field, string_vec, tags_of,
};
use crate::domain::{canonical_api, days_ago_iso};
use crate::errors::Problem;
use crate::fetcher::Fetcher;
use crate::policy_health::{auto_managed, clear_model_health, entitlement, policies, verified};
use crate::resources::eligible;
use crate::sources::{
    find_by_tag, get_source, source_calls, source_configure_channel, source_pages, source_request,
    val_id_str,
};
use crate::store::Store;
use crate::upstream;
use chrono::Utc;
use rusqlite::{params, OptionalExtension};
use serde_json::{json, Map, Value};
use std::collections::HashSet;
use std::sync::Mutex;
use uuid::Uuid;

// --- Operations (operations.mjs) ---

pub fn op_start(store: &mut Store, kind: &str, input: &Value) -> Result<Value, Problem> {
    let mut args = input.as_object().cloned().unwrap_or_default();
    let req_id = args
        .shift_remove("requestId")
        .and_then(|v| v.as_str().map(String::from))
        .filter(|s| !s.is_empty())
        .ok_or_else(|| Problem::new(400, "需要 requestId，重交请沿用同一标识"))?;
    let args_val = Value::Object(args);
    let encoded = canonical(&args_val);

    store.transaction(|store| {
        let old_row: Option<(String, String)> = store
            .db
            .prepare_cached("SELECT input,result FROM requests WHERE scope=? AND request_id=?")
            .map_err(Problem::internal)?
            .query_row(params![kind, req_id], |r| Ok((r.get(0)?, r.get(1)?)))
            .optional()
            .map_err(Problem::internal)?;

        if let Some((old_input, old_res_str)) = old_row {
            if old_input != encoded {
                return Err(Problem::with_code(
                    409,
                    "同一 requestId 的操作范围已改变",
                    None,
                    "scope_changed",
                ));
            }
            let parsed: Value = serde_json::from_str(&old_res_str).map_err(Problem::internal)?;
            let op_id = str_field(&parsed, "id").unwrap_or("");
            return store.require("operation", op_id);
        }

        let op = store.put(
            "operation",
            json!({
                "id": Uuid::new_v4().to_string(),
                "kind": kind,
                "input": args_val,
                "state": "queued",
                "stage": "等待执行",
                "createdAt": now_iso(),
            }),
        )?;
        let res_str =
            serde_json::to_string(&json!({ "id": op.get("id") })).map_err(Problem::internal)?;
        store
            .db
            .prepare_cached("INSERT INTO requests VALUES(?,?,?,?)")
            .map_err(Problem::internal)?
            .execute(params![kind, req_id, encoded, res_str])
            .map_err(Problem::internal)?;
        Ok(op)
    })
}

pub fn op_update(
    store: &mut Store,
    id: &str,
    changes: &Map<String, Value>,
) -> Result<Value, Problem> {
    let old = store.require("operation", id)?;
    let ver = old.get("version").and_then(Value::as_i64).unwrap_or(1);
    let mut m = old.as_object().cloned().unwrap_or_default();
    for (k, v) in changes {
        m.insert(k.clone(), v.clone());
    }
    m.insert("version".to_string(), json!(ver + 1));
    store.put("operation", Value::Object(m))
}

pub fn op_recover(store: &mut Store) -> Result<(), Problem> {
    let active = store.list_operations_where(
        "AND json_extract(data,'$.state') IN ('waiting','running') ORDER BY rowid",
        &[],
    );
    for op in &active {
        if str_field(op, "state") == Some("waiting") {
            let kind = str_field(op, "kind").unwrap_or("");
            let stage = str_field(op, "stage").unwrap_or("");
            if kind == "maintain" || (kind == "apply" && stage == "执行结果未确认") {
                let id = str_field(op, "id").unwrap_or("");
                let mut ch = Map::new();
                ch.insert("state".to_string(), json!("queued"));
                ch.insert(
                    "stage".to_string(),
                    json!(if kind == "apply" {
                        "先回读网关，核对未确认的应用结果"
                    } else {
                        "继续扫描与编排；已启动验证只回收结果"
                    }),
                );
                ch.insert("reason".to_string(), Value::Null);
                op_update(store, id, &ch)?;
            }
        }
    }
    for op in &active {
        if str_field(op, "state") == Some("running") {
            let id = str_field(op, "id").unwrap_or("");
            let kind = str_field(op, "kind").unwrap_or("");
            let mut ch = Map::new();
            if matches!(
                kind,
                "scan" | "sync" | "check" | "preview" | "maintain" | "apply"
            ) {
                ch.insert("state".to_string(), json!("queued"));
                ch.insert(
                    "stage".to_string(),
                    json!(if kind == "apply" {
                        "先回读网关，核对未确认的应用结果"
                    } else {
                        "服务重启，继续读取"
                    }),
                );
            } else {
                ch.insert("state".to_string(), json!("waiting"));
                ch.insert("stage".to_string(), json!("执行结果未确认"));
                ch.insert(
                    "reason".to_string(),
                    json!("服务在执行期间重启，请核对实际任务或网关结果后继续；不会重复发起调用"),
                );
            }
            op_update(store, id, &ch)?;
        }
    }
    Ok(())
}

// --- Gateway (gateway.mjs) ---

pub fn gw_snapshot(r: &Value) -> Value {
    let prio = r
        .get("priority")
        .and_then(Value::as_i64)
        .filter(|&n| n != 0)
        .unwrap_or(0);
    let weight = r
        .get("weight")
        .and_then(Value::as_i64)
        .filter(|&n| n != 0)
        .unwrap_or(100);
    json!({
        "models": r.get("models").cloned().unwrap_or(Value::Null),
        "base_url": r.get("base_url").cloned().unwrap_or(Value::Null),
        "priority": prio,
        "weight": weight,
        "status": r.get("status").cloned().unwrap_or(Value::Null),
        "group": r.get("group").cloned().unwrap_or(Value::Null),
        "type": r.get("type").cloned().unwrap_or(Value::Null),
        "model_mapping": str_field(r, "model_mapping").unwrap_or(""),
        "header_override": str_field(r, "header_override").unwrap_or(""),
        "setting": str_field(r, "setting").unwrap_or(""),
    })
}

pub fn gw_writable(allow_writes: bool) -> Result<(), Problem> {
    if !allow_writes {
        return Err(Problem::with_code(
            409,
            "当前实例为并行预备服务，网关写入未启用",
            None,
            "gateway_writes_disabled",
        ));
    }
    Ok(())
}

pub fn gw_target(store: &Store) -> Result<Value, Problem> {
    let p = policies(store);
    let target_id = non_empty_str(&p, "newApiSourceId");
    let rows: Vec<Value> = store
        .setting("sources")
        .and_then(|v| v.as_array().cloned())
        .unwrap_or_default()
        .into_iter()
        .filter(|s| {
            str_field(s, "kind") == Some("newapi")
                && s.get("enabled").and_then(Value::as_bool) != Some(false)
        })
        .collect();
    let found = match target_id {
        Some(tid) => rows.into_iter().find(|s| str_field(s, "id") == Some(tid)),
        None if rows.len() == 1 => rows.into_iter().next(),
        _ => None,
    };
    found.ok_or_else(|| Problem::new(409, "请指定接收渠道的 New API 来源"))
}

pub async fn gw_stage(
    store_mutex: &Mutex<Store>,
    fetcher: &dyn Fetcher,
    allow_writes: bool,
    offering: &Value,
    force: bool,
) -> Result<Value, Problem> {
    gw_writable(allow_writes)?;
    let (c, source, already_staged) = {
        let store = store_mutex.lock().unwrap();
        let cid = str_field(offering, "channelId").unwrap_or("");
        let c = store.require("channel", cid)?;
        if let Some(blk) = gateway_block(&c) {
            return Err(Problem::new(409, blk));
        }
        if !eligible(&store, &c, false) {
            return Err(Problem::new(400, "该资源不允许进入主动验证网关"));
        }
        if tags_of(&c).iter().any(|t| t == "client_restricted")
            && c.get("nativePassthrough").and_then(Value::as_bool) != Some(true)
        {
            return Err(Problem::new(
                409,
                "客户端限定渠道先通过对应客户端验证，不使用通用请求冒充验证",
            ));
        }
        if non_empty_str(&c, "credentialId").is_none() {
            return Err(Problem::new(409, "需要上游推理 key 才能准备模型验证"));
        }
        let source = match offering.get("gateway").filter(|v| v.is_object()) {
            Some(gw) => get_source(&store, str_field(gw, "sourceId").unwrap_or(""))?,
            None => gw_target(&store)?,
        };
        let o_conn = offering
            .get("connectionVersion")
            .and_then(Value::as_i64)
            .unwrap_or(1);
        let c_conn = c.get("connectionVersion").and_then(Value::as_i64).unwrap_or(1);
        let staged = offering.get("gateway").is_some_and(|v| v.is_object()) && o_conn == c_conn;
        (c, source, staged)
    };
    if already_staged {
        return Ok(offering.clone());
    }

    let c_conn = c.get("connectionVersion").and_then(Value::as_i64).unwrap_or(1);
    let c_proto = str_field(&c, "protocol").unwrap_or("OpenAI");
    let c_base = canonical_api(str_field(&c, "baseUrl").unwrap_or(""), c_proto)
        .map_err(|e| Problem::new(400, e))?;
    let o_id = str_field(offering, "id").unwrap_or("");
    let o_model = str_field(offering, "modelId").unwrap_or("");

    if let Some(gw) = offering.get("gateway").filter(|v| v.is_object()) {
        let gw_cid = val_id_str(gw.get("channelId"));
        let remote = source_request(
            store_mutex,
            fetcher,
            &source,
            &format!("/api/channel/{gw_cid}"),
            "GET",
            None,
        )
        .await?;
        if let Some(applied) = offering.get("applied").filter(|v| !v.is_null()) {
            if !force && !deep_equal(&gw_snapshot(&remote), applied) {
                return Err(Problem::new(409, "网关配置已被外部修改，先处理差异"));
            }
        }
        let (key, hdr_override) = {
            let store = store_mutex.lock().unwrap();
            let k = store.reveal(str_field(&c, "credentialId").unwrap_or(""))?;
            let ho = header_override(&channel_headers(&store, &c));
            (k, ho)
        };
        let eval_mid = str_field(offering, "evaluationModelId").unwrap_or("");
        let mapping_str =
            serde_json::to_string(&json!({ eval_mid: o_model })).unwrap_or_default();

        let mut update = remote.as_object().cloned().unwrap_or_default();
        for strip in [
            "key",
            "channel_info",
            "created_time",
            "test_time",
            "response_time",
            "balance",
            "balance_updated_time",
            "used_quota",
        ] {
            update.shift_remove(strip);
        }
        update.insert(
            "id".to_string(),
            remote.get("id").cloned().unwrap_or(Value::Null),
        );
        update.insert(
            "type".to_string(),
            json!(channel_type(Some(c_proto), Some(&remote))),
        );
        update.insert(
            "key".to_string(),
            key.map(Value::String).unwrap_or(Value::Null),
        );
        update.insert("base_url".to_string(), json!(c_base));
        update.insert("models".to_string(), json!(eval_mid));
        update.insert("model_mapping".to_string(), json!(mapping_str));
        update.insert("header_override".to_string(), json!(hdr_override));

        source_configure_channel(store_mutex, fetcher, &source, &Value::Object(update.clone()))
            .await?;
        let rem_id_str = val_id_str(remote.get("id"));
        let after = source_request(
            store_mutex,
            fetcher,
            &source,
            &format!("/api/channel/{rem_id_str}"),
            "GET",
            None,
        )
        .await?;

        let mut merged_exp = remote.as_object().cloned().unwrap_or_default();
        for (k, v) in update {
            merged_exp.insert(k, v);
        }
        let expected = gw_snapshot(&Value::Object(merged_exp));
        let after_snap = gw_snapshot(&after);
        if !deep_equal(&after_snap, &expected) {
            return Err(Problem::new(502, "验证连接更新后回读不一致"));
        }

        let mut store = store_mutex.lock().unwrap();
        let mut om = offering.as_object().cloned().unwrap_or_default();
        om.insert("connectionVersion".to_string(), json!(c_conn));
        om.insert("applied".to_string(), after_snap);
        om.insert(
            "apply".to_string(),
            json!({ "state": "staged", "at": now_iso() }),
        );
        return store.put("offering", Value::Object(om));
    }

    let tag = non_empty_str(offering, "gatewayTag")
        .map(String::from)
        .unwrap_or_else(|| format!("arc2-{}", Uuid::new_v4()));
    let alias = non_empty_str(offering, "evaluationModelId")
        .map(String::from)
        .unwrap_or_else(|| format!("arc-eval-{}", Uuid::new_v4()));
    {
        let mut store = store_mutex.lock().unwrap();
        let mut om = offering.as_object().cloned().unwrap_or_default();
        om.insert("gatewayTag".to_string(), json!(tag));
        om.insert("evaluationModelId".to_string(), json!(alias));
        store.put("offering", Value::Object(om))?;
    }

    let mut remote = find_by_tag(store_mutex, fetcher, &source, &tag).await?;
    if remote.is_none() {
        let (key, hdr_override) = {
            let mut store = store_mutex.lock().unwrap();
            if offering
                .get("gatewayPending")
                .and_then(Value::as_bool)
                == Some(true)
            {
                return Err(Problem::new(409, "上次渠道创建结果未确认，请核对后再继续"));
            }
            let cur_o = store.require("offering", o_id)?;
            if cur_o.get("gatewayPending").and_then(Value::as_bool) == Some(true) {
                return Err(Problem::new(409, "上次渠道创建结果未确认，请核对后再继续"));
            }
            let mut om = cur_o.as_object().cloned().unwrap_or_default();
            om.insert("gatewayPending".to_string(), json!(true));
            store.put("offering", Value::Object(om))?;
            let k = store.reveal(str_field(&c, "credentialId").unwrap_or(""))?;
            let ho = header_override(&channel_headers(&store, &c));
            (k, ho)
        };

        let mapping_str =
            serde_json::to_string(&json!({ alias.clone(): o_model })).unwrap_or_default();
        let mut ch_body = Map::new();
        ch_body.insert("type".to_string(), json!(new_api_type(Some(c_proto))));
        ch_body.insert(
            "name".to_string(),
            json!(format!("{} · {o_model}", str_field(&c, "name").unwrap_or(""))),
        );
        ch_body.insert("tag".to_string(), json!(tag));
        ch_body.insert("base_url".to_string(), json!(c_base));
        ch_body.insert(
            "key".to_string(),
            key.map(Value::String).unwrap_or(Value::Null),
        );
        ch_body.insert("models".to_string(), json!(alias));
        ch_body.insert("model_mapping".to_string(), json!(mapping_str));
        ch_body.insert("group".to_string(), json!("default"));
        ch_body.insert("status".to_string(), json!(1));
        ch_body.insert("priority".to_string(), json!(0));
        ch_body.insert("weight".to_string(), json!(100));
        ch_body.insert("auto_ban".to_string(), json!(0));
        ch_body.insert("header_override".to_string(), json!(hdr_override));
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
    }

    let rem = remote.ok_or_else(|| Problem::new(502, "New API 渠道创建尚未回读确认"))?;
    let mut store = store_mutex.lock().unwrap();
    let cur_o = store.require("offering", o_id)?;
    let mut om = cur_o.as_object().cloned().unwrap_or_default();
    om.insert("gatewayPending".to_string(), json!(false));
    om.insert(
        "gateway".to_string(),
        json!({
            "sourceId": source.get("id"),
            "channelId": rem.get("id"),
        }),
    );
    om.insert("connectionVersion".to_string(), json!(c_conn));
    om.insert("applied".to_string(), gw_snapshot(&rem));
    om.insert(
        "apply".to_string(),
        json!({ "state": "staged", "at": now_iso() }),
    );
    store.put("offering", Value::Object(om))
}

pub async fn gw_inference(
    store_mutex: &Mutex<Store>,
    fetcher: &dyn Fetcher,
    allow_writes: bool,
    offering: &Value,
    run_id: &str,
    origin: &str,
) -> Result<Value, Problem> {
    let mut staged = gw_stage(store_mutex, fetcher, allow_writes, offering, false).await?;
    let gw = staged.get("gateway").cloned().unwrap_or_else(|| json!({}));
    let gw_sid = str_field(&gw, "sourceId").unwrap_or("");
    let gw_cid_str = val_id_str(gw.get("channelId"));
    let source = {
        let store = store_mutex.lock().unwrap();
        get_source(&store, gw_sid)?
    };

    if staged
        .get("applied")
        .and_then(|a| a.get("status"))
        .and_then(Value::as_i64)
        != Some(1)
    {
        let remote = source_request(
            store_mutex,
            fetcher,
            &source,
            &format!("/api/channel/{gw_cid_str}"),
            "GET",
            None,
        )
        .await?;
        if staged
            .get("applied")
            .is_none_or(|app| !deep_equal(&gw_snapshot(&remote), app))
        {
            return Err(Problem::new(409, "验证连接已被外部修改"));
        }
        source_request(
            store_mutex,
            fetcher,
            &source,
            &format!("/api/channel/{gw_cid_str}/status"),
            "POST",
            Some(&json!({ "status": 1 })),
        )
        .await?;
        let after = source_request(
            store_mutex,
            fetcher,
            &source,
            &format!("/api/channel/{gw_cid_str}"),
            "GET",
            None,
        )
        .await?;
        if after.get("status").and_then(Value::as_i64) != Some(1) {
            return Err(Problem::new(502, "验证连接启用未确认"));
        }
        let mut store = store_mutex.lock().unwrap();
        let mut sm = staged.as_object().cloned().unwrap_or_default();
        sm.insert("applied".to_string(), gw_snapshot(&after));
        staged = store.put("offering", Value::Object(sm))?;
    }

    let identity_id = format!("evaluation:{run_id}");
    let src_url = str_field(&source, "url")
        .unwrap_or("")
        .trim_end_matches('/');

    let (mut existing, dist_newapi_enabled) = {
        let store = store_mutex.lock().unwrap();
        let ex = store.get("identity", &identity_id);
        if let Some(ref ident) = ex {
            if let Some(cid) = non_empty_str(ident, "credentialId") {
                let api_key = store.reveal(cid)?;
                return Ok(json!({
                    "baseUrl": format!("{src_url}/v1"),
                    "modelId": ident.get("modelId"),
                    "apiKey": api_key,
                    "tokenId": ident.get("tokenId"),
                }));
            }
        }
        let de = upstream::distribution_config(&store, "newapi")
            .map(|c| c.get("enabled").and_then(Value::as_bool) == Some(true))
            .unwrap_or(false);
        (ex, de)
    };

    let model_id = if staged
        .get("apply")
        .and_then(|a| str_field(a, "state"))
        == Some("synced")
        && !dist_newapi_enabled
    {
        str_field(&staged, "modelId").unwrap_or("").to_string()
    } else {
        str_field(&staged, "evaluationModelId")
            .unwrap_or("")
            .to_string()
    };

    if let Some(ref ex) = existing {
        if let Some(pn) = non_empty_str(ex, "pendingName") {
            if pn.len() > 50 {
                let previous = source_pages(
                    store_mutex,
                    fetcher,
                    &source,
                    "/api/token/search",
                    &[("keyword", pn.to_string())],
                )
                .await?;
                if !previous.iter().any(|t| str_field(t, "name") == Some(pn)) {
                    existing = None;
                }
            }
        }
    }

    let name = existing
        .as_ref()
        .and_then(|ex| non_empty_str(ex, "pendingName").map(String::from))
        .unwrap_or_else(|| {
            let h = sha256_hex(run_id.as_bytes());
            format!("arc2-eval-{}", &h[..24])
        });

    if existing.is_none() {
        {
            let mut store = store_mutex.lock().unwrap();
            store.put(
                "identity",
                json!({
                    "id": identity_id,
                    "pendingName": name,
                    "channelId": staged.get("channelId"),
                }),
            )?;
        }
        let exp_sec = Utc::now().timestamp() + 3600;
        source_request(
            store_mutex,
            fetcher,
            &source,
            "/api/token/",
            "POST",
            Some(&json!({
                "name": name,
                "expired_time": exp_sec,
                "remain_quota": 0,
                "unlimited_quota": true,
                "model_limits_enabled": true,
                "model_limits": model_id,
                "group": "default",
                "cross_group_retry": false,
            })),
        )
        .await?;
    }

    let found_tokens = source_pages(
        store_mutex,
        fetcher,
        &source,
        "/api/token/search",
        &[("keyword", name.clone())],
    )
    .await?;
    let token = found_tokens
        .into_iter()
        .find(|t| str_field(t, "name") == Some(name.as_str()))
        .ok_or_else(|| Problem::new(409, "验证身份创建尚未确认，不重复创建"))?;
    let tok_id_val = token.get("id").cloned().unwrap_or(Value::Null);
    let tok_id_str = val_id_str(Some(&tok_id_val));

    let key_data = source_request(
        store_mutex,
        fetcher,
        &source,
        &format!("/api/token/{tok_id_str}/key"),
        "POST",
        None,
    )
    .await?;
    let raw_tok_key = str_field(&key_data, "key").unwrap_or("");
    let api_key = format!("{raw_tok_key}-{gw_cid_str}");

    let expires_at = crate::canonical::ms_to_iso(Utc::now().timestamp_millis() + 3_600_000);
    {
        let mut store = store_mutex.lock().unwrap();
        let cred_id = store.secret(&api_key, None)?;
        store.put(
            "identity",
            json!({
                "id": identity_id,
                "channelId": staged.get("channelId"),
                "sourceId": source.get("id"),
                "origin": origin,
                "tokenId": tok_id_val,
                "modelId": model_id,
                "credentialId": cred_id,
                "expiresAt": expires_at,
            }),
        )?;
    }

    Ok(json!({
        "baseUrl": format!("{src_url}/v1"),
        "modelId": model_id,
        "apiKey": api_key,
        "tokenId": tok_id_val,
    }))
}

pub async fn gw_revoke(
    store_mutex: &Mutex<Store>,
    fetcher: &dyn Fetcher,
    run_id: &str,
) -> Result<(), Problem> {
    let identity_id = format!("evaluation:{run_id}");
    let (identity, source, tok_id_str) = {
        let store = store_mutex.lock().unwrap();
        let Some(ident) = store.get("identity", &identity_id) else {
            return Ok(());
        };
        if ident.get("tokenId").is_none_or(Value::is_null)
            || non_empty_str(&ident, "revokedAt").is_some()
        {
            return Ok(());
        }
        let src = get_source(&store, str_field(&ident, "sourceId").unwrap_or(""))?;
        let tid = val_id_str(ident.get("tokenId"));
        (ident, src, tid)
    };

    source_request(
        store_mutex,
        fetcher,
        &source,
        &format!("/api/token/{tok_id_str}"),
        "DELETE",
        None,
    )
    .await?;

    let mut store = store_mutex.lock().unwrap();
    let mut im = identity.as_object().cloned().unwrap_or_default();
    im.insert("revokedAt".to_string(), json!(now_iso()));
    store.put("identity", Value::Object(im))?;
    Ok(())
}

pub async fn gw_pause_evaluation(
    store_mutex: &Mutex<Store>,
    fetcher: &dyn Fetcher,
    offering_id: &str,
) -> Result<(), Problem> {
    let (o, source, gw_cid_str) = {
        let store = store_mutex.lock().unwrap();
        let o = store.require("offering", offering_id)?;
        let Some(gw) = o.get("gateway").filter(|v| v.is_object()) else {
            return Ok(());
        };
        let dist_en = upstream::distribution_config(&store, "newapi")
            .map(|c| c.get("enabled").and_then(Value::as_bool) == Some(true))
            .unwrap_or(false);
        let is_staged = o.get("apply").and_then(|a| str_field(a, "state")) == Some("staged");
        if !is_staged && !dist_en {
            return Ok(());
        }
        let src = get_source(&store, str_field(gw, "sourceId").unwrap_or(""))?;
        let cid = val_id_str(gw.get("channelId"));
        (o, src, cid)
    };

    let remote = source_request(
        store_mutex,
        fetcher,
        &source,
        &format!("/api/channel/{gw_cid_str}"),
        "GET",
        None,
    )
    .await?;
    let applied = o.get("applied").cloned().unwrap_or(Value::Null);
    let snap_eq = deep_equal(&gw_snapshot(&remote), &applied);
    if !snap_eq {
        let pause_pending = o
            .get("evaluationPausePending")
            .and_then(Value::as_bool)
            == Some(true);
        let rem_st = remote.get("status").and_then(Value::as_i64);
        let mut rem_with_old_st = remote.as_object().cloned().unwrap_or_default();
        if let Some(app_st) = applied.get("status") {
            rem_with_old_st.insert("status".to_string(), app_st.clone());
        }
        let pending_ok = pause_pending
            && rem_st == Some(2)
            && deep_equal(&gw_snapshot(&Value::Object(rem_with_old_st)), &applied);
        if !pending_ok {
            return Err(Problem::new(409, "验证连接已被外部修改"));
        }
    }

    let rem_id_str = val_id_str(remote.get("id"));
    if remote.get("status").and_then(Value::as_i64) != Some(2) {
        {
            let mut store = store_mutex.lock().unwrap();
            let mut om = o.as_object().cloned().unwrap_or_default();
            om.insert("evaluationPausePending".to_string(), json!(true));
            store.put("offering", Value::Object(om))?;
        }
        source_request(
            store_mutex,
            fetcher,
            &source,
            &format!("/api/channel/{rem_id_str}/status"),
            "POST",
            Some(&json!({ "status": 2 })),
        )
        .await?;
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
    if after.get("status").and_then(Value::as_i64) != Some(2) {
        return Err(Problem::new(502, "验证连接停用未确认"));
    }

    let mut store = store_mutex.lock().unwrap();
    let mut om = o.as_object().cloned().unwrap_or_default();
    om.insert("applied".to_string(), gw_snapshot(&after));
    om.insert("evaluationPausePending".to_string(), json!(false));
    store.put("offering", Value::Object(om))?;
    Ok(())
}

pub async fn gw_evidence(
    store_mutex: &Mutex<Store>,
    fetcher: &dyn Fetcher,
    run_id: &str,
    offering: &Value,
) -> Result<Value, Problem> {
    let (source, src_id, tok_num) = {
        let store = store_mutex.lock().unwrap();
        let Some(ident) = store.get("identity", &format!("evaluation:{run_id}")) else {
            return Ok(json!({ "observed": false, "matched": false }));
        };
        let tid_str = val_id_str(ident.get("tokenId"));
        if tid_str.is_empty() {
            return Ok(json!({ "observed": false, "matched": false }));
        }
        let sid = str_field(&ident, "sourceId").unwrap_or("").to_string();
        let src = get_source(&store, &sid)?;
        let num: i64 = tid_str.parse().unwrap_or(0);
        (src, sid, num)
    };

    source_calls(store_mutex, fetcher, &source).await?;

    let store = store_mutex.lock().unwrap();
    let mut stmt = store
        .db
        .prepare_cached(
            "SELECT channel_id,model,upstream_channel,result,request_id FROM calls WHERE source=? AND CAST(token_id AS INTEGER)=?",
        )
        .map_err(Problem::internal)?;
    type TokenCallRow = (String, String, Option<String>, String, Option<String>);
    let rows: Vec<TokenCallRow> = stmt
        .query_map(params![src_id, tok_num], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
        })
        .map_err(Problem::internal)?
        .flatten()
        .collect();

    let o_cid = str_field(offering, "channelId").unwrap_or("");
    let o_mid = str_field(offering, "modelId").unwrap_or("");
    let o_gw_cid = offering
        .get("gateway")
        .map(|gw| val_id_str(gw.get("channelId")))
        .unwrap_or_default();

    let observed = !rows.is_empty();
    let matched = observed
        && rows.iter().all(|(cid, mid, up, _, _)| {
            cid == o_cid && mid == o_mid && up.as_deref().unwrap_or("") == o_gw_cid
        });
    let successful = rows.iter().any(|(_, _, _, res, _)| res == "success");
    let request_ids: Vec<String> = rows
        .into_iter()
        .filter_map(|(_, _, _, _, rid)| rid.filter(|s| !s.is_empty()))
        .collect();

    Ok(json!({
        "observed": observed,
        "matched": matched,
        "successful": successful,
        "requestIds": request_ids,
    }))
}

pub fn gw_grade(store: &Store, offering: &Value) -> Result<Value, Problem> {
    let p = policies(store);
    let days = p.get("days").and_then(Value::as_i64).unwrap_or(7);
    let p_samples = p.get("samples").and_then(Value::as_i64).unwrap_or(5) as usize;
    let p_good = p.get("good").and_then(Value::as_f64).unwrap_or(95.0);
    let p_warn = p.get("warn").and_then(Value::as_f64).unwrap_or(80.0);
    let from = days_ago_iso(days);

    let o_cid = str_field(offering, "channelId").unwrap_or("");
    let o_mid = str_field(offering, "modelId").unwrap_or("");
    let o_gw_sid = offering
        .get("gateway")
        .filter(|v| v.is_object())
        .and_then(|gw| non_empty_str(gw, "sourceId"));

    let mut stmt = store
        .db
        .prepare_cached(
            "SELECT source,result,error_type FROM calls WHERE channel_id=? AND model=? AND occurred_at>=? AND result IN ('success','failure') AND (origin IS NULL OR origin='live') AND legacy_import=0",
        )
        .map_err(Problem::internal)?;
    let raw_rows: Vec<(String, String, Option<String>)> = stmt
        .query_map(params![o_cid, o_mid, from], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?))
        })
        .map_err(Problem::internal)?
        .flatten()
        .collect();

    let rows: Vec<&(String, String, Option<String>)> = raw_rows
        .iter()
        .filter(|(src, _, err_ty)| {
            let src_ok = match o_gw_sid {
                Some(gs) => src == gs,
                None => src != "cron",
            };
            let err_ok = err_ty
                .as_deref()
                .is_none_or(|e| e.is_empty() || e == "upstream");
            src_ok && err_ok
        })
        .collect();

    let samples = rows.len();
    let succ_cnt = rows.iter().filter(|(_, res, _)| res == "success").count();
    let rate = if samples > 0 {
        Some((100.0 * (succ_cnt as f64)) / (samples as f64))
    } else {
        None
    };

    let c = store.require("channel", o_cid)?;
    let a = non_empty_str(&c, "accountId").and_then(|aid| store.get("account", aid));
    let mut rights = entitlement(a.as_ref(), Utc::now());
    if let Some(ver) = offering.get("verification").filter(|v| v.is_object()) {
        if str_field(ver, "result") == Some("failure")
            && non_empty_str(ver, "errorType").is_none_or(|e| e == "upstream")
        {
            if let Some(rm) = rights.as_object_mut() {
                rm.insert("available".to_string(), json!(false));
                let mut rsns = string_vec(rm.get("reasons"));
                rsns.push(
                    non_empty_str(ver, "reason")
                        .unwrap_or("最近任务验证未通过")
                        .to_string(),
                );
                rm.insert("reasons".to_string(), json!(rsns));
            }
        }
    }

    let avail = rights
        .get("available")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let daily = rights
        .get("daily")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let rating_bad = str_field(&c, "rating") == Some("差");

    let tier = if rating_bad {
        "backup"
    } else if samples < p_samples {
        "observing"
    } else if rate.unwrap_or(0.0) >= p_good {
        "preferred"
    } else if rate.unwrap_or(0.0) >= p_warn {
        "regular"
    } else {
        "backup"
    };

    let current_prio = store
        .get("targetLink", &format!("newapi:{o_cid}"))
        .and_then(|l| l.get("snapshot").and_then(|s| s.get("priority")).and_then(Value::as_i64))
        .or_else(|| {
            c.get("sourceObservation")
                .and_then(|s| s.get("priority"))
                .and_then(Value::as_i64)
        })
        .or_else(|| c.get("priority").and_then(Value::as_i64))
        .or_else(|| {
            offering
                .get("applied")
                .and_then(|a| a.get("priority"))
                .and_then(Value::as_i64)
        })
        .unwrap_or(0);

    let priority = if !avail || matches!(tier, "observing" | "backup") {
        if tier == "observing" && avail {
            current_prio
        } else {
            0
        }
    } else if daily {
        if tier == "preferred" { 400 } else { 300 }
    } else if tier == "preferred" {
        200
    } else {
        100
    };

    let c_proto = str_field(&c, "protocol");
    let c_usage = str_field(&c, "usage");
    let cohort: HashSet<String> = store
        .list("channel")
        .into_iter()
        .filter(|other| {
            str_field(other, "protocol") == c_proto
                && str_field(other, "usage") == c_usage
                && other.get("enabled").and_then(Value::as_bool) == Some(true)
                && !is_truthy(other.get("mergedInto"))
                && string_vec(other.get("models")).iter().any(|m| m == o_mid)
        })
        .filter_map(|other| non_empty_str(&other, "id").map(String::from))
        .collect();

    let mut t_stmt = store
        .db
        .prepare_cached(
            "SELECT channel_id,ttft FROM calls WHERE model=? AND occurred_at>=? AND result='success' AND ttft>0 AND (origin IS NULL OR origin='live') AND legacy_import=0",
        )
        .map_err(Problem::internal)?;
    let timed: Vec<(String, f64)> = t_stmt
        .query_map(params![o_mid, from], |r| Ok((r.get(0)?, r.get(1)?)))
        .map_err(Problem::internal)?
        .flatten()
        .filter(|(cid, _)| cohort.contains(cid))
        .collect();

    let median = |mut vals: Vec<f64>| -> f64 {
        vals.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
        let mid = vals.len() / 2;
        if vals.len() % 2 == 1 {
            vals[mid]
        } else {
            (vals[mid - 1] + vals[mid]) / 2.0
        }
    };

    let distinct_channels: HashSet<&str> = timed.iter().map(|(cid, _)| cid.as_str()).collect();
    let own_ttfts: Vec<f64> = timed
        .iter()
        .filter(|(cid, _)| cid == o_cid)
        .map(|&(_, t)| t)
        .collect();
    let comparable = distinct_channels.len() > 1 && own_ttfts.len() >= 3;
    let weight = if comparable {
        let all_ttfts: Vec<f64> = timed.iter().map(|&(_, t)| t).collect();
        let ratio = (100.0 * median(all_ttfts)) / median(own_ttfts);
        ratio.clamp(50.0, 200.0).round() as i64
    } else {
        100
    };

    let reason = if !avail {
        string_vec(rights.get("reasons")).join("、")
    } else if rating_bad {
        "人工评价较差，不自动提权".to_string()
    } else if samples < p_samples {
        format!("仅 {samples} 条有效真实调用，等待 {p_samples} 条；保留原优先级")
    } else {
        format!(
            "近 {days} 天成功率 {:.1}% · {}",
            rate.unwrap_or(0.0),
            if daily { "当日额度优先" } else { "长期额度" }
        )
    };
    let weight_reason = if comparable {
        "同模型、协议及用途的首字延迟比较，权重限制 50～200"
    } else {
        "缺少可比的首字延迟记录，权重保持 100"
    };

    Ok(json!({
        "tier": tier,
        "samples": samples,
        "successRate": rate.map(json_num).unwrap_or(Value::Null),
        "windowStart": from,
        "priority": priority,
        "weight": weight,
        "entitlement": rights,
        "coverage": "中心已采集、可归因的调用；不表示上游完整成功率",
        "reason": reason,
        "weightReason": weight_reason,
    }))
}

pub fn gw_refresh_grades(store: &mut Store) -> Result<(), Problem> {
    let channels: Vec<Value> = store
        .list("channel")
        .into_iter()
        .filter(|c| auto_managed(store, c))
        .collect();
    for c in channels {
        let cid = str_field(&c, "id").unwrap_or("");
        for model_id in string_vec(c.get("models")) {
            let oid = format!("{cid}:{model_id}");
            let o = store.get("offering", &oid).unwrap_or_else(|| {
                json!({
                    "id": oid,
                    "channelId": cid,
                    "modelId": model_id,
                })
            });
            let mut g = gw_grade(store, &o)?.as_object().cloned().unwrap_or_default();
            g.insert("computedAt".to_string(), json!(now_iso()));
            let mut om = o.as_object().cloned().unwrap_or_default();
            om.insert("grade".to_string(), Value::Object(g));
            store.put("offering", Value::Object(om))?;
        }
    }
    upstream::distribution_reconcile(store, Some("newapi"))?;
    Ok(())
}

pub async fn gw_accept_external(
    store_mutex: &Mutex<Store>,
    fetcher: &dyn Fetcher,
    offering: &Value,
) -> Result<Value, Problem> {
    let (source, gw_cid) = {
        let store = store_mutex.lock().unwrap();
        let gw = offering
            .get("gateway")
            .filter(|v| v.is_object())
            .ok_or_else(|| Problem::new(409, "尚未关联网关渠道"))?;
        let src = get_source(&store, str_field(gw, "sourceId").unwrap_or(""))?;
        let cid = val_id_str(gw.get("channelId"));
        (src, cid)
    };
    let remote = source_request(
        store_mutex,
        fetcher,
        &source,
        &format!("/api/channel/{gw_cid}"),
        "GET",
        None,
    )
    .await?;
    let mut store = store_mutex.lock().unwrap();
    let mut om = offering.as_object().cloned().unwrap_or_default();
    om.insert("applied".to_string(), gw_snapshot(&remote));
    om.insert(
        "apply".to_string(),
        json!({ "state": "external", "at": now_iso() }),
    );
    om.insert("autoManaged".to_string(), json!(false));
    store.put("offering", Value::Object(om))
}

pub async fn gw_apply(
    store_mutex: &Mutex<Store>,
    fetcher: &dyn Fetcher,
    allow_writes: bool,
    offering_id: &str,
    force: bool,
    automatic: bool,
) -> Result<Value, Problem> {
    gw_writable(allow_writes)?;
    let (mut o, c, dist_enabled) = {
        let store = store_mutex.lock().unwrap();
        let o = store.require("offering", offering_id)?;
        let cid = str_field(&o, "channelId").unwrap_or("");
        let c = store.require("channel", cid)?;
        if automatic {
            let auto_app = policies(&store)
                .get("autoApply")
                .and_then(Value::as_bool)
                == Some(true);
            if !auto_app || !auto_managed(&store, &c) {
                return Err(Problem::new(
                    409,
                    "自动维护已关闭或渠道改为人工管理，未调整网关",
                ));
            }
        }
        if let Some(blk) = gateway_block(&c) {
            return Err(Problem::new(409, blk));
        }
        if !eligible(&store, &c, false) {
            return Err(Problem::new(400, "此渠道不参与网关自动恢复"));
        }
        let c_conn = c.get("connectionVersion").and_then(Value::as_i64).unwrap_or(1);
        let synced_prev_pass = o
            .get("apply")
            .and_then(|a| str_field(a, "state"))
            == Some("synced")
            && o.get("lastPassedVerification")
                .and_then(|v| v.get("connectionVersion"))
                .and_then(Value::as_i64)
                == Some(c_conn);
        if !verified(&o, &c) && !synced_prev_pass {
            return Err(Problem::new(409, "模型尚未通过任务验证"));
        }
        let de = upstream::distribution_config(&store, "newapi")
            .map(|cfg| cfg.get("enabled").and_then(Value::as_bool) == Some(true))
            .unwrap_or(false);
        (o, c, de)
    };

    let cid = str_field(&c, "id").unwrap_or("").to_string();
    let o_mid = str_field(&o, "modelId").unwrap_or("").to_string();

    if dist_enabled {
        gw_pause_evaluation(store_mutex, fetcher, offering_id).await?;
        let applied_job_opt = {
            let mut store = store_mutex.lock().unwrap();
            if verified(&o, &c) {
                clear_model_health(&mut store, offering_id)?;
            }
            let current = store.require("channel", &cid)?;
            let mgmt_st = current
                .get("management")
                .and_then(|m| str_field(m, "state"))
                .unwrap_or("");
            let recovering = !archive_of(&current, None).is_empty()
                || is_truthy(current.get("callIssue"))
                || is_truthy(current.get("availability"))
                || matches!(mgmt_st, "maintenance" | "closed");
            let cur_en = current.get("enabled").and_then(Value::as_bool) == Some(true);
            let cur_models = string_vec(current.get("models"));
            if recovering || !cur_en || !cur_models.contains(&o_mid) {
                let mut next_models = if recovering {
                    vec![o_mid.clone()]
                } else {
                    let mut v = cur_models;
                    if !v.contains(&o_mid) {
                        v.push(o_mid.clone());
                    }
                    v
                };
                next_models.dedup();
                let mut mgmt = current
                    .get("management")
                    .and_then(Value::as_object)
                    .cloned()
                    .unwrap_or_default();
                mgmt.insert("state".to_string(), json!("active"));
                let mut maint = current
                    .get("maintenance")
                    .and_then(Value::as_object)
                    .cloned()
                    .unwrap_or_default();
                maint.insert("lastRestoredAt".to_string(), json!(now_iso()));
                maint.insert("restoredModelId".to_string(), json!(o_mid));
                let prev_iss = current
                    .get("availability")
                    .filter(|v| !v.is_null())
                    .or_else(|| current.get("archiveReason").filter(|v| !v.is_null()))
                    .cloned()
                    .unwrap_or(Value::Null);
                maint.insert("previousIssue".to_string(), prev_iss);

                let ver = current.get("version").and_then(Value::as_i64).unwrap_or(1);
                let mut cm = current.as_object().cloned().unwrap_or_default();
                cm.insert("enabled".to_string(), json!(true));
                cm.insert("archiveReason".to_string(), Value::Null);
                cm.insert("availability".to_string(), Value::Null);
                cm.insert("callIssue".to_string(), Value::Null);
                cm.insert("management".to_string(), Value::Object(mgmt));
                cm.insert("models".to_string(), json!(next_models));
                cm.insert("maintenance".to_string(), Value::Object(maint));
                cm.insert("version".to_string(), json!(ver + 1));
                store.put("channel", Value::Object(cm))?;
            }

            let cur_o = store.require("offering", offering_id)?;
            let grade = gw_grade(&store, &cur_o)?;
            let already_dist = upstream::distribution_channel_status(&store, &cid)
                .iter()
                .any(|j| {
                    str_field(j, "target") == Some("newapi")
                        && str_field(j, "state") == Some("applied")
                })
                && !recovering;
            let mut om = cur_o.as_object().cloned().unwrap_or_default();
            om.insert("grade".to_string(), grade);
            om.insert(
                "apply".to_string(),
                json!({
                    "state": if already_dist { "distributed" } else { "pending_sync" },
                    "at": now_iso(),
                }),
            );
            store.put("offering", Value::Object(om))?;

            upstream::distribution_reconcile(&mut store, Some("newapi"))?;
            upstream::distribution_current_jobs(&store, "newapi")
                .into_iter()
                .find(|j| {
                    str_field(j, "subject") == Some(cid.as_str())
                        && str_field(j, "state") == Some("applied")
                })
        };

        if let Some(job) = applied_job_opt {
            let job_id = str_field(&job, "id").unwrap_or("").to_string();
            let res =
                upstream::distribution_apply_newapi(store_mutex, fetcher, allow_writes, &job)
                    .await?;
            let mut store = store_mutex.lock().unwrap();
            upstream::distribution_finish(&mut store, &job_id, &res)?;
        }
        let store = store_mutex.lock().unwrap();
        return store.require("offering", offering_id);
    }

    o = gw_stage(store_mutex, fetcher, allow_writes, &o, force).await?;
    let gw = o.get("gateway").cloned().unwrap_or_else(|| json!({}));
    let gw_sid = str_field(&gw, "sourceId").unwrap_or("");
    let gw_cid = val_id_str(gw.get("channelId"));
    let source = {
        let store = store_mutex.lock().unwrap();
        get_source(&store, gw_sid)?
    };
    let remote = source_request(
        store_mutex,
        fetcher,
        &source,
        &format!("/api/channel/{gw_cid}"),
        "GET",
        None,
    )
    .await?;
    let rem_snap = gw_snapshot(&remote);
    if let Some(applied) = o.get("applied").filter(|v| !v.is_null()) {
        if !force && !deep_equal(&rem_snap, applied) {
            let mut store = store_mutex.lock().unwrap();
            let mut om = o.as_object().cloned().unwrap_or_default();
            om.insert(
                "apply".to_string(),
                json!({ "state": "conflict", "external": rem_snap }),
            );
            store.put("offering", Value::Object(om))?;
            return Err(Problem::new(409, "网关配置已被外部修改，请处理差异"));
        }
    }

    let grade = {
        let store = store_mutex.lock().unwrap();
        gw_grade(&store, &o)?
    };
    let is_fixed = c
        .get("management")
        .and_then(|m| m.get("fixed"))
        .and_then(Value::as_bool)
        == Some(true);
    let des_prio = if str_field(&c, "mode") == Some("manual") && is_fixed {
        remote.get("priority").cloned().unwrap_or(json!(0))
    } else {
        grade.get("priority").cloned().unwrap_or(json!(0))
    };
    let des_weight = if is_fixed {
        remote.get("weight").cloned().unwrap_or(json!(100))
    } else {
        grade.get("weight").cloned().unwrap_or(json!(100))
    };
    let des_status = if grade
        .get("entitlement")
        .and_then(|e| e.get("available"))
        .and_then(Value::as_bool)
        == Some(true)
    {
        1i64
    } else {
        2i64
    };

    let mut desired = rem_snap.as_object().cloned().unwrap_or_default();
    desired.insert("models".to_string(), json!(o_mid));
    desired.insert("model_mapping".to_string(), json!(""));
    desired.insert("group".to_string(), json!("default"));
    desired.insert("priority".to_string(), des_prio);
    desired.insert("weight".to_string(), des_weight);
    desired.insert("status".to_string(), json!(des_status));
    let desired_val = Value::Object(desired.clone());

    let rem_id_str = val_id_str(remote.get("id"));
    if !deep_equal(&rem_snap, &desired_val) {
        let mut config = remote.as_object().cloned().unwrap_or_default();
        for strip in [
            "key",
            "status",
            "created_time",
            "test_time",
            "response_time",
            "balance",
            "balance_updated_time",
            "used_quota",
            "channel_info",
        ] {
            config.shift_remove(strip);
        }
        for (k, v) in &desired {
            config.insert(k.clone(), v.clone());
        }
        config.insert(
            "id".to_string(),
            remote.get("id").cloned().unwrap_or(Value::Null),
        );
        source_configure_channel(store_mutex, fetcher, &source, &Value::Object(config)).await?;
        if remote.get("status").and_then(Value::as_i64) != Some(des_status) {
            source_request(
                store_mutex,
                fetcher,
                &source,
                &format!("/api/channel/{rem_id_str}/status"),
                "POST",
                Some(&json!({ "status": des_status })),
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
    let after_snap = gw_snapshot(&after);
    if !deep_equal(&after_snap, &desired_val) {
        return Err(Problem::new(502, "网关写入后的回读不一致"));
    }

    let mut store = store_mutex.lock().unwrap();
    let cur_o = store.require("offering", offering_id)?;
    let grade_prio = grade.get("priority").cloned().unwrap_or(json!(0));
    let mut om = cur_o.as_object().cloned().unwrap_or_default();
    om.insert("applied".to_string(), after_snap);
    om.insert("grade".to_string(), grade);
    om.insert(
        "apply".to_string(),
        json!({ "state": "synced", "at": now_iso() }),
    );
    let saved = store.put("offering", Value::Object(om))?;

    if des_status == 1 {
        if verified(&o, &c) {
            clear_model_health(&mut store, offering_id)?;
        }
        let current = store.require("channel", &cid)?;
        let mgmt_st = current
            .get("management")
            .and_then(|m| str_field(m, "state"))
            .unwrap_or("")
            .to_string();
        let restored = is_truthy(current.get("availability"))
            || is_truthy(current.get("callIssue"))
            || matches!(mgmt_st.as_str(), "maintenance" | "closed");
        let mut next_models = if restored {
            vec![o_mid.clone()]
        } else {
            let mut v = string_vec(current.get("models"));
            if !v.contains(&o_mid) {
                v.push(o_mid.clone());
            }
            v
        };
        next_models.dedup();
        let mut mgmt = current
            .get("management")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        mgmt.insert("state".to_string(), json!("active"));
        let mut maint = current
            .get("maintenance")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        maint.insert("lastRestoredAt".to_string(), json!(now_iso()));
        maint.insert("restoredModelId".to_string(), json!(o_mid));
        if restored {
            let prev = current
                .get("availability")
                .filter(|v| !v.is_null())
                .cloned()
                .or_else(|| current.get("callIssue").filter(|v| !v.is_null()).cloned())
                .unwrap_or_else(|| json!(mgmt_st));
            maint.insert("previousIssue".to_string(), prev);
        }
        let ver = current.get("version").and_then(Value::as_i64).unwrap_or(1);
        let mut cm = current.as_object().cloned().unwrap_or_default();
        cm.insert("enabled".to_string(), json!(true));
        cm.insert("availability".to_string(), Value::Null);
        cm.insert("archiveReason".to_string(), Value::Null);
        cm.insert("callIssue".to_string(), Value::Null);
        cm.insert("management".to_string(), Value::Object(mgmt));
        cm.insert("models".to_string(), json!(next_models));
        cm.insert("maintenance".to_string(), Value::Object(maint));
        cm.insert("version".to_string(), json!(ver + 1));
        store.put("channel", Value::Object(cm))?;
    }

    store.action(
        &cid,
        &json!({
            "kind": "gateway_applied",
            "modelId": o_mid,
            "priority": grade_prio,
            "result": "synced",
        }),
    )?;
    Ok(saved)
}
